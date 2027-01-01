//! tobi-quic を使うヘルパー
//!
//! ネイティブ QUIC と、WebTransport over HTTP/3 の QUIC 層が共有する。

use bytes::Bytes;
use tobi_quic::PathEvent;
use tobi_quic::core::connection::ConnectionConfig;
use tobi_quic::core::time::Duration as TobiDuration;
use tobi_quic::{Connection, DatagramConfig, ReceiveStream};

use super::{QuicError, StopSendingObserved, StopSendingReceiver};
use crate::error::{Result, TransportError};
use crate::multipath::{
    AckPathPolicy, CongestionControl, DataScheduler, InterfaceFilter, LossDetection, MultipathMode,
    MultipathOptions, RetransmissionPolicy,
};

/// 接続で広告する transport parameter を構築する
///
/// 窓の大きさは、想定する最高ビットレート (4K / 8K の 30 Mbps、2s GOP で
/// 1 group ≒ 7.5MB) を基準に決める。
///
/// - stream 窓 (16 MiB): 30 Mbps でも 2 group 以上を保持できる。credit の返却は
///   消費の半分で行うため、窓が group より小さいと group の途中で送信が止まりうる
/// - 接続窓 (48 MiB): 映像 1 本 + 音声の複数本 + catalog を同時に保持できるぶん
/// - stream 数 (1,000): relay は音声の subgroup stream を 10 秒程度で張り替えるため、
///   累積上限でも長時間の購読に耐える余裕である。FIN を受けて閉じた stream 分は
///   MAX_STREAMS で回収される
///
/// 窓を大きくする代償として、relay が窓ぶんのデータを送信バッファに溜められるため、
/// 購読の遅延の上限が「窓 ÷ ビットレート」で伸びる (30 Mbps で stream 窓 16 MiB なら
/// 最大 4.3 秒)。live でさらに低遅延が要る場合は、窓を縮めるか、消費レートに応じて
/// 窓を伸ばす auto-tune を入れる。
///
/// 遅延 ACK は RFC 9000 Section 13.2.2 の通常動作 (2 個の ack-eliciting パケットを
/// 受けるまで遅延し、max_ack_delay 以内に送る) である。tobi-quic の既定は
/// rebind 時の interop 問題を避けるため無効になっているが、この example では
/// 明示的に有効にする。既定の毎パケット即時 ACK を sora-moq の relay へ使うと、
/// relay のコネクションプロセスが ACK 処理で飽和し、RTT を処理時刻で計測している
/// (kernel 到着時刻を使わない) ため RTT 見積もりが膨らみ、pacing rate =
/// N × cwnd / smoothed_rtt が滑らかに減衰して購読が止まることを実環境で確認した。
///
/// WebTransport のクライアントも同じ値を使う。
pub(crate) fn build_transport_config() -> ConnectionConfig {
    // 遅延 ACK (RFC 9000 Section 13.2.2)。既定 (毎パケット即時 ACK) から変更する
    let mut config = ConnectionConfig {
        delayed_ack: true,
        ..Default::default()
    };

    // ピア (relay) が開ける単方向 stream の累積上限
    config.transport_params.initial_max_streams_uni = 1_000;
    // ピア (relay) が開ける双方向 stream の累積上限
    config.transport_params.initial_max_streams_bidi = 1_000;
    // 接続レベルで受け入れを許す総バイト数
    config.transport_params.initial_max_data = 48 * 1024 * 1024;
    // 単方向 stream (relay -> subscriber の data stream) 1 本あたりの窓
    config.transport_params.initial_max_stream_data_uni = 16 * 1024 * 1024;
    config.transport_params.initial_max_stream_data_bidi_local = 16 * 1024 * 1024;
    config.transport_params.initial_max_stream_data_bidi_remote = 16 * 1024 * 1024;
    // Multipath を使わない接続では、パスの追加を許可しない。tobi-quic の既定は 4 で、
    // ピアが追加パスを開けるとパス検証のためのソケットとタスクが増える。Multipath を
    // 使う場合だけ build_multipath_transport_config が上書きする。
    config.transport_params.initial_max_path_id = None;
    // 応答しない peer との接続が残り続けないよう、30 秒でアイドルタイムアウトする。
    // tobi-quic の既定は 0 (無効) であるため明示する。
    config.transport_params.max_idle_timeout = 30_000;
    config
}

