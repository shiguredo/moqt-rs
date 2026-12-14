//! Multipath QUIC (RFC 10069) の設定
//!
//! tokio-moq から tobi-quic の Multipath QUIC を使うための設定値と、その検証を提供する。
//! パスの開設・検証・切り替えは QUIC 層が行うため、MOQT の Session からは透過である。

use std::net::SocketAddr;
use std::time::Duration;

/// 追加パスに使える Path ID の上限
///
/// tobi-quic の `Connection::set_max_path_id` が受け付ける上限に合わせる。Path ID は
/// 接続の生存期間で使い回さないため、この値は接続中に開ける追加パスの総数の上限になる
/// (RFC 10069 Section 3)。
const MAX_PATH_ID: u32 = 64;

/// パスの使い方
///
/// tobi-quic の `MultipathMode` に対応する。`Off` 以外を指定したときだけ Multipath QUIC を
/// 広告する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultipathMode {
    /// Multipath を使わない (追加パスを開かず、ピアからの追加パスも受け付けない)
    Off,
    /// 最良の 1 本で送り、使えなくなったときやより良いパスが現れたときに切り替える
    Handover,
    /// 送信に使えるすべてのパスで同時に送る
    Aggregate,
    /// 最初のパスで送り続け、使えなくなったときだけ待機パスへ切り替える
    Backup,
}

impl MultipathMode {
    /// CLI の値を解釈する
    ///
    /// 解釈できない値は、受け付ける値の一覧を含むエラーを返す。
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" => Ok(Self::Off),
            "handover" => Ok(Self::Handover),
            "aggregate" => Ok(Self::Aggregate),
            "backup" => Ok(Self::Backup),
            other => Err(format!(
                "unsupported multipath mode: {other} (supported values: off, handover, aggregate, backup)"
            )),
        }
    }

    /// 設定値としての名前を返す
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Handover => "handover",
            Self::Aggregate => "aggregate",
            Self::Backup => "backup",
        }
    }

    /// Multipath QUIC を有効にするか
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// 自動でパスを開くネットワークインターフェースのフィルタ
///
/// tobi-quic の `InterfaceFilter` に対応する。ネットワーク監視を有効にしたときだけ意味を
/// 持つ。`open_path` で明示的に開くパスはこのフィルタの対象外である。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceFilter {
    /// すべてのインターフェースを対象にする
    All,
    /// 指定した名前のインターフェースだけを対象にする
    Allow(Vec<String>),
    /// 指定した名前のインターフェースを除外する
    Deny(Vec<String>),
}

/// ネイティブ QUIC クライアントが新規データを送信するパスの選択
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataScheduler {
    /// パスの帯域推定に比例して送信を振り分ける
    WeightedRoundRobin,
    /// 送信完了時間の推定値が最小のパスを選ぶ
    MinCompletionTime,
    /// 同じ STREAM データを送信可能な最大 2 本のパスに送る
    Redundant,
}

/// ネイティブ QUIC クライアントが損失を回復する際の再送パスの選択
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetransmissionPolicy {
    /// 元のパスを優先し、PTO 超過時に別のパスへ再送する
    SamePathThenCrossPath,
    /// 損失を検知した時点で別のパスを優先して再送する
    CrossPathImmediate,
    /// 回復完了時間の推定値が最小のパスへ再送する
    EarliestRecoveryPath,
}

/// Multipath QUIC のパケット損失検出の閾値の選択
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossDetection {
    /// tobi-quic の既定の再順序トレランスを使う
    Tolerant,
    /// 再順序トレランスを外し、RFC 9002 Section 6.1.1 / 6.1.2 の推奨閾値を使う
    Rfc9002,
}

/// 接続後に明示的に開く追加パス
///
/// ネットワーク監視やインターフェースフィルタを使わず、指定したローカルアドレスで
/// パスを開く。IPv6 のグローバルアドレスなど、自動選択では使われないアドレスを
/// 検証したいときに使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExplicitPath {
    /// パスのローカルアドレス
    ///
    /// ポート 0 を指定すると、OS が空いているポートを選ぶ。
    pub local: SocketAddr,
    /// パスのリモートアドレス
    ///
    /// `None` の場合は初期パスのリモートアドレスを使う。ポート 0 は指定できない。
    pub remote: Option<SocketAddr>,
}

