//! relay を介した publish / subscribe の往復 E2E テスト
//!
//! 実 relay に publisher と subscriber を接続し、publisher が配信した映像 (stream 配送) と
//! 音声 (datagram 配送) が subscriber に届いてデコードされ、MP4 に保存されるところまでを
//! 検証する。接続先は環境変数 `MOQT_E2E_URL` で渡す。Track Namespace は `--namespace` では
//! なく `--url` の MSF fragment (`#msf:...`) から渡し、`--namespace` を省略したときの解決も
//! 併せて検証する。
//!
//! 実 relay が必要なため、通常の `cargo test` では実行しない (`#[ignore]` を付けている)。
//! `MOQT_E2E_URL` を設定したうえで `cargo test -p e2e-tests -- --ignored` を実行する。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicI64};
use std::time::Duration;
use std::time::Instant;

use moq_sub::{DecodedAudioFrame, DecodedVideoFrame};
use shiguredo_moqt::loc::TimestampKind;
use shiguredo_moqt::message::common::Location;
use tokio_utils::ShutdownController;

/// テスト中のログを有効にする
///
/// CI で失敗したときに、publisher と subscriber のどちらで何が起きたかを追えるようにする。
/// `RUST_LOG` で絞り込める。既定は `info`。
fn init_tracing() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_test_writer()
            .try_init();
    });
}

/// publisher と subscriber の起動を待つ上限
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// subscriber を起動し直す間隔
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// 1 回の起動試行で最初のフレームまたは録画ファイルを待つ時間
///
/// 映像 Group の長さ (既定 2 秒) より長くしないと、最初の group の位相によっては
/// フレームが届かない。
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(4);
/// 起動に失敗した試行のタスクを待つ猶予
///
/// SUBSCRIBE の応答待ちのまま残ったタスクは、client の control message timeout (30 秒)
/// まで終わらないことがある。次の試行へ進めるよう、短い猶予で打ち切って中断する。
const ATTEMPT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
/// 映像や音声を受け取り続ける時間
const STREAM_DURATION: Duration = Duration::from_secs(5);
/// 受け取り続けたとみなす最小フレーム数 (30 fps の 1 秒分)
const MIN_FRAMES: u64 = 30;
/// 受け取り続けたとみなす最小の音声フレーム数
///
/// publisher は 20 ms ごとに 1 Object を送るため、5 秒で 250 程度になる。relay の負荷を
/// 見込んで 1 秒分を下限にする。
const MIN_AUDIO_FRAMES: u64 = 50;
/// 暗号文の比較に必要な最低 sample 数
///
/// 鍵あり録画と鍵なし録画の両方が極端に短いときに、比較した sample 数が少ないまま
/// 通らないようにする。
const MIN_CIPHERTEXT_MATCHED_SAMPLES: usize = 30;
/// 参照録画の全 sample に対して、鍵あり録画が同じ暗号文で一致させる最低割合 (%)
///
/// 2 つの subscriber は同時に購読を始められないため、参照録画の方が先に始まり長くなる。
/// ライブ映像はキーフレームで Group が切り替わるので、鍵ありの購読が 1 Group (既定 2 秒)
/// 遅れるだけで 5 秒 / 7 秒程度まで減る。開始のずれを sample の欠落と取り違えないよう、
/// 半分を下限にする。
const MIN_CIPHERTEXT_MATCH_PERCENT: usize = 50;
/// 2 つの録画の sample 数の差として許容する最大割合 (%)
///
/// 録画の開始がずれる分だけ参照録画が長くなるため、[`MIN_CIPHERTEXT_MATCH_PERCENT`] と
/// 同じく半分を上限にする。
const MAX_CIPHERTEXT_SAMPLE_COUNT_DIFF_PERCENT: usize = 50;
/// 同じ IV が現れる区間で、参照録画の sample を欠いてよい最大割合 (%)
///
/// この区間には録画開始のずれが影響しないため、sample の取りこぼしを厳しく見る。relay の
/// 再送とシャットダウン時の flush の差だけを許す。
const MAX_CIPHERTEXT_WINDOW_MISSING_PERCENT: usize = 10;
/// publisher が配信する音声のサンプルレート (moq-pub の既定値)
const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// publisher が配信する音声のチャンネル数 (moq-pub の既定値)
const AUDIO_CHANNELS: u8 = 1;
/// 配信の終了間際まで届いたとみなす、最後の受信からの許容時間
///
/// 受信の間隔 (500 ms) と 30 fps のフレーム間隔 (33 ms) に対して十分な余裕を取る。
const LAST_FRAME_TIMEOUT: Duration = Duration::from_secs(1);
/// shutdown とタスクの終了を待つ上限
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);
/// publisher 2 の起動と再接続後のフレーム受信を待つ上限
///
/// moq-sub の QUIC は既定で keepalive を有効にせず max_idle_timeout が 30 秒のため、
/// 待ちの上限を idle timeout より短くして subscriber の session が切れないようにする。
const RECONNECT_READY_TIMEOUT: Duration = Duration::from_secs(25);
/// publisher 1 停止後にフレームが届かなくなるのを待つ時間
///
/// publisher 1 の遅延フレームを publisher 2 の新しいフレームと誤認しないよう、
/// 最後の映像 timestamp_us と音声 pts_us を確定させるために使う。
const RECONNECT_QUIET_PERIOD: Duration = Duration::from_secs(2);
/// 再接続中にフレームチャネルと publisher 2 の状態を確認する間隔
const RECONNECT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// 再接続後に MP4 のサイズが増えるのを待つ上限
const RECORDING_GROWTH_TIMEOUT: Duration = Duration::from_secs(10);
/// 端末間遅延の上限 (マイクロ秒)
///
/// publisher の capture から subscriber のデコード完了までの遅延を、この値以下に保つ。
/// 1 秒は CI の relay とネットワークの揺らぎを見込んだ上限であり、再生時の
/// `targetLatency` は含まない。
const MAX_LATENCY_US: i64 = 1_000_000;

/// cmaf の E2E テストで端末間遅延の判定を始めるまでの時間
///
/// cmaf の publisher は、カタログの確定に必要な sample が揃うまでメディアを保持する。
/// 購読の開始直後は、この保持の解放と購読境界の確立が遅延に含まれるため、定常状態の
/// 分布だけを判定する。
const CMAF_LATENCY_SETTLE: Duration = Duration::from_millis(1_500);
/// publisher が生成する映像のサイズ (moq-pub の既定値)
const VIDEO_SIZE: (i32, i32) = (1280, 720);
/// MSF fragment の track-identifier に使う track name
///
/// publisher の `--track-name` の既定値と同じ値を使う。subscriber は catalog track を
/// SUBSCRIBE して video / audio を SUBSCRIBE する (Joining FETCH は draft-20 で削除された
/// ため発行しない) ので、fragment の track name は使わない。
const MSF_TRACK_NAME: &str = "video";

/// 映像フレームの端末間遅延をマイクロ秒で返す
///
/// publisher は live capture の Timestamp を壁時計 (Unix epoch マイクロ秒) に換算して
/// 載せる。受信側の壁時計と比較できる [`TimestampKind::WallClock`] のときだけ測れる。
/// Timestamp が無いときも測れないため `None` を返す。
fn video_latency_us(frame: &DecodedVideoFrame) -> Option<i64> {
    if frame.timestamp_kind != TimestampKind::WallClock {
        return None;
    }
    frame
        .timestamp_us
        .map(|timestamp_us| moq_sub::wall_clock_us().saturating_sub(timestamp_us))
}

/// 音声フレームの端末間遅延をマイクロ秒で返す
///
/// 復号の出力が揃った時刻 ([`DecodedAudioFrame::decoded_us`]) と、publisher が載せた
/// 壁時計の TIMESTAMP ([`DecodedAudioFrame::pts_us`]) の差を返す。復号の遅れも含む。
/// 壁時計の TIMESTAMP を持たない音声では測れないため `None` を返す。
fn audio_latency_us(frame: &DecodedAudioFrame) -> Option<i64> {
    if frame.timestamp_kind != TimestampKind::WallClock {
        return None;
    }
    Some(frame.decoded_us.saturating_sub(frame.pts_us))
}

/// 端末間遅延の p95 が上限以下であることを確認する
///
/// 1 フレームだけ遅れた場合に落とさないよう、最大値ではなく p95 を使う。
fn assert_latency_within_limit(label: &str, latencies_us: &[i64]) {
    assert!(
        !latencies_us.is_empty(),
        "{label}の端末間遅延を測定できること"
    );
    let mut sorted = latencies_us.to_vec();
    sorted.sort_unstable();
    // 95 パーセンタイル (nearest-rank)。要素数が 1 のときはその値
    let rank = (sorted.len() * 95).div_ceil(100);
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    let p95_us = sorted[index];
    let max_us = *sorted.last().expect("空でないことを確認済み");
    assert!(
        p95_us <= MAX_LATENCY_US,
        "{label}の端末間遅延 p95 が上限以下であること: p95={:.1}ms, max={:.1}ms, limit={:.1}ms, n={}",
        p95_us as f64 / 1_000.0,
        max_us as f64 / 1_000.0,
        MAX_LATENCY_US as f64 / 1_000.0,
        latencies_us.len()
    );
}

/// 接続先 URL を環境変数から取り出す
///
/// CI では secrets が未設定のときに空文字が渡るため、空文字も未設定として扱う。
fn e2e_url() -> String {
    match std::env::var("MOQT_E2E_URL") {
        Ok(value) if !value.is_empty() => value,
        _ => panic!(
            "MOQT_E2E_URL を設定してください (例: MOQT_E2E_URL=moqt://<HOST>/ cargo test -p e2e-tests -- --ignored)"
        ),
    }
}

/// トランスポート種別を環境変数から取り出す (既定 quic)
///
/// CI では vars が未設定のときに空文字が渡るため、空文字も未設定として扱う。
fn e2e_transport() -> String {
    match std::env::var("MOQT_E2E_TRANSPORT") {
        Ok(value) if !value.is_empty() => value,
        _ => "quic".to_string(),
    }
}

/// 証明書検証をスキップするかどうかを環境変数から取り出す (既定 false)
///
/// relay が自己署名証明書を使う場合は `MOQT_E2E_INSECURE=1` を設定する。公開 CA の
/// 証明書を使う場合は設定しない (システムルートストアで検証する)。
fn e2e_insecure() -> bool {
    std::env::var("MOQT_E2E_INSECURE").is_ok_and(|value| value == "1")
}

/// 実行ごとに一意な Track Namespace を作る
///
/// 同じ relay を同時に使う実行や、前回の実行で残った配信と混ざらないようにする。
/// プロセス ID だけでは別のマシンで同時に走る実行と衝突しうるため、時刻も混ぜる。
fn e2e_namespace(test: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    // テストは同じプロセスで並列に走る。プロセス ID と時刻だけでは足りない
    // (`SystemTime::now()` の分解能は OS 依存であり、macOS ではマイクロ秒であるため、
    // 2 つのテストが同じ名前を作りうる)。どちらのテストも catalog track を PUBLISH する
    // ため、名前が同じになると後から publish した側が already_owned で拒否される。
    // テストごとの名前を混ぜる
    format!("moqt-e2e-{}-{test}-{nanos}", std::process::id())
}

/// 一時ディレクトリ
///
/// drop 時に削除する。`MOQT_E2E_KEEP=1` のときは削除せず、残した場所を出力する。
struct WorkDir {
    /// 作成したディレクトリのパス
    path: PathBuf,
}

impl WorkDir {
    /// テストごとに一意な一時ディレクトリを作る
    ///
    /// テストは同じプロセスで並列に走る。プロセス ID だけを名前に入れると、後から始めた
    /// テストが先のテストの成果物 (受信中の MP4) をディレクトリごと消してしまい、録画の
    /// 検証が「ファイルが無い」で落ちる。`name` はテストの目的を表す短い語にする。
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("moqt-e2e-{}-{name}", std::process::id()));
        // 前回の実行が残したファイルを使い回さないよう、いったん消してから作る
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("一時ディレクトリを作成できること");
        Self { path }
    }

    /// ディレクトリのパス
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if std::env::var("MOQT_E2E_KEEP").is_ok_and(|v| v == "1") {
            eprintln!("成果物を残しました: {}", self.path.display());
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&self.path) {
            eprintln!(
                "一時ディレクトリを削除できませんでした: {} ({e})",
                self.path.display()
            );
        }
    }
}

/// 起動中の publisher
struct Publisher {
    /// graceful shutdown を起動する
    shutdown: ShutdownController,
    /// パイプラインのタスク (結果を取り出したあとは `None` になる)
    task: Option<tokio::task::JoinHandle<moq_pub::error::Result<()>>>,
}

impl Publisher {
    /// パイプラインが終了しているかどうか
    ///
    /// subscriber が映像を受信できないときの切り分けに使う。
    fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(|task| task.is_finished())
    }

    /// 終了していればパイプラインの結果を取り出す
    async fn take_result(&mut self) -> Option<moq_pub::error::Result<()>> {
        let task = self.task.take()?;
        Some(task.await.expect("publisher のタスクが終了すること"))
    }

    /// パイプラインを停止し、正常終了したことを確認する
    async fn stop(self) {
        let Publisher { shutdown, mut task } = self;
        tokio::time::timeout(SHUTDOWN_TIMEOUT, shutdown.shutdown())
            .await
            .expect("publisher が shutdown で停止すること");
        if let Some(task) = task.take() {
            let result = task.await.expect("publisher のタスクが終了すること");
            assert!(
                result.is_ok(),
                "publisher が正常終了すること: {:?}",
                result.err()
            );
        }
    }
}

/// 起動中の subscriber
struct Subscriber {
    /// graceful shutdown を起動する
    shutdown: ShutdownController,
    /// パイプラインのタスク
    task: tokio::task::JoinHandle<moq_sub::error::Result<()>>,
    /// デコード済み映像フレームの受信側 (音声のみ購読するときは空のまま)
    frames: std::sync::mpsc::Receiver<DecodedVideoFrame>,
    /// デコード済み音声フレームの受信側 (映像のみ購読するときは空のまま)
    ///
    /// 購読しないトラックのチャネルも、閉じないために保持する。
    audio_frames: std::sync::mpsc::Receiver<DecodedAudioFrame>,
    /// 再生側の終了通知の送信側 (drop するとパイプラインが停止するため保持する)
    _player_stop: tokio::sync::oneshot::Sender<()>,
    /// 表示待ちの映像フレーム数
    ///
    /// パイプラインがフレームを送るたびに増えるため、表示側と同じようにテスト側で減らす。
    backlog: Arc<AtomicI64>,
    /// 最初に受け取った映像フレームのサイズ (幅, 高さ)。音声を待ったときは `None`
    first_frame_size: Option<(i32, i32)>,
    /// 最初に受け取った音声フレームの (サンプルレート, チャンネル数)。映像を待ったときは `None`
    first_audio_params: Option<(u32, u8)>,
    /// 最初に受け取った音声フレームの Timestamp の種類
    ///
    /// LOCMAF の音声は TIMESTAMP を載せないため、受信側は sample の DTS から作った
    /// [`TimestampKind::MediaTime`] の時刻を受け取る。
    first_audio_timestamp_kind: Option<TimestampKind>,
    /// 最初に受け取った映像フレームの端末間遅延 (マイクロ秒)。音声を待ったときは `None`
    first_video_latency_us: Option<i64>,
    /// 最初に受け取った音声フレームの端末間遅延 (マイクロ秒)。映像を待ったときは `None`
    first_audio_latency_us: Option<i64>,
}

impl Subscriber {
    /// パイプラインを停止し、正常終了したことを確認する
    async fn stop(self) {
        tokio::time::timeout(SHUTDOWN_TIMEOUT, self.shutdown.shutdown())
            .await
            .expect("subscriber が shutdown で停止すること");
        let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.task)
            .await
            .expect("subscriber のタスクが終了すること")
            .expect("subscriber のタスクが panic しないこと");
        assert!(
            result.is_ok(),
            "subscriber が正常終了すること: {:?}",
            result.err()
        );
    }
}

/// `--url` に MSF fragment (`#msf:<track-identifier>`) を付けた URL を作る
///
/// track-identifier は §11.1.2 (MSF Namespace-Name String Encoding) の表現であり、
/// `moq-pub` / `moq-sub` は `--namespace` を省略したときにここから Track Namespace を取る。
fn msf_url(url: &str, namespace: &str, track_name: &str) -> String {
    assert!(
        !url.contains('#'),
        "MOQT_E2E_URL に fragment を含めないこと: {url}"
    );
    format!("{url}#msf:{namespace}--{track_name}")
}

/// publisher を起動する
///
/// 疑似キャプチャの映像と catalog を PUBLISH する。`audio` が真のときは疑似キャプチャの
/// 音声も PUBLISH する。namespace は `--namespace` ではなく `--url` の MSF fragment から
/// 渡し、省略時の解決も E2E で確かめる。
fn start_publisher(url: &str, transport: &str, namespace: &str, audio: bool) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--fake-capture-device",
    ];
    if !audio {
        args.push("--no-audio");
    }
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");

    spawn_publisher(config)
}

/// cmaf packaging で配信する publisher を起動する
///
/// `--packaging cmaf` を指定すると、moq-pub は 1 sample = 1 Object の CMAF chunk
/// (`prft` + `moof` + `mdat`) を送り、CMAF Header (ftyp + moov) を catalog の inline な
/// `initDataList` entry に載せる (draft-ietf-moq-cmsf-02 §3.1 / §3.3)。live capture の
/// chunk は tfdt を media_time とする prft を持ち、subscriber はそれを壁時計の時刻として
/// 扱う (ISO/IEC 14496-12:2022 §8.16.5)。音声も subgroup 配送になる。namespace の解決は
/// [`start_publisher`] と同じく MSF fragment から行う。
fn start_cmaf_publisher(url: &str, transport: &str, namespace: &str) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--fake-capture-device",
        "--packaging",
        "cmaf",
    ];
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");

    spawn_publisher(config)
}

/// cmaf packaging に SAP Type timeline track を追加して配信する publisher を起動する
///
/// `--sap-timeline` は cmaf 映像の各 Object と同じ Group ID / Object ID で SAP Type timeline
/// Object を送り、カタログに `packaging=eventtimeline`、`eventType=org.ietf.moq.cmsf.sap`、
/// `depends=[映像 track 名]` の track を追加する (draft-ietf-moq-cmsf-02 §3.8)。
fn start_cmaf_sap_timeline_publisher(url: &str, transport: &str, namespace: &str) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--fake-capture-device",
        "--packaging",
        "cmaf",
        "--sap-timeline",
    ];
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");
    assert!(
        config.sap_timeline,
        "publisher の設定で SAP Type timeline が有効になること"
    );
    spawn_publisher(config)
}

/// ライブ入力の cmaf packaging を ClearKey で暗号化して配信する publisher を起動する
///
/// 疑似キャプチャの映像を VP9 でエンコードし、cmaf の映像 track は subsample 暗号化、
/// 音声 track は full-sample 暗号化で送る。鍵は開発用の固定値であり、E2E テストの中だけで
/// 使う。
fn start_cmaf_clearkey_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    clear_key: &str,
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--fake-capture-device",
        "--video-codec",
        "vp9",
        "--packaging",
        "cmaf",
        "--clear-key",
        clear_key,
    ];
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");

    spawn_publisher(config)
}

/// ライブ入力の LOCMAF 音声を ClearKey で暗号化して配信する publisher を起動する
///
/// 映像キャプチャと映像エンコーダは開かない。音声は疑似キャプチャの 20 ms フレームを Opus で
/// エンコードし、1 フレーム = 1 Object = 1 Group の LOCMAF として送出する。鍵は開発用の
/// 固定値であり、E2E テストの中だけで使う。
fn start_live_locmaf_clearkey_audio_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    clear_key: &str,
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--fake-capture-device",
        "--no-video",
        "--packaging",
        "locmaf",
        "--clear-key",
        clear_key,
    ];
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");

    spawn_publisher(config)
}

/// ライブ入力の LOCMAF 映像を ClearKey で暗号化して配信する publisher を起動する
///
/// 疑似キャプチャの映像を VP9 でエンコードし、1 フレーム = 1 Object = 1 Group の LOCMAF
/// として送出する。音声は扱わない。VP9 は VP9 binding の subsample 暗号化の規則で
/// 暗号化される。鍵は開発用の固定値であり、E2E テストの中だけで使う。
fn start_live_locmaf_clearkey_video_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    clear_key: &str,
    video_codec: &str,
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--fake-capture-device",
        "--no-audio",
        "--video-codec",
        video_codec,
        "--packaging",
        "locmaf",
        "--clear-key",
        clear_key,
    ];
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");

    spawn_publisher(config)
}

/// 音声だけを datagram で配信する publisher を起動する
///
/// 音声は既定で OBJECT_DATAGRAM 配送になる
/// (draft-ietf-moq-loc-05 §4.1 (Application with one audio track))。namespace の解決は
/// [`start_publisher`] と同じく MSF fragment から行う。冗長度は既定 (1) を使う。
fn start_audio_publisher(url: &str, transport: &str, namespace: &str) -> Publisher {
    start_audio_publisher_with_redundancy(url, transport, namespace, None)
}

/// 音声だけを datagram で配信する publisher を、冗長度を指定して起動する
///
/// `redundancy` が `None` のときは `--audio-redundancy` を渡さず既定 (1) を使う。datagram は
/// 再送されない (RFC 9221 §3) ため、2 以上にすると同じ Object がその回数だけ送られ、受信側は
/// 同じ識別子の 2 回目を捨てる。
fn start_audio_publisher_with_redundancy(
    url: &str,
    transport: &str,
    namespace: &str,
    redundancy: Option<&str>,
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--fake-capture-device",
        "--no-video",
    ];
    if let Some(redundancy) = redundancy {
        args.extend_from_slice(&["--audio-redundancy", redundancy]);
    }
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");

    spawn_publisher(config)
}

/// LOCMAF packaging で配信する publisher を起動する
///
/// `--input-cmaf` は fMP4 の映像トラックを LOCMAF packaging で配信する。音声は配信しない。
fn start_locmaf_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    cmaf_path: &std::path::Path,
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let cmaf_path = cmaf_path.to_string_lossy().to_string();
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--input-cmaf",
        &cmaf_path,
    ];
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");

    spawn_publisher(config)
}

