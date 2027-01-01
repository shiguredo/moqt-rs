use super::*;

use base64ct::{Base64, Encoding};
use shiguredo_moqt::name::serialize_namespace;

/// `--transport` の値からトランスポート種別を解決する
#[test]
fn transport_parses_supported_values() {
    assert_eq!(
        Transport::parse("quic").expect("quic は受理されること"),
        Transport::Quic
    );

    assert_eq!(
        Transport::parse("wt-h3").expect("wt-h3 は受理されること"),
        Transport::WtH3
    );

    assert_eq!(
        Transport::parse("wt-h2").expect("wt-h2 は受理されること"),
        Transport::WtH2
    );
    assert_eq!(
        Transport::parse("qmux").expect("qmux は受理されること"),
        Transport::Qmux
    );
    assert_eq!(
        Transport::parse("auto").expect("auto は受理されること"),
        Transport::Auto
    );
}

/// 未対応の transport 名・表記ゆれ・空文字はエラーにする
#[test]
fn transport_rejects_unsupported_values() {
    for value in ["wt_h3", "WT-H3", "h3", ""] {
        let err = Transport::parse(value).expect_err("受理しないこと");
        assert!(
            err.contains("unknown transport"),
            "エラーに理由が含まれること: {err}"
        );
    }
}

/// SETUP の PATH option に fragment を含めない (draft-ietf-moq-transport-23 §9.1.2)
#[test]
fn setup_options_path_excludes_fragment() {
    let url = parse_url("moqt://example.com/app#type:value").expect("URL のパースに成功すること");
    let options = shiguredo_moqt::parameter::build_client_setup_options(
        Some(&url.path),
        Some(&url.authority),
        "impl",
        &[],
        None,
    );
    // PATH option の値そのものを確認する
    assert_eq!(options.path(), Some(b"/app".as_slice()));
    // エンコード全体にも `#` が現れないことを確認する
    let mut encoded = Vec::new();
    options
        .encode(&mut encoded)
        .expect("SETUP option のエンコードに成功すること");
    assert!(
        !encoded.contains(&b'#'),
        "SETUP のどこにも fragment を含めないこと: {encoded:?}"
    );
}

/// `Transport::as_str` は `Transport::parse` の逆写像である
#[test]
fn transport_as_str_is_the_inverse_of_parse() {
    for transport in [
        Transport::Quic,
        Transport::WtH2,
        Transport::Qmux,
        Transport::Auto,
    ] {
        assert_eq!(
            Transport::parse(transport.as_str()).expect("解釈できること"),
            transport,
            "as_str の結果を parse すると元の値に戻ること: {}",
            transport.as_str()
        );
    }

    assert_eq!(
        Transport::parse(Transport::WtH3.as_str()).expect("解釈できること"),
        Transport::WtH3,
        "as_str の結果を parse すると元の値に戻ること: wt-h3"
    );
}

/// `connection=q` / `connection=wt` と `--transport qmux` は矛盾する
///
/// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) の `q` は native QUIC、
/// `wt` は WebTransport を MUST で要求する。QMux はどちらでもないため、fragment が
/// 接続種別を指定しているときは `--transport qmux` を受け付けない
/// (どちらを優先するかを決められないため)。
#[test]
fn resolve_transport_rejects_qmux_with_connection_parameter() {
    for connection in ["q", "wt"] {
        let url = parse_url(&format!(
            "moqt://example.com/app#msf:moq-example--video&connection={connection}"
        ))
        .expect("URL のパースに成功すること");
        let err = resolve_transport(Some(Transport::Qmux), &url)
            .expect_err("矛盾するためエラーになること");
        assert!(
            err.contains("--transport qmux conflicts"),
            "エラーに理由が含まれること: {err}"
        );
    }
}

/// `connection` が無ければ `--transport qmux` はそのまま使われる
#[test]
fn resolve_transport_accepts_qmux_without_connection_parameter() {
    let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
    assert_eq!(
        resolve_transport(Some(Transport::Qmux), &url).expect("受理されること"),
        Transport::Qmux
    );
}

/// `connection=q` は native QUIC を要求する
///
/// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) は `connection` で接続種別を
/// MUST で指定する。`q` は native QUIC である。
#[test]
fn resolve_transport_requires_native_quic() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
        .expect("URL を解釈できること");
    assert_eq!(
        resolve_transport(None, &url).expect("接続種別を解決できること"),
        Transport::Quic,
        "connection=q は native QUIC になること"
    );
    // `--transport quic` は fragment と整合するためそのまま使う
    assert_eq!(
        resolve_transport(Some(Transport::Quic), &url).expect("接続種別を解決できること"),
        Transport::Quic,
        "整合する明示はそのまま使われること"
    );
    // WebTransport を明示すると 2 つの MUST が両立しない
    let error = resolve_transport(Some(Transport::WtH3), &url)
        .expect_err("connection=q と --transport wt-h3 はエラーになること");

    assert!(
        error.contains("connection=q"),
        "fragment が要求する接続種別が理由として分かること: {error}"
    );
}

/// `connection=wt` は WebTransport を要求し、既定が `wt-h3` になる
///
/// `wt` は WebTransport の実装 (HTTP/3 / HTTP/2) を指定しないため、本実装は `wt-h3` を
/// 既定にする。
#[test]
fn resolve_transport_requires_webtransport_and_defaults_to_wt_h3() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt")
        .expect("URL を解釈できること");

    assert_eq!(
        resolve_transport(None, &url).expect("接続種別を解決できること"),
        Transport::WtH3,
        "connection=wt の既定は wt-h3 であること"
    );

    // WebTransport の実装は `--transport` で選べる
    assert_eq!(
        resolve_transport(Some(Transport::WtH2), &url).expect("接続種別を解決できること"),
        Transport::WtH2,
        "connection=wt と --transport wt-h2 は整合すること"
    );

    assert_eq!(
        resolve_transport(Some(Transport::WtH3), &url).expect("接続種別を解決できること"),
        Transport::WtH3,
        "connection=wt と --transport wt-h3 は整合すること"
    );

    // native QUIC を明示すると 2 つの MUST が両立しない
    let error = resolve_transport(Some(Transport::Quic), &url)
        .expect_err("connection=wt と --transport quic はエラーになること");
    assert!(
        error.contains("connection=wt"),
        "fragment が要求する接続種別が理由として分かること: {error}"
    );
}