/// Multipath QUIC の設定
///
/// [`MultipathMode::Off`] の場合は Multipath QUIC を広告しない。有効にできるのは
/// tobi-quic のネイティブ QUIC 経路だけであり、WebTransport / QMux では接続時に
/// エラーになる。Windows では tobi-quic が Multipath QUIC を実装していないため使えない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipathOptions {
    /// パスの使い方
    pub mode: MultipathMode,
    /// 初期パスのローカルアドレス
    ///
    /// `None` の場合はリモートアドレスのファミリに合わせて OS に任せる。
    /// 特定の回線を初期パスにしたいときに指定する。
    pub local_bind: Option<SocketAddr>,
    /// 自動でパスを開くインターフェースのフィルタ
    pub interface_filter: InterfaceFilter,
    /// 自動で開くパスの同時数の上限
    ///
    /// `open_path` で明示的に開くパスは制限しない。tobi-quic の `MultipathConfig::max_paths`
    /// に対応する。
    pub max_paths: usize,
    /// 自分が通知する追加パスの Path ID の上限
    ///
    /// 接続の生存期間で使い回さないため、接続中に開ける追加パスの総数の上限になる。
    /// 64 を超える値は指定できない。
    pub initial_max_path_id: u32,
    /// ネットワークインターフェースの監視間隔
    ///
    /// `Some` の場合はインターフェースの増減を監視し、変化に応じてパスを自動で開閉する。
    /// `None` の場合は監視しない。
    pub network_monitor_interval: Option<Duration>,
    /// 待機パスの keep-alive の送信間隔
    ///
    /// `Handover` と `Backup` では、待機させているパスを middlebox のタイムアウトで失わない
    /// ように keep-alive を送る (RFC 10069 Section 5.9)。`None` の場合は接続のアイドル
    /// タイムアウトから間隔を決める。アイドルタイムアウトも無効な場合は keep-alive が動かない。
    pub keep_alive_interval: Option<Duration>,
    /// クライアントの新規データ送信パスの選択。`None` はモードの既定を維持する。
    pub data_scheduler: Option<DataScheduler>,
    /// クライアントの再送パスの選択。`None` はモードの既定を維持する。
    pub retransmission: Option<RetransmissionPolicy>,
    /// 損失検出の閾値の選択。`None` は tobi-quic の既定を維持する。
    pub loss_detection: Option<LossDetection>,
    /// 接続後に明示的に開く追加パス
    ///
    /// ネットワーク監視による自動開設とは独立している。空の場合は何も開かない。
    pub explicit_paths: Vec<ExplicitPath>,
    /// パス別の状態と累積統計をログに出す間隔
    ///
    /// `Some` の場合は接続中、指定間隔で全パスのスナップショットを
    /// `tracing::info!` に出す。`None` の場合は出さない。
    pub stats_interval: Option<Duration>,
}

impl Default for MultipathOptions {
    fn default() -> Self {
        Self {
            mode: MultipathMode::Off,
            local_bind: None,
            interface_filter: InterfaceFilter::All,
            max_paths: 2,
            initial_max_path_id: 4,
            network_monitor_interval: None,
            keep_alive_interval: None,
            data_scheduler: None,
            retransmission: None,
            loss_detection: None,
            explicit_paths: Vec::new(),
            stats_interval: None,
        }
    }
}

impl MultipathOptions {
    /// クライアントのスケジューラーの一部が明示的に指定されているかを返す
    pub(crate) fn has_scheduler_overrides(&self) -> bool {
        self.data_scheduler.is_some() || self.retransmission.is_some()
    }

