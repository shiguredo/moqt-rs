//! main ループのイベント処理とデータストリーム reset

use super::*;

/// Session が指示した reset の対象が、この example が開いたままの subgroup stream かを返す
///
/// Session は delivery timeout による reset で stream 追跡を残し、I/O 層からの
/// `send_data_stream_closed` を待つ。一方で app 発の reset (`reset_outgoing_data_stream_*`)
/// や fill fetch stream の reset、malformed 検出では追跡を除去済みであり、通知すると
/// 未知 stream id でセッションを閉じてしまう。追跡が残る経路と除去済みの経路は
/// イベントから区別できないため、「自分が開いたままの subgroup stream に一致するか」で
/// 通知の要否を決める。
pub(super) fn reset_targets_open_subgroup(
    current_video_writer: Option<&SubgroupWriter>,
    current_audio_writer: Option<&SubgroupWriter>,
    current_sap_timeline_writer: Option<&SubgroupWriter>,
    stream_id: DataStreamId,
) -> bool {
    current_video_writer.is_some_and(|writer| writer.stream_id() == stream_id)
        || current_audio_writer.is_some_and(|writer| writer.stream_id() == stream_id)
        || current_sap_timeline_writer.is_some_and(|writer| writer.stream_id() == stream_id)
}

/// Session が指示した data stream の reset を I/O 層として実施する
///
/// この example が保持する subgroup stream のうち `stream_id` に一致するものを
/// RESET_STREAM で閉じ、Session へ終端を通知する。一致しない場合 (既に閉じた stream や
/// fill fetch stream) は何もしない。Session 側で追跡を除去済みの reset 経路では
/// `send_data_stream_closed` が未知 stream id でセッションを閉じるため、
/// 自分が開いたままの stream にだけ通知する。
///
/// 戻り値は「publish ループを抜けるか」。transport の終了 (`ConnectionClosed`) は
/// セッション終了として扱い、それ以外のエラーは呼び出し元へ伝播させる。
pub(super) async fn reset_open_subgroup_stream(
    current_video_writer: &mut Option<SubgroupWriter>,
    current_audio_writer: &mut Option<SubgroupWriter>,
    current_sap_timeline_writer: &mut Option<SubgroupWriter>,
    stream_id: DataStreamId,
    error_code: u64,
    reliable_size: Option<u64>,
    tracking: shiguredo_moqt::session::types::ResetTracking,
) -> Result<bool> {
    // Session 側で追跡を除去済みの reset 経路 (app 発の reset / fill fetch stream /
    // malformed 検出) では send_data_stream_closed が未知 stream id でセッションを閉じる。
    // 自分が開いたままの stream にだけ通知する
    let applies = reset_targets_open_subgroup(
        current_video_writer.as_ref(),
        current_audio_writer.as_ref(),
        current_sap_timeline_writer.as_ref(),
        stream_id,
    );
    if !applies {
        tracing::debug!(
            "ResetDataStream is not for an open subgroup stream of this example: stream_id={}",
            stream_id.0
        );
        return Ok(false);
    }
    let writer = if current_video_writer
        .as_ref()
        .is_some_and(|writer| writer.stream_id() == stream_id)
    {
        current_video_writer.take()
    } else if current_audio_writer
        .as_ref()
        .is_some_and(|writer| writer.stream_id() == stream_id)
    {
        current_audio_writer.take()
    } else {
        current_sap_timeline_writer.take()
    }
    .expect("applies is true only when an open subgroup stream matches");
    match writer
        .reset_by_session(error_code, reliable_size, tracking)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "Reset subgroup stream on session request: stream_id={}, error_code={:#x}",
                stream_id.0,
                error_code
            );
            Ok(false)
        }
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            Ok(true)
        }
        Err(e) if is_peer_stream_reset(&e) => {
            // peer が既に当該ストリームを cancel している。該当ストリームは終端済みであり
            // セッションは継続するため、後始末を続ける
            tracing::info!("Subgroup stream was already reset by peer");
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub(super) struct WtSessionContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) namespace: &'a mut TrackNamespace,
    pub(super) task_monitor: &'a mut tokio_metrics::TaskMonitor,
    pub(super) migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    pub(super) migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    pub(super) migration_limiter: &'a mut MigrationLimiter,
    pub(super) session_ended: &'a mut bool,
    pub(super) wt_session_state_rx: &'a mut Option<tokio::sync::watch::Receiver<WtSessionState>>,
}

