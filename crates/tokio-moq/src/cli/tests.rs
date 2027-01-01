//! 接続オプションの CLI パースの単体テスト
//!
//! publisher / subscriber の各バイナリが共有する `--url` / `--transport` / `--cert` /
//! `--insecure` / `--multipath*` / `--namespace` の解析を検証する。`--help` / `--version` と
//! アプリ固有のオプションは各バイナリ側のテストで検証する。

use super::*;

use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::name;

use crate::multipath::{
    AckPathPolicy, CongestionControl, DataScheduler, ExplicitPath, InterfaceFilter, LossDetection,
    MultipathMode, RetransmissionPolicy,
};

/// テスト用の必須引数
const BASE_ARGS: &[&str] = &[
    "--url",
    "moqt://127.0.0.1:4443",
    "--namespace",
    "moq-example",
];

/// テストで確認する共有オプションの解析結果
struct ParsedConfig {
    transport: Transport,
    multipath: MultipathOptions,
    namespace: TrackNamespace,
}

/// 接続オプションと namespace を解析する
fn parse_args(args: &[&str]) -> noargs::Result<ParsedConfig> {
    let mut argv = vec!["tokio-moq".to_string()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let mut raw = noargs::RawArgs::new(argv.into_iter());
    let options = parse_connection_options(&mut raw)?;
    let namespace = parse_namespace(&mut raw, &options.url)?;
    Ok(ParsedConfig {
        transport: options.transport,
        multipath: options.multipath,
        namespace,
    })
}

/// `--url` の `msf` fragment に `connection` が無いときの `--transport` の既定は `quic` である
///
/// 接続種別の指定が無いときの既定は native QUIC である。
#[test]
fn transport_defaults_to_quic() {
    let config = parse_args(BASE_ARGS).expect("オプションの解析に成功すること");
    assert_eq!(
        config.transport,
        Transport::Quic,
        "既定は QUIC 直接接続であること"
    );
}

/// `--transport` を省略した場合は `--url` の `msf` fragment の `connection` を使う
///
/// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) の `connection` は client に
/// 接続種別を MUST で指定する (`q` は native QUIC、`wt` は WebTransport)。`wt` は WebTransport の
/// 実装を指定しないため `wt-h3` を既定にする。
#[test]
fn transport_follows_the_msf_fragment_connection() {
    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=wt",
    ];

    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        config.transport,
        Transport::WtH3,
        "connection=wt は WebTransport (既定 wt-h3) になること"
    );

    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=q",
    ];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        config.transport,
        Transport::Quic,
        "connection=q は native QUIC になること"
    );
}

/// `--transport qmux` は QMux 経路になる
///
/// QMux は MSF fragment の `connection` に対応する値を持たない (native QUIC でも
/// WebTransport でもない) ため、fragment が接続種別を指定していないときだけ選べる。
#[test]
fn transport_accepts_explicit_qmux() {
    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video",
        "--transport",
        "qmux",
    ];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        config.transport,
        Transport::Qmux,
        "--transport qmux がそのまま使われること"
    );
}

/// `--transport auto` は Happy Eyeballs v3 の自動選択になる
#[test]
fn transport_accepts_explicit_auto() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--transport", "auto"]);
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        config.transport,
        Transport::Auto,
        "--transport auto がそのまま使われること"
    );
}

/// `--transport auto` は `connection` の要求とも両立する
#[test]
fn transport_accepts_auto_with_connection_requirement() {
    for connection in ["q", "wt"] {
        let url = format!("moqt://127.0.0.1:4443#msf:spam-egg--video&connection={connection}");
        let args = [
            "--url",
            url.as_str(),
            "--namespace",
            "moq-example",
            "--transport",
            "auto",
        ];
        let config = parse_args(&args).expect("オプションの解析に成功すること");
        assert_eq!(
            config.transport,
            Transport::Auto,
            "connection={connection} と --transport auto は両立すること"
        );
    }
}

/// `connection=wt` と整合する `--transport` の明示はそのまま使う
///
/// `wt` は WebTransport の接続種別であり、実装 (HTTP/3 / HTTP/2) は `--transport` で選べる。
#[test]
fn transport_accepts_explicit_webtransport_with_fragment() {
    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=wt",
        "--transport",
        "wt-h2",
    ];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        config.transport,
        Transport::WtH2,
        "connection=wt と --transport wt-h2 は整合し、明示が使われること"
    );
}

