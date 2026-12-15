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

/// 冗長スケジューラーで 1 回の送信機会に複製できる最大パス数
///
/// tobi-quic の送信経路が冗長送信に使う上限に合わせる。実際に複製するパス数は、
/// この値、利用可能なパス数、[`DataScheduler::Redundant`] の `max_paths` の最小になる。
pub const MAX_REDUNDANT_PATHS: u8 = 8;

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
    /// 最短 RTT のパスを選ぶ
    MinRtt,
    /// 送信完了時間の推定値が最小のパスを選ぶ
    MinCompletionTime,
    /// 遅いパスへの送信を抑制する BLEST-like スケジューラー
    BlestLike,
    /// 利用可能なパスへ順番に振り分ける
    RoundRobin,
    /// パスごとの帯域推定に基づき、推定遅延が最小のパスを選ぶ
    RateAware,
    /// パスの帯域推定に比例して送信を振り分ける
    WeightedRoundRobin,
    /// 実測の配送レートに比例して送信を振り分ける
    WeightedRoundRobinDeliveryRate,
    /// 先頭パケットの完了時刻が最小のパスを選ぶ BLEST 相当のスケジューラー
    Blest,
    /// 同じ STREAM データを送信可能な最大 `max_paths` 本のパスに送る
    ///
    /// DATAGRAM は複製しない。`max_paths` は 1〜8 でなければならない。
    /// 実際に複製するパス数は、利用可能なパス数とこの値の小さい方になる。
    Redundant { max_paths: u8 },
}

impl DataScheduler {
    /// CLI の値を解釈する
    ///
    /// `redundant` の最大パス数は 2 になる。別の値を使う場合は、解釈した値を
    /// `Redundant { max_paths }` へ置き換える。
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "min-rtt" => Ok(Self::MinRtt),
            "min-completion-time" => Ok(Self::MinCompletionTime),
            "blest-like" => Ok(Self::BlestLike),
            "round-robin" => Ok(Self::RoundRobin),
            "rate-aware" => Ok(Self::RateAware),
            "weighted-round-robin" => Ok(Self::WeightedRoundRobin),
            "weighted-round-robin-delivery-rate" => Ok(Self::WeightedRoundRobinDeliveryRate),
            "blest" => Ok(Self::Blest),
            "redundant" => Ok(Self::Redundant { max_paths: 2 }),
            other => Err(format!(
                "unsupported multipath data scheduler: {other} (supported values: min-rtt, \
                 min-completion-time, blest-like, round-robin, rate-aware, weighted-round-robin, \
                 weighted-round-robin-delivery-rate, blest, redundant)"
            )),
        }
    }
}

/// ネイティブ QUIC クライアントが ACK を返送するパスの選択
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckPathPolicy {
    /// 最短 RTT のパスに ACK を返す
    ShortestPath,
    /// ACK の対象となるデータを受信したパスに ACK を返す
    SamePath,
    /// ACK の返送パスを一定期間固定する
    Sticky,
}

impl AckPathPolicy {
    /// CLI の値を解釈する
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "shortest-path" => Ok(Self::ShortestPath),
            "same-path" => Ok(Self::SamePath),
            "sticky" => Ok(Self::Sticky),
            other => Err(format!(
                "unsupported multipath ACK path policy: {other} (supported values: \
                 shortest-path, same-path, sticky)"
            )),
        }
    }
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
    /// 重要なデータだけを複製して再送する
    SelectiveDuplicate,
}

impl RetransmissionPolicy {
    /// CLI の値を解釈する
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "same-path-then-cross-path" => Ok(Self::SamePathThenCrossPath),
            "cross-path-immediate" => Ok(Self::CrossPathImmediate),
            "earliest-recovery-path" => Ok(Self::EarliestRecoveryPath),
            "selective-duplicate" => Ok(Self::SelectiveDuplicate),
            other => Err(format!(
                "unsupported multipath retransmission policy: {other} (supported values: \
                 same-path-then-cross-path, cross-path-immediate, earliest-recovery-path, \
                 selective-duplicate)"
            )),
        }
    }
}

/// Multipath QUIC のパケット損失検出の閾値の選択
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossDetection {
    /// tobi-quic の既定の再順序トレランスを使う
    Tolerant,
    /// 再順序トレランスを外し、RFC 9002 Section 6.1.1 / 6.1.2 の推奨閾値を使う
    Rfc9002,
}