/// テスト用の LOCMAF の入力になる fMP4 (CMAF) ファイルを組み立てる
///
/// 実 VP8 エンコーダでキーフレームと inter frame を作り、`Fmp4SegmentMuxer` で
/// ftyp + moov + 2 chunk の fMP4 にする。styp を付けないため 1 segment になり、
/// 先頭 chunk がキーフレームという CMAF 入力の前提を満たす。
fn write_locmaf_cmaf(path: &std::path::Path) {
    use std::num::NonZeroU32;

    use shiguredo_libvpx::{
        CodecConfig, EncodeOptions, Encoder, EncoderConfig, ImageData, ImageFormat, Vp8Config,
    };
    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
    use shiguredo_mp4::boxes::SampleEntry;
    use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample};

    const WIDTH: usize = 64;
    const HEIGHT: usize = 48;
    const TIMESCALE: u32 = 90_000;
    const DURATION: u32 = 3_000;

    // 単色ではなく位置に応じて値を変え、実デコーダを通ったことを確かめられるようにする
    let mut y = vec![0u8; WIDTH * HEIGHT];
    for row in 0..HEIGHT {
        for col in 0..WIDTH {
            y[row * WIDTH + col] = ((row + col) % 200) as u8;
        }
    }
    let u = vec![96u8; WIDTH / 2 * (HEIGHT / 2)];
    let v = vec![160u8; WIDTH / 2 * (HEIGHT / 2)];
    let mut config = EncoderConfig::new(
        WIDTH,
        HEIGHT,
        ImageFormat::I420,
        CodecConfig::Vp8(Vp8Config::default()),
    );
    // 2 フレーム目を inter frame にするため、キーフレームの自動挿入を止める
    config.keyframe_interval = std::num::NonZeroUsize::new(300);
    config.lag_in_frames = std::num::NonZeroUsize::new(1);
    let mut encoder = Encoder::new(config).expect("テスト用 VP8 エンコーダを作成できること");
    let image = ImageData::I420 {
        y: &y,
        u: &u,
        v: &v,
    };
    encoder
        .encode(
            &image,
            &EncodeOptions {
                force_keyframe: true,
            },
        )
        .expect("テスト用キーフレームをエンコードできること");
    let mut keyframe = None;
    while let Some(frame) = encoder.next_frame() {
        if keyframe.is_none() {
            assert!(
                frame.is_keyframe(),
                "テスト用フレームがキーフレームであること"
            );
            keyframe = Some(frame.data().to_vec());
        }
    }
    let keyframe = keyframe.expect("キーフレームのエンコード結果が得られること");
    encoder
        .encode(
            &image,
            &EncodeOptions {
                force_keyframe: false,
            },
        )
        .expect("テスト用 inter frame をエンコードできること");
    let mut inter_frame = None;
    while let Some(frame) = encoder.next_frame() {
        if inter_frame.is_none() {
            assert!(
                !frame.is_keyframe(),
                "2 つ目のテスト用フレームが inter frame であること"
            );
            inter_frame = Some(frame.data().to_vec());
        }
    }
    let inter_frame = inter_frame.expect("inter frame のエンコード結果が得られること");

    let sample_entry = SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
        video_full_range_flag: false,
        colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_BT709,
        transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_BT709,
        matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_BT709,
        width: WIDTH as u16,
        height: HEIGHT as u16,
    }));
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
    let mut media = Vec::new();
    for (index, (data, keyframe)) in [(keyframe, true), (inter_frame, false)]
        .into_iter()
        .enumerate()
    {
        let sample = Sample {
            track_kind: TrackKind::Video,
            sample_entry: (index == 0).then(|| sample_entry.clone()),
            keyframe,
            timescale,
            duration: DURATION,
            composition_time_offset: None,
            data_offset: 0,
            data_size: data.len(),
            encryption_info: None,
        };
        let moof = muxer
            .create_media_segment_metadata(&[sample])
            .expect("メディアセグメントを組み立てられること");
        media.extend_from_slice(&moof);
        media.extend_from_slice(&data);
    }
    let mut file = muxer
        .init_segment_bytes()
        .expect("初期化セグメントを組み立てられること");
    file.extend_from_slice(&media);
    std::fs::write(path, file).expect("テスト用の CMAF ファイルを書けること");
}

/// テスト用の LOCMAF の音声入力になる fMP4 (CMAF) ファイルを組み立てる
///
/// 実 Opus エンコーダで 440 Hz の正弦波を 20 ms ずつエンコードし、`Fmp4SegmentMuxer` で
/// styp 付きの 2 segment の fMP4 にする。1 segment = 1 MOQT group、1 chunk = 1 Object に
/// なるため、2 group 分の配信を確かめられる。先頭 sample の PTS は 0 である。
fn write_locmaf_audio_cmaf(path: &std::path::Path, frames: usize) {
    use std::num::NonZeroU32;

    use shiguredo_mp4::Encode;
    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
    use shiguredo_mp4::boxes::{Brand, SampleEntry, StypBox};
    use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample};
    use shiguredo_opus::{Application, Encoder, EncoderConfig, FrameDuration};

    /// 音声のタイムスケール (48 kHz)
    const TIMESCALE: u32 = 48_000;
    /// Opus の 1 フレームの尺 (20 ms)
    const SAMPLE_DURATION: u32 = 960;
    /// テストで使うチャンネル数
    const CHANNELS: u8 = 1;

    let mut config = EncoderConfig::new(TIMESCALE, CHANNELS);
    config.bitrate = Some(64_000);
    config.application = Some(Application::Audio);
    config.frame_duration = Some(FrameDuration::Ms20);
    let mut encoder = Encoder::new(config).expect("テスト用 Opus エンコーダを作成できること");
    let samples_per_frame = encoder.frame_samples();

    // 20 ms ずつ切り出せるよう、全フレーム分の PCM を先に作る
    let mut pcm = Vec::with_capacity(frames * samples_per_frame * usize::from(CHANNELS));
    for index in 0..frames * samples_per_frame {
        let t = index as f32 * 440.0 / TIMESCALE as f32;
        let value = (t * std::f32::consts::TAU).sin() * 0.25 * f32::from(i16::MAX);
        pcm.push(value as i16);
    }

    let entry = SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
        channel_count: ChannelCount::Mono,
        pre_skip: 312,
        input_sample_rate: TIMESCALE,
        output_gain: 0,
    }));
    let styp = StypBox {
        major_brand: Brand::new(*b"cmfs"),
        minor_version: 0,
        compatible_brands: vec![Brand::new(*b"cmfs")],
    }
    .encode_to_vec()
    .expect("styp をエンコードできること");
    let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
    let mut media = Vec::new();
    let mut first_sample = true;
    // 2 segment に分け、各 chunk をキーフレーム (Opus の random access point) にする
    let chunks_per_segment = frames.div_ceil(2).max(1);
    for chunk in pcm.chunks(samples_per_frame * chunks_per_segment) {
        media.extend_from_slice(&styp);
        for (chunk_index, frame) in chunk.chunks(samples_per_frame).enumerate() {
            let data = encoder
                .encode(frame)
                .expect("テスト用の Opus フレームをエンコードできること");
            let sample = Sample {
                track_kind: TrackKind::Audio,
                sample_entry: first_sample.then(|| entry.clone()),
                keyframe: chunk_index == 0,
                timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
                duration: SAMPLE_DURATION,
                composition_time_offset: None,
                data_offset: 0,
                data_size: data.len(),
                encryption_info: None,
            };
            let metadata = muxer
                .create_media_segment_metadata(&[sample])
                .expect("音声のメディアセグメントを組み立てられること");
            media.extend_from_slice(&metadata);
            media.extend_from_slice(&data);
            first_sample = false;
        }
    }
    let mut file = muxer
        .init_segment_bytes()
        .expect("初期化セグメントを組み立てられること");
    file.extend_from_slice(&media);
    std::fs::write(path, file).expect("テスト用の音声 CMAF ファイルを書けること");
}

/// fMP4 の先頭 sample の PTS をマイクロ秒で返す
///
/// `Fmp4FileDemuxer` でファイルを読み、最初に現れる sample の
/// `timestamp + composition_time_offset` をトラックの timescale でマイクロ秒へ換算する。
/// 映像と音声の入力の時間原点が揃っているかを確かめるために使う。
fn first_sample_pts_us(path: &std::path::Path) -> u64 {
    use shiguredo_mp4::demux::{DemuxError, Fmp4FileDemuxer, Input};

    let bytes = std::fs::read(path).expect("入力の fMP4 を読めること");
    let mut demuxer = Fmp4FileDemuxer::new();
    let feed = |demuxer: &mut Fmp4FileDemuxer| {
        while let Some(required) = demuxer.required_input() {
            let start = required.position as usize;
            let end = required
                .size
                .map(|size| start.saturating_add(size))
                .unwrap_or(bytes.len())
                .min(bytes.len());
            demuxer.handle_input(Input {
                position: required.position,
                data: bytes.get(start..end).unwrap_or(&[]),
            });
        }
    };
    feed(&mut demuxer);
    loop {
        match demuxer.next_sample() {
            Ok(Some(sample)) => {
                let timescale = u64::from(sample.track.timescale.get());
                assert!(timescale > 0, "track の timescale は非ゼロであること");
                let pts = i128::from(sample.timestamp)
                    + i128::from(sample.composition_time_offset.unwrap_or(0));
                assert!(pts >= 0, "先頭 sample の PTS が非負であること: {pts}");
                return u64::try_from(
                    u128::try_from(pts).expect("PTS が u128 に収まること") * 1_000_000
                        / u128::from(timescale),
                )
                .expect("マイクロ秒に換算した PTS が u64 に収まること");
            }
            Ok(None) => panic!("入力の fMP4 に sample があること"),
            Err(DemuxError::InputRequired(_)) => feed(&mut demuxer),
            Err(e) => panic!("入力の fMP4 を demux できること: {e}"),
        }
    }
}

/// LOCMAF の音声だけを配信する publisher を起動する
///
/// `--input-cmaf-audio` と `--no-video` を指定し、映像キャプチャも映像エンコーダも開かない。
fn start_locmaf_audio_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    cmaf_path: &std::path::Path,
) -> Publisher {
    start_locmaf_av_publisher(url, transport, namespace, None, Some(cmaf_path))
}

/// LOCMAF の映像 / 音声を配信する publisher を起動する
///
/// 映像と音声は track ごとに別ファイルで渡す (draft-einarsson-moq-locmaf-02 §4.1 は moov の trak を 1 つに
/// 制限する)。両方 `None` にはできない。
fn start_locmaf_av_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    video_path: Option<&std::path::Path>,
    audio_path: Option<&std::path::Path>,
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let video_path = video_path.map(|path| path.to_string_lossy().to_string());
    let audio_path = audio_path.map(|path| path.to_string_lossy().to_string());
    let mut args = vec!["--url", url.as_str(), "--transport", transport];
    if let Some(video_path) = video_path.as_deref() {
        args.extend_from_slice(&["--input-cmaf", video_path]);
    }
    if let Some(audio_path) = audio_path.as_deref() {
        args.extend_from_slice(&["--input-cmaf-audio", audio_path]);
    }
    if video_path.is_none() {
        args.push("--no-video");
    }
    // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");
    assert_eq!(
        config.input_cmaf.is_some(),
        video_path.is_some(),
        "映像の入力の有無が設定に反映されること"
    );
    assert_eq!(
        config.input_cmaf_audio.is_some(),
        audio_path.is_some(),
        "音声の入力の有無が設定に反映されること"
    );

    spawn_publisher(config)
}

/// 保護された LOCMAF の入力になる fMP4 (CMAF) ファイルの情報
///
/// 録画した MP4 の検証に使う。暗号化された sample の平文は持たないため、IV と KID、pssh を
/// 入力の正として保持する。
struct ProtectedCmafFixture {
    /// CMAF Header に置いた pssh (`ProtectedCmafPssh::None` の場合は `None`)
    pssh: Option<shiguredo_mp4::boxes::PsshBox>,
    /// tenc の既定 KID
    kid: [u8; 16],
    /// chunk ごとの per-sample IV
    ivs: Vec<Vec<u8>>,
    /// schm の scheme_type
    scheme_type: [u8; 4],
}

/// 保護された LOCMAF の入力に置く pssh
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtectedCmafPssh {
    /// pssh を省略する (ClearKey を `--drm-system` から合成するケース)
    None,
    /// ClearKey の version 1 の pssh を Common SystemID で置く (KID リストは tenc と同じ)
    ClearKey,
    /// Widevine の pssh を置く
    Widevine,
    /// FairPlay の pssh を置く (`--drm-cert-url` で certURL を補うケース)
    FairPlay,
}

/// テスト用の KID を生成する
///
/// 実在の KID をリテラルで書かないため、テストコード内で生成する。
fn cmsf_test_kid() -> [u8; 16] {
    let mut kid = [0u8; 16];
    for (index, byte) in kid.iter_mut().enumerate() {
        *byte = 0x21 + u8::try_from(index).expect("index が 16 未満であること");
    }
    kid
}

/// CMSF の ClearKey の system ID (カタログの `drmSystem.systemID`)
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4: カタログの `systemID` は DASH-IF
/// Clear Key のこの値に固定する。
const CMSF_CLEARKEY_SYSTEM_ID: &str = "e2719d58-a985-b3c9-781a-b030af78d30e";

/// ClearKey の PSSH box に載せる W3C Common SystemID
///
/// draft-ietf-moq-cmsf-02 §5.4: ClearKey の `pssh` は version 1、この Common SystemID、
/// KID リストを持つ。カタログの `drmSystem.systemID` とは別の値である。
const CMSF_COMMON_SYSTEM_ID: [u8; 16] = [
    0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb, 0x4b,
];

/// CMSF の Widevine の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
const CMSF_WIDEVINE_SYSTEM_ID: [u8; 16] = [
    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21, 0xed,
];

/// CMSF の FairPlay の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
const CMSF_FAIRPLAY_SYSTEM_ID: [u8; 16] = [
    0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96, 0x8c, 0xa2,
];

/// テスト用の保護された LOCMAF の入力になる fMP4 (CMAF) ファイルを組み立てる
///
/// 実 VP8 の sample entry (`vp08`) を `Encv` で保護し、`sinf` / `schm` / `schi` / `tenc` と
/// `pssh_kind` が示す `pssh` を持つ init segment を `Fmp4SegmentMuxer` で組み立てる。sample は
/// per-sample IV (8 バイト) を持つ cenc であり、payload は暗号化済みの任意のバイト列である
/// (subscriber は復号しない)。
fn write_protected_locmaf_cmaf(
    path: &std::path::Path,
    pssh_kind: ProtectedCmafPssh,
) -> ProtectedCmafFixture {
    use std::num::NonZeroU32;

    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
    use shiguredo_mp4::boxes::{
        EncvBox, FrmaBox, PsshBox, SampleEncryptionInfo, SampleEntry, SchiBox, SchmBox, SinfBox,
        TencBox, UnknownBox,
    };
    use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample, SegmentMuxerOptions};
    use shiguredo_mp4::{Decode, Encode};

    const TIMESCALE: u32 = 90_000;
    const DURATION: u32 = 3_000;
    const SCHEME_TYPE: [u8; 4] = *b"cenc";
    let kid = cmsf_test_kid();

    let vp8_box = build_vp08_box(&Vp8SampleEntryConfig {
        video_full_range_flag: false,
        colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_BT709,
        transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_BT709,
        matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_BT709,
        width: 64,
        height: 48,
    });
    // 保護された sample entry の内側の codec 設定は unknown_boxes に置く。moq-pub は
    // `frma` が指す codec の設定 box から catalog の codec 文字列を導く
    let vpcc_bytes = vp8_box
        .vpcc_box
        .encode_to_vec()
        .expect("vpcc box をエンコードできること");
    let (vpcc_box, _) = UnknownBox::decode(&vpcc_bytes).expect("vpcc box を読めること");
    let entry = SampleEntry::Encv(EncvBox {
        visual: vp8_box.visual,
        sinf_box: SinfBox {
            frma_box: FrmaBox {
                data_format: *b"vp08",
            },
            schm_box: Some(SchmBox {
                scheme_type: SCHEME_TYPE,
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi_box: Some(SchiBox {
                tenc_box: Some(TencBox {
                    default_is_protected: 1,
                    default_per_sample_iv_size: 8,
                    default_kid: kid,
                    default_constant_iv: None,
                    default_crypt_byte_block: None,
                    default_skip_byte_block: None,
                }),
                unknown_boxes: Vec::new(),
            }),
            unknown_boxes: Vec::new(),
        },
        unknown_boxes: vec![vpcc_box],
    });
    let pssh = match pssh_kind {
        ProtectedCmafPssh::None => None,
        ProtectedCmafPssh::ClearKey => Some(PsshBox {
            version: 1,
            system_id: CMSF_COMMON_SYSTEM_ID,
            kids: vec![kid],
            data: Vec::new(),
        }),
        ProtectedCmafPssh::Widevine => Some(PsshBox {
            version: 0,
            system_id: CMSF_WIDEVINE_SYSTEM_ID,
            kids: Vec::new(),
            data: b"widevine".to_vec(),
        }),
        ProtectedCmafPssh::FairPlay => Some(PsshBox {
            version: 0,
            system_id: CMSF_FAIRPLAY_SYSTEM_ID,
            kids: Vec::new(),
            data: b"fairplay".to_vec(),
        }),
    };
    let pssh_boxes = pssh.iter().cloned().collect::<Vec<_>>();
    let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        pssh_boxes,
        ..Default::default()
    })
    .expect("pssh 付きの fMP4 muxer を作成できること");
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let mut media = Vec::new();
    let mut ivs = Vec::new();
    for (index, (keyframe, data)) in [(true, b"keyframe".as_slice()), (false, b"delta".as_slice())]
        .into_iter()
        .enumerate()
    {
        let iv = vec![index as u8 + 1; 8];
        ivs.push(iv.clone());
        let sample = Sample {
            track_kind: TrackKind::Video,
            sample_entry: (index == 0).then(|| entry.clone()),
            keyframe,
            timescale,
            duration: DURATION,
            composition_time_offset: None,
            data_offset: 0,
            data_size: data.len(),
            encryption_info: Some(SampleEncryptionInfo {
                iv,
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }),
        };
        let metadata = muxer
            .create_media_segment_metadata(&[sample])
            .expect("保護されたメディアセグメントを組み立てられること");
        media.extend_from_slice(&metadata);
        media.extend_from_slice(data);
    }
    let mut file = muxer
        .init_segment_bytes()
        .expect("保護された初期化セグメントを組み立てられること");
    file.extend_from_slice(&media);
    std::fs::write(path, file).expect("テスト用の保護された CMAF ファイルを書けること");
    ProtectedCmafFixture {
        pssh,
        kid,
        ivs,
        scheme_type: SCHEME_TYPE,
    }
}

/// 保護された LOCMAF の音声入力になる fMP4 (CMAF) ファイルの情報
///
/// 録画した MP4 の検証に使う。暗号化された sample の平文は持たないため、入力の CENC の
/// 既定値と sample ごとの `SampleEncryptionInfo` を正として保持する。
struct ProtectedAudioCmafFixture {
    /// CMAF Header に置いた pssh
    pssh: Vec<shiguredo_mp4::boxes::PsshBox>,
    /// tenc の既定 KID
    kid: [u8; 16],
    /// schm の scheme_type
    scheme_type: [u8; 4],
    /// tenc の per-sample IV サイズ
    per_sample_iv_size: u8,
    /// chunk ごとの暗号化情報
    samples: Vec<shiguredo_mp4::boxes::SampleEncryptionInfo>,
}

/// テスト用の保護された LOCMAF の音声入力になる fMP4 (CMAF) ファイルを組み立てる
///
/// 実 Opus の sample entry (`dOps` 付き) を `Enca` で保護し、`sinf` / `schm` / `schi` /
/// `tenc` と Widevine の pssh を持つ init segment を `Fmp4SegmentMuxer` で組み立てる。
/// sample は per-sample IV (8 バイト) を持つ cenc であり、1 つ目の sample は subsample map を
/// 持つ。payload は暗号化済みの任意のバイト列である (subscriber は復号しない)。
fn write_protected_locmaf_audio_cmaf(path: &std::path::Path) -> ProtectedAudioCmafFixture {
    use std::num::NonZeroU32;

    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
    use shiguredo_mp4::boxes::{
        EncaBox, FrmaBox, PsshBox, SampleEncryptionInfo, SampleEntry, SchiBox, SchmBox, SinfBox,
        Subsample, TencBox, UnknownBox,
    };
    use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample, SegmentMuxerOptions};
    use shiguredo_mp4::{Decode, Encode};

    const TIMESCALE: u32 = 48_000;
    const DURATION: u32 = 960;
    const SCHEME_TYPE: [u8; 4] = *b"cenc";
    const PER_SAMPLE_IV_SIZE: u8 = 8;
    let kid = cmsf_test_kid();

    let opus_box = build_opus_box(&OpusSampleEntryConfig {
        channel_count: ChannelCount::Mono,
        pre_skip: 312,
        input_sample_rate: TIMESCALE,
        output_gain: 0,
    });
    // 保護された sample entry の内側のコーデックの設定 box は `unknown_boxes` に置く。
    // moq-pub は `frma` が `Opus` の `enca` で `dOps` のチャンネル数を検査する
    let dops_bytes = opus_box
        .dops_box
        .encode_to_vec()
        .expect("dOps box をエンコードできること");
    let (dops_box, _) = UnknownBox::decode(&dops_bytes).expect("dOps box を読めること");
    let entry = SampleEntry::Enca(EncaBox {
        audio: opus_box.audio,
        sinf_box: SinfBox {
            frma_box: FrmaBox {
                data_format: *b"Opus",
            },
            schm_box: Some(SchmBox {
                scheme_type: SCHEME_TYPE,
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi_box: Some(SchiBox {
                tenc_box: Some(TencBox {
                    default_is_protected: 1,
                    default_per_sample_iv_size: PER_SAMPLE_IV_SIZE,
                    default_kid: kid,
                    default_constant_iv: None,
                    default_crypt_byte_block: None,
                    default_skip_byte_block: None,
                }),
                unknown_boxes: Vec::new(),
            }),
            unknown_boxes: Vec::new(),
        },
        unknown_boxes: vec![dops_box],
    });
    let pssh = PsshBox {
        version: 0,
        system_id: CMSF_WIDEVINE_SYSTEM_ID,
        kids: Vec::new(),
        data: b"widevine".to_vec(),
    };
    let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        pssh_boxes: vec![pssh.clone()],
        ..Default::default()
    })
    .expect("pssh 付きの fMP4 muxer を作成できること");
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let samples = vec![
        SampleEncryptionInfo {
            iv: vec![1; 8],
            subsamples: vec![Subsample {
                bytes_of_clear_data: 5,
                bytes_of_protected_data: 3,
            }],
            kid: None,
            constant_iv: None,
        },
        SampleEncryptionInfo {
            iv: vec![2; 8],
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        },
    ];
    let sample_data: [&[u8]; 2] = [b"abcdefgh", b"ijklm"];
    let mut media = Vec::new();
    for (index, (encryption_info, data)) in samples.iter().zip(sample_data).enumerate() {
        let sample = Sample {
            track_kind: TrackKind::Audio,
            sample_entry: (index == 0).then(|| entry.clone()),
            keyframe: index == 0,
            timescale,
            duration: DURATION,
            composition_time_offset: None,
            data_offset: 0,
            data_size: data.len(),
            encryption_info: Some(encryption_info.clone()),
        };
        let metadata = muxer
            .create_media_segment_metadata(&[sample])
            .expect("保護された音声のメディアセグメントを組み立てられること");
        media.extend_from_slice(&metadata);
        media.extend_from_slice(data);
    }
    let mut file = muxer
        .init_segment_bytes()
        .expect("保護された音声の初期化セグメントを組み立てられること");
    file.extend_from_slice(&media);
    std::fs::write(path, file).expect("テスト用の保護された音声 CMAF ファイルを書けること");
    ProtectedAudioCmafFixture {
        pssh: vec![pssh],
        kid,
        scheme_type: SCHEME_TYPE,
        per_sample_iv_size: PER_SAMPLE_IV_SIZE,
        samples,
    }
}