/// Multipath QUIC を有効にする transport parameter を構築する
///
/// `build_transport_config` を基に、Path ID の上限、待機パスの keep-alive、損失検出を設定する。
/// パスの使い方とインターフェースのフィルタは `ClientBuilder::with_multipath` が
/// `MultipathConfig` で上書きするため、ここでは設定しない。
pub(crate) fn build_multipath_transport_config(options: &MultipathOptions) -> ConnectionConfig {
    let mut config = build_transport_config();
    config.transport_params.initial_max_path_id = Some(options.initial_max_path_id);
    // 待機パスを middlebox のタイムアウトで失わないよう keep-alive を設定する
    // (RFC 10069 Section 5.9)。未指定の場合は max_idle_timeout から間隔を決める。
    config.keep_alive_interval = options.keep_alive_interval.map(tobi_duration);
    if options.loss_detection == Some(LossDetection::Rfc9002) {
        // RFC 9002 Section 6.1.1 / 6.1.2 の閾値を使い、再順序許容による検出の遅れをなくす。
        config.loss_detection.reorder_tolerance = None;
    }
    config
}

/// std の Duration を tobi-quic の Duration へ変換する
///
/// tobi-quic はマイクロ秒の u64 で保持する。u64 に収まらない値は上限へ飽和させる。
fn tobi_duration(duration: std::time::Duration) -> TobiDuration {
    let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
    TobiDuration::from_micros(micros)
}

/// tokio-moq の Multipath 設定を tobi-quic の `MultipathConfig` へ変換する
///
/// `MultipathMode::Off` の場合は `None` を返す。呼び出し側は `Some` のときだけ
/// `ClientBuilder::with_multipath` を呼ぶ。
pub(crate) fn build_multipath_config(
    options: &MultipathOptions,
) -> Option<tobi_quic::MultipathConfig> {
    let mode = match options.mode {
        MultipathMode::Off => return None,
        MultipathMode::Handover => tobi_quic::MultipathMode::Handover,
        MultipathMode::Aggregate => tobi_quic::MultipathMode::Aggregate,
        MultipathMode::Backup => tobi_quic::MultipathMode::Backup,
    };
    let interface_filter = match &options.interface_filter {
        InterfaceFilter::All => tobi_quic::InterfaceFilter::All,
        InterfaceFilter::Allow(names) => tobi_quic::InterfaceFilter::Allow(names.clone()),
        InterfaceFilter::Deny(names) => tobi_quic::InterfaceFilter::Deny(names.clone()),
    };
    Some(tobi_quic::MultipathConfig {
        mode,
        interface_filter,
        max_paths: options.max_paths,
        initial_max_path_id: options.initial_max_path_id,
        max_concurrent_validations: options.max_concurrent_validations,
    })
}

/// Aggregate モードで複数パスを実際に使うためのスケジューラー構成
///
/// tobi-quic の既定は MinRtt であり、最短 RTT の 1 本にだけ新しいデータを載せる。
/// そのまま Aggregate モードにしても複数パスが使われないため、帯域推定に比例して
/// 振り分ける WeightedRoundRobin と、データを受信したパスで ACK を返す SamePath を
/// 組み合わせる。帯域を使うスケジューラーは BBR 系の輻輳制御と組み合わせる必要がある
/// (tobi-quic の Multipath の資料を参照)。
pub(crate) fn aggregate_scheduler_config() -> tobi_quic::SchedulerConfig {
    tobi_quic::SchedulerConfig {
        data: tobi_quic::DataSchedulerKind::WeightedRoundRobin,
        ack: tobi_quic::AckPathPolicyKind::SamePath,
        retx: tobi_quic::RetransmissionPolicyKind::SamePathThenCrossPath,
    }
}

