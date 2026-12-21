//! GOAWAY による session 移行

use super::*;

/// session のイベント 1 件を処理する
/// control stream の GOAWAY を処理する
/// 同じ session で request を再発行する GOAWAY を処理する
/// GOAWAY の request から再発行対象の track を解決する
pub(super) fn resolve_goaway_republish_kind(
    context: &NextEventContext<'_>,
    request_id: u64,
) -> Option<PublishTrack> {
    let kind = publish_track_for_main_goaway(
        request_id,
        *context.video_request_id,
        *context.audio_request_id,
        *context.sap_timeline_request_id,
        *context.catalog_request_id,
        context
            .video_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .audio_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .sap_timeline_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .catalog_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
    );
    if track_migrated(
        kind,
        context.video_publish_target.is_some(),
        context.audio_publish_target.is_some(),
        context.sap_timeline_publish_target.is_some(),
        context.catalog_publish_target.is_some(),
    ) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that was migrated to another session: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    // 移行の確立中は旧 session で当該 PUBLISH を
    // 再発行しない (同じ track を 2 か所で PUBLISH しない)
    if context.migrating_tracks.contains(&kind) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that is being migrated to another session: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    Some(kind)
}

/// 同じ session で再発行した request の後処理を行う
pub(super) async fn apply_republished_request(
    context: &mut NextEventContext<'_>,
    request_id: u64,
    kind: PublishTrack,
) {
    match republish_request_on_current_session(
        context.client,
        context.config,
        context.namespace,
        request_id,
        kind,
        context.video_request_id,
        context.audio_request_id,
        context.sap_timeline_request_id,
        context.catalog_request_id,
        context.current_video_writer,
        context.current_audio_writer,
        context.current_sap_timeline_writer,
        context.locmaf_audio_group_state,
        context.gop_tracker,
    )
    .await
    {
        Ok(PublishTrack::Catalog) => {
            // カタログは購読を新しく張り直すため、Object を
            // 次の Group で送り直す
            // (draft-ietf-moq-msf-02 §5 (Catalog) /
            // §6.1 (Group numbering))
            // カタログ未確定 (cmaf の確定前) は送出を飛ばし、PUBLISH の張り直しだけを行う
            if context.catalog.publication.can_republish() {
                let sink = catalog_sink(
                    context.client,
                    context.catalog_publish_target.as_ref(),
                    context.handle,
                    context.data_plane,
                    *context.catalog_request_id,
                );
                let result = republish_catalog_at_next_group(
                    context.client,
                    sink,
                    context.handle,
                    context.data_plane,
                    *context.catalog_request_id,
                    context.catalog,
                    context.peer_subscriptions,
                )
                .await;
                if let Some(e) = result.publish_error {
                    tracing::warn!(
                        "Failed to republish the catalog after re-issuing its PUBLISH: {e}"
                    );
                }
            }
        }
        Ok(PublishTrack::Audio) => {
            // 新しい購読の最初の音声 Object に Audio Config を
            // 載せ直す
            *context.audio_config_sent = false;
        }
        Ok(PublishTrack::Video) => {}
        Ok(PublishTrack::SapTimeline) => {}
        Ok(PublishTrack::Unknown) => {}
        Err(e) => {
            tracing::warn!("Failed to re-issue the request after a request-scoped GOAWAY: {e}");
        }
    }
}

pub(super) async fn republish_request_on_goaway(
    context: &mut NextEventContext<'_>,
    request_id: u64,
) -> Result<bool> {
    // draft-ietf-moq-transport-23 §9.2 (GOAWAY): 空の
    // New Session URI は「現在の session で当該 request を
    // 再発行する」ことを意味する。session は維持する
    //
    // session 全体の移行が進行中なら、当該 request は移行先の
    // session で張り直される。drain 中の session に新しい
    // request を作らないよう、ここでは再発行しない
    // (§9.2: control stream の GOAWAY を受けた側は新しい
    // request を開始しないことが SHOULD)
    if context.migration_rx.is_some() {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY while a session migration is in progress: request_id={request_id}"
        );
        return Ok(false);
    }
    // request 単位移行で side session へ PUBLISH を移した
    // track は、main ループが持つ request id が side
    // session のものになっている。旧 session の GOAWAY
    // は移行前の request id で届くため、移行済みの
    // track は `PublishTarget` が保持する旧 id で照合する
    let Some(kind) = resolve_goaway_republish_kind(context, request_id) else {
        return Ok(false);
    };
    apply_republished_request(context, request_id, kind).await;
    Ok(false)
}

