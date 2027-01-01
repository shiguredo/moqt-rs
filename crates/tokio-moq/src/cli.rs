//! publisher / subscriber が共有する接続オプションの CLI パース
//!
//! `--url` / `--transport` / `--cert` / `--insecure` / `--multipath*` / `--namespace` を
//! 解析する。`--help` / `--version` の扱いとアプリ固有のオプションは呼び出し側に任せる。

use std::net::SocketAddr;
use std::time::Duration;

use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::moqt_uri::{ServerUrl, parse_url};

use crate::Transport;
use crate::multipath::{
    AckPathPolicy, CongestionControl, DataScheduler, ExplicitPath, InterfaceFilter, LossDetection,
    MAX_REDUNDANT_PATHS, MultipathMode, MultipathOptions, RetransmissionPolicy,
    parse_explicit_paths, parse_interface_names,
};

/// publisher / subscriber が共有する接続系の CLI オプション
#[derive(Clone)]
pub struct ConnectionOptions {
    /// 接続先 URL
    pub url: ServerUrl,
    /// トランスポート種別
    ///
    /// `--transport` の指定、無ければ `--url` の `msf` fragment の `connection` で解決する
    /// ([`crate::resolve_transport`])。
    pub transport: Transport,
    /// TLS CA 証明書パス
    ///
    /// 指定すると、その証明書だけをルートとしてサーバー証明書を検証する。省略時は OS の
    /// システムルートストアで検証する。`insecure` と同時には指定できない。
    pub cert: Option<String>,
    /// 証明書検証をスキップする (開発用)
    ///
    /// 接続時に警告ログを出す。`cert` と同時には指定できない。
    pub insecure: bool,
    /// Multipath QUIC (RFC 10069) の設定
    ///
    /// `mode` が `Off` 以外のときだけ Multipath QUIC を広告する。有効にできるのは
    /// tobi-quic のネイティブ QUIC 経路だけである。
    pub multipath: MultipathOptions,
}