/// `connection` と矛盾する `--transport` はエラーにする
///
/// `connection` は接続種別を MUST で指定するため、`--transport` で上書きできない。
#[test]
fn transport_rejects_explicit_conflicting_with_fragment() {
    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=wt",
        "--transport",
        "quic",
    ];
    let Err(error) = parse_args(&args) else {
        panic!("connection=wt と --transport quic はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("connection=wt"),
        "矛盾した fragment が理由として分かること: {error:?}"
    );

    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=q",
        "--transport",
        "wt-h3",
    ];
    let Err(error) = parse_args(&args) else {
        panic!("connection=q と --transport wt-h3 はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("connection=q"),
        "矛盾した fragment が理由として分かること: {error:?}"
    );
}

/// `connection=q` と `connection=wt` の同時指定はエラーにする
///
/// 2 つの MUST が両立しないため、どちらかを選ぶことはできない。
#[test]
fn transport_rejects_conflicting_connections() {
    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=q&connection=wt",
    ];
    let Err(error) = parse_args(&args) else {
        panic!("q と wt の同時指定はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("cannot be used together"),
        "両立しないことが理由として分かること: {error:?}"
    );
}

/// `connection` の不正値はエラーにする
///
/// 値の検証は `MsfFragment::connection_types` に任せる。
#[test]
fn transport_rejects_invalid_connection_value() {
    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=xx",
    ];
    let Err(error) = parse_args(&args) else {
        panic!("connection の不正値はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("invalid connection parameter value"),
        "connection の値の検証エラーとして分かること: {error:?}"
    );
}

/// `--namespace` に指定した値が設定に入る
#[test]
fn namespace_uses_the_explicit_option() {
    let config = parse_args(BASE_ARGS).expect("オプションの解析に成功すること");
    assert_eq!(
        name::serialize_namespace(&config.namespace),
        "moq-example",
        "指定した namespace が使われること"
    );
}

/// `--namespace` を省略した場合は `--url` の `msf` fragment の namespace を使う
///
/// 以前は `kaki` を既定値にしていたため、指定を忘れると `kaki` を購読していた。
/// 現在は `--url` の `msf` fragment から取り、どちらにも無い場合はエラーにする。
#[test]
fn namespace_falls_back_to_the_msf_fragment() {
    let args = ["--url", "moqt://127.0.0.1:4443#msf:spam-egg--video"];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        name::serialize_namespace(&config.namespace),
        "spam-egg",
        "msf fragment の namespace が使われること"
    );
    assert_eq!(
        config.namespace.fields().len(),
        2,
        "#msf:spam-egg--video の '-' が namespace フィールドの区切りになること"
    );

    // MSF URI の track-identifier は URI 層の `%XX` をデータバイトとしてデコードするため、
    // `%2D` は区切りではなく 1 フィールドの `-` になる
    let args = ["--url", "moqt://127.0.0.1:4443#msf:spam%2Degg--video"];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        config.namespace.fields().to_vec(),
        vec![b"spam-egg".to_vec()],
        "'%2D' がリテラルの '-' として 1 フィールドになること"
    );
}

/// `--namespace` と `msf` fragment の両方がある場合は `--namespace` を使う
#[test]
fn namespace_option_overrides_the_msf_fragment() {
    let args = [
        "--url",
        "moqt://127.0.0.1:4443#msf:spam-egg--video",
        "--namespace",
        "moq-example",
    ];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        name::serialize_namespace(&config.namespace),
        "moq-example",
        "指定した namespace が msf fragment より優先されること"
    );
}

/// `--namespace` も `msf` fragment も無い場合はエラーになる
#[test]
fn namespace_is_required_without_msf_fragment() {
    for url in [
        // fragment が無い
        "moqt://127.0.0.1:4443",
        // msf 以外の fragment type
        "moqt://127.0.0.1:4443#type:moq-example--video",
        // msf fragment の namespace が 0 フィールド
        "moqt://127.0.0.1:4443#msf:--video",
    ] {
        let args = ["--url", url];
        assert!(
            parse_args(&args).is_err(),
            "namespace を解決できない場合はエラーになること: {url}"
        );
    }
}