/// `connection` が無ければ `--transport` の指定を使い、省略時は native QUIC になる
#[test]
fn resolve_transport_defaults_to_quic_without_connection() {
    let url =
        parse_url("moqt://example.com/app#msf:moq-example--video").expect("URL を解釈できること");
    assert_eq!(
        resolve_transport(None, &url).expect("接続種別を解決できること"),
        Transport::Quic,
        "connection が無ければ既定は native QUIC であること"
    );
    assert_eq!(
        resolve_transport(Some(Transport::WtH2), &url).expect("接続種別を解決できること"),
        Transport::WtH2,
        "connection が無ければ明示がそのまま使われること"
    );
    // fragment が無い URL でも同じ
    let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
    assert_eq!(
        resolve_transport(None, &url).expect("接続種別を解決できること"),
        Transport::Quic,
        "fragment が無ければ既定は native QUIC であること"
    );

    assert_eq!(
        resolve_transport(Some(Transport::WtH3), &url).expect("接続種別を解決できること"),
        Transport::WtH3,
        "fragment が無ければ明示がそのまま使われること"
    );
}

/// `--transport auto` は `connection` の要求と両立する
///
/// `connection=q` は native QUIC を MUST で要求し、`connection=wt` は WebTransport を
/// MUST で要求する (draft-ietf-moq-msf-02 §11.1.1)。どちらも `auto` の候補集合を
/// その要求の範囲に狭めるだけで、`auto` 自体は拒否しない。
#[test]
fn resolve_transport_accepts_auto_with_connection_requirements() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
        .expect("URL を解釈できること");
    assert_eq!(
        resolve_transport(Some(Transport::Auto), &url).expect("auto を解決できること"),
        Transport::Auto,
        "connection=q でも auto を受け付けること"
    );

    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt")
        .expect("URL を解釈できること");
    assert_eq!(
        resolve_transport(Some(Transport::Auto), &url).expect("auto を解決できること"),
        Transport::Auto,
        "connection=wt でも auto を受け付けること"
    );

    let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
    assert_eq!(
        resolve_transport(Some(Transport::Auto), &url).expect("auto を解決できること"),
        Transport::Auto,
        "connection が無い場合も auto をそのまま返すこと"
    );
}

/// `auto` の候補集合は `connection` で決まる
///
/// `connection` が無い場合は QUIC を TCP より優先し、`connection=q` は native QUIC だけ、
/// `connection=wt` は `wt-h3` / `wt-h2` にする。
#[test]
fn candidate_transports_expands_auto() {
    let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
    let mut expected = vec![Transport::Quic];

    expected.push(Transport::WtH3);

    expected.push(Transport::Qmux);
    expected.push(Transport::WtH2);
    assert_eq!(
        candidate_transports(Transport::Auto, &url).expect("候補を展開できること"),
        expected,
        "connection が無い場合は QUIC、WebTransport over HTTP/3、QMux、\
         WebTransport over HTTP/2 の順に競争すること"
    );

    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
        .expect("URL を解釈できること");
    assert_eq!(
        candidate_transports(Transport::Auto, &url).expect("候補を展開できること"),
        vec![Transport::Quic],
        "connection=q は Native QUIC だけを候補にすること"
    );

    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt")
        .expect("URL を解釈できること");
    assert_eq!(
        candidate_transports(Transport::Auto, &url).expect("候補を展開できること"),
        vec![Transport::WtH3, Transport::WtH2],
        "connection=wt は wt-h3 / wt-h2 を候補にすること"
    );

    // 具体的なトランスポートは展開しない
    let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
    assert_eq!(
        candidate_transports(Transport::Qmux, &url).expect("候補を展開できること"),
        vec![Transport::Qmux],
        "具体的なトランスポートはそのまま 1 候補になること"
    );
}

/// `auto` でも `connection=q` と `connection=wt` の同時指定はエラーにする
#[test]
fn candidate_transports_rejects_conflicting_connections() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q&connection=wt")
        .expect("URL を解釈できること");
    let error = candidate_transports(Transport::Auto, &url)
        .expect_err("q と wt の同時指定はエラーになること");
    assert!(
        error.to_string().contains("cannot be used together"),
        "両立しないことが理由として分かること: {error}"
    );
}

/// `connection=q` と `connection=wt` の同時指定はエラーにする
///
/// 2 つの MUST が両立しないため、どちらかを選ぶことはできない。§11.1.1 の「複数指定は
/// union を処理する」は値域を対象とした規則であり、単一値の `connection` には当てはまらない。
#[test]
fn resolve_transport_rejects_conflicting_connections() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q&connection=wt")
        .expect("URL を解釈できること");
    let error = resolve_transport(None, &url).expect_err("q と wt の同時指定はエラーになること");
    assert!(
        error.contains("cannot be used together"),
        "両立しないことが理由として分かること: {error}"
    );
    assert!(
        resolve_transport(Some(Transport::Quic), &url).is_err(),
        "明示があっても q と wt の同時指定はエラーになること"
    );
}

/// 同じ `connection` の重複はエラーにせず、その接続種別を使う
///
/// 重複は同じ要求の反復であり、`q` と `wt` の併記 (両立しない) とは異なる。
#[test]
fn resolve_transport_accepts_duplicated_connection_values() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q&connection=q")
        .expect("URL を解釈できること");
    assert_eq!(
        resolve_transport(None, &url).expect("接続種別を解決できること"),
        Transport::Quic,
        "connection=q の重複は native QUIC になること"
    );

    let url =
        parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt&connection=wt")
            .expect("URL を解釈できること");

    assert_eq!(
        resolve_transport(None, &url).expect("接続種別を解決できること"),
        Transport::WtH3,
        "connection=wt の重複は WebTransport (既定 wt-h3) になること"
    );

    assert_eq!(
        resolve_transport(Some(Transport::WtH2), &url).expect("接続種別を解決できること"),
        Transport::WtH2,
        "重複していても整合する明示はそのまま使われること"
    );
}