/// 録画した fMP4 を読み戻した 1 sample
struct RecordedFmp4Sample {
    /// トラック種別
    kind: shiguredo_mp4::TrackKind,
    /// エンコード済みペイロード
    data: Vec<u8>,
    /// CENC の per-sample 情報
    encryption_info: Option<shiguredo_mp4::boxes::SampleEncryptionInfo>,
    /// その sample の sample entry
    sample_entry: Option<shiguredo_mp4::boxes::SampleEntry>,
}

/// 録画した fMP4 を読み戻した結果
struct RecordedFmp4 {
    /// init segment の pssh
    pssh_boxes: Vec<shiguredo_mp4::boxes::PsshBox>,
    /// トラック種別 (init segment の順)
    tracks: Vec<shiguredo_mp4::TrackKind>,
    /// サンプル列
    samples: Vec<RecordedFmp4Sample>,
}

/// 録画した fMP4 を `Fmp4FileDemuxer` で読み戻す
fn read_recorded_fmp4(path: &std::path::Path) -> RecordedFmp4 {
    use shiguredo_mp4::demux::{DemuxError, Fmp4FileDemuxer, Input};

    let bytes = std::fs::read(path).expect("録画した fMP4 を読めること");
    let mut demuxer = Fmp4FileDemuxer::new();
    let feed = |demuxer: &mut Fmp4FileDemuxer| {
        while let Some(required) = demuxer.required_input() {
            let start = required.position as usize;
            let end = required
                .size
                .map(|size| start.saturating_add(size))
                .unwrap_or(bytes.len())
                .min(bytes.len());
            demuxer.handle_input(Input {
                position: required.position,
                data: bytes.get(start..end).unwrap_or(&[]),
            });
        }
    };
    feed(&mut demuxer);
    let tracks = demuxer
        .tracks()
        .expect("録画した fMP4 のトラックを読めること")
        .iter()
        .map(|track| track.kind)
        .collect();
    let pssh_boxes = demuxer.pssh_boxes().to_vec();
    let mut samples = Vec::new();
    loop {
        match demuxer.next_sample() {
            Ok(Some(sample)) => {
                let start = sample.data_offset as usize;
                let end = start
                    .checked_add(sample.data_size)
                    .expect("sample の範囲が usize に収まること");
                samples.push(RecordedFmp4Sample {
                    kind: sample.track.kind,
                    data: bytes
                        .get(start..end)
                        .expect("sample の範囲がファイル内にあること")
                        .to_vec(),
                    encryption_info: sample.encryption_info.clone(),
                    sample_entry: sample.sample_entry.cloned(),
                });
            }
            Ok(None) => break,
            Err(DemuxError::InputRequired(_)) => feed(&mut demuxer),
            Err(e) => panic!("録画した fMP4 を demux できること: {e}"),
        }
    }
    RecordedFmp4 {
        pssh_boxes,
        tracks,
        samples,
    }
}

/// `KID:KEY` 形式の ClearKey を 16 バイトずつに分解する
///
/// KID は `8-4-4-4-12` の UUID 表記、KEY は 32 桁の 16 進数である。テストの中の固定値だけを
/// 扱うため、書式の検証は最小限にする。
fn parse_clear_key(value: &str) -> ([u8; 16], [u8; 16]) {
    let (kid, key) = value
        .split_once(':')
        .expect("ClearKey は KID:KEY の形式であること");
    (uuid_bytes(kid), uuid_bytes(key))
}

/// `8-4-4-4-12` の UUID 表記を 16 バイトにする
fn uuid_bytes(value: &str) -> [u8; 16] {
    let hex: String = value.chars().filter(|c| *c != '-').collect();
    assert_eq!(hex.len(), 32, "16 バイトの 16 進数表記であること: {value}");
    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
            .expect("16 進数として読めること");
    }
    bytes
}

/// ClearKey で保護された録画から `senc` / `tenc` / `pssh` を検証する
///
/// 復号して再生する場合も `--mp4` の録画は暗号化された sample をそのまま保存する。
/// そのため init segment には ClearKey の `pssh` と `tenc` が残り、各 sample には `senc` の
/// per-sample IV と subsample map が付く。`expect_subsamples` は映像の subsample 暗号化
/// (true) と音声の full-sample 暗号化 (false) を切り替える。
fn assert_recorded_clearkey_recording(
    recorded: &RecordedFmp4,
    kind: shiguredo_mp4::TrackKind,
    kid: &[u8; 16],
    expect_subsamples: bool,
) {
    use shiguredo_mp4::boxes::SampleEntry;

    assert_eq!(
        recorded.tracks,
        vec![kind],
        "保護された track だけを録画すること"
    );
    // pssh は CMAF Header のものを init segment に引き継ぐ
    assert_eq!(
        recorded.pssh_boxes.len(),
        1,
        "ClearKey の pssh を 1 つ引き継ぐこと: {:?}",
        recorded.pssh_boxes
    );
    let pssh = &recorded.pssh_boxes[0];
    assert_eq!(
        pssh.system_id, CMSF_COMMON_SYSTEM_ID,
        "pssh の systemID が Common SystemID であること"
    );
    assert_eq!(
        pssh.kids,
        vec![*kid],
        "pssh の KID リストが tenc.default_kid であること"
    );
    assert!(
        pssh.data.is_empty(),
        "ClearKey の pssh は systemID と KID リストだけを持つこと"
    );

    // sample entry の tenc が CMAF Header の値を引き継いでいる
    let entry = recorded
        .samples
        .first()
        .and_then(|sample| sample.sample_entry.as_ref())
        .expect("録画した sample が sample entry を持つこと");
    let sinf_box = match entry {
        SampleEntry::Encv(encv_box) => &encv_box.sinf_box,
        SampleEntry::Enca(enca_box) => &enca_box.sinf_box,
        other => panic!("保護された sample entry が録画されること: {other:?}"),
    };
    let schm_box = sinf_box
        .schm_box
        .as_ref()
        .expect("録画した sample entry が schm を持つこと");
    assert_eq!(
        schm_box.scheme_type, *b"cenc",
        "schm.scheme_type が cenc であること"
    );
    let tenc = sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .expect("録画した sample entry が tenc を持つこと");
    assert_eq!(tenc.default_is_protected, 1, "保護された track であること");
    assert_eq!(
        tenc.default_per_sample_iv_size, 8,
        "per-sample IV のサイズを引き継ぐこと"
    );
    assert_eq!(tenc.default_kid, *kid, "tenc.default_kid を引き継ぐこと");
    assert!(
        tenc.default_constant_iv.is_none(),
        "cenc は constant IV を持たないこと"
    );

    // senc の per-sample IV と subsample map が付いている
    assert!(
        !recorded.samples.is_empty(),
        "保護された sample を録画すること"
    );
    for sample in &recorded.samples {
        assert_eq!(sample.kind, kind, "録画する track の種別が一致すること");
        let encryption_info = sample
            .encryption_info
            .as_ref()
            .expect("保護された sample は暗号化情報を持つこと");
        assert_eq!(
            encryption_info.iv.len(),
            8,
            "tenc の per-sample IV サイズと同じ IV を持つこと"
        );
        assert!(
            encryption_info.constant_iv.is_none(),
            "cenc は constant IV を持たないこと"
        );
        if expect_subsamples {
            // VP9 の subsample 暗号化は clear の先頭と protected の範囲を持つ
            assert!(
                sample
                    .encryption_info
                    .as_ref()
                    .is_some_and(|info| !info.subsamples.is_empty()),
                "映像は subsample 暗号化の情報を持つこと: iv={:?}",
                encryption_info.iv
            );
        } else {
            assert!(
                encryption_info.subsamples.is_empty(),
                "音声は full-sample 暗号化であること: iv={:?}",
                encryption_info.iv
            );
        }
    }
}

/// 復号の有無が録画の sample に影響しないことを確かめる
///
/// 同じ live の track を、鍵あり (復号して再生) と鍵なし (録画だけ) の 2 つの subscriber で
/// 同時に受信する。鍵なしの subscriber は復号しないため、録画に残るのは受信した暗号文である。
///
/// 確かめる内容は次の 4 点である。
///
/// - 同じ per-sample IV を持つ sample の data が一致する (復号したデータで書き換えていない)
/// - IV の並び順が参照録画と同じである (sample の取り違えが無い)
/// - 同じ IV が現れる区間で、参照録画の sample をほとんど欠かさず録画している
/// - 鍵あり録画が参照録画全体に対して十分な割合の sample を持つ (録画が極端に短くない)
///
/// 2 つの subscriber は同時に購読を始められないため、sample 数の差だけでは録画開始のずれと
/// sample の欠落を区別できない。そのため、全体の割合と sample 数の差は開始のずれを見込んだ
/// 緩い下限にし、同じ IV 区間での欠落を厳しく見る。
fn assert_recording_keeps_ciphertext(recorded: &RecordedFmp4, reference: &RecordedFmp4) {
    use std::collections::HashMap;

    // 参照録画の sample を IV で引けるようにする。IV は sample ごとの乱数なので、同じ録画の
    // 中で重複することはない
    let reference_samples: Vec<(&[u8], &[u8])> = reference
        .samples
        .iter()
        .filter_map(|sample| {
            sample
                .encryption_info
                .as_ref()
                .map(|info| (info.iv.as_slice(), sample.data.as_slice()))
        })
        .collect();
    assert!(
        !reference_samples.is_empty(),
        "鍵なし録画に暗号化情報を持つ sample があること"
    );
    let reference_index: HashMap<&[u8], usize> = reference_samples
        .iter()
        .enumerate()
        .map(|(index, (iv, _))| (*iv, index))
        .collect();
    let reference_total = reference_samples.len();

    let mut matched = 0;
    // 一致した sample が参照録画のどの区間に当たるか (IV の並び順の検証にも使う)
    let mut first_index: Option<usize> = None;
    let mut last_index: Option<usize> = None;
    for sample in &recorded.samples {
        let encryption_info = sample
            .encryption_info
            .as_ref()
            .expect("暗号化された track の sample は暗号化情報を持つこと");
        let Some(&index) = reference_index.get(encryption_info.iv.as_slice()) else {
            // 参照録画が落とした sample は比較できないため数えない
            continue;
        };
        if let Some(previous) = last_index {
            // 参照録画での位置が単調に進むことを確かめる。戻る場合は sample を取り違えて
            // 録画しているか、2 つの録画で並びが食い違っている
            assert!(
                index > previous,
                "鍵あり録画の IV の並び順が参照録画と一致すること: previous={previous}, current={index}"
            );
        }
        assert_eq!(
            sample.data, reference_samples[index].1,
            "復号の有無に関わらず受信した暗号文を録画すること: iv={:?}",
            encryption_info.iv
        );
        matched += 1;
        if first_index.is_none() {
            first_index = Some(index);
        }
        last_index = Some(index);
    }

    // 比較に使えた sample 数が十分であること。2 つの録画がどちらも短いときに、比較した
    // sample 数が少ないまま通る空疎な検証にしない
    assert!(
        matched >= MIN_CIPHERTEXT_MATCHED_SAMPLES,
        "鍵なし録画と同じ暗号文の sample を {MIN_CIPHERTEXT_MATCHED_SAMPLES} 個以上比較できること: matched={matched}, reference={reference_total}"
    );

    // 鍵あり録画が参照録画全体に対して十分な割合の sample を持つこと。2 つの購読は同時に
    // 始まらないため、開始のずれを欠落と取り違えない範囲に留める
    let recorded_total = recorded.samples.len();
    assert!(
        matched * 100 >= reference_total * MIN_CIPHERTEXT_MATCH_PERCENT,
        "鍵あり録画が鍵なし録画の {MIN_CIPHERTEXT_MATCH_PERCENT}% 以上の sample と一致すること: matched={matched}, recorded={recorded_total}, reference={reference_total}"
    );
    assert!(
        recorded_total.abs_diff(reference_total) * 100
            <= reference_total * MAX_CIPHERTEXT_SAMPLE_COUNT_DIFF_PERCENT,
        "2 つの録画の sample 数の差が {MAX_CIPHERTEXT_SAMPLE_COUNT_DIFF_PERCENT}% 以内であること: recorded={recorded_total}, reference={reference_total}"
    );

    // 同じ IV が現れる区間で、参照録画の sample をほとんど欠かさず録画していること。
    // ここには録画開始のずれが影響しないため、sample の取りこぼしを厳しく検出できる
    let first_index = first_index.expect("一致した sample があること");
    let last_index = last_index.expect("一致した sample があること");
    let window_samples = last_index - first_index + 1;
    let missing = window_samples - matched;
    assert!(
        missing * 100 <= window_samples * MAX_CIPHERTEXT_WINDOW_MISSING_PERCENT,
        "同じ IV 区間で鍵なし録画の sample を {MAX_CIPHERTEXT_WINDOW_MISSING_PERCENT}% を超えて欠かさないこと: matched={matched}, window={window_samples}, recorded={recorded_total}"
    );
}

/// publisher のパイプラインを起動する
fn spawn_publisher(config: moq_pub::cli::Config) -> Publisher {
    let shutdown = ShutdownController::new();
    let (_track_commands_tx, track_commands_rx) = tokio::sync::mpsc::channel(16);
    let task = tokio::spawn(moq_pub::pipeline::run(
        config,
        tokio_metrics::TaskMonitor::new(),
        shutdown.subscribe(),
        track_commands_rx,
    ));
    Publisher {
        shutdown,
        task: Some(task),
    }
}

/// subscriber が最初に待つトラック
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestTrack {
    /// 映像を購読する (音声は購読しない)
    Video,
    /// 音声を購読する (映像は購読しない)
    Audio,
    /// 映像と音声の両方を購読する
    Both,
}

/// subscriber を起動し、最初のフレームが届くまで待つ
///
/// publisher が catalog を PUBLISH する前に起動すると、subscriber は catalog を取得できず、
/// SUBSCRIBE の応答待ちのまま残ることがある。その試行は短い猶予で打ち切って再試行する。
/// namespace は `--namespace` ではなく `--url` の MSF fragment から渡し、省略時の解決も
/// E2E で確かめる。`subscribe_tracks` が真のときは `--subscribe-tracks` を渡し、catalog を
/// SUBSCRIBE で取得したあとに video / audio の PUBLISH を受ける。
async fn start_subscriber(
    url: &str,
    transport: &str,
    namespace: &str,
    mp4_path: &std::path::Path,
    publisher: &mut Publisher,
    track: TestTrack,
    subscribe_tracks: bool,
) -> Subscriber {
    start_subscriber_inner(
        url,
        transport,
        namespace,
        mp4_path,
        publisher,
        track,
        None,
        subscribe_tracks,
    )
    .await
}

/// 暗号化された LOCMAF の track を復号する鍵を指定して subscriber を起動する
///
/// 通常の [`start_subscriber`] は `--clear-key` を渡さない。この関数は ClearKey で保護された
/// ライブ LOCMAF の往復テストだけが使う。
#[expect(clippy::too_many_arguments)]
async fn start_subscriber_inner(
    url: &str,
    transport: &str,
    namespace: &str,
    mp4_path: &std::path::Path,
    publisher: &mut Publisher,
    track: TestTrack,
    clear_key: Option<&str>,
    subscribe_tracks: bool,
) -> Subscriber {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mp4_path = mp4_path.to_string_lossy().to_string();
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    // 購読しないトラックは SUBSCRIBE しない。カタログには両方が載りうるため、
    // 待つトラックを明示しないと最初のフレームの到着を判定できない
    let disabled_track = match track {
        TestTrack::Video => Some("--no-audio"),
        TestTrack::Audio => Some("--no-video"),
        TestTrack::Both => None,
    };
    loop {
        // --no-play は指定しない。no_play はデコード自体を無効にするため映像 / 音声
        // フレームが得られなくなる。SDL プレイヤーは lib に含まれないため、再生は行われない。
        let mut args = vec!["--url", url.as_str(), "--transport", transport];
        if let Some(disabled_track) = disabled_track {
            args.push(disabled_track);
        }
        args.extend_from_slice(&["--mp4", &mp4_path]);
        if let Some(clear_key) = clear_key {
            args.extend_from_slice(&["--clear-key", clear_key]);
        }
        if subscribe_tracks {
            args.push("--subscribe-tracks");
        }
        // relay が自己署名証明書を使う場合だけ、明示的に検証をスキップする
        if e2e_insecure() {
            args.push("--insecure");
        }
        let config = moq_sub::cli::parse_args(&args)
            .expect("subscriber のオプションを解釈できること")
            .expect("subscriber の設定が返ること");

        let (frame_tx, frames) = std::sync::mpsc::channel();
        let (audio_tx, audio_frames) = std::sync::mpsc::channel();
        // 再生を行わないため、player_stop の送信側はここで保持し続ける
        let (player_stop, player_stop_rx) = tokio::sync::oneshot::channel();
        let shutdown = ShutdownController::new();
        // 表示側と同じようにテスト側でも減らすため、パイプラインと共有する
        let backlog = Arc::new(AtomicI64::new(0));
        // 再生を行わないためカタログの targetLatency は使わない。-1 は「カタログに無い」
        let target_latency_ms = Arc::new(AtomicI64::new(-1));
        // 再生を行わないため音声だけの購読の判定も使わない。初期値のまま (映像あり) にする
        let video_subscribed = Arc::new(AtomicBool::new(true));
        let mut task = tokio::spawn(moq_sub::pipeline::run(
            config,
            moq_sub::pipeline::PipelineIo {
                frame_tx,
                audio_tx: audio_tx.into(),
                display_backlog: Arc::clone(&backlog),
                target_latency_ms,
                video_subscribed,
                player_stop: player_stop_rx,
            },
            tokio_metrics::TaskMonitor::new(),
            shutdown.subscribe(),
        ));

        // フレームの受信はブロッキングなので、他のタスクを止めないようにする
        let mut first_frame_size = None;
        let mut first_audio_params = None;
        let mut first_audio_timestamp_kind = None;
        let mut first_video_latency_us = None;
        let mut first_audio_latency_us = None;
        let ready: std::result::Result<(), std::sync::mpsc::RecvTimeoutError> = match track {
            TestTrack::Video => tokio::task::block_in_place(|| {
                frames.recv_timeout(ATTEMPT_TIMEOUT).map(|frame| {
                    // 表示側と同じように、受け取った 1 枚目も待ちフレーム数から減らす
                    backlog.fetch_sub(1, Ordering::Relaxed);
                    first_frame_size = Some((frame.width, frame.height));
                    first_video_latency_us = video_latency_us(&frame);
                })
            }),
            TestTrack::Audio => tokio::task::block_in_place(|| {
                audio_frames.recv_timeout(ATTEMPT_TIMEOUT).map(|frame| {
                    first_audio_params = Some((frame.sample_rate, frame.channels));
                    first_audio_timestamp_kind = Some(frame.timestamp_kind);
                    first_audio_latency_us = audio_latency_us(&frame);
                })
            }),
            TestTrack::Both => tokio::task::block_in_place(|| {
                // 映像と音声の両方の最初のフレームが届くまで待つ
                let video = frames.recv_timeout(ATTEMPT_TIMEOUT)?;
                backlog.fetch_sub(1, Ordering::Relaxed);
                first_frame_size = Some((video.width, video.height));
                first_video_latency_us = video_latency_us(&video);
                let audio = audio_frames.recv_timeout(ATTEMPT_TIMEOUT)?;
                first_audio_params = Some((audio.sample_rate, audio.channels));
                first_audio_timestamp_kind = Some(audio.timestamp_kind);
                first_audio_latency_us = audio_latency_us(&audio);
                Ok(())
            }),
        };
        match ready {
            Ok(()) => {
                return Subscriber {
                    shutdown,
                    task,
                    frames,
                    audio_frames,
                    _player_stop: player_stop,
                    backlog,
                    first_frame_size,
                    first_audio_params,
                    first_audio_timestamp_kind,
                    first_video_latency_us,
                    first_audio_latency_us,
                };
            }
            Err(_) => {
                // catalog がまだ無いか、接続に失敗している。SUBSCRIBE の応答待ちのまま
                // 残るタスクは短い猶予で中断し、理由を残して再試行する
                tokio::time::timeout(ATTEMPT_SHUTDOWN_TIMEOUT, shutdown.shutdown())
                    .await
                    .ok();
                let attempt_result =
                    tokio::time::timeout(ATTEMPT_SHUTDOWN_TIMEOUT, &mut task).await;
                let last_error = match attempt_result {
                    Ok(Ok(Err(e))) => e.to_string(),
                    Ok(Err(e)) => format!("タスクが失敗しました: {e}"),
                    Ok(Ok(Ok(()))) => "フレームが届かないまま終了しました".to_string(),
                    Err(_) => {
                        task.abort();
                        let _ = task.await;
                        format!("起動試行が {ATTEMPT_SHUTDOWN_TIMEOUT:?} 以内に終了しませんでした")
                    }
                };
                // publisher が先に終了していれば subscriber 側の問題ではない
                if publisher.is_finished() {
                    let result = publisher.take_result().await;
                    panic!(
                        "subscriber がフレームを受信できないうちに publisher が終了しました: {result:?}"
                    );
                }
                assert!(
                    Instant::now() < deadline,
                    "subscriber が {READY_TIMEOUT:?} 以内にフレームを受信できませんでした (最後の失敗: {last_error})"
                );
                tokio::time::sleep(RETRY_INTERVAL).await;
            }
        }
    }
}