/// `--namespace` の空文字はエラーになる
///
/// 空文字は §8.8 では 0 フィールドの namespace になるが、example は 1 つ以上のフィールドを
/// 持つ namespace を扱うため、CLI の時点で拒否する。
#[test]
fn namespace_rejects_empty_value() {
    let args = ["--url", "moqt://127.0.0.1:4443", "--namespace", ""];
    assert!(
        parse_args(&args).is_err(),
        "空の namespace はエラーになること"
    );
}

/// `--namespace` は §8.8 表現として解釈し、`-` を namespace フィールドの区切りにする
///
/// `-` は区切りなので、フィールド内のリテラルな `-` は `.2d` として書く。
#[test]
fn namespace_uses_the_section_8_8_form() {
    let args = ["--url", "moqt://127.0.0.1:4443", "--namespace", "spam-egg"];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        name::serialize_namespace(&config.namespace),
        "spam-egg",
        "'-' が区切りとして往復すること"
    );
    assert_eq!(
        config.namespace.fields().len(),
        2,
        "'spam-egg' は 2 フィールドになること"
    );

    let args = [
        "--url",
        "moqt://127.0.0.1:4443",
        "--namespace",
        "spam.2degg",
    ];
    let config = parse_args(&args).expect("オプションの解析に成功すること");
    assert_eq!(
        config.namespace.fields().to_vec(),
        vec![b"spam-egg".to_vec()],
        "'.2d' がリテラルの '-' として 1 フィールドになること"
    );
}

/// §8.8 として不正な `--namespace` はエラーになる
///
/// `/` はリテラル表現できないため `.2f` として書く必要があり、裸のままだとエラーになる。
#[test]
fn namespace_rejects_non_canonical_values() {
    for value in [
        // リテラル表現できないバイト
        "moq/example",
        // 連続ハイフンによる空フィールド
        "moq--example",
        // 先頭 / 末尾のハイフンによる空フィールド
        "-moq",
        "moq-",
        // リテラル表現可能バイトの hex 化
        ".61",
        // 大文字 hex
        "moq.2Et",
    ] {
        let args = ["--url", "moqt://127.0.0.1:4443", "--namespace", value];
        assert!(
            parse_args(&args).is_err(),
            "§8.8 として不正な値はエラーになること: {value}"
        );
    }
}

/// Multipath の既定が無効であること
#[test]
fn multipath_defaults_to_off() {
    let config = parse_args(BASE_ARGS).expect("パースできること");
    assert_eq!(config.multipath.mode, MultipathMode::Off);
    assert_eq!(config.multipath.interface_filter, InterfaceFilter::All);
    assert_eq!(config.multipath.max_paths, 2);
    assert_eq!(config.multipath.initial_max_path_id, 4);
    assert_eq!(config.multipath.max_concurrent_validations, 4);
    assert!(config.multipath.network_monitor_interval.is_none());
    assert!(config.multipath.keep_alive_interval.is_none());
    assert!(config.multipath.data_scheduler.is_none());
    assert!(config.multipath.ack_path.is_none());
    assert!(config.multipath.retransmission.is_none());
    assert!(config.multipath.loss_detection.is_none());
    assert!(config.multipath.congestion_control.is_none());
}

/// Multipath の付随オプションは、未指定と明示的な `off` の両方で拒否すること
#[test]
fn multipath_options_require_the_mode() {
    for mode_args in [&[][..], &["--multipath", "off"][..]] {
        for (option, value) in [
            ("--multipath-max-paths", "3"),
            ("--multipath-initial-max-path-id", "8"),
            ("--multipath-max-concurrent-validations", "2"),
            ("--multipath-data-scheduler", "redundant"),
            ("--multipath-redundant-paths", "3"),
            ("--multipath-ack-path", "sticky"),
            ("--multipath-retransmission", "cross-path-immediate"),
            ("--multipath-loss-detection", "rfc9002"),
            ("--multipath-loss-detection", "tolerant"),
            ("--multipath-congestion-control", "bbrv3"),
        ] {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(mode_args);
            args.extend_from_slice(&[option, value]);
            let error = parse_args(&args)
                .err()
                .expect("Multipath が無効な場合は付随オプションを拒否すること");
            let message = format!("{error:?}");
            assert!(
                message.contains("require --multipath <handover|aggregate|backup>"),
                "{option} は有効なモードの指定が必要であることを示すこと: {message}"
            );
        }
    }
}