/// WebTransport のセッション状態の変化を処理する
pub(super) async fn handle_wt_session_state(
    state: &mut PublisherPipelineState<'_>,
    wt_state: Option<WtSessionState>,
) -> LoopFlow {
    let context = WtSessionContext {
        config: &mut *state.config,
        namespace: &mut *state.namespace,
        task_monitor: &mut *state.task_monitor,
        migration_task: &mut *state.migration_task,
        migration_rx: &mut *state.migration_rx,
        migration_limiter: &mut *state.migration_limiter,
        session_ended: &mut *state.session_ended,
        wt_session_state_rx: &mut *state.wt_session_state_rx,
    };
    let WtSessionContext {
        config,
        namespace,
        task_monitor,
        migration_task,
        migration_rx,
        migration_limiter,
        session_ended,
        wt_session_state_rx,
    } = context;
    match wt_state {
        // 通常の利用状態。次の変化を待つ
        Some(WtSessionState::Active) => {}
        Some(WtSessionState::Draining) => {
            // draft-ietf-webtrans-http3-16 §4.7 / draft-ietf-webtrans-http2-16 §6.13:
            // drain は「できるだけ早く終了する」合図である。MOQT の GOAWAY を待たずに
            // 現在の URL を移行先として移行を開始する。GOAWAY の Timeout が無いため
            // 期限はローカル既定値 (Timeout 0 と同じ扱い) を使う
            if migration_rx.is_some() {
                tracing::info!(
                    "Observed a WebTransport drain while a session migration is in progress"
                );
            } else if !migration_limiter.check_and_record(Instant::now()) {
                // 移行の連鎖を制限する。拒否したら既存の終了経路へ進む
                tracing::warn!(
                    "Refusing to migrate on a WebTransport drain: too many session migrations in the configured window"
                );
                *session_ended = true;
                return LoopFlow::Break;
            } else {
                let target_url = config.url.clone();
                let deadline = MigrationDeadline::after_goaway(Instant::now(), 0);
                tracing::info!(
                    "Starting a background session migration on a WebTransport drain to {}",
                    target_url.authority
                );
                let (task, receiver) = spawn_migration_task(
                    config.clone(),
                    namespace.clone(),
                    target_url,
                    deadline,
                    task_monitor.clone(),
                );
                *migration_task = Some(task);
                *migration_rx = Some(receiver);
            }
        }
        Some(
            WtSessionState::ClosedByPeer
            | WtSessionState::ClosedLocally
            | WtSessionState::ConnectionFailed,
        ) => {
            // セッションの終了は data plane の送信失敗や `next_event` のセッション
            // 終了として通常の終了経路で処理する
            tracing::debug!("Observed a terminal WebTransport session state: {wt_state:?}");
        }
        None => {
            // 送信側が消えた (transport の終了)。通常の終了経路に任せる。
            // `changed()` は送信側の消滅後は即座に失敗するため、分岐を無効化して
            // select が空回りしないようにする
            *wt_session_state_rx = None;
        }
    }
    LoopFlow::Continue
}

pub(super) struct TickContext<'a> {
    pub(super) client: &'a mut MoqtClient,
    pub(super) config: &'a mut Config,
    pub(super) audio_stats_logged_ms: &'a mut u64,
    pub(super) audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    pub(super) video_group_id: &'a mut u64,
    pub(super) audio_frame_count: &'a mut u64,
}

/// 100 ms tick の定期処理
pub(super) fn handle_tick(state: &mut PublisherPipelineState<'_>) {
    // 保持の期限判定に使う時計を進める。保持の追加と FETCH 応答の判断は、その間に
    // 届く入力と同じループで行うため、tick の時刻で十分な粒度になる
    let now_ms = Instant::now().duration_since(*state.start).as_millis() as u64;
    state.media_cache.tick(now_ms);
    let context = TickContext {
        client: &mut *state.client,
        config: &mut *state.config,
        audio_stats_logged_ms: &mut *state.audio_stats_logged_ms,
        audio_publish_catch_up: &mut *state.audio_publish_catch_up,
        video_group_id: &mut *state.video_group_id,
        audio_frame_count: &mut *state.audio_frame_count,
    };
    let TickContext {
        client,
        config,
        audio_stats_logged_ms,
        audio_publish_catch_up,
        video_group_id,
        audio_frame_count,
    } = context;
    client.tick_now();
    // 音声の遅れがどの段で溜まっているかを定期的に 1 行で出す。遅れが伸びている
    // 途中でも読めるようにするため、チャンクを捨てたときのログとは別に出す
    if config.audio_enabled
        && now_ms.saturating_sub(*audio_stats_logged_ms) >= AUDIO_STATS_INTERVAL_MS
    {
        *audio_stats_logged_ms = now_ms;
        tracing::info!(
            "{}",
            format_audio_publish_stats(&audio_publish_catch_up.snapshot())
        );
    }
    // 停滞の切り分け用の任意診断。MOQT_PUBLISH_DIAG=1 のときだけ出す。
    // publish ループがフレームを処理し続けているかを追う
    if publish_diag_enabled() {
        tracing::info!(
            "PUBDIAG t={}ms video_groups={} audio_objects={}",
            now_ms,
            video_group_id,
            audio_frame_count,
        );
    }
}