/// Multipath のスケジューラー構成をモードの既定から組み立てる
///
/// データ送信、ACK 返送パス、再送のうち明示された項目だけを上書きする。
/// `None` のときはビルダーのベース設定をそのまま使う。
pub(crate) fn multipath_scheduler_config(
    options: &MultipathOptions,
    base: tobi_quic::SchedulerConfig,
) -> Option<tobi_quic::SchedulerConfig> {
    let mut config = match options.mode {
        MultipathMode::Off => return None,
        MultipathMode::Aggregate => aggregate_scheduler_config(),
        _ if options.has_scheduler_overrides() => base,
        _ => return None,
    };
    if let Some(data) = options.data_scheduler {
        config.data = match data {
            DataScheduler::MinRtt => tobi_quic::DataSchedulerKind::MinRtt,
            DataScheduler::MinCompletionTime => tobi_quic::DataSchedulerKind::MinCompletionTime,
            DataScheduler::BlestLike => tobi_quic::DataSchedulerKind::BlestLike,
            DataScheduler::RoundRobin => tobi_quic::DataSchedulerKind::RoundRobin,
            DataScheduler::RateAware => tobi_quic::DataSchedulerKind::RateAware,
            DataScheduler::WeightedRoundRobin => tobi_quic::DataSchedulerKind::WeightedRoundRobin,
            DataScheduler::WeightedRoundRobinDeliveryRate => {
                tobi_quic::DataSchedulerKind::WeightedRoundRobinDeliveryRate
            }
            DataScheduler::Blest => tobi_quic::DataSchedulerKind::Blest,
            DataScheduler::Redundant { max_paths } => {
                tobi_quic::DataSchedulerKind::Redundant { max_paths }
            }
        };
    }
    if let Some(ack_path) = options.ack_path {
        config.ack = match ack_path {
            AckPathPolicy::ShortestPath => tobi_quic::AckPathPolicyKind::ShortestPath,
            AckPathPolicy::SamePath => tobi_quic::AckPathPolicyKind::SamePath,
            AckPathPolicy::Sticky => tobi_quic::AckPathPolicyKind::Sticky,
        };
    }
    if let Some(retx) = options.retransmission {
        config.retx = match retx {
            RetransmissionPolicy::SamePathThenCrossPath => {
                tobi_quic::RetransmissionPolicyKind::SamePathThenCrossPath
            }
            RetransmissionPolicy::CrossPathImmediate => {
                tobi_quic::RetransmissionPolicyKind::CrossPathImmediate
            }
            RetransmissionPolicy::EarliestRecoveryPath => {
                tobi_quic::RetransmissionPolicyKind::EarliestRecoveryPath
            }
            RetransmissionPolicy::SelectiveDuplicate => {
                tobi_quic::RetransmissionPolicyKind::SelectiveDuplicate
            }
        };
    }
    Some(config)
}

/// Multipath の輻輳制御をモードの既定から組み立てる
///
/// 明示されたアルゴリズムを優先する。指定が無い場合は `Aggregate` の既定として
/// BBRv3 を選び、それ以外のモードではビルダーの既定 (CUBIC) を維持する。
pub(crate) fn multipath_congestion_control(
    options: &MultipathOptions,
) -> Option<tobi_quic::CongestionControlAlgorithm> {
    if let Some(congestion_control) = options.congestion_control {
        return Some(match congestion_control {
            CongestionControl::NewReno => tobi_quic::CongestionControlAlgorithm::NewReno,
            CongestionControl::Cubic => tobi_quic::CongestionControlAlgorithm::Cubic,
            CongestionControl::BbrV2 => tobi_quic::CongestionControlAlgorithm::BbrV2,
            // ProbeRTT は tobi-quic の既定 (仕様どおりの設定) を使う
            CongestionControl::BbrV3 => tobi_quic::CongestionControlAlgorithm::BbrV3 {
                probe_rtt: Default::default(),
            },
            CongestionControl::Cuback => tobi_quic::CongestionControlAlgorithm::Cuback,
            // Balm のアンカーは自動推定し、推定頑健化は tobi-quic の既定を使う。
            CongestionControl::Balm => tobi_quic::CongestionControlAlgorithm::Balm {
                anchor_bytes_per_second: None,
                robustness: Default::default(),
            },
            CongestionControl::Lia => tobi_quic::CongestionControlAlgorithm::Lia,
        });
    }
    (options.mode == MultipathMode::Aggregate).then_some(
        tobi_quic::CongestionControlAlgorithm::BbrV3 {
            probe_rtt: Default::default(),
        },
    )
}

/// WebTransport over HTTP/3 用の transport parameter を構築する
///
/// draft-ietf-webtrans-http3-17 §3.1: WebTransport の端点は空の `reset_stream_at`
/// transport parameter を広告する。ネイティブ QUIC は従来の
/// [`build_transport_config`] を使い、この設定を広告しない。
pub(crate) fn build_webtransport_transport_config() -> ConnectionConfig {
    let mut config = build_transport_config();
    config.transport_params.reset_stream_at = true;
    config
}