/// スケジューラーと再送方針の各値を独立に設定へ反映すること
#[cfg(not(windows))]
#[test]
fn multipath_scheduler_options_are_independent() {
    let parse = |option, value| {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "aggregate", option, value]);
        parse_args(&args).expect("パースできること").multipath
    };
    for (value, expected) in [
        ("min-rtt", DataScheduler::MinRtt),
        ("min-completion-time", DataScheduler::MinCompletionTime),
        ("blest-like", DataScheduler::BlestLike),
        ("round-robin", DataScheduler::RoundRobin),
        ("rate-aware", DataScheduler::RateAware),
        ("weighted-round-robin", DataScheduler::WeightedRoundRobin),
        (
            "weighted-round-robin-delivery-rate",
            DataScheduler::WeightedRoundRobinDeliveryRate,
        ),
        ("blest", DataScheduler::Blest),
        ("redundant", DataScheduler::Redundant { max_paths: 2 }),
    ] {
        let options = parse("--multipath-data-scheduler", value);
        assert_eq!(options.data_scheduler, Some(expected), "入力値: {value}");
        assert!(
            options.ack_path.is_none(),
            "ACK 返送パスの既定を維持すること"
        );
        assert!(options.retransmission.is_none(), "再送の既定を維持すること");
    }
    for (value, expected) in [
        (
            "same-path-then-cross-path",
            RetransmissionPolicy::SamePathThenCrossPath,
        ),
        (
            "cross-path-immediate",
            RetransmissionPolicy::CrossPathImmediate,
        ),
        (
            "earliest-recovery-path",
            RetransmissionPolicy::EarliestRecoveryPath,
        ),
        (
            "selective-duplicate",
            RetransmissionPolicy::SelectiveDuplicate,
        ),
    ] {
        let options = parse("--multipath-retransmission", value);
        assert_eq!(options.retransmission, Some(expected), "入力値: {value}");
        assert!(
            options.data_scheduler.is_none(),
            "新規データの既定を維持すること"
        );
        assert!(
            options.ack_path.is_none(),
            "ACK 返送パスの既定を維持すること"
        );
    }
}

/// ACK 返送パスと輻輳制御の各値を独立に設定へ反映すること
#[cfg(not(windows))]
#[test]
fn multipath_ack_path_and_congestion_control_are_independent() {
    let parse = |option, value| {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "aggregate", option, value]);
        parse_args(&args).expect("パースできること").multipath
    };
    for (value, expected) in [
        ("shortest-path", AckPathPolicy::ShortestPath),
        ("same-path", AckPathPolicy::SamePath),
        ("sticky", AckPathPolicy::Sticky),
    ] {
        let options = parse("--multipath-ack-path", value);
        assert_eq!(options.ack_path, Some(expected), "入力値: {value}");
        assert!(options.data_scheduler.is_none());
        assert!(options.retransmission.is_none());
        assert!(options.congestion_control.is_none());
    }
    for (value, expected) in [
        ("newreno", CongestionControl::NewReno),
        ("cubic", CongestionControl::Cubic),
        ("bbrv2", CongestionControl::BbrV2),
        ("bbrv3", CongestionControl::BbrV3),
        ("cuback", CongestionControl::Cuback),
        ("balm", CongestionControl::Balm),
        ("lia", CongestionControl::Lia),
    ] {
        let options = parse("--multipath-congestion-control", value);
        assert_eq!(
            options.congestion_control,
            Some(expected),
            "入力値: {value}"
        );
        assert!(options.data_scheduler.is_none());
        assert!(options.ack_path.is_none());
        assert!(options.retransmission.is_none());
    }
}