    /// 設定値を検証する
    ///
    /// 範囲外の値や、空のインターフェース名を含む場合はエラーを返す。`mode` が `Off` の
    /// 場合は、Multipath 固有の設定が既定のままであることも検証する。エラーの文字列は
    /// 利用者向けの設定エラーとしてそのまま表示できる。
    pub fn validate(&self) -> Result<(), String> {
        if !self.mode.is_enabled() {
            // 既定値と比較し、Off のまま Multipath 固有の設定が残っていないかを見る。
            // 既定値を 1 箇所 (Default 実装) に保つため、ここで数値を書かない。
            let defaults = Self::default();
            if self.local_bind.is_some()
                || self.interface_filter != defaults.interface_filter
                || self.max_paths != defaults.max_paths
                || self.initial_max_path_id != defaults.initial_max_path_id
                || self.network_monitor_interval.is_some()
                || self.keep_alive_interval.is_some()
                || self.has_scheduler_overrides()
                || self.loss_detection.is_some()
                || !self.explicit_paths.is_empty()
                || self.stats_interval.is_some()
            {
                return Err(
                    "multipath settings require a multipath mode other than off".to_string()
                );
            }
        }
        if self.max_paths == 0 {
            return Err("multipath max_paths must be greater than zero".to_string());
        }
        if self.max_paths > MAX_PATH_ID as usize {
            return Err(format!(
                "multipath max_paths must be at most {MAX_PATH_ID}: {}",
                self.max_paths
            ));
        }
        if self.initial_max_path_id == 0 {
            return Err("multipath initial_max_path_id must be greater than zero".to_string());
        }
        if self.initial_max_path_id > MAX_PATH_ID {
            return Err(format!(
                "multipath initial_max_path_id must be at most {MAX_PATH_ID}: {}",
                self.initial_max_path_id
            ));
        }
        if let Some(interval) = self.network_monitor_interval
            && interval.is_zero()
        {
            return Err("multipath network monitor interval must be greater than zero".to_string());
        }
        if let Some(interval) = self.keep_alive_interval
            && interval.is_zero()
        {
            return Err("multipath keep-alive interval must be greater than zero".to_string());
        }
        if let Some(interval) = self.stats_interval
            && interval.is_zero()
        {
            return Err("multipath statistics interval must be greater than zero".to_string());
        }
        if self.explicit_paths.len() > self.initial_max_path_id as usize {
            return Err(format!(
                "multipath explicit paths must not exceed initial_max_path_id: {} > {}",
                self.explicit_paths.len(),
                self.initial_max_path_id
            ));
        }
        for path in &self.explicit_paths {
            if let Some(remote) = path.remote
                && remote.port() == 0
            {
                return Err(format!(
                    "multipath explicit path remote port must be greater than zero: {remote}"
                ));
            }
        }
        if let InterfaceFilter::Allow(names) | InterfaceFilter::Deny(names) = &self.interface_filter
        {
            if names.is_empty() {
                return Err(
                    "multipath interface filter must contain at least one interface name"
                        .to_string(),
                );
            }
            if let Some(name) = names.iter().find(|name| name.trim().is_empty()) {
                return Err(format!(
                    "multipath interface name must not be empty: {name:?}"
                ));
            }
        }
        Ok(())
    }
}

/// カンマ区切りのインターフェース名を解釈する
///
/// 前後の空白を取り除く。空の要素を含む場合はエラーを返す。CLI の
/// `--multipath-interface` / `--multipath-interface-deny` が使う。
pub fn parse_interface_names(value: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = value
        .split(',')
        .map(|name| name.trim().to_string())
        .collect();
    if names.iter().any(String::is_empty) {
        return Err(format!(
            "multipath interface list must contain non-empty comma-separated names: {value:?}"
        ));
    }
    Ok(names)
}