/// request 単位移行の side session へ PUBLISH を移す GOAWAY を処理する
/// GOAWAY の request から移行対象の track を解決する
pub(super) fn resolve_goaway_migration_kind(
    context: &NextEventContext<'_>,
    request_id: u64,
) -> Option<PublishTrack> {
    let kind = publish_track_for_main_goaway(
        request_id,
        *context.video_request_id,
        *context.audio_request_id,
        *context.sap_timeline_request_id,
        *context.catalog_request_id,
        context
            .video_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .audio_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .sap_timeline_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .catalog_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
    );
    if kind == PublishTrack::Unknown {
        tracing::warn!(
            "Ignoring a request-scoped GOAWAY with a new session URI for a request that is not a published track: request_id={request_id}"
        );
        return None;
    }
    if track_migrated(
        kind,
        context.video_publish_target.is_some(),
        context.audio_publish_target.is_some(),
        context.sap_timeline_publish_target.is_some(),
        context.catalog_publish_target.is_some(),
    ) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that was already migrated to another session: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    if context.migrating_tracks.contains(&kind) {
        // 移行の確立中に 2 回目の GOAWAY が来ても二重に
        // 開始しない
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that is already being migrated: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    Some(kind)
}

/// request 単位移行を side session へ委ねる
pub(super) async fn dispatch_track_migration(
    context: &mut NextEventContext<'_>,
    kind: PublishTrack,
    request_id: u64,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    // 移行先 URI の msf fragment の connection が
    // 現在の接続経路と矛盾する場合は移行しない
    // (draft-ietf-moq-msf-02 §11.1.1)
    if let Err(e) = tokio_moq::resolve_transport(Some(context.config.transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        return Ok(false);
    }
    // 期限は GOAWAY の Timeout (0 はローカル既定値)。
    // 接続は期限まで再試行されるが、PUBLISH の再発行は
    // 1 回だけ試す
    let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
    let command = SideSessionCommand::Publish {
        kind,
        old_request_id: request_id,
        deadline,
    };
    // 同じ移行先 URL の side session が既にあれば、その
    // session で PUBLISH を再発行する。1 本の side session
    // を同じ URL を指す複数の track で共有する
    let key = side_session_key(&target.url);
    let existing = context
        .request_migration_sessions
        .get(&key)
        .map(|slot| slot.commands.clone());
    if let Some(commands) = existing {
        // 受信側のタスクが既に終了している場合は送信に
        // 失敗する。Ended の到着を待たずに終了経路へ進む
        if commands.send(command).await.is_err() {
            tracing::warn!(
                "Failed to send a PUBLISH migration command to the existing side session: url={}, kind={kind:?}",
                side_session_url_display(&target.url)
            );
            context.request_migration_sessions.remove(&key);
            return Ok(true);
        }
        tracing::info!(
            "Requested the {kind:?} PUBLISH migration on the existing side session: url={}, request_id={request_id}",
            side_session_url_display(&target.url)
        );
    } else {
        tracing::info!(
            "Starting a background request migration to {}: kind={kind:?}, request_id={request_id}, timeout={timeout}ms, local_default={}",
            side_session_url_display(&target.url),
            deadline.uses_local_default(),
        );
        let (task, commands) = spawn_request_migration(
            context.task_monitor,
            RequestMigrationRequest {
                url: target.url,
                config: context.config.clone(),
                namespace: context.namespace.clone(),
            },
            command,
            context.request_migration_tx.clone(),
        );
        context.request_migration_tasks.push(task);
        context
            .request_migration_sessions
            .insert(key, SideSessionSlot { commands });
    }
    context.migrating_tracks.push(kind);
    // 新 session の PUBLISH が成立するまで旧 session の
    // 配信を止めない (§7.7.1)
    Ok(false)
}

pub(super) async fn migrate_request_on_goaway(
    context: &mut NextEventContext<'_>,
    request_id: u64,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    // draft-ietf-moq-transport-23 §9.2 (GOAWAY): request
    // stream の GOAWAY の New Session URI が別の URL を
    // 指す場合、当該 request だけをその session で再発行
    // する。この example の main ループは 1 つの
    // `MoqtClient` しか所有できないため、専用タスクが
    // side session を確立して PUBLISH を張り、main ループ
    // がその session へ Object を送る (§9.2)。同じ移行先
    // URL を指す複数の PUBLISH は 1 本の side session を
    // 共有する
    if context.migration_rx.is_some() {
        // session 全体の移行が進行中なら、その移行先で
        // 全 track を張り直す。drain 中の session で
        // side session を作らない
        tracing::info!(
            "Ignoring a request-scoped GOAWAY with a new session URI while a session migration is in progress: request_id={request_id}"
        );
        return Ok(false);
    }
    let Some(kind) = resolve_goaway_migration_kind(context, request_id) else {
        return Ok(false);
    };
    dispatch_track_migration(context, kind, request_id, target, timeout).await
}

/// session 全体の移行を開始する GOAWAY を処理する
pub(super) async fn migrate_session_on_goaway(
    context: &mut NextEventContext<'_>,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    if context.migration_rx.is_some() {
        // 移行の最中に 2 回目の GOAWAY が来ても二重移行しない
        tracing::info!("Ignoring a GOAWAY while a session migration is in progress");
        return Ok(false);
    }
    // 移行の連鎖を制限する。拒否したら既存の終了経路へ進む
    if !context.migration_limiter.check_and_record(Instant::now()) {
        tracing::warn!("Refusing to migrate: too many session migrations in the configured window");
        return Ok(true);
    }
    // 移行先 URI の msf fragment の connection が現在の接続経路と
    // 矛盾しないかを確認する (draft-ietf-moq-msf-02 §11.1.1)。
    // 矛盾する場合は移行せず、従来どおり終了する
    if let Err(e) = tokio_moq::resolve_transport(Some(context.config.transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        return Ok(true);
    }
    // draft-ietf-moq-transport-23 §6.6.1 (Graceful Session
    // Migration) / §9.2 (GOAWAY) / §7.7.1 (Graceful Publisher
    // Relay Switchover): 新しい session の確立と PUBLISH の
    // 再発行はバックグラウンドのタスクで行い、その間も旧 session
    // で Object を送り続ける。結果は oneshot で受け取る。
    // 期限は GOAWAY の Timeout (0 はローカル既定値)。
    // draft 由来の規則であり将来の draft 改版で変わる可能性がある
    let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
    tracing::info!(
        "Starting a background session migration to {} (timeout={timeout}ms)",
        target.url.authority
    );
    let (task, receiver) = spawn_migration_task(
        context.config.clone(),
        context.namespace.clone(),
        target.url,
        deadline,
        context.task_monitor.clone(),
    );
    *context.migration_task = Some(task);
    *context.migration_rx = Some(receiver);
    // 新 session の PUBLISH が成立するまで旧 session の配信を
    // 止めない (§7.7.1)
    Ok(false)
}

pub(super) struct MigrationResultContext<'a> {
    pub(super) task_monitor: &'a mut tokio_metrics::TaskMonitor,
    pub(super) config: &'a mut Config,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) catalog: &'a mut CatalogState,
    pub(super) current_video_writer: &'a mut Option<SubgroupWriter>,
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    pub(super) current_sap_timeline_writer: &'a mut Option<SubgroupWriter>,
    pub(super) locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) subscribe_tracks_state: &'a mut SubscribeTracksState,
    pub(super) gop_tracker: &'a mut GopTracker,
    pub(super) session_ended: &'a mut bool,
    pub(super) migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    pub(super) request_migration_rx: &'a mut tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    pub(super) request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    pub(super) request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    pub(super) migrating_tracks: &'a mut Vec<PublishTrack>,
    pub(super) video_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) sap_timeline_publish_target: &'a mut Option<PublishTarget>,
    pub(super) catalog_publish_target: &'a mut Option<PublishTarget>,
    pub(super) old_session_closers: &'a mut Vec<tokio::task::JoinHandle<()>>,
    pub(super) wt_session_state_rx: &'a mut Option<tokio::sync::watch::Receiver<WtSessionState>>,
    pub(super) catalog_request_id: &'a mut u64,
    pub(super) namespace_request_id: &'a mut Option<u64>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) video_request_id: &'a mut Option<u64>,
    pub(super) sap_timeline_request_id: &'a mut Option<u64>,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
    pub(super) migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    pub(super) audio_config_sent: &'a mut bool,
    pub(super) dynamic_tracks: &'a mut Vec<DynamicTrack>,
    pub(super) track_aliases: &'a mut TrackAliasAllocator,
}