/// subscriber が受け取った映像と音声の最後の時刻
#[derive(Default)]
struct ReceivedFrameTimeline {
    /// 最後に受け取った映像フレームの timestamp_us
    last_video_us: Option<i64>,
    /// 最後に受け取った音声フレームの pts_us
    last_audio_pts_us: Option<i64>,
}

/// subscriber のチャネルに溜まっているフレームを取り出し、最後の時刻を更新する
///
/// 映像フレームを取り出した数だけ表示待ちのフレーム数を減らす。受け取ったフレームの時刻が
/// 前のフレームより巻き戻っていないことを確認する。チャネルが閉じている場合は pipeline が
/// 終了しているため、その結果を添えて失敗させる。取り出したフレーム数を返す。
async fn drain_ready_frames(
    subscriber: &mut Subscriber,
    timeline: &mut ReceivedFrameTimeline,
) -> usize {
    let mut received = 0;
    loop {
        match subscriber.frames.try_recv() {
            Ok(frame) => {
                // 表示側と同じように待ちフレーム数を減らす。減らさないとパイプラインが
                // 閾値 (MAX_DISPLAY_BACKLOG) を超えたとみなし、以降の group のデコードを省く。
                subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
                let timestamp_us = frame
                    .timestamp_us
                    .expect("映像フレームに Timestamp が載っていること");
                if let Some(previous) = timeline.last_video_us {
                    assert!(
                        timestamp_us >= previous,
                        "映像の timestamp_us が巻き戻らないこと: {previous} -> {timestamp_us}"
                    );
                }
                timeline.last_video_us = Some(timestamp_us);
                received += 1;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut subscriber.task).await;
                panic!(
                    "映像フレームのチャネルが閉じました (pipeline が終了しました): result={result:?}"
                );
            }
        }
    }
    loop {
        match subscriber.audio_frames.try_recv() {
            Ok(frame) => {
                if let Some(previous) = timeline.last_audio_pts_us {
                    assert!(
                        frame.pts_us >= previous,
                        "音声の PTS が巻き戻らないこと: {previous} -> {}",
                        frame.pts_us
                    );
                }
                timeline.last_audio_pts_us = Some(frame.pts_us);
                received += 1;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut subscriber.task).await;
                panic!(
                    "音声フレームのチャネルが閉じました (pipeline が終了しました): result={result:?}"
                );
            }
        }
    }
    received
}

/// 保護された LOCMAF の subscriber を起動し、録画ファイルができるまで待つ
///
/// 保護された track は復号しないためデコード済みフレームは届かない。購読と録画が始まった
/// ことは `--mp4` の出力ファイルが作られたことで判定する。録画ファイルは、録画する全 track
/// の最初の chunk が届いてから作られる。`track` は購読する保護された track であり、購読
/// しない側の track を `--no-video` / `--no-audio` で無効にする。
/// publisher が catalog を PUBLISH する前に起動した場合は、短い猶予で試行を中断して
/// 起動し直す。
async fn start_protected_subscriber(
    url: &str,
    transport: &str,
    namespace: &str,
    mp4_path: &std::path::Path,
    publisher: &mut Publisher,
    track: TestTrack,
) -> Subscriber {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mp4_path = mp4_path.to_string_lossy().to_string();
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let disabled_track = match track {
        TestTrack::Video => Some("--no-audio"),
        TestTrack::Audio => Some("--no-video"),
        TestTrack::Both => None,
    };
    loop {
        let mut args = vec!["--url", url.as_str(), "--transport", transport];
        if let Some(disabled_track) = disabled_track {
            args.push(disabled_track);
        }
        args.extend_from_slice(&["--mp4", &mp4_path]);
        if e2e_insecure() {
            args.push("--insecure");
        }
        let config = moq_sub::cli::parse_args(&args)
            .expect("subscriber のオプションを解釈できること")
            .expect("subscriber の設定が返ること");

        let (frame_tx, frames) = std::sync::mpsc::channel();
        let (audio_tx, audio_frames) = std::sync::mpsc::channel();
        let (player_stop, player_stop_rx) = tokio::sync::oneshot::channel();
        let shutdown = ShutdownController::new();
        let backlog = Arc::new(AtomicI64::new(0));
        let target_latency_ms = Arc::new(AtomicI64::new(-1));
        let video_subscribed = Arc::new(AtomicBool::new(true));
        let mut task = tokio::spawn(moq_sub::pipeline::run(
            config,
            moq_sub::pipeline::PipelineIo {
                frame_tx,
                audio_tx: audio_tx.into(),
                display_backlog: Arc::clone(&backlog),
                target_latency_ms,
                video_subscribed,
                player_stop: player_stop_rx,
            },
            tokio_metrics::TaskMonitor::new(),
            shutdown.subscribe(),
        ));

        let attempt_deadline = Instant::now() + ATTEMPT_TIMEOUT;
        let mut ready = false;
        while Instant::now() < attempt_deadline {
            if std::fs::metadata(mp4_path.as_str())
                .map(|metadata| metadata.len() > 0)
                .unwrap_or(false)
            {
                ready = true;
                break;
            }
            if task.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if ready {
            // 最初の media segment が書かれてから停止できるよう、少しだけ受信を続ける
            tokio::time::sleep(Duration::from_millis(500)).await;
            return Subscriber {
                shutdown,
                task,
                frames,
                audio_frames,
                _player_stop: player_stop,
                backlog,
                first_frame_size: None,
                first_audio_params: None,
                first_audio_timestamp_kind: None,
                first_video_latency_us: None,
                first_audio_latency_us: None,
            };
        }

        // 起動に失敗した理由を残して再試行する。SUBSCRIBE の応答待ちのまま残るタスクは
        // 短い猶予で中断する
        tokio::time::timeout(ATTEMPT_SHUTDOWN_TIMEOUT, shutdown.shutdown())
            .await
            .ok();
        let attempt_result = tokio::time::timeout(ATTEMPT_SHUTDOWN_TIMEOUT, &mut task).await;
        let last_error = match attempt_result {
            Ok(Ok(Err(e))) => e.to_string(),
            Ok(Err(e)) => format!("タスクが失敗しました: {e}"),
            Ok(Ok(Ok(()))) => "録画ファイルが作られないまま終了しました".to_string(),
            Err(_) => {
                task.abort();
                let _ = task.await;
                format!("起動試行が {ATTEMPT_SHUTDOWN_TIMEOUT:?} 以内に終了しませんでした")
            }
        };
        if publisher.is_finished() {
            let result = publisher.take_result().await;
            panic!("subscriber が録画を開始できないうちに publisher が終了しました: {result:?}");
        }
        assert!(
            Instant::now() < deadline,
            "subscriber が {READY_TIMEOUT:?} 以内に録画を開始できませんでした (最後の失敗: {last_error})"
        );
        tokio::time::sleep(RETRY_INTERVAL).await;
    }
}

/// CMSF の E2E ケースで使うライセンスサーバーの URL
///
/// 実在の URL をテストに書かないため、`example.com` だけを使う。
const CMSF_TEST_LA_URL: &str = "https://example.com/license";

/// CMSF の E2E ケースで使う FairPlay の証明書サーバーの URL
///
/// 実在の証明書 URL をテストに書かないため、`example.com` だけを使う。E2E は certURL の
/// signaling だけを対象にし、証明書の取得と復号は行わない。
const CMSF_TEST_CERT_URL: &str = "https://example.com/fairplay/cert";

/// catalog の購読で catalog が届くまで待つ上限
///
/// publisher は 30 秒ごとにカタログを新しい Group で送り直す。relay が cache から fill も
/// 購読も返さない場合でも、次の送り直しを受信できるだけの時間を取る。
const CATALOG_FETCH_TIMEOUT: Duration = Duration::from_secs(45);

/// catalog 購読の SUBSCRIBER_PRIORITY (draft-ietf-moq-msf-02 Appendix A.1.3)
///
/// 購読者はカタログ購読に他の同時購読より高い subscriber priority を使うこと (SHOULD)。
/// MOQT は値が小さいほど優先度が高いため、media の既定値 128 より小さい 64 を使う。
const CATALOG_SUBSCRIBER_PRIORITY: u8 = 64;

/// 16 バイトの値を CMSF の UUID 表記 (`8-4-4-4-12`) にする
///
/// draft-ietf-moq-cmsf-02 §5.2.1.2 (Default KIDs) / §5.2.1.4.1 (System ID): KID と
/// system ID は UUID 文字列で通知する。
fn cmsf_uuid_string(bytes: &[u8; 16]) -> String {
    let mut text = String::new();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// LOCMAF の保護された映像と DRM のオプションを指定して publisher を起動する
fn start_locmaf_drm_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    cmaf_path: &std::path::Path,
    drm_args: &[&str],
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let cmaf_path = cmaf_path.to_string_lossy().to_string();
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--input-cmaf",
        &cmaf_path,
    ];
    args.extend_from_slice(drm_args);
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");
    assert!(
        config.drm_system.is_some() || config.drm_la_url.is_some() || config.drm_cert_url.is_some(),
        "DRM オプションが設定に載ること: {drm_args:?}"
    );
    spawn_publisher(config)
}

/// LOCMAF の保護された音声と DRM のオプションを指定して publisher を起動する
///
/// `--input-cmaf-audio` の DRM オプションは保護された CMAF 音声 track に配線される。
fn start_locmaf_protected_audio_publisher(
    url: &str,
    transport: &str,
    namespace: &str,
    cmaf_path: &std::path::Path,
    drm_args: &[&str],
) -> Publisher {
    let url = msf_url(url, namespace, MSF_TRACK_NAME);
    let cmaf_path = cmaf_path.to_string_lossy().to_string();
    let mut args = vec![
        "--url",
        url.as_str(),
        "--transport",
        transport,
        "--input-cmaf-audio",
        &cmaf_path,
        "--no-video",
    ];
    args.extend_from_slice(drm_args);
    if e2e_insecure() {
        args.push("--insecure");
    }
    let config = moq_pub::cli::parse_args(&args)
        .expect("publisher のオプションを解釈できること")
        .expect("publisher の設定が返ること");
    assert!(
        config.drm_system.is_some() || config.drm_la_url.is_some(),
        "DRM オプションが設定に載ること: {drm_args:?}"
    );
    spawn_publisher(config)
}

/// catalog track を購読して完全カタログを取得する
///
/// FILL_PARAMETERS 付き SUBSCRIBE で relay の cache にあるカタログを fill fetch stream で
/// 受け取り、publisher が購読の受理時に新しい Group で送り直すカタログは Subgroup stream で
/// 受け取る。実 relay がまだ catalog を公開していない場合は接続し直して上限時間まで待つ。
async fn fetch_catalog(
    url: &str,
    transport: &str,
    namespace: &str,
) -> shiguredo_moqt::msf::MsfCatalog {
    let deadline = Instant::now() + CATALOG_FETCH_TIMEOUT;
    loop {
        match try_fetch_catalog(url, transport, namespace).await {
            Ok(catalog) => return catalog,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "catalog を {CATALOG_FETCH_TIMEOUT:?} 以内に取得できませんでした (最後の失敗: {e})"
                );
                tokio::time::sleep(RETRY_INTERVAL).await;
            }
        }
    }
}

/// catalog track を購読して完全カタログを取得する (1 回の接続)
async fn try_fetch_catalog(
    url: &str,
    transport: &str,
    namespace: &str,
) -> Result<shiguredo_moqt::msf::MsfCatalog, String> {
    use shiguredo_moqt::message_parameter::catalog_subscribe_parameters;
    use shiguredo_moqt::moqt_uri::parse_url;
    use shiguredo_moqt::msf::MSF_CATALOG_TRACK_NAME;
    use shiguredo_moqt::session::types::DataStreamId;
    use shiguredo_moqt::stream::DataStreamType;
    use shiguredo_moqt::stream::decoder::SubgroupStreamDecoder;

    let parsed_url = parse_url(url).map_err(|e| format!("URL を解釈できません: {e}"))?;
    let transport = tokio_moq::Transport::parse(transport)
        .map_err(|e| format!("transport を解釈できません: {e}"))?;
    let transport = tokio_moq::resolve_transport(Some(transport), &parsed_url)
        .map_err(|e| format!("transport を解決できません: {e}"))?;
    let namespace = tokio_moq::resolve_namespace(Some(namespace), &parsed_url)
        .map_err(|e| format!("namespace を解決できません: {e}"))?;
    let task_monitor = tokio_metrics::TaskMonitor::new();
    let (mut client, mut recv_acceptor) = tokio_moq::connect(
        &tokio_moq::ConnectParams {
            url: &parsed_url,
            transport,
            cert: None,
            insecure: e2e_insecure(),
            impl_name: "e2e-catalog",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: tokio_moq::multipath::MultipathOptions::default(),
            happy_eyeballs: happy_eyeballs::Config::default(),
        },
        &task_monitor,
    )
    .await
    .map_err(|e| format!("relay に接続できません: {e}"))?;
    // 応答を返さない relay で待ち続けないよう、moq-sub と同じ上限を設定する
    client.set_control_message_timeout_ms(Some(30_000));
    client.set_data_stream_timeout_ms(Some(30_000));
    let data_plane = client.data_plane();
    let subscription = client
        .subscribe_track_with_parameters(
            namespace,
            MSF_CATALOG_TRACK_NAME.to_vec(),
            catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
        )
        .await
        .map_err(|e| format!("catalog track を購読できません: {e}"))?;
    let deadline = tokio::time::Instant::now() + CATALOG_FETCH_TIMEOUT;

    loop {
        let accepted = tokio::time::timeout_at(deadline, recv_acceptor.accept_recv_stream())
            .await
            .map_err(|_| "catalog の stream を待つ時間を超えました".to_string())?
            .map_err(|e| format!("catalog の stream を受理できません: {e}"))?;
        let Some(mut stream) = accepted else {
            return Err("relay が stream の受信を終了しました".to_string());
        };
        let stream_id = DataStreamId(stream.stream_id());
        let Some((type_id, stream_type, buf)) =
            peek_data_stream_type(&mut stream, deadline).await?
        else {
            // 種別を持たないまま終端した stream は次の stream を待つ
            continue;
        };
        data_plane
            .recv_data_stream_type(stream_id, type_id)
            .map_err(|e| format!("data stream の種別を登録できません: {e}"))?;
        match stream_type {
            DataStreamType::Subgroup => {
                let mut decoder = SubgroupStreamDecoder::new();
                decoder.push(&buf);
                let header = loop {
                    match decoder
                        .try_decode_header()
                        .map_err(|e| format!("subgroup header を decode できません: {e}"))?
                    {
                        Some(header) => break header,
                        None => {
                            let Some(data) =
                                read_stream_data(&mut stream, &data_plane, stream_id, deadline)
                                    .await?
                            else {
                                return Err(
                                    "subgroup header の前に stream が終端しました".to_string()
                                );
                            };
                            decoder.push(&data);
                        }
                    }
                };
                if header.track_alias != subscription.track_alias {
                    // 購読していない track の stream は読み捨てて次の stream を待つ
                    drain_stream(&mut stream, &data_plane, stream_id, deadline).await?;
                    continue;
                }
                let _ = data_plane
                    .recv_subgroup_header(stream_id, &header)
                    .map_err(|e| format!("subgroup header を登録できません: {e}"))?;
                // カタログは Group の先頭 Object が完全カタログである
                let payload = loop {
                    let Some(object) = decoder
                        .try_decode_object()
                        .map_err(|e| format!("catalog の Object を decode できません: {e}"))?
                    else {
                        let Some(data) =
                            read_stream_data(&mut stream, &data_plane, stream_id, deadline).await?
                        else {
                            return Err(
                                "catalog の Object の前に stream が終端しました".to_string()
                            );
                        };
                        decoder.push(&data);
                        continue;
                    };
                    let payload_length = object.payload_length;
                    let _ = data_plane
                        .recv_subgroup_object(stream_id, &object)
                        .map_err(|e| format!("catalog の Object を登録できません: {e}"))?;
                    if payload_length == 0 {
                        // status 付き Object は payload を持たない
                        continue;
                    }
                    break read_catalog_payload(
                        &mut stream,
                        &data_plane,
                        stream_id,
                        &mut decoder,
                        deadline,
                    )
                    .await?;
                };
                // 読み切って Session の data stream の会計を閉じる
                drain_stream(&mut stream, &data_plane, stream_id, deadline).await?;
                return decode_catalog(&payload);
            }
            DataStreamType::Fetch => {
                // relay の cache から fill fetch でカタログが届く経路。読めなかった場合は
                // 購読で届くカタログを待つ
                match read_catalog_fetch_payload(
                    &mut stream,
                    &data_plane,
                    stream_id,
                    &buf,
                    subscription.request_id,
                    deadline,
                )
                .await
                {
                    Some(payload) => return decode_catalog(&payload),
                    None => continue,
                }
            }
            DataStreamType::Padding => {
                drain_stream(&mut stream, &data_plane, stream_id, deadline).await?;
            }
        }
    }
}

/// catalog の payload を完全カタログとして decode する
fn decode_catalog(payload: &[u8]) -> Result<shiguredo_moqt::msf::MsfCatalog, String> {
    let document = shiguredo_moqt::msf::MsfCatalogDocument::decode(
        payload,
        shiguredo_moqt::msf::MsfCompression::None,
    )
    .map_err(|e| format!("catalog を decode できません: {e}"))?;
    let shiguredo_moqt::msf::MsfCatalogDocument::Full(catalog) = document else {
        return Err("catalog が完全カタログではありません".to_string());
    };
    Ok(catalog)
}

/// fill fetch stream から最初の catalog Object の payload を読み出す
///
/// FILL_PARAMETERS 付き SUBSCRIBE に対応する fill fetch stream では、catalog の Object が
/// FETCH_HEADER で始まる uni stream で届く (draft-ietf-moq-transport-23 §3.4)。fill が
/// 拒否された場合や読めなかった場合は `None` を返し、購読で届くカタログを待つ。
async fn read_catalog_fetch_payload(
    stream: &mut tokio_moq::transport::RecvStream,
    data_plane: &tokio_moq::moqt_client::DataPlaneHandle,
    stream_id: shiguredo_moqt::session::types::DataStreamId,
    buf: &[u8],
    expected_request_id: u64,
    deadline: tokio::time::Instant,
) -> Option<Vec<u8>> {
    use shiguredo_moqt::stream::decoder::{DecodedFetchEntry, FetchStreamDecoder};
    use tokio_moq::moqt_client::{FetchHeaderRegistration, FetchHeaderResolution};

    let mut decoder = FetchStreamDecoder::new();
    decoder.push(buf);
    let fetch_header = loop {
        match decoder.try_decode_header() {
            Ok(Some(header)) => break header,
            Ok(None) => {}
            Err(_) => {
                // 読めなかった stream を Session の会計から外す。残すと data stream の
                // 待ちがタイムアウトしてセッションごと落ちる
                let _ = data_plane.send_data_stream_stop_sending(stream_id);
                let _ = drain_stream(stream, data_plane, stream_id, deadline).await;
                data_plane.clear_data_stream_stop_sending(stream_id);
                return None;
            }
        }
        let data = match read_stream_data(stream, data_plane, stream_id, deadline).await {
            Ok(data) => data?,
            Err(_) => {
                let _ = data_plane.send_data_stream_stop_sending(stream_id);
                let _ = drain_stream(stream, data_plane, stream_id, deadline).await;
                data_plane.clear_data_stream_stop_sending(stream_id);
                return None;
            }
        };
        decoder.push(&data);
    };
    if fetch_header.request_id != expected_request_id {
        // 自側が発行した購読の fill ではない stream は読み捨てる
        let _ = drain_stream(stream, data_plane, stream_id, deadline).await;
        return None;
    }
    match data_plane
        .recv_fetch_header(stream_id, &fetch_header)
        .ok()?
    {
        FetchHeaderRegistration::Accepted => {}
        FetchHeaderRegistration::Pending(pending) => {
            match data_plane.wait_fetch_header_registration(pending).await {
                FetchHeaderResolution::Accepted => {}
                FetchHeaderResolution::Discarded => {
                    let _ = drain_stream(stream, data_plane, stream_id, deadline).await;
                    return None;
                }
            }
        }
        FetchHeaderRegistration::Rejected => {
            let _ = drain_stream(stream, data_plane, stream_id, deadline).await;
            return None;
        }
    }
    loop {
        let entry = match decoder.try_decode_entry() {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                let data = read_stream_data(stream, data_plane, stream_id, deadline)
                    .await
                    .ok()??;
                decoder.push(&data);
                continue;
            }
            Err(_) => {
                let _ = data_plane.send_data_stream_stop_sending(stream_id);
                let _ = drain_stream(stream, data_plane, stream_id, deadline).await;
                data_plane.clear_data_stream_stop_sending(stream_id);
                return None;
            }
        };
        if data_plane.recv_fetch_entry(stream_id, &entry).is_err() {
            let _ = data_plane.send_data_stream_stop_sending(stream_id);
            let _ = drain_stream(stream, data_plane, stream_id, deadline).await;
            return None;
        }
        let DecodedFetchEntry::Object(object) = &entry else {
            // 範囲の終端を表す entry は payload を持たない
            continue;
        };
        if object.payload_length == 0 {
            continue;
        }
        loop {
            if let Some(payload) = decoder.try_read_payload() {
                return Some(payload.to_vec());
            }
            let data = read_stream_data(stream, data_plane, stream_id, deadline)
                .await
                .ok()??;
            decoder.push(&data);
        }
    }
}