impl LossDetection {
    /// CLI の値を解釈する
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "tolerant" => Ok(Self::Tolerant),
            "rfc9002" => Ok(Self::Rfc9002),
            other => Err(format!(
                "unsupported multipath loss detection: {other} (supported values: tolerant, \
                 rfc9002)"
            )),
        }
    }
}

/// ネイティブ QUIC クライアントの輻輳制御アルゴリズムの選択
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionControl {
    /// NewReno (RFC 9002 Section 7)
    NewReno,
    /// CUBIC (RFC 9438)
    Cubic,
    /// BBRv2 (draft-cardwell-iccrg-bbr-congestion-control-02)
    BbrV2,
    /// BBRv3 (draft-ietf-ccwg-bbr-07)
    BbrV3,
    /// CUBACK (draft-kazuho-ccwg-cuback-01)
    Cuback,
    /// アンカー結合 BBRv3 (tobi-quic 独自の公平性向けアルゴリズム)
    ///
    /// アンカーは配送レートから自動推定し、ジッタ向けの推定頑健化は
    /// tobi-quic の既定値を使う。
    Balm,
    /// LIA 結合輻輳制御 (RFC 6356)
    Lia,
}

impl CongestionControl {
    /// CLI の値を解釈する
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "newreno" => Ok(Self::NewReno),
            "cubic" => Ok(Self::Cubic),
            "bbrv2" => Ok(Self::BbrV2),
            "bbrv3" => Ok(Self::BbrV3),
            "cuback" => Ok(Self::Cuback),
            "balm" => Ok(Self::Balm),
            "lia" => Ok(Self::Lia),
            other => Err(format!(
                "unsupported multipath congestion control: {other} (supported values: newreno, \
                 cubic, bbrv2, bbrv3, cuback, balm, lia)"
            )),
        }
    }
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
    /// 同時に保持するパスの上限
    ///
    /// 初期パスを含む。`open_path` で明示的に開くパスはこの上限では制限しないが、
    /// 開いたパスはアクティブなパス数に数えられるため、自動開設はその分だけ早く止まる。
    /// tobi-quic の `MultipathConfig::max_paths` に対応する。
    pub max_paths: usize,
    /// 自分が通知する追加パスの Path ID の上限
    ///
    /// 接続の生存期間で使い回さないため、接続中に開ける追加パスの総数の上限になる。
    /// 64 を超える値は指定できない。自動開設と明示パスの両方を同時に使う場合は、
    /// `max_paths - 1 + explicit_paths.len()` 以上でなければならない。
    pub initial_max_path_id: u32,
    /// 同時に実行するパス検証の上限
    ///
    /// 未検証の追加パスと migration を同時に検証する数の上限である
    /// (RFC 10069 Section 7.2)。1 以上でなければならない。
    pub max_concurrent_validations: usize,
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
    /// クライアントの ACK 返送パスの選択。`None` はモードの既定を維持する。
    pub ack_path: Option<AckPathPolicy>,
    /// クライアントの再送パスの選択。`None` はモードの既定を維持する。
    pub retransmission: Option<RetransmissionPolicy>,
    /// 損失検出の閾値の選択。`None` は tobi-quic の既定を維持する。
    pub loss_detection: Option<LossDetection>,
    /// クライアントの輻輳制御アルゴリズム。`None` はモードの既定を維持する。
    ///
    /// `Aggregate` の既定は BBRv3、それ以外のモードの既定は CUBIC である。
    pub congestion_control: Option<CongestionControl>,
    /// 接続後に明示的に開く追加パス
    ///
    /// ネットワーク監視による自動開設とは独立して開かれるが、開いたパスはアクティブな
    /// パス数に数えられる。空の場合は何も開かない。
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
            max_concurrent_validations: 4,
            network_monitor_interval: None,
            keep_alive_interval: None,
            data_scheduler: None,
            ack_path: None,
            retransmission: None,
            loss_detection: None,
            congestion_control: None,
            explicit_paths: Vec::new(),
            stats_interval: None,
        }
    }
}