/// 接続系の共通オプションを解析する
///
/// `--url` / `--transport` / `--cert` / `--insecure` / `--multipath*` を消費し、
/// 解析結果を返す。残りの引数は呼び出し側が解析する。
pub fn parse_connection_options(args: &mut noargs::RawArgs) -> noargs::Result<ConnectionOptions> {
    let url_value: String = noargs::opt("url")
        .ty("URL")
        .doc("Server URL (moqt://host[:port]/path; '#msf:ns--track&cat=BASE64' sends a C4M token in SETUP)")
        // 必須オプションは help モードでも Opt::None になり `then()` が MissingOpt を返すため、
        // ヘルプ表示のための例を与えて help モードでも先へ進めるようにする (通常の実行では
        // 例は使われず、`--url` の省略は従来どおり MissingOpt になる)
        .example("moqt://relay.example.com:4433/app#msf:moq-example--video")
        .take(args)
        .then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    // noargs の InvalidOpt はオプションの生値を表示するため、URL の検証エラーは
    // Error::other で返し、query / fragment の認可トークンを標準エラーへ反射させない
    if url_value.is_empty() {
        return Err(noargs::Error::other(args, "--url is required"));
    }
    let url: ServerUrl =
        parse_url(&url_value).map_err(|e| noargs::Error::other(args, format!("--url: {e}")))?;

    // `--transport` が省略された場合は `--url` の msf fragment の `connection` を使う
    // (draft-ietf-moq-msf-02 §11.1.1)。解決の規則は `tokio_moq::resolve_transport` を参照
    let transport_doc: &'static str = "Transport (quic | wt-h3 | wt-h2 | qmux | auto; qmux (QMux over TCP+TLS) is \
         experimental; wt-h2 depends on relay support for WT_RESET_STREAM capsules). \
         auto races the available routes with Happy Eyeballs v3 \
         (draft-ietf-happy-happyeyeballs-v3); with 'connection=q' only native QUIC is \
         raced, and with 'connection=wt' the available WebTransport routes are raced. If --transport is \
         omitted, uses the 'connection' parameter of the --url MSF fragment (q: native \
         QUIC, wt: WebTransport over HTTP/3, or wt-h2 with --transport wt-h2 for \
         HTTP/2); otherwise defaults to quic. A conflicting --transport, or \
         'connection=q' with 'connection=wt', is an error";
    let transport_opt: Option<Transport> = noargs::opt("transport")
        .ty("TYPE")
        .doc(transport_doc)
        .take(args)
        .present_and_then(|o| Transport::parse(o.value()))?;
    let transport =
        crate::resolve_transport(transport_opt, &url).map_err(|e| noargs::Error::other(args, e))?;

    let cert: Option<String> = noargs::opt("cert")
        .ty("PATH")
        .doc("TLS CA certificate path (default: the OS system root store)")
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let insecure: bool = noargs::flag("insecure")
        .doc("Skip TLS certificate verification (development only; cannot be used with --cert)")
        .take(args)
        .is_present();
    if cert.is_some() && insecure {
        return Err(noargs::Error::other(
            args,
            "--cert and --insecure cannot be used together (specify either a CA certificate or insecure mode)",
        ));
    }

    // Multipath QUIC (RFC 10069) は tobi-quic のネイティブ QUIC 経路だけで使える。
    // 既定は無効であり、--multipath を指定したときだけ有効にする。
    let multipath_mode: MultipathMode = noargs::opt("multipath")
        .ty("MODE")
        .doc("Multipath QUIC mode (off | handover | aggregate | backup; default off; aggregate uses WeightedRoundRobin and BBRv3; requires --transport quic)")
        .default("off")
        .take(args)
        .then(|o| MultipathMode::parse(o.value()))?;
    let multipath_bind: Option<SocketAddr> = noargs::opt("multipath-bind")
        .ty("ADDR")
        .doc("Bind the initial QUIC socket to this local address (requires --multipath; e.g. 192.0.2.10:0)")
        .take(args)
        .present_and_then(|o| {
            o.value().parse().map_err(|_| {
                format!(
                    "--multipath-bind must be a socket address: {}",
                    o.value()
                )
            })
        })?;
    let multipath_data_scheduler: Option<DataScheduler> = noargs::opt("multipath-data-scheduler")
        .ty("SCHEDULER")
        .doc("Override the Multipath QUIC scheduler for new data (min-rtt | min-completion-time | blest-like | round-robin | rate-aware | weighted-round-robin | weighted-round-robin-delivery-rate | blest | redundant; requires enabled --multipath)")
        .take(args)
        .present_and_then(|o| DataScheduler::parse(o.value()))?;
    let multipath_redundant_paths: Option<u8> = noargs::opt("multipath-redundant-paths")
        .ty("N")
        .doc("Number of paths used by the redundant data scheduler (1-8, default 2; requires --multipath-data-scheduler redundant)")
        .take(args)
        .present_and_then(|o| {
            let value: u8 = o.value().parse().map_err(|_| {
                format!(
                    "--multipath-redundant-paths must be an integer: {}",
                    o.value()
                )
            })?;
            if !(1..=MAX_REDUNDANT_PATHS).contains(&value) {
                return Err(format!(
                    "--multipath-redundant-paths must be between 1 and {MAX_REDUNDANT_PATHS}"
                ));
            }
            Ok(value)
        })?;
    let multipath_ack_path: Option<AckPathPolicy> = noargs::opt("multipath-ack-path")
        .ty("POLICY")
        .doc("Override the Multipath QUIC ACK path policy (shortest-path | same-path | sticky; requires enabled --multipath)")
        .take(args)
        .present_and_then(|o| AckPathPolicy::parse(o.value()))?;
    let multipath_retransmission: Option<RetransmissionPolicy> = noargs::opt("multipath-retransmission")
        .ty("POLICY")
        .doc("Override the Multipath QUIC retransmission path policy (same-path-then-cross-path | cross-path-immediate | earliest-recovery-path | selective-duplicate; requires enabled --multipath)")
        .take(args)
        .present_and_then(|o| RetransmissionPolicy::parse(o.value()))?;
    let multipath_loss_detection: Option<LossDetection> = noargs::opt("multipath-loss-detection")
        .ty("MODE")
        .doc("Multipath QUIC packet loss detection (tolerant | rfc9002; default: tolerant; requires enabled --multipath)")
        .take(args)
        .present_and_then(|o| LossDetection::parse(o.value()))?;
    let multipath_congestion_control: Option<CongestionControl> =
        noargs::opt("multipath-congestion-control")
            .ty("ALGORITHM")
            .doc("Override the Multipath QUIC congestion control (newreno | cubic | bbrv2 | bbrv3 | cuback | balm | lia; requires enabled --multipath)")
            .take(args)
            .present_and_then(|o| CongestionControl::parse(o.value()))?;
    let multipath_interface: Option<Vec<String>> = noargs::opt("multipath-interface")
        .ty("NAMES")
        .doc("Comma-separated network interface names to use for automatic multipath path management (default: all interfaces)")
        .take(args)
        .present_and_then(|o| parse_interface_names(o.value()))?;
    let multipath_interface_deny: Option<Vec<String>> = noargs::opt("multipath-interface-deny")
        .ty("NAMES")
        .doc("Comma-separated network interface names to exclude from automatic multipath path management")
        .take(args)
        .present_and_then(|o| parse_interface_names(o.value()))?;
    if multipath_interface.is_some() && multipath_interface_deny.is_some() {
        return Err(noargs::Error::other(
            args,
            "--multipath-interface and --multipath-interface-deny cannot be used together",
        ));
    }
    let multipath_max_paths: Option<usize> = noargs::opt("multipath-max-paths")
        .ty("N")
        .doc(
            "Maximum number of active multipath paths including the initial path (1-64, default 2)",
        )
        .take(args)
        .present_and_then(|o| {
            let value: usize = o
                .value()
                .parse()
                .map_err(|_| format!("--multipath-max-paths must be an integer: {}", o.value()))?;
            if !(1..=64).contains(&value) {
                return Err("--multipath-max-paths must be between 1 and 64".to_string());
            }
            Ok(value)
        })?;
    let multipath_initial_max_path_id: Option<u32> =
        noargs::opt("multipath-initial-max-path-id")
            .ty("ID")
            .doc("Maximum Path ID advertised to the peer (1-64; default: max(4, max_paths - 1 + explicit paths); requires enabled --multipath)")
            .take(args)
            .present_and_then(|o| {
                let value: u32 = o.value().parse().map_err(|_| {
                    format!(
                        "--multipath-initial-max-path-id must be an integer: {}",
                        o.value()
                    )
                })?;
                if !(1..=64).contains(&value) {
                    return Err(
                        "--multipath-initial-max-path-id must be between 1 and 64".to_string()
                    );
                }
                Ok(value)
            })?;
    let multipath_max_concurrent_validations: Option<usize> =
        noargs::opt("multipath-max-concurrent-validations")
            .ty("N")
            .doc("Maximum number of concurrent multipath path validations (default 4, greater than zero; requires enabled --multipath)")
            .take(args)
            .present_and_then(|o| {
                let value: usize = o.value().parse().map_err(|_| {
                    format!(
                        "--multipath-max-concurrent-validations must be an integer: {}",
                        o.value()
                    )
                })?;
                if value == 0 {
                    return Err(
                        "--multipath-max-concurrent-validations must be greater than zero"
                            .to_string(),
                    );
                }
                Ok(value)
            })?;
    let multipath_network_monitor_ms: Option<u64> = noargs::opt("multipath-network-monitor-ms")
        .ty("MS")
        .doc("Poll the network interfaces every MS milliseconds and open or close multipath paths automatically (requires --multipath)")
        .take(args)
        .present_and_then(|o| {
            let value: u64 = o.value().parse().map_err(|_| {
                format!(
                    "--multipath-network-monitor-ms must be an integer: {}",
                    o.value()
                )
            })?;
            if value == 0 {
                return Err(
                    "--multipath-network-monitor-ms must be greater than zero".to_string()
                );
            }
            Ok(value)
        })?;
    let multipath_keep_alive_ms: Option<u64> = noargs::opt("multipath-keep-alive-ms")
        .ty("MS")
        .doc("Send keep-alives on multipath standby paths every MS milliseconds (requires --multipath)")
        .take(args)
        .present_and_then(|o| {
            let value: u64 = o.value().parse().map_err(|_| {
                format!(
                    "--multipath-keep-alive-ms must be an integer: {}",
                    o.value()
                )
            })?;
            if value == 0 {
                return Err("--multipath-keep-alive-ms must be greater than zero".to_string());
            }
            Ok(value)
        })?;
    let multipath_open_path: Option<Vec<ExplicitPath>> = noargs::opt("multipath-open-path")
        .ty("PATHS")
        .doc("Comma-separated explicit additional paths to open after connecting (LOCAL or LOCAL=REMOTE; IPv6 addresses require brackets; requires --multipath)")
        .take(args)
        .present_and_then(|o| parse_explicit_paths(o.value()))?;
    let multipath_stats_ms: Option<u64> = noargs::opt("multipath-stats-ms")
        .ty("MS")
        .doc("Log per-path multipath statistics every MS milliseconds (requires --multipath)")
        .take(args)
        .present_and_then(|o| {
            let value: u64 = o
                .value()
                .parse()
                .map_err(|_| format!("--multipath-stats-ms must be an integer: {}", o.value()))?;
            if value == 0 {
                return Err("--multipath-stats-ms must be greater than zero".to_string());
            }
            Ok(value)
        })?;
    if !multipath_mode.is_enabled()
        && (multipath_bind.is_some()
            || multipath_interface.is_some()
            || multipath_interface_deny.is_some()
            || multipath_max_paths.is_some()
            || multipath_initial_max_path_id.is_some()
            || multipath_max_concurrent_validations.is_some()
            || multipath_network_monitor_ms.is_some()
            || multipath_keep_alive_ms.is_some()
            || multipath_open_path.is_some()
            || multipath_stats_ms.is_some()
            || multipath_data_scheduler.is_some()
            || multipath_redundant_paths.is_some()
            || multipath_ack_path.is_some()
            || multipath_retransmission.is_some()
            || multipath_loss_detection.is_some()
            || multipath_congestion_control.is_some())
    {
        return Err(noargs::Error::other(
            args,
            "multipath options require --multipath <handover|aggregate|backup>",
        ));
    }
    let multipath_data_scheduler = match (multipath_data_scheduler, multipath_redundant_paths) {
        (Some(DataScheduler::Redundant { .. }), Some(max_paths)) => {
            Some(DataScheduler::Redundant { max_paths })
        }
        (Some(scheduler), None) => Some(scheduler),
        (None, None) => None,
        (None, Some(_)) | (Some(_), Some(_)) => {
            return Err(noargs::Error::other(
                args,
                "--multipath-redundant-paths requires --multipath-data-scheduler redundant",
            ));
        }
    };
    let interface_filter = match (multipath_interface, multipath_interface_deny) {
        (Some(names), None) => InterfaceFilter::Allow(names),
        (None, Some(names)) => InterfaceFilter::Deny(names),
        (None, None) => InterfaceFilter::All,
        (Some(_), Some(_)) => {
            return Err(noargs::Error::other(
                args,
                "--multipath-interface and --multipath-interface-deny cannot be used together",
            ));
        }
    };
    // 自動開設は初期パスを含めて max_paths 本まで行われるため、追加の Path ID は
    // max_paths - 1 本あればよい。明示パスはそれとは別に開かれるので、両方を
    // 合わせた本数を Path ID の下限にする。既定では従来の下限 4 も維持する。
    let max_paths = multipath_max_paths.unwrap_or(2);
    let explicit_paths = multipath_open_path.unwrap_or_default();
    let required_path_id_limit = u32::try_from(
        max_paths
            .saturating_sub(1)
            .saturating_add(explicit_paths.len()),
    )
    .unwrap_or(u32::MAX);
    let initial_max_path_id = match multipath_initial_max_path_id {
        Some(value) if required_path_id_limit <= 64 && value < required_path_id_limit => {
            return Err(noargs::Error::other(
                args,
                format!(
                    "--multipath-initial-max-path-id must be at least {required_path_id_limit} for --multipath-max-paths {max_paths} and {} explicit paths",
                    explicit_paths.len()
                ),
            ));
        }
        Some(value) => value,
        None => required_path_id_limit.max(4),
    };
    let multipath = MultipathOptions {
        mode: multipath_mode,
        local_bind: multipath_bind,
        interface_filter,
        max_paths,
        initial_max_path_id,
        max_concurrent_validations: multipath_max_concurrent_validations.unwrap_or(4),
        network_monitor_interval: multipath_network_monitor_ms.map(Duration::from_millis),
        keep_alive_interval: multipath_keep_alive_ms.map(Duration::from_millis),
        data_scheduler: multipath_data_scheduler,
        ack_path: multipath_ack_path,
        retransmission: multipath_retransmission,
        loss_detection: multipath_loss_detection,
        congestion_control: multipath_congestion_control,
        explicit_paths,
        stats_interval: multipath_stats_ms.map(Duration::from_millis),
    };
    if multipath.mode.is_enabled() {
        if let Some(reason) = crate::multipath_unavailable_reason() {
            return Err(noargs::Error::other(args, reason));
        }
        if transport != Transport::Quic {
            return Err(noargs::Error::other(
                args,
                "multipath QUIC requires --transport quic (it is not available for WebTransport or QMux)",
            ));
        }
        multipath
            .validate()
            .map_err(|e| noargs::Error::other(args, e))?;
    }

    Ok(ConnectionOptions {
        url,
        transport,
        cert,
        insecure,
        multipath,
    })
}

/// `--namespace` を解析する
///
/// `--namespace` が省略された場合は `--url` の msf fragment
/// (draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation)) の
/// track-identifier が示す namespace を使う。どちらにも無い場合はエラーになる。
pub fn parse_namespace(
    args: &mut noargs::RawArgs,
    url: &ServerUrl,
) -> noargs::Result<TrackNamespace> {
    let namespace_opt = noargs::opt("namespace")
        .ty("NS")
        .doc("Track namespace (draft-ietf-moq-transport-23 §8.8 form; '-' separates namespace fields, e.g. moq-example). Defaults to the namespace of the MSF fragment in --url")
        // `.example()` を与えない。noargs は例を持つオプションを必須として Usage に
        // 表示するため、省略可能な --namespace に例を与えると必須に見えてしまう。
        // help モードでは --url の例の MSF fragment から namespace を解決する。
        .take(args);
    let namespace_value: Option<String> = namespace_opt
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let namespace: TrackNamespace = crate::resolve_namespace(namespace_value.as_deref(), url)
        .map_err(|e| noargs::Error::other(args, e))?;

    Ok(namespace)
}

#[cfg(test)]
mod tests;
