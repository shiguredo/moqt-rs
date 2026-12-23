//! GOAWAY と session 移行、side session の要求再発行

use super::*;

/// request stream の GOAWAY が対象とする track 種別を、現在の Request ID から決める
///
/// request stream 上の GOAWAY は当該 request だけの移行を求める (§9.2。draft 由来の仕様で
/// あり将来変更されうる)。どの track の request かは、現在購読している Request ID との
/// 一致で判定する。どれにも一致しない (既に終端した request など) 場合は `None` を返し、
/// 呼び出し側は何もしない。
pub(super) fn goaway_request_kind(
    request_id: u64,
    catalog_request_id: Option<u64>,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
) -> Option<TrackKind> {
    // catalog が既に恒久終了 (`catalog_request_id = None`) の場合は照合しない
    // (移行先で media の request id が 0 から採番され、旧 session の catalog request id
    // 0 と衝突するため)
    if catalog_request_id == Some(request_id) {
        return Some(TrackKind::Catalog);
    }
    if video_request_id == Some(request_id) {
        return Some(TrackKind::Video);
    }
    if audio_request_id == Some(request_id) {
        return Some(TrackKind::Audio);
    }
    if sap_timeline_request_id == Some(request_id) {
        return Some(TrackKind::SapTimeline);
    }
    None
}

/// request stream の GOAWAY が対象とする request の種別
///
/// SUBSCRIBE 系の request は [`goaway_request_kind`] が Request ID から種別を決める。
/// FETCH は応答の配送先を持たないため、再発行に必要な指定を保持する
/// [`FetchRequestTarget`] の対応表で判定する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GoawayRequestTarget {
    /// SUBSCRIBE 系の request (catalog / 映像 / 音声 / SAP timeline)
    Subscribe(TrackKind),
    /// メディア FETCH の request
    Fetch,
}

/// request stream の GOAWAY が対象とする request を、現在の状態から決める
///
/// SUBSCRIBE 系の照合を先に行い、一致しなければ FETCH の対応表を照合する。どちらにも
/// 一致しない (既に終端した request など) 場合は `None` を返し、呼び出し側は何もしない。
pub(super) fn goaway_request_target(
    request_id: u64,
    catalog_request_id: Option<u64>,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
    fetch_requests: &HashMap<u64, FetchRequestTarget>,
) -> Option<GoawayRequestTarget> {
    if let Some(kind) = goaway_request_kind(
        request_id,
        catalog_request_id,
        video_request_id,
        audio_request_id,
        sap_timeline_request_id,
    ) {
        return Some(GoawayRequestTarget::Subscribe(kind));
    }
    fetch_requests
        .contains_key(&request_id)
        .then_some(GoawayRequestTarget::Fetch)
}

/// side session の接続先をキーにする
///
/// side session は接続先 (authority / path / query / fragment) ごとに 1 本にする。
/// [`shiguredo_moqt::moqt_uri::same_session_url`] は authority / path (query を含む) / fragment を比較する
/// ため、キーも同じ範囲を区別できなければならない。
///
/// query と fragment は認可トークンを含み得る (draft-ietf-moq-msf-02 §11.5.2 / §11.1.1)。
/// キーは `HashMap` の索引とイベントの照合にだけ使い、実値を持たせない。query は
/// `?q={:016x}`、fragment は `#{:016x}` の形で `DefaultHasher` のハッシュに置き換える
/// (`?q=` は実在の query パラメータではなく、実 URL と区別するための目印である)。path は
/// `?` より前だけを使い、query と fragment が無いときは対応する部分を省く。
///
/// 64 bit のハッシュなので、query と fragment だけが異なる URL が衝突すると別の接続先を
/// 同じ side session にまとめてしまう。衝突は side session の共有にとどまり、認可の判断には
/// 使わない。ログにはこのキーを直接出さず、[`side_session_url_display`] を通す。
pub(super) fn side_session_url_key(url: &ServerUrl) -> String {
    use std::hash::{Hash, Hasher};
    let (path, query) = match url.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url.path.as_str(), None),
    };
    let mut key = format!("moqt://{}{}", url.authority, path);
    if let Some(query) = query {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        query.hash(&mut hasher);
        key.push_str(&format!("?q={:016x}", hasher.finish()));
    }
    if let Some(fragment) = &url.fragment {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        fragment.fragment_type.hash(&mut hasher);
        fragment.value.hash(&mut hasher);
        key.push_str(&format!("#{:016x}", hasher.finish()));
    }
    key
}

/// side session の接続先をログに出すための表示文字列にする
///
/// [`side_session_url_key`] は query と fragment をハッシュにしているが、authority は実値の
/// ままである。authority は userinfo (`user:password@host`) を含み得るため、ログには
/// `@` より前を除いた host / port だけを出す (RFC 3986 §3.2.1)。キーは照合に使うため
/// userinfo を含む実値の authority のままにし、ログだけこの関数を通す。
///
/// 現在の side session の URL は [`tokio_moq::migration_target`] が返した値だけで、
/// `migration_target` は authority に userinfo を含む New Session URI を拒否する。そのため
/// `@` を含む authority は通常は到達しない。この関数は将来 `migration_target` の扱いが
/// 変わったときの防御として残す。
pub(super) fn side_session_url_display(key: &str) -> String {
    // キーは `moqt://<authority><path>...` の形をしているため、scheme の後ろから
    // path の手前までが authority になる。呼び出し側は side_session_url_key の戻り値
    // (必ず `moqt://` で始まる) だけを渡す
    let Some(rest) = key.strip_prefix("moqt://") else {
        // キー以外の入力は想定していない。実値が混ざった文字列をそのまま返さないよう、
        // 未知の入力は固定の伏せ字にする
        return "moqt://<redacted>".to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    match authority.rsplit_once('@') {
        // userinfo の区切りは最後の `@` とする (userinfo に `@` は現れないが、安全側に倒す)
        Some((_, host)) => format!("moqt://{host}{tail}"),
        None => key.to_string(),
    }
}

/// 移行を開始してよいかの判定結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MigrationStart {
    /// 移行を開始してよい (連鎖防止の記録も済み)
    Start,
    /// 既に移行が進行中である
    AlreadyInProgress,
    /// 短期間に移行が集中しているため拒否した
    RateLimited,
}

/// 移行を開始してよいかを判定し、開始する場合は連鎖防止の記録を行う
///
/// 移行中は記録しない。連鎖防止の記録を「実際に開始した移行」に限ることで、移行中の
/// 2 回目の GOAWAY (draft-ietf-moq-transport-23 §9.2 (GOAWAY) は control stream の
/// GOAWAY を 1 回までとするため通常は届かないが、request stream の GOAWAY は届きうる) で
/// 記録を消費しない。draft 由来の仕様であり将来変更されうる。
pub(super) fn begin_migration(
    migration_in_progress: bool,
    limiter: &mut MigrationLimiter,
    now: Instant,
) -> MigrationStart {
    if migration_in_progress {
        return MigrationStart::AlreadyInProgress;
    }
    if !limiter.check_and_record(now) {
        return MigrationStart::RateLimited;
    }
    MigrationStart::Start
}

/// 移行の再試行を続けてよいかを、移行期限と現在時刻から決める
///
/// 期限が切れていれば `false` を返し、呼び出し側は最後の失敗を返す (試行回数の上限は
/// 設けず、期限で打ち切る)。再試行の間には必ず待ち時間を入れるため、期限内でも
/// タイトループにはならない。
pub(super) fn should_retry_migration(deadline: MigrationDeadline, now: Instant) -> bool {
    !deadline.expired_at(now)
}

/// 移行の再試行で待つ時間を、試行回数と残り時間から決める
///
/// 指数バックオフ (初回 [`MIGRATION_RETRY_INITIAL_DELAY`]、倍々) を
/// [`MIGRATION_RETRY_MAX_DELAY`] で頭打ちにし、残り時間を超えないよう cap する。
/// 残り時間が 0 なら 0 を返し、呼び出し側は再試行しない。
pub(super) fn migration_retry_delay(
    attempt: u32,
    remaining: std::time::Duration,
) -> std::time::Duration {
    // 指数部を飽和させてから掛ける (巨大な attempt でもオーバーフローしない)
    let factor = 1u32 << attempt.min(16);
    MIGRATION_RETRY_INITIAL_DELAY
        .saturating_mul(factor)
        .min(MIGRATION_RETRY_MAX_DELAY)
        .min(remaining)
}

/// バックグラウンドの移行タスクへ渡す要求
pub(super) struct MigrationRequest {
    /// 移行先の URL
    pub(super) url: ServerUrl,
    /// 接続経路 (現在の接続と同じものを使う)
    pub(super) transport: Transport,
    /// TLS の CA 証明書パス (現在の接続と同じものを使う)
    pub(super) cert: Option<String>,
    /// 証明書検証をスキップするか (現在の接続と同じものを使う)
    pub(super) insecure: bool,
    /// Multipath QUIC の設定 (現在の接続と同じものを使う)
    pub(super) multipath: MultipathOptions,
    /// 移行先で張り直す購読の指定
    pub(super) plan: ResubscribePlan,
    /// 再購読の Location Filter に使う、track ごとの最後の Location
    pub(super) last_locations: LastReceivedLocations,
    /// 移行期限 (GOAWAY の Timeout から作る)
    pub(super) deadline: MigrationDeadline,
}