/// DATAGRAM を有効にする設定
///
/// MOQT は DATAGRAM (RFC 9221) で音声とメディアの一部を運ぶため、DATAGRAM を広告する。
pub(crate) fn datagram_config() -> DatagramConfig {
    DatagramConfig::default()
}

/// 受信ストリーム
///
/// tobi-quic の `receive_bytes` が所有 `Bytes` を返すため、バッファの管理も写しも要らない。
/// FIN とリセットの再読み取りは tobi-quic 側が冪等に扱うため、終端を覚える必要はない。
#[derive(Debug)]
pub struct RecvStream {
    /// tobi-quic の受信ストリーム
    inner: ReceiveStream,
}

impl RecvStream {
    /// 受信ストリームを包む
    pub(crate) fn new(inner: ReceiveStream) -> Self {
        Self { inner }
    }

    /// ストリーム ID を返す
    pub(crate) fn id(&self) -> u64 {
        self.inner.id()
    }

    /// データまたは FIN を受信する
    ///
    /// `Ok(Some(data))` はデータ、`Ok(None)` は FIN を表す。RESET_STREAM は
    /// [`QuicError::Reset`] として返す (Reliable Size を含む)。
    pub(crate) async fn receive(&mut self) -> std::result::Result<Option<Bytes>, QuicError> {
        let chunk = self
            .inner
            .receive_bytes(crate::qmux::READ_BUFFER_SIZE)
            .await
            .map_err(map_error)?;
        if !chunk.data.is_empty() {
            // FIN とデータが同じ読み取りで返ることがある。データを先に返し、
            // FIN は次の呼び出しで返す
            return Ok(Some(chunk.data));
        }
        if chunk.fin {
            return Ok(None);
        }
        // データも FIN も無い読み取りは、バッファ長が 0 のとき以外は起きない
        Err(QuicError::Other(
            "the stream returned neither data nor FIN".into(),
        ))
    }

    /// 受信方向へ STOP_SENDING を送出する
    pub(crate) async fn stop_sending(
        &mut self,
        error_code: u64,
    ) -> std::result::Result<(), QuicError> {
        self.inner.stop_sending(error_code).await.map_err(map_error)
    }

    /// drop 時の自動 STOP_SENDING に使うエラーコードを設定する
    ///
    /// セッション終了時は WT_SESSION_GONE を設定し、後からストリームを drop しても
    /// 監視タスクが送った中断と同じエラーコードになるようにする。
    pub(crate) fn set_drop_error_code(&mut self, error_code: u64) {
        self.inner.set_drop_error_code(error_code);
    }
}

/// 接続の観測タスク
///
/// 接続を確立したら、peer の STOP_SENDING を MOQT 層へ流すタスクを 1 本起動する。
///
/// tobi-quic は受信した STOP_SENDING を送信 API の失敗 (`StreamError::Stopped`) としてしか
/// 通知しないため、書き込みを続けない request stream では cancel の検知が遅れる。これを
/// 補うため、`Connection::accept_stop_sending` を待ち続けるタスクを立てる。
///
/// 観測は診断ではなく MOQT 層へ渡す必要のある情報であるため、`MOQT_PACKET_DIAG` の有無に
/// 関わらず常に行う。
///
/// タスクは接続が終了するか receiver が落ちると終わる。
pub(crate) fn spawn_connection_observer(connection: &Connection) -> StopSendingReceiver {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let connection = connection.clone();
    tokio::spawn(async move {
        // 接続が終了すると `accept_stop_sending` がエラーを返し、ループが終わる。
        // ループの終了で sender が drop され、receiver も閉じる
        while let Ok((stream_id, error_code)) = connection.accept_stop_sending().await {
            if tx
                .send(StopSendingObserved {
                    stream_id,
                    error_code,
                })
                .is_err()
            {
                // MOQT 層が観測を止めた。これ以上イベントを溜めない
                break;
            }
        }
    });
    rx
}