/// `connection` の不正値はエラーにする
///
/// 値の検証は
/// [`shiguredo_moqt::msf::uri::MsfFragment::connection_types`] が行う。
#[test]
fn resolve_transport_rejects_invalid_connection_value() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=xx")
        .expect("URL を解釈できること");
    let error = resolve_transport(None, &url).expect_err("connection の不正値はエラーになること");
    assert!(
        error.contains("invalid connection parameter value"),
        "connection の値の検証エラーとして分かること: {error}"
    );
}

/// `--namespace` を指定した場合は §8.8 表現として解釈する
#[test]
fn resolve_namespace_uses_explicit_option() {
    let url = parse_url("moqt://example.com/app#msf:spam-egg--video")
        .expect("URL のパースに成功すること");
    let namespace = resolve_namespace(Some("moq-example"), &url).expect("解決に成功すること");
    assert_eq!(
        serialize_namespace(&namespace),
        "moq-example",
        "指定した namespace が msf fragment より優先されること"
    );
}

/// `--namespace` が無い場合は `--url` の msf fragment の namespace を使う
#[test]
fn resolve_namespace_falls_back_to_msf_fragment() {
    let url = parse_url("moqt://example.com/app#msf:spam-egg--video&cat=AQID")
        .expect("URL のパースに成功すること");
    let namespace = resolve_namespace(None, &url).expect("解決に成功すること");
    assert_eq!(serialize_namespace(&namespace), "spam-egg");
    assert_eq!(namespace.fields().len(), 2);
}

/// `--namespace` も msf fragment も無い場合はエラーになる
#[test]
fn resolve_namespace_requires_namespace_or_msf_fragment() {
    for text in [
        // fragment が無い
        "moqt://example.com/app",
        // msf 以外の fragment type
        "moqt://example.com/app#type:moq-example--video",
    ] {
        let url = parse_url(text).expect("URL のパースに成功すること");
        let err = resolve_namespace(None, &url).expect_err("エラーになること");
        assert!(
            err.contains("--namespace is required"),
            "ケース {text}: {err}"
        );
    }
}

/// msf fragment の namespace が 0 フィールドの場合はエラーになる
///
/// 0 フィールドの namespace は `--namespace` の空文字と同じく moq-pub / moq-sub が扱わない。
#[test]
fn resolve_namespace_rejects_msf_fragment_without_namespace_fields() {
    let url = parse_url("moqt://example.com/app#msf:--video").expect("URL のパースに成功すること");
    let err = resolve_namespace(None, &url).expect_err("エラーになること");
    assert!(err.contains("at least one field"), "エラー: {err}");
}

/// `--namespace` の空文字と §8.8 として不正な値はエラーになる
#[test]
fn resolve_namespace_rejects_invalid_explicit_option() {
    let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
    let err = resolve_namespace(Some(""), &url).expect_err("空文字はエラーになること");
    assert!(err.contains("must not be empty"), "エラー: {err}");
    let err = resolve_namespace(Some("moq/example"), &url)
        .expect_err("§8.8 として不正な値はエラーになること");
    assert!(err.contains("§8.8"), "エラー: {err}");
}

/// Debug 出力に実値が文字列としても十進のバイト列としても含まれないことを確認する
///
/// 失敗時に Debug 出力をそのまま出すと、漏えいした実値を CI のログへ書いてしまうため、
/// どの値が漏れたかだけを示す。空または 1 バイトの `secret` は無関係な長さ表示などと
/// 衝突するため検査しない。呼び出し側は 2 バイト以上の値を渡すこと。
///
/// URL を保持する型の Debug は root crate の `moqt_uri` でも実装しているため、同じ
/// 検査をこの crate のテストにも置く (root crate の test helper は依存先から使えない)。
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