/// バックグラウンドの session 移行の結果を処理する
pub(super) async fn handle_migration_outcome(
    state: &mut PublisherPipelineState<'_>,
    migration_outcome: Option<MigrationTaskResult>,
) -> Result<LoopFlow> {
    let mut context = MigrationResultContext {
        task_monitor: &mut *state.task_monitor,
        config: &mut *state.config,
        handle: &mut *state.handle,
        catalog: &mut *state.catalog,
        current_video_writer: &mut *state.current_video_writer,
        current_audio_writer: &mut *state.current_audio_writer,
        current_sap_timeline_writer: &mut *state.current_sap_timeline_writer,
        locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
        peer_subscriptions: &mut *state.peer_subscriptions,
        subscribe_tracks_state: &mut *state.subscribe_tracks_state,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        migration_task: &mut *state.migration_task,
        request_migration_rx: &mut *state.request_migration_rx,
        request_migration_tasks: &mut *state.request_migration_tasks,
        request_migration_sessions: &mut *state.request_migration_sessions,
        migrating_tracks: &mut *state.migrating_tracks,
        video_publish_target: &mut *state.video_publish_target,
        audio_publish_target: &mut *state.audio_publish_target,
        sap_timeline_publish_target: &mut *state.sap_timeline_publish_target,
        catalog_publish_target: &mut *state.catalog_publish_target,
        old_session_closers: &mut *state.old_session_closers,
        wt_session_state_rx: &mut *state.wt_session_state_rx,
        catalog_request_id: &mut *state.catalog_request_id,
        namespace_request_id: &mut *state.namespace_request_id,
        audio_request_id: &mut *state.audio_request_id,
        video_request_id: &mut *state.video_request_id,
        sap_timeline_request_id: &mut *state.sap_timeline_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
        migration_rx: &mut *state.migration_rx,
        audio_config_sent: &mut *state.audio_config_sent,
        dynamic_tracks: &mut *state.dynamic_tracks,
        track_aliases: &mut *state.track_aliases,
    };
    match migration_outcome {
        Some(Ok(migrated)) => {
            // 移行完了: 旧 session から新 session へ参照先をここでまとめて差し替える。
            // draft-ietf-moq-transport-23 §7.7.1 (Graceful Publisher Relay Switchover):
            // 新 session で PUBLISH が成立するまで旧 session の配信を止めない。
            // ここに来た時点で PUBLISH は成立している
            let migrated_tracks = finish_old_session_before_migration(&mut context).await;
            let old_session =
                replace_with_migrated_session(&mut context, migrated, migrated_tracks);
            finish_old_session_after_replacement(&mut context, old_session).await;
            republish_catalog_on_migrated_session(&mut context).await;
            // 結果を受け取ったタスクは完了している。JoinHandle を手放してよい
            *context.migration_task = None;
            *context.migration_rx = None;
        }
        Some(Err(reason)) => {
            tracing::warn!("Session migration failed: {reason}");
            *context.migration_task = None;
            // 移行を諦め、既存の終了経路 (後始末) へ進む
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        None => {}
    }
    Ok(LoopFlow::Continue)
}

/// 移行時に既に request 単位移行で旧 session の PUBLISH を終端した track
pub(super) struct MigratedTracks {
    /// 映像 track の PUBLISH を先に終端したか
    pub(super) video: bool,
    /// 音声 track の PUBLISH を先に終端したか
    pub(super) audio: bool,
    /// SAP Type timeline track の PUBLISH を先に終端したか
    pub(super) sap_timeline: bool,
    /// catalog track の PUBLISH を先に終端したか
    pub(super) catalog: bool,
}

/// 移行前の旧 session の送信を終端し、request 単位移行の残骸を片付ける
///
/// 移行先の session では PUBLISH が成立しているため、旧 session の映像 writer と request
/// 単位移行の side session を止める。旧 session の PUBLISH を既に終端した track の判定結果を
/// 返す (旧 session の終了処理で PUBLISH_DONE を二重に送らないために使う)。
pub(super) async fn finish_old_session_before_migration(
    context: &mut MigrationResultContext<'_>,
) -> MigratedTracks {
    // 旧 session の映像 writer を終端する (§11.3.2)。終端しないと open 中の outgoing stream
    // が残り、旧 session の PUBLISH_DONE が拒否される (§9.9)。filter start は差し替え前の
    // client から取る (request 単位移行で side session へ移した track は、main ループから
    // 購読状態を観測できないため `None` になる)
    if let Some(writer) = context.current_video_writer.take() {
        let start_location = context.video_request_id.and_then(|request_id| {
            publish_start_location(
                context.client,
                context.video_publish_target.as_ref(),
                request_id,
            )
        });
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing video subgroup stream during migration: {e}"
            );
        }
    }
    // 音声も同じく open 中の subgroup stream を終端する。LOCMAF の音声は group の全
    // Object を単一の Subgroup に載せるため、移行先の session では次の group の先頭から
    // 開き直す
    if let Some(writer) = context.current_audio_writer.take() {
        let start_location = context.audio_request_id.and_then(|request_id| {
            publish_start_location(
                context.client,
                context.audio_publish_target.as_ref(),
                request_id,
            )
        });
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing audio subgroup stream during migration: {e}"
            );
        }
        if let Some(state) = context.locmaf_audio_group_state.as_mut() {
            state.reset();
        }
    }
    // SAP Type timeline も Group の間、subgroup stream を開いたままにするため終端する
    if let Some(writer) = context.current_sap_timeline_writer.take() {
        let start_location = context.sap_timeline_request_id.and_then(|request_id| {
            publish_start_location(
                context.client,
                context.sap_timeline_publish_target.as_ref(),
                request_id,
            )
        });
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing SAP Type timeline subgroup stream during migration: {e}"
            );
        }
    }
    // request 単位移行の side session が残っていれば止める。session 全体の移行はすべての
    // track を新しい session で張り直すため、同じ track が 2 つの session から送られない
    // ようにする
    for task in context.request_migration_tasks.drain(..) {
        task.abort();
        let _ = task.await;
        tracing::debug!("Aborted the request migration task after a full session migration");
    }
    // 打ち切ったタスクが送信済みのイベントを捨てる。移行先の session の request id を古い
    // side session のものへ差し替えないためである
    while context.request_migration_rx.try_recv().is_ok() {}
    // URL ごとの side session の slot も破棄する。全 track を新しい session で張り直すため、
    // side session はもう使わない
    context.request_migration_sessions.clear();
    // request 単位移行で旧 session の PUBLISH を既に終端した track は、旧 session の終了処理
    // でも PUBLISH_DONE を送らない。main ループが持つ request id は side session のものに
    // なっており、旧 session の別の request を終端しうるためである
    let migrated_tracks = MigratedTracks {
        video: context.video_publish_target.is_some(),
        audio: context.audio_publish_target.is_some(),
        sap_timeline: context.sap_timeline_publish_target.is_some(),
        catalog: context.catalog_publish_target.is_some(),
    };
    // request 単位移行の送出先を戻す。以降は新しい session の handle / data plane を使う
    *context.video_publish_target = None;
    *context.audio_publish_target = None;
    *context.sap_timeline_publish_target = None;
    *context.catalog_publish_target = None;
    context.migrating_tracks.clear();
    migrated_tracks
}