/// パスの開設・検証・切り替えを観測するタスクを起動する
///
/// Multipath QUIC を有効にした接続だけが使う。イベントは診断ログに出すだけで、MOQT 層の
/// 状態には影響しない。QUIC のパスは MOQT のセッションからは透過であり、MOQT の
/// メッセージはどのパスで運ばれても同じように処理できる。
///
/// タスクは接続が終了すると終わる。パスの検証失敗と peer のパス廃棄は、接続が継続して
/// いても通信品質に影響しうるため警告で出す (RFC 10069 Section 3.4)。
pub(crate) fn spawn_path_observer(connection: &Connection) {
    let connection = connection.clone();
    tokio::spawn(async move {
        // 接続が終了すると `accept_path_event` がエラーを返し、ループが終わる
        while let Ok(event) = connection.accept_path_event().await {
            log_path_event(event);
        }
    });
}

/// パス別の状態と累積統計を定期的にログに出す
///
/// パスごとの送受信量、RTT、輻輳ウィンドウ、損失を 1 行にまとめる。どのパスが
/// 実際にデータを運んでいるかを、パケットキャプチャやインターフェースの
/// カウンタなしで確認できるようにする。
pub(crate) fn spawn_path_stats(connection: &Connection, interval: std::time::Duration) {
    let connection = connection.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                // 接続が終了したら統計も止める
                _ = connection.closed() => return,
            }
            for path in connection.paths().await {
                tracing::info!(
                    path_id = path.handle.id(),
                    state = ?path.state,
                    status = ?path.status,
                    peer_status = ?path.peer_path_status,
                    smoothed_rtt_us =
                        u64::try_from(path.smoothed_rtt.as_micros()).unwrap_or(u64::MAX),
                    min_rtt_us = u64::try_from(path.min_rtt.as_micros()).unwrap_or(u64::MAX),
                    latest_rtt_us =
                        u64::try_from(path.latest_rtt.as_micros()).unwrap_or(u64::MAX),
                    congestion_window = path.congestion_window,
                    bytes_in_flight = path.bytes_in_flight,
                    pacing_rate = ?path.pacing_rate,
                    bandwidth_estimate = ?path.bandwidth_estimate,
                    pmtu = path.pmtu,
                    pto_count = path.pto_count,
                    sent_bytes = path.stats.sent_bytes,
                    sent_packets = path.stats.sent_packets,
                    received_bytes = path.stats.received_bytes,
                    received_packets = path.stats.received_packets,
                    lost_packets = path.stats.lost_packets,
                    retransmitted_packets = path.stats.retransmitted_packets,
                    "multipath path stats"
                );
            }
        }
    });
}

/// パスイベントをログに出す
///
/// Path ID は接続内で一意な識別子であり、ローカル / リモートのアドレスと合わせて
/// どの回線が使われているかを追えるようにする。
fn log_path_event(event: PathEvent) {
    match event {
        PathEvent::Opened {
            path,
            local_addr,
            remote_addr,
        } => tracing::info!(
            path_id = path.id(),
            %local_addr,
            %remote_addr,
            "multipath path opened"
        ),
        PathEvent::Validated { path } => {
            tracing::info!(path_id = path.id(), "multipath path validated")
        }
        PathEvent::ValidationFailed { path } => {
            tracing::warn!(path_id = path.id(), "multipath path validation failed")
        }
        PathEvent::StatusChanged { path, status } => {
            tracing::debug!(
                path_id = path.id(),
                ?status,
                "multipath path status changed"
            )
        }
        PathEvent::PeerStatusChanged { path, status } => {
            tracing::debug!(
                path_id = path.id(),
                ?status,
                "multipath peer path status changed"
            )
        }
        PathEvent::Closed { path } => {
            tracing::debug!(path_id = path.id(), "multipath path closed")
        }
        PathEvent::Abandoned { path, error_code } => tracing::warn!(
            path_id = path.id(),
            error_code,
            "multipath path abandoned by peer"
        ),
        PathEvent::Blocked { maximum_path_id } => tracing::debug!(
            maximum_path_id,
            "multipath peer is blocked by the path ID limit"
        ),
        PathEvent::ObservedAddress { path, addr } => {
            tracing::debug!(
                path_id = path.id(),
                %addr,
                "multipath observed address"
            )
        }
    }
}