/// MigrationTarget と ConnectParams の Debug も URL の秘匿を通ること
#[test]
fn migration_and_connect_params_debug_hide_url_secrets() {
    let token = [222u8, 173, 190, 239];
    let text = Base64::encode_string(&token);
    let fragment_value = format!("moq-example--video&cat={text}");
    let url = parse_url(&format!(
        "moqt://alice:s3cr3t@example.com/app?token=SECRETQUERY#msf:{fragment_value}"
    ))
    .expect("URL のパースに成功すること");
    let target = MigrationTarget {
        scope: MigrationScope::Session,
        url: url.clone(),
    };
    let debug = format!("{target:?}");
    assert_hidden(&debug, "userinfo", b"alice:s3cr3t");
    assert_hidden(&debug, "query の値", b"SECRETQUERY");
    assert_hidden(&debug, "fragment", fragment_value.as_bytes());
    assert_hidden(&debug, "cat トークンの Base64 表現", text.as_bytes());
    assert_hidden(&debug, "cat トークン", &token);

    let params = ConnectParams {
        url: &url,
        transport: Transport::Quic,
        cert: None,
        // 接続しないため検証の有無は結果に影響しない
        insecure: false,
        impl_name: "impl",
        max_filter_ranges: None,
        receive_datagrams: false,
        datagram_max_size: None,
        multipath: MultipathOptions::default(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let debug = format!("{params:?}");
    assert_hidden(&debug, "userinfo", b"alice:s3cr3t");
    assert_hidden(&debug, "query の値", b"SECRETQUERY");
    assert_hidden(&debug, "fragment", fragment_value.as_bytes());
    assert_hidden(&debug, "cat トークンの Base64 表現", text.as_bytes());
    assert_hidden(&debug, "cat トークン", &token);
    assert!(
        debug.contains("authority: \"example.com\""),
        "authority は表示すること: {debug}"
    );
}

/// IPv4 の接続先には IPv4 のローカルソケットを使う
#[test]
fn local_bind_addr_uses_ipv4_for_ipv4_remote() {
    let remote: std::net::SocketAddr = "127.0.0.1:4443"
        .parse()
        .expect("アドレスの解釈に成功すること");
    assert_eq!(
        local_bind_addr(remote),
        "0.0.0.0:0"
            .parse::<std::net::SocketAddr>()
            .expect("アドレスの解釈に成功すること")
    );
}

/// IPv6 の接続先には IPv6 のローカルソケットを使う
///
/// IPv4 ソケットから IPv6 宛に送信できないため、ファミリを合わせる。
#[test]
fn local_bind_addr_uses_ipv6_for_ipv6_remote() {
    let remote: std::net::SocketAddr = "[2001:db8::1]:4443"
        .parse()
        .expect("アドレスの解釈に成功すること");
    assert_eq!(
        local_bind_addr(remote),
        "[::]:0"
            .parse::<std::net::SocketAddr>()
            .expect("アドレスの解釈に成功すること")
    );
}

/// IP リテラルの authority は 1 件の列に解決され、既定ポートを補う
#[tokio::test]
async fn resolve_socket_addrs_defaults_ipv4_port_to_443() {
    let addrs = resolve_socket_addrs("127.0.0.1")
        .await
        .expect("解決に成功すること");
    assert_eq!(addrs.len(), 1);
    assert_eq!(addrs[0].to_string(), "127.0.0.1:443");
}

/// IP リテラルの authority は明示ポートを維持して 1 件の列に解決される
#[tokio::test]
async fn resolve_socket_addrs_keeps_explicit_port() {
    let addrs = resolve_socket_addrs("127.0.0.1:4443")
        .await
        .expect("解決に成功すること");
    assert_eq!(addrs.len(), 1);
    assert_eq!(addrs[0].to_string(), "127.0.0.1:4443");
}

/// IPv6 リテラルの authority は既定ポートを補って 1 件の列に解決される
#[tokio::test]
async fn resolve_socket_addrs_defaults_ipv6_port_to_443() {
    let addrs = resolve_socket_addrs("[::1]")
        .await
        .expect("解決に成功すること");
    assert_eq!(addrs.len(), 1);
    assert_eq!(addrs[0].to_string(), "[::1]:443");
}

/// ホスト名の authority は名前解決し、解決順のまま列にしてポートを補う
///
/// `localhost` は名前解決を必要とするため、`lookup_host` を通ることを固定する。
/// 解決するアドレスとその順序は環境に依存するため (IPv4 のみ / IPv6 のみ / 両方)、
/// 件数と順序は検証せず、解決した全アドレスがループバックであることだけを検証する。
#[tokio::test]
async fn resolve_socket_addrs_resolves_hostname() {
    let addrs = resolve_socket_addrs("localhost")
        .await
        .expect("解決に成功すること");
    assert!(!addrs.is_empty(), "localhost は 1 件以上に解決されること");
    for addr in &addrs {
        assert_eq!(addr.port(), 443);
        assert!(
            addr.ip().is_loopback(),
            "localhost はループバックに解決されること: {addr}"
        );
    }
}

/// 不正な authority は解決せず、QUIC 由来でないエラーになる
///
/// 利用者向けの表示に `QUIC:` を付けない設計方針を固定する。
#[tokio::test]
async fn resolve_socket_addrs_rejects_invalid_authority() {
    for authority in ["::1", "127.0.0.1:abc"] {
        let err = resolve_socket_addrs(authority)
            .await
            .expect_err("エラーになること");
        assert!(
            matches!(err, TransportError::InvalidAuthority(_)),
            "authority の解釈失敗として返ること: {err}"
        );
        assert!(
            !err.to_string().contains("QUIC"),
            "QUIC 由来の表示にならないこと: {err}"
        );
    }
}

/// 名前解決がタイムアウトで打ち切られる
///
/// resolver を「応答しない」future で置き換えてタイムアウト経路を決定的に検証する。
/// 本物の DNS (`example.invalid` など) は OS リゾルバの挙動 (即時の否定応答や
/// キャッシュ) に依存し、環境によってはタイムアウトより先に future が完成するため
/// タイムアウト経路が観測できず、テストが環境依存になってしまう。
/// `std::future::pending` はモックやスタブではなく、resolver が応答しないという
/// テストの前提をそのまま表す fixture である (応答を偽装しない)。
/// hanging future は 100ns のタイムアウトより早く完成しないため、タイムアウト経路が
/// 全環境で決定的に勝つ。
/// タイムアウト (`RESOLVE_TIMEOUT`) を超える前に解決が失敗すれば従来どおり
/// 解決に失敗することも [`resolve_socket_addrs_reports_resolution_failure`]
/// (`example.invalid` を使う) で固定する。
#[tokio::test]
async fn resolve_socket_addrs_times_out_when_resolver_does_not_answer() {
    let started = std::time::Instant::now();
    let authority = "example.invalid";
    // resolver が永遠に応答しない前提をそのまま表す fixture (応答の偽装はしない)
    let err = resolve_socket_addrs_with(authority, Duration::from_nanos(100), |_addr_text| {
        std::future::pending::<std::io::Result<std::vec::IntoIter<SocketAddr>>>()
    })
    .await
    .expect_err("タイムアウトでエラーになること");
    assert!(
        matches!(err, TransportError::ResolutionFailed(_)),
        "名前解決の失敗として返ること: {err}"
    );
    assert!(
        err.to_string().contains("name resolution timed out"),
        "打ち切りが理由として分かること: {err}"
    );
    assert!(
        err.to_string().contains("100ns"),
        "使ったタイムアウトが理由に含まれること: {err}"
    );
    assert!(
        err.to_string().contains(authority),
        "入力の authority が含まれること: {err}"
    );
    assert!(
        !err.to_string().contains("QUIC"),
        "QUIC 由来の表示にならないこと: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "タイムアウトで打ち切られること: {:?}",
        started.elapsed()
    );
}

/// タイムアウトを超えなければ名前解決の失敗はそのまま伝わる
///
/// 打ち切り以外の失敗の扱いがタイムアウトを包んでも変わらないことを固定する。
#[tokio::test]
async fn resolve_socket_addrs_reports_resolution_failure() {
    let err = resolve_socket_addrs_within("example.invalid", RESOLVE_TIMEOUT)
        .await
        .expect_err("名前解決に失敗すること");
    assert!(
        matches!(err, TransportError::ResolutionFailed(_)),
        "名前解決の失敗として返ること: {err}"
    );
    assert!(
        !err.to_string().contains("timed out"),
        "打ち切りではないことが理由に現れないこと: {err}"
    );
    assert!(
        err.to_string().contains("example.invalid"),
        "入力の authority が含まれること: {err}"
    );
}

/// 名前解決の結果は接続に成功するまで解決順に試される
///
/// I/O ハンドルを必要としない QUIC クライアントの接続で確かめる。IPv4 のみを
/// 待ち受ける QUIC サーバーを立て、解決に IPv6 が含まれていれば先頭の試行は失敗し、
/// 2 回目の試行で接続が確立する。IPv6 のアドレスが含まれない環境では 1 回目で
/// 確立するため、試行回数の期待値を環境に依存させない。
#[tokio::test]
async fn connect_with_fallback_tries_resolved_addrs_in_order() {
    // IPv4 のみを待ち受ける QUIC サーバーを立てる。`127.0.0.1` で bind し、
    // IPv6 では待ち受けないようにする。
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("自己署名証明書を生成できること");
    // クライアントは ALPN で MOQT_PROTOCOL を広告する。既定の `h3` のままだと
    // ハンドシェイクが HANDSHAKE_FAILURE で失敗する
    let tls = crate::quic::ServerTls {
        cert_der: certified.cert.der().to_vec(),
        key_der: certified.signing_key.serialize_der(),
        alpn: vec![MOQT_PROTOCOL.as_bytes().to_vec()],
    };
    let mut server = crate::quic::start_server(
        tls,
        "127.0.0.1:0"
            .parse()
            .expect("ワイルドカードアドレスのリテラルを解析できること"),
    )
    .await
    .expect("サーバーを起動できること");
    let port = server.local_addr().port();

    // 解決に IPv6 が含まれる環境では先頭の試行が失敗する。含まれない環境では 1 回で成功する
    let addrs = resolve_socket_addrs_within("localhost", RESOLVE_TIMEOUT)
        .await
        .expect("localhost を解決できること");
    let first_is_ipv6 = addrs.first().is_some_and(std::net::SocketAddr::is_ipv6);

    let server_task = tokio::spawn(async move {
        let connection = server.accept().await.expect("接続を受け付けられること");
        connection
            .remote_addr()
            .await
            .expect("接続元アドレスを取得できること")
            .ip()
    });
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&attempts);
    let authority = format!("localhost:{port}");
    let _connection = connect_with_fallback(&authority, move |addr| {
        let counted = std::sync::Arc::clone(&counted);
        async move {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
            crate::quic::connect(addr, "localhost", None, true, &MultipathOptions::default()).await
        }
    })
    .await
    .expect("IPv4 の待ち受けへ接続できること");
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        if first_is_ipv6 { 2 } else { 1 },
        "最初のアドレスが IPv6 のときだけ 2 回目の試行が行われること"
    );

    let accepted_ip = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("サーバーが接続を受け付けること")
        .expect("サーバータスクがパニックしないこと");
    assert_eq!(
        accepted_ip,
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        "IPv4 の待ち受けで接続を受け付けること"
    );
}

