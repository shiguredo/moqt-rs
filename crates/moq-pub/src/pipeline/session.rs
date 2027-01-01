//! publisher session の接続・PUBLISH・終了処理

use super::*;

/// 確立済みの publisher session
///
/// SETUP の交換と映像 / 音声 / SAP Type timeline / カタログの PUBLISH、必要なら
/// PUBLISH_NAMESPACE まで終えた状態である。初回接続と GOAWAY 後の
/// 移行の双方がこの値を作り、main ループが 1 箇所で参照先を差し替える。
pub(super) struct PublisherSession {
    /// MOQT クライアント
    pub(super) client: MoqtClient,
    /// data plane 通知用ハンドル
    pub(super) data_plane: DataPlaneHandle,
    /// 映像 PUBLISH の request id (映像を配信しない場合は `None`)
    pub(super) video_request_id: Option<u64>,
    /// 音声 PUBLISH の request id (音声を配信しない場合は `None`)
    pub(super) audio_request_id: Option<u64>,
    /// SAP Type timeline PUBLISH の request id (`--sap-timeline` が無効な場合は `None`)
    pub(super) sap_timeline_request_id: Option<u64>,
    /// カタログ PUBLISH の request id
    pub(super) catalog_request_id: u64,
    /// PUBLISH_NAMESPACE の request id (告知しない場合は `None`)
    pub(super) namespace_request_id: Option<u64>,
}

/// `publish_all_tracks` が確立した request の一覧
pub(super) struct PublishedTracks {
    /// 映像 PUBLISH の request id (映像を配信しない場合は `None`)
    pub(super) video: Option<u64>,
    /// 音声 PUBLISH の request id (音声を配信しない場合は `None`)
    pub(super) audio: Option<u64>,
    /// SAP Type timeline PUBLISH の request id (`--sap-timeline` が無効な場合は `None`)
    pub(super) sap_timeline: Option<u64>,
    /// カタログ PUBLISH の request id
    pub(super) catalog: u64,
    /// PUBLISH_NAMESPACE の request id (告知しない場合は `None`)
    pub(super) namespace: Option<u64>,
}

/// TRACK_PROPERTY_FILTER を含む Range Filter の総数上限
///
/// 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS / FETCH に対する Range 総数の上限であり、
/// 1 フィルタあたりの上限ではない。
const MAX_FILTER_RANGES: u64 = 16;

/// 接続に使う設定を組み立てる
///
/// 初回接続と GOAWAY 後の移行で同じ値を使う。publisher は datagram を受信しない。
pub(super) fn publisher_connect_params<'a>(
    config: &'a Config,
    url: &'a ServerUrl,
) -> ConnectParams<'a> {
    ConnectParams {
        url,
        transport: config.transport,
        cert: config.cert.as_deref(),
        insecure: config.insecure,
        impl_name: "moq-pub",
        max_filter_ranges: Some(MAX_FILTER_RANGES),
        // publisher は datagram を受信しない
        receive_datagrams: false,
        // QMux 経路で音声の OBJECT_DATAGRAM がピアの上限に収まるかを確立時に確認する。
        // datagram を送らない設定では確認しない (`--datagram-max-size` が使われないため)
        datagram_max_size: (config.audio_enabled && config.audio_datagram)
            .then_some(config.datagram_max_size),
        multipath: config.multipath.clone(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    }
}

/// 確立直後の client に publisher 用のタイムアウトを設定する
///
/// 接続経路によらず同じ値を使う。応答待ちの内部ループは `tick_now` で期限を進めるため、
/// 応答を返さない peer でもここで設定した期限で失敗する。
pub(super) fn configure_publisher_session(client: &mut MoqtClient) {
    client.set_control_message_timeout_ms(Some(CONTROL_MESSAGE_TIMEOUT_MS));
    client.set_data_stream_timeout_ms(Some(DATA_STREAM_TIMEOUT_MS));
    // 起動時は PUBLISH_NAMESPACE などの応答を待つ間に relay から REQUEST_UPDATE が届く。
    // 応答を待たせたままにすると relay 側の処理が止まり、起動が完了しないことがある。
    // 同期待機中もクライアント自身に REQUEST_OK を返させる。
    client.set_acknowledge_request_updates_while_waiting(true);
}