/// 移行前の旧 session の後始末に使う値
pub(super) struct OldSession {
    /// 旧 session の client
    pub(super) client: MoqtClient,
    /// 旧 session の映像 PUBLISH の request id
    pub(super) video_request_id: Option<u64>,
    /// 旧 session の音声 PUBLISH の request id
    pub(super) audio_request_id: Option<u64>,
    /// 旧 session の SAP Type timeline PUBLISH の request id
    pub(super) sap_timeline_request_id: Option<u64>,
    /// 旧 session の catalog PUBLISH の request id
    pub(super) catalog_request_id: u64,
    /// request 単位移行で旧 session の PUBLISH を既に終端した track
    pub(super) migrated_tracks: MigratedTracks,
}

/// 移行先の session を現在の session として差し替える
///
/// 旧 session の client と request id は後始末のために返す。`config.url` を新しい URL へ
/// 更新する前に cat の変更を比較し、認可トークンが変わった場合はカタログを組み直す。
pub(super) fn replace_with_migrated_session(
    context: &mut MigrationResultContext<'_>,
    migrated: MigratedSession,
    migrated_tracks: MigratedTracks,
) -> OldSession {
    let MigratedSession { url, session } = migrated;
    let PublisherSession {
        client: new_client,
        data_plane: new_data_plane,
        video_request_id: new_video_request_id,
        audio_request_id: new_audio_request_id,
        sap_timeline_request_id: new_sap_timeline_request_id,
        catalog_request_id: new_catalog_request_id,
        namespace_request_id: new_namespace_request_id,
    } = session;
    // 旧 session の終了 (PUBLISH_DONE と NO_ERROR の close) は main ループを止めないよう
    // 別タスクに任せる。GOAWAY の Timeout 分は待たない
    let old_client = std::mem::replace(context.client, new_client);
    let old_video_request_id = std::mem::replace(context.video_request_id, new_video_request_id);
    let old_audio_request_id = std::mem::replace(context.audio_request_id, new_audio_request_id);
    let old_sap_timeline_request_id =
        std::mem::replace(context.sap_timeline_request_id, new_sap_timeline_request_id);
    let old_catalog_request_id =
        std::mem::replace(context.catalog_request_id, new_catalog_request_id);
    // 旧 namespace request は旧 session の close で終端し、明示的な撤回や OldSession への
    // 受け渡しはしない。新しい session では PUBLISH_NAMESPACE を再告知済みである。
    *context.namespace_request_id = new_namespace_request_id;
    // 移行先の cat が変わると catalog の track の authInfo を載せ替える必要がある
    // (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))。`config.url` を新しい URL に
    // 更新する前に比較する
    // カタログ未確定 (cmaf の確定前) は作り直さない。確定時の手順が、その時点の
    // `cat_tokens` で組み立てる
    if context.catalog.publication.can_republish()
        && cat_tokens_changed(&context.config.url.cat_tokens, &url.cat_tokens)
    {
        match context.catalog.json_with_emsg_and_sap_timeline(
            &url.cat_tokens,
            catalog_emsg_params(context.config),
            context.config.sap_timeline,
        ) {
            Ok(rebuilt) => {
                if let Some(published) = context.catalog.publication.published.as_mut() {
                    published.json = rebuilt;
                }
                tracing::info!(
                    "Rebuilt the MSF catalog for the migrated session's C4M authorization tokens"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to rebuild the MSF catalog for the migrated session's C4M authorization tokens: {e}"
                );
            }
        }
    }
    // 以降の送信は新しい session の handle / data plane を使う
    *context.data_plane = new_data_plane;
    *context.handle = context.client.handle();
    context.config.url = url;
    *context.wt_session_state_rx = context.client.wt_session_state();
    // 新しい session の最初の音声 Object に Audio Config を載せ直す
    // (Audio Config は最初にフィルタを通過した Object にだけ載せるため)
    *context.audio_config_sent = false;
    // 新しい session では旧 Group を継続できないため、次のキーフレームで新しい Group を
    // 開始する。エンコーダ経路は次のフレームでキーフレームを要求し、切替の空白を短くする
    context.gop_tracker.request_new_group();
    OldSession {
        client: old_client,
        video_request_id: old_video_request_id,
        audio_request_id: old_audio_request_id,
        sap_timeline_request_id: old_sap_timeline_request_id,
        catalog_request_id: old_catalog_request_id,
        migrated_tracks,
    }
}