/// 冗長送信の最大パス数は、冗長スケジューラーを指定したときだけ変更できること
#[cfg(not(windows))]
#[test]
fn multipath_redundant_paths_override_requires_redundant_scheduler() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--multipath",
        "aggregate",
        "--multipath-data-scheduler",
        "redundant",
        "--multipath-redundant-paths",
        "3",
    ]);
    let options = parse_args(&args).expect("パースできること").multipath;
    assert_eq!(
        options.data_scheduler,
        Some(DataScheduler::Redundant { max_paths: 3 }),
        "指定した最大パス数を冗長スケジューラーへ反映すること"
    );

    for scheduler_args in [&[][..], &["--multipath-data-scheduler", "round-robin"][..]] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "aggregate"]);
        args.extend_from_slice(scheduler_args);
        args.extend_from_slice(&["--multipath-redundant-paths", "3"]);
        let error = parse_args(&args)
            .err()
            .expect("冗長スケジューラー以外では最大パス数を指定できないこと");
        let message = format!("{error:?}");
        assert!(
            message.contains("--multipath-data-scheduler redundant"),
            "冗長スケジューラーが必要であることを示すこと: {message}"
        );
    }
}

/// Path ID の上限は Path 数から算出し、明示した場合は不足だけを拒否すること
#[cfg(not(windows))]
#[test]
fn multipath_initial_max_path_id_can_be_overridden() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--multipath",
        "aggregate",
        "--multipath-max-paths",
        "3",
        "--multipath-initial-max-path-id",
        "8",
    ]);
    let options = parse_args(&args).expect("パースできること").multipath;
    assert_eq!(options.initial_max_path_id, 8);

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--multipath",
        "aggregate",
        "--multipath-max-paths",
        "4",
        "--multipath-initial-max-path-id",
        "2",
    ]);
    let error = parse_args(&args)
        .err()
        .expect("Path 数に足りない Path ID の上限を拒否すること");
    let message = format!("{error:?}");
    assert!(
        message.contains("--multipath-initial-max-path-id") && message.contains("at least 3"),
        "必要な下限を示すこと: {message}"
    );

    // 自動開設 4 本 (初期パスを含む) で必要な Path ID は 3 本までだが、
    // 明示パス 1 本を加えた合計は 4 本になる。Path ID の上限 4 で足りる。
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--multipath",
        "aggregate",
        "--multipath-max-paths",
        "4",
        "--multipath-open-path",
        "127.0.0.1:0",
        "--multipath-initial-max-path-id",
        "4",
    ]);
    let options = parse_args(&args).expect("パースできること").multipath;
    assert_eq!(
        options.initial_max_path_id, 4,
        "明示パスを含めた Path ID の下限ちょうどを受理すること"
    );

    // 自動開設 64 本 (初期パスを含む) と明示パス 1 本の合計は 64 で、
    // 省略時の Path ID の上限も 64 になる。
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--multipath",
        "aggregate",
        "--multipath-max-paths",
        "64",
        "--multipath-open-path",
        "127.0.0.1:0",
    ]);
    let options = parse_args(&args).expect("パースできること").multipath;
    assert_eq!(
        options.initial_max_path_id, 64,
        "最大の max_paths と明示パス 1 本の Path ID を確保すること"
    );
}

/// 数値系 Multipath オプションの範囲外と整数以外を拒否すること
#[cfg(not(windows))]
#[test]
fn multipath_numeric_options_reject_invalid_values() {
    for (options, expected) in [
        (
            &[
                "--multipath-data-scheduler",
                "redundant",
                "--multipath-redundant-paths",
                "0",
            ][..],
            "between 1 and 8",
        ),
        (
            &[
                "--multipath-data-scheduler",
                "redundant",
                "--multipath-redundant-paths",
                "9",
            ][..],
            "between 1 and 8",
        ),
        (
            &[
                "--multipath-data-scheduler",
                "redundant",
                "--multipath-redundant-paths",
                "x",
            ][..],
            "must be an integer",
        ),
        (
            &["--multipath-max-concurrent-validations", "0"][..],
            "greater than zero",
        ),
        (
            &["--multipath-max-concurrent-validations", "x"][..],
            "must be an integer",
        ),
        (
            &["--multipath-initial-max-path-id", "0"][..],
            "between 1 and 64",
        ),
        (
            &["--multipath-initial-max-path-id", "65"][..],
            "between 1 and 64",
        ),
        (
            &["--multipath-initial-max-path-id", "x"][..],
            "must be an integer",
        ),
        (
            &[
                "--multipath-max-paths",
                "64",
                "--multipath-open-path",
                "127.0.0.1:0,127.0.0.1:0",
            ][..],
            "beyond 64",
        ),
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "aggregate"]);
        args.extend_from_slice(options);
        let error = parse_args(&args).err().expect("不正な値を拒否すること");
        let message = format!("{error:?}");
        assert!(
            message.contains(expected),
            "期待するエラーを含むこと ({expected}): {message}"
        );
    }
}