/// 映像トラックの PUBLISH を発行し、request id を返す
///
/// MP4 / CMAF のパススルーはキーフレームを要求できないため `DYNAMIC_GROUPS` を告知しない
/// ([`video_publish_properties`])。
pub(super) async fn publish_video_track(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<u64> {
    Ok(client
        .publish_track(
            namespace.clone(),
            config.track_name.as_bytes().to_vec(),
            VIDEO_TRACK_ALIAS,
            video_publish_properties(video_passthrough(config), config.cache_duration_ms),
        )
        .await?)
}

/// 音声トラックの PUBLISH を発行し、request id を返す
///
/// 音声も同じ時間窓だけ保持するため、映像と同じ `MAX_CACHE_DURATION` を告知する。
pub(super) async fn publish_audio_track(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<u64> {
    Ok(client
        .publish_track(
            namespace.clone(),
            AUDIO_TRACK_NAME.as_bytes().to_vec(),
            AUDIO_TRACK_ALIAS,
            cache_duration_properties(config.cache_duration_ms),
        )
        .await?)
}

/// SAP Type timeline トラックの PUBLISH を発行し、request id を返す
///
/// タイムライン Object も FETCH で配るため、映像 / 音声と同じ時間窓を告知する。
pub(super) async fn publish_sap_timeline_track(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<u64> {
    Ok(client
        .publish_track(
            namespace.clone(),
            SAP_TIMELINE_TRACK_NAME.as_bytes().to_vec(),
            SAP_TIMELINE_TRACK_ALIAS,
            cache_duration_properties(config.cache_duration_ms),
        )
        .await?)
}

/// カタログトラックの PUBLISH を発行し、request id を返す
pub(super) async fn publish_catalog_track(
    client: &mut MoqtClient,
    namespace: &TrackNamespace,
) -> Result<u64> {
    Ok(client
        .publish_track(
            namespace.clone(),
            MSF_CATALOG_TRACK_NAME.to_vec(),
            CATALOG_TRACK_ALIAS,
            TrackProperties::new(),
        )
        .await?)
}

/// 映像 / 音声 / SAP Type timeline / カタログの PUBLISH と PUBLISH_NAMESPACE を発行する
///
/// 途中で失敗した場合に session を閉じられるよう、client は呼び出し側が所有したままにする。
/// 戻り値は確立した request の一覧である。namespace を告知しない設定では
/// `namespace` が `None` になる。
pub(super) async fn publish_all_tracks(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<PublishedTracks> {
    let video_request_id = if config.video_enabled {
        Some(publish_video_track(client, config, namespace).await?)
    } else {
        None
    };
    let audio_request_id = if config.audio_enabled {
        Some(publish_audio_track(client, config, namespace).await?)
    } else {
        None
    };
    let sap_timeline_request_id = if config.sap_timeline {
        Some(publish_sap_timeline_track(client, config, namespace).await?)
    } else {
        None
    };
    let catalog_request_id = publish_catalog_track(client, namespace).await?;
    // devtools publisher と同じく、すべての PUBLISH を確立した後に namespace を告知する。
    // relay が PUBLISH_NAMESPACE 受理時に同じ publisher へ standby SUBSCRIBE を送る順序と
    // 後続 PUBLISH の重複拒否を避けるためである。
    let namespace_request_id = if config.announce_namespace {
        Some(
            client
                .publish_namespace(namespace.clone(), MessageParameters::new())
                .await?,
        )
    } else {
        None
    };
    Ok(PublishedTracks {
        video: video_request_id,
        audio: audio_request_id,
        sap_timeline: sap_timeline_request_id,
        catalog: catalog_request_id,
        namespace: namespace_request_id,
    })
}

/// 接続を確立し、映像 / 音声 / SAP Type timeline / catalog の PUBLISH と
/// PUBLISH_NAMESPACE を張る
///
/// 初回接続に使う。SETUP まで終えた `MoqtClient` と、その接続に紐づく `DataPlaneHandle` と
/// 各 track と PUBLISH_NAMESPACE の Request ID を返す。
pub(super) async fn establish_publisher_session(
    config: &Config,
    url: &ServerUrl,
    namespace: &TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<PublisherSession> {
    let (mut client, _acceptor) =
        tokio_moq::connect(&publisher_connect_params(config, url), task_monitor).await?;
    configure_publisher_session(&mut client);

    let data_plane = client.data_plane();
    // PUBLISH または PUBLISH_NAMESPACE の途中で失敗した場合、確立済みの session を
    // 放置すると peer が timeout まで資源を保持するため、閉じてからエラーを返す
    match publish_all_tracks(&mut client, config, namespace).await {
        Ok(published) => Ok(PublisherSession {
            client,
            data_plane,
            video_request_id: published.video,
            audio_request_id: published.audio,
            sap_timeline_request_id: published.sap_timeline,
            catalog_request_id: published.catalog,
            namespace_request_id: published.namespace,
        }),
        Err(e) => {
            close_session_after_failed_publish(&mut client).await;
            Err(e)
        }
    }
}

/// PUBLISH または PUBLISH_NAMESPACE に失敗した session を閉じる (失敗はログのみ)
///
/// 確立済みの session を放置すると peer が timeout まで資源を保持するため、失敗を返す前に
/// 閉じる。close 自体の失敗は、このあと session を捨てるため致命ではない。
pub(super) async fn close_session_after_failed_publish(client: &mut MoqtClient) {
    if let Err(close_error) = client.close(0, "").await {
        tracing::debug!("Failed to close the session after a failed publish: {close_error}");
    }
}

/// 移行の PUBLISH または PUBLISH_NAMESPACE 失敗を新しい接続で再試行するか
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の移行では、新しい session の PUBLISH または
/// PUBLISH_NAMESPACE が一時的な理由 (relay の切替直後、接続断、REQUEST_ERROR による拒否) で
/// 失敗しうる。新しい session を
/// 作り直せば解消しうるため再試行する。プロトコル違反とメッセージの encode / decode 失敗は
/// 同じコードで繰り返しても再発するため再試行しない。draft 由来の規則であり将来の draft
/// 改版で変わる可能性がある。
pub(super) fn migration_publish_failure_is_retryable(error: &Error) -> bool {
    !matches!(error, Error::Transport(TransportErrorKind::Moqt(_)))
}

/// 移行の PUBLISH 失敗後に接続からやり直すまでの待ち時間
///
/// 指数バックオフ (初回 [`MIGRATION_RETRY_INITIAL_DELAY`]、上限
/// [`MIGRATION_RETRY_MAX_DELAY`]) を残り時間で cap する。残り時間が無い場合は再試行しない
/// (`None`)。移行は 1 クライアントの 1 本の session のための処理であり、同時に移行する複数
/// クライアントの再試行をずらす必要はないため jitter は入れない
/// ([`connect_with_retry`] のバックオフとは役割が異なる)。
pub(super) fn migration_retry_delay(attempt: u32, remaining: Duration) -> Option<Duration> {
    if remaining.is_zero() {
        return None;
    }
    let factor = 1u32 << attempt.min(16);
    let delay = MIGRATION_RETRY_INITIAL_DELAY
        .saturating_mul(factor)
        .min(MIGRATION_RETRY_MAX_DELAY);
    Some(delay.min(remaining))
}

/// 移行期限付きで接続し、映像 / 音声 / SAP Type timeline / catalog の PUBLISH と
/// PUBLISH_NAMESPACE を張る
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY):
/// GOAWAY の Timeout を移行期限として扱う。接続は [`connect_with_retry`] が期限まで再試行し、
/// PUBLISH または PUBLISH_NAMESPACE が失敗した場合は確立済みの session を閉じて接続から
/// やり直す (期限が残っている間
/// のみ。待ち時間は [`migration_retry_delay`])。PUBLISH または PUBLISH_NAMESPACE の応答待ちにも
/// 残り時間を上限として使い、期限を過ぎた移行を打ち切る。接続や PUBLISH または
/// PUBLISH_NAMESPACE で時間を使った分は期限 (絶対時刻) から
/// 自然に差し引かれる。期限切れの場合は最後の失敗を返す。
/// draft 由来の規則であり将来の draft 改版で変わる可能性がある。
pub(super) async fn establish_publisher_session_with_retry(
    config: &Config,
    url: &ServerUrl,
    namespace: &TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
    deadline: MigrationDeadline,
) -> Result<PublisherSession> {
    let mut attempt = 0u32;
    // 期限切れでループを抜けたときの最後の失敗。ループ本体は成功か接続失敗で return するか、
    // 失敗を記録してから break するため、ループを抜けた時点で必ず設定されている
    let mut last_error: Option<Error>;
    loop {
        // 接続の失敗は connect_with_retry が期限まで再試行し尽くしている。同じ条件で
        // ここからやり直しても成功しえないため、その失敗はそのまま返す
        let (mut client, _acceptor) = connect_with_retry(
            &publisher_connect_params(config, url),
            deadline,
            RetryPolicy::default(),
            task_monitor,
        )
        .await?;
        configure_publisher_session(&mut client);

        let data_plane = client.data_plane();
        let published = tokio::time::timeout(
            deadline.remaining(),
            publish_all_tracks(&mut client, config, namespace),
        )
        .await;
        match published {
            Ok(Ok(published)) => {
                return Ok(PublisherSession {
                    client,
                    data_plane,
                    video_request_id: published.video,
                    audio_request_id: published.audio,
                    sap_timeline_request_id: published.sap_timeline,
                    catalog_request_id: published.catalog,
                    namespace_request_id: published.namespace,
                });
            }
            Ok(Err(e)) => {
                // 確立済みの session を閉じてから、期限が残っていれば接続からやり直す
                close_session_after_failed_publish(&mut client).await;
                if !migration_publish_failure_is_retryable(&e) {
                    return Err(e);
                }
                tracing::warn!("Publishing tracks or namespace on the new session failed: {e}");
                last_error = Some(e);
            }
            Err(_) => {
                // 期限切れ。途中まで確立した session を閉じてから、残り時間があればやり直す
                close_session_after_failed_publish(&mut client).await;
                tracing::warn!(
                    "The migration deadline expired while publishing tracks or namespace"
                );
                last_error = Some(Error::Other(
                    "the migration deadline expired while publishing tracks or namespace"
                        .to_string(),
                ));
            }
        }
        // 期限が残っている間だけ、指数バックオフを挟んで接続からやり直す
        let Some(delay) = migration_retry_delay(attempt, deadline.remaining()) else {
            break;
        };
        tracing::info!(
            "Retrying the migration from a new connection in {delay:?} (retry={})",
            attempt.saturating_add(1)
        );
        tokio::time::sleep(delay).await;
        attempt = attempt.saturating_add(1);
    }
    // 期限切れ。最後の失敗を返す
    match last_error {
        Some(error) => Err(error),
        None => Err(Error::Other(
            "the migration deadline expired before the session was established".to_string(),
        )),
    }
}

/// パイプラインを実行する
///
/// `config` は接続先・トランスポート・送信するトラック・入力の指定を持つ。
/// `task_monitor` は生成されるタスクのメトリクスを収集する。
/// `shutdown_monitor` は graceful shutdown の契機を受信する。
///
/// Windows で実マイクから音声を配信する場合、呼び出し側のスレッドで
/// `shiguredo_audio_device::initialize_thread` を呼び、返り値をパイプラインの終了まで
/// 保持しておく必要がある (macOS / Linux では不要)。この関数自体はスレッドの初期化を行わない。
/// パイプライン終了処理に渡す状態
pub(super) struct PublishFinishContext<'a> {
    /// 進行中の session 移行タスク
    pub(super) migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    /// 旧 session を閉じるタスク
    pub(super) old_session_closers: &'a mut Vec<tokio::task::JoinHandle<()>>,
    /// MP4 入力のリーダー
    pub(super) mp4_source: &'a mut Option<mp4::ReaderGuard>,
    /// 再エンコード入力のリーダー
    pub(super) reencode_source: &'a mut Option<mp4::ReaderGuard>,
    /// CMAF 映像入力のリーダー
    pub(super) cmaf_source: &'a mut Option<mp4::ReaderGuard>,
    /// CMAF 音声入力のリーダー
    pub(super) cmaf_audio_source: &'a mut Option<mp4::ReaderGuard>,
    /// 開いている映像の Subgroup writer
    pub(super) current_video_writer: &'a mut Option<SubgroupWriter>,
    /// 開いている音声の Subgroup writer
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// 開いている SAP Type timeline の Subgroup writer
    pub(super) current_sap_timeline_writer: &'a mut Option<SubgroupWriter>,
    /// 映像 PUBLISH の request id
    pub(super) video_request_id: Option<u64>,
    /// 現在の session を駆動するクライアント
    pub(super) client: &'a mut MoqtClient,
    /// 映像の PUBLISH 先 (side session へ移した場合のみ)
    pub(super) video_publish_target: &'a Option<PublishTarget>,
    /// session が終了したか
    pub(super) session_ended: bool,
    /// 音声 PUBLISH の request id
    pub(super) audio_request_id: Option<u64>,
    /// 音声の PUBLISH 先
    pub(super) audio_publish_target: &'a Option<PublishTarget>,
    /// SAP Type timeline の PUBLISH 先
    pub(super) sap_timeline_publish_target: &'a Option<PublishTarget>,
    /// SAP Type timeline PUBLISH の request id
    pub(super) sap_timeline_request_id: Option<u64>,
    /// catalog の PUBLISH 先
    pub(super) catalog_publish_target: &'a Option<PublishTarget>,
    /// catalog PUBLISH の request id
    pub(super) catalog_request_id: u64,
    /// PUBLISH_NAMESPACE の request id (告知しない場合は `None`)
    pub(super) namespace_request_id: Option<u64>,
    /// peer から受けた購読
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    /// 受理した SUBSCRIBE_TRACKS の状態
    pub(super) subscribe_tracks_state: &'a mut SubscribeTracksState,
    /// request 単位移行の side session のタスク
    pub(super) request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    pub(super) request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    /// 接続中に追加した動的 Track の registry
    pub(super) dynamic_tracks: &'a mut Vec<DynamicTrack>,
}

/// パイプラインの終了処理を行う
///
/// 移行タスクと旧 session を止め、MP4 入力・映像 stream・購読の writer を閉じ、
/// PUBLISH_DONE と GOAWAY / close を送ってから結果を返す。
/// 受信 SUBSCRIBE で確立した購読の writer を閉じ、PUBLISH_DONE を送る
pub(super) async fn finish_peer_subscriptions(
    peer_subscriptions: &mut [PeerSubscription],
    client: &mut MoqtClient,
    session_ended: bool,
) {
    for peer in peer_subscriptions.iter_mut() {
        if peer.ended {
            continue;
        }
        peer.ended = true;
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(client.subscription_filter_start(peer.request_id))
                .await
        {
            // 終端に伴う失敗と接続クローズだけを info に落とす (`cleanup_finish_is_expected`
            // と `TransportErrorKind::ConnectionClosed` の判定)
            log_failure(
                format_args!(
                    "Failed to finish peer subscription stream (request_id={}): {e}",
                    peer.request_id
                ),
                session_ended || cleanup_finish_is_expected(session_ended, &e),
            );
        }
        if let Err(e) = client
            .send_publish_done(peer.request_id, PUBLISH_DONE_GOING_AWAY, "")
            .await
        {
            log_failure(
                format_args!(
                    "Failed to send PUBLISH_DONE for peer subscribe (request_id={}): {e}",
                    peer.request_id
                ),
                session_ended || is_connection_closed(&e),
            );
        }
    }
}

pub(super) struct FinishStreamsContext<'a> {
    pub(super) client: &'a mut MoqtClient,
    pub(super) video_request_id: Option<u64>,
    pub(super) video_publish_target: &'a Option<PublishTarget>,
    pub(super) audio_request_id: Option<u64>,
    pub(super) audio_publish_target: &'a Option<PublishTarget>,
    pub(super) sap_timeline_request_id: Option<u64>,
    pub(super) sap_timeline_publish_target: &'a Option<PublishTarget>,
    pub(super) catalog_publish_target: &'a Option<PublishTarget>,
    pub(super) catalog_request_id: u64,
    pub(super) namespace_request_id: Option<u64>,
    pub(super) session_ended: bool,
    pub(super) current_video_writer: &'a mut Option<SubgroupWriter>,
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    pub(super) current_sap_timeline_writer: &'a mut Option<SubgroupWriter>,
}

/// 映像 writer を閉じ、PUBLISH_NAMESPACE を撤回し、各 track の PUBLISH_DONE を送る
pub(super) async fn finish_publish_streams(context: FinishStreamsContext<'_>) {
    let FinishStreamsContext {
        client,
        video_request_id,
        video_publish_target,
        audio_request_id,
        audio_publish_target,
        sap_timeline_request_id,
        sap_timeline_publish_target,
        catalog_publish_target,
        catalog_request_id,
        namespace_request_id,
        session_ended,
        current_video_writer,
        current_audio_writer,
        current_sap_timeline_writer,
    } = context;
    if let Some(writer) = current_video_writer.take() {
        // 終了時点で購読が消えていれば `None` (Location Filter 無し) と同じ扱いになり、
        // 省略があれば RESET 側に倒れる (安全側)。
        // 失敗は `?` で `run` まで通さない。セッション終了、接続クローズ、peer の cancel に
        // 伴う失敗を致命エラーにすると、正常な終了経路でも `Fatal:` と exit(1) になって後始末が
        // 途中で切れる (期待する失敗の範囲をループ内の分類と同じにする。ループ内は想定外の
        // エラーを致命にするが、後始末は warn に落として続ける点が異なる)。
        // なお `finish` が失敗した経路では [`DataPlaneHandle::send_data_stream_closed`] が
        // 呼ばれないため Session の outgoing stream 追跡が残り、直後の映像の PUBLISH_DONE は
        // publish_done requires all outgoing streams closed で拒否される
        // (draft-ietf-moq-transport-23 §9.9 の MUST NOT)。セッション終了を観測していない経路
        // (peer の cancel 後に Ctrl+C / 入力終了でループを抜けた場合) では warn になる。
        // 追跡の終端は cancel の観測と終端通知の到着順に依存するため、本 example では扱わない
        if let Err(e) =
            writer
                .finish(video_request_id.and_then(|rid| {
                    publish_start_location(client, video_publish_target.as_ref(), rid)
                }))
                .await
        {
            log_failure(
                format_args!("Failed to finish video subgroup stream: {e}"),
                cleanup_finish_is_expected(session_ended, &e),
            );
        }
    }
    if let Some(writer) = current_audio_writer.take() {
        // LOCMAF の音声は group 単位で subgroup stream を開いたままにする。open 中の
        // stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、映像と同じく閉じる
        if let Err(e) =
            writer
                .finish(audio_request_id.and_then(|rid| {
                    publish_start_location(client, audio_publish_target.as_ref(), rid)
                }))
                .await
        {
            log_failure(
                format_args!("Failed to finish audio subgroup stream: {e}"),
                cleanup_finish_is_expected(session_ended, &e),
            );
        }
    }
    if let Some(writer) = current_sap_timeline_writer.take() {
        // SAP Type timeline は Group の間、subgroup stream を開いたままにする。open 中の
        // stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、映像と同じく閉じる
        if let Err(e) = writer
            .finish(sap_timeline_request_id.and_then(|rid| {
                publish_start_location(client, sap_timeline_publish_target.as_ref(), rid)
            }))
            .await
        {
            log_failure(
                format_args!("Failed to finish SAP Type timeline subgroup stream: {e}"),
                cleanup_finish_is_expected(session_ended, &e),
            );
        }
    }

    // PUBLISH_DONE より前に PUBLISH_NAMESPACE を撤回する。devtools publisher と同じ順序であり、
    // relay が namespace 告知を残したまま PUBLISH_DONE を受ける状態を避ける。
    if let Some(rid) = namespace_request_id
        && let Err(e) = client.stop_sending(rid).await
    {
        log_failure(
            format_args!("Failed to withdraw PUBLISH_NAMESPACE (request_id={rid}): {e}"),
            session_ended || is_connection_closed(&e),
        );
    }

    // PUBLISH_DONE を各 request に送信してストリームを閉じる。request 単位移行で side
    // session へ PUBLISH を移した track は、旧 session の PUBLISH を移行時に終端済みであり、
    // main ループが持つ request id は side session のものになっている。旧 session の
    // `client` にその id で送ると別の request を終端しうるため、移行済みの track には送らない
    if video_publish_target.is_none()
        && let Some(rid) = video_request_id
        && let Err(e) = client
            .send_publish_done(rid, PUBLISH_DONE_GOING_AWAY, "")
            .await
    {
        log_failure(
            format_args!("Failed to send PUBLISH_DONE for video: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }
    if audio_publish_target.is_none()
        && let Some(rid) = audio_request_id
        && let Err(e) = client
            .send_publish_done(rid, PUBLISH_DONE_GOING_AWAY, "")
            .await
    {
        log_failure(
            format_args!("Failed to send PUBLISH_DONE for audio: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }
    if sap_timeline_publish_target.is_none()
        && let Some(rid) = sap_timeline_request_id
        && let Err(e) = client
            .send_publish_done(rid, PUBLISH_DONE_GOING_AWAY, "")
            .await
    {
        log_failure(
            format_args!("Failed to send PUBLISH_DONE for SAP Type timeline: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }
    if catalog_publish_target.is_none()
        && let Err(e) = client
            .send_publish_done(catalog_request_id, PUBLISH_DONE_GOING_AWAY, "")
            .await
    {
        log_failure(
            format_args!("Failed to send PUBLISH_DONE for catalog: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }
}

pub(super) async fn finish_publisher(context: PublishFinishContext<'_>) -> Result<()> {
    let PublishFinishContext {
        migration_task,
        old_session_closers,
        mp4_source,
        reencode_source,
        cmaf_source,
        cmaf_audio_source,
        current_video_writer,
        current_audio_writer,
        current_sap_timeline_writer,
        video_request_id,
        client,
        video_publish_target,
        session_ended,
        audio_request_id,
        audio_publish_target,
        sap_timeline_publish_target,
        sap_timeline_request_id,
        catalog_publish_target,
        catalog_request_id,
        namespace_request_id,
        peer_subscriptions,
        subscribe_tracks_state,
        request_migration_tasks,
        request_migration_sessions,
        dynamic_tracks,
    } = context;
    // 進行中の移行タスクを打ち切って回収する。確立済みの移行先 session は `MoqtClient` の
    // drop で transport が閉じる。run 自体の終了が先に決まった場合であり異常ではない
    if let Some(handle) = migration_task.take() {
        handle.abort();
        let _ = handle.await;
        tracing::debug!("Aborted the in-flight migration task");
    }
    // 旧 session の終了タスクは best-effort である。run の終了を待たせないよう打ち切って
    // 回収する (旧 session の transport は `MoqtClient` の drop で閉じる)
    for handle in old_session_closers.drain(..) {
        handle.abort();
        let _ = handle.await;
        tracing::debug!("Aborted the old session close task");
    }

    // 入力リーダーのスレッドを停止して実行時エラーを拾う
    // (open 時に全サンプルを検証しているため通常は到達しないが、異常終了を正常終了と
    // 混同しないようにする)
    let mp4_reader_result = match mp4_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };
    let reencode_result = match reencode_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };
    let cmaf_result = match cmaf_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };
    let cmaf_audio_result = match cmaf_audio_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };

    finish_publish_streams(FinishStreamsContext {
        client: &mut *client,
        video_request_id,
        video_publish_target,
        audio_request_id,
        audio_publish_target,
        sap_timeline_request_id,
        sap_timeline_publish_target,
        catalog_publish_target,
        catalog_request_id,
        namespace_request_id,
        session_ended,
        current_video_writer: &mut *current_video_writer,
        current_audio_writer: &mut *current_audio_writer,
        current_sap_timeline_writer: &mut *current_sap_timeline_writer,
    })
    .await;

    finish_peer_subscriptions(peer_subscriptions, client, session_ended).await;
    finish_peer_subscriptions(
        &mut subscribe_tracks_state.pending_publishes,
        client,
        session_ended,
    )
    .await;
    // Pending の動的 Track は peer_subscriptions にまだ入っていないため、ここで
    // PUBLISH_DONE(GOING_AWAY) を送る。既に peer_subscriptions で送った Request ID は除く
    let mut notified: HashSet<u64> = peer_subscriptions
        .iter()
        .map(|peer| peer.request_id)
        .collect();
    // 確立済みの動的 Track は peer_subscriptions 経由で PUBLISH_DONE を送るため、
    // 上のループでは continue される。Object 転送タスクは PUBLISH_DONE の有無に
    // 関係なく解放する
    for track in dynamic_tracks.iter() {
        track.task.abort();
    }
    for track in dynamic_tracks.iter_mut() {
        if !notified.insert(track.request_id) {
            continue;
        }
        if let Err(e) = client
            .send_publish_done(track.request_id, PUBLISH_DONE_GOING_AWAY, "")
            .await
        {
            log_failure(
                format_args!(
                    "Failed to send PUBLISH_DONE for a dynamic track (request_id={}): {e}",
                    track.request_id
                ),
                session_ended || is_connection_closed(&e),
            );
        }
    }

    if let Err(e) = client.send_goaway(Vec::new(), 5000).await {
        log_failure(
            format_args!("Failed to send GOAWAY: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }

    if let Err(e) = client.close(0, "").await {
        log_failure(
            format_args!("Failed to close session gracefully: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }

    // request 単位移行の side session を打ち切る。side session の `MoqtClient` はタスクの
    // 終了で drop され、transport が閉じる。移行した PUBLISH の PUBLISH_DONE は旧 session の
    // 終端時に送信済みであり、side session はこの example の終了とともに閉じてよい
    for task in request_migration_tasks.drain(..) {
        task.abort();
        let _ = task.await;
        tracing::debug!("Aborted the request migration task");
    }
    // URL ごとの side session の slot も破棄する。main ループはこれ以降 side session へ
    // PUBLISH の再発行を依頼しない
    request_migration_sessions.clear();

    tracing::info!("Pipeline stopped");
    mp4_reader_result
        .and(reencode_result)
        .and(cmaf_result)
        .and(cmaf_audio_result)
}

/// 接続済みの publisher session と、接続に使った namespace
pub(super) struct ConnectedPublisher {
    /// CLI で §8.8 表現としてパース済みの namespace
    pub(super) namespace: TrackNamespace,
    /// カタログ用の namespace の MSF (`/` 区切り) 表現
    pub(super) namespace_text: String,
    /// SETUP まで終えた session と各 track と PUBLISH_NAMESPACE の確立
    pub(super) session: PublisherSession,
}

/// 接続を確立し、namespace を準備して映像 / 音声 / SAP Type timeline / catalog の
/// PUBLISH と PUBLISH_NAMESPACE を張る
pub(super) async fn connect_and_publish(
    config: &Config,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<ConnectedPublisher> {
    // QMux 経路も experimental である。DATAGRAM は経路での損失を下位の TCP が再送するため
    // 起きないが、TCP の再送で遅延が伸びる。QMux は速やかに配送できない DATAGRAM の破棄を
    // 許すため (draft-ietf-quic-qmux-02 Section 6)、受信側のバッファが溢れると欠落しうる
    // (`dropped_datagrams` を警告ログに出して追えるようにしている)。
    // `RESET_STREAM_AT` を実装しないため `reliable_size` は常に `None` になる。
    if config.transport == Transport::Qmux {
        tracing::warn!(
            "QMux transport is experimental: DATAGRAM and stream resets are carried over TCP, so latency can grow when the connection is congested"
        );
    } else if config.transport == Transport::Auto {
        // auto は connection の指定が無いとき QMux を候補に含め得る。どの経路が選ばれるかは
        // 接続時まで分からないため、選ばれた場合の注意を先に出す
        tracing::warn!(
            "QMux may be selected by --transport auto when the URL has no 'connection' parameter: QMux is experimental and carries DATAGRAM and stream resets over TCP, so latency can grow when the connection is congested"
        );
    }

    // CLI で §8.8 表現としてパース済みの namespace をそのまま使う
    let namespace = config.namespace.clone();
    // カタログの namespace は draft-ietf-moq-msf-02 §5.2.2 の `/` 区切りで書く。
    // Track Namespace Field が UTF-8 でない、NUL を含む、`/` を含む場合はカタログで
    // 表現できないため、ここで publisher の設定エラーとして拒否する。
    let namespace_text = serialize_catalog_namespace(&namespace).map_err(|e| {
        Error::Other(format!(
            "catalog namespace cannot be represented in MSF: {e}"
        ))
    })?;

    // 1. 接続確立と SETUP ハンドシェイク、2. タイムアウト設定、
    // 3. PUBLISH (video / audio / catalog) と PUBLISH_NAMESPACE
    //
    // 名前解決、解決したアドレスのフォールバック、transport ごとの分岐は
    // tokio_moq の共通の接続経路が担う (GOAWAY 後の移行でも同じ経路を使う)。
    let session =
        establish_publisher_session(config, &config.url, &namespace, task_monitor).await?;
    tracing::info!(
        "Session timeouts: control={:?}ms, data={:?}ms",
        session.client.control_message_timeout_ms(),
        session.client.data_stream_timeout_ms(),
    );

    Ok(ConnectedPublisher {
        namespace,
        namespace_text,
        session,
    })
}

/// 旧 request を PUBLISH_DONE で終端する (失敗はログのみ)
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream の GOAWAY を受けたら当該 request を
/// 再発行し、旧 request stream を "FIN, stream reset, or PUBLISH_DONE" のいずれかで閉じる。
/// GOAWAY を送った peer は timeout 後に当該 stream を reset するため、ここでの失敗は致命では
/// ない。draft 由来の規則であり将来の draft 改版で変わる可能性がある。
pub(super) async fn send_publish_done_best_effort(
    client: &mut MoqtClient,
    request_id: u64,
    track: &'static str,
) {
    if let Err(e) = client
        .send_publish_done(request_id, PUBLISH_DONE_GOING_AWAY, "")
        .await
    {
        tracing::debug!(
            "Failed to send PUBLISH_DONE for the {track} request {request_id} on a request-scoped GOAWAY: {e}"
        );
    }
}