impl MultipathOptions {
    /// クライアントのスケジューラーの一部が明示的に指定されているかを返す
    pub(crate) fn has_scheduler_overrides(&self) -> bool {
        self.data_scheduler.is_some() || self.ack_path.is_some() || self.retransmission.is_some()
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
                || self.max_concurrent_validations != defaults.max_concurrent_validations
                || self.network_monitor_interval.is_some()
                || self.keep_alive_interval.is_some()
                || self.has_scheduler_overrides()
                || self.loss_detection.is_some()
                || self.congestion_control.is_some()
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
        // 自動開設は初期パスを含めた同時パス数が max_paths に達するまで行われる。
        // 明示パスは max_paths とは独立に開かれるため、Path ID は自動開設の最大
        // (max_paths - 1 本) と明示パスの合計を確保する。両者が重なる場合も、
        // 自動開設が先に進んだ後で明示パスを開く可能性を考えて合計を上限にする。
        let required_path_id_limit = self
            .max_paths
            .saturating_sub(1)
            .saturating_add(self.explicit_paths.len());
        if required_path_id_limit > MAX_PATH_ID as usize {
            return Err(format!(
                "multipath max_paths and explicit_paths require Path IDs beyond {MAX_PATH_ID}: max_paths={}, explicit_paths={}",
                self.max_paths,
                self.explicit_paths.len()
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
        if (self.initial_max_path_id as usize) < required_path_id_limit {
            return Err(format!(
                "multipath initial_max_path_id must be at least {required_path_id_limit} for max_paths={} and explicit_paths={}: {}",
                self.max_paths,
                self.explicit_paths.len(),
                self.initial_max_path_id
            ));
        }
        if self.max_concurrent_validations == 0 {
            return Err(
                "multipath max_concurrent_validations must be greater than zero".to_string(),
            );
        }
        if let Some(DataScheduler::Redundant { max_paths }) = self.data_scheduler {
            if max_paths == 0 {
                return Err("multipath redundant max_paths must be greater than zero".to_string());
            }
            if max_paths > MAX_REDUNDANT_PATHS {
                return Err(format!(
                    "multipath redundant max_paths must be at most {MAX_REDUNDANT_PATHS}: {max_paths}"
                ));
            }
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

    /// データスケジューラーの CLI 値をすべて解釈できること
    #[test]
    fn data_scheduler_parses_all_values() {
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
            assert_eq!(
                DataScheduler::parse(value).expect("解釈できること"),
                expected,
                "データスケジューラーの値: {value}"
            );
        }
    }

    /// ACK 返送パスの CLI 値をすべて解釈できること
    #[test]
    fn ack_path_policy_parses_all_values() {
        for (value, expected) in [
            ("shortest-path", AckPathPolicy::ShortestPath),
            ("same-path", AckPathPolicy::SamePath),
            ("sticky", AckPathPolicy::Sticky),
        ] {
            assert_eq!(
                AckPathPolicy::parse(value).expect("解釈できること"),
                expected,
                "ACK 返送パスの値: {value}"
            );
        }
    }

    /// 再送パスの CLI 値をすべて解釈できること
    #[test]
    fn retransmission_policy_parses_all_values() {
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
            assert_eq!(
                RetransmissionPolicy::parse(value).expect("解釈できること"),
                expected,
                "再送パスの値: {value}"
            );
        }
    }

    /// 損失検出と輻輳制御の CLI 値をすべて解釈できること
    #[test]
    fn loss_detection_and_congestion_control_parse_all_values() {
        for (value, expected) in [
            ("tolerant", LossDetection::Tolerant),
            ("rfc9002", LossDetection::Rfc9002),
        ] {
            assert_eq!(
                LossDetection::parse(value).expect("解釈できること"),
                expected,
                "損失検出の値: {value}"
            );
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
            assert_eq!(
                CongestionControl::parse(value).expect("解釈できること"),
                expected,
                "輻輳制御の値: {value}"
            );
        }
    }

    /// 未知のスケジューラーと輻輳制御の値は受け付ける値の一覧を含めて拒否すること
    #[test]
    fn policy_enums_reject_unknown_values() {
        let cases = [
            (
                DataScheduler::parse("unknown").expect_err("未知の値は拒否すること"),
                "min-rtt, min-completion-time, blest-like, round-robin, rate-aware, \
                 weighted-round-robin, weighted-round-robin-delivery-rate, blest, redundant",
            ),
            (
                AckPathPolicy::parse("unknown").expect_err("未知の値は拒否すること"),
                "shortest-path, same-path, sticky",
            ),
            (
                RetransmissionPolicy::parse("unknown").expect_err("未知の値は拒否すること"),
                "same-path-then-cross-path, cross-path-immediate, earliest-recovery-path, \
                 selective-duplicate",
            ),
            (
                LossDetection::parse("unknown").expect_err("未知の値は拒否すること"),
                "tolerant, rfc9002",
            ),
            (
                CongestionControl::parse("unknown").expect_err("未知の値は拒否すること"),
                "newreno, cubic, bbrv2, bbrv3, cuback, balm, lia",
            ),
        ];
        for (error, expected) in cases {
            assert!(
                error.contains(expected),
                "受け付ける値の一覧を含めること: {error}"
            );
        }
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
        assert_eq!(options.max_concurrent_validations, 4);
        assert!(options.network_monitor_interval.is_none());
        assert!(options.keep_alive_interval.is_none());
        assert!(options.data_scheduler.is_none());
        assert!(options.ack_path.is_none());
        assert!(options.retransmission.is_none());
        assert!(options.loss_detection.is_none());
        assert!(options.congestion_control.is_none());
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

    /// 0 の同時検証数と範囲外の冗長パス数を拒否すること
    #[test]
    fn multipath_options_reject_invalid_concurrent_validations_and_redundant_paths() {
        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            max_concurrent_validations: 0,
            ..MultipathOptions::default()
        };
        assert!(options.validate().is_err(), "同時検証数 0 は拒否すること");

        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            data_scheduler: Some(DataScheduler::Redundant { max_paths: 0 }),
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "冗長送信のパス数 0 は拒否すること"
        );

        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            data_scheduler: Some(DataScheduler::Redundant {
                max_paths: MAX_REDUNDANT_PATHS,
            }),
            ..MultipathOptions::default()
        };
        options
            .validate()
            .expect("冗長送信のパス数は上限ちょうどまで指定できること");

        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            data_scheduler: Some(DataScheduler::Redundant {
                max_paths: MAX_REDUNDANT_PATHS + 1,
            }),
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "冗長送信のパス数が tobi-quic の上限を超える場合は拒否すること"
        );
    }