/// バックグラウンドの移行タスクが main ループへ返す成功結果
pub(super) struct MigrationOutcome {
    /// 移行先の session
    pub(super) client: MoqtClient,
    /// 移行先の stream acceptor
    pub(super) recv_acceptor: transport::StreamAcceptor,
    /// 移行先の data plane ハンドル
    pub(super) data_plane: DataPlaneHandle,
    /// 移行先で張り直した購読
    pub(super) resubscribed: Resubscribed,
    /// 移行先の URL
    pub(super) url: ServerUrl,
}

/// 移行の失敗理由
///
/// 失敗の種類 (接続失敗 / 期限切れ / 購読の失敗) はログの文言に含める。main ループは
/// 失敗の種類によらず旧 session の終了経路へ進むため、型で分ける必要がない。
pub(super) struct MigrationFailure {
    /// ログに出す失敗の説明
    pub(super) reason: String,
}

impl MigrationFailure {
    /// 説明から失敗を作る
    pub(super) fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for MigrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reason)
    }
}

/// 移行タスクが main ループへ返す結果
///
/// 移行タスクは結果を必ず 1 件送る。main ループが先に receiver を drop した場合だけ送信が
/// 失敗するが、その結果は誰も読まないため無視してよい。
pub(super) type MigrationResult = std::result::Result<MigrationOutcome, MigrationFailure>;