/// 旧 session の受信 SUBSCRIBE の writer を閉じ、旧 session の終了を別タスクへ任せる
pub(super) async fn finish_old_session_after_replacement(
    context: &mut MigrationResultContext<'_>,
    old_session: OldSession,
) {
    // 旧 session の受信 SUBSCRIBE 購読の writer を閉じる (open 中の outgoing stream が
    // 残っていると旧 session の PUBLISH_DONE が拒否される。§9.9)。Session は入れ替わるため
    // 受信 SUBSCRIBE の購読も旧 session で終端される
    for peer in context.peer_subscriptions.iter_mut() {
        peer.ended = true;
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(
                    old_session
                        .client
                        .subscription_filter_start(peer.request_id),
                )
                .await
        {
            tracing::debug!(
                "Failed to finish a peer subscription stream during migration: request_id={}, {e}",
                peer.request_id
            );
        }
    }
    let mut peer_request_ids: Vec<u64> = context
        .peer_subscriptions
        .iter()
        .map(|peer| peer.request_id)
        .collect();
    // PUBLISH_OK 待ちの派生 PUBLISH も旧 session では購読状態が Pending のため、
    // PUBLISH_DONE で終端してから破棄する (draft-ietf-moq-transport-23 §3.1 / §9.9)
    peer_request_ids.extend(
        context
            .subscribe_tracks_state
            .pending_publishes
            .iter()
            .map(|peer| peer.request_id),
    );
    // 動的 Track は移行せず、旧 session で PUBLISH_DONE(GOING_AWAY) を送って終了する
    peer_request_ids.extend(context.dynamic_tracks.iter().map(|track| track.request_id));
    peer_request_ids.sort_unstable();
    peer_request_ids.dedup();
    // 旧 session の終了は main ループを止めないよう別タスクに任せる。
    // JoinHandle は run の終了時に打ち切るため保持する
    let closer = spawn_old_session_close(
        context.task_monitor,
        old_session.client,
        if old_session.migrated_tracks.video {
            None
        } else {
            old_session.video_request_id
        },
        if old_session.migrated_tracks.audio {
            None
        } else {
            old_session.audio_request_id
        },
        if old_session.migrated_tracks.sap_timeline {
            None
        } else {
            old_session.sap_timeline_request_id
        },
        if old_session.migrated_tracks.catalog {
            None
        } else {
            Some(old_session.catalog_request_id)
        },
        peer_request_ids,
    );
    context.old_session_closers.push(closer);
    // 受信 SUBSCRIBE の購読は旧 session の PUBLISH_DONE で終端したため、新 session では送出
    // しない (移行後に再確立しない。購読者が必要なら再度 SUBSCRIBE する)
    context.peer_subscriptions.clear();
    for track in context.dynamic_tracks.drain(..) {
        track.task.abort();
        context.track_aliases.release(track.alias);
        context.catalog.remove_dynamic_track(&track.track_name);
    }
    if let Err(e) = context.catalog.refresh_published_json(
        &context.config.url.cat_tokens,
        catalog_emsg_params(context.config),
        context.config.sap_timeline,
    ) {
        tracing::warn!("Failed to rebuild the catalog after removing dynamic tracks: {e}");
    }
    // SUBSCRIBE_TRACKS の要求と PUBLISH_OK 待ちの派生 PUBLISH も旧 session のものなので
    // 破棄する。新 session の Request ID は再採番されるため、残すと別の要求と衝突する
    context.subscribe_tracks_state.requests.clear();
    context.subscribe_tracks_state.pending_publishes.clear();
    tracing::info!(
        "Migrated the publisher session to {}",
        context.config.url.authority
    );
}

/// 新しい session でカタログを次の Group で送り直す
///
/// draft-ietf-moq-msf-02 §5 (Catalog) / §6.1 (Group numbering)
pub(super) async fn republish_catalog_on_migrated_session(
    context: &mut MigrationResultContext<'_>,
) {
    // カタログ未確定 (cmaf の確定前) はセッション移行後も未確定のまま続け、確定した時点で
    // カタログを送る
    if !context.catalog.publication.can_republish() {
        return;
    }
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
        tracing::warn!("Failed to republish the catalog on the new session: {e}");
    }
}

/// GOAWAY ごとに publisher が取る動作
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY) の
/// 適用範囲と New Session URI から決まる。draft 由来の規則であり将来の draft 改版で
/// 変わる可能性がある。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GoawayAction {
    /// control stream の GOAWAY。session 全体をバックグラウンドで移行する
    MigrateSession,
    /// request stream の GOAWAY だが、New Session URI が現在の URL と同じである
    ///
    /// 当該 PUBLISH を現在の session で再発行する。
    RepublishRequest(u64),
    /// request stream の GOAWAY で、New Session URI が別の URL を指している
    ///
    /// 当該 PUBLISH だけを専用タスクが確立した side session で再発行する。同じ移行先 URL を
    /// 指す複数の PUBLISH は 1 本の side session を共有する。
    MigrateRequest(u64),
}

/// GOAWAY の適用範囲と New Session URI から publisher の動作を決める
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): "Upon receiving a GOAWAY on a request stream,
/// the endpoint SHOULD re-issue that specific request on a session at the specified URI (or
/// the current session if no URI is provided), and close the old request stream using the
/// appropriate mechanism"。New Session URI が空か現在の URL と同じなら現在の session で
/// 再発行し、別の URL なら side session を確立して移行する。draft 由来の規則であり将来の
/// draft 改版で変わる可能性がある。
pub(super) fn goaway_action(scope: MigrationScope, same_session: bool) -> GoawayAction {
    match scope {
        MigrationScope::Session => GoawayAction::MigrateSession,
        MigrationScope::Request(request_id) => {
            if same_session {
                GoawayAction::RepublishRequest(request_id)
            } else {
                GoawayAction::MigrateRequest(request_id)
            }
        }
    }
}

/// publisher が PUBLISH している track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublishTrack {
    /// 映像トラック
    Video,
    /// 音声トラック
    Audio,
    /// SAP Type timeline トラック
    SapTimeline,
    /// MSF カタログトラック
    Catalog,
    /// この publisher の PUBLISH ではない (配信していない track、PUBLISH_NAMESPACE など)
    Unknown,
}