pub(super) async fn handle_goaway_event(
    context: &mut NextEventContext<'_>,
    new_session_uri: Vec<u8>,
    timeout: u64,
    on_request_stream: Option<u64>,
) -> Result<bool> {
    tracing::info!("Received GOAWAY (timeout={timeout}, on_request_stream={on_request_stream:?})");
    match tokio_moq::migration_target(&new_session_uri, on_request_stream, &context.config.url) {
        // request stream 単位の GOAWAY で URI が不正な場合は session を
        // 維持し、当該 request の終端は peer の reset に任せる
        Ok(None) => Ok(false),
        Ok(Some(target)) => {
            match goaway_action(
                target.scope,
                same_session_url(&target.url, &context.config.url),
            ) {
                GoawayAction::RepublishRequest(request_id) => {
                    republish_request_on_goaway(context, request_id).await
                }
                GoawayAction::MigrateRequest(request_id) => {
                    migrate_request_on_goaway(context, request_id, target, timeout).await
                }
                GoawayAction::MigrateSession => {
                    migrate_session_on_goaway(context, target, timeout).await
                }
            }
        }
        Err(e) => {
            tracing::warn!(
                "GOAWAY carried an unusable New Session URI; terminating without migration: {e}"
            );
            Ok(true)
        }
    }
}

/// peer からの REQUEST を処理する
pub(super) async fn handle_publisher_request_event(
    context: &mut NextEventContext<'_>,
    request: IncomingRequest,
) -> Result<bool> {
    let accepted = serve_peer_request(
        context.client,
        request,
        context.config,
        context.catalog,
        context.gop_tracker,
        *context.started_video_group_id,
        context.media_cache,
        context.next_peer_alias,
    )
    .await?;
    if let Some(accepted) = accepted {
        context.peer_subscriptions.push(PeerSubscription {
            request_id: accepted.request_id,
            track: accepted.track,
            alias: accepted.alias,
            writer: None,
            audio_config_sent: false,
            ended: false,
        });
        // カタログの購読は、受理した時点で現在のカタログ Object を
        // 新しい Group で送り直す (draft-ietf-moq-msf-02 §5: 独立した
        // カタログは新しい Group の先頭に置く MUST)。次の定周期の
        // republish を待つと購読直後の相手にカタログが届かない
        if accepted.track == PublishedTrack::Catalog && context.catalog.publication.can_republish()
        {
            let result = republish_catalog_at_next_group(
                context.client,
                catalog_sink(
                    context.client,
                    context.catalog_publish_target.as_ref(),
                    context.handle,
                    context.data_plane,
                    *context.catalog_request_id,
                ),
                context.handle,
                context.data_plane,
                *context.catalog_request_id,
                context.catalog,
                context.peer_subscriptions,
            )
            .await;
            if let Some(e) = result.publish_error {
                tracing::warn!(
                    "Failed to send the catalog to a newly accepted peer subscription: {e}"
                );
            }
        }
    }
    Ok(false)
}