/// 移行先の session を確立し、購読を張り直す
///
/// 期限 ([`MigrationDeadline`]) は GOAWAY を受信した時刻から起算する。接続は
/// [`tokio_moq::connect_with_retry`] が期限内で指数バックオフ再試行する。
///
/// 接続のあとの購読の張り直しは、一時的な失敗 (SUBSCRIBE のタイムアウトなど) で移行全体を
/// 諦めないよう、期限が残っている限り connect からやり直す。待ち時間は
/// [`migration_retry_delay`] が指数バックオフ (上限 1 秒) と残り時間から決める。期限が
/// 切れたら最後の失敗を返し、main ループは旧 session の終了経路へ進む。
///
/// 途中まで確立した session (接続はできたが購読の張り直しに失敗した場合) は、試行ごとに
/// NO_ERROR で閉じる。放置すると peer が timeout まで資源を保持するためである。
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY) は
/// draft 由来の仕様であり、将来変更される可能性がある。
pub(super) async fn migrate_to_target(
    request: MigrationRequest,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> std::result::Result<MigrationOutcome, MigrationFailure> {
    let params = tokio_moq::ConnectParams {
        url: &request.url,
        transport: request.transport,
        cert: request.cert.as_deref(),
        insecure: request.insecure,
        impl_name: "moq-sub",
        max_filter_ranges: None,
        // subscriber は WebTransport 経路で datagram を継続受信する
        receive_datagrams: true,
        // subscriber は datagram を送らない
        datagram_max_size: None,
        multipath: request.multipath.clone(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let mut attempt: u32 = 0;
    loop {
        // 接続の失敗は connect_with_retry が期限内で再試行済みであるため、ここでは再試行
        // しない (同じ設定で失敗し続けるだけになる)
        let (mut new_client, new_acceptor) = tokio_moq::connect_with_retry(
            &params,
            request.deadline,
            RetryPolicy::default(),
            task_monitor,
        )
        .await
        .map_err(|e| {
            MigrationFailure::new(format!("failed to connect to the migration target: {e}"))
        })?;
        new_client.set_control_message_timeout_ms(Some(30000));
        new_client.set_data_stream_timeout_ms(Some(30000));
        let new_data_plane = new_client.data_plane();

        // 接続に要した時間は期限から差し引かれている。残り時間が無ければ張り直しはできない
        let remaining = request.deadline.remaining();
        if remaining.is_zero() {
            close_abandoned_migration_session(&mut new_client).await;
            return Err(MigrationFailure::new(
                "the migration deadline expired before resubscribing",
            ));
        }
        // 1 回の試行に上限を設けて再試行の余地を残す (残り時間が短ければ残り時間)
        let attempt_timeout = remaining.min(MIGRATION_RESUBSCRIBE_TIMEOUT);
        let resubscribed = match tokio::time::timeout(
            attempt_timeout,
            resubscribe_tracks(&mut new_client, &request.plan, &request.last_locations),
        )
        .await
        {
            Ok(Ok(resubscribed)) => resubscribed,
            Ok(Err(e)) => {
                close_abandoned_migration_session(&mut new_client).await;
                let failure =
                    MigrationFailure::new(format!("failed to resubscribe on the new session: {e}"));
                if !wait_before_migration_retry(request.deadline, attempt, &failure).await {
                    return Err(failure);
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
            Err(_) => {
                close_abandoned_migration_session(&mut new_client).await;
                let failure = MigrationFailure::new(
                    "the resubscribe did not complete within the migration deadline",
                );
                if !wait_before_migration_retry(request.deadline, attempt, &failure).await {
                    return Err(failure);
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        };

        return Ok(MigrationOutcome {
            client: new_client,
            recv_acceptor: new_acceptor,
            data_plane: new_data_plane,
            resubscribed,
            url: request.url,
        });
    }
}

/// 移行の途中で確立した session を閉じる
///
/// 購読の張り直しに失敗した試行の session を放置すると、peer が GOAWAY の Timeout まで
/// 資源を保持する。NO_ERROR で閉じる (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session
/// Migration)。draft 由来の仕様であり将来変更されうる)。
pub(super) async fn close_abandoned_migration_session(client: &mut MoqtClient) {
    if let Err(e) = client.close(0, "").await {
        tracing::debug!(
            "Failed to close the new session after an unsuccessful migration attempt: {e}"
        );
    }
}

/// 購読の張り直しに失敗したあと、次の試行まで待つ
///
/// 期限が残っていなければ `false` を返し、呼び出し側は最後の失敗を返す。残っていれば
/// [`migration_retry_delay`] の時間だけ待って `true` を返す。タイトループを避けるため、
/// 待ち時間が 0 になる場合 (残り時間が無い) も `false` を返す。
pub(super) async fn wait_before_migration_retry(
    deadline: MigrationDeadline,
    attempt: u32,
    failure: &MigrationFailure,
) -> bool {
    let remaining = deadline.remaining();
    if !should_retry_migration(deadline, Instant::now()) {
        return false;
    }
    let delay = migration_retry_delay(attempt, remaining);
    if delay.is_zero() {
        return false;
    }
    tracing::warn!(
        "Retrying the migration after a failed resubscribe (attempt={}, delay_ms={}): {failure}",
        attempt.saturating_add(1),
        delay.as_millis(),
    );
    tokio::time::sleep(delay).await;
    true
}

/// バックグラウンドの移行タスクを起動する
///
/// main ループは旧 session の受信、catalog の適用、stream の accept を続け、結果は
/// oneshot で受け取る (draft-ietf-moq-transport-23 §6.6.1 は移行をアプリケーションへ
/// 透過的に行うことを求める。draft 由来の仕様であり将来変更されうる)。送信側を
/// 呼び出し元へ返さないのは、移行タスクが結果を必ず 1 件送るためである。
pub(super) fn spawn_migration(
    task_monitor: &tokio_metrics::TaskMonitor,
    request: MigrationRequest,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<MigrationResult>,
) {
    let connect_monitor = task_monitor.clone();
    let instrument_monitor = task_monitor.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(instrument_monitor.instrument(async move {
        let result = migrate_to_target(request, &connect_monitor).await;
        // main ループが先に終了した場合 (移行結果はもう誰も読まない) だけ失敗する
        if tx.send(result).is_err() {
            tracing::debug!("Dropping the migration result");
        }
    }));
    (handle, rx)
}

/// 移行後に旧 session を終了するタスクを起動する
///
/// 旧 session の購読に STOP_SENDING を送り、NO_ERROR で閉じる
/// (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) は、Established の
/// 購読が無くなった時点で NO_ERROR で閉じることを RECOMMENDED とする。draft 由来の仕様で
/// あり将来変更されうる)。GOAWAY の Timeout は待たない。待つと移行先の処理を始めるのが
/// 遅れ、main ループを塞ぐことにもなるためである。送信と close を別タスクにすることで
/// main ループは移行先の受信を続けられる。
pub(super) fn spawn_old_session_close(
    task_monitor: &tokio_metrics::TaskMonitor,
    mut old_client: MoqtClient,
    request_ids: Vec<u64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(task_monitor.clone().instrument(async move {
        for request_id in request_ids {
            if let Err(e) = old_client.stop_sending(request_id).await {
                // 旧 session はこの直後に閉じるため、送れなくても購読は session の終了で終わる
                tracing::warn!(
                    "Failed to send STOP_SENDING for request {request_id} during migration: {e}"
                );
            }
        }
        match old_client.close(0, "").await {
            Ok(()) => tracing::info!("Closed the old session after migration"),
            Err(e) => {
                tracing::debug!("Failed to close the old session after migration: {e}");
            }
        }
    }))
}

/// request stream の GOAWAY で再発行した購読
pub(super) struct ReissuedRequest {
    /// 再発行した購読の結果
    pub(super) subscription: SubscribeResult,
    /// 再発行に伴って発行した FETCH の対応表 (Request ID → 配送先)
    pub(super) fetch_targets: HashMap<u64, FetchTarget>,
    /// 再発行に伴って発行した FETCH の再発行に必要な指定 (Request ID → 要求内容)
    pub(super) fetch_requests: HashMap<u64, FetchRequestTarget>,
}

/// request stream の GOAWAY で、現在の session に同じ購読を再発行する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream 上の GOAWAY は当該 request
/// だけの移行であり、session は維持する。New Session URI が空 (現在の URI の再利用) の
/// 場合は同じ session で購読を再発行する。別 URI への移行は、専用タスクが確立した side
/// session でこの関数を呼ぶ (経路の判定は呼び出し側が行う)。
///
/// 旧 request stream は STOP_SENDING で閉じる (§6.4.2.3 (Request Cancellation and
/// Rejection))。ただし発行済みの購読が既に Terminated の場合 (PUBLISH_DONE の
/// `GOING_AWAY` 受信済みの再発行) は送らない (`Session::stop_sending` は Terminated を
/// 拒否し、STOP_SENDING 失敗の警告が出るため)。購読の張り直しは移行時と同じ手順 (映像は
/// SUBSCRIBER_PRIORITY の REQUEST_UPDATE と直近 Group の FETCH、音声は SUBSCRIBE だけ)
/// で行う。認可トークンの指定は `ResubscribePlan` の `SubscribeTarget` が保持し、再発行に
/// 使う。draft 由来の仕様であり、将来変更される可能性がある。
pub(super) async fn reissue_request(
    client: &mut MoqtClient,
    kind: TrackKind,
    request_id: u64,
    plan: &ResubscribePlan,
    last_locations: &LastReceivedLocations,
    send_stop_sending: bool,
) -> Result<ReissuedRequest> {
    // 旧 request stream を閉じる。購読は Terminated へ遷移する
    // (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
    // peer が既に終端させていた場合は状態機械に拒否されるが、その場合も再発行は続ける
    if send_stop_sending && let Err(e) = client.stop_sending(request_id).await {
        tracing::warn!(
            "Failed to send STOP_SENDING for request {request_id} before re-issuing it: {e}"
        );
    }
    let mut fetch_targets: HashMap<u64, FetchTarget> = HashMap::new();
    // 再発行に伴う FETCH も request 単位の移行の対象になるため、再発行に必要な指定を
    // 対応表へ記録する
    let mut fetch_requests: HashMap<u64, FetchRequestTarget> = HashMap::new();
    let subscription = match kind {
        TrackKind::Catalog => {
            let Some(namespace) = &plan.catalog_namespace else {
                return Err(Error::Other(
                    "the catalog subscription is not configured".to_string(),
                ));
            };
            let sub = client
                .subscribe_track_with_parameters(
                    namespace.clone(),
                    MSF_CATALOG_TRACK_NAME.to_vec(),
                    with_rendezvous_timeout(
                        catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            // 再発行した catalog 購読の fill fetch stream をカタログとして適用するため、
            // Request ID を対応表に登録する
            fetch_targets.insert(sub.request_id, FetchTarget::Catalog);
            sub
        }
        TrackKind::Video => {
            let Some(target) = plan.video.as_ref() else {
                return Err(Error::Other(
                    "the video subscription is not configured".to_string(),
                ));
            };
            let sub = target
                .subscribe(
                    client,
                    with_rendezvous_timeout(
                        video_subscribe_parameters(last_locations.get(TrackKind::Video)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            // 起動時・移行時と同じく SUBSCRIBER_PRIORITY を送る
            let mut params = shiguredo_moqt::message_parameter::MessageParameters::new();
            params.push(shiguredo_moqt::message_parameter::MessageParameter {
                param_type: shiguredo_moqt::message_parameter::PARAM_SUBSCRIBER_PRIORITY,
                value: shiguredo_moqt::message_parameter::MessageParameterValue::Uint8(192),
            });
            if let Err(e) = target
                .send_request_update(client, sub.request_id, params)
                .await
            {
                tracing::warn!("Failed to send REQUEST_UPDATE for video subscription: {e}");
            }
            if let Some((fetch_request_id, fetch_request)) =
                fetch_recent_video_groups(client, target, sub.largest_object).await
            {
                fetch_targets.insert(fetch_request_id, FetchTarget::Video);
                fetch_requests.insert(fetch_request_id, fetch_request);
            }
            sub
        }
        TrackKind::Audio => {
            let Some(target) = plan.audio.as_ref() else {
                return Err(Error::Other(
                    "the audio subscription is not configured".to_string(),
                ));
            };
            target
                .subscribe(
                    client,
                    with_rendezvous_timeout(
                        audio_subscribe_parameters(last_locations.get(TrackKind::Audio)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?
        }
        TrackKind::SapTimeline => {
            let Some(target) = plan.sap_timeline.as_ref() else {
                return Err(Error::Other(
                    "the SAP type timeline subscription is not configured".to_string(),
                ));
            };
            target
                .subscribe(
                    client,
                    with_rendezvous_timeout(
                        audio_subscribe_parameters(last_locations.get(TrackKind::SapTimeline)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?
        }
        // PUBLISH 起点の購読は publisher が開始したものであり、自側からは再発行できない
        TrackKind::Discard => {
            return Err(Error::Other(
                "a PUBLISH-originated subscription cannot be re-issued".to_string(),
            ));
        }
    };
    Ok(ReissuedRequest {
        subscription,
        fetch_targets,
        fetch_requests,
    })
}

/// FETCH の旧 request stream を STOP_SENDING と RESET_STREAM で終端する
///
/// draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management) は、FETCH を取り消す
/// subscriber に bidi request stream への STOP_SENDING を MUST で求める。終端に失敗しても
/// セッションは閉じず、新しい session での再発行は旧 request stream の終端を待たない。
/// draft 由来の仕様であり将来変更されうる。
pub(super) async fn stop_fetch_request_stream(client: &mut MoqtClient, old_request_id: u64) {
    if let Err(e) = client.stop_fetch_sending(old_request_id).await {
        tracing::warn!(
            "Could not terminate the FETCH request stream with STOP_SENDING: \
             request_id={old_request_id}, error={e}"
        );
    }
}

/// request stream の GOAWAY で、現在の session にメディア FETCH を再発行する
///
/// `send_stop_sending` が真のときは旧 request stream を STOP_SENDING で閉じる
/// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
/// side session では旧 session の request を同じ関数で終端できないため、呼び出し側が
/// 偽を渡す。FETCH は namespace / track name / 認可トークンの指定 / メッセージパラメータ
/// (要求 range を含む) をそのまま使って発行し直す。draft 由来の仕様であり、将来変更される
/// 可能性がある。
pub(super) async fn reissue_fetch(
    client: &mut MoqtClient,
    old_request_id: u64,
    target: &SubscribeTarget,
    parameters: &MessageParameters,
    send_stop_sending: bool,
) -> Result<u64> {
    if send_stop_sending {
        stop_fetch_request_stream(client, old_request_id).await;
    }
    let request_id = target.fetch(client, parameters.clone()).await?;
    Ok(request_id)
}

/// request stream の GOAWAY で別 URL の session へ移行する要求を扱うタスクのイベント
///
/// side session の確立と request の再発行の結果と、移行後に side session で観測した session
/// イベントを main ループへ渡す。main ループは `MoqtClient` を 1 つだけ所有するため、
/// 移行対象の request は専用タスクが確立した side session で受信する
/// (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "re-issue that specific request on a
/// session at the specified URI"。draft 由来の仕様であり将来変更されうる)。
///
/// side session は接続先 URL ごとに 1 本であり、同じ URL を指す複数の request の移行を
/// 1 本の session に相乗りさせる。そのためイベントには、どの side session のものかを
/// 識別する URL を付ける。
#[derive(Debug)]
pub(super) enum RequestMigrationEvent {
    /// side session で request の再発行に成功した
    Migrated {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// 再発行した要求の種別
        request: MigratedRequest,
        /// 旧 session の request の Request ID (main ループが STOP_SENDING で終端する)
        old_request_id: u64,
        /// side session で再発行した request の Request ID
        new_request_id: u64,
    },
    /// 期限切れ・接続失敗・再発行失敗
    Failed {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// 移行できなかった要求の種別
        request: MigratedRequest,
        /// 移行できなかった旧 session の Request ID
        old_request_id: u64,
        /// ログに出す失敗の説明
        reason: String,
    },
    /// side session で観測した session イベント (PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close)
    SessionEvent {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// イベントの対象が移行した購読なら、その track 種別
        ///
        /// side session は複数の request を扱うため、Request ID から track を解決できない
        /// イベント (GOAWAY / close) は `None` になる。
        kind: Option<TrackKind>,
        /// side session で観測したイベント
        event: SessionEvent,
    },
    /// side session のタスクが終了した
    ///
    /// 移行済みの request は配送されなくなるが、他の track の受信は続ける。main ループは
    /// 同じ URL の slot を捨て、以後の request 単位移行で新しい session を起動できるようにする。
    Ended {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// side session の世代 (同じ URL で作り直した session との取り違えを防ぐ)
        generation: u64,
        /// ログに出す終了理由
        reason: String,
    },
}

/// 再発行に成功した要求の種別
///
/// main ループは購読と FETCH で状態の更新方法が異なるため、成功イベントでも区別する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MigratedRequest {
    /// SUBSCRIBE 系の要求 (catalog / 映像 / 音声 / SAP timeline)
    Subscribe(TrackKind),
    /// メディア FETCH の要求
    Fetch,
}

/// side session へ送る再発行の要求
///
/// main ループは request stream の GOAWAY を受けるたびに、この要求を URL ごとの side
/// session へ送る。side session タスクは要求を 1 件ずつ処理し、結果を main ループへ返す。
pub(super) enum SideSessionCommand {
    /// SUBSCRIBE 系の request を再発行する
    Reissue {
        /// 再発行する track 種別
        kind: TrackKind,
        /// 旧 session の request の Request ID (終端は main ループが行う)
        old_request_id: u64,
        /// 再発行する購読の指定
        plan: Box<ResubscribePlan>,
        /// 再購読の Location Filter に使う、track ごとの最後の Location
        last_locations: LastReceivedLocations,
        /// この要求の移行期限 (GOAWAY の Timeout から作る)
        deadline: MigrationDeadline,
    },
    /// メディア FETCH を再発行する
    ReissueFetch {
        /// 旧 session の request の Request ID (終端は main ループが行う)
        old_request_id: u64,
        /// 再発行する FETCH の track の指定 (namespace / track name / 認可トークン)
        target: SubscribeTarget,
        /// FETCH に載せたメッセージパラメータ (要求 range を含む)
        parameters: MessageParameters,
        /// この要求の移行期限 (GOAWAY の Timeout から作る)
        deadline: MigrationDeadline,
    },
}

impl SideSessionCommand {
    /// この要求の移行期限
    pub(super) fn deadline(&self) -> MigrationDeadline {
        match self {
            Self::Reissue { deadline, .. } | Self::ReissueFetch { deadline, .. } => *deadline,
        }
    }

    /// 旧 session の request の Request ID
    pub(super) fn old_request_id(&self) -> u64 {
        match self {
            Self::Reissue { old_request_id, .. } | Self::ReissueFetch { old_request_id, .. } => {
                *old_request_id
            }
        }
    }

    /// ログと [`RequestMigrationEvent`] に載せる要求の種別
    pub(super) fn migrated_request(&self) -> MigratedRequest {
        match self {
            Self::Reissue { kind, .. } => MigratedRequest::Subscribe(*kind),
            Self::ReissueFetch { .. } => MigratedRequest::Fetch,
        }
    }

    /// ログに出す要求の説明
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Reissue {
                kind,
                old_request_id,
                ..
            } => format!("{kind:?} subscription (old_request_id={old_request_id})"),
            Self::ReissueFetch {
                old_request_id,
                target,
                ..
            } => format!(
                "FETCH namespace={}, track={} (old_request_id={old_request_id})",
                serialize_namespace(&target.namespace),
                serialize_track_name(&target.track_name),
            ),
        }
    }
}

/// 同一 URL の side session の進行状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SideSessionState {
    /// 接続と最初の request の再発行が進行中
    Connecting,
    /// session が確立済みで、追加の request を同じ session で再発行できる
    Established,
}

/// 同一 URL の side session を共有するためのスロット
pub(super) struct SideSessionSlot {
    /// side session へ再発行の要求を送るチャネル
    pub(super) commands: tokio::sync::mpsc::Sender<SideSessionCommand>,
    /// side session の進行状態
    pub(super) state: SideSessionState,
    /// side session の世代
    ///
    /// `Ended` の世代と照合し、同じ URL で作り直した session の slot を誤って
    /// 捨てないようにする。
    pub(super) generation: u64,
}

/// side session タスクへ渡す接続の指定
pub(super) struct SideSessionRequest {
    /// 移行先の URL (GOAWAY の New Session URI)
    pub(super) url: ServerUrl,
    /// 接続経路 (現在の接続と同じものを使う)
    pub(super) transport: Transport,
    /// TLS の CA 証明書パス (現在の接続と同じものを使う)
    pub(super) cert: Option<String>,
    /// 証明書検証をスキップするか (現在の接続と同じものを使う)
    pub(super) insecure: bool,
    /// Multipath QUIC の設定 (現在の接続と同じものを使う)
    pub(super) multipath: MultipathOptions,
    /// 接続の期限 (最初の再発行要求の GOAWAY の Timeout から作る)
    ///
    /// 追加の要求は確立済みの session に相乗りするため、接続の期限は最初の要求で決まる。
    pub(super) deadline: MigrationDeadline,
    /// 最初に再発行する要求
    pub(super) initial: SideSessionCommand,
}

/// side session タスクへ渡す共有状態
///
/// main ループが所有する状態をタスクへ clone して渡す。`MoqtClient` は side session を
/// 確立するタスクが 1 つだけ所有し、main ループは旧 session の `MoqtClient` を所有し続ける。
pub(super) struct RequestMigrationShared {
    /// デコード済み映像フレームの送り先 (main ループと同じプレイヤーへ渡す)
    pub(super) frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先 (main ループと同じプレイヤーへ渡す)
    pub(super) audio_tx: AudioFrameSender,
    /// catalog の更新を main ループへ渡すチャネル (state は main ループが所有する)
    pub(super) catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    pub(super) termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 音声デコーダ (購読で 1 つ共有する)
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 映像の復号順の判定状態 (購読で 1 つ共有する)
    pub(super) video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// 映像の購読境界と送出順の判定状態 (購読で 1 つ共有する)
    pub(super) video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// object モードの並べ替えと復号器の共有状態 (購読で 1 つ共有する)
    pub(super) object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// 表示待ちの映像フレーム数 (受信側が増やし、表示側が減らす)
    pub(super) display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    pub(super) group_switch: std::sync::Arc<SharedGroupSwitchGate>,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    pub(super) audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    pub(super) audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置 (再購読の Location Filter に使う)
    pub(super) last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// Audio Config の処理を試みた session の世代 (購読で 1 つ共有する)
    pub(super) audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// side session の世代
    ///
    /// side session は旧 session より新しい世代にして、side session で最初に届いた
    /// Audio Config を処理させる (`Audio Config の検証済み世代` と比べる)。
    pub(super) generation: u64,
    /// Track Alias 未確立の Subgroup ストリームの保留バッファ (main ループと共有する)
    pub(super) pending_subgroups: SharedPendingSubgroupBuffer,
    /// 録画先 (`--mp4` 指定時のみ)
    pub(super) recorder: Option<RecorderSender>,
    /// 再生するか
    pub(super) playback: bool,
    /// 映像の codec (catalog の値)
    pub(super) video_codec: Option<String>,
    /// stream task が handoff 後に読み直すメディアの共有状態
    pub(super) stream_media: std::sync::Arc<std::sync::RwLock<StreamMediaSnapshot>>,
    /// 音声の codec (catalog の値)
    pub(super) audio_codec: Option<String>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    pub(super) audio_params: Option<(u32, u8)>,
    /// 購読した映像 track の packaging と CMAF Header の情報
    pub(super) video: Option<MediaTrackSetup>,
    /// 購読した音声 track の packaging と CMAF Header の情報
    pub(super) audio: Option<MediaTrackSetup>,
    /// SAP Type timeline の受信状態
    pub(super) sap_timeline_state: std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
    /// data stream の同時処理枠 (main ループと共有する)
    pub(super) stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
}

/// side session タスクの `tokio::select!` が返す「何が起きたか」
///
/// `MoqtClient` はタスクが 1 つだけ所有するため、`select!` の腕では `client` を借用する
/// future だけを待ち、結果を受けて `client` を使う処理は `select!` の外で行う。その
/// 受け渡しに使う。腕ごとに完了した事実だけを持ち、判定は select の後で行う。
pub(super) enum SideSessionStep {
    /// main ループから届いた再発行要求 (チャネルが閉じたら `None`)
    Command(Option<SideSessionCommand>),
    /// `MoqtClient::next_event` の結果
    Event(std::result::Result<Option<ClientEvent>, TransportError>),
    /// side session が data stream を受理した結果
    Accepted(std::result::Result<Option<transport::RecvStream>, TransportError>),
    /// side session の datagram 受信結果 (受信タスクが終了したら `None`)
    Datagrams(Option<std::result::Result<Vec<Vec<u8>>, TransportError>>),
    /// 100 ms 周期の tick
    Tick,
    /// side session で検出した書式違反による終了依頼
    Termination(SessionError),
}

/// 同一 URL の side session を起動する
///
/// 戻り値はタスクのハンドルと、追加の再発行要求を送るチャネルである。main ループは URL
/// ごとにこのチャネルを保持し、同じ URL への request 単位移行を 1 本の session に
/// 相乗りさせる。タスクは移行に成功した後も side session の受信を続けるため、main ループの
/// 終了時 (または control GOAWAY による session 移行の成功時) に abort する。
pub(super) fn spawn_side_session(
    task_monitor: &tokio_metrics::TaskMonitor,
    request: SideSessionRequest,
    shared: RequestMigrationShared,
    events: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::mpsc::Sender<SideSessionCommand>,
) {
    let connect_monitor = task_monitor.clone();
    let instrument_monitor = task_monitor.clone();
    let (command_tx, command_rx) = tokio::sync::mpsc::channel(SIDE_SESSION_COMMAND_CHANNEL_SIZE);
    let handle = tokio::spawn(instrument_monitor.instrument(async move {
        run_side_session(request, shared, connect_monitor, events, command_rx).await;
    }));
    (handle, command_tx)
}

/// side session の起動と要求の送信に使う main ループ側の状態
///
/// URL ごとの side session の管理 (slot とタスク) と、移行先へ接続するときの設定を
/// まとめる。side session を起動する経路と、既存の session へ要求を送る経路が同じ設定を
/// 使うため、引数で個別に渡さずここへ集約する。
pub(super) struct SideSessionRuntime<'a> {
    /// URL ごとの side session の slot
    pub(super) sessions: &'a mut HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク (main ループの終了時に abort する)
    pub(super) tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    /// タスクメトリクスの monitor
    pub(super) task_monitor: &'a tokio_metrics::TaskMonitor,
    /// 移行の進行を main ループへ通知するチャネル
    pub(super) events: &'a tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// 接続経路 (現在の接続と同じものを使う)
    pub(super) transport: Transport,
    /// TLS の CA 証明書パス (現在の接続と同じものを使う)
    pub(super) cert: Option<String>,
    /// 証明書検証をスキップするか (現在の接続と同じものを使う)
    pub(super) insecure: bool,
    /// Multipath QUIC の設定 (現在の接続と同じものを使う)
    pub(super) multipath: MultipathOptions,
}

/// side session へ渡す共有状態を main ループの状態から組み立てる
///
/// 世代は side session を起動する時点で決まるため、ここでは 0 を入れておき
/// [`dispatch_side_session_command`] が起動直前に実際の世代へ更新する。
pub(super) fn build_side_session_shared(state: &PipelineState) -> RequestMigrationShared {
    let PipelineState {
        frame_tx,
        audio_tx,
        catalog_tx,
        termination_tx,
        audio_decoder,
        video_decode_order,
        video_delivery_order,
        object_mode_video,
        display_backlog,
        group_switch,
        audio_catch_up,
        audio_delivery_order,
        last_received_locations,
        sap_timeline_state,
        audio_config_validated_generation,
        video,
        audio,
        pending_subgroups,
        recorder_sender,
        playback,
        video_codec,
        stream_media,
        audio_codec,
        audio_params,
        stream_slots,
        ..
    } = state;
    RequestMigrationShared {
        frame_tx: frame_tx.clone(),
        audio_tx: audio_tx.clone(),
        catalog_tx: catalog_tx.clone(),
        termination_tx: termination_tx.clone(),
        audio_decoder: audio_decoder.clone(),
        video_decode_order: std::sync::Arc::clone(video_decode_order),
        video_delivery_order: std::sync::Arc::clone(video_delivery_order),
        object_mode_video: std::sync::Arc::clone(object_mode_video),
        display_backlog: std::sync::Arc::clone(display_backlog),
        group_switch: std::sync::Arc::clone(group_switch),
        audio_catch_up: std::sync::Arc::clone(audio_catch_up),
        audio_delivery_order: std::sync::Arc::clone(audio_delivery_order),
        last_received_locations: std::sync::Arc::clone(last_received_locations),
        sap_timeline_state: std::sync::Arc::clone(sap_timeline_state),
        audio_config_validated_generation: std::sync::Arc::clone(audio_config_validated_generation),
        generation: 0,
        pending_subgroups: std::sync::Arc::clone(pending_subgroups),
        recorder: recorder_sender.clone(),
        playback: *playback,
        video_codec: video_codec.clone(),
        stream_media: std::sync::Arc::clone(stream_media),
        audio_codec: audio_codec.clone(),
        audio_params: *audio_params,
        video: video.clone(),
        audio: audio.clone(),
        stream_slots: std::sync::Arc::clone(stream_slots),
    }
}

/// side session を開始して main ループの slot に登録する
///
/// 世代は side session の識別子として使う。main ループは side session を起動するたびに
/// 新しい世代を払い出す。
pub(super) fn start_side_session(
    runtime: &mut SideSessionRuntime<'_>,
    url: ServerUrl,
    initial: SideSessionCommand,
    shared: RequestMigrationShared,
) {
    let key = side_session_url_key(&url);
    let deadline = initial.deadline();
    let generation = shared.generation;
    tracing::info!(
        "Starting a request migration side session: url={}, request={}",
        side_session_url_display(&key),
        initial.describe(),
    );
    let (handle, commands) = spawn_side_session(
        runtime.task_monitor,
        SideSessionRequest {
            url,
            transport: runtime.transport,
            cert: runtime.cert.clone(),
            insecure: runtime.insecure,
            multipath: runtime.multipath.clone(),
            deadline,
            initial,
        },
        shared,
        runtime.events.clone(),
    );
    runtime.tasks.push(handle);
    runtime.sessions.insert(
        key,
        SideSessionSlot {
            commands,
            state: SideSessionState::Connecting,
            generation,
        },
    );
}

/// request 単位移行の要求を、URL ごとの side session へ送る
///
/// 同じ URL の side session があればその session に相乗りさせる。無ければ新しい side
/// session を起動する。既存の slot のタスクが既に終了していた場合 (送信に失敗した場合) は、
/// `Ended` の到着を待たずに slot を捨てて新しい session を起動し、要求をやり直す。
///
/// side session を起動するときだけ、世代を 1 つ進めてから `build_shared` で共有状態を
/// 組み立てる。Audio Config の検証済み世代と比べる世代は session ごとに新しくする必要が
/// あるため、相乗りする場合は現在の世代を消費しない。
pub(super) async fn dispatch_side_session_command(
    runtime: &mut SideSessionRuntime<'_>,
    url: ServerUrl,
    command: SideSessionCommand,
    session_generation: &mut u64,
    mut shared: RequestMigrationShared,
) {
    let key = side_session_url_key(&url);
    if let Some(slot) = runtime.sessions.get_mut(&key) {
        tracing::info!(
            "Sharing the request migration side session: url={}, state={:?}, request={}",
            side_session_url_display(&key),
            slot.state,
            command.describe(),
        );
        if let Err(tokio::sync::mpsc::error::SendError(command)) = slot.commands.send(command).await
        {
            // side session のタスクは終了済みである。Ended の到着を待たずに slot を捨て、
            // 新しい session で要求をやり直す
            tracing::debug!(
                "Replacing a closed request migration side session: url={}",
                side_session_url_display(&key)
            );
            runtime.sessions.remove(&key);
            *session_generation = session_generation.saturating_add(1);
            shared.generation = *session_generation;
            start_side_session(runtime, url, command, shared);
        }
        return;
    }
    *session_generation = session_generation.saturating_add(1);
    shared.generation = *session_generation;
    start_side_session(runtime, url, command, shared);
}

/// 再発行の失敗を `Failed` として main ループへ送る
pub(super) async fn send_migration_failed(
    events: &tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    url: &str,
    command: &SideSessionCommand,
    reason: &str,
) {
    // main ループが先に終了した場合だけ送信に失敗する。その結果は誰も読まないため無視する
    let _ = events
        .send(RequestMigrationEvent::Failed {
            url: url.to_string(),
            request: command.migrated_request(),
            old_request_id: command.old_request_id(),
            reason: reason.to_string(),
        })
        .await;
}

/// 終了した side session に残っている要求を `Failed` として main ループへ返す
///
/// `Ended` を先に送ると main ループは同じ URL の slot を捨てる。slot の送信側が drop される
/// までチャネルに届いた要求を回収し、再発行されないまま黙って失われる要求を無くす。
pub(super) async fn drain_failed_side_session_commands(
    events: &tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    url: &str,
    reason: &str,
    commands: &mut tokio::sync::mpsc::Receiver<SideSessionCommand>,
) {
    while let Some(command) = commands.recv().await {
        send_migration_failed(events, url, &command, reason).await;
    }
}

/// side session で再発行した要求を反映する状態
pub(super) struct SideSessionReissueState<'a> {
    /// 再発行した購読の Track Alias を足す表
    pub(super) track_map: &'a mut HashMap<u64, TrackSubscription>,
    /// 再発行した購読の Request ID を足す表
    pub(super) subscription_requests: &'a mut HashMap<u64, TrackKind>,
    /// 再発行に伴う FETCH の配送先
    pub(super) fetch_targets: &'a SharedFetchTargets,
    /// SAP Type timeline の受信状態 (Track Property の MSF_COMPRESSION 更新に使う)
    pub(super) sap_timeline_state: &'a std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
    /// 再発行した catalog 購読の MSF_COMPRESSION
    pub(super) catalog_compression: &'a mut Option<MsfCompression>,
}

/// side session で 1 件の再発行要求を処理する
///
/// 成功したら `Migrated` を、失敗したら `Failed` を main ループへ送る。1 件の要求の失敗は
/// side session 全体の失敗ではないため、処理を続ける (session 全体の失敗は接続失敗と受信
/// ループの終了で扱う)。戻り値が `false` になるのは、main ループが先に終了してイベントを
/// 送れなかった場合だけである。
pub(super) async fn reissue_on_side_session(
    client: &mut MoqtClient,
    events: &tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    url: &str,
    command: &SideSessionCommand,
    state: &mut SideSessionReissueState<'_>,
) -> bool {
    let url_display = side_session_url_display(url);
    let remaining = command.deadline().remaining();
    if remaining.is_zero() {
        send_migration_failed(
            events,
            url,
            command,
            "the migration deadline expired before re-issuing the request",
        )
        .await;
        return true;
    }
    match command {
        SideSessionCommand::Reissue {
            kind,
            old_request_id,
            plan,
            last_locations,
            ..
        } => {
            // 旧 request の終端は main ループが `stop_sending` で行うため、STOP_SENDING は
            // 送らない
            // この side session には既に移行済みの track があるため、追加の再発行の応答待ちで
            // 受信ループを長時間止めない。control GOAWAY 移行の 1 回の再購読と同じ上限を使う
            let wait = remaining.min(MIGRATION_RESUBSCRIBE_TIMEOUT);
            let reissued = match tokio::time::timeout(
                wait,
                reissue_request(client, *kind, *old_request_id, plan, last_locations, false),
            )
            .await
            {
                Ok(Ok(reissued)) => reissued,
                Ok(Err(e)) => {
                    let reason = format!("failed to re-issue the request on the new session: {e}");
                    send_migration_failed(events, url, command, &reason).await;
                    return true;
                }
                Err(_) => {
                    let reason =
                        "the request re-issue did not complete within the migration timeout";
                    send_migration_failed(events, url, command, reason).await;
                    return true;
                }
            };
            // 再発行した購読の Track Alias は peer が決めるため、受信中の stream と以後の
            // data stream の両方で解決できるよう、この side session の表へ足す
            if *kind == TrackKind::Catalog {
                match catalog_track_compression(&reissued.subscription.track_properties) {
                    Ok(compression) => *state.catalog_compression = compression,
                    Err(e) => {
                        // 未サポートの圧縮方式では catalog payload を処理してはならない
                        // (draft-ietf-moq-msf-02 §12.1.1)。再発行を失敗として main loop へ返す
                        let reason = format!(
                            "failed to read MSF_COMPRESSION for the re-issued catalog subscription on the side session: {e}"
                        );
                        send_migration_failed(events, url, command, &reason).await;
                        return true;
                    }
                }
            }
            insert_track_subscription(state.track_map, reissued.subscription.track_alias, *kind);
            state
                .subscription_requests
                .insert(reissued.subscription.request_id, *kind);
            if *kind == TrackKind::SapTimeline {
                match catalog_track_compression(&reissued.subscription.track_properties) {
                    Ok(compression) => state
                        .sap_timeline_state
                        .lock()
                        .expect("SAP timeline state lock must not be poisoned")
                        .set_compression(compression),
                    Err(e) => tracing::warn!(
                        "Failed to read MSF_COMPRESSION for the re-issued SAP type timeline subscription on the side session; keeping the previous compression: {e}"
                    ),
                }
            }
            // 再発行に伴って発行した FETCH (catalog の fill と映像の直近 Group) の応答を
            // この side session で配送できるよう、Request ID を対応表へ足す
            lock_fetch_targets(state.fetch_targets).extend(reissued.fetch_targets);
            tracing::info!(
                "Re-issued the request on the request migration side session: url={url_display}, \
                 kind={kind:?}, old_request_id={old_request_id}, new_request_id={}, \
                 alias={}, filter_start={:?}",
                reissued.subscription.request_id,
                reissued.subscription.track_alias,
                last_locations.get(*kind),
            );
            if events
                .send(RequestMigrationEvent::Migrated {
                    url: url.to_string(),
                    request: MigratedRequest::Subscribe(*kind),
                    old_request_id: *old_request_id,
                    new_request_id: reissued.subscription.request_id,
                })
                .await
                .is_err()
            {
                return false;
            }
            true
        }
        SideSessionCommand::ReissueFetch {
            old_request_id,
            target,
            parameters,
            ..
        } => {
            // 旧 request の終端は main ループが `stop_sending` で行うため、STOP_SENDING は
            // 送らない
            match tokio::time::timeout(
                remaining,
                reissue_fetch(client, *old_request_id, target, parameters, false),
            )
            .await
            {
                Ok(Ok(new_request_id)) => {
                    // 応答 data stream を配送できるよう、新しい Request ID をこの side
                    // session の対応表へ足す
                    lock_fetch_targets(state.fetch_targets)
                        .insert(new_request_id, FetchTarget::Video);
                    tracing::info!(
                        "Re-issued the media FETCH on the request migration side session: \
                         url={url_display}, old_request_id={old_request_id}, \
                         new_request_id={new_request_id}, namespace={}, track={}",
                        serialize_namespace(&target.namespace),
                        serialize_track_name(&target.track_name),
                    );
                    if events
                        .send(RequestMigrationEvent::Migrated {
                            url: url.to_string(),
                            request: MigratedRequest::Fetch,
                            old_request_id: *old_request_id,
                            new_request_id,
                        })
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                Ok(Err(e)) => {
                    let reason = format!("failed to re-issue the FETCH on the new session: {e}");
                    send_migration_failed(events, url, command, &reason).await;
                }
                Err(_) => {
                    let reason =
                        "the FETCH re-issue did not complete within the migration deadline";
                    send_migration_failed(events, url, command, reason).await;
                }
            }
            true
        }
    }
}

/// side session の本体
///
/// 次の順に進む。
///
/// 1. 移行先の session を [`tokio_moq::connect_with_retry`] で確立する。接続の設定・
///    接続は期限まで指数的に再試行する。接続に失敗した場合は、処理待ちの要求をすべて
///    `Failed` として main ループへ返す。
/// 2. main ループと同じタイムアウトを設定する。
/// 3. 最初の要求を [`reissue_on_side_session`] で再発行し、続く要求をチャネルから受けて
///    同じ session で再発行する。
/// 4. side session の受信ループを回す。session イベントの転送、data stream の処理、音声
///    datagram の配送、100 ms 周期の tick を行う。
///
/// `MoqtClient` をこのタスクが 1 つだけ所有するため、`tokio::select!` の腕では「何が
/// 起きたか」だけを返し、`client` を使う処理は `select!` の外で行う。
///
/// 期限 ([`MigrationDeadline`]) は GOAWAY の Timeout から作る。期限内に接続と再発行を
/// 終えられなければ `Failed` を送る。移行に成功した後の期限は、旧 session を peer が閉じる
/// 時刻であり、side session の寿命ではないため `Failed` にしない。
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は draft 由来の仕様であり、将来変更され
/// うる。
pub(super) async fn run_side_session(
    request: SideSessionRequest,
    shared: RequestMigrationShared,
    task_monitor: tokio_metrics::TaskMonitor,
    events: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    mut commands: tokio::sync::mpsc::Receiver<SideSessionCommand>,
) {
    let url = side_session_url_key(&request.url);
    // catalog の変数置換には side session 自身の URL の fragment を使う。
    // main loop の PipelineState.url は main session の URL のままである。
    let catalog_fragment_text = catalog_fragment(&request.url);
    // ログには userinfo を除いた表示用の値を使う。`url` はイベントの照合に使うキーである
    let url_display = side_session_url_display(&url);
    let generation = shared.generation;

    // 1. 移行先の session を確立する
    //
    // 接続の失敗は connect_with_retry が期限内で再試行済みであるため、ここでは再試行しない
    // (同じ設定で失敗し続けるだけになる)。認可トークンの引き継ぎは migration_target が
    // 済ませている (同一 origin のときだけ引き継ぐ)。
    let params = tokio_moq::ConnectParams {
        url: &request.url,
        transport: request.transport,
        cert: request.cert.as_deref(),
        insecure: request.insecure,
        impl_name: "moq-sub",
        max_filter_ranges: None,
        // subscriber は WebTransport 経路で datagram を継続受信する
        receive_datagrams: true,
        // subscriber は datagram を送らない
        datagram_max_size: None,
        multipath: request.multipath.clone(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let (mut client, mut recv_acceptor) = match tokio_moq::connect_with_retry(
        &params,
        request.deadline,
        RetryPolicy::default(),
        &task_monitor,
    )
    .await
    {
        Ok(connected) => connected,
        Err(e) => {
            let reason = format!("failed to connect to the migration target: {e}");
            send_migration_failed(&events, &url, &request.initial, &reason).await;
            // Ended を先に送って main ループへ slot を捨てさせる。続けてチャネルに残った
            // 要求を回収し、接続の失敗で再発行できなかった要求をすべて報告する
            let _ = events
                .send(RequestMigrationEvent::Ended {
                    url: url.clone(),
                    generation,
                    reason: reason.clone(),
                })
                .await;
            drain_failed_side_session_commands(&events, &url, &reason, &mut commands).await;
            return;
        }
    };

    // 2. main ループと同じタイムアウトを設定する
    client.set_control_message_timeout_ms(Some(30000));
    client.set_data_stream_timeout_ms(Some(30000));

    // 3. side session の受信状態
    //
    // 移行した購読の Track Alias は peer が決めるため、再発行のたびにこの表へ足す。
    // stream task は spawn した時点の表を複製して使う (main ループと同じ)。
    let mut track_map: HashMap<u64, TrackSubscription> = HashMap::new();
    // 移行した購読の Request ID → track 種別。side session で観測した PUBLISH_DONE などを
    // main ループの track に結び付ける
    let mut subscription_requests: HashMap<u64, TrackKind> = HashMap::new();
    // FETCH 応答の配送先。ReissueFetch のたびに新しい Request ID を足す
    let fetch_targets: SharedFetchTargets =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    let sap_timeline_state = std::sync::Arc::clone(&shared.sap_timeline_state);
    let mut catalog_compression: Option<MsfCompression> = None;
    let reissued = {
        let mut state = SideSessionReissueState {
            track_map: &mut track_map,
            subscription_requests: &mut subscription_requests,
            fetch_targets: &fetch_targets,
            sap_timeline_state: &sap_timeline_state,
            catalog_compression: &mut catalog_compression,
        };
        reissue_on_side_session(&mut client, &events, &url, &request.initial, &mut state).await
    };
    if !reissued {
        // main ループが先に終了した。side session はこのタスクの終了で閉じる
        return;
    }

    // 4. side session の受信ループ
    //
    // tick の周期は main ループと同じ 100 ms にする。`MoqtClient` の tick は session の
    // タイマー (control message timeout / data stream timeout / GOAWAY deadline) を進める
    // ため、ここが止まると side session の進行も止まる。
    //
    // side session の stream task が検出した書式違反は、この side session を閉じる。
    // main session の終了依頼チャネルへ流すと、違反していない main session を閉じてしまう
    let (side_termination_tx, mut side_termination_rx) =
        tokio::sync::mpsc::channel::<SessionError>(1);
    let mut tick_interval = tokio::time::interval(std::time::Duration::from_millis(100));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let data_plane = client.data_plane();
    // datagram の受信には handle を直接使う (client を借用しないため select の腕に置ける)
    let handle = client.handle();
    // datagram の受信は専用タスクへ分ける。100 ms の tick と同じ `select!` で
    // `handle.recv_datagrams()` を待つと、tick のたびに future が捨てられ、datagram の
    // 受信を待ち直すことになる。
    //
    // side session に音声の購読が相乗りすることがあるため、移行対象の種別によらず受ける
    // (音声の購読が無ければ `plan_datagram` が配送先なしとして捨てる)
    let (datagram_tx, mut datagram_rx) =
        tokio::sync::mpsc::channel::<std::result::Result<Vec<Vec<u8>>, TransportError>>(8);
    let datagram_task = tokio::spawn(async move {
        loop {
            match handle.recv_datagrams().await {
                Ok(batch) => {
                    // WebTransport の受信はバッファが空でも即座に空のバッチを返す。
                    // 空バッチを送ると consumer が 10 ms sleep を繰り返し、実際の
                    // datagram の配送が遅れるため、ここで休めてから次回へ進む
                    if batch.is_empty() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        continue;
                    }
                    if datagram_tx.send(Ok(batch)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = datagram_tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });
    let mut join_set = tokio::task::JoinSet::new();
    let mut pending_streams: std::collections::VecDeque<transport::RecvStream> =
        std::collections::VecDeque::new();
    let mut stream_num: u64 = 0;
    // メディアとして扱えないトラックの datagram を 1 回だけ記録するための alias
    let mut unsupported_aliases: HashSet<u64> = HashSet::new();
    // LOCMAF の track の datagram を 1 回だけ記録するための alias
    let mut locmaf_aliases: HashSet<u64> = HashSet::new();
    // cmaf 音声の object モードで無視した datagram を 1 回だけ記録するための alias
    let mut cmaf_audio_object_mode_aliases: HashSet<u64> = HashSet::new();
    // cmaf の音声 Object を demux する受信状態。side session ごとに demuxer を clone し、
    // main ループの datagram タスクと同じ規則で sample を取り出す
    let mut cmaf_audio = shared
        .audio
        .as_ref()
        .filter(|setup| setup.is_cmaf())
        .and_then(|setup| setup.init())
        .map(|track| CmafObjectReceiver::new(std::sync::Arc::clone(track)));
    // main ループからの要求チャネルが閉じたか。閉じても移行済みの request の受信は続ける
    let mut commands_open = true;
    // side session を抜けた理由。`break 'receive` のすべての経路で代入する
    let end_reason: String;
    'receive: loop {
        // 空いた枠のぶんだけ待機中の stream を処理へ回す。permit は使った分だけ取るので、
        // 枠が無いときは 1 つも取らずにすぐ抜ける (main ループと同じ手順)
        while let Ok(permit) = std::sync::Arc::clone(&shared.stream_slots).try_acquire_owned() {
            let Some(stream) = pending_streams.pop_front() else {
                // 枠を余分に取ってしまったので返す
                drop(permit);
                break;
            };
            stream_num += 1;
            spawn_stream_task(
                &mut join_set,
                &task_monitor,
                stream,
                permit,
                &shared.stream_slots,
                StreamTaskContext {
                    data_plane: data_plane.clone(),
                    track_map: track_map.clone(),
                    fetch_targets: std::sync::Arc::clone(&fetch_targets),
                    video_codec: shared.video_codec.clone(),
                    audio_codec: shared.audio_codec.clone(),
                    media: std::sync::Arc::clone(&shared.stream_media),
                    audio_params: shared.audio_params,
                    frame_tx: shared.frame_tx.clone(),
                    audio_tx: shared.audio_tx.clone(),
                    stream_num,
                    display_backlog: std::sync::Arc::clone(&shared.display_backlog),
                    video_decode_order: std::sync::Arc::clone(&shared.video_decode_order),
                    video_delivery_order: std::sync::Arc::clone(&shared.video_delivery_order),
                    object_mode_video: std::sync::Arc::clone(&shared.object_mode_video),
                    group_switch: GroupSwitchHandle::new(std::sync::Arc::clone(
                        &shared.group_switch,
                    )),
                    audio_decoder: shared.audio_decoder.clone(),
                    audio_config_validated_generation: std::sync::Arc::clone(
                        &shared.audio_config_validated_generation,
                    ),
                    session_generation: shared.generation,
                    audio_catch_up: std::sync::Arc::clone(&shared.audio_catch_up),
                    audio_delivery_order: std::sync::Arc::clone(&shared.audio_delivery_order),
                    last_received_locations: std::sync::Arc::clone(&shared.last_received_locations),
                    termination_tx: side_termination_tx.clone(),
                    catalog_tx: shared.catalog_tx.clone(),
                    catalog_compression,
                    catalog_fragment: catalog_fragment_text.clone(),
                    pending_subgroups: std::sync::Arc::clone(&shared.pending_subgroups),
                    playback: shared.playback,
                    recorder: shared.recorder.clone(),
                    video: shared.video.clone(),
                    audio: shared.audio.clone(),
                    sap_timeline_state: std::sync::Arc::clone(&shared.sap_timeline_state),
                },
            );
        }

        // 水が多すぎるときは accept を止める。select の分岐に入らなければ接続が stream を
        // 保持する (main ループと同じ)
        let accepting = pending_streams.len() < MAX_CONCURRENT_STREAMS * 4;

        let step = tokio::select! {
            command = commands.recv(), if commands_open => SideSessionStep::Command(command),
            event = client.next_event() => SideSessionStep::Event(event),
            accepted = recv_acceptor.accept_recv_stream(), if accepting => {
                SideSessionStep::Accepted(accepted)
            }
            received = datagram_rx.recv() => SideSessionStep::Datagrams(received),
            termination = side_termination_rx.recv() => match termination {
                Some(termination) => SideSessionStep::Termination(termination),
                None => {
                    end_reason = "the side session termination channel closed".to_string();
                    break 'receive;
                }
            },
            _ = tick_interval.tick() => SideSessionStep::Tick,
        };
        match step {
            SideSessionStep::Command(Some(command)) => {
                let reissued = {
                    let mut state = SideSessionReissueState {
                        track_map: &mut track_map,
                        subscription_requests: &mut subscription_requests,
                        fetch_targets: &fetch_targets,
                        sap_timeline_state: &sap_timeline_state,
                        catalog_compression: &mut catalog_compression,
                    };
                    reissue_on_side_session(&mut client, &events, &url, &command, &mut state).await
                };
                if !reissued {
                    // main ループが先に終了した。side session はこのタスクの終了で閉じる
                    end_reason = "the main loop stopped receiving side session events".to_string();
                    break 'receive;
                }
            }
            SideSessionStep::Command(None) => {
                // main ループが slot を捨てた。移行済みの request の受信は続ける
                commands_open = false;
            }
            SideSessionStep::Event(received) => match received {
                Ok(Some(ClientEvent::Session(event))) => {
                    // PUBLISH_DONE / REQUEST_ERROR は移行した購読の Request ID で届くため、
                    // 対象の track 種別をここで解決して main ループへ渡す
                    let kind = match &event {
                        SessionEvent::PublishDoneReceived { request_id, .. }
                        | SessionEvent::RequestErrorReceived { request_id, .. } => {
                            subscription_requests.get(request_id).copied()
                        }
                        _ => None,
                    };
                    // REQUEST_ERROR で拒否された FETCH は応答 stream が届かないため、
                    // 配送先の対応表から外す
                    if let SessionEvent::RequestErrorReceived { request_id, .. } = &event {
                        let mut targets = lock_fetch_targets(&fetch_targets);
                        if matches!(targets.get(request_id), Some(FetchTarget::Video)) {
                            targets.remove(request_id);
                            tracing::debug!(
                                "Removed a rejected FETCH from the side session fetch targets: \
                                 request_id={request_id}"
                            );
                        }
                    }
                    // PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close は main ループへ渡す。
                    // main ループが先に終了した場合は移行結果を読む者がいないため、
                    // side session の受信を終える
                    if events
                        .send(RequestMigrationEvent::SessionEvent {
                            url: url.clone(),
                            kind,
                            event,
                        })
                        .await
                        .is_err()
                    {
                        end_reason =
                            "the main loop stopped receiving side session events".to_string();
                        break 'receive;
                    }
                }
                // side session では main ループと同じく peer request を処理しない。応答を
                // 返さないと peer の control message timeout を招くため拒否する
                Ok(Some(ClientEvent::Request(request))) => {
                    let (code, reason) = request_rejection(&request.message);
                    tracing::warn!(
                        "Rejecting unexpected peer request on the request migration side session: \
                         request_id={} code={code:#x}",
                        request.request_id
                    );
                    if let Err(e) = client
                        .send_request_error(request.request_id, code, reason)
                        .await
                    {
                        tracing::warn!(
                            "Failed to reject a peer request on the request migration side session: {e}"
                        );
                        end_reason =
                            "failed to reject a peer request on the side session".to_string();
                        break 'receive;
                    }
                }
                // REQUEST_UPDATE は必ず 1 通の REQUEST_OK / REQUEST_ERROR で応答する MUST
                Ok(Some(ClientEvent::RequestUpdate(update))) => {
                    tracing::info!(
                        "Received REQUEST_UPDATE on the request migration side session: \
                         request_id={}",
                        update.request_id
                    );
                    if let Err(e) = client.send_request_ok(update.request_id).await {
                        tracing::warn!(
                            "Failed to send REQUEST_OK on the request migration side session: {e}"
                        );
                        end_reason = "failed to answer a peer request update on the side session"
                            .to_string();
                        break 'receive;
                    }
                }
                Ok(None) => {
                    end_reason = "the side session ended".to_string();
                    break 'receive;
                }
                Err(e) => {
                    end_reason = format!("the side session event loop failed: {e}");
                    break 'receive;
                }
            },
            SideSessionStep::Accepted(received) => match received {
                Ok(Some(stream)) => pending_streams.push_back(stream),
                Ok(None) => {
                    end_reason = "no more data streams on the side session".to_string();
                    break 'receive;
                }
                Err(e) => {
                    // セッション終了と接続クローズは期待される終了であるため info に揃える
                    if matches!(e, TransportError::ConnectionClosed) {
                        tracing::info!("Request migration side session closed by transport: {e}");
                    } else {
                        tracing::warn!(
                            "Failed to accept a data stream on the request migration side session: {e}"
                        );
                    }
                    end_reason = format!("failed to accept a data stream on the side session: {e}");
                    break 'receive;
                }
            },
            SideSessionStep::Datagrams(None) => {
                // datagram 受信タスクが終了した (side session の終了など)
                end_reason = "the datagram receive task ended".to_string();
                break 'receive;
            }
            SideSessionStep::Datagrams(Some(received)) => match received {
                Ok(datagrams) => {
                    let batch_len = datagrams.len();
                    for raw in datagrams {
                        // type 分岐と wire の書式検証は Session が行う (main ループと同じ)
                        let acceptance = match data_plane.recv_datagram(&raw) {
                            Ok(acceptance) => acceptance,
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to process a datagram on the request migration side \
                                     session: {e}"
                                );
                                continue;
                            }
                        };
                        let DatagramAcceptance::Object(TrackDataAcceptance::Accepted) = acceptance
                        else {
                            continue;
                        };
                        match plan_datagram(
                            &raw,
                            &track_map,
                            shared.video.as_ref().map(|setup| setup.packaging),
                            shared.audio.as_ref().map(|setup| setup.packaging),
                            shared
                                .audio
                                .as_ref()
                                .is_some_and(MediaTrackSetup::is_audio_object_mode),
                        ) {
                            DatagramAction::DeliverAudio { datagram, payload } => {
                                // 音声の配送経路は main ループの datagram タスクと同じ状態を
                                // 共有する。session の世代は side session のものを渡す
                                let delivery = AudioDelivery {
                                    audio_tx: &shared.audio_tx,
                                    audio_config_validated_generation: &shared
                                        .audio_config_validated_generation,
                                    session_generation: shared.generation,
                                    codec: shared
                                        .audio_codec
                                        .as_deref()
                                        .map_or(AudioCodecKind::Other, AudioCodecKind::from_codec),
                                    catalog_sample_rate: shared
                                        .audio_params
                                        .map_or(0, |(sample_rate, _)| sample_rate),
                                    catalog_channels: shared
                                        .audio_params
                                        .map_or(0, |(_, channels)| channels),
                                    recorder: shared.recorder.as_ref(),
                                    termination_tx: &shared.termination_tx,
                                    catch_up: shared.audio_catch_up.as_ref(),
                                    delivery_order: shared.audio_delivery_order.as_ref(),
                                };
                                // デコーダは購読で 1 つを共有する (main ループと同じ)
                                let mut decoder = match shared.audio_decoder.as_ref() {
                                    Some(decoder) => Some(decoder.lock().await),
                                    None => None,
                                };
                                // 移行後の再購読で使う「最後に受信した位置」を記録する
                                let location = datagram_object_location(&datagram);
                                record_last_location(
                                    &shared.last_received_locations,
                                    TrackKind::Audio,
                                    location,
                                );
                                if !delivery
                                    .deliver_slice(
                                        Some(location),
                                        datagram.properties_data.as_deref(),
                                        payload,
                                        decoder.as_deref_mut(),
                                    )
                                    .await
                                {
                                    // LOC Properties の書式違反でセッション終了を依頼したか、
                                    // 再生側が終了した。main ループの終了経路に任せる
                                    end_reason = "the audio delivery requested the session to stop"
                                        .to_string();
                                    break 'receive;
                                }
                            }
                            // 移行対象が音声でない side session では、他の alias の datagram は
                            // 届かない。届いた場合は 1 回だけ記録する
                            DatagramAction::Unsupported { track_alias } => {
                                if unsupported_aliases.insert(track_alias) {
                                    tracing::warn!(
                                        "Ignoring media delivered as a datagram on an unsupported \
                                         track of the request migration side session: \
                                         alias={track_alias}"
                                    );
                                }
                            }
                            DatagramAction::Locmaf { track_alias } => {
                                if locmaf_aliases.insert(track_alias) {
                                    tracing::warn!(
                                        "Ignoring a LOCMAF object delivered as a datagram on the \
                                         request migration side session: LOCMAF requires stream \
                                         delivery (alias={track_alias})"
                                    );
                                }
                            }
                            DatagramAction::CmafAudio { datagram, payload } => {
                                // side session の音声も main ループの datagram タスクと同じ
                                // 配送状態を共有する。session の世代は side session のものを渡す
                                let delivery = AudioDelivery {
                                    audio_tx: &shared.audio_tx,
                                    audio_config_validated_generation: &shared
                                        .audio_config_validated_generation,
                                    session_generation: shared.generation,
                                    codec: shared
                                        .audio_codec
                                        .as_deref()
                                        .map_or(AudioCodecKind::Other, AudioCodecKind::from_codec),
                                    catalog_sample_rate: shared
                                        .audio_params
                                        .map_or(0, |(sample_rate, _)| sample_rate),
                                    catalog_channels: shared
                                        .audio_params
                                        .map_or(0, |(_, channels)| channels),
                                    recorder: shared.recorder.as_ref(),
                                    termination_tx: &shared.termination_tx,
                                    catch_up: shared.audio_catch_up.as_ref(),
                                    delivery_order: shared.audio_delivery_order.as_ref(),
                                };
                                let Some(receiver) = cmaf_audio.as_mut() else {
                                    continue;
                                };
                                let mut decoder = match shared.audio_decoder.as_ref() {
                                    Some(decoder) => Some(decoder.lock().await),
                                    None => None,
                                };
                                let location = datagram_object_location(&datagram);
                                record_last_location(
                                    &shared.last_received_locations,
                                    TrackKind::Audio,
                                    location,
                                );
                                let unsupported = shared
                                    .audio
                                    .as_ref()
                                    .and_then(|setup| setup.unsupported.as_deref());
                                let prft = shared
                                    .audio
                                    .as_ref()
                                    .and_then(|setup| setup.prft())
                                    .map(|state| state.as_ref())
                                    .expect("the cmaf audio track carries the prft state");
                                // CMAF 音声 datagram は draft-ietf-moq-cmsf-02 §3.5 でこの版の
                                // 配送が定義されない互換経路である。ドラフト改定で扱いが
                                // 変わる可能性がある。payload を Bytes にして
                                // accept_object_bytes へ渡す。
                                if !deliver_cmaf_audio_object(
                                    location,
                                    &Bytes::copy_from_slice(payload),
                                    CmafAudioReceiver {
                                        receiver,
                                        unsupported,
                                        prft,
                                        decryption: shared
                                            .audio
                                            .as_ref()
                                            .and_then(|setup| setup.decryption()),
                                    },
                                    &delivery,
                                    decoder.as_deref_mut(),
                                )
                                .await
                                {
                                    end_reason =
                                        "the cmaf audio delivery requested the session to stop"
                                            .to_string();
                                    break 'receive;
                                }
                            }
                            DatagramAction::CmafAudioObjectMode { track_alias } => {
                                if cmaf_audio_object_mode_aliases.insert(track_alias) {
                                    tracing::warn!(
                                        "Ignoring a cmaf audio object delivered as a datagram on the request migration side session while streamMapping=object (alias={track_alias})"
                                    );
                                }
                            }
                            DatagramAction::Defer { .. } => {}
                            DatagramAction::Ignore => {}
                        }
                    }
                    // 空のバッチのときだけ受信ループを休める (main ループと同じ)
                    if should_sleep_after_datagram_batch(batch_len) {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }
                Err(e) => {
                    if matches!(e, TransportError::ConnectionClosed) {
                        tracing::info!(
                            "Request migration side session datagram receive stopped: {e}"
                        );
                    } else {
                        tracing::warn!(
                            "Request migration side session datagram receive error: {e}"
                        );
                    }
                    end_reason = format!("the side session datagram receive failed: {e}");
                    break 'receive;
                }
            },
            SideSessionStep::Tick => {
                // main ループと同じく、session のタイマーを進める
                client.tick_now();
            }
            SideSessionStep::Termination(termination) => {
                // side session で見つけた書式違反は side session を閉じる
                close_session(&mut client, termination).await;
                end_reason =
                    "the side session was closed after a data stream format violation".to_string();
                break 'receive;
            }
        }
    }
    // datagram の受信タスクを止める。join_set が drop され、side session の stream task も
    // 打ち切られる
    datagram_task.abort();
    let _ = datagram_task.await;
    tracing::info!(
        "The request migration side session ended: url={url_display}, reason={end_reason}"
    );
    // 移行済みの request は配送されなくなる。main ループへ終了を伝えて slot を捨てさせる
    let _ = events
        .send(RequestMigrationEvent::Ended {
            url: url.clone(),
            generation,
            reason: end_reason.clone(),
        })
        .await;
    // Ended の処理で slot が捨てられるまでに届いた要求も、再発行されないまま失われないよう
    // 失敗として返す
    drain_failed_side_session_commands(&events, &url, &end_reason, &mut commands).await;
}