/// request id がどの PUBLISH に対応するかを返す
///
/// GOAWAY は送信済みの PUBLISH の request id で通知されるため、再発行する track をこの
/// 対応で決める。request id は session 内で一意であり、映像 / 音声 / カタログの PUBLISH が
/// 同じ id を持つことはない。
///
/// 渡す request id は **main session のもの**でなければならない。request 単位移行で
/// side session へ PUBLISH を移した track は main ループが持つ `*_request_id` が side
/// session のものに差し替わっているため、GOAWAY の照合には
/// [`publish_track_for_main_goaway`] を使う。
pub(super) fn publish_track_for_request(
    request_id: u64,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
    catalog_request_id: u64,
) -> PublishTrack {
    if video_request_id == Some(request_id) {
        PublishTrack::Video
    } else if audio_request_id == Some(request_id) {
        PublishTrack::Audio
    } else if sap_timeline_request_id == Some(request_id) {
        PublishTrack::SapTimeline
    } else if catalog_request_id == request_id {
        PublishTrack::Catalog
    } else {
        PublishTrack::Unknown
    }
}

/// main session の GOAWAY の request id から track を引く
///
/// request 単位移行で side session へ PUBLISH を移した track は、main ループが持つ
/// `*_request_id` が side session の id に差し替わっている。main session の GOAWAY は
/// 移行前の request id で届くため、移行済みの track は [`PublishTarget::old_request_id`]
/// で照合し、移行していない track は `*_request_id` (そのまま main session の id) で
/// 照合する。side session の request id は session ごとに 0 から採番されるため、未移行の
/// track の request id と数値が一致しうる。この区別をしないと、未移行の track の GOAWAY
/// を移行済みの別 track のものと取り違える。
#[expect(
    clippy::too_many_arguments,
    reason = "main session の request id と side session へ移行した track の旧 request id を track ごとに照合するため"
)]
pub(super) fn publish_track_for_main_goaway(
    request_id: u64,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
    catalog_request_id: u64,
    video_old_request_id: Option<u64>,
    audio_old_request_id: Option<u64>,
    sap_timeline_old_request_id: Option<u64>,
    catalog_old_request_id: Option<u64>,
) -> PublishTrack {
    publish_track_for_request(
        request_id,
        video_old_request_id.or(video_request_id),
        audio_old_request_id.or(audio_request_id),
        sap_timeline_old_request_id.or(sap_timeline_request_id),
        catalog_old_request_id.unwrap_or(catalog_request_id),
    )
}

/// track の固定 Track Alias を返す
///
/// 同じ track は session を移しても同じ Track Alias を使い続ける (§3.1.3 (Track Alias))。
/// `PublishTrack::Unknown` は PUBLISH を持たないため alias も無い。
pub(super) fn track_alias(kind: PublishTrack) -> Option<u64> {
    match kind {
        PublishTrack::Video => Some(VIDEO_TRACK_ALIAS),
        PublishTrack::Audio => Some(AUDIO_TRACK_ALIAS),
        PublishTrack::SapTimeline => Some(SAP_TIMELINE_TRACK_ALIAS),
        PublishTrack::Catalog => Some(CATALOG_TRACK_ALIAS),
        PublishTrack::Unknown => None,
    }
}

/// track が request 単位移行で side session へ PUBLISH を移しているか
///
/// 移行した track は main ループが持つ request id が side session のものになっており、
/// 旧 session の request id とは対応しない。main session の GOAWAY を照合するときは
/// [`publish_track_for_main_goaway`] が [`PublishTarget::old_request_id`] で旧 id を引く
/// ため、この判定で移行済みの track を対象から外す。
pub(super) fn track_migrated(
    kind: PublishTrack,
    video_migrated: bool,
    audio_migrated: bool,
    sap_timeline_migrated: bool,
    catalog_migrated: bool,
) -> bool {
    match kind {
        PublishTrack::Video => video_migrated,
        PublishTrack::Audio => audio_migrated,
        PublishTrack::SapTimeline => sap_timeline_migrated,
        PublishTrack::Catalog => catalog_migrated,
        PublishTrack::Unknown => false,
    }
}

/// PUBLISH した track の Object を送る session のハンドル一式
///
/// request stream の GOAWAY で別 URL の session へ PUBLISH を移した track は、main ループが
/// 持つ session ではなく side session の handle / data plane で Object を送る。移行していない
/// track は `None` であり、main ループが持つ handle / data plane を使う。
pub(super) struct PublishTarget {
    /// 移行前の main session の request id
    ///
    /// main ループが持つ `*_request_id` は移行後に side session の id へ差し替わる。
    /// main session の GOAWAY を照合するときはこの id を使う
    /// ([`publish_track_for_main_goaway`])。
    pub(super) old_request_id: u64,
    /// side session でストリームを開くハンドル
    pub(super) handle: StreamHandle,
    /// side session の Session を駆動するハンドル
    pub(super) data_plane: DataPlaneHandle,
}

/// track の Object を送る handle と data plane を選ぶ
///
/// side session へ移行した track (`Some`) はその session のものを、移行していない track は
/// main ループが持つ現在の session のものを返す。
pub(super) fn publish_sink<'a>(
    migrated: Option<&'a PublishTarget>,
    handle: &'a StreamHandle,
    data_plane: &'a DataPlaneHandle,
) -> (&'a StreamHandle, &'a DataPlaneHandle) {
    match migrated {
        Some(target) => (&target.handle, &target.data_plane),
        None => (handle, data_plane),
    }
}

/// track の Object を送るときの購読の Start Location を返す
///
/// request 単位移行で side session へ移した track は、side session の購読状態を main ループ
/// から観測できない。移行直後の PUBLISH はフィルタ無しで確立しており、side session の
/// `MoqtClient` を所有するタスクだけが REQUEST_UPDATE を処理するため、ここでは `None`
/// (Location Filter 無し) を返す。`None` は省略した Object を配送対象とみなすため、writer の
/// 終端は RESET 側に倒れる (安全側)。
pub(super) fn publish_start_location(
    client: &MoqtClient,
    migrated: Option<&PublishTarget>,
    request_id: u64,
) -> Option<Location> {
    if migrated.is_some() {
        None
    } else {
        client.subscription_filter_start(request_id)
    }
}

/// 移行タスクが確立した新しい session
pub(super) struct MigratedSession {
    /// 移行先として使った URL (切替時に `config.url` へ反映する)
    pub(super) url: ServerUrl,
    /// 確立済みの publisher session
    pub(super) session: PublisherSession,
}