/// peer からの REQUEST_UPDATE を処理する
pub(super) async fn handle_publisher_update_event(
    context: &mut NextEventContext<'_>,
    update: tokio_moq::moqt_client::IncomingRequestUpdate,
) -> Result<bool> {
    // draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE):
    // 受信側は必ず 1 通の REQUEST_OK / REQUEST_ERROR で応答する MUST。
    // PAUSED / LOCATION_FILTER / Range Filters の検証と購読状態への
    // 反映は session 層が受信時に済ませているため、ここでは受理する。
    tracing::info!("Received REQUEST_UPDATE: request_id={}", update.request_id);
    // NEW_GROUP_REQUEST (§9.19.19) は新しい Group の開始
    // (ランダムアクセス点) を要求する。映像の購読に限るのは、他の
    // トラックの要求で映像のキーフレームを強制しないためである
    // (`parameters` は購読の累積パラメータであり、複数の更新が合体すると
    // 以前の要求が再び現れ得る。値 0 は常に受け付けのため、その場合も
    // 要求として扱う)
    // 対象の購読が映像トラックかどうかは Track 名で解決する。購読は
    // 自側の PUBLISH と peer の SUBSCRIBE の両方で確立し得るため、
    // Request ID の空間では判定できない
    let is_video_subscription = context
        .client
        .subscription_track_name(update.request_id)
        .is_some_and(|track_name| track_name.as_slice() == context.config.track_name.as_bytes());
    let new_group_request = accepted_new_group_request(
        is_video_subscription && !video_passthrough(context.config),
        &update.parameters,
        *context.started_video_group_id,
    );
    match context.client.send_request_ok(update.request_id).await {
        Ok(()) => {
            // 購読が成立している要求だけを受け付ける
            if let Some(next_group_id) = new_group_request {
                context.gop_tracker.request_new_group();
                tracing::info!("Received NEW_GROUP_REQUEST: next_group_id={next_group_id}");
            }
        }
        Err(e) => {
            tracing::warn!(
                "Failed to send REQUEST_OK for request {}: {e}",
                update.request_id
            );
        }
    }
    Ok(false)
}

/// PUBLISH_DONE / RESET_STREAM / FILL_FETCH のセッションイベントを処理する
pub(super) async fn handle_publisher_session_event(
    context: &mut NextEventContext<'_>,
    event: SessionEvent,
) -> Result<bool> {
    match event {
        SessionEvent::PublishDoneReceived { request_id, .. } => {
            tracing::info!("Peer sent PUBLISH_DONE for request {request_id}");
            Ok(false)
        }
        SessionEvent::ResetDataStream {
            stream_id,
            error_code,
            reliable_size,
            tracking,
        } => {
            // I/O 層 (この example) が当該 uni data stream を RESET_STREAM で閉じ、
            // その後に Session へ終端を通知する。通知が保留 PUBLISH_DONE の
            // flush 条件 (全 outgoing stream の終端) を満たす
            // (draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability))。
            reset_open_subgroup_stream(
                context.current_video_writer,
                context.current_audio_writer,
                context.current_sap_timeline_writer,
                stream_id,
                error_code,
                reliable_size,
                tracking,
            )
            .await
        }
        SessionEvent::OpenFillFetchStream {
            request_id,
            subscription_request_id,
            start,
            end,
            has_range_filters,
            ..
        } => {
            serve_fill_fetch_stream(
                context.client,
                context.config,
                context.catalog,
                context.media_cache,
                FillFetchRequest {
                    request_id,
                    subscription_request_id,
                    start,
                    end,
                    has_range_filters,
                },
            )
            .await;
            Ok(false)
        }
        _ => Ok(false),
    }
}