/// `cert` と `insecure` の同時指定は接続の前にエラーになる
///
/// どちらを優先するかを決められないため、名前解決や接続を試みずに拒否する。
/// `cert` のパスは読み取りまで進まないことを、存在しないパスでも同じエラーになる
/// ことで確かめる。
#[tokio::test]
async fn connect_rejects_cert_and_insecure_together() {
    let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
    let params = ConnectParams {
        url: &url,
        transport: Transport::Quic,
        cert: Some("/nonexistent/ca.pem"),
        insecure: true,
        impl_name: "test-client",
        max_filter_ranges: None,
        receive_datagrams: false,
        datagram_max_size: None,
        multipath: MultipathOptions::default(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let monitor = tokio_metrics::TaskMonitor::new();
    let error = match connect(&params, &monitor).await {
        Ok(_) => panic!("cert と insecure の同時指定はエラーになること"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "設定の矛盾として返ること: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("cert") && message.contains("insecure"),
        "どちらも指定できないことを示すこと: {message}"
    );
}

/// Multipath を無効にしたまま Multipath 固有の設定を渡すと接続前にエラーになること
///
/// 設定が無視されたと誤解しないよう、mode が Off のときは既定以外の値を拒否する。
#[tokio::test]
async fn connect_rejects_multipath_settings_with_off_mode() {
    let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
    let params = ConnectParams {
        url: &url,
        transport: Transport::Quic,
        cert: None,
        insecure: false,
        impl_name: "test-client",
        max_filter_ranges: None,
        receive_datagrams: false,
        datagram_max_size: None,
        multipath: MultipathOptions {
            keep_alive_interval: Some(Duration::from_secs(10)),
            ..MultipathOptions::default()
        },
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let monitor = tokio_metrics::TaskMonitor::new();
    let error = match connect(&params, &monitor).await {
        Ok(_) => panic!("mode が Off の Multipath 設定はエラーになること"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "設定の矛盾として返ること: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("multipath") && message.contains("off"),
        "mode が必要であることを示すこと: {message}"
    );
}

/// Windows では Multipath を提供しないため接続前にエラーになること
#[cfg(windows)]
#[tokio::test]
async fn connect_rejects_multipath_when_unavailable() {
    let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
    let params = ConnectParams {
        url: &url,
        transport: Transport::Quic,
        cert: None,
        insecure: false,
        impl_name: "test-client",
        max_filter_ranges: None,
        receive_datagrams: false,
        datagram_max_size: None,
        multipath: MultipathOptions {
            mode: crate::multipath::MultipathMode::Handover,
            ..MultipathOptions::default()
        },
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let monitor = tokio_metrics::TaskMonitor::new();
    let error = match connect(&params, &monitor).await {
        Ok(_) => panic!("Windows では Multipath がエラーになること"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::Unsupported(_)),
        "未対応として返ること: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("multipath QUIC is not supported on Windows"),
        "Windows では Multipath を利用できないことを示すこと: {message}"
    );
}

/// Multipath は native QUIC 以外の経路では指定できないこと
#[tokio::test]
async fn connect_rejects_multipath_for_non_quic_transport() {
    let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
    let params = ConnectParams {
        url: &url,
        transport: Transport::WtH2,
        cert: None,
        insecure: false,
        impl_name: "test-client",
        max_filter_ranges: None,
        receive_datagrams: false,
        datagram_max_size: None,
        multipath: MultipathOptions {
            mode: crate::multipath::MultipathMode::Handover,
            ..MultipathOptions::default()
        },
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let monitor = tokio_metrics::TaskMonitor::new();
    let error = match connect(&params, &monitor).await {
        Ok(_) => panic!("WebTransport 経路の Multipath はエラーになること"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::Unsupported(_)),
        "未対応として返ること: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("--transport quic"),
        "native QUIC が必要であることを示すこと: {message}"
    );
}

/// 範囲外の Multipath 設定は接続前にエラーになること
#[tokio::test]
async fn connect_rejects_invalid_multipath_options() {
    let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
    let params = ConnectParams {
        url: &url,
        transport: Transport::Quic,
        cert: None,
        insecure: false,
        impl_name: "test-client",
        max_filter_ranges: None,
        receive_datagrams: false,
        datagram_max_size: None,
        multipath: MultipathOptions {
            mode: crate::multipath::MultipathMode::Handover,
            max_paths: 0,
            ..MultipathOptions::default()
        },
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let monitor = tokio_metrics::TaskMonitor::new();
    let error = match connect(&params, &monitor).await {
        Ok(_) => panic!("範囲外の Multipath 設定はエラーになること"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "設定の誤りとして返ること: {error:?}"
    );
    assert!(
        error.to_string().contains("max_paths"),
        "誤りのある設定を示すこと: {error}"
    );
}

/// QUIC が確立した後に MOQT SETUP が失敗しても、次のアドレスには接続しない
#[tokio::test]
async fn connect_does_not_fall_back_after_setup_fails() {
    use crate::peer_harness::TestPeerServer;

    tokio::time::timeout(Duration::from_secs(10), async {
        let mut first = TestPeerServer::start()
            .await
            .expect("最初の QUIC サーバーを起動できること");
        let mut fallback = TestPeerServer::start()
            .await
            .expect("次の QUIC サーバーを起動できること");
        // DNS や IPv6 の有無に依存せず、実際に応答できる 2 つの接続先を順序付きで用意する。
        let addrs = [first.local_addr(), fallback.local_addr()];
        let url = parse_url(&format!("moqt://localhost:{}", addrs[0].port()))
            .expect("接続先 URL を解釈できること");
        let params = ConnectParams {
            url: &url,
            transport: Transport::Quic,
            cert: None,
            // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
            insecure: true,
            impl_name: "test-client",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions::default(),
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let monitor = tokio_metrics::TaskMonitor::new();

        tokio::join!(
            async {
                let mut peer = first
                    .accept()
                    .await
                    .expect("最初の QUIC 接続を受理できること");
                // SETUP の Type (0x2F00) だけを送り、Length と本文を欠いたまま FIN で
                // 終端する。先頭 varint は SETUP の Type が stream type を兼ねる。
                let mut setup_type = Vec::new();
                shiguredo_moqt::varint::encode(
                    shiguredo_moqt::stream::SETUP_STREAM_TYPE,
                    &mut setup_type,
                );
                peer.send_control_stream_head(setup_type)
                    .await
                    .expect("SETUP の Type を送信できること");
                peer.finish_control_stream()
                    .await
                    .expect("SETUP の続きを送らずに制御ストリームを終端できること");
                // クライアントが MOQT の終了コードを送るまでサーバーを生かしておく。
                assert_eq!(
                    peer.recv_close_code()
                        .await
                        .expect("終了コードを観測できること"),
                    shiguredo_moqt::error::SESSION_CLOSED_CONTROL_STREAM,
                    "SETUP を受け取る前の制御ストリーム終了として扱うこと"
                );
            },
            async {
                // 次のアドレスへの接続を受け付けながらエラーを待つ。誤って試行すると、
                // SETUP の応答を待つ前に QUIC 接続を受理できるため、不在確認用の sleep は不要。
                tokio::select! {
                    result = connect_resolved(&params, &monitor, &addrs) => {
                        let error = result.err().expect("最初の SETUP の失敗を返すこと");
                        assert!(
                            error.to_string().contains("control stream closed before SETUP"),
                            "最初の SETUP のエラーを保持すること: {error}"
                        );
                    }
                    _ = fallback.accept() => panic!("次の QUIC サーバーには接続しないこと"),
                }
            },
        );
    })
    .await
    .expect("SETUP の失敗と切断の観測が制限時間内に完了すること");
}

/// `Transport::Auto` は QUIC が確立できないとき QMux にフォールバックする
///
/// QUIC の待ち受けを置かず、TCP + TLS + QMux のサーバーだけを立てる。Auto の候補は
/// native QUIC を先に試すため、QUIC の試行が確立しない間に QMux の試行が始まり、
/// QMux が勝者になる。SETUP まで交換できたことを実接続で確認する。
#[tokio::test]
async fn connect_auto_falls_back_to_qmux() {
    use crate::peer_harness::QmuxTestPeerServer;

    tokio::time::timeout(Duration::from_secs(10), async {
        let mut server = QmuxTestPeerServer::start()
            .await
            .expect("QMux のテストサーバーを起動できること");
        let addr = server.local_addr();
        let url = parse_url(&format!("moqt://127.0.0.1:{}", addr.port()))
            .expect("接続先 URL を解釈できること");
        let params = ConnectParams {
            url: &url,
            transport: Transport::Auto,
            cert: None,
            // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
            insecure: true,
            impl_name: "test-client",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions::default(),
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let monitor = tokio_metrics::TaskMonitor::new();

        // QUIC の待ち受けは無い。QMux のサーバーは TCP で待ち受け、Auto の QMux 試行を
        // 受理して SETUP を交換する
        let (connected, ()) = tokio::join!(connect(&params, &monitor), async {
            let mut peer = server.accept().await.expect("QMux 接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
        },);
        connected.expect("QMux 経由で接続できること");
    })
    .await
    .expect("Auto のフォールバックが制限時間内に完了すること");
}

/// すべての接続先が失敗した場合は最後の失敗を返す
///
/// どのアドレスでも接続が確立しない場合に、試行を繰り返したうえで最後の失敗が
/// 呼び出し元へ伝わることを固定する。`127.0.0.1:9` (discard) は待ち受けが無い前提とする。
#[tokio::test]
async fn connect_with_fallback_returns_last_failure() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&attempts);
    let error: TransportError = connect_with_fallback("127.0.0.1:9", move |_addr| {
        let counted = std::sync::Arc::clone(&counted);
        async move {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<(), TransportError>(TransportError::Quic("connection failed".to_string()))
        }
    })
    .await
    .expect_err("すべて失敗した場合はエラーになること");
    assert!(
        matches!(error, TransportError::Quic(_)),
        "最後の失敗が返ること: {error}"
    );
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "IP リテラルは 1 件に解決されるため 1 回だけ試行すること"
    );
}

/// タイムアウトが十分長ければ IP リテラルとホスト名の解決は従来どおり成功する
///
/// タイムアウトを包んでも成功経路が変わらないことを固定する。
#[tokio::test]
async fn resolve_socket_addrs_succeeds_within_timeout() {
    let ipv4 = resolve_socket_addrs_within("127.0.0.1", RESOLVE_TIMEOUT)
        .await
        .expect("IP リテラルの解決に成功すること");
    assert_eq!(ipv4.len(), 1);
    assert_eq!(ipv4[0].to_string(), "127.0.0.1:443");

    let hostname = resolve_socket_addrs_within("localhost", RESOLVE_TIMEOUT)
        .await
        .expect("ホスト名の解決に成功すること");
    assert!(
        !hostname.is_empty(),
        "localhost は 1 件以上に解決されること"
    );
    assert!(
        hostname.iter().all(|addr| addr.ip().is_loopback()),
        "localhost はループバックに解決されること: {hostname:?}"
    );
}

/// トランスポート種別に依存しない失敗の表示に `QUIC:` を付けない
#[test]
fn transport_error_display_omits_quic_prefix() {
    // 実際に authority_parts / resolve_failed が生成するメッセージで確認する
    let invalid = authority_parts(":4443").expect_err("エラーになること");
    assert_eq!(
        invalid.to_string(),
        "invalid server address ':4443': empty host"
    );

    let resolve = resolve_failed("relay.invalid", "no address");
    assert!(
        matches!(resolve, TransportError::ResolutionFailed(_)),
        "名前解決の失敗として返ること: {resolve}"
    );
    assert_eq!(
        resolve.to_string(),
        "failed to resolve 'relay.invalid': no address"
    );
}

/// Timeout 0 はローカル既定値を使い、通常の Timeout はそのまま期限にすること
#[test]
fn migration_deadline_uses_timeout_and_local_default() {
    let base = Instant::now();
    let deadline = MigrationDeadline::after_goaway(base, 5000);
    assert!(!deadline.uses_local_default());
    assert_eq!(
        deadline.remaining_at(base + Duration::from_secs(1)),
        Duration::from_secs(4)
    );
    assert!(deadline.expired_at(base + Duration::from_secs(5)));
    assert!(!deadline.expired_at(base + Duration::from_millis(4999)));

    let no_timeout = MigrationDeadline::after_goaway(base, 0);
    assert!(no_timeout.uses_local_default());
    assert_eq!(
        no_timeout.remaining_at(base),
        MigrationDeadline::DEFAULT_TIMEOUT
    );
}

/// 再試行の待ち時間は指数で増え、上限と jitter の範囲に収まること
#[test]
fn retry_policy_grows_and_caps() {
    let policy = RetryPolicy {
        initial_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(800),
    };
    let first = policy.delay(0);
    assert!(
        first >= Duration::from_millis(100) && first <= Duration::from_millis(125),
        "初回は 100ms から jitter の範囲に収まること: {first:?}"
    );
    let late = policy.delay(20);
    assert!(
        late >= Duration::from_millis(800) && late <= Duration::from_millis(1000),
        "上限と jitter の範囲に収まること: {late:?}"
    );
}

/// 時間窓内の移行回数を制限すること
#[test]
fn migration_limiter_enforces_the_window() {
    let base = Instant::now();
    let mut limiter = MigrationLimiter::new(Duration::from_secs(10), 2);
    assert!(limiter.check_and_record(base));
    assert!(limiter.check_and_record(base + Duration::from_secs(1)));
    assert!(
        !limiter.check_and_record(base + Duration::from_secs(2)),
        "窓内の上限を超えたら拒否すること"
    );
    assert!(
        limiter.check_and_record(base + Duration::from_secs(11)),
        "窓の外に出た記録は捨てること"
    );
}

/// request stream の GOAWAY でも URI を解釈し、scope を区別すること
#[test]
fn migration_target_reports_request_scope() {
    let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
    let target = migration_target(b"moqt://other.example/live", Some(7), &current)
        .expect("判断に成功すること")
        .expect("移行先があること");
    assert_eq!(target.scope, MigrationScope::Request(7));
    assert_eq!(target.url.authority, "other.example");
    assert!(
        target.url.cat_tokens.is_empty(),
        "別 origin へトークンを引き継がないこと"
    );
}

/// New Session URI が空のときは現在の URL を再利用すること
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は「URI が 0 バイトなら現在の URI を
/// 再利用する」と定める。
#[test]
fn migration_target_empty_uri_reuses_current_url() {
    let current =
        parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
            .expect("現在の URL をパースできること");
    let target = migration_target(&[], None, &current)
        .expect("判断に失敗しないこと")
        .expect("移行先があること");
    assert_eq!(target.scope, MigrationScope::Session);
    assert_eq!(target.url.authority, current.authority);
    assert_eq!(target.url.path, current.path);
    assert_eq!(target.url.cat_tokens, current.cat_tokens);
}

/// 同一 origin の New Session URI で cat が無いときは元のトークンを引き継ぐこと
///
/// draft-ietf-moq-msf-02 §11.5.3 は track に紐づくトークンを同じ track の制御
/// メッセージへ載せる MUST を課すため、移行先でも載せ続ける必要がある。
#[test]
fn migration_target_same_origin_uri_without_cat_carries_tokens() {
    let current =
        parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
            .expect("現在の URL をパースできること");
    let target = migration_target(
        b"moqt://relay.example:443/other#msf:moq-example--video",
        None,
        &current,
    )
    .expect("判断に失敗しないこと")
    .expect("移行先があること");
    assert_eq!(target.url.authority, "relay.example:443");
    assert_eq!(target.url.path, "/other");
    assert_eq!(
        target.url.cat_tokens, current.cat_tokens,
        "同一 origin なら移行先に cat が無くても元のトークンを引き継ぐこと"
    );
}

/// 別 origin の New Session URI には cat を引き継がないこと
///
/// 移行先が別ホストのときは認可トークンを送らない。移行先で別途取得する
/// (draft-ietf-moq-msf-02 §11.5.4)。
#[test]
fn migration_target_different_origin_does_not_carry_tokens() {
    let current =
        parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
            .expect("現在の URL をパースできること");
    let target = migration_target(
        b"moqt://other.example:443/live#msf:moq-example--video",
        None,
        &current,
    )
    .expect("判断に失敗しないこと")
    .expect("移行先があること");
    assert_eq!(target.url.authority, "other.example:443");
    assert!(
        target.url.cat_tokens.is_empty(),
        "別 origin へ認可トークンを送らないこと"
    );
}

/// New Session URI の fragment に cat があるときはそちらを使うこと
#[test]
fn migration_target_uri_with_cat_uses_its_own_tokens() {
    let current =
        parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
            .expect("現在の URL をパースできること");
    let target = migration_target(
        b"moqt://other.example:443/live#msf:moq-example--video&cat=WFla",
        None,
        &current,
    )
    .expect("判断に失敗しないこと")
    .expect("移行先があること");
    assert_eq!(target.url.cat_tokens, vec![b"XYZ".to_vec()]);
}

/// UTF-8 でない New Session URI はエラーにすること
#[test]
fn migration_target_non_utf8_uri_is_rejected() {
    let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
    let err = migration_target(&[0xff, 0xfe], None, &current).expect_err("エラーになること");
    assert!(
        err.to_string().contains("not UTF-8"),
        "UTF-8 でない URI として報告すること: {err}"
    );
}

/// request stream の GOAWAY で URI が不正なら session を維持できるよう None にすること
#[test]
fn migration_target_keeps_session_for_invalid_request_uri() {
    let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
    let target = migration_target(b"https://other.example/live", Some(7), &current)
        .expect("request 単位移行ではエラーにしないこと");
    assert!(target.is_none(), "session を維持すること");
}

/// New Session URI の解析エラーは URI の実値を含まない
///
/// New Session URI は peer が供給し、query / fragment に認可トークンを含み得る
/// (draft-ietf-moq-msf-02 §11.5.2)。エラーはログに出るため実値を含めない。
#[test]
fn migration_target_errors_do_not_include_uri() {
    let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
    for uri in [
        "moqt://other.example/live?token=SECRETVALUE#badvalue",
        "moqt://other.example/live#msf:ns--track&cat=SECRETVALUE!",
    ] {
        let err = migration_target(uri.as_bytes(), None, &current)
            .expect_err("session 単位の移行ではエラーにすること");
        let message = err.to_string();
        assert!(
            !message.contains("SECRETVALUE"),
            "実値を含めないこと: {message}"
        );
    }

    // userinfo を含む移行先は拒否し、ユーザー名とパスワードを保持・表示しない
    let err = migration_target(b"moqt://alice:s3cr3t@other.example/live", None, &current)
        .expect_err("userinfo を含む移行先は拒否すること");
    let message = err.to_string();
    assert!(
        !message.contains("alice") && !message.contains("s3cr3t"),
        "userinfo を含めないこと: {message}"
    );
    // request 単位移行では session を維持する
    let target = migration_target(b"moqt://alice:s3cr3t@other.example/live", Some(7), &current)
        .expect("request 単位移行ではエラーにしないこと");
    assert!(target.is_none(), "session を維持すること");
}

/// 再試行可能な接続エラーの分類が仕様どおりであること
#[test]
fn retryable_connect_errors_are_classified() {
    assert!(!is_retryable_connect_error(
        &TransportError::InvalidAuthority("invalid".to_string())
    ));
    assert!(is_retryable_connect_error(
        &TransportError::ResolutionFailed("temporary".to_string())
    ));
    assert!(is_retryable_connect_error(
        &TransportError::ConnectionClosed
    ));
    assert!(!is_retryable_connect_error(
        &TransportError::ConnectFailed { status: Some(401) }
    ));
    assert!(is_retryable_connect_error(&TransportError::ConnectFailed {
        status: Some(503)
    }));
    assert!(!is_retryable_connect_error(
        &TransportError::ProtocolNegotiationFailed { error_code: 0 }
    ));
    assert!(!is_retryable_connect_error(&TransportError::InvalidState(
        "no common WebTransport draft version".to_string()
    )));
}

/// ログ用サニタイズが printable ASCII 以外をエスケープし、通常の ASCII を残すこと
#[test]
fn sanitize_for_log_escapes_untrusted_characters() {
    assert_eq!(super::sanitize_for_log("hello world"), "hello world");
    // ESC (0x1B) / タブ (0x09) / DEL (0x7F)
    assert_eq!(
        super::sanitize_for_log("\u{1b}[31m\t\u{7f}"),
        "\\x1B[31m\\x09\\x7F"
    );
    // Latin-1 は \xNN、それ以外の Unicode は \u{...}
    assert_eq!(super::sanitize_for_log("é"), "\\xE9");
    assert_eq!(super::sanitize_for_log("あ"), "\\u{3042}");
}