/// バックグラウンド移行タスクの結果
///
/// 失敗の理由は main ループがログに出すだけであるため、`Error` を task 境界へ持ち出さず
/// 表示文字列で運ぶ (oneshot で送る型を `Send` に保つ)。
pub(super) type MigrationTaskResult = std::result::Result<MigratedSession, String>;

/// バックグラウンドで publisher session を移行する
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §7.7.1 (Graceful
/// Publisher Relay Switchover): 新しい session の確立と PUBLISH の再発行はバックグラウンドで
/// 行い、その間も呼び出し側は旧 session で Object を送り続ける。期限 (GOAWAY の Timeout) を
/// 過ぎたら移行を打ち切る。draft 由来の規則であり将来の draft 改版で変わる可能性がある。
pub(super) async fn migrate_publisher_session(
    config: Config,
    namespace: TrackNamespace,
    target_url: ServerUrl,
    deadline: MigrationDeadline,
    task_monitor: tokio_metrics::TaskMonitor,
) -> MigrationTaskResult {
    match establish_publisher_session_with_retry(
        &config,
        &target_url,
        &namespace,
        &task_monitor,
        deadline,
    )
    .await
    {
        Ok(session) => {
            tracing::info!(
                "Established the new session for migration: authority={}",
                target_url.authority
            );
            Ok(MigratedSession {
                url: target_url,
                session,
            })
        }
        Err(e) => {
            tracing::warn!("Failed to establish the new session for migration: {e}");
            Err(e.to_string())
        }
    }
}

/// 移行タスクを起動し、JoinHandle と結果を受け取る oneshot を返す
///
/// 移行タスクは新しい session を確立して PUBLISH を張り、結果を oneshot で main ループへ返す。
/// main ループは結果を受け取るまで旧 session で配信を続ける (§7.7.1)。
/// JoinHandle は run の終了時に打ち切るために呼び出し側が保持する
/// ([`std::mem::drop`] すると detach され、移行先 session が close されないまま残る)。
pub(super) fn spawn_migration_task(
    config: Config,
    namespace: TrackNamespace,
    target_url: ServerUrl,
    deadline: MigrationDeadline,
    task_monitor: tokio_metrics::TaskMonitor,
) -> (
    tokio::task::JoinHandle<()>,
    oneshot::Receiver<MigrationTaskResult>,
) {
    let (tx, rx) = oneshot::channel();
    // 移行タスクのメトリクスも同じモニタで集計する
    let monitor = task_monitor.clone();
    let handle = tokio::spawn(monitor.instrument(async move {
        let result =
            migrate_publisher_session(config, namespace, target_url, deadline, task_monitor).await;
        // main ループが既に終了している場合 (移行結果はもう誰も読まない) だけ失敗する
        if tx.send(result).is_err() {
            tracing::debug!("Dropping the migration result");
        }
    }));
    (handle, rx)
}

/// 移行後の旧 session を終了するタスクを起動する
///
/// 旧 session の PUBLISH に PUBLISH_DONE を送り、NO_ERROR で閉じる
/// (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.9 (PUBLISH_DONE))。
/// GOAWAY の Timeout は待たない。待つと main ループを塞ぐためである。戻り値の JoinHandle は
/// run の終了時に打ち切るために呼び出し側が保持する (detach すると run 終了後も旧 session の
/// close が残る)。
pub(super) fn spawn_old_session_close(
    task_monitor: &tokio_metrics::TaskMonitor,
    old_client: MoqtClient,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
    catalog_request_id: Option<u64>,
    peer_request_ids: Vec<u64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(task_monitor.clone().instrument(async move {
        shutdown_old_session(
            old_client,
            video_request_id,
            audio_request_id,
            sap_timeline_request_id,
            catalog_request_id,
            peer_request_ids,
        )
        .await;
    }))
}

/// 移行後の旧 session を終了する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) / §6.6.1 (Graceful Session Migration):
/// 旧 session の PUBLISH に PUBLISH_DONE を送り、open 中の outgoing stream が無い状態で
/// NO_ERROR で閉じる。呼び出し側はこの関数を呼ぶ前に映像の subgroup stream を終端している。
/// GOAWAY の Timeout 分は待たない (移行に要した時間は GOAWAY の期限 (絶対時刻) から既に
/// 差し引かれている)。close は main ループを止めないよう別タスクで行う。
pub(super) async fn shutdown_old_session(
    mut client: MoqtClient,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
    catalog_request_id: Option<u64>,
    peer_request_ids: Vec<u64>,
) {
    // PUBLISH した track を PUBLISH_DONE で終端する。映像の subgroup stream は呼び出し側が
    // 終端済みであり、全 outgoing stream が閉じているため PUBLISH_DONE を送れる (§9.9)。
    // 受信 SUBSCRIBE で確立した購読にも PUBLISH_DONE を送る
    // (draft-ietf-moq-transport-23 §6.4.2.2 の MUST)
    let mut pairs: Vec<(&str, Option<u64>)> = vec![
        ("video", video_request_id),
        ("audio", audio_request_id),
        ("sap timeline", sap_timeline_request_id),
        ("catalog", catalog_request_id),
    ];
    for request_id in peer_request_ids {
        pairs.push(("peer subscribe", Some(request_id)));
    }
    for (track, request_id) in pairs {
        let Some(request_id) = request_id else {
            continue;
        };
        if let Err(e) = client
            .send_publish_done(request_id, PUBLISH_DONE_GOING_AWAY, "")
            .await
        {
            tracing::debug!(
                "Failed to send PUBLISH_DONE for the {track} track on the old session: {e}"
            );
        }
    }
    // draft-ietf-moq-transport-23 §6.6.1: 新しい session へ移行したため旧 session は
    // NO_ERROR で閉じる。GOAWAY を送った peer もこの close で drain を終えられる
    if let Err(e) = client.close(0, "").await {
        tracing::debug!("Failed to close the old session after migration: {e}");
    }
}

/// バックグラウンド移行タスクの完了を待つ
///
/// 移行していないとき (`None`) は永久に pending にして select の分岐を実質無効にする。
pub(super) async fn wait_migration_result(
    receiver: &mut Option<oneshot::Receiver<MigrationTaskResult>>,
) -> Option<MigrationTaskResult> {
    let Some(receiver) = receiver.as_mut() else {
        std::future::pending::<()>().await;
        return None;
    };
    // 送信側が結果を送らずに終了した (移行タスクのパニックなど) 場合も失敗として扱う
    Some(match receiver.await {
        Ok(result) => result,
        Err(e) => Err(e.to_string()),
    })
}

/// WebTransport セッション状態の変化を待つ
///
/// `None` (QUIC 直接接続 / QMux) は drain の通知が無いため永久に pending にして分岐を
/// 実質無効にする。送信側が消えた場合も `None` を返し、呼び出し側は通常の終了経路に任せる。
pub(super) async fn wait_wt_session_change(
    receiver: &mut Option<watch::Receiver<WtSessionState>>,
) -> Option<WtSessionState> {
    let Some(receiver) = receiver.as_mut() else {
        std::future::pending::<()>().await;
        return None;
    };
    match receiver.changed().await {
        Ok(()) => Some(*receiver.borrow_and_update()),
        Err(_) => None,
    }
}

/// request stream の GOAWAY で当該 PUBLISH を現在の session で再発行する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream の GOAWAY は、指定 URI (空なら
/// 現在の session) で当該 request を再発行することを求める。ここでは New Session URI が現在の
/// URL と同じ場合を扱い、request id を新しい PUBLISH のものへ差し替える。Track Alias は
/// track ごとに固定であり、同じ track の再 PUBLISH では同じ alias を使い続ける
/// (§3.1.3 (Track Alias))。旧 request は PUBLISH_DONE で終端する。draft 由来の規則であり
/// 将来の draft 改版で変わる可能性がある。
///
/// `kind` は呼び出し側が [`publish_track_for_request`] で解決した track である。request 単位
/// 移行で side session へ移した track は、main ループが持つ request id が side session の
/// ものになっているため、呼び出し側が対象から外してから呼ぶ。
///
/// 戻り値は再発行した track である。カタログは再発行後に Object を送り直す必要があり、
/// 映像は新しい Group を開始する必要があるため、呼び出し側が戻り値を見て続きを行う。
#[expect(
    clippy::too_many_arguments,
    reason = "main ループが持つ PUBLISH ごとの状態をまとめて更新するため"
)]
pub(super) async fn republish_request_on_current_session(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
    request_id: u64,
    kind: PublishTrack,
    video_request_id: &mut Option<u64>,
    audio_request_id: &mut Option<u64>,
    sap_timeline_request_id: &mut Option<u64>,
    catalog_request_id: &mut u64,
    current_video_writer: &mut Option<SubgroupWriter>,
    current_audio_writer: &mut Option<SubgroupWriter>,
    current_sap_timeline_writer: &mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &mut Option<LocmafGroupState>,
    gop_tracker: &mut GopTracker,
) -> Result<PublishTrack> {
    match kind {
        PublishTrack::Video => {
            // 新しい PUBLISH の確立を待ってから旧 request を終端する。その間も旧 request の
            // 購読には届き続ける (§7.7.1 の publisher switchover)
            let new_request_id = publish_video_track(client, config, namespace).await?;
            // 旧 request の subgroup stream を先に閉じる。open 中の stream が残っていると
            // PUBLISH_DONE が拒否される (§9.9)
            if let Some(writer) = current_video_writer.take() {
                let start_location =
                    (*video_request_id).and_then(|rid| client.subscription_filter_start(rid));
                if let Err(e) = writer.finish(start_location).await {
                    tracing::debug!(
                        "Failed to finish the outgoing video subgroup stream after a request-scoped GOAWAY: {e}"
                    );
                }
            }
            let previous_request_id = video_request_id.replace(new_request_id);
            // 新しい request では次のキーフレームから新しい Group を開始する。エンコーダ経路は
            // 次のフレームでキーフレームを要求し、切替の空白を 1 GOP より短くする
            gop_tracker.request_new_group();
            if let Some(previous_request_id) = previous_request_id {
                send_publish_done_best_effort(client, previous_request_id, "video").await;
            }
        }
        PublishTrack::Audio => {
            let new_request_id = publish_audio_track(client, config, namespace).await?;
            // 旧 request の subgroup stream を先に閉じる。open 中の stream が残っていると
            // PUBLISH_DONE が拒否される (§9.9)。LOCMAF の音声は次の group の先頭から
            // 開き直すため、参照状態も捨てる
            if let Some(writer) = current_audio_writer.take() {
                let start_location =
                    (*audio_request_id).and_then(|rid| client.subscription_filter_start(rid));
                if let Err(e) = writer.finish(start_location).await {
                    tracing::debug!(
                        "Failed to finish the outgoing audio subgroup stream after a request-scoped GOAWAY: {e}"
                    );
                }
                if let Some(state) = locmaf_audio_group_state.as_mut() {
                    state.reset();
                }
            }
            let previous_request_id = audio_request_id.replace(new_request_id);
            if let Some(previous_request_id) = previous_request_id {
                send_publish_done_best_effort(client, previous_request_id, "audio").await;
            }
        }
        PublishTrack::SapTimeline => {
            let new_request_id = publish_sap_timeline_track(client, config, namespace).await?;
            // 旧 request の subgroup stream を先に閉じる。open 中の stream が残っていると
            // PUBLISH_DONE が拒否される (§9.9)。次の Group の先頭 Object から開き直す
            if let Some(writer) = current_sap_timeline_writer.take() {
                let start_location = (*sap_timeline_request_id)
                    .and_then(|rid| client.subscription_filter_start(rid));
                if let Err(e) = writer.finish(start_location).await {
                    tracing::debug!(
                        "Failed to finish the outgoing SAP Type timeline subgroup stream after a request-scoped GOAWAY: {e}"
                    );
                }
            }
            let previous_request_id = sap_timeline_request_id.replace(new_request_id);
            if let Some(previous_request_id) = previous_request_id {
                send_publish_done_best_effort(client, previous_request_id, "sap timeline").await;
            }
        }
        PublishTrack::Catalog => {
            let new_request_id = publish_catalog_track(client, namespace).await?;
            let previous_request_id = std::mem::replace(catalog_request_id, new_request_id);
            send_publish_done_best_effort(client, previous_request_id, "catalog").await;
        }
        PublishTrack::Unknown => {
            tracing::warn!(
                "Received a request-scoped GOAWAY for a request that is not a published track: request_id={request_id}"
            );
        }
    }
    Ok(kind)
}