/// カンマ区切りの明示パス指定を解釈する
///
/// 各要素は `LOCAL` または `LOCAL=REMOTE` の形式である。`LOCAL` と `REMOTE` は
/// ポート番号を含むソケットアドレスで、IPv6 アドレスは `[ADDR]:PORT` と角括弧で
/// 囲む。ローカルのポート 0 は OS による自動割り当てを表す。空の要素、空の
/// アドレス、リモートのポート 0 は拒否する。
///
/// CLI の `--multipath-open-path` が使う。
pub fn parse_explicit_paths(value: &str) -> Result<Vec<ExplicitPath>, String> {
    let mut paths = Vec::new();
    for spec in value.split(',') {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err(format!(
                "multipath explicit path list must not contain empty entries: {value:?}"
            ));
        }
        let (local, remote) = match spec.split_once('=') {
            Some((local, remote)) => (local.trim(), Some(remote.trim())),
            None => (spec, None),
        };
        if local.is_empty() {
            return Err(format!(
                "multipath explicit path local address is empty: {spec:?}"
            ));
        }
        let local: SocketAddr = local
            .parse()
            .map_err(|_| format!("multipath explicit path local address is invalid: {local:?}"))?;
        let remote = match remote {
            Some(remote) => {
                if remote.is_empty() {
                    return Err(format!(
                        "multipath explicit path remote address is empty: {spec:?}"
                    ));
                }
                let remote: SocketAddr = remote.parse().map_err(|_| {
                    format!("multipath explicit path remote address is invalid: {remote:?}")
                })?;
                if remote.port() == 0 {
                    return Err(format!(
                        "multipath explicit path remote port must be greater than zero: {remote}"
                    ));
                }
                Some(remote)
            }
            None => None,
        };
        paths.push(ExplicitPath { local, remote });
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// モードの文字列表現とパースが往復すること
    #[test]
    fn multipath_mode_round_trips() {
        for mode in [
            MultipathMode::Off,
            MultipathMode::Handover,
            MultipathMode::Aggregate,
            MultipathMode::Backup,
        ] {
            assert_eq!(
                MultipathMode::parse(mode.as_str()).expect("解釈できること"),
                mode,
                "文字列表現をパースすると元のモードに戻ること: {}",
                mode.as_str()
            );
        }
    }

    /// 未知のモードは受け付ける値の一覧を含めて拒否すること
    #[test]
    fn multipath_mode_rejects_unknown_values() {
        let error = MultipathMode::parse("redundant").expect_err("未知のモードは拒否すること");
        assert!(
            error.contains("off, handover, aggregate, backup"),
            "受け付ける値の一覧を含めること: {error}"
        );
    }

    /// 既定値は Multipath を無効にし、tobi-quic の既定のパス数に合わせること
    #[test]
    fn multipath_options_default_to_disabled() {
        let options = MultipathOptions::default();
        assert_eq!(options.mode, MultipathMode::Off);
        assert!(options.local_bind.is_none());
        assert_eq!(options.interface_filter, InterfaceFilter::All);
        assert_eq!(options.max_paths, 2);
        assert_eq!(options.initial_max_path_id, 4);
        assert!(options.network_monitor_interval.is_none());
        assert!(options.keep_alive_interval.is_none());
        assert!(options.explicit_paths.is_empty());
        assert!(options.stats_interval.is_none());
        options.validate().expect("既定値は妥当であること");
    }

    /// 範囲外のパス数と Path ID を拒否すること
    #[test]
    fn multipath_options_reject_out_of_range_path_counts() {
        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            max_paths: 0,
            ..MultipathOptions::default()
        };
        assert!(options.validate().is_err(), "max_paths 0 は拒否すること");

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            max_paths: MAX_PATH_ID as usize + 1,
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "max_paths が上限を超える場合は拒否すること"
        );

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            initial_max_path_id: 0,
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "initial_max_path_id 0 は拒否すること"
        );

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            initial_max_path_id: MAX_PATH_ID + 1,
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "initial_max_path_id が上限を超える場合は拒否すること"
        );
    }

    /// 0 の監視間隔と keep-alive 間隔を拒否すること
    #[test]
    fn multipath_options_reject_zero_intervals() {
        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            network_monitor_interval: Some(Duration::ZERO),
            ..MultipathOptions::default()
        };
        assert!(options.validate().is_err(), "監視間隔 0 は拒否すること");

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            keep_alive_interval: Some(Duration::ZERO),
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "keep-alive 間隔 0 は拒否すること"
        );

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            stats_interval: Some(Duration::ZERO),
            ..MultipathOptions::default()
        };
        assert!(options.validate().is_err(), "統計間隔 0 は拒否すること");
    }

    /// 明示パスの数が Path ID の上限を超える場合を拒否すること
    #[test]
    fn multipath_options_reject_too_many_explicit_paths() {
        let path = ExplicitPath {
            local: "127.0.0.1:0"
                .parse()
                .expect("ループバックアドレスのリテラルを解析できること"),
            remote: None,
        };
        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            initial_max_path_id: 1,
            explicit_paths: vec![path, path],
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "明示パスが Path ID の上限を超える場合は拒否すること"
        );
    }

    /// 明示パスのリモートポート 0 を拒否すること
    #[test]
    fn multipath_options_reject_zero_explicit_remote_port() {
        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            explicit_paths: vec![ExplicitPath {
                local: "127.0.0.1:0"
                    .parse()
                    .expect("ループバックアドレスのリテラルを解析できること"),
                remote: Some(
                    "127.0.0.1:0"
                        .parse()
                        .expect("ループバックアドレスのリテラルを解析できること"),
                ),
            }],
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "リモートポート 0 は拒否すること"
        );
    }

    /// 空のインターフェース名を拒否すること
    #[test]
    fn multipath_options_reject_empty_interface_names() {
        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            interface_filter: InterfaceFilter::Allow(Vec::new()),
            ..MultipathOptions::default()
        };
        assert!(options.validate().is_err(), "空の許可リストは拒否すること");

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            interface_filter: InterfaceFilter::Deny(vec!["eth0".to_string(), " ".to_string()]),
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "空白だけのインターフェース名は拒否すること"
        );
    }

    /// モードが Off なのに Multipath 固有の設定が残っている場合を拒否すること
    #[test]
    fn multipath_options_reject_settings_with_off_mode() {
        let options = MultipathOptions {
            keep_alive_interval: Some(Duration::from_secs(10)),
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "モードが Off のときは Multipath 固有の設定を残さないこと"
        );
    }

    /// カンマ区切りのインターフェース名を前後の空白を除いて解釈すること
    #[test]
    fn parse_interface_names_trims_names() {
        assert_eq!(
            parse_interface_names("en0, wlan0").expect("解釈できること"),
            vec!["en0".to_string(), "wlan0".to_string()],
            "名前の前後の空白を取り除くこと"
        );
    }

    /// 空の要素を含むインターフェース名の一覧を拒否すること
    #[test]
    fn parse_interface_names_rejects_empty_entries() {
        for value in ["", "en0,", ",wlan0", "en0,,wlan0", "en0, ,wlan0"] {
            assert!(
                parse_interface_names(value).is_err(),
                "空の要素を含む一覧を拒否すること: {value:?}"
            );
        }
    }

    /// 明示パスの指定をローカルとリモートに分解すること
    #[test]
    fn parse_explicit_paths_accepts_ipv4_and_ipv6() {
        let paths = parse_explicit_paths("127.0.0.1:0=127.0.0.1:4433, [::1]:0=[::1]:4433")
            .expect("解釈できること");
        assert_eq!(paths.len(), 2, "2 本のパスを解釈すること");
        assert_eq!(
            paths[0],
            ExplicitPath {
                local: "127.0.0.1:0".parse().expect("解析できること"),
                remote: Some("127.0.0.1:4433".parse().expect("解析できること")),
            },
            "IPv4 のローカルとリモートを解釈すること"
        );
        assert_eq!(
            paths[1],
            ExplicitPath {
                local: "[::1]:0".parse().expect("解析できること"),
                remote: Some("[::1]:4433".parse().expect("解析できること")),
            },
            "IPv6 のローカルとリモートを解釈すること"
        );
    }

    /// リモートを省略した明示パスを解釈すること
    #[test]
    fn parse_explicit_paths_accepts_local_only() {
        let paths = parse_explicit_paths("192.0.2.1:0").expect("解釈できること");
        assert_eq!(
            paths,
            vec![ExplicitPath {
                local: "192.0.2.1:0".parse().expect("解析できること"),
                remote: None,
            }],
            "リモートを省略できること"
        );
    }

    /// 空の要素や不正なアドレスを拒否すること
    #[test]
    fn parse_explicit_paths_rejects_invalid_entries() {
        for value in [
            "",
            "127.0.0.1:0,",
            ",127.0.0.1:0",
            "127.0.0.1:0,,127.0.0.1:0",
            "127.0.0.1",
            "127.0.0.1:0=",
            "=127.0.0.1:4433",
            "127.0.0.1:0=127.0.0.1:0",
        ] {
            assert!(
                parse_explicit_paths(value).is_err(),
                "不正な明示パスを拒否すること: {value:?}"
            );
        }
    }
}