/// catalog の Subgroup stream から次の Object の payload を読み出す
async fn read_catalog_payload(
    stream: &mut tokio_moq::transport::RecvStream,
    data_plane: &tokio_moq::moqt_client::DataPlaneHandle,
    stream_id: shiguredo_moqt::session::types::DataStreamId,
    decoder: &mut shiguredo_moqt::stream::decoder::SubgroupStreamDecoder,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, String> {
    loop {
        if let Some(payload) = decoder.try_read_payload() {
            return Ok(payload.to_vec());
        }
        let Some(data) = read_stream_data(stream, data_plane, stream_id, deadline).await? else {
            return Err("catalog の payload の前に stream が終端しました".to_string());
        };
        decoder.push(&data);
    }
}

/// 受信 stream の先頭の stream type を読む
///
/// stream は種別の varint から始まる (draft-ietf-moq-transport-23 §11.2)。読み込んだ bytes は
/// `SubgroupStreamDecoder` にそのまま渡せるよう、種別の varint を含めて返す。
async fn peek_data_stream_type(
    stream: &mut tokio_moq::transport::RecvStream,
    deadline: tokio::time::Instant,
) -> Result<Option<(u64, shiguredo_moqt::stream::DataStreamType, Vec<u8>)>, String> {
    use shiguredo_moqt::decoder::MessageDecoder;
    use shiguredo_moqt::parameter::DEFAULT_MAX_CONTROL_MESSAGE_SIZE;
    use shiguredo_moqt::stream::classify_data_stream_type;
    use tokio_moq::transport::RecvChunk;

    let mut decoder = MessageDecoder::new(DEFAULT_MAX_CONTROL_MESSAGE_SIZE);
    let mut buf = Vec::new();
    loop {
        if let Some(type_id) = decoder
            .try_decode_varint()
            .map_err(|e| format!("stream type を decode できません: {e}"))?
        {
            let stream_type = classify_data_stream_type(type_id)
                .ok_or_else(|| format!("未対応の data stream type です: {type_id}"))?;
            return Ok(Some((type_id, stream_type, buf)));
        }
        let chunk = tokio::time::timeout_at(deadline, stream.receive_chunk())
            .await
            .map_err(|_| "stream type を待つ時間を超えました".to_string())?
            .map_err(|e| format!("stream からデータを受け取れません: {e}"))?;
        match chunk {
            RecvChunk::Data(data) => {
                buf.extend_from_slice(&data);
                decoder.push(&data);
            }
            RecvChunk::End(_) => return Ok(None),
        }
    }
}

/// 登録済みの data stream から次のデータを受け取る
///
/// 終端したら Session へ終端を通知して `None` を返す。
async fn read_stream_data(
    stream: &mut tokio_moq::transport::RecvStream,
    data_plane: &tokio_moq::moqt_client::DataPlaneHandle,
    stream_id: shiguredo_moqt::session::types::DataStreamId,
    deadline: tokio::time::Instant,
) -> Result<Option<Vec<u8>>, String> {
    use tokio_moq::transport::RecvChunk;

    let chunk = tokio::time::timeout_at(deadline, stream.receive_chunk())
        .await
        .map_err(|_| "catalog stream を待つ時間を超えました".to_string())?
        .map_err(|e| format!("catalog stream からデータを受け取れません: {e}"))?;
    match chunk {
        RecvChunk::Data(data) => Ok(Some(data.to_vec())),
        RecvChunk::End(end) => {
            data_plane
                .recv_data_stream_closed(stream_id, end)
                .map_err(|e| format!("data stream の終端を登録できません: {e}"))?;
            Ok(None)
        }
    }
}

/// 終端まで stream を読み捨てる
async fn drain_stream(
    stream: &mut tokio_moq::transport::RecvStream,
    data_plane: &tokio_moq::moqt_client::DataPlaneHandle,
    stream_id: shiguredo_moqt::session::types::DataStreamId,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    while read_stream_data(stream, data_plane, stream_id, deadline)
        .await?
        .is_some()
    {}
    Ok(())
}

/// relay を介した publish / subscribe の往復を検証する
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("roundtrip");
    let dir = WorkDir::new("roundtrip");
    let mp4_path = dir.path().join("subscriber.mp4");

    // 1. publisher を起動して SETUP と PUBLISH を完了させる
    let mut publisher = start_publisher(&url, &transport, &namespace, false);

    // 2. subscriber を起動し、catalog の取得と SUBSCRIBE を完了させる
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Video,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some(VIDEO_SIZE),
        "publisher が生成した映像のサイズでデコードできること"
    );
    // 最初のフレームも遅延の分布に含める。購読境界より前のフレームが多数届いていれば、
    // ここで測れないか、p95 が上限を超える
    let mut latencies_us = vec![
        subscriber
            .first_video_latency_us
            .expect("最初の映像フレームに壁時計の Timestamp が載っていること"),
    ];

    // 3. 映像を受け取り続ける
    let mut received: u64 = 1;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        // フレームの受信はブロッキングなので、他のタスクを止めないようにする
        match tokio::task::block_in_place(|| {
            subscriber.frames.recv_timeout(Duration::from_millis(500))
        }) {
            Ok(frame) => {
                received += 1;
                last_received = Instant::now();
                latencies_us.push(
                    video_latency_us(&frame)
                        .expect("映像フレームに壁時計の Timestamp が載っていること"),
                );
                // 表示側と同じように待ちフレーム数を減らす。減らさないとパイプラインが
                // 閾値 (MAX_DISPLAY_BACKLOG) を超えたとみなし、以降の group のデコードを省く。
                subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // pipeline が終了している。理由を取り出して報告する
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, subscriber.task).await;
                panic!(
                    "映像フレームのチャネルが閉じました (pipeline が終了しました): received={received}, result={result:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        received >= MIN_FRAMES,
        "映像フレームを継続して受信できること: received={received}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで映像フレームが届くこと: 最後の受信から {:?} (received={received}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );
    assert_latency_within_limit("映像", &latencies_us);

    // 4. 受信した映像が MP4 に保存されている
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "MP4 に映像が保存されていること: {mp4_size} バイト"
    );

    // 5. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;
}

/// publisher の停止と再接続後も SUBSCRIBE_TRACKS の subscriber が再生と録画を続けることを検証する
///
/// publisher 1 が live の映像と音声を配信し、`--subscribe-tracks` を指定した subscriber が
/// catalog を SUBSCRIBE で取得して video / audio の PUBLISH を受ける。publisher 1 を停止し、
/// 遅延フレームが届かなくなるまで drain したあと、同じ namespace / track で publisher 2 を
/// 再試行ループで起動する。publisher 2 の新しい PUBLISH へ引き継がれ、停止前より大きい
/// timestamp_us / pts_us を持つ映像と音声のフレームが届き、MP4 のサイズが増加することを確認する。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_publisher_reconnect_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("publisher-reconnect");
    let dir = WorkDir::new("publisher-reconnect");
    let mp4_path = dir.path().join("subscriber-reconnect.mp4");

    // 1. 映像と音声を配信する publisher 1 を起動する
    let mut publisher1 = start_publisher(&url, &transport, &namespace, true);

    // 2. subscriber を --subscribe-tracks 付きで起動し、catalog の取得と最初のフレームを待つ
    let mut subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher1,
        TestTrack::Both,
        true,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some(VIDEO_SIZE),
        "publisher 1 が生成した映像のサイズでデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "publisher 1 が配信した音声のサンプルレートとチャンネル数でデコードできること"
    );

    // 3. 停止前に最後の時刻を記録できるよう、映像と音声のフレームをそれぞれ 1 つ以上受け取る
    let mut timeline = ReceivedFrameTimeline::default();
    // QUIC の idle timeout より前に再接続を完了させるため、最後にフレームを受信した時刻を
    // 記録し、その時刻から RECONNECT_READY_TIMEOUT を測る
    let mut last_frame_received = Instant::now();
    let pre_stop_deadline = Instant::now() + READY_TIMEOUT;
    while timeline.last_video_us.is_none() || timeline.last_audio_pts_us.is_none() {
        let received = drain_ready_frames(&mut subscriber, &mut timeline).await;
        if received > 0 {
            last_frame_received = Instant::now();
        }
        if received == 0 {
            assert!(
                Instant::now() < pre_stop_deadline,
                "subscriber が publisher 1 の映像と音声フレームを受信できませんでした: video={:?}, audio={:?}",
                timeline.last_video_us,
                timeline.last_audio_pts_us
            );
            tokio::time::sleep(RECONNECT_POLL_INTERVAL).await;
        }
    }

    // 録画が開始されていることを確認してから publisher 1 を停止する。MP4 ファイルは
    // 最初の映像キーフレームを録画器が受け取った時点で作られる
    let mp4_ready_deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(metadata) = std::fs::metadata(&mp4_path)
            && metadata.len() > 0
        {
            break;
        }
        assert!(
            Instant::now() < mp4_ready_deadline,
            "publisher 1 の録画が開始されませんでした: path={}",
            mp4_path.display()
        );
        tokio::time::sleep(RECONNECT_POLL_INTERVAL).await;
    }

    // 4. publisher 1 を shutdown し、パイプラインの終了を待つ
    publisher1.stop().await;
    // publisher 1 停止時点の MP4 サイズを記録する。録画ファイルは録画用スレッドが
    // 最初のサンプルを書き出す時点で作られるため、作成されるまで待つ
    let mp4_deadline = Instant::now() + READY_TIMEOUT;
    let mp4_size_after_publisher1_stop = loop {
        match std::fs::metadata(&mp4_path) {
            Ok(metadata) if metadata.len() > 0 => break metadata.len(),
            _ => {
                assert!(
                    Instant::now() < mp4_deadline,
                    "publisher 1 停止後に MP4 ファイルが作成されませんでした: path={}",
                    mp4_path.display()
                );
                tokio::time::sleep(RECONNECT_POLL_INTERVAL).await;
            }
        }
    };

    // 5. フレームが RECONNECT_QUIET_PERIOD の間届かなくなるまで drain し、
    //    最後の映像 timestamp_us と音声 pts_us を記録する
    loop {
        let received = drain_ready_frames(&mut subscriber, &mut timeline).await;
        if received > 0 {
            last_frame_received = Instant::now();
        }
        if last_frame_received.elapsed() >= RECONNECT_QUIET_PERIOD {
            break;
        }
        tokio::time::sleep(RECONNECT_POLL_INTERVAL).await;
    }
    let last_video_before_reconnect = timeline
        .last_video_us
        .expect("publisher 1 の映像フレームの timestamp_us を観測していること");
    let last_audio_before_reconnect = timeline
        .last_audio_pts_us
        .expect("publisher 1 の音声フレームの pts_us を観測していること");
    // 停止直後は publisher 1 の遅延フレームの書き出しが続くため、drain で落ち着いた
    // 時点のサイズも再接続前の基準として記録する
    let mp4_size_before_reconnect = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();

    // 6. publisher 2 を再試行ループで起動し、新しい PUBLISH から停止前より後の
    //    映像 timestamp_us と音声 pts_us のフレームを受信する
    let reconnect_deadline = last_frame_received + RECONNECT_READY_TIMEOUT;
    let mut last_failure: Option<String> = None;
    let publisher2 = loop {
        assert!(
            Instant::now() < reconnect_deadline,
            "publisher 2 の起動が {RECONNECT_READY_TIMEOUT:?} 以内に成功しませんでした (最後の失敗: {last_failure:?})"
        );
        let mut candidate = start_publisher(&url, &transport, &namespace, true);
        let failure = loop {
            // 起動した publisher 2 が終了したら結果を確認し、失敗なら次の試行へ進む
            if candidate.is_finished() {
                let reason = match candidate.take_result().await {
                    Some(Ok(())) => {
                        "publisher 2 が再接続後のフレームを配信する前に正常終了しました".to_string()
                    }
                    Some(Err(e)) => format!("publisher 2 が失敗しました: {e:?}"),
                    None => "publisher 2 の結果を取得できませんでした".to_string(),
                };
                break Some(reason);
            }
            let received = drain_ready_frames(&mut subscriber, &mut timeline).await;
            // 停止前より大きい値の映像 timestamp_us と音声 pts_us を受け取ったら再接続成功
            let video_reconnected = timeline
                .last_video_us
                .is_some_and(|timestamp_us| timestamp_us > last_video_before_reconnect);
            let audio_reconnected = timeline
                .last_audio_pts_us
                .is_some_and(|pts_us| pts_us > last_audio_before_reconnect);
            if video_reconnected && audio_reconnected {
                break None;
            }
            assert!(
                Instant::now() < reconnect_deadline,
                "publisher 2 の新しい PUBLISH から再接続後の映像 / 音声フレームを受信できませんでした: video={:?}, audio={:?}, last_video_before={last_video_before_reconnect}, last_audio_before={last_audio_before_reconnect}",
                timeline.last_video_us,
                timeline.last_audio_pts_us
            );
            if received == 0 {
                tokio::time::sleep(RECONNECT_POLL_INTERVAL).await;
            }
        };
        match failure {
            None => break candidate,
            Some(reason) => {
                last_failure = Some(reason);
                let remaining = reconnect_deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "publisher 2 の起動が {RECONNECT_READY_TIMEOUT:?} 以内に成功しませんでした (最後の失敗: {last_failure:?})"
                );
                tokio::time::sleep(RETRY_INTERVAL.min(remaining)).await;
            }
        }
    };

    // 7. 再接続後も録画が続き、MP4 のサイズが増加することを確認する。
    //    録画は別スレッドが書き出すため、サイズが増えるまでフレームを受け取り続ける
    let growth_deadline = Instant::now() + RECORDING_GROWTH_TIMEOUT;
    let mut mp4_size_after_reconnect = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    while mp4_size_after_reconnect <= mp4_size_before_reconnect {
        let received = drain_ready_frames(&mut subscriber, &mut timeline).await;
        mp4_size_after_reconnect = std::fs::metadata(&mp4_path)
            .expect("MP4 ファイルが作成されていること")
            .len();
        assert!(
            Instant::now() < growth_deadline,
            "再接続後のフレーム受信で MP4 のサイズが増加しませんでした: stop={mp4_size_after_publisher1_stop}, before={mp4_size_before_reconnect}, after={mp4_size_after_reconnect}"
        );
        if received == 0 {
            tokio::time::sleep(RECONNECT_POLL_INTERVAL).await;
        }
    }
    assert!(
        mp4_size_after_reconnect > mp4_size_after_publisher1_stop,
        "publisher 1 停止時点より MP4 のサイズが増加していること: stop={mp4_size_after_publisher1_stop}, after={mp4_size_after_reconnect}"
    );
    assert!(
        !subscriber.task.is_finished(),
        "subscriber のパイプラインが再接続後も終了していないこと"
    );

    // 8. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher2.stop().await;
}

/// relay を介した LOCMAF packaging の映像の往復を検証する
///
/// publisher は `--input-cmaf` で fMP4 の映像トラックを LOCMAF packaging として配信し、
/// subscriber は catalog の `locmaf` track を購読して CMAF chunk を再構成し、デコードと
/// `--mp4` 録画まで行う。moq-pub の LOCMAF 配信は映像だけであるため、確認するのは映像だけである。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_locmaf_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("locmaf");
    let dir = WorkDir::new("locmaf");
    let cmaf_path = dir.path().join("input.mp4");
    let mp4_path = dir.path().join("subscriber-locmaf.mp4");
    write_locmaf_cmaf(&cmaf_path);

    // 1. publisher を起動して LOCMAF packaging の PUBLISH を完了させる
    let mut publisher = start_locmaf_publisher(&url, &transport, &namespace, &cmaf_path);

    // 2. subscriber を起動し、catalog から locmaf track を選んで購読させる
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Video,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some((64, 48)),
        "LOCMAF の CMAF Header の解像度でデコードできること"
    );

    // 3. 映像を受け取り続ける
    let mut received: u64 = 1;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        // フレームの受信はブロッキングなので、他のタスクを止めないようにする
        match tokio::task::block_in_place(|| {
            subscriber.frames.recv_timeout(Duration::from_millis(500))
        }) {
            Ok(_frame) => {
                received += 1;
                last_received = Instant::now();
                // 表示側と同じように待ちフレーム数を減らす
                subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // pipeline が終了している。理由を取り出して報告する
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, subscriber.task).await;
                panic!(
                    "LOCMAF の映像フレームのチャネルが閉じました (pipeline が終了しました): received={received}, result={result:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        received >= MIN_FRAMES,
        "LOCMAF の映像フレームを継続して受信できること: received={received}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで LOCMAF の映像フレームが届くこと: 最後の受信から {:?} (received={received}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );

    // 4. 受信した映像が MP4 に保存されている
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("LOCMAF の MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "LOCMAF の映像が MP4 に保存されていること: {mp4_size} バイト"
    );

    // 5. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;
}

/// relay を介した LOCMAF packaging の音声の往復を検証する
///
/// publisher は `--input-cmaf-audio` と `--no-video` で音声だけを LOCMAF packaging として
/// 配信し、subscriber は catalog の `locmaf` の音声 track を購読して音声フレームをデコードし、
/// `--mp4` に録画する。LOCMAF の Object は LOC property を載せないため、受信側は sample の
/// DTS から作った [`TimestampKind::MediaTime`] の時刻を受け取る。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_locmaf_audio_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("locmaf-audio");
    let dir = WorkDir::new("locmaf-audio");
    let cmaf_path = dir.path().join("input-audio.mp4");
    let mp4_path = dir.path().join("subscriber-locmaf-audio.mp4");
    // 20 ms × 100 フレーム = 2 秒。2 segment (2 group) になる
    write_locmaf_audio_cmaf(&cmaf_path, 100);
    assert_eq!(
        first_sample_pts_us(&cmaf_path),
        0,
        "入力の先頭 sample の PTS は 0 であること"
    );

    // 1. publisher を起動して LOCMAF の音声の PUBLISH を完了させる
    let mut publisher = start_locmaf_audio_publisher(&url, &transport, &namespace, &cmaf_path);

    // 2. subscriber を起動し、catalog から locmaf の音声 track を購読させる
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Audio,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "CMAF Header の sample entry のサンプルレートとチャンネル数でデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_timestamp_kind,
        Some(TimestampKind::MediaTime),
        "LOCMAF の音声は TIMESTAMP を載せないため sample の DTS 由来の時刻で届くこと"
    );

    // 3. 音声フレームを受け取り続ける
    let mut received: u64 = 1;
    let mut first_pts: Option<i64> = None;
    let mut last_pts: Option<i64> = None;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        // フレームの受信はブロッキングなので、他のタスクを止めないようにする
        match tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(500))
        }) {
            Ok(frame) => {
                received += 1;
                last_received = Instant::now();
                assert_eq!(
                    frame.timestamp_kind,
                    TimestampKind::MediaTime,
                    "LOCMAF の音声フレームは壁時計ではなくメディア時刻で届くこと"
                );
                if first_pts.is_none() {
                    first_pts = Some(frame.pts_us);
                }
                // 音声の PTS は sample の DTS から作るため、到着順に進む
                if let Some(previous) = last_pts {
                    assert!(
                        frame.pts_us >= previous,
                        "音声の PTS が巻き戻らないこと: {previous} -> {}",
                        frame.pts_us
                    );
                }
                last_pts = Some(frame.pts_us);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // pipeline が終了している。理由を取り出して報告する
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, subscriber.task).await;
                panic!(
                    "LOCMAF の音声フレームのチャネルが閉じました (pipeline が終了しました): received={received}, result={result:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        received >= MIN_AUDIO_FRAMES,
        "LOCMAF の音声フレームを継続して受信できること: received={received}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで LOCMAF の音声フレームが届くこと: 最後の受信から {:?} (received={received}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );
    // 20 ms 間隔の音声が続いていること
    let span_us = last_pts.expect("音声フレームの PTS を観測していること")
        - first_pts.expect("音声フレームの PTS を観測していること");
    assert!(
        span_us >= 1_000_000,
        "音声の PTS が 1 秒以上進むこと: {span_us}us (received={received})"
    );

    // 4. 受信した音声が MP4 に保存されている
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("LOCMAF の音声の MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "LOCMAF の音声が MP4 に保存されていること: {mp4_size} バイト"
    );

    // 5. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;
}

/// relay を介したライブ LOCMAF 映像の ClearKey 往復を検証する
///
/// publisher は疑似キャプチャの映像を VP9 でエンコードし、VP9 binding の subsample の
/// 規則で暗号化した LOCMAF を送出する。subscriber は `--clear-key` で復号してデコードし、
/// 暗号化された sample を fragmented MP4 に録画する。VP9 を選ぶのは、暗号化と復号の
/// 経路が H.264 / H.265 の NAL 走査とは独立しているためである。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_live_locmaf_clearkey_video_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("live-locmaf-clearkey-video");
    let dir = WorkDir::new("live-locmaf-clearkey-video");
    let mp4_path = dir.path().join("subscriber-live-locmaf-clearkey-video.mp4");
    let clear_key = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";

    // 1. publisher を起動して、暗号化した LOCMAF 映像の PUBLISH を完了させる
    let mut publisher =
        start_live_locmaf_clearkey_video_publisher(&url, &transport, &namespace, clear_key, "vp9");

    // 2. 鍵を渡さない subscriber も起動し、同じ暗号文を別の MP4 に録画させる。
    //    復号したデータで録画を書き換えていないことを、あとで 2 つの録画を比べて確かめる
    let reference_path = dir
        .path()
        .join("subscriber-live-locmaf-clearkey-video-reference.mp4");
    let reference = start_protected_subscriber(
        &url,
        &transport,
        &namespace,
        &reference_path,
        &mut publisher,
        TestTrack::Video,
    )
    .await;

    // 3. subscriber を起動し、catalog の locmaf の映像 track を鍵で復号させる
    let subscriber = start_subscriber_inner(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Video,
        Some(clear_key),
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some(VIDEO_SIZE),
        "復号した映像を catalog の解像度でデコードできること"
    );

    // 4. 復号した映像フレームを受け取り続ける
    let mut received: u64 = 1;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        match tokio::task::block_in_place(|| {
            subscriber.frames.recv_timeout(Duration::from_millis(500))
        }) {
            Ok(_frame) => {
                received += 1;
                last_received = Instant::now();
                // 表示側と同じように待ちフレーム数を減らす
                subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, subscriber.task).await;
                panic!(
                    "ClearKey の映像フレームのチャネルが閉じました (pipeline が終了しました): received={received}, result={result:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        received >= MIN_FRAMES,
        "ClearKey の映像フレームを継続して受信できること: received={received}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで映像フレームが届くこと: 最後の受信から {:?} (received={received})",
        last_received.elapsed()
    );

    // 5. 受信した映像が MP4 に保存されている
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "MP4 に映像が保存されていること: {mp4_size} バイト"
    );

    // 6. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    reference.stop().await;
    publisher.stop().await;

    // 7. 録画した MP4 に CENC のメタデータが残り、sample が受信した暗号文のままである
    let (kid, _) = parse_clear_key(clear_key);
    let recorded = read_recorded_fmp4(&mp4_path);
    assert_recorded_clearkey_recording(&recorded, shiguredo_mp4::TrackKind::Video, &kid, true);
    let reference_recorded = read_recorded_fmp4(&reference_path);
    assert_recording_keeps_ciphertext(&recorded, &reference_recorded);
}