/// 受信パケット数とロスト数を 1 秒ごとにログ出力する診断タスクを起動する
///
/// tobi-quic の公開 API は復号失敗の回数を通知しないため、「破棄」と「復号失敗」の
/// 内訳は取得できない。受信数とロスト数だけを追い、「パケットが来ていない」のか
/// 「来ているが損失している」のかを切り分ける。
///
/// 常時出力すると計測そのものを歪めるため、環境変数で明示的に有効化する。
pub(crate) fn spawn_packet_diagnostics(connection: &Connection) {
    if !super::packet_diag_enabled() {
        return;
    }
    tracing::warn!("packet diagnostics are enabled (MOQT_PACKET_DIAG=1)");
    let connection = connection.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                // 接続が終了したら診断も止める。カウンタは増えない
                _ = connection.closed() => return,
            }
            let stats = connection.stats().await;
            // 「パケットが来ていない」のか「来ているが復号に失敗している」のかを
            // 切り分けられるよう、破棄の内訳と STOP_SENDING の取りこぼしも出す。
            // バイト数と自側の送出量も出し、ピアの送出量の推移と ACK の量を追えるようにする
            tracing::warn!(
                "PKTDIAG received={} rx_bytes={} lost={} dropped={} dropped_decryption_failure={} \
                 dropped_invalid={} stop_sending_dropped={} sent={} tx_bytes={} retransmitted={}",
                stats.received_packets,
                stats.received_bytes,
                stats.lost_packets,
                stats.packet_dropped,
                stats.packet_dropped_decryption_failure,
                stats.packet_dropped_invalid,
                stats.stop_sending_dropped,
                stats.sent_packets,
                stats.sent_bytes,
                stats.retransmitted_packets,
            );
        }
    });
}

/// 接続をアプリケーションエラーで閉じる
///
/// tobi-quic の `close_application` は 62 ビット varint に収まらないコードを拒否する。
/// MOQT のコードは §13 (Grease) の greasing 値を含み u64 全域を取り得るため、
/// 収まらないコードは `UNKNOWN` (0) で閉じる。
///
/// 戻り値は実際に載せたコードである。
pub(crate) async fn close_application(connection: &Connection, code: u64) -> Result<u64> {
    let code = if code <= MAX_VARINT { code } else { 0 };
    connection
        .close_application(code, &[])
        .await
        .map_err(|e| TransportError::Quic(format!("failed to close the connection: {e}")))?;
    Ok(code)
}

/// QUIC の可変長整数で表せる最大値 (RFC 9000 §16)
const MAX_VARINT: u64 = (1 << 62) - 1;