/// 損失検出は等号付き構文でも指定でき、ほかの方針を上書きしないこと
#[cfg(not(windows))]
#[test]
fn multipath_loss_detection_is_independent() {
    for (option, expected) in [
        ("--multipath-loss-detection=rfc9002", LossDetection::Rfc9002),
        (
            "--multipath-loss-detection=tolerant",
            LossDetection::Tolerant,
        ),
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "aggregate", option]);
        let options = parse_args(&args).expect("パースできること").multipath;
        assert_eq!(options.loss_detection, Some(expected));
        assert!(options.data_scheduler.is_none());
        assert!(options.ack_path.is_none());
        assert!(options.retransmission.is_none());
    }
}

/// 未知の値を無視せず、オプション名と選択肢を含むエラーを返すこと
#[test]
fn multipath_policy_options_reject_unknown_values() {
    for (option, expected_value) in [
        ("--multipath-data-scheduler", "min-completion-time"),
        ("--multipath-ack-path", "shortest-path"),
        ("--multipath-retransmission", "cross-path-immediate"),
        ("--multipath-loss-detection", "rfc9002"),
        ("--multipath-congestion-control", "bbrv3"),
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "aggregate", option, "unknown"]);
        let error = parse_args(&args).err().expect("未知の値は拒否すること");
        let message = format!("{error:?}");
        assert!(
            message.contains(option) && message.contains(expected_value),
            "オプション名と対応する値を示すこと: {message}"
        );
    }
}

/// 未知の Multipath モードを拒否すること
#[test]
fn multipath_rejects_unknown_modes() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--multipath", "redundant"]);
    let error = match parse_args(&args) {
        Ok(_) => panic!("未知の Multipath モードを受理しないこと"),
        Err(error) => error,
    };
    let message = format!("{error:?}");
    assert!(
        message.contains("off, handover, aggregate, backup"),
        "受け付けるモードの一覧を含めること: {message}"
    );
}

/// インターフェースの許可と拒否を同時に指定できないこと
#[test]
fn multipath_rejects_allow_and_deny_interfaces_together() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--multipath",
        "handover",
        "--multipath-interface",
        "en0",
        "--multipath-interface-deny",
        "wlan0",
    ]);
    let error = match parse_args(&args) {
        Ok(_) => panic!("許可と拒否の同時指定を受理しないこと"),
        Err(error) => error,
    };
    let message = format!("{error:?}");
    assert!(
        message.contains("cannot be used together"),
        "同時指定できないことを示すこと: {message}"
    );
}