/// relay を介したライブ LOCMAF 音声の ClearKey 往復を検証する
///
/// publisher は疑似キャプチャの音声を Opus でエンコードし、full-sample で暗号化した
/// LOCMAF を送出する。subscriber は `--clear-key` で復号してデコードし、暗号化された
/// sample を fragmented MP4 に録画する。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_live_locmaf_clearkey_audio_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("live-locmaf-clearkey-audio");
    let dir = WorkDir::new("live-locmaf-clearkey-audio");
    let mp4_path = dir.path().join("subscriber-live-locmaf-clearkey-audio.mp4");
    let clear_key = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";

    // 1. publisher を起動して、暗号化した LOCMAF 音声の PUBLISH を完了させる
    let mut publisher =
        start_live_locmaf_clearkey_audio_publisher(&url, &transport, &namespace, clear_key);

    // 2. 鍵を渡さない subscriber も起動し、同じ暗号文を別の MP4 に録画させる。
    //    復号したデータで録画を書き換えていないことを、あとで 2 つの録画を比べて確かめる
    let reference_path = dir
        .path()
        .join("subscriber-live-locmaf-clearkey-audio-reference.mp4");
    let reference = start_protected_subscriber(
        &url,
        &transport,
        &namespace,
        &reference_path,
        &mut publisher,
        TestTrack::Audio,
    )
    .await;

    // 3. subscriber を起動し、catalog の locmaf の音声 track を鍵で復号させる
    let subscriber = start_subscriber_inner(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Audio,
        Some(clear_key),
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "復号した音声を catalog の samplerate と channelConfig でデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_timestamp_kind,
        Some(TimestampKind::MediaTime),
        "LOCMAF の音声は TIMESTAMP を載せないため sample の DTS 由来の時刻で届くこと"
    );

    // 4. 復号した音声フレームを受け取り続ける
    let mut received: u64 = 1;
    let mut first_pts: Option<i64> = None;
    let mut last_pts: Option<i64> = None;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        match tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(500))
        }) {
            Ok(frame) => {
                received += 1;
                last_received = Instant::now();
                assert_eq!(
                    frame.timestamp_kind,
                    TimestampKind::MediaTime,
                    "LOCMAF の音声フレームは壁時計ではなくメディア時刻で届くこと"
                );
                if first_pts.is_none() {
                    first_pts = Some(frame.pts_us);
                }
                if let Some(previous) = last_pts {
                    assert!(
                        frame.pts_us >= previous,
                        "音声の PTS が巻き戻らないこと: {previous} -> {}",
                        frame.pts_us
                    );
                }
                last_pts = Some(frame.pts_us);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, subscriber.task).await;
                panic!(
                    "ClearKey の音声フレームのチャネルが閉じました (pipeline が終了しました): received={received}, result={result:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        received >= MIN_AUDIO_FRAMES,
        "ClearKey の音声フレームを継続して受信できること: received={received}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで ClearKey の音声フレームが届くこと: 最後の受信から {:?} (received={received}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );
    let span_us = last_pts.expect("音声フレームの PTS を観測していること")
        - first_pts.expect("音声フレームの PTS を観測していること");
    assert!(
        span_us >= 1_000_000,
        "音声の PTS が 1 秒以上進むこと: {span_us}us (received={received})"
    );

    // 5. 復号して再生しても、録画は暗号化された sample のまま保存される
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("ClearKey の音声の MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "ClearKey の音声が MP4 に保存されていること: {mp4_size} バイト"
    );

    // 6. publisher を止めるときに、フェードのために保持していた最後の音声チャンクが
    //    送られる。疑似音声キャプチャは音声エンコーダを通るため保持チャンクがある
    publisher.stop().await;
    let flushed = tokio::task::block_in_place(|| {
        subscriber.audio_frames.recv_timeout(Duration::from_secs(5))
    });
    assert!(
        flushed.is_ok(),
        "シャットダウン時に保持していた最後の音声チャンクが届くこと"
    );
    // 7. subscriber と reference も graceful shutdown で正常終了する
    subscriber.stop().await;
    reference.stop().await;

    // 8. 録画した MP4 に CENC のメタデータが残り、sample が受信した暗号文のままである
    let (kid, _) = parse_clear_key(clear_key);
    let recorded = read_recorded_fmp4(&mp4_path);
    assert_recorded_clearkey_recording(&recorded, shiguredo_mp4::TrackKind::Audio, &kid, false);
    let reference_recorded = read_recorded_fmp4(&reference_path);
    assert_recording_keeps_ciphertext(&recorded, &reference_recorded);
}

/// relay を介した LOCMAF packaging の映像 + 音声の往復を検証する
///
/// publisher は `--input-cmaf` と `--input-cmaf-audio` で別ファイルの映像と音声を 1 つの
/// カタログで配信し、subscriber は両方の track を購読する。2 つの入力は同じ時間原点
/// (先頭 sample の PTS = 0) を持つ。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_locmaf_av_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("locmaf-av");
    let dir = WorkDir::new("locmaf-av");
    let video_path = dir.path().join("input-video.mp4");
    let audio_path = dir.path().join("input-audio.mp4");
    let mp4_path = dir.path().join("subscriber-locmaf-av.mp4");
    write_locmaf_cmaf(&video_path);
    write_locmaf_audio_cmaf(&audio_path, 100);

    // 映像と音声の先頭 sample の PTS の差が 1 秒未満であること (A/V 同期の前提)
    let video_pts_us = first_sample_pts_us(&video_path);
    let audio_pts_us = first_sample_pts_us(&audio_path);
    let difference_us = video_pts_us.abs_diff(audio_pts_us);
    assert!(
        difference_us < 1_000_000,
        "映像と音声の先頭 sample の PTS の差が 1 秒未満であること: video={video_pts_us}us, audio={audio_pts_us}us"
    );

    // 1. publisher を起動して映像 / 音声 / catalog の PUBLISH を完了させる
    let mut publisher = start_locmaf_av_publisher(
        &url,
        &transport,
        &namespace,
        Some(&video_path),
        Some(&audio_path),
    );

    // 2. subscriber を起動し、映像と音声の両方の最初のフレームが届くまで待つ
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Both,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some((64, 48)),
        "LOCMAF の映像の CMAF Header の解像度でデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "LOCMAF の音声の CMAF Header の音声設定でデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_timestamp_kind,
        Some(TimestampKind::MediaTime),
        "LOCMAF の音声は sample の DTS 由来の時刻で届くこと"
    );

    // 3. 映像と音声を受け取り続ける
    let mut video_frames: u64 = 1;
    let mut audio_frames: u64 = 1;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        // フレームの受信はブロッキングなので、他のタスクを止めないようにする
        if let Ok(_frame) = tokio::task::block_in_place(|| {
            subscriber.frames.recv_timeout(Duration::from_millis(200))
        }) {
            video_frames += 1;
            last_received = Instant::now();
            subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
        }
        if let Ok(_frame) = tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(200))
        }) {
            audio_frames += 1;
            last_received = Instant::now();
        }
    }
    assert!(
        video_frames >= MIN_FRAMES,
        "LOCMAF の映像フレームを継続して受信できること: received={video_frames}"
    );
    assert!(
        audio_frames >= MIN_AUDIO_FRAMES,
        "LOCMAF の音声フレームを継続して受信できること: received={audio_frames}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで映像と音声が届くこと: 最後の受信から {:?} (video={video_frames}, audio={audio_frames}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );

    // 4. どちらも graceful shutdown で正常終了させてから録画を読む
    // (録画は書き込み中のため、停止するまでファイルの末尾は確定しない)
    subscriber.stop().await;
    publisher.stop().await;

    // 5. 映像と音声が MP4 に保存されている
    //
    // 平文の LOCMAF は 0478 と同じ非 fragmented MP4 に書くため、box 単位の読み戻しでは
    // なく、ファイルが作られて sample が書かれたことを確かめる (fragmented の読み戻しは
    // 保護された track のテストで行う)
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "LOCMAF の映像と音声が MP4 に保存されていること: {mp4_size} バイト"
    );
}

/// relay を介した cmaf packaging の映像 + 音声の往復を検証する
///
/// publisher は `--packaging cmaf` で 1 sample = 1 Object の CMAF chunk
/// (`prft` + `moof` + `mdat`) を配信し、subscriber は catalog の `cmaf` track を購読して
/// Object を分割・検証し、prft の対応で sample の時刻を壁時計へ換算してデコードと
/// `--mp4` 録画まで行う。音声は subgroup 配送で届く。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_cmaf_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("cmaf");
    let dir = WorkDir::new("cmaf");
    let mp4_path = dir.path().join("subscriber-cmaf.mp4");

    // 1. publisher を起動して cmaf packaging の PUBLISH を完了させる
    let mut publisher = start_cmaf_publisher(&url, &transport, &namespace);

    // 2. subscriber を起動し、catalog から cmaf の映像と音声の track を選んで購読させる
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Both,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some(VIDEO_SIZE),
        "cmaf の映像の sample entry の解像度でデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "cmaf の音声をデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_timestamp_kind,
        Some(TimestampKind::WallClock),
        "live capture の cmaf の音声は prft の対応で換算した壁時計の時刻で届くこと"
    );
    // 最初のフレームに prft の壁時計の時刻が載っていることだけを確かめる。端末間遅延の上限は
    // 定常状態の分布で判定する (下の 3. のコメントを参照)
    let first_video_latency_us = subscriber
        .first_video_latency_us
        .expect("live capture の cmaf の映像に prft の壁時計の時刻が載っていること");
    assert!(
        first_video_latency_us >= 0,
        "cmaf の映像に prft の壁時計の時刻が載っていること: {first_video_latency_us}"
    );
    let first_audio_latency_us = subscriber
        .first_audio_latency_us
        .expect("live capture の cmaf の音声に prft の壁時計の時刻が載っていること");
    assert!(
        first_audio_latency_us >= 0,
        "cmaf の音声に prft の壁時計の時刻が載っていること: {first_audio_latency_us}"
    );

    // 3. 映像と音声を受け取り続ける
    //
    // 受信の開始から一定時間は、カタログの確定待ちと購読境界の確立が遅延に含まれる。
    // cmaf の publisher は初期化に必要な sample が揃うまでメディアを保持するため
    // (issue の設計)、最初のフレームの遅延は定常状態より大きくなる。端末間遅延の上限は
    // 定常状態の分布 (p95) で判定し、受信数は溜まったフレームを取りこぼさず数える。
    let receive_start = Instant::now();
    let mut video_frames: u64 = 1;
    let mut audio_frames: u64 = 1;
    let mut video_latencies_us: Vec<(Duration, i64)> = Vec::new();
    let mut audio_latencies_us: Vec<(Duration, i64)> = Vec::new();
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        // フレームの受信はブロッキングなので、他のタスクを止めないようにする
        if let Ok(frame) = tokio::task::block_in_place(|| {
            subscriber.frames.recv_timeout(Duration::from_millis(200))
        }) {
            video_frames += 1;
            last_received = Instant::now();
            if let Some(latency_us) = video_latency_us(&frame) {
                video_latencies_us.push((receive_start.elapsed(), latency_us));
            }
            subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            // 1 回のループで 1 フレームだけ取り出すと、映像 (30 fps) より速い音声
            // (20 ms 間隔) がチャネルに溜まり、受信数が実際より少なくなる
            for frame in subscriber.frames.try_iter() {
                video_frames += 1;
                last_received = Instant::now();
                if let Some(latency_us) = video_latency_us(&frame) {
                    video_latencies_us.push((receive_start.elapsed(), latency_us));
                }
                subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            }
        }
        if let Ok(frame) = tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(200))
        }) {
            audio_frames += 1;
            last_received = Instant::now();
            if let Some(latency_us) = audio_latency_us(&frame) {
                audio_latencies_us.push((receive_start.elapsed(), latency_us));
            }
            for frame in subscriber.audio_frames.try_iter() {
                audio_frames += 1;
                last_received = Instant::now();
                if let Some(latency_us) = audio_latency_us(&frame) {
                    audio_latencies_us.push((receive_start.elapsed(), latency_us));
                }
            }
        }
    }
    // カタログの確定待ちと購読境界の確立を除いた定常状態の遅延で判定する
    let steady_state = |latencies: &[(Duration, i64)]| -> Vec<i64> {
        latencies
            .iter()
            .filter(|(elapsed, _)| *elapsed >= CMAF_LATENCY_SETTLE)
            .map(|(_, latency_us)| *latency_us)
            .collect()
    };
    assert_latency_within_limit("cmaf の映像 (定常状態)", &steady_state(&video_latencies_us));
    assert_latency_within_limit("cmaf の音声 (定常状態)", &steady_state(&audio_latencies_us));
    assert!(
        video_frames >= MIN_FRAMES,
        "cmaf の映像フレームを継続して受信できること: received={video_frames}"
    );
    assert!(
        audio_frames >= MIN_AUDIO_FRAMES,
        "cmaf の音声フレームを継続して受信できること: received={audio_frames}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで映像と音声が届くこと: 最後の受信から {:?} (video={video_frames}, audio={audio_frames}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );

    // 4. どちらも graceful shutdown で正常終了させてから録画を読む
    // (録画は書き込み中のため、停止するまでファイルの末尾は確定しない)
    subscriber.stop().await;
    publisher.stop().await;

    // 5. 映像と音声が MP4 に保存されている
    //
    // 平文の cmaf は非 fragmented MP4 に書くため、ファイルが作られて sample が書かれた
    // ことを確かめる
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "cmaf の映像と音声が MP4 に保存されていること: {mp4_size} バイト"
    );
}

/// relay を介した cmaf packaging の SAP Type timeline 付き配信の往復を検証する
///
/// publisher は `--packaging cmaf --sap-timeline` で映像・音声と SAP Type timeline track を
/// 配信する。catalog に timeline track が `packaging=eventtimeline`、
/// `eventType=org.ietf.moq.cmsf.sap`、`depends=[video]`、`isLive=true` で載り、subscriber が
/// timeline track を含む catalog で映像・音声をデコードして MP4 に保存できることを確かめる。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_cmaf_sap_timeline_roundtrip() {
    use shiguredo_moqt::msf::{CMSF_SAP_TYPE_EVENT_TYPE, MsfDependency, MsfPackaging};

    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("cmaf-sap-timeline");
    let dir = WorkDir::new("cmaf-sap-timeline");
    let mp4_path = dir.path().join("subscriber-cmaf-sap-timeline.mp4");

    // 1. publisher を起動して、SAP Type timeline track を含む cmaf の PUBLISH を完了させる
    let mut publisher = start_cmaf_sap_timeline_publisher(&url, &transport, &namespace);

    // 2. subscriber を起動し、catalog から cmaf の映像と音声を選んで購読させる。
    //    映像 track に対応する SAP Type timeline track も自動で購読される
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Both,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some(VIDEO_SIZE),
        "cmaf の映像の sample entry の解像度でデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "cmaf の音声をデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_timestamp_kind,
        Some(TimestampKind::WallClock),
        "live capture の cmaf の音声は prft の対応で換算した壁時計の時刻で届くこと"
    );

    // 3. catalog に SAP Type timeline track が載っていることを確かめる
    let catalog = fetch_catalog(&url, &transport, &namespace).await;
    let timeline = catalog
        .tracks
        .iter()
        .find(|track| track.name == "sap-timeline")
        .expect("catalog に SAP Type timeline track が含まれること");
    assert_eq!(
        timeline.packaging,
        MsfPackaging::EventTimeline,
        "SAP Type timeline の packaging が eventtimeline であること"
    );
    assert_eq!(
        timeline.event_type.as_deref(),
        Some(CMSF_SAP_TYPE_EVENT_TYPE),
        "eventType が SAP Type timeline であること"
    );
    assert_eq!(
        timeline.depends,
        vec![MsfDependency::TrackName("video".to_string())],
        "depends が映像 track 名であること"
    );
    assert!(timeline.is_live, "SAP Type timeline が live であること");
    assert!(
        catalog.tracks.iter().any(|track| track.name == "video"),
        "catalog に映像 track が含まれること"
    );
    assert!(
        catalog.tracks.iter().any(|track| track.name == "audio"),
        "catalog に音声 track が含まれること"
    );
    assert_eq!(
        catalog.tracks.len(),
        3,
        "catalog に映像・音声・SAP Type timeline の 3 track が載ること"
    );

    // 4. 映像と音声を受け取り続ける
    let mut video_frames: u64 = 1;
    let mut audio_frames: u64 = 1;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        if tokio::task::block_in_place(|| {
            subscriber.frames.recv_timeout(Duration::from_millis(200))
        })
        .is_ok()
        {
            video_frames += 1;
            last_received = Instant::now();
            subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            for _ in subscriber.frames.try_iter() {
                video_frames += 1;
                last_received = Instant::now();
                subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            }
        }
        if tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(200))
        })
        .is_ok()
        {
            audio_frames += 1;
            last_received = Instant::now();
            for _ in subscriber.audio_frames.try_iter() {
                audio_frames += 1;
                last_received = Instant::now();
            }
        }
    }
    assert!(
        video_frames >= MIN_FRAMES,
        "cmaf の映像フレームを継続して受信できること: received={video_frames}"
    );
    assert!(
        audio_frames >= MIN_AUDIO_FRAMES,
        "cmaf の音声フレームを継続して受信できること: received={audio_frames}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで映像と音声が届くこと: 最後の受信から {:?} (video={video_frames}, audio={audio_frames}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );

    // 5. どちらも graceful shutdown で正常終了させてから録画を読む
    subscriber.stop().await;
    publisher.stop().await;
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "SAP Type timeline 付き cmaf の映像と音声が MP4 に保存されていること: {mp4_size} バイト"
    );
}

/// relay を介した cmaf packaging の ClearKey 暗号化配信の往復を検証する
///
/// publisher は `--packaging cmaf --clear-key` で、映像を subsample 暗号化・音声を
/// full-sample 暗号化した cmaf Object を配信する。subscriber は catalog の保護された cmaf
/// track を `--clear-key` で復号し、映像と音声をデコードできることを確かめる。
///
/// 保護された cmaf は fragmented MP4 に録画され、sample entry (`Encv` / `Enca`)、PSSH、
/// sample の暗号化情報を保持する。`--mp4` の出力を読み戻して確かめる。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_cmaf_clearkey_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("cmaf-clearkey");
    let dir = WorkDir::new("cmaf-clearkey");
    let mp4_path = dir.path().join("subscriber-cmaf-clearkey.mp4");
    let clear_key = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";

    // 1. publisher を起動して、暗号化した cmaf の PUBLISH を完了させる
    let mut publisher = start_cmaf_clearkey_publisher(&url, &transport, &namespace, clear_key);

    // 2. subscriber を起動し、catalog の保護された cmaf track を鍵で復号させる
    let subscriber = start_subscriber_inner(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Both,
        Some(clear_key),
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_frame_size,
        Some(VIDEO_SIZE),
        "復号した cmaf の映像を catalog の解像度でデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "復号した cmaf の音声をデコードできること"
    );
    assert_eq!(
        subscriber.first_audio_timestamp_kind,
        Some(TimestampKind::WallClock),
        "live capture の cmaf の音声は prft の対応で換算した壁時計の時刻で届くこと"
    );

    // 3. 復号した映像と音声を受け取り続ける
    let mut video_frames: u64 = 1;
    let mut audio_frames: u64 = 1;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        if tokio::task::block_in_place(|| {
            subscriber.frames.recv_timeout(Duration::from_millis(200))
        })
        .is_ok()
        {
            video_frames += 1;
            last_received = Instant::now();
            subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            for _ in subscriber.frames.try_iter() {
                video_frames += 1;
                last_received = Instant::now();
                subscriber.backlog.fetch_sub(1, Ordering::Relaxed);
            }
        }
        if tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(200))
        })
        .is_ok()
        {
            audio_frames += 1;
            last_received = Instant::now();
            for _ in subscriber.audio_frames.try_iter() {
                audio_frames += 1;
                last_received = Instant::now();
            }
        }
    }
    assert!(
        video_frames >= MIN_FRAMES,
        "復号した cmaf の映像フレームを継続して受信できること: received={video_frames}"
    );
    assert!(
        audio_frames >= MIN_AUDIO_FRAMES,
        "復号した cmaf の音声フレームを継続して受信できること: received={audio_frames}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで映像と音声が届くこと: 最後の受信から {:?} (video={video_frames}, audio={audio_frames}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );

    // 4. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;

    // 5. 保護された cmaf が fragmented MP4 に録画されている
    //
    // 映像と音声の両方が録画され、sample entry は `Encv` / `Enca`、init segment には
    // ClearKey の PSSH、各 sample には暗号化情報が残る
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("録画した fragmented MP4 のファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "保護された cmaf が fragmented MP4 に録画されていること: {mp4_size} バイト"
    );
    let recorded = read_recorded_fmp4(&mp4_path);
    assert!(
        recorded.tracks.contains(&shiguredo_mp4::TrackKind::Video),
        "録画した fragmented MP4 に cmaf の映像 track があること: {:?}",
        recorded.tracks
    );
    assert!(
        recorded.tracks.contains(&shiguredo_mp4::TrackKind::Audio),
        "録画した fragmented MP4 に cmaf の音声 track があること: {:?}",
        recorded.tracks
    );
    assert_eq!(
        recorded.pssh_boxes.len(),
        1,
        "録画した fragmented MP4 に ClearKey の PSSH が 1 つあること: {:?}",
        recorded.pssh_boxes
    );
    let pssh = &recorded.pssh_boxes[0];
    assert_eq!(
        pssh.system_id, CMSF_COMMON_SYSTEM_ID,
        "PSSH の systemID が Common SystemID であること"
    );
    let (kid, _) = parse_clear_key(clear_key);
    assert_eq!(
        pssh.kids,
        vec![kid],
        "PSSH の KID リストが tenc.default_kid であること"
    );
    assert!(
        !recorded.samples.is_empty(),
        "録画した fragmented MP4 に cmaf の sample があること"
    );
    assert!(
        recorded
            .samples
            .iter()
            .all(|sample| sample.encryption_info.is_some()),
        "録画した cmaf の sample が暗号化情報を持つこと"
    );
    for kind in [
        shiguredo_mp4::TrackKind::Video,
        shiguredo_mp4::TrackKind::Audio,
    ] {
        let sample = recorded
            .samples
            .iter()
            .find(|sample| sample.kind == kind)
            .expect("録画した cmaf の映像と音声の sample があること");
        let entry = sample
            .sample_entry
            .as_ref()
            .expect("録画した cmaf の sample が sample entry を持つこと");
        match kind {
            shiguredo_mp4::TrackKind::Video => assert!(
                matches!(entry, shiguredo_mp4::boxes::SampleEntry::Encv(_)),
                "録画した cmaf 映像の sample entry が Encv であること: {entry:?}"
            ),
            shiguredo_mp4::TrackKind::Audio => assert!(
                matches!(entry, shiguredo_mp4::boxes::SampleEntry::Enca(_)),
                "録画した cmaf 音声の sample entry が Enca であること: {entry:?}"
            ),
            other => panic!("録画した cmaf に映像と音声以外の track はないこと: {other:?}"),
        }
    }
}