/// tobi-quic のエラーを共通の QUIC エラーへ写す
pub(crate) fn map_error(error: tobi_quic::Error) -> QuicError {
    QuicError::from(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tobi_quic::{
        AckPathPolicyKind, CongestionControlAlgorithm, DataSchedulerKind, RetransmissionPolicyKind,
        SchedulerConfig,
    };

    /// RFC 9002 を明示した場合だけ再順序トレランスを外すこと
    #[test]
    fn multipath_loss_detection_changes_only_reorder_tolerance() {
        let base = build_transport_config();
        let default =
            tobi_quic::core::recovery::ReorderTolerance::new(32, TobiDuration::from_millis(250));
        for (loss_detection, expected) in [
            (None, Some(default)),
            (Some(LossDetection::Tolerant), Some(default)),
            (Some(LossDetection::Rfc9002), None),
        ] {
            let options = MultipathOptions {
                mode: MultipathMode::Aggregate,
                loss_detection,
                ..MultipathOptions::default()
            };
            let transport = build_multipath_transport_config(&options);
            assert_eq!(
                transport.loss_detection.reorder_tolerance, expected,
                "損失検出の選択: {loss_detection:?}"
            );
            // 損失検出は ACK と輻輳制御の設定を書き換えない。
            assert_eq!(transport.scheduler.ack, base.scheduler.ack);
            assert_eq!(transport.delayed_ack, base.delayed_ack);
            assert_eq!(transport.congestion_control, base.congestion_control);
        }
    }

    /// スケジューラーを明示しない場合は、モードごとに従来の構成を使うこと
    #[test]
    fn multipath_scheduler_keeps_mode_defaults() {
        let base = build_transport_config().scheduler;
        for mode in [
            MultipathMode::Off,
            MultipathMode::Handover,
            MultipathMode::Backup,
        ] {
            let options = MultipathOptions {
                mode,
                ..MultipathOptions::default()
            };
            assert_eq!(
                multipath_scheduler_config(&options, base),
                None,
                "モード: {mode:?}"
            );
        }
        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            ..MultipathOptions::default()
        };
        assert_eq!(
            multipath_scheduler_config(&options, base),
            Some(SchedulerConfig {
                data: DataSchedulerKind::WeightedRoundRobin,
                ack: AckPathPolicyKind::SamePath,
                retx: RetransmissionPolicyKind::SamePathThenCrossPath,
            }),
            "Aggregate の既定を維持すること"
        );
    }

    /// 上書きは指定された項目だけに反映し、同時に指定しても独立して反映すること
    #[test]
    fn multipath_scheduler_overrides_only_requested_components() {
        let base = build_transport_config().scheduler;
        let aggregate = aggregate_scheduler_config();
        let options = MultipathOptions {
            mode: MultipathMode::Aggregate,
            data_scheduler: Some(DataScheduler::Redundant { max_paths: 2 }),
            ..MultipathOptions::default()
        };
        let redundant = SchedulerConfig {
            data: DataSchedulerKind::Redundant { max_paths: 2 },
            ..aggregate
        };
        assert_eq!(multipath_scheduler_config(&options, base), Some(redundant));

        let options = MultipathOptions {
            ack_path: Some(AckPathPolicy::Sticky),
            retransmission: Some(RetransmissionPolicy::EarliestRecoveryPath),
            ..options
        };
        assert_eq!(
            multipath_scheduler_config(&options, base),
            Some(SchedulerConfig {
                ack: AckPathPolicyKind::Sticky,
                retx: RetransmissionPolicyKind::EarliestRecoveryPath,
                ..redundant
            })
        );

        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            retransmission: Some(RetransmissionPolicy::CrossPathImmediate),
            ..MultipathOptions::default()
        };
        assert_eq!(
            multipath_scheduler_config(&options, base),
            Some(SchedulerConfig {
                retx: RetransmissionPolicyKind::CrossPathImmediate,
                ..base
            }),
            "Aggregate 以外でも未指定の項目はモードの既定を維持すること"
        );
    }

    /// すべてのデータスケジューラーが tobi-quic の対応する設定へ変換されること
    #[test]
    fn multipath_data_scheduler_maps_every_choice() {
        let base = build_transport_config().scheduler;
        for (scheduler, expected) in [
            (DataScheduler::MinRtt, DataSchedulerKind::MinRtt),
            (
                DataScheduler::MinCompletionTime,
                DataSchedulerKind::MinCompletionTime,
            ),
            (DataScheduler::BlestLike, DataSchedulerKind::BlestLike),
            (DataScheduler::RoundRobin, DataSchedulerKind::RoundRobin),
            (DataScheduler::RateAware, DataSchedulerKind::RateAware),
            (
                DataScheduler::WeightedRoundRobin,
                DataSchedulerKind::WeightedRoundRobin,
            ),
            (
                DataScheduler::WeightedRoundRobinDeliveryRate,
                DataSchedulerKind::WeightedRoundRobinDeliveryRate,
            ),
            (DataScheduler::Blest, DataSchedulerKind::Blest),
            (
                DataScheduler::Redundant { max_paths: 3 },
                DataSchedulerKind::Redundant { max_paths: 3 },
            ),
        ] {
            let options = MultipathOptions {
                mode: MultipathMode::Handover,
                data_scheduler: Some(scheduler),
                ..MultipathOptions::default()
            };
            let config = multipath_scheduler_config(&options, base).expect("設定が返ること");
            assert_eq!(config.data, expected, "データスケジューラー: {scheduler:?}");
            assert_eq!(config.ack, base.ack, "ACK 返送パスの既定を維持すること");
            assert_eq!(config.retx, base.retx, "再送パスの既定を維持すること");
        }
    }

    /// ACK 返送パスと再送パスのすべての選択が tobi-quic の対応する設定へ変換されること
    #[test]
    fn multipath_ack_and_retransmission_map_every_choice() {
        let base = build_transport_config().scheduler;
        for (policy, expected) in [
            (AckPathPolicy::ShortestPath, AckPathPolicyKind::ShortestPath),
            (AckPathPolicy::SamePath, AckPathPolicyKind::SamePath),
            (AckPathPolicy::Sticky, AckPathPolicyKind::Sticky),
        ] {
            let options = MultipathOptions {
                mode: MultipathMode::Handover,
                ack_path: Some(policy),
                ..MultipathOptions::default()
            };
            let config = multipath_scheduler_config(&options, base).expect("設定が返ること");
            assert_eq!(config.ack, expected, "ACK 返送パス: {policy:?}");
            assert_eq!(config.data, base.data, "データ送信の既定を維持すること");
            assert_eq!(config.retx, base.retx, "再送パスの既定を維持すること");
        }
        for (policy, expected) in [
            (
                RetransmissionPolicy::SamePathThenCrossPath,
                RetransmissionPolicyKind::SamePathThenCrossPath,
            ),
            (
                RetransmissionPolicy::CrossPathImmediate,
                RetransmissionPolicyKind::CrossPathImmediate,
            ),
            (
                RetransmissionPolicy::EarliestRecoveryPath,
                RetransmissionPolicyKind::EarliestRecoveryPath,
            ),
            (
                RetransmissionPolicy::SelectiveDuplicate,
                RetransmissionPolicyKind::SelectiveDuplicate,
            ),
        ] {
            let options = MultipathOptions {
                mode: MultipathMode::Handover,
                retransmission: Some(policy),
                ..MultipathOptions::default()
            };
            let config = multipath_scheduler_config(&options, base).expect("設定が返ること");
            assert_eq!(config.retx, expected, "再送パス: {policy:?}");
            assert_eq!(config.data, base.data, "データ送信の既定を維持すること");
            assert_eq!(config.ack, base.ack, "ACK 返送パスの既定を維持すること");
        }
    }

    /// 輻輳制御はモードの既定を維持し、明示した場合だけ上書きすること
    #[test]
    fn multipath_congestion_control_keeps_mode_defaults_and_overrides() {
        for (mode, expected) in [
            (MultipathMode::Off, None),
            (MultipathMode::Handover, None),
            (MultipathMode::Backup, None),
            (
                MultipathMode::Aggregate,
                Some(CongestionControlAlgorithm::BbrV3 {
                    probe_rtt: Default::default(),
                }),
            ),
        ] {
            let options = MultipathOptions {
                mode,
                ..MultipathOptions::default()
            };
            assert_eq!(
                multipath_congestion_control(&options),
                expected,
                "モードの既定: {mode:?}"
            );
        }
        for (congestion_control, expected) in [
            (
                CongestionControl::NewReno,
                CongestionControlAlgorithm::NewReno,
            ),
            (CongestionControl::Cubic, CongestionControlAlgorithm::Cubic),
            (CongestionControl::BbrV2, CongestionControlAlgorithm::BbrV2),
            (
                CongestionControl::BbrV3,
                CongestionControlAlgorithm::BbrV3 {
                    probe_rtt: Default::default(),
                },
            ),
            (
                CongestionControl::Cuback,
                CongestionControlAlgorithm::Cuback,
            ),
            (
                CongestionControl::Balm,
                CongestionControlAlgorithm::Balm {
                    anchor_bytes_per_second: None,
                    robustness: Default::default(),
                },
            ),
            (CongestionControl::Lia, CongestionControlAlgorithm::Lia),
        ] {
            let options = MultipathOptions {
                mode: MultipathMode::Aggregate,
                congestion_control: Some(congestion_control),
                ..MultipathOptions::default()
            };
            assert_eq!(
                multipath_congestion_control(&options),
                Some(expected),
                "輻輳制御の明示指定: {congestion_control:?}"
            );
        }
    }

    /// 同時パス検証数の上限が tobi-quic の MultipathConfig へ反映されること
    #[test]
    fn multipath_config_applies_max_concurrent_validations() {
        let options = MultipathOptions {
            mode: MultipathMode::Handover,
            max_concurrent_validations: 7,
            ..MultipathOptions::default()
        };
        let config = build_multipath_config(&options).expect("Multipath の設定が返ること");
        assert_eq!(
            config.max_concurrent_validations, 7,
            "同時パス検証数の上限をそのまま渡すこと"
        );
    }

    /// WtH3 の transport config だけが reset_stream_at を広告する
    ///
    /// draft-ietf-webtrans-http3-17 §3.1: WebTransport の端点は空の `reset_stream_at`
    /// transport parameter を広告する。ネイティブ QUIC は広告しない。
    #[test]
    fn webtransport_config_advertises_reset_stream_at_only_for_webtransport() {
        assert!(
            build_webtransport_transport_config()
                .transport_params
                .reset_stream_at
        );
        assert!(!build_transport_config().transport_params.reset_stream_at);
    }
}