/// Multipath の各オプションを設定へ反映すること
#[cfg(not(windows))]
#[test]
fn multipath_options_are_parsed() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--multipath",
        "aggregate",
        "--multipath-bind",
        "127.0.0.1:0",
        "--multipath-interface",
        "en0, wlan0",
        "--multipath-max-paths",
        "3",
        "--multipath-max-concurrent-validations",
        "6",
        "--multipath-data-scheduler",
        "redundant",
        "--multipath-redundant-paths",
        "3",
        "--multipath-ack-path",
        "sticky",
        "--multipath-retransmission",
        "selective-duplicate",
        "--multipath-loss-detection",
        "rfc9002",
        "--multipath-congestion-control",
        "bbrv2",
        "--multipath-network-monitor-ms",
        "1000",
        "--multipath-keep-alive-ms",
        "5000",
        "--multipath-open-path",
        "127.0.0.1:0=127.0.0.1:4433, [::1]:0",
        "--multipath-stats-ms",
        "1000",
    ]);
    let config = parse_args(&args).expect("パースできること");
    assert_eq!(config.multipath.mode, MultipathMode::Aggregate);
    assert_eq!(
        config.multipath.local_bind,
        Some(
            "127.0.0.1:0"
                .parse()
                .expect("ループバックアドレスのリテラルを解析できること")
        )
    );
    assert_eq!(
        config.multipath.interface_filter,
        InterfaceFilter::Allow(vec!["en0".to_string(), "wlan0".to_string()])
    );
    assert_eq!(config.multipath.max_paths, 3);
    assert_eq!(
        config.multipath.max_concurrent_validations, 6,
        "同時パス検証数の上限を反映すること"
    );
    assert_eq!(
        config.multipath.data_scheduler,
        Some(DataScheduler::Redundant { max_paths: 3 }),
        "冗長スケジューラーの最大パス数を反映すること"
    );
    assert_eq!(
        config.multipath.ack_path,
        Some(AckPathPolicy::Sticky),
        "ACK 返送パスを反映すること"
    );
    assert_eq!(
        config.multipath.retransmission,
        Some(RetransmissionPolicy::SelectiveDuplicate),
        "再送パスを反映すること"
    );
    assert_eq!(
        config.multipath.loss_detection,
        Some(LossDetection::Rfc9002),
        "損失検出を反映すること"
    );
    assert_eq!(
        config.multipath.congestion_control,
        Some(CongestionControl::BbrV2),
        "輻輳制御を反映すること"
    );
    assert_eq!(
        config.multipath.network_monitor_interval,
        Some(Duration::from_millis(1000))
    );
    assert_eq!(
        config.multipath.keep_alive_interval,
        Some(Duration::from_millis(5000))
    );
    assert_eq!(
        config.multipath.explicit_paths,
        vec![
            ExplicitPath {
                local: "127.0.0.1:0"
                    .parse()
                    .expect("IPv4 のソケットアドレスを解析できること"),
                remote: Some(
                    "127.0.0.1:4433"
                        .parse()
                        .expect("IPv4 のソケットアドレスを解析できること"),
                ),
            },
            ExplicitPath {
                local: "[::1]:0"
                    .parse()
                    .expect("IPv6 のソケットアドレスを解析できること"),
                remote: None,
            },
        ]
    );
    assert_eq!(
        config.multipath.stats_interval,
        Some(Duration::from_millis(1000))
    );
    assert_eq!(
        config.multipath.initial_max_path_id, 4,
        "自動開設 3 本 (初期パスを含む) と明示 2 本の Path ID を確保すること"
    );
}

/// Multipath 専用の設定を指定しても native QUIC 以外では使えないこと
#[cfg(not(windows))]
#[test]
fn multipath_requires_native_quic() {
    for transport in ["wt-h2", "wt-h3", "qmux", "auto"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "aggregate",
            "--transport",
            transport,
            "--multipath-loss-detection=rfc9002",
        ]);
        let error = parse_args(&args)
            .err()
            .expect("native QUIC でない経路の Multipath を拒否すること");
        let message = format!("{error:?}");
        assert!(
            message.contains("--transport quic"),
            "native QUIC が必要であることを示すこと ({transport}): {message}"
        );
    }
}

/// Windows では Multipath を指定できないこと
#[cfg(windows)]
#[test]
fn multipath_is_rejected_on_windows() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--multipath", "handover"]);
    let error = match parse_args(&args) {
        Ok(_) => panic!("Windows で Multipath を受理しないこと"),
        Err(error) => error,
    };
    let message = format!("{error:?}");
    assert!(
        message.contains("multipath QUIC is not supported on Windows"),
        "Windows では Multipath を利用できないことを示すこと: {message}"
    );
}

/// `--url` を省略した通常の実行は従来どおりエラーになる
///
/// ヘルプ表示用の `.example()` が必須オプションの検証を緩めないことを固定する。
#[test]
fn missing_url_is_still_an_error() {
    assert!(
        parse_args(&[]).is_err(),
        "必須オプションの欠如はエラーになること"
    );
}