/// relay を介した保護された LOCMAF packaging の映像の往復を検証する
///
/// publisher は `--input-cmaf` で保護された fMP4 の映像トラックを LOCMAF packaging として
/// 配信し、subscriber は catalog の `locmaf` track を購読して CENC のメタデータを保持したまま
/// fragmented MP4 に録画する。保護された track は復号しないため、再生フレームではなく
/// 録画した MP4 の `senc` / `tenc` / `pssh` を検証する。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_protected_locmaf_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("locmaf-cenc");
    let dir = WorkDir::new("locmaf-cenc");
    let cmaf_path = dir.path().join("input.mp4");
    let mp4_path = dir.path().join("subscriber-locmaf-cenc.mp4");
    let fixture = write_protected_locmaf_cmaf(&cmaf_path, ProtectedCmafPssh::Widevine);

    // 1. publisher を起動して、保護された LOCMAF packaging の PUBLISH を完了させる
    let mut publisher = start_locmaf_publisher(&url, &transport, &namespace, &cmaf_path);

    // 2. subscriber を起動し、保護された track の購読と録画の開始を待つ
    let subscriber = start_protected_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Video,
    )
    .await;
    assert!(
        subscriber.frames.try_iter().next().is_none(),
        "保護された track のフレームは送出されないこと"
    );

    // 3. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;

    // 4. 録画した MP4 を読み戻し、CENC のメタデータを検証する
    let recorded = read_recorded_fmp4(&mp4_path);
    assert_eq!(
        recorded.tracks,
        vec![shiguredo_mp4::TrackKind::Video],
        "保護された映像だけを fragmented MP4 に録画すること"
    );
    assert_eq!(
        recorded.pssh_boxes,
        fixture.pssh.iter().cloned().collect::<Vec<_>>(),
        "CMAF Header の pssh を init segment に引き継ぐこと"
    );
    assert!(
        !recorded.samples.is_empty(),
        "保護された sample を録画すること"
    );
    for sample in &recorded.samples {
        assert_eq!(
            sample.kind,
            shiguredo_mp4::TrackKind::Video,
            "保護された映像トラックの sample を録画すること"
        );
        let encryption_info = sample.encryption_info.as_ref().unwrap_or_else(|| {
            panic!(
                "保護された sample は暗号化情報を持つこと: {:?}",
                sample.data
            )
        });
        assert_eq!(
            encryption_info.iv.len(),
            8,
            "tenc の per-sample IV サイズと同じ IV を持つこと"
        );
        assert!(
            fixture.ivs.contains(&encryption_info.iv),
            "入力の chunk の IV と同じ IV を持つこと: {:?}",
            encryption_info.iv
        );
    }
    let entry = recorded.samples[0]
        .sample_entry
        .as_ref()
        .expect("最初の sample は CMAF Header の sample entry を持つこと");
    let shiguredo_mp4::boxes::SampleEntry::Encv(encv_box) = entry else {
        panic!("保護された映像の sample entry は encv であること: {entry:?}");
    };
    let tenc = encv_box
        .sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .expect("tenc を持つこと");
    assert_eq!(tenc.default_is_protected, 1, "保護された track であること");
    assert_eq!(
        tenc.default_per_sample_iv_size, 8,
        "入力の tenc の per-sample IV サイズを引き継ぐこと"
    );
    assert_eq!(tenc.default_kid, fixture.kid, "入力の KID を引き継ぐこと");
}

/// relay を介した保護された LOCMAF packaging の音声の往復を検証する
///
/// publisher は `--input-cmaf-audio` で保護された fMP4 の音声トラックを LOCMAF packaging と
/// して配信し、subscriber は catalog の `locmaf` の音声 track を購読して CENC のメタデータを
/// 保持したまま fragmented MP4 に録画する。保護された track は復号しないため、再生フレーム
/// ではなく録画した MP4 の `senc` / `tenc` / `pssh` を検証する。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_protected_locmaf_audio_roundtrip() {
    use base64ct::{Base64, Encoding};
    use shiguredo_moqt::msf::{CmsfDrmUrl, CmsfScheme};
    use shiguredo_mp4::Decode;
    use shiguredo_mp4::boxes::PsshBox;

    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("locmaf-cenc-audio");
    let dir = WorkDir::new("locmaf-cenc-audio");
    let cmaf_path = dir.path().join("input-audio.mp4");
    let mp4_path = dir.path().join("subscriber-locmaf-cenc-audio.mp4");
    let fixture = write_protected_locmaf_audio_cmaf(&cmaf_path);

    // 1. publisher を起動して、保護された LOCMAF 音声の PUBLISH を完了させる
    let mut publisher = start_locmaf_protected_audio_publisher(
        &url,
        &transport,
        &namespace,
        &cmaf_path,
        &["--drm-la-url", CMSF_TEST_LA_URL],
    );

    // 2. subscriber を起動し、保護された音声 track の購読と録画の開始を待つ
    let subscriber = start_protected_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Audio,
    )
    .await;
    assert!(
        subscriber.audio_frames.try_iter().next().is_none(),
        "保護された音声のフレームは送出されないこと"
    );

    // 3. catalog track を購読して contentProtections を確かめる
    let catalog = fetch_catalog(&url, &transport, &namespace).await;
    assert_eq!(
        catalog.content_protections.len(),
        1,
        "保護された音声の system ごとに 1 つの entry を持つこと"
    );
    let entry = &catalog.content_protections[0];
    assert_eq!(
        entry.ref_id, "cp-audio-0",
        "音声の refID が映像と衝突しない prefix であること"
    );
    assert_eq!(
        entry.drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
        "systemID が入力の DRM システムであること"
    );
    assert_eq!(
        entry.default_kids,
        vec![cmsf_uuid_string(&fixture.kid)],
        "defaultKID が tenc の KID であること"
    );
    assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
    assert_eq!(
        entry.drm_system.la_url,
        Some(CmsfDrmUrl {
            url: CMSF_TEST_LA_URL.to_string(),
            kind: None,
        }),
        "--drm-la-url が音声の laURL に載ること"
    );
    let pssh_base64 = entry
        .drm_system
        .pssh
        .as_deref()
        .expect("カタログの entry が pssh を持つこと");
    let pssh_bytes = Base64::decode_vec(pssh_base64).expect("カタログの pssh が Base64 であること");
    let (catalog_pssh, _) =
        PsshBox::decode(&pssh_bytes).expect("カタログの pssh を PSSH box に戻せること");
    assert_eq!(
        Some(catalog_pssh),
        fixture.pssh.first().cloned(),
        "入力の pssh を再エンコードした値であること"
    );
    assert_eq!(catalog.tracks.len(), 1, "音声 track だけを持つこと");
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids.as_deref(),
        Some(&["cp-audio-0".to_string()][..]),
        "音声 track が entry の refID を参照すること"
    );

    // 4. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;

    // 5. 録画した MP4 の CENC の既定値と sample の暗号化情報を入力と比べる
    let recorded = read_recorded_fmp4(&mp4_path);
    assert_eq!(
        recorded.tracks,
        vec![shiguredo_mp4::TrackKind::Audio],
        "保護された音声だけを fragmented MP4 に録画すること"
    );
    assert_eq!(
        recorded.pssh_boxes, fixture.pssh,
        "CMAF Header の pssh を init segment に引き継ぐこと"
    );
    assert!(
        !recorded.samples.is_empty(),
        "保護された sample を録画すること"
    );
    for sample in &recorded.samples {
        assert_eq!(
            sample.kind,
            shiguredo_mp4::TrackKind::Audio,
            "保護された音声トラックの sample を録画すること"
        );
        let encryption_info = sample.encryption_info.as_ref().unwrap_or_else(|| {
            panic!(
                "保護された sample は暗号化情報を持つこと: {:?}",
                sample.data
            )
        });
        assert_eq!(
            encryption_info.iv.len(),
            usize::from(fixture.per_sample_iv_size),
            "tenc の per-sample IV サイズと同じ IV を持つこと"
        );
        assert!(
            fixture.samples.iter().any(|expected| {
                expected.iv == encryption_info.iv
                    && expected.subsamples == encryption_info.subsamples
                    && expected.kid == encryption_info.kid
                    && expected.constant_iv == encryption_info.constant_iv
            }),
            "入力の sample の暗号化情報と同じであること: {encryption_info:?}"
        );
    }
    let entry = recorded.samples[0]
        .sample_entry
        .as_ref()
        .expect("最初の sample は CMAF Header の sample entry を持つこと");
    let shiguredo_mp4::boxes::SampleEntry::Enca(enca_box) = entry else {
        panic!("保護された音声の sample entry は enca であること: {entry:?}");
    };
    let schm_box = enca_box
        .sinf_box
        .schm_box
        .as_ref()
        .expect("録画した sample entry が schm を持つこと");
    assert_eq!(
        schm_box.scheme_type, fixture.scheme_type,
        "入力の schm.scheme_type を引き継ぐこと"
    );
    let tenc = enca_box
        .sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .expect("tenc を持つこと");
    assert_eq!(tenc.default_is_protected, 1, "保護された track であること");
    assert_eq!(
        tenc.default_per_sample_iv_size, fixture.per_sample_iv_size,
        "入力の tenc の per-sample IV サイズを引き継ぐこと"
    );
    assert_eq!(tenc.default_kid, fixture.kid, "入力の KID を引き継ぐこと");
}

/// CMSF の DRM の E2E ケース
struct CmsfDrmCase {
    /// テスト名と一時ディレクトリに使う名前
    name: &'static str,
    /// 入力の CMAF Header に置く pssh
    pssh: ProtectedCmafPssh,
    /// publisher に渡す DRM オプション
    drm_args: &'static [&'static str],
    /// カタログに載る systemID
    system_id: &'static str,
}

/// 録画した MP4 の保護された映像 track が入力の CENC の既定値と一致することを確かめる
///
/// draft-einarsson-moq-locmaf-02 §13.1: `tenc` と `schm` は CMAF Header に置き、受信側は
/// 録画した init segment にもそのまま引き継ぐ。
fn assert_recorded_cenc_defaults(fixture: &ProtectedCmafFixture, recorded: &RecordedFmp4) {
    let entry = recorded
        .samples
        .first()
        .and_then(|sample| sample.sample_entry.as_ref())
        .expect("録画した sample が sample entry を持つこと");
    let shiguredo_mp4::boxes::SampleEntry::Encv(encv_box) = entry else {
        panic!("保護された映像の sample entry は encv であること: {entry:?}");
    };
    let schm_box = encv_box
        .sinf_box
        .schm_box
        .as_ref()
        .expect("録画した sample entry が schm を持つこと");
    assert_eq!(
        schm_box.scheme_type, fixture.scheme_type,
        "入力の schm.scheme_type を引き継ぐこと"
    );
    assert_eq!(
        schm_box.scheme_version, 0x0001_0000,
        "入力の schm.scheme_version を引き継ぐこと"
    );
    let tenc = encv_box
        .sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .expect("録画した sample entry が tenc を持つこと");
    assert_eq!(tenc.default_is_protected, 1, "保護された track であること");
    assert_eq!(
        tenc.default_per_sample_iv_size, 8,
        "入力の tenc の per-sample IV サイズを引き継ぐこと"
    );
    assert_eq!(tenc.default_kid, fixture.kid, "入力の KID を引き継ぐこと");
    for sample in &recorded.samples {
        let encryption_info = sample
            .encryption_info
            .as_ref()
            .expect("保護された sample は暗号化情報を持つこと");
        assert!(
            fixture.ivs.contains(&encryption_info.iv),
            "入力の chunk の IV と同じ IV を持つこと: {:?}",
            encryption_info.iv
        );
    }
}

/// CMSF の DRM の往復を検証する
///
/// publisher は `--input-cmaf` の保護された映像 track を LOCMAF packaging で配信する。
/// catalog track を購読して `contentProtections` と track の `contentProtectionRefIDs` を、
/// 録画した MP4 の `schm` / `tenc` を入力と比べる。ClearKey の pssh を省略したケースでは、
/// カタログの `pssh` が `tenc.default_kid` から合成した version 1 の PSSH box であることを
/// 確かめる。
async fn run_cmsf_drm_roundtrip(case: CmsfDrmCase) {
    use base64ct::{Base64, Encoding};
    use shiguredo_moqt::msf::{CmsfDrmUrl, CmsfScheme};
    use shiguredo_mp4::Decode;
    use shiguredo_mp4::boxes::PsshBox;

    init_tracing();
    let base_url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace(case.name);
    let dir = WorkDir::new(case.name);
    let cmaf_path = dir.path().join("input.mp4");
    let mp4_path = dir.path().join("subscriber.mp4");
    let fixture = write_protected_locmaf_cmaf(&cmaf_path, case.pssh);

    // 1. publisher を起動して保護された LOCMAF packaging の PUBLISH を完了させる
    let mut publisher =
        start_locmaf_drm_publisher(&base_url, &transport, &namespace, &cmaf_path, case.drm_args);

    // 2. subscriber を起動し、保護された track の購読と録画の開始を待つ
    let subscriber = start_protected_subscriber(
        &base_url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Video,
    )
    .await;
    assert!(
        subscriber.frames.try_iter().next().is_none(),
        "保護された track のフレームは送出されないこと"
    );

    // 3. catalog track を購読して contentProtections を確かめる
    let catalog = fetch_catalog(&base_url, &transport, &namespace).await;
    assert_eq!(
        catalog.content_protections.len(),
        1,
        "保護された track の system ごとに 1 つの entry を持つこと"
    );
    let entry = &catalog.content_protections[0];
    assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
    assert_eq!(
        entry.drm_system.system_id, case.system_id,
        "systemID が入力の DRM システムであること"
    );
    assert_eq!(
        entry.default_kids,
        vec![cmsf_uuid_string(&fixture.kid)],
        "defaultKID が tenc の KID であること"
    );
    assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
    assert_eq!(
        entry.drm_system.la_url,
        Some(CmsfDrmUrl {
            url: CMSF_TEST_LA_URL.to_string(),
            kind: None,
        }),
        "--drm-la-url が laURL に載ること"
    );
    let pssh_base64 = entry
        .drm_system
        .pssh
        .as_deref()
        .expect("カタログの entry が pssh を持つこと");
    let pssh_bytes = Base64::decode_vec(pssh_base64).expect("カタログの pssh が Base64 であること");
    let (catalog_pssh, _) =
        PsshBox::decode(&pssh_bytes).expect("カタログの pssh を PSSH box に戻せること");
    match case.pssh {
        ProtectedCmafPssh::None => {
            // 入力の pssh を省略したため、tenc.default_kid から合成した box である
            assert_eq!(
                catalog_pssh.version, 1,
                "ClearKey の pssh が version 1 であること"
            );
            assert_eq!(
                catalog_pssh.system_id, CMSF_COMMON_SYSTEM_ID,
                "PSSH の systemID が Common SystemID であること"
            );
            assert_eq!(
                catalog_pssh.kids,
                vec![fixture.kid],
                "KID リストが tenc.default_kid であること"
            );
            assert!(
                catalog_pssh.data.is_empty(),
                "system ID と KID リストだけを持つこと"
            );
        }
        ProtectedCmafPssh::ClearKey | ProtectedCmafPssh::Widevine => {
            assert_eq!(
                Some(catalog_pssh),
                fixture.pssh,
                "入力の pssh を再エンコードした値であること"
            );
        }
        ProtectedCmafPssh::FairPlay => {
            panic!("FairPlay は --drm-cert-url の往復で検証すること");
        }
    }
    assert_eq!(catalog.tracks.len(), 1, "映像 track だけを持つこと");
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "track が entry の refID を参照すること"
    );

    // 4. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;

    // 5. 録画した MP4 の CENC の既定値を入力と比べる
    let recorded = read_recorded_fmp4(&mp4_path);
    assert_eq!(
        recorded.tracks,
        vec![shiguredo_mp4::TrackKind::Video],
        "保護された映像だけを fragmented MP4 に録画すること"
    );
    assert_eq!(
        recorded.pssh_boxes,
        fixture.pssh.iter().cloned().collect::<Vec<_>>(),
        "CMAF Header の pssh を init segment に引き継ぐこと"
    );
    assert!(
        !recorded.samples.is_empty(),
        "保護された sample を録画すること"
    );
    assert_recorded_cenc_defaults(&fixture, &recorded);
}

/// ClearKey の pssh を持つ入力と `--drm-la-url` の往復を検証する
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_clearkey_with_pssh_roundtrip() {
    run_cmsf_drm_roundtrip(CmsfDrmCase {
        name: "cmsf-clearkey-pssh",
        pssh: ProtectedCmafPssh::ClearKey,
        drm_args: &["--drm-la-url", CMSF_TEST_LA_URL],
        system_id: CMSF_CLEARKEY_SYSTEM_ID,
    })
    .await;
}

/// ClearKey の pssh を持たない入力と `--drm-system clearkey` の往復を検証する
///
/// カタログの `pssh` は `tenc.default_kid` から合成した version 1 の PSSH box になる。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_clearkey_without_pssh_roundtrip() {
    run_cmsf_drm_roundtrip(CmsfDrmCase {
        name: "cmsf-clearkey-no-pssh",
        pssh: ProtectedCmafPssh::None,
        drm_args: &["--drm-system", "clearkey", "--drm-la-url", CMSF_TEST_LA_URL],
        system_id: CMSF_CLEARKEY_SYSTEM_ID,
    })
    .await;
}

/// Widevine の pssh を持つ入力と `--drm-la-url` の往復を検証する
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_widevine_roundtrip() {
    run_cmsf_drm_roundtrip(CmsfDrmCase {
        name: "cmsf-widevine",
        pssh: ProtectedCmafPssh::Widevine,
        drm_args: &["--drm-la-url", CMSF_TEST_LA_URL],
        system_id: "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
    })
    .await;
}

/// FairPlay の certURL の E2E ケース
struct CmsfFairPlayCase {
    /// テスト名と一時ディレクトリに使う名前
    name: &'static str,
    /// 入力の CMAF Header に置く pssh
    pssh: ProtectedCmafPssh,
}