pub(super) async fn handle_notable_event(
    state: &mut PublisherPipelineState<'_>,
    notable: std::result::Result<Option<ClientEvent>, TransportError>,
) -> Result<LoopFlow> {
    let mut context = NextEventContext {
        task_monitor: &mut *state.task_monitor,
        config: &mut *state.config,
        namespace: &mut *state.namespace,
        handle: &mut *state.handle,
        catalog: &mut *state.catalog,
        started_video_group_id: &mut *state.started_video_group_id,
        current_video_writer: &mut *state.current_video_writer,
        current_audio_writer: &mut *state.current_audio_writer,
        current_sap_timeline_writer: &mut *state.current_sap_timeline_writer,
        locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
        peer_subscriptions: &mut *state.peer_subscriptions,
        next_peer_alias: &mut *state.next_peer_alias,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        media_cache: &mut *state.media_cache,
        migration_task: &mut *state.migration_task,
        request_migration_tx: &mut *state.request_migration_tx,
        request_migration_tasks: &mut *state.request_migration_tasks,
        request_migration_sessions: &mut *state.request_migration_sessions,
        migrating_tracks: &mut *state.migrating_tracks,
        video_publish_target: &mut *state.video_publish_target,
        audio_publish_target: &mut *state.audio_publish_target,
        sap_timeline_publish_target: &mut *state.sap_timeline_publish_target,
        catalog_publish_target: &mut *state.catalog_publish_target,
        migration_limiter: &mut *state.migration_limiter,
        catalog_request_id: &mut *state.catalog_request_id,
        audio_request_id: &mut *state.audio_request_id,
        video_request_id: &mut *state.video_request_id,
        sap_timeline_request_id: &mut *state.sap_timeline_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
        migration_rx: &mut *state.migration_rx,
        audio_config_sent: &mut *state.audio_config_sent,
    };
    let context = &mut context;
    // 分岐本体を async ブロックに閉じ込め、`?` が `run` を抜けないようにする。
    // `context.client.next_event()` の結果とピア要求への応答 (`serve_peer_request`) は
    // どちらも transport I/O を行い、セッション終了後は
    // `TransportError::ConnectionClosed` を返す。
    // `break 'main` はブロックの外に出す (ブロックの中では外側のループを
    // 抜けられない) ため、ブロックは「ループを抜けるか」を返す。
    let outcome: Result<bool> = async {
        match notable? {
            Some(ClientEvent::Session(SessionEvent::GoawayReceived {
                new_session_uri,
                timeout,
                on_request_stream,
            })) => handle_goaway_event(context, new_session_uri, timeout, on_request_stream).await,
            Some(ClientEvent::Session(SessionEvent::CloseSession(err))) => {
                tracing::warn!("Session closed: {:#x} {}", err.code, err.reason);
                Ok(true)
            }
            Some(ClientEvent::Session(SessionEvent::PeerClosed(err))) => {
                // peer 起点の終了。peer の transport は既に閉じているため
                // 終了コードを送り返さず、終了理由を記録して後始末へ進む
                tracing::warn!("Session closed by peer: {:#x} {}", err.code, err.reason);
                Ok(true)
            }
            Some(ClientEvent::Request(request)) => {
                handle_publisher_request_event(context, request).await
            }
            Some(ClientEvent::Session(event)) => {
                handle_publisher_session_event(context, event).await
            }
            Some(ClientEvent::RequestUpdate(update)) => {
                handle_publisher_update_event(context, update).await
            }
            _ => Ok(false),
        }
    }
    .await;
    match outcome {
        // セッションが終了した (peer 起点の終了通知 / 自側で検出した違反の双方)。
        // 終了時の後始末へ進む
        Ok(true) => {
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        Ok(false) => {}
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        Err(e) if is_peer_stream_reset(&e) => {
            // peer が bidi request stream を cancel した (§6.4.2.3)。該当 request
            // だけが終端するため、パイプラインは継続する
            tracing::info!("Request stream was reset by peer; continuing");
        }
        Err(e) => {
            // MOQT メッセージの encode / decode 失敗は終了コード付きで閉じる
            close_on_message_error(context.client, &e).await;
            return Err(e);
        }
    }
    Ok(LoopFlow::Continue)
}

pub(super) async fn run_publisher_loop(mut state: PublisherPipelineState<'_>) -> Result<()> {
    'main: loop {
        // cmaf のカタログ確定と、公開後に保持 sample を送る処理を先に進める。初回送出が
        // 完了していない間はメディア入力の分岐を止めているため、ここで送り終えてから
        // 新しい入力を読む
        if let LoopFlow::Break = process_cmaf_pipeline(&mut state).await? {
            break 'main;
        }
        tokio::select! {
            video_input = state.video_input_rx.recv(), if state.config.video_enabled && cmaf_accepts_media_input(&state) => {
                match handle_video_input(&mut state, video_input).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            audio_input = state.audio_input_rx.recv(), if state.config.audio_enabled && cmaf_accepts_media_input(&state) => {
                match handle_audio_input(&mut state, audio_input).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            notable = state.client.next_event() => {
                match handle_notable_event(&mut state, notable).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            migration_outcome = wait_migration_result(&mut *state.migration_rx) => {
                match handle_migration_outcome(&mut state, migration_outcome).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            Some(event) = state.request_migration_rx.recv() => {
                match handle_request_migration_event(&mut state, event).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            wt_state = wait_wt_session_change(&mut *state.wt_session_state_rx) => {
                if let LoopFlow::Break = handle_wt_session_state(&mut state, wt_state).await {
                    break 'main;
                }
            }
            _ = state.tick_interval.tick() => {
                handle_tick(&mut state);
            }
            _ = state.catalog_republish_interval.tick() => {
                match handle_catalog_republish(&mut state).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            _ = state.shutdown_monitor.recv() => {
                tracing::info!("Shutdown signal received");
                // フェードのために保持している最後の音声チャンクを送ってから抜ける。
                // `ShutdownController::shutdown()` はこのループが終わるまで待つだけで、
                // セッションや data plane を先に閉じないため、ここから送信できる
                if state.config.audio_enabled
                    && let Err(e) = handle_audio_input(&mut state, None).await
                {
                    tracing::warn!("Failed to flush the held audio chunk on shutdown: {e}");
                }
                break;
            }
        }
    }
    Ok(())
}