    /// Path ID の上限は自動開設と明示パスの合計以上でなければならないこと
    #[test]
    fn multipath_options_require_enough_path_ids() {
        // 自動開設は初期パスを含めたパス数が max_paths に達するまで行われるため、
        // max_paths=4 なら追加の Path ID は最大 3 本あればよい。
        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            max_paths: 4,
            initial_max_path_id: 3,
            ..MultipathOptions::default()
        };
        options
            .validate()
            .expect("自動開設だけなら max_paths - 1 で足りること");

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            max_paths: 4,
            initial_max_path_id: 2,
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "自動開設に必要な Path ID が足りない場合は拒否すること"
        );

        // 明示パスは自動開設とは別に開かれるため、自動開設の最大と明示パス数の
        // 合計を Path ID の上限として確保する。
        let path = ExplicitPath {
            local: "127.0.0.1:0"
                .parse()
                .expect("ループバックアドレスのリテラルを解析できること"),
            remote: None,
        };
        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            max_paths: 4,
            initial_max_path_id: 4,
            explicit_paths: vec![path],
            ..MultipathOptions::default()
        };
        options
            .validate()
            .expect("max_paths=4 と明示 1 本は Path ID 4 までで足りること");

        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            explicit_paths: vec![path, path],
            max_paths: 64,
            initial_max_path_id: 64,
            ..MultipathOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "Path ID の上限 64 を超える組み合わせは拒否すること"
        );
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

        for options in [
            MultipathOptions {
                ack_path: Some(AckPathPolicy::Sticky),
                ..MultipathOptions::default()
            },
            MultipathOptions {
                congestion_control: Some(CongestionControl::BbrV3),
                ..MultipathOptions::default()
            },
            MultipathOptions {
                max_concurrent_validations: 8,
                ..MultipathOptions::default()
            },
            MultipathOptions {
                data_scheduler: Some(DataScheduler::Redundant { max_paths: 3 }),
                ..MultipathOptions::default()
            },
        ] {
            assert!(
                options.validate().is_err(),
                "モードが Off のときは追加した Multipath 設定も拒否すること: {options:?}"
            );
        }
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