/// CMSF の FairPlay の往復を検証する
///
/// publisher は `--input-cmaf` の保護された映像 track を LOCMAF packaging で配信し、
/// `--drm-cert-url` を FairPlay の entry の `certURL` に載せる。catalog track を購読して
/// FairPlay の `systemID` と `certURL` を確かめ、moq-sub で購読・録画できることも確かめる。
/// 入力に FairPlay の pssh が無い場合は `pssh` を持たない entry になる。証明書の取得と復号は
/// 行わない。
async fn run_cmsf_fairplay_roundtrip(case: CmsfFairPlayCase) {
    use base64ct::{Base64, Encoding};
    use shiguredo_moqt::msf::{CmsfDrmUrl, CmsfScheme};
    use shiguredo_mp4::Decode;
    use shiguredo_mp4::boxes::PsshBox;

    init_tracing();
    let base_url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace(case.name);
    let dir = WorkDir::new(case.name);
    let cmaf_path = dir.path().join("input.mp4");
    let mp4_path = dir.path().join("subscriber.mp4");
    let fixture = write_protected_locmaf_cmaf(&cmaf_path, case.pssh);

    // 1. publisher を起動して保護された LOCMAF packaging の PUBLISH を完了させる
    let mut publisher = start_locmaf_drm_publisher(
        &base_url,
        &transport,
        &namespace,
        &cmaf_path,
        &["--drm-cert-url", CMSF_TEST_CERT_URL],
    );

    // 2. subscriber を起動し、保護された track の購読と録画の開始を待つ
    let subscriber = start_protected_subscriber(
        &base_url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Video,
    )
    .await;
    assert!(
        subscriber.frames.try_iter().next().is_none(),
        "保護された track のフレームは送出されないこと"
    );

    // 3. catalog track を購読して FairPlay の entry を確かめる
    let catalog = fetch_catalog(&base_url, &transport, &namespace).await;
    assert_eq!(
        catalog.content_protections.len(),
        1,
        "FairPlay の entry を 1 つだけ持つこと"
    );
    let entry = &catalog.content_protections[0];
    assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
    assert_eq!(
        entry.drm_system.system_id,
        cmsf_uuid_string(&CMSF_FAIRPLAY_SYSTEM_ID),
        "systemID が FairPlay の値であること"
    );
    assert_eq!(
        entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: CMSF_TEST_CERT_URL.to_string(),
            kind: None,
        }),
        "certURL が url だけを持つこと"
    );
    assert!(
        entry.drm_system.la_url.is_none(),
        "FairPlay の entry に laURL を載せないこと"
    );
    assert_eq!(
        entry.default_kids,
        vec![cmsf_uuid_string(&fixture.kid)],
        "defaultKID が tenc の KID であること"
    );
    assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
    match case.pssh {
        ProtectedCmafPssh::FairPlay => {
            let pssh_base64 = entry
                .drm_system
                .pssh
                .as_deref()
                .expect("カタログの entry が pssh を持つこと");
            let pssh_bytes =
                Base64::decode_vec(pssh_base64).expect("カタログの pssh が Base64 であること");
            let (catalog_pssh, _) =
                PsshBox::decode(&pssh_bytes).expect("カタログの pssh を PSSH box に戻せること");
            assert_eq!(
                Some(catalog_pssh),
                fixture.pssh,
                "入力の FairPlay の pssh を再エンコードした値であること"
            );
        }
        ProtectedCmafPssh::None => {
            assert!(
                entry.drm_system.pssh.is_none(),
                "pssh を持たない FairPlay の entry であること"
            );
        }
        ProtectedCmafPssh::ClearKey | ProtectedCmafPssh::Widevine => {
            panic!("FairPlay のケースだけを検証すること");
        }
    }
    assert_eq!(catalog.tracks.len(), 1, "映像 track だけを持つこと");
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "track が FairPlay の entry の refID を参照すること"
    );

    // 4. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;

    // 5. 録画した MP4 の CENC の既定値を入力と比べる
    let recorded = read_recorded_fmp4(&mp4_path);
    assert_eq!(
        recorded.tracks,
        vec![shiguredo_mp4::TrackKind::Video],
        "保護された映像だけを fragmented MP4 に録画すること"
    );
    assert_eq!(
        recorded.pssh_boxes,
        fixture.pssh.iter().cloned().collect::<Vec<_>>(),
        "CMAF Header の pssh を init segment に引き継ぐこと"
    );
    assert!(
        !recorded.samples.is_empty(),
        "保護された sample を録画すること"
    );
    assert_recorded_cenc_defaults(&fixture, &recorded);
}

/// FairPlay の pssh と `--drm-cert-url` の往復を検証する
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_fairplay_with_pssh_roundtrip() {
    run_cmsf_fairplay_roundtrip(CmsfFairPlayCase {
        name: "cmsf-fairplay-pssh",
        pssh: ProtectedCmafPssh::FairPlay,
    })
    .await;
}

/// FairPlay の pssh を持たない入力と `--drm-cert-url` の往復を検証する
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_fairplay_without_pssh_roundtrip() {
    run_cmsf_fairplay_roundtrip(CmsfFairPlayCase {
        name: "cmsf-fairplay-no-pssh",
        pssh: ProtectedCmafPssh::None,
    })
    .await;
}

/// 購読者の参加や離脱のあとも音声が届き続けることを確認し、受信した Object の位置と PTS を返す
///
/// publisher と subscriber は同じ壁時計を使う。受信時刻ではなく capture 時刻で区切ることで、
/// 別の subscriber の起動や停止を待つ間にチャネルに溜まった音声を数えないようにする。
async fn collect_live_audio_objects(
    subscriber: &Subscriber,
    after_us: i64,
    label: &str,
) -> BTreeSet<(Location, i64)> {
    let mut objects = BTreeSet::new();
    let mut last_received = Instant::now();
    let deadline = last_received + STREAM_DURATION;
    loop {
        // 2 つの subscriber を並行して観測できるよう、片方の受信待ちでブロックしない。
        for frame in subscriber.audio_frames.try_iter() {
            assert_eq!(
                frame.timestamp_kind,
                TimestampKind::WallClock,
                "{label}: 音声に壁時計の Timestamp が載っていること"
            );
            if frame.pts_us <= after_us {
                continue;
            }
            let location = frame.location.expect("音声 Object の位置が分かること");
            if objects.insert((location, frame.pts_us)) {
                last_received = Instant::now();
            }
        }
        assert!(
            !subscriber.task.is_finished(),
            "{label}: 音声の受信中に subscriber が終了しないこと"
        );
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        objects.len() as u64 >= MIN_AUDIO_FRAMES && last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "{label}: 新しい音声が継続して届くこと: 受信数={}, 最後の受信から {:?}",
        objects.len(),
        last_received.elapsed()
    );
    objects
}

/// 同じ音声を 2 つの subscriber に配信し、先に参加した側が離脱しても他方の受信が続くことを検証する
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_audio_fanout_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("audio-fanout");
    let dir = WorkDir::new("audio-fanout");
    let mut publisher = start_audio_publisher(&url, &transport, &namespace);

    // 最初の音声を受信してから次の subscriber を起動し、配信中の track に途中参加させる。
    let first = start_subscriber(
        &url,
        &transport,
        &namespace,
        &dir.path().join("first.mp4"),
        &mut publisher,
        TestTrack::Audio,
        false,
    )
    .await;
    let second = start_subscriber(
        &url,
        &transport,
        &namespace,
        &dir.path().join("second.mp4"),
        &mut publisher,
        TestTrack::Audio,
        false,
    )
    .await;

    // datagram は片方だけで欠落しうるため、全件の一致ではなく両方に届いた Object の数で判定する。
    let joined_us = moq_sub::wall_clock_us();
    let (first_objects, second_objects) = tokio::join!(
        collect_live_audio_objects(&first, joined_us, "先に参加した側"),
        collect_live_audio_objects(&second, joined_us, "途中参加した側"),
    );
    let common = first_objects.intersection(&second_objects).count();
    assert!(
        common as u64 >= MIN_AUDIO_FRAMES,
        "両方に同じ音声 Object が届くこと: 共通={common}, 先発={}, 後発={}",
        first_objects.len(),
        second_objects.len()
    );

    // 片方の購読終了で、同じ track を購読しているもう片方への配信まで止まらないこと。
    first.stop().await;
    collect_live_audio_objects(&second, moq_sub::wall_clock_us(), "先発の離脱後").await;
    second.stop().await;
    publisher.stop().await;
}

/// 購読者がいなくなったあと、publisher を起動し直さずに同じ音声を再購読できることを検証する
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_audio_resubscribe_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("audio-resubscribe");
    let dir = WorkDir::new("audio-resubscribe");
    let mut publisher = start_audio_publisher(&url, &transport, &namespace);

    // 唯一の subscriber が音声を受信し、停止を完了するまで次の接続を作らない。
    let first = start_subscriber(
        &url,
        &transport,
        &namespace,
        &dir.path().join("first.mp4"),
        &mut publisher,
        TestTrack::Audio,
        false,
    )
    .await;
    first.stop().await;

    // 同じ namespace で catalog から購読し直し、再購読後に収録した音声が届くことを確認する。
    let second = start_subscriber(
        &url,
        &transport,
        &namespace,
        &dir.path().join("second.mp4"),
        &mut publisher,
        TestTrack::Audio,
        false,
    )
    .await;
    collect_live_audio_objects(&second, moq_sub::wall_clock_us(), "再購読後").await;
    second.stop().await;
    publisher.stop().await;
}

/// relay を介した datagram 音声の往復を検証する
///
/// publisher は音声を OBJECT_DATAGRAM 配送にする (既定)
/// (draft-ietf-moq-loc-05 §4.1 (Application with one audio track))。subscriber が datagram の
/// payload を decode していなければ、音声フレームは 1 つも届かない。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_audio_datagram_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("audio-datagram");
    let dir = WorkDir::new("audio-datagram");
    let mp4_path = dir.path().join("subscriber-audio.mp4");

    // 1. 音声だけを datagram で配信する publisher を起動する
    let mut publisher = start_audio_publisher(&url, &transport, &namespace);

    // 2. subscriber を起動し、最初の音声フレームが届くまで待つ
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Audio,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "publisher が配信した音声のサンプルレートとチャンネル数でデコードできること"
    );
    // 最初のフレームも遅延の分布に含める
    let mut latencies_us = vec![
        subscriber
            .first_audio_latency_us
            .expect("最初の音声フレームに壁時計の Timestamp が載っていること"),
    ];

    // 3. 音声フレームを受け取り続ける
    let mut received: u64 = 1;
    let mut first_pts: Option<i64> = None;
    let mut last_pts: Option<i64> = None;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        // フレームの受信はブロッキングなので、他のタスクを止めないようにする
        match tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(500))
        }) {
            Ok(frame) => {
                received += 1;
                last_received = Instant::now();
                latencies_us.push(
                    audio_latency_us(&frame)
                        .expect("音声フレームに壁時計の Timestamp が載っていること"),
                );
                if first_pts.is_none() {
                    first_pts = Some(frame.pts_us);
                }
                // 音声の Timestamp は LOC の Timestamp から求めるため、到着順に進む。
                // 購読より前に publish された Group の音声は、moq-sub が SUBSCRIBE_OK の
                // Largest Object を境界に落とす。ここで巻き戻るのは、境界より後の live の
                // Object が並び替わって届いた場合である (draft-ietf-moq-transport-23 §2.2 /
                // §2.3.1)。同じ TIMESTAMP の重複は等値を許すためこの検査では検出しない
                if let Some(previous) = last_pts {
                    assert!(
                        frame.pts_us >= previous,
                        "音声の PTS が巻き戻らないこと: {previous} -> {}",
                        frame.pts_us
                    );
                }
                last_pts = Some(frame.pts_us);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // pipeline が終了している。理由を取り出して報告する
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, subscriber.task).await;
                panic!(
                    "音声フレームのチャネルが閉じました (pipeline が終了しました): received={received}, result={result:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        received >= MIN_AUDIO_FRAMES,
        "音声フレームを継続して受信できること: received={received}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで音声フレームが届くこと: 最後の受信から {:?} (received={received}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );
    assert_latency_within_limit("音声", &latencies_us);
    // 20 ms 間隔の音声が続いていること。数フレームしか届いていない場合と、
    // 同じ Object を繰り返し届けている場合を PTS の幅で切り分ける
    let span_us = last_pts.expect("音声フレームの PTS を観測していること")
        - first_pts.expect("音声フレームの PTS を観測していること");
    assert!(
        span_us >= 1_000_000,
        "音声の PTS が 1 秒以上進むこと: {span_us}us (received={received})"
    );

    // 4. datagram で届いた音声が MP4 に保存されている
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "MP4 に datagram の音声が保存されていること: {mp4_size} バイト"
    );

    // 5. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;
}

/// relay を介して冗長化した datagram 音声を購読し、同じ音を 2 回鳴らさないことを検証する
///
/// publisher は同じ音声 Object を 2 回送る (`--audio-redundancy 2`)。datagram は再送されない
/// (RFC 9221 §3) ため、経路の損失に備えて同じ Object を複数回送る。受信側は同じ識別子
/// (Group ID と Object ID) の 2 回目を捨てるため、鳴る音は冗長度 1 のときと同じである。
///
/// 2 回目が再生へ渡れば、同じ TIMESTAMP の音声フレームが 2 つ届く。既存の音声の E2E は
/// 同じ TIMESTAMP を許す検査 (`>=`) のため重複を検出できないが、このテストは PTS が厳密に
/// 進むことを検査する。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "MOQT_E2E_URL を設定したうえで --ignored を付けて実行する"]
async fn publish_and_subscribe_audio_redundancy_roundtrip() {
    init_tracing();
    let url = e2e_url();
    let transport = e2e_transport();
    let namespace = e2e_namespace("audio-redundancy");
    let dir = WorkDir::new("audio-redundancy");
    let mp4_path = dir.path().join("subscriber-audio-redundancy.mp4");

    // 1. 音声だけを datagram で、同じ Object を 2 回送る publisher を起動する
    let mut publisher =
        start_audio_publisher_with_redundancy(&url, &transport, &namespace, Some("2"));

    // 2. subscriber を起動し、最初の音声フレームが届くまで待つ
    let subscriber = start_subscriber(
        &url,
        &transport,
        &namespace,
        &mp4_path,
        &mut publisher,
        TestTrack::Audio,
        false,
    )
    .await;
    assert_eq!(
        subscriber.first_audio_params,
        Some((AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)),
        "publisher が配信した音声のサンプルレートとチャンネル数でデコードできること"
    );
    // 最初のフレームも遅延の分布に含める
    let mut latencies_us = vec![
        subscriber
            .first_audio_latency_us
            .expect("最初の音声フレームに壁時計の Timestamp が載っていること"),
    ];

    // 3. 音声フレームを受け取り続ける
    let mut received: u64 = 1;
    let mut first_pts: Option<i64> = None;
    let mut last_pts: Option<i64> = None;
    let mut last_received = Instant::now();
    let deadline = Instant::now() + STREAM_DURATION;
    while Instant::now() < deadline {
        match tokio::task::block_in_place(|| {
            subscriber
                .audio_frames
                .recv_timeout(Duration::from_millis(500))
        }) {
            Ok(frame) => {
                received += 1;
                last_received = Instant::now();
                latencies_us.push(
                    audio_latency_us(&frame)
                        .expect("音声フレームに壁時計の Timestamp が載っていること"),
                );
                if first_pts.is_none() {
                    first_pts = Some(frame.pts_us);
                }
                // 冗長化した 2 回目が再生へ渡っていれば、同じ TIMESTAMP のフレームが届く。
                // 購読の境界より前の Object と、送出済みより古い TIMESTAMP の Object は
                // moq-sub が落とすため、届くフレームの PTS は厳密に進む
                if let Some(previous) = last_pts {
                    assert!(
                        frame.pts_us > previous,
                        "冗長化した 2 回目を鳴らさないこと (同じ PTS のフレームが届いた): \
                         {previous} -> {} (received={received})",
                        frame.pts_us
                    );
                }
                last_pts = Some(frame.pts_us);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // pipeline が終了している。理由を取り出して報告する
                let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, subscriber.task).await;
                panic!(
                    "音声フレームのチャネルが閉じました (pipeline が終了しました): received={received}, result={result:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        received >= MIN_AUDIO_FRAMES,
        "冗長化しても音声フレームを継続して受信できること: received={received}"
    );
    assert!(
        last_received.elapsed() < LAST_FRAME_TIMEOUT,
        "配信の終了間際まで音声フレームが届くこと: 最後の受信から {:?} (received={received}, publisher_finished={})",
        last_received.elapsed(),
        publisher.is_finished()
    );
    assert_latency_within_limit("音声", &latencies_us);
    // 20 ms 間隔の音声が続いていること。数フレームしか届いていない場合と、
    // 同じ Object を繰り返し届けている場合を PTS の幅で切り分ける
    let span_us = last_pts.expect("音声フレームの PTS を観測していること")
        - first_pts.expect("音声フレームの PTS を観測していること");
    assert!(
        span_us >= 1_000_000,
        "音声の PTS が 1 秒以上進むこと: {span_us}us (received={received})"
    );

    // 4. datagram で届いた音声が MP4 に保存されている
    let mp4_size = std::fs::metadata(&mp4_path)
        .expect("MP4 ファイルが作成されていること")
        .len();
    assert!(
        mp4_size > 0,
        "MP4 に datagram の音声が保存されていること: {mp4_size} バイト"
    );

    // 5. どちらも graceful shutdown で正常終了する
    subscriber.stop().await;
    publisher.stop().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同じプロセスで並列に走るテストが、互いの成果物を消さないこと
    ///
    /// テストは同じプロセスで並列に走るため、一時ディレクトリの名前をプロセス ID だけで
    /// 決めると、後から始めたテストが受信中の MP4 をディレクトリごと消してしまう。
    #[test]
    fn work_dirs_are_unique_per_test() {
        let first = WorkDir::new("first");
        let second = WorkDir::new("second");
        assert_ne!(
            first.path(),
            second.path(),
            "テストごとに別のディレクトリを使うこと"
        );

        // 片方のテストが作り直しても、もう片方の成果物が残る
        let marker = first.path().join("subscriber.mp4");
        std::fs::write(&marker, b"mp4").expect("成果物を書けること");
        let _restarted = WorkDir::new("second");
        assert!(marker.exists(), "別のテストの作り直しで消えないこと");
    }

    /// 同じプロセスで並列に走るテストが、同じ namespace を使わないこと
    ///
    /// どちらのテストも catalog track を PUBLISH するため、名前が同じになると後から
    /// publish した側が already_owned で拒否される。
    #[test]
    fn namespaces_are_unique_per_test() {
        let first = e2e_namespace("roundtrip");
        let second = e2e_namespace("audio-datagram");
        assert_ne!(first, second, "テストごとに別の namespace を使うこと");
        // 同じテスト名でも、実行ごとに別の名前になる
        let third = e2e_namespace("roundtrip");
        assert_ne!(first, third, "実行ごとに別の namespace を使うこと");
    }

    /// 同じ名前のディレクトリは、前回の実行の残骸を消してから作り直すこと
    #[test]
    fn work_dir_clears_the_previous_run() {
        let first = WorkDir::new("reused");
        let marker = first.path().join("subscriber.mp4");
        std::fs::write(&marker, b"mp4").expect("成果物を書けること");
        drop(first);

        let second = WorkDir::new("reused");
        assert!(
            !marker.exists(),
            "前回の実行が残した成果物を持ち越さないこと"
        );
        assert!(second.path().exists(), "ディレクトリは作り直されること");
    }

    /// テスト用の音声 CMAF fixture が LOCMAF の入力の前提を満たすこと
    ///
    /// relay を必要としないため通常の `cargo test` で実行される。Opus の sample entry を
    /// 持ち、styp で区切られた 2 segment (2 group)、先頭 sample の PTS が 0 であることを
    /// 確かめる。
    #[test]
    fn locmaf_audio_fixture_is_well_formed() {
        let dir = WorkDir::new("locmaf-audio-fixture");
        let path = dir.path().join("input-audio.mp4");
        write_locmaf_audio_cmaf(&path, 20);

        let bytes = std::fs::read(&path).expect("音声の CMAF を読めること");
        assert_eq!(
            bytes.windows(4).filter(|window| *window == b"styp").count(),
            2,
            "styp で区切られた 2 segment を持つこと"
        );
        assert!(
            bytes.windows(4).any(|window| window == b"Opus"),
            "Opus の sample entry を持つこと"
        );

        let recorded = read_recorded_fmp4(&path);
        assert_eq!(
            recorded.tracks,
            vec![shiguredo_mp4::TrackKind::Audio],
            "音声 1 track の fMP4 であること"
        );
        assert_eq!(recorded.samples.len(), 20, "20 sample を持つこと");
        let entry = recorded.samples[0]
            .sample_entry
            .as_ref()
            .expect("最初の sample は sample entry を持つこと");
        let shiguredo_mp4::boxes::SampleEntry::Opus(opus_box) = entry else {
            panic!("音声の sample entry は Opus であること: {entry:?}");
        };
        assert_eq!(opus_box.audio.channelcount, 1, "mono であること");
        assert_eq!(
            opus_box.audio.samplerate.integer, 48_000,
            "サンプリングレートが 48 kHz であること"
        );
        assert_eq!(
            opus_box.dops_box.output_channel_count, 1,
            "dOps の出力チャンネル数が channelcount と一致すること"
        );

        assert_eq!(
            first_sample_pts_us(&path),
            0,
            "先頭 sample の PTS が 0 であること"
        );
    }

    /// 保護された LOCMAF の CMAF fixture が実 fMP4 として読めること
    ///
    /// 実 relay が無い環境でも、E2E テストの入力が CENC のメタデータを持つ正しい fMP4 で
    /// あることを固定する。録画した MP4 の検証に使う `read_recorded_fmp4` そのものの
    /// 動作確認にもなる。
    #[test]
    fn protected_cmaf_fixture_is_well_formed() {
        let dir = WorkDir::new("protected-cmaf-fixture");
        let path = dir.path().join("input.mp4");
        let fixture = write_protected_locmaf_cmaf(&path, ProtectedCmafPssh::Widevine);
        let recorded = read_recorded_fmp4(&path);
        assert_eq!(
            recorded.tracks,
            vec![shiguredo_mp4::TrackKind::Video],
            "映像 1 track の fMP4 であること"
        );
        assert_eq!(
            recorded.pssh_boxes,
            fixture.pssh.iter().cloned().collect::<Vec<_>>(),
            "init segment に pssh を持つこと"
        );
        assert_eq!(recorded.samples.len(), 2, "2 sample を持つこと");
        for (sample, iv) in recorded.samples.iter().zip(&fixture.ivs) {
            let encryption_info = sample
                .encryption_info
                .as_ref()
                .expect("各 sample は暗号化情報を持つこと");
            assert_eq!(&encryption_info.iv, iv, "per-sample IV を保持していること");
        }
        let entry = recorded.samples[0]
            .sample_entry
            .as_ref()
            .expect("最初の sample は sample entry を持つこと");
        let shiguredo_mp4::boxes::SampleEntry::Encv(encv_box) = entry else {
            panic!("保護された映像の sample entry は encv であること: {entry:?}");
        };
        let tenc = encv_box
            .sinf_box
            .schi_box
            .as_ref()
            .and_then(|schi_box| schi_box.tenc_box.as_ref())
            .expect("tenc を持つこと");
        assert_eq!(tenc.default_kid, fixture.kid, "KID を持つこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 8,
            "per-sample IV サイズを持つこと"
        );
    }

    /// 遅延の p95 が外れ値 1 件で上限を超えないこと
    ///
    /// 20 件のうち 19 件が 100 ms、1 件が 2 秒のとき、95 パーセンタイルは 19 番目
    /// (100 ms) であり、上限 1 秒以下として通る。
    #[test]
    fn latency_p95_tolerates_one_outlier() {
        let mut latencies_us = vec![100_000; 19];
        latencies_us.push(2_000_000);
        assert_latency_within_limit("映像", &latencies_us);
    }

    /// 遅延の p95 が上限を超えたら判定が失敗すること
    #[test]
    #[should_panic(expected = "p95")]
    fn latency_limit_fails_when_p95_exceeds_the_limit() {
        let latencies_us = vec![MAX_LATENCY_US + 1; 20];
        assert_latency_within_limit("映像", &latencies_us);
    }
}
