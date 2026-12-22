//! データストリーム受信ループと session イベント処理

use super::*;

/// 受信ループの 1 つの分岐を処理した後の流れ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoopFlow {
    /// 受信を続ける
    Continue,
    /// 受信ループを抜けて終了処理へ進む
    Break,
}

/// 空いた処理枠のぶんだけ、待機中の data stream の処理タスクを起動する
///
/// `permit` は使った分だけ取るため、枠が無いときは 1 つも取らずにすぐ戻る。
pub(super) fn spawn_pending_streams(state: &mut PipelineState) {
    let PipelineState {
        task_monitor,
        frame_tx,
        audio_tx,
        display_backlog,
        playback,
        data_plane,
        track_map,
        fetch_targets,
        video_codec,
        stream_media,
        video_decode_order,
        group_switch,
        object_mode_video,
        audio_params,
        audio_codec,
        catalog_compression,
        url,
        audio_decoder,
        recorder_sender,
        session_generation,
        audio_config_validated_generation,
        audio_catch_up,
        audio_delivery_order,
        video_delivery_order,
        total_streams,
        join_set,
        stream_slots,
        pending_subgroups,
        pending_streams,
        termination_tx,
        catalog_tx,
        last_received_locations,
        video,
        audio,
        sap_timeline_state,
        ..
    } = state;
    // catalog の変数置換に使う fragment は session の URL から一度だけ作る
    let catalog_fragment_text = catalog_fragment(url);
    // 空いた枠のぶんだけ待機中の stream を処理へ回す。permit は使った分だけ
    // 取るので、枠が無いときは 1 つも取らずにすぐ抜ける
    while let Ok(permit) = std::sync::Arc::clone(stream_slots).try_acquire_owned() {
        let Some(stream) = pending_streams.pop_front() else {
            // 枠を余分に取ってしまったので返す
            drop(permit);
            break;
        };
        *total_streams += 1;
        // alias の対応表はタスクごとに複製する (移行で書き換わっても
        // 既に処理中の stream の解釈は変わらない)
        let track_map_snapshot = track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone();
        spawn_stream_task(
            join_set,
            task_monitor,
            stream,
            permit,
            stream_slots,
            StreamTaskContext {
                data_plane: data_plane.clone(),
                track_map: track_map_snapshot,
                fetch_targets: std::sync::Arc::clone(fetch_targets),
                video_codec: video_codec.clone(),
                audio_codec: audio_codec.clone(),
                media: std::sync::Arc::clone(stream_media),
                audio_params: *audio_params,
                frame_tx: frame_tx.clone(),
                audio_tx: audio_tx.clone(),
                stream_num: *total_streams,
                display_backlog: std::sync::Arc::clone(display_backlog),
                video_decode_order: std::sync::Arc::clone(video_decode_order),
                video_delivery_order: std::sync::Arc::clone(video_delivery_order),
                object_mode_video: std::sync::Arc::clone(object_mode_video),
                group_switch: GroupSwitchHandle::new(std::sync::Arc::clone(group_switch)),
                audio_decoder: audio_decoder.clone(),
                audio_config_validated_generation: std::sync::Arc::clone(
                    audio_config_validated_generation,
                ),
                session_generation: *session_generation,
                audio_catch_up: std::sync::Arc::clone(audio_catch_up),
                audio_delivery_order: std::sync::Arc::clone(audio_delivery_order),
                last_received_locations: std::sync::Arc::clone(last_received_locations),
                termination_tx: termination_tx.clone(),
                catalog_tx: catalog_tx.clone(),
                catalog_compression: *catalog_compression,
                catalog_fragment: catalog_fragment_text.clone(),
                pending_subgroups: std::sync::Arc::clone(pending_subgroups),
                playback: *playback,
                recorder: recorder_sender.clone(),
                video: video.clone(),
                audio: audio.clone(),
                sap_timeline_state: std::sync::Arc::clone(sap_timeline_state),
            },
        );
    }
}

/// 受け入れた data stream を処理待ちの列へ積む、または受信ループを終了する
///
/// 枠が空くたびに呼ばれる。stream の受入終了と transport の終了では `peer_ended` を立てて
/// ループを抜ける (WebTransport のセッション終了は異常ではないため info に揃える)。
pub(super) fn handle_accepted_stream(
    state: &mut PipelineState,
    result: std::result::Result<Option<transport::RecvStream>, TransportError>,
) -> LoopFlow {
    let PipelineState {
        pending_streams,
        peer_ended,
        ..
    } = state;
    let stream = match result {
        Ok(Some(s)) => s,
        Ok(None) => {
            tracing::info!("No more data streams");
            *peer_ended = true;
            return LoopFlow::Break;
        }
        Err(e) => {
            // WebTransport のセッション終了 (§6 の CONNECT stream の close /
            // WT_CLOSE_SESSION) と接続クローズは期待される終了であるため、
            // QUIC の `Ok(None)` ("No more data streams") と同じ info に揃える。
            // この分岐は変換前の `TransportError` を持つため、variant で直接判定して
            // 他の accept 失敗のエラーメッセージを変えない
            if matches!(e, TransportError::ConnectionClosed) {
                tracing::info!("Session closed by transport");
            } else {
                tracing::error!("Failed to accept data stream: {e}");
            }
            *peer_ended = true;
            return LoopFlow::Break;
        }
    };
    pending_streams.push_back(stream);
    LoopFlow::Continue
}

/// 購読で届いた catalog の更新を状態へ適用する
///
/// 移行後の再購読の Location Filter に使うため、配送した catalog Object の位置も記録する。
pub(super) fn handle_catalog_object(
    state: &mut PipelineState,
    object: MsfCatalogObject,
) -> LoopFlow {
    let PipelineState {
        catalog_state,
        last_received_locations,
        subscribe_tracks,
        publish_targets,
        fallback_tracks,
        subscribe_tracks_namespace,
        ..
    } = state;
    // 購読で届いた catalog の更新を MSF の配置規則で適用する
    // (draft-ietf-moq-msf-02 §5 (Catalog))。起動時に解決したトラックは
    // 変更しないが、カタログの状態は購読が続く限り最新に保つ
    // 移行後の再購読の Location Filter に使うため、配送した catalog Object の
    // 位置も記録する
    record_last_location(last_received_locations, TrackKind::Catalog, object.location);
    if let Err(e) = apply_catalog_object(catalog_state, object) {
        tracing::warn!("Failed to apply MSF catalog update: {e}");
    }
    if *subscribe_tracks && let Some(catalog) = catalog_state.catalog() {
        if catalog.is_complete {
            tracing::info!("Catalog is complete; ending the pipeline");
            return LoopFlow::Break;
        }
        let default_namespace =
            shiguredo_moqt::msf::serialize_catalog_namespace(subscribe_tracks_namespace).ok();
        let selected_publish: Vec<&PublishPlaybackTarget> = publish_targets
            .iter()
            .filter(|target| !fallback_tracks.contains(&target.kind))
            .collect();
        if !selected_publish.is_empty()
            && selected_publish.iter().all(|target| {
                let target_namespace =
                    shiguredo_moqt::msf::serialize_catalog_namespace(&target.namespace).ok();
                catalog.tracks.iter().any(|track| {
                    track.name.as_bytes() == target.track_name.as_slice()
                        && match track.namespace.as_deref() {
                            Some(namespace) => Some(namespace) == target_namespace.as_deref(),
                            None => target_namespace == default_namespace,
                        }
                        && !track.is_live
                })
            })
        {
            let selected_names: Vec<String> = selected_publish
                .iter()
                .map(|target| String::from_utf8_lossy(&target.track_name).into_owned())
                .collect();
            tracing::info!(
                "All selected PUBLISH media tracks are no longer live: tracks={}; ending the pipeline",
                selected_names.join(",")
            );
            return LoopFlow::Break;
        }
    }
    LoopFlow::Continue
}

/// session のイベント (GOAWAY / 購読の応答 / PUBLISH など) を処理する
///
/// `?` を async ブロックに閉じ込め、transport のエラーを致命エラーへ写すかどうかを
/// イベントの種別ごとに決める。戻り値が [`LoopFlow::Break`] のときは受信ループを抜ける。
/// GOAWAY を受信したときの処理を行う
///
/// control stream の GOAWAY では session 全体の移行を、request stream の GOAWAY では
/// 当該 request だけの移行をバックグラウンドで開始する。移行を行わない場合は
/// `goaway_received` を立てて、購読の終了 (STOP_SENDING) を送る経路へ乗せる。
/// control stream の GOAWAY による session 全体の移行を開始する
///
/// 移行の連鎖を抑え、移行中は二重に移行しない。移行を開始したらバックグラウンドの
/// タスクへ委ね、main ループは旧 session の受信を続ける。
pub(super) async fn handle_session_goaway(
    state: &mut PipelineState,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    let PipelineState {
        url,
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        publish_done_pending,
        permanently_ended_tracks,
        resubscribe_plan,
        last_received_locations,
        goaway_received,
        migration_rx,
        migration_in_progress,
        migration_task,
        migration_boundary_snapshot,
        migration_limiter,
        ..
    } = state;
    // 移行の連鎖を抑え、移行中は二重に移行しない
    match begin_migration(*migration_in_progress, migration_limiter, Instant::now()) {
        MigrationStart::AlreadyInProgress => {
            tracing::debug!("Ignoring a GOAWAY received while a migration is in progress");
            return Ok(false);
        }
        MigrationStart::RateLimited => {
            tracing::warn!(
                "Refusing to migrate the session: too many migrations within {:?}",
                MIGRATION_LIMIT_WINDOW,
            );
            *goaway_received = true;
            return Ok(true);
        }
        MigrationStart::Start => {}
    }
    // 移行先 URI の msf fragment の connection が現在の
    // 接続経路と矛盾する場合は移行しない
    // (draft-ietf-moq-msf-02 §11.1.1)
    if let Err(e) = tokio_moq::resolve_transport(Some(*transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        // GOAWAY を受けた後に終了するため、購読の終了
        // (STOP_SENDING) を送る経路に乗せる
        *goaway_received = true;
        return Ok(true);
    }
    {
        // control stream の GOAWAY: 移行先の確立と購読の
        // 張り直しはバックグラウンドのタスクへ移す。main
        // ループは旧 session の受信、catalog の適用、stream
        // の accept を続ける (§6.6.1)
        let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
        let last_locations = *last_received_locations
            .lock()
            .expect("last locations の lock が poison されていないこと");
        // 別 origin へ移行するときは選択済みの認可トークンを送らない。
        // 移行先 URL の cat_tokens を使う (credential の漏洩を避ける)。authInfo が無い
        // track は空のままにする
        let use_url_auth_tokens = !same_origin(url, &target.url);
        let request = MigrationRequest {
            url: target.url,
            transport: *transport,
            cert: cert.clone(),
            insecure: *insecure,
            multipath: multipath.clone(),
            plan: {
                let (mut plan, resolve_as_ended) = plan_for_migration(
                    resubscribe_plan,
                    permanently_ended_tracks,
                    publish_done_pending,
                );
                if use_url_auth_tokens {
                    plan.use_url_auth_tokens();
                }
                for (request_id, kind) in resolve_as_ended {
                    // 移行開始時点で恒久終了扱いに切り替える
                    // (cleanup 完了を待たずに plan から外す)
                    publish_done_pending.remove(&request_id);
                    permanently_ended_tracks.insert(kind);
                }
                plan
            },
            last_locations,
            deadline,
        };
        *migration_boundary_snapshot = Some(last_locations);
        let (task, receiver) = spawn_migration(task_monitor, request);
        *migration_task = Some(task);
        *migration_rx = Some(receiver);
        *migration_in_progress = true;
        tracing::info!(
            "Started a background migration: timeout={}ms, local_default={}, last_locations={:?}",
            timeout,
            deadline.uses_local_default(),
            last_locations,
        );
        Ok(false)
    }
}

/// request stream の GOAWAY による request 単位の移行を行う
///
/// session は維持し、当該 request だけを別 URL の side session で再発行するか、
/// 同じ URL なら現在の session で再発行する。
/// request stream の GOAWAY の移行先と期限
pub(super) struct GoawayRequestContext {
    /// 移行先の session
    pub(super) target: tokio_moq::MigrationTarget,
    /// GOAWAY を受けた request の Request ID
    pub(super) request_id: u64,
    /// GOAWAY の Timeout (移行期限に使う)
    pub(super) timeout: u64,
    /// この request の移行期限
    pub(super) deadline: MigrationDeadline,
    /// 移行先が別 URL か (false なら同じ session で再発行する)
    pub(super) new_session_url: bool,
}

/// SUBSCRIBE 系 request の GOAWAY を処理する
///
/// request 単位移行の side session で再発行するか、同じ session で再発行して購読状態を
/// 差し替える。
/// SUBSCRIBE 系 request の移行を side session へ委ねる
///
/// 移行先 URL の side session を確立し、同じ URL の session が既にあれば相乗りさせる。
pub(super) async fn dispatch_subscribe_migration(
    state: &mut PipelineState,
    context: &GoawayRequestContext,
    kind: TrackKind,
    shared: RequestMigrationShared,
) -> Result<bool> {
    let GoawayRequestContext {
        ref target,
        request_id,
        timeout,
        deadline,
        ..
    } = *context;
    let PipelineState {
        url,
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        resubscribe_plan,
        last_received_locations,
        request_migration_sessions,
        request_migration_tasks,
        request_migration_tx,
        session_generation,
        ..
    } = state;
    let last_locations = *last_received_locations
        .lock()
        .expect("last locations の lock が poison されていないこと");
    tracing::info!(
        "Requesting a request migration to a new session: kind={kind:?}, request_id={request_id}, timeout={timeout}ms, local_default={}, last_location={:?}",
        deadline.uses_local_default(),
        last_locations.get(kind),
    );
    // side session の世代は旧 session より
    // 新しくする。Audio Config の検証済み
    // 世代と比べ、side session で最初に届いた
    // Audio Config を処理させる。世代は
    // dispatch が session を起動するときだけ
    // 1 本のカウンタから払い出す
    let mut side_session_runtime = SideSessionRuntime {
        sessions: request_migration_sessions,
        tasks: request_migration_tasks,
        task_monitor,
        events: request_migration_tx,
        transport: *transport,
        cert: cert.clone(),
        insecure: *insecure,
        multipath: multipath.clone(),
    };
    // 別 origin へ移行するときは選択済みの認可トークンを送らない。authInfo が無い track は
    // 空のままにする
    let mut plan = resubscribe_plan.clone();
    if !same_origin(url, &target.url) {
        plan.use_url_auth_tokens();
    }
    dispatch_side_session_command(
        &mut side_session_runtime,
        target.url.clone(),
        SideSessionCommand::Reissue {
            kind,
            old_request_id: request_id,
            plan: Box::new(plan),
            last_locations,
            deadline,
        },
        session_generation,
        shared,
    )
    .await;
    Ok(false)
}

/// 同じ session で SUBSCRIBE 系 request を再発行し、購読状態を差し替える
///
/// 再発行に成功したら alias・境界・FETCH の対応表・active / pending 管理を更新する。
/// SUBSCRIBE の再発行に失敗しても session は維持し、当該購読だけを失う。ただし catalog の
/// MSF_COMPRESSION が未サポートの場合は payload を処理できないため、catalog 購読を
/// 継続せずエラーとして session を閉じる。
pub(super) async fn reissue_subscribe_in_session(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    last_locations: LastReceivedLocations,
) -> Result<bool> {
    let reissued = {
        let PipelineState {
            client,
            publish_done_pending,
            permanently_ended_tracks,
            migration_pending_tracks,
            resubscribe_plan,
            ..
        } = state;
        tracing::info!(
            "Re-issuing the {kind:?} request after a request-scoped GOAWAY: request_id={request_id}"
        );
        // PUBLISH_DONE 済みの購読 (GoingAway の entry あり)
        // は `Session::stop_sending` が Terminated を拒否する
        // ため送らない (tick 解消済みの移行待ちも送らない)
        let send_stop_sending = reissue_send_stop_sending(
            publish_done_pending
                .get(&request_id)
                .map(|(_, disposition)| *disposition),
            permanently_ended_tracks,
            migration_pending_tracks,
            kind,
        );
        reissue_request(
            client,
            kind,
            request_id,
            resubscribe_plan,
            &last_locations,
            send_stop_sending,
        )
        .await
    };
    match reissued {
        Ok(reissued) => {
            apply_reissued_subscription(state, kind, request_id, last_locations, reissued).await
        }
        Err(e) => {
            let PipelineState {
                active_requests, ..
            } = state;
            active_requests.remove(&request_id);
            tracing::warn!(
                "Failed to re-issue request {request_id} after a request-scoped GOAWAY: {e}"
            );
            Ok(false)
        }
    }
}

/// 再発行した購読の種別ごとに、購読状態と境界を更新する
pub(super) fn apply_reissued_kind(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    last_locations: LastReceivedLocations,
    subscription: &SubscribeResult,
    new_alias: u64,
) -> Result<()> {
    let PipelineState {
        catalog_request_id,
        catalog_alias,
        catalog_compression,
        video_request_id,
        video_alias,
        audio_request_id,
        audio_alias,
        sap_timeline_request_id,
        sap_timeline_alias,
        sap_timeline_state,
        video_delivery_order,
        audio_delivery_order,
        last_received_locations,
        ..
    } = state;
    match kind {
        TrackKind::Catalog => {
            *catalog_request_id = Some(subscription.request_id);
            *catalog_alias = Some(new_alias);
            *catalog_compression = catalog_track_compression(&subscription.track_properties)?;
        }
        TrackKind::Video => {
            *video_request_id = Some(subscription.request_id);
            *video_alias = Some(new_alias);
            // 同じ session で購読を張り直した
            // ため、復号順と購読境界の状態は
            // 引き継ぎ、境界だけを更新する。
            // 候補は再発行の前に取得した最後の
            // 受信位置である (選び方は
            // select_video_subscription_boundary)
            let video_boundary_candidates = VideoBoundaryCandidates {
                snapshot: last_locations.get(TrackKind::Video),
                reread: last_received_locations
                    .lock()
                    .expect("last locations の lock が poison されていないこと")
                    .get(TrackKind::Video),
            };
            let video_boundary_candidate = select_video_subscription_boundary(
                ResubscribeRoute::RequestReissue,
                video_boundary_candidates,
            );
            let video_boundary = {
                let mut order = video_delivery_order
                    .lock()
                    .expect("video delivery order lock is not poisoned");
                order.advance_boundary(video_boundary_candidate);
                order.boundary()
            };
            tracing::info!(
                "Updated the video subscription boundary for the re-issued request: candidates={video_boundary_candidates:?}, candidate={video_boundary_candidate:?}, boundary={video_boundary:?}"
            );
        }
        TrackKind::Audio => {
            *audio_request_id = Some(subscription.request_id);
            *audio_alias = Some(new_alias);
            // 同じ session で購読を張り直した
            // ため、送出順の状態は引き継ぎ、
            // 境界だけを再発行前の最後の受信
            // 位置へ更新する。新しい購読の Largest
            // Object を使うと再発行中に届いた音声を
            // 境界以下として捨ててしまう
            audio_delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと")
                .set_boundary(last_locations.get(TrackKind::Audio));
        }
        TrackKind::SapTimeline => {
            *sap_timeline_request_id = Some(subscription.request_id);
            *sap_timeline_alias = Some(new_alias);
            // 同じ session で購読を張り直した場合も、購読の状態と受信済みの SAP record は
            // 引き継ぎ、Track Property の MSF_COMPRESSION だけを更新する
            match catalog_track_compression(&subscription.track_properties) {
                Ok(compression) => sap_timeline_state
                    .lock()
                    .expect("SAP timeline state lock must not be poisoned")
                    .set_compression(compression),
                Err(e) => tracing::warn!(
                    "Failed to read MSF_COMPRESSION for the re-issued SAP type timeline subscription; keeping the previous compression: {e}"
                ),
            }
        }
        TrackKind::Discard => {
            // `reissue_request` は PUBLISH 起点の
            // 購読を再発行しないため到達しない。
            // 万一到達しても状態を変えない
            tracing::warn!(
                "Re-issued a PUBLISH-originated subscription unexpectedly: request_id={request_id}"
            );
        }
    }
    Ok(())
}

/// 再発行した購読の alias と FETCH の対応表、active / pending 管理を更新する
pub(super) async fn apply_reissued_subscription(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    last_locations: LastReceivedLocations,
    reissued: ReissuedRequest,
) -> Result<bool> {
    let new_alias = {
        let PipelineState {
            track_map,
            catalog_alias,
            video_alias,
            audio_alias,
            sap_timeline_alias,
            publish_subscriptions,
            ..
        } = state;
        // 旧 alias を外して新しい alias を登録する
        // (alias は peer が決めるため変わりうる)
        let old_alias = match kind {
            TrackKind::Catalog => *catalog_alias,
            TrackKind::Video => *video_alias,
            TrackKind::Audio => *audio_alias,
            TrackKind::SapTimeline => *sap_timeline_alias,
            // 再発行は catalog / 映像 / 音声 / SAP timeline を
            // 対象とするため通常は到達しない
            TrackKind::Discard => publish_subscriptions.get(&request_id).map(|s| s.alias),
        };
        let new_alias = reissued.subscription.track_alias;
        {
            let mut map = track_map
                .write()
                .expect("track_map lock must not be poisoned");
            if let Some(alias) = old_alias {
                map.remove(&alias);
            }
            insert_track_subscription(&mut map, new_alias, kind);
        }
        new_alias
    };
    apply_reissued_kind(
        state,
        kind,
        request_id,
        last_locations,
        &reissued.subscription,
        new_alias,
    )?;
    apply_reissued_state(state, kind, request_id, new_alias, reissued);
    Ok(false)
}

/// 再発行した購読の alias と FETCH の対応表、active / pending 管理を更新する
pub(super) fn apply_reissued_state(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    new_alias: u64,
    reissued: ReissuedRequest,
) {
    let PipelineState {
        client,
        data_plane,
        active_requests,
        publish_done_pending,
        migration_pending_tracks,
        track_map,
        fetch_targets,
        fetch_requests,
        datagram_session_tx,
        session_generation,
        ..
    } = state;
    // 再発行に伴う FETCH の対応表を足す。同じ
    // track の旧 Request ID は、遅延して届く
    // FETCH / fill stream を誤配送しないよう先に外す
    {
        let mut targets = lock_fetch_targets(fetch_targets);
        targets.retain(|_, target| Some(*target) != fetch_target_of(kind));
        targets.extend(reissued.fetch_targets);
    }
    // 映像の購読を張り直すと、その再発行に伴う
    // FETCH は上の表へ入る。旧 session の映像
    // FETCH の再発行用の指定は対象が入れ替わるため
    // 捨てる
    if kind == TrackKind::Video {
        fetch_requests.clear();
    }
    fetch_requests.extend(reissued.fetch_requests);
    // datagram 受信タスクへ新しい alias 表を渡す
    let datagram_map = Arc::new(
        track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone(),
    );
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: datagram_map,
        generation: *session_generation,
    });
    // 再発行後の request の active と pending 管理
    active_requests.remove(&request_id);
    active_requests.insert(reissued.subscription.request_id);
    publish_done_pending.remove(&request_id);
    // 移行待ち (GoingAway 済み) の track は再発行で
    // active に戻るため、集合から外す
    migration_pending_tracks.remove(&kind);
    tracing::info!(
        "Re-issued the {kind:?} request: alias={new_alias}, request_id={}",
        reissued.subscription.request_id,
    );
}

pub(super) async fn handle_goaway_subscribe(
    state: &mut PipelineState,
    context: GoawayRequestContext,
    kind: TrackKind,
    shared: RequestMigrationShared,
) -> Result<bool> {
    let request_id = context.request_id;
    let new_session_url = context.new_session_url;
    let PipelineState {
        url: _,
        transport: _,
        cert: _,
        insecure: _,
        task_monitor: _,
        client: _,
        data_plane: _,
        active_requests: _,
        publish_done_pending,
        permanently_ended_tracks,
        migration_pending_tracks: _,
        track_map: _,
        fetch_targets: _,
        fetch_requests: _,
        video_request_id: _,
        audio_request_id: _,
        video_alias: _,
        audio_alias: _,
        publish_subscriptions: _,
        resubscribe_plan: _,
        catalog_request_id: _,
        catalog_alias: _,
        session_generation: _,
        audio_delivery_order: _,
        video_delivery_order: _,
        last_received_locations,
        datagram_session_tx: _,
        request_migration_sessions: _,
        request_migration_tasks: _,
        request_migration_tx: _,
        ..
    } = state;
    // 終端済み購読の request stream GOAWAY の扱いを
    // 1 か所で決める (`reissue_request_target` 参照)。
    // tick の entry 解消と後着 GOAWAY の順序で
    // `publish_done_pending` が空になっても、
    // `permanently_ended_tracks` /
    // `migration_pending_tracks` の状態で判定が
    // 崩れない
    let Some(kind) = reissue_request_target(
        kind,
        publish_done_pending
            .get(&request_id)
            .map(|(_, disposition)| *disposition),
        permanently_ended_tracks,
    ) else {
        return Ok(false);
    };
    let last_locations = *last_received_locations
        .lock()
        .expect("last locations の lock が poison されていないこと");
    if new_session_url {
        return dispatch_subscribe_migration(state, &context, kind, shared).await;
    }
    reissue_subscribe_in_session(state, kind, request_id, last_locations).await
}

/// メディア FETCH の GOAWAY を処理する
///
/// request 単位移行の side session で FETCH を再発行するか、同じ session で再発行する。
pub(super) async fn handle_goaway_fetch(
    state: &mut PipelineState,
    context: GoawayRequestContext,
    shared: RequestMigrationShared,
) -> Result<bool> {
    let GoawayRequestContext {
        target,
        request_id,
        timeout,
        deadline,
        new_session_url,
    } = context;
    let PipelineState {
        url,
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        client,
        permanently_ended_tracks,
        fetch_targets,
        fetch_requests,
        session_generation,
        request_migration_sessions,
        request_migration_tasks,
        request_migration_tx,
        ..
    } = state;
    // 映像トラックが恒久終了している場合、FETCH は
    // 発行し直さない (応答を使う経路が無い)
    if permanently_ended_tracks.contains(&TrackKind::Video) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a FETCH of the permanently ended video track: request_id={request_id}"
        );
        return Ok(false);
    }
    let Some(mut fetch_request) = fetch_requests.get(&request_id).cloned() else {
        // `goaway_request_target` が存在を確認して
        // いるため到達しない
        return Ok(false);
    };
    if new_session_url {
        // 別 origin へ移行するときは選択済みの認可トークンを送らない。authInfo が無い track は
        // 空のままにする
        if !same_origin(url, &target.url) {
            fetch_request.target.use_url_auth_tokens();
        }
        tracing::info!(
            "Requesting a FETCH migration to a new session: request_id={request_id}, timeout={timeout}ms, local_default={}",
            deadline.uses_local_default(),
        );
        let mut side_session_runtime = SideSessionRuntime {
            sessions: request_migration_sessions,
            tasks: request_migration_tasks,
            task_monitor,
            events: request_migration_tx,
            transport: *transport,
            cert: cert.clone(),
            insecure: *insecure,
            multipath: multipath.clone(),
        };
        dispatch_side_session_command(
            &mut side_session_runtime,
            target.url.clone(),
            SideSessionCommand::ReissueFetch {
                old_request_id: request_id,
                target: fetch_request.target,
                parameters: fetch_request.parameters,
                deadline,
            },
            session_generation,
            shared,
        )
        .await;
        return Ok(false);
    }
    // 同じ URL を指す GOAWAY は現在の session での
    // 再発行を意味するため、旧 request を終端して
    // 同じ要求内容で発行し直す
    let reissued = reissue_fetch(
        client,
        request_id,
        &fetch_request.target,
        &fetch_request.parameters,
        true,
    )
    .await;
    // 旧 Request ID の応答を誤配送しないよう先に外す
    lock_fetch_targets(fetch_targets).remove(&request_id);
    fetch_requests.remove(&request_id);
    match reissued {
        Ok(new_request_id) => {
            lock_fetch_targets(fetch_targets).insert(new_request_id, FetchTarget::Video);
            fetch_requests.insert(new_request_id, fetch_request);
            tracing::info!(
                "Re-issued the FETCH after a request-scoped GOAWAY: old_request_id={request_id}, new_request_id={new_request_id}"
            );
        }
        Err(e) => {
            tracing::warn!(
                "Failed to re-issue FETCH request {request_id} after a request-scoped GOAWAY: {e}"
            );
        }
    }
    Ok(false)
}

pub(super) async fn handle_request_goaway(
    state: &mut PipelineState,
    target: tokio_moq::MigrationTarget,
    request_id: u64,
    timeout: u64,
) -> Result<bool> {
    // side session へ渡す共有状態は、state を分解する前に組み立てる
    let shared = build_side_session_shared(state);
    let PipelineState {
        url,
        transport,
        fetch_requests,
        video_request_id,
        audio_request_id,
        sap_timeline_request_id,
        publish_subscriptions,
        catalog_request_id,
        migration_in_progress,
        ..
    } = state;
    // request stream の GOAWAY は当該 request だけの移行で
    // あり、session は維持する (§9.2)
    if *migration_in_progress {
        tracing::debug!(
            "Ignoring a request-scoped GOAWAY received while a migration is in progress: request_id={request_id}"
        );
        return Ok(false);
    }
    if publish_subscriptions.contains_key(&request_id) {
        // SUBSCRIBE_TRACKS の結果として受理した PUBLISH は
        // publisher 起点の購読であり、自側からは再発行できない。
        // 当該 request の終端は Session の期限に任せる
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a PUBLISH-originated subscription: request_id={request_id}"
        );
        return Ok(false);
    }
    // SUBSCRIBE 系の request とメディア FETCH のどちらか
    let Some(request_target) = goaway_request_target(
        request_id,
        *catalog_request_id,
        *video_request_id,
        *audio_request_id,
        *sap_timeline_request_id,
        fetch_requests,
    ) else {
        tracing::warn!(
            "Ignoring a request-scoped GOAWAY for an unknown request: request_id={request_id}"
        );
        return Ok(false);
    };
    let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
    // 移行先が別 URL の場合は、当該 request だけを
    // 専用タスクが確立した side session で受信する。
    // 旧 session はそのまま維持し、他の request と
    // data plane の受信を続ける (§9.2)。同じ URL を指す
    // GOAWAY は現在の session での再発行を意味する
    // (`migration_target` の契約)
    let new_session_url = !same_session_url(&target.url, url);
    // 移行先 URI の msf fragment の connection が現在の
    // 接続経路と矛盾する場合は移行しない
    // (draft-ietf-moq-msf-02 §11.1.1)
    if new_session_url && let Err(e) = tokio_moq::resolve_transport(Some(*transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        return Ok(false);
    }
    // side session へ渡す共有状態を組み立てる。世代だけは
    // side session の起動時に決まるため引数で受ける

    let context = GoawayRequestContext {
        target,
        request_id,
        timeout,
        deadline,
        new_session_url,
    };
    match request_target {
        GoawayRequestTarget::Subscribe(kind) => {
            handle_goaway_subscribe(state, context, kind, shared).await
        }
        GoawayRequestTarget::Fetch => handle_goaway_fetch(state, context, shared).await,
    }
}

pub(super) async fn handle_goaway_received(
    state: &mut PipelineState,
    new_session_uri: Vec<u8>,
    timeout: u64,
    on_request_stream: Option<u64>,
) -> Result<bool> {
    let PipelineState {
        url,
        transport: _,
        cert: _,
        insecure: _,
        task_monitor: _,
        frame_tx: _,
        audio_tx: _,
        display_backlog: _,
        playback: _,
        client: _,
        data_plane: _,
        active_requests: _,
        publish_done_pending: _,
        permanently_ended_tracks: _,
        migration_pending_tracks: _,
        track_map: _,
        fetch_targets: _,
        fetch_requests: _,
        video_codec: _,
        video_request_id: _,
        audio_request_id: _,
        video_alias: _,
        audio_alias: _,
        video_decode_order: _,
        group_switch: _,
        object_mode_video: _,
        audio_params: _,
        audio_codec: _,
        publish_subscriptions: _,
        resubscribe_plan: _,
        catalog_request_id: _,
        catalog_alias: _,
        audio_decoder: _,
        recorder: _,
        recorder_sender: _,
        session_generation: _,
        audio_config_validated_generation: _,
        audio_catch_up: _,
        audio_delivery_order: _,
        video_delivery_order: _,
        stream_slots: _,
        pending_subgroups: _,
        termination_tx: _,
        catalog_tx: _,
        last_received_locations: _,
        datagram_session_tx: _,
        goaway_received,
        migration_rx: _,
        migration_in_progress: _,
        migration_task: _,
        migration_boundary_snapshot: _,
        migration_limiter: _,
        request_migration_sessions: _,
        request_migration_tasks: _,
        request_migration_tx: _,
        ..
    } = state;
    tracing::info!("Received GOAWAY (timeout={timeout}, on_request_stream={on_request_stream:?})");
    // 移行の判断は tokio-moq の共通関数が持つ
    // (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) /
    // §9.2 (GOAWAY)。draft 由来の仕様であり将来変更されうる)
    match tokio_moq::migration_target(&new_session_uri, on_request_stream, url) {
        // request stream の GOAWAY で New Session URI を解釈できない
        // 場合は session を維持する (該当 request の終端は Session の
        // deadline に任せる)
        Ok(None) => Ok(false),
        Ok(Some(target)) => match target.scope {
            MigrationScope::Session => handle_session_goaway(state, target, timeout).await,
            MigrationScope::Request(request_id) => {
                handle_request_goaway(state, target, request_id, timeout).await
            }
        },
        Err(e) => {
            tracing::warn!(
                "GOAWAY carried an unusable New Session URI; terminating without migration: {e}"
            );
            *goaway_received = true;
            Ok(true)
        }
    }
}

/// Malformed Track で終端された request が、恒久終了させる購読かを返す
///
/// FETCH の終端は同じ Track の購読の終端と別のイベントで届くため、購読の終端だけを
/// 恒久終了の対象にする。Request ID の照合は [`goaway_request_kind`] と同じ規則である。
pub(super) fn malformed_track_subscription_kind(
    request_id: u64,
    request_kind: RequestKind,
    catalog_request_id: Option<u64>,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
) -> Option<TrackKind> {
    if request_kind != RequestKind::Subscribe {
        return None;
    }
    goaway_request_kind(
        request_id,
        catalog_request_id,
        video_request_id,
        audio_request_id,
        sap_timeline_request_id,
    )
}

/// PUBLISH 購読の request stream が peer の FIN / RESET で終端したときの後始末
///
/// PUBLISH_DONE と同じく役割の恒久終了にはしない。alias を外して Draining にし、
/// 待機中の新しい PUBLISH があれば引き継ぐ。
async fn handle_publish_request_terminated(
    state: &mut PipelineState,
    request_id: u64,
) -> Result<bool> {
    // 待機中の新しい PUBLISH が終端した場合は、handoff の待機をやめて alias を外す
    let pending_role = state
        .handoff_pending
        .iter()
        .find(|(_, pending)| pending.request_id == request_id)
        .map(|(kind, _)| *kind);
    if let Some(role) = pending_role {
        cancel_pending_publish_handoff(state, role);
        return Ok(false);
    }
    let kind = state
        .publish_subscriptions
        .get(&request_id)
        .map(|subscription| subscription.kind);
    let Some(kind) = kind else {
        return Ok(false);
    };
    if !matches!(kind, TrackKind::Video | TrackKind::Audio) {
        return Ok(false);
    }
    // PUBLISH_DONE の drain 待ちにある場合は、tick の drain 完了処理に任せる
    if state.publish_done_pending.contains_key(&request_id) {
        return Ok(false);
    }
    detach_ended_subscription(state, request_id, TrackKind::Discard);
    if kind == TrackKind::Audio
        && let Some(object_mode) = state
            .audio
            .as_ref()
            .and_then(|setup| setup.audio_object_mode())
    {
        object_mode.reset().await;
    }
    Ok(false)
}

/// 待機中の新しい PUBLISH が終端したときの handoff を中止する
///
/// `handoff_pending` と `track_map` の alias を外し、datagram 受信タスクの alias 表も
/// 更新する。旧 PUBLISH の drain を待って alias を登録した stream task がいる場合は、
/// 通知を中止状態にして stream を配送せず終了させる。
fn cancel_pending_publish_handoff(state: &mut PipelineState, role: TrackKind) {
    let PipelineState {
        client,
        data_plane,
        track_map,
        session_generation,
        datagram_session_tx,
        handoff_pending,
        ..
    } = state;
    let Some(pending) = handoff_pending.remove(&role) else {
        return;
    };
    let datagram_map = {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        map.remove(&pending.alias);
        Arc::new(map.clone())
    };
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: datagram_map,
        generation: *session_generation,
    });
    pending.handoff.cancel();
    tracing::info!(
        "Canceled the pending PUBLISH handoff: kind={role:?}, alias={}",
        pending.alias
    );
}

/// Malformed Track の検出で Session が request を cancel したことを処理する
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) は、Malformed Track を検出した
/// 購読者に該当 Track の購読 / FETCH の cancel とアプリへのエラー通知を求める。Session は
/// 既に cancel 済みであり、`tokio-moq` が `RequestTerminated { reason: MalformedTrack }` を
/// アプリへ届ける。ここでは request を状態から外し、該当 Track を恒久終了として扱う。
///
/// `request_kind` が FETCH の場合は、同じ Track の購読の終端が別のイベントで届くため、
/// FETCH の対応表だけを外して購読の終端を待つ。
pub(super) fn handle_malformed_track_terminated(
    state: &mut PipelineState,
    request_id: u64,
    request_kind: RequestKind,
    reason: &'static str,
) -> Result<bool> {
    tracing::warn!(
        "Request terminated by a malformed track: request_id={request_id}, \
         kind={request_kind:?}, reason={reason}"
    );
    // 終端済み request への STOP_SENDING を shutdown 時に送らないよう、先に外す。
    state.active_requests.remove(&request_id);
    if request_kind == RequestKind::Fetch {
        lock_fetch_targets(&state.fetch_targets).remove(&request_id);
        state.fetch_requests.remove(&request_id);
        return Ok(false);
    }
    if request_kind != RequestKind::Subscribe {
        return Ok(false);
    }
    let Some(kind) = malformed_track_subscription_kind(
        request_id,
        request_kind,
        state.catalog_request_id,
        state.video_request_id,
        state.audio_request_id,
        state.sap_timeline_request_id,
    ) else {
        // 既に終端した request。PUBLISH_DONE などで状態から外れた後に届いた場合は
        // 何もしない。
        return Ok(false);
    };
    // alias を track_map と datagram 受信タスクの表から外す。PUBLISH_DONE と同じ後始末を
    // 使うが、Session が既に request を回収しているため drain 待ちは不要である。
    detach_ended_subscription(state, request_id, kind);
    match kind {
        TrackKind::Catalog => {
            state.catalog_request_id = None;
            state.catalog_alias = None;
        }
        TrackKind::Video => {
            state.video_request_id = None;
            state.video_alias = None;
            // 映像の FETCH は Session が同じ Track の sibling として cancel 済みである。
            // 再発行に使う対応表も捨てる。
            lock_fetch_targets(&state.fetch_targets)
                .retain(|_, target| *target != FetchTarget::Video);
            state.fetch_requests.clear();
        }
        TrackKind::Audio => {
            state.audio_request_id = None;
            state.audio_alias = None;
        }
        TrackKind::SapTimeline => {
            state.sap_timeline_request_id = None;
            state.sap_timeline_alias = None;
        }
        TrackKind::Discard => {}
    }
    Ok(record_ended_track(
        state,
        request_id,
        kind,
        PublishDoneKind::Error,
        "malformed track",
    ))
}

/// PUBLISH_DONE を受信した購読の終端を記録し、drain の完了を待つ
///
/// `GOING_AWAY` は session 移行に伴う終端であり、移行後に購読を張り直す。
pub(super) async fn handle_publish_done_received(
    state: &mut PipelineState,
    request_id: u64,
    status_code: u64,
    stream_count: u64,
) -> Result<bool> {
    // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) はその
    // subscription の終端であり、§12.4 (Publish Done Codes) は
    // status ごとに意味が異なる。1 track の終了でパイプライン全体を
    // 停止させない。Session は終端済み subscription を drain timer
    // と Stream Count の完了条件を持って回収するため、example 側は
    // それを待ってから track を終端させる
    let disposition = publish_done_kind(normalize_publish_done_code(status_code));
    tracing::info!(
        "Received PUBLISH_DONE (status_code={status_code}, \
                                 normalized_status_code={}, stream_count={stream_count}, \
                                 disposition={:?}, request_id={request_id})",
        normalize_publish_done_code(status_code),
        disposition,
    );
    // 待機中の新しい PUBLISH の PUBLISH_DONE は、handoff の待機をやめて alias を外す
    let pending_role = state
        .handoff_pending
        .iter()
        .find(|(_, pending)| pending.request_id == request_id)
        .map(|(kind, _)| *kind);
    if let Some(role) = pending_role {
        cancel_pending_publish_handoff(state, role);
        return Ok(false);
    }
    let PipelineState {
        active_requests,
        publish_done_pending,
        video_request_id,
        audio_request_id,
        sap_timeline_request_id,
        publish_subscriptions,
        catalog_request_id,
        ..
    } = state;
    // SUBSCRIBE_TRACKS の結果として受理した購読の PUBLISH_DONE は、
    // 映像・音声の終了判定に使わない。Session の drain が終わるまで
    // alias を残し、tick で track_map から外す
    if publish_subscriptions.contains_key(&request_id) {
        publish_done_pending.insert(request_id, (TrackKind::Discard, disposition));
        tracing::info!(
            "PUBLISH_DONE for a PUBLISH-originated subscription: \
                                     request_id={request_id}, disposition={disposition:?}"
        );
        return Ok(false);
    }
    match goaway_request_kind(
        request_id,
        *catalog_request_id,
        *video_request_id,
        *audio_request_id,
        *sap_timeline_request_id,
    ) {
        Some(kind) => {
            // 終了待ちの request を Session の cleanup_ready の
            // 完了まで追う。shutdown 時の STOP_SENDING はこの
            // request に送らないため active_requests から外す
            active_requests.remove(&request_id);
            match publish_done_pending.get(&request_id) {
                Some((_, existing)) if *existing == disposition => {
                    // 同じ request に重複した PUBLISH_DONE。
                    // 既存の disposition は維持する
                }
                Some((_, existing)) => {
                    // disposition が変わった (通常は起こらない)。
                    // 既存の disposition と異なる PUBLISH_DONE であった
                    // 場合は新しい disposition で上書きする
                    tracing::warn!(
                        "PUBLISH_DONE disposition conflicts with a pending PUBLISH_DONE: request_id={request_id}, existing={existing:?}, new={:?}",
                        disposition,
                    );
                    publish_done_pending.insert(request_id, (kind, disposition));
                }
                None => {
                    publish_done_pending.insert(request_id, (kind, disposition));
                }
            }
            log_publish_done_pending(publish_done_pending, request_id);
        }
        // 移行で request_id は session ごとに変わりうるため、現在の
        // request_id に対応しないものは無視する。
        None => {
            tracing::debug!(
                "Ignoring a PUBLISH_DONE for an unknown request: request_id={request_id}"
            );
        }
    }
    Ok(false)
}

/// 終了待ちとして記録した PUBLISH_DONE の disposition をログに出す
///
/// エラーだけを warn にし、正常終端と移行待ちは info にする。PUBLISH_DONE の直後に
/// GOAWAY が届くことがあるため、PUBLISH_DONE を移行のトリガーにはしない。
pub(super) fn log_publish_done_pending(
    publish_done_pending: &HashMap<u64, (TrackKind, PublishDoneKind)>,
    request_id: u64,
) {
    let Some((_, disposition)) = publish_done_pending.get(&request_id) else {
        // 終了待ちから外れていれば、対応する disposition は無い
        return;
    };
    let message = match disposition {
        PublishDoneKind::Error => "error status; the track will end after drain".to_string(),
        PublishDoneKind::TrackEnded => "the track ended".to_string(),
        PublishDoneKind::GoingAway => {
            "the session is going away; the track will be re-established after a migration"
                .to_string()
        }
    };
    if PublishDoneKind::Error == *disposition {
        tracing::warn!("PUBLISH_DONE error: {message}");
    } else {
        tracing::info!("PUBLISH_DONE: {message}");
    }
}

/// REQUEST_OK を受信した request の応答処理と、購読の track 情報を確認する
pub(super) async fn handle_request_ok_received(
    state: &mut PipelineState,
    request_id: u64,
    track_properties: TrackProperties,
) -> Result<bool> {
    let PipelineState {
        catalog_request_id,
        catalog_compression,
        sap_timeline_request_id,
        sap_timeline_state,
        ..
    } = state;
    // catalog 購読の SUBSCRIBE_OK が MSF_COMPRESSION を運んだ場合、
    // catalog の data stream を正しくデコードするために保持する。
    if *catalog_request_id == Some(request_id) {
        *catalog_compression = catalog_track_compression(&track_properties)?;
    }
    // SAP Type timeline の購読でも MSF_COMPRESSION を更新する。不正な値でも media の
    // 再生は止めず、英語の警告を出して以前の圧縮方式を維持する
    if *sap_timeline_request_id == Some(request_id) {
        match catalog_track_compression(&track_properties) {
            Ok(compression) => sap_timeline_state
                .lock()
                .expect("SAP timeline state lock must not be poisoned")
                .set_compression(compression),
            Err(e) => tracing::warn!(
                "Ignoring an invalid MSF_COMPRESSION track property for the SAP type timeline subscription: request_id={request_id}, {e}"
            ),
        }
    }
    Ok(false)
}

/// FETCH_OK を受信したメディア FETCH の応答範囲を記録する
pub(super) async fn handle_fetch_ok_received(
    state: &mut PipelineState,
    request_id: u64,
    end_location: Location,
) -> Result<bool> {
    let PipelineState { fetch_targets, .. } = state;
    // 自側が発行したメディア FETCH の応答である。FETCH_OK は応答範囲の
    // 終端 (LARGEST_OBJECT または要求の End Location) だけを示し、
    // Track / Group の終端はデータストリームの End of Track /
    // End of Group で通知される (draft-ietf-moq-transport-23
    // §3.2.2 (Gaps in a Fetch Stream) / §11.4.2.2 (Prior Object
    // Fields))。そのため旧 FETCH_OK の End of Track フラグは読まず、
    // 対応表への記録は応答 stream が FETCH_OK より先に届きうるため
    // FETCH の発行時に行っておく。
    // 配送先は共有の対応表で引く。request 単位移行の side session が
    // 再発行した FETCH は side session 側の表にだけ入るため、ここで
    // 見つからなくても異常ではない
    let kind = lock_fetch_targets(fetch_targets).get(&request_id).copied();
    tracing::info!(
        "Received FETCH_OK: request_id={request_id}, kind={kind:?}, \
                                 end_location=({}, {})",
        end_location.group_id,
        end_location.object_id,
    );
    Ok(false)
}

/// REQUEST_ERROR を受信した request の失敗を記録し、必要なら再発行する
pub(super) async fn handle_request_error_received(
    state: &mut PipelineState,
    request_id: u64,
    error_code: u64,
    retry_interval: u64,
    reason: shiguredo_moqt::message::ReasonPhrase,
    error_details: shiguredo_moqt::message::ErrorDetails,
) -> Result<bool> {
    let PipelineState {
        fetch_targets,
        fetch_requests,
        tracks_request_id,
        ..
    } = state;
    // 自側が送った request が peer に拒否された
    // (draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR))。映像のメディア
    // FETCH の拒否なら応答 stream は届かないため、対応表から外す。
    // 対応表には catalog の購読 (`FetchTarget::Catalog`) の Request ID も
    // 入るため、値で映像 FETCH かを判定する。それ以外 (映像 SUBSCRIBE への
    // REQUEST_UPDATE の失敗など) はログに残すだけで、対応表を変えない。
    // この example はリダイレクトに追随せず、再試行もしない
    let video_fetch = {
        let mut targets = lock_fetch_targets(fetch_targets);
        if matches!(targets.get(&request_id), Some(FetchTarget::Video)) {
            targets.remove(&request_id);
            true
        } else {
            false
        }
    };
    if video_fetch {
        fetch_requests.remove(&request_id);
    }
    // SUBSCRIBE_TRACKS が拒否された場合は、以後に同じ
    // SUBSCRIBE_TRACKS_ID を持つ PUBLISH を受理しないよう対応を外す
    if *tracks_request_id == Some(request_id) {
        *tracks_request_id = None;
    }
    tracing::warn!(
        "Received REQUEST_ERROR: request_id={request_id}, \
                                 video_fetch={video_fetch}, error_code={error_code:#x}, \
                                 retry_interval={retry_interval}, reason={}, redirect={}",
        reason.as_str(),
        error_details.redirect().is_some(),
    );
    Ok(false)
}

/// 自側から終了コード付きでセッションを閉じる
pub(super) async fn handle_close_session(
    state: &mut PipelineState,
    err: SessionError,
) -> Result<bool> {
    let PipelineState { .. } = state;
    tracing::warn!("Session closed: {:#x} {}", err.code, err.reason);
    Ok(true)
}

/// peer が transport 層でセッションを終了したことを記録する
pub(super) async fn handle_peer_closed(
    state: &mut PipelineState,
    err: SessionError,
) -> Result<bool> {
    let PipelineState { .. } = state;
    // peer 起点の終了。peer の transport は既に閉じているため
    // 終了コードを送り返さず、終了理由を記録して後始末へ進む
    tracing::warn!("Session closed by peer: {:#x} {}", err.code, err.reason);
    Ok(true)
}

/// RESET_STREAM を受信した data stream の状態を更新する
pub(super) async fn handle_reset_data_stream(
    state: &mut PipelineState,
    stream_id: DataStreamId,
    error_code: u64,
) -> Result<bool> {
    let PipelineState { .. } = state;
    // subscriber は outgoing data stream (subgroup / fill fetch) を
    // 開かないため、reset すべき stream を持たない。届いた場合は
    // 観測できるようにログだけ残す (draft-ietf-moq-transport-23
    // §5.2 (Delivery Timeouts and Data Reliability))。
    tracing::debug!(
        "Ignoring ResetDataStream for a stream this example does not own: \
                                 stream_id={}, error_code={:#x}",
        stream_id.0,
        error_code
    );
    Ok(false)
}

/// peer から届いた要求 (SUBSCRIBE / FETCH など) へ応答する
pub(super) async fn handle_incoming_request(
    state: &mut PipelineState,
    request: tokio_moq::moqt_client::IncomingRequest,
) -> Result<bool> {
    // SUBSCRIBE_TRACKS の結果として届いた PUBLISH だけは受理する。
    //
    // draft-ietf-moq-transport-23 §3.6 (Subscribing to Tracks by
    // Prefix) / §9.8 (PUBLISH): publisher は namespace prefix に一致
    // する track を PUBLISH し、購読者は PUBLISH_OK (REQUEST_OK) で
    // 応答する。Track Alias は PUBLISH が運ぶ値をそのまま使う。
    if let ControlMessage::Publish(publish) = &request.message
        && accepts_subscribe_tracks_publish(publish, state.tracks_request_id)
    {
        return accept_subscribe_tracks_publish(state, &request, publish).await;
    }
    // subscriber は上記以外の peer request を処理しない。PUBLISH は
    // 「不要」、それ以外は「未対応」として拒否する。
    let (code, reason) = request_rejection(&request.message);
    tracing::warn!(
        "Rejecting unexpected peer request: request_id={} code={code:#x}",
        request.request_id
    );
    state
        .client
        .send_request_error(request.request_id, code, reason)
        .await?;
    Ok(false)
}

/// SUBSCRIBE_TRACKS の結果として届いた PUBLISH を受理する
///
/// draft-ietf-moq-transport-23 §3.6 (Subscribing to Tracks by Prefix) / §9.8 (PUBLISH):
/// publisher は namespace prefix に一致する track を PUBLISH し、購読者は PUBLISH_OK
/// (REQUEST_OK) で応答する。Track Alias は PUBLISH が運ぶ値をそのまま使う。
pub(super) async fn accept_subscribe_tracks_publish(
    state: &mut PipelineState,
    request: &tokio_moq::moqt_client::IncomingRequest,
    publish: &Publish,
) -> Result<bool> {
    let PipelineState {
        client,
        data_plane,
        track_map,
        subscribed_tracks,
        publish_subscriptions,
        handoff_pending,
        handoff_roles,
        applied_publish_properties,
        publish_targets,
        fallback_tracks,
        session_generation,
        datagram_session_tx,
        ..
    } = state;
    let alias = publish.track_alias;
    let namespace = publish.track_namespace.clone();
    let track_name = publish.track_name.clone();
    let duplicate = is_already_subscribed_publish(publish, subscribed_tracks);
    // 選択した video / audio の PUBLISH だけを再生に使う。catalog / SAP Type timeline /
    // 選択していない Track / フォールバック済みの役割は読み捨てる。同じ Full Track Name
    // の新しい PUBLISH は、旧 PUBLISH の drain 完了を待って同じ役割へ引き継ぐ。
    let target = publish_targets.iter().find(|target| {
        target.namespace == namespace && target.track_name.as_slice() == track_name.as_slice()
    });
    let mut handoff = None;
    let kind = if duplicate {
        TrackKind::Discard
    } else if let Some(target) = target {
        if fallback_tracks.contains(&target.kind) {
            TrackKind::Discard
        } else if publish_subscriptions
            .values()
            .any(|subscription| subscription.kind == target.kind)
            || handoff_roles.contains(&target.kind)
        {
            if handoff_pending.contains_key(&target.kind) {
                TrackKind::Discard
            } else {
                handoff = Some(target.kind);
                target.kind
            }
        } else {
            target.kind
        }
    } else {
        TrackKind::Discard
    };
    // 既存の購読と同じ alias が使われると、data stream がどちらの
    // 購読のものか alias だけでは区別できない。同じ track に対する
    // alias の共有は §3.1.3 が許可しているため、既存の再生経路を
    // 壊さないよう、この PUBLISH は受理しない
    let alias_taken = track_map
        .read()
        .expect("track_map lock must not be poisoned")
        .contains_key(&alias);
    if alias_taken {
        tracing::warn!(
            "Rejecting a PUBLISH that reuses an existing track alias: \
                                     request_id={}, namespace={}, track={}, alias={alias}",
            request.request_id,
            serialize_namespace(&namespace),
            serialize_track_name(&track_name),
        );
        client
            .send_request_error(
                request.request_id,
                shiguredo_moqt::error::REQUEST_UNINTERESTED,
                "track alias is already used by another subscription",
            )
            .await?;
        return Ok(false);
    }
    if let Some(kind) = handoff {
        let largest_object = publish
            .parameters
            .largest_object()
            .map(|(group_id, object_id)| Location {
                group_id,
                object_id,
            });
        let handoff_signal = Arc::new(HandoffSignal::new());
        let (id, datagram_map) = {
            let mut map = track_map
                .write()
                .expect("track_map lock must not be poisoned");
            let id = insert_track_subscription(&mut map, alias, kind);
            if let Some(entry) = map.get_mut(&alias) {
                entry.handoff = Some(Arc::clone(&handoff_signal));
            }
            (id, Arc::new(map.clone()))
        };
        let _ = datagram_session_tx.send(DatagramSession {
            handle: client.handle(),
            data_plane: data_plane.clone(),
            track_map: datagram_map,
            generation: *session_generation,
        });
        handoff_pending.insert(
            kind,
            PendingPublishHandoff {
                request_id: request.request_id,
                id,
                namespace: namespace.clone(),
                track_name: track_name.clone(),
                kind,
                alias,
                track_properties: publish.track_properties.clone(),
                largest_object,
                handoff: handoff_signal,
            },
        );
        tracing::info!(
            "Deferring a PUBLISH for handoff until the previous subscription drains: \
             request_id={}, namespace={}, track={}, alias={alias}, kind={kind:?}",
            request.request_id,
            serialize_namespace(&namespace),
            serialize_track_name(&track_name),
        );
        return Ok(false);
    }
    // PUBLISH_OK を送る前に alias を登録する。publisher は
    // PUBLISH_OK の直後に data stream を開きうるため、登録が
    // 遅れると未知 alias として保留されてしまう
    let datagram_map = {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        let id = insert_track_subscription(&mut map, alias, kind);
        publish_subscriptions.insert(
            request.request_id,
            PublishSubscription {
                id,
                namespace: namespace.clone(),
                track_name: track_name.clone(),
                kind,
                alias,
                state: PublishSubscriptionState::Pending,
                track_properties: publish.track_properties.clone(),
            },
        );
        Arc::new(map.clone())
    };
    match client.send_request_ok(request.request_id).await {
        Ok(()) => {
            if let Some(subscription) = publish_subscriptions.get_mut(&request.request_id) {
                subscription.state = PublishSubscriptionState::Established;
            }
            if matches!(kind, TrackKind::Video | TrackKind::Audio) {
                applied_publish_properties.insert(kind, publish.track_properties.clone());
            }
            // datagram 受信タスクの alias 表も差し替える
            let _ = datagram_session_tx.send(DatagramSession {
                handle: client.handle(),
                data_plane: data_plane.clone(),
                track_map: datagram_map,
                generation: *session_generation,
            });
            tracing::info!(
                "Accepted PUBLISH for SUBSCRIBE_TRACKS: request_id={}, \
                                         namespace={}, track={}, alias={alias}, \
                                         duplicate={duplicate}, kind={kind:?}",
                request.request_id,
                serialize_namespace(&namespace),
                serialize_track_name(&track_name),
            );
        }
        Err(e) => {
            // 受理に失敗した PUBLISH の alias を残すと、届いた
            // stream を読み捨てる対象として保持し続けるため、
            // 登録を取り消す
            let datagram_map = {
                let mut map = track_map
                    .write()
                    .expect("track_map lock must not be poisoned");
                map.remove(&alias);
                publish_subscriptions.remove(&request.request_id);
                Arc::new(map.clone())
            };
            let _ = datagram_session_tx.send(DatagramSession {
                handle: client.handle(),
                data_plane: data_plane.clone(),
                track_map: datagram_map,
                generation: *session_generation,
            });
            tracing::warn!(
                "Failed to accept PUBLISH for SUBSCRIBE_TRACKS: \
                                         request_id={}, {e}",
                request.request_id,
            );
        }
    }
    Ok(false)
}

/// peer から届いた REQUEST_UPDATE へ応答する
pub(super) async fn handle_incoming_request_update(
    state: &mut PipelineState,
    update: tokio_moq::moqt_client::IncomingRequestUpdate,
) -> Result<bool> {
    let PipelineState { client, .. } = state;
    // draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE):
    // 受信側は必ず 1 通の REQUEST_OK / REQUEST_ERROR で応答する MUST。
    // 本 example が受信する更新は、publisher から PUBLISH で確立した
    // 購読に対するものであり (SUBSCRIBE 起点の購読では publisher は
    // REQUEST_UPDATE を送れない)、session 層の検証を通った更新は
    // 購読状態へ反映済みである。
    tracing::info!("Received REQUEST_UPDATE: request_id={}", update.request_id);
    if update.is_acknowledged() {
        // 同期待機中にクライアントが応答済みの更新へ、応答を重ねない。
        return Ok(false);
    }
    if let Err(e) = client.send_request_ok(update.request_id).await {
        tracing::warn!(
            "Failed to send REQUEST_OK for request {}: {e}",
            update.request_id
        );
    }
    Ok(false)
}

/// SUBSCRIBE_TRACKS で購読を作らなかった track を記録する
pub(super) async fn handle_publish_skipped_received(
    state: &mut PipelineState,
    request_id: u64,
    track_namespace: TrackNamespace,
    track_name: Vec<u8>,
) -> Result<bool> {
    let PipelineState {
        publish_targets, ..
    } = state;
    // draft-ietf-moq-transport-23 §9.18 (PUBLISH_SKIPPED):
    // SUBSCRIBE_TRACKS に一致したが購読を作らなかった track である。
    // 起動時に選択した Track の PUBLISH_SKIPPED は、SUBSCRIBE_TRACKS の PUBLISH 待ちの
    // 中で SUBSCRIBE へフォールバック済みである。ここでは状態を変えず、観測できるように
    // ログだけ残す
    let selected = publish_targets.iter().any(|target| {
        target.namespace == track_namespace && target.track_name.as_slice() == track_name.as_slice()
    });
    if selected {
        tracing::warn!(
            "Received PUBLISH_SKIPPED for a selected track after startup; keeping the current playback: \
             request_id={request_id}, namespace={}, track={}",
            serialize_namespace(&track_namespace),
            serialize_track_name(&track_name),
        );
    } else {
        tracing::info!(
            "Received PUBLISH_SKIPPED: request_id={request_id}, \
             namespace={}, track={}",
            serialize_namespace(&track_namespace),
            serialize_track_name(&track_name),
        );
    }
    Ok(false)
}

/// `client.next_event` の結果をループの流れへ写す
///
/// transport の終了・MOQT メッセージの書式違反・session の終了依頼を、受信ループを
/// 抜けるか継続するかへ分類する。
pub(super) async fn apply_client_event_outcome(
    state: &mut PipelineState,
    outcome: Result<bool>,
) -> LoopFlow {
    let PipelineState {
        goaway_received,
        peer_ended,
        client,
        session_terminated,
        fatal_error,
        ..
    } = state;
    match outcome {
        // peer が subscription / session を終了させた
        Ok(true) => {
            // GOAWAY は subscription state に影響しないため peer_ended にしない
            // (cleanup で STOP_SENDING を送り、peer に stream を reset させる)
            if !*goaway_received {
                *peer_ended = true;
            }
            return LoopFlow::Break;
        }
        Ok(false) => {}
        // transport がセッション終了 (§6) や接続クローズを検知した。accept 経路と
        // 同じ正常終了として扱う (`is_transport_session_end`)。
        // session_terminated は立てないため、GOAWAY と `close(0, "")` は送られる
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            *peer_ended = true;
            return LoopFlow::Break;
        }
        // MOQT メッセージの encode / decode 失敗。draft-ietf-moq-transport-23 §9
        // (Control Messages) と §9.19.1 (Parameter Scope) は不正なメッセージの受信を
        // 終了コード付きで閉じることを MUST で要求する。decode は codec 層で完結し
        // Session はこの違反を観測できないため、I/O 層である main ループが終了コードを
        // 決めて閉じる
        Err(Error::Moqt(e)) => {
            let code = session_error_code(&e);
            tracing::warn!("Closing session on MOQT message error: {code:#x} {e}");
            close_session(client, SessionError::new(code, e.reason())).await;
            *session_terminated = true;
            // 終了コード付きで閉じた後も `run` の戻り値はエラーとして返す
            // (moq-pub と同じ扱い。閉じた理由を呼び出し側が観測できるようにする)
            *fatal_error = Some(Error::Moqt(e));
            return LoopFlow::Break;
        }
        // peer が bidi request stream を cancel した (§6.4.2.3)。該当 request
        // だけが終端するため、受信と再生は継続する。subscriber は uni data stream を
        // 送らないため、STOP_SENDING を受ける送信経路はこの bidi request stream だけである
        Err(e) if is_peer_stream_reset(&e) => {
            tracing::info!("Request stream was reset by peer; continuing");
        }
        // transport 自体のエラーは後始末 (stream task の join と録画の
        // finalize) を終えてから `run` の戻り値として返す。接続が死んでいるため
        // 終了コード付きの close は送れず、後段の終了依頼の回収も行わない
        // (既知の限界)。
        Err(e) => {
            *fatal_error = Some(e);
            return LoopFlow::Break;
        }
    }
    LoopFlow::Continue
}

pub(super) async fn handle_client_event(
    state: &mut PipelineState,
    notable: std::result::Result<Option<ClientEvent>, TransportError>,
) -> LoopFlow {
    // 分岐本体を async ブロックに閉じ込め、`?` が `run` を抜けないようにする。
    // `client.next_event()` の結果とピア要求への応答 (`send_request_error`) は
    // どちらも transport I/O を行い、セッション終了後は
    // `TransportError::ConnectionClosed` を返す。`?` を `run` まで通すと
    // `Fatal: session closed` で異常終了し、終了時の後始末 (`close(0, "")` が
    // 送る CONNECT stream の送信側の FIN) に到達しない。
    // `break 'main` はブロックの外に出す (ブロックの中では外側のループを
    // 抜けられない) ため、ブロックは「受信ループを抜けるか」を返す。
    let outcome: Result<bool> = async {
        match notable? {
            Some(ClientEvent::Session(SessionEvent::GoawayReceived {
                new_session_uri,
                timeout,
                on_request_stream,
            })) => handle_goaway_received(state, new_session_uri, timeout, on_request_stream).await,
            Some(ClientEvent::Session(SessionEvent::PublishDoneReceived {
                request_id,
                status_code,
                stream_count,
                ..
            })) => handle_publish_done_received(state, request_id, status_code, stream_count).await,
            Some(ClientEvent::Session(SessionEvent::RequestOkReceived {
                request_id,
                track_properties,
                ..
            })) => handle_request_ok_received(state, request_id, track_properties).await,
            Some(ClientEvent::Session(SessionEvent::FetchOkReceived {
                request_id,
                end_location,
                ..
            })) => handle_fetch_ok_received(state, request_id, end_location).await,
            Some(ClientEvent::Session(SessionEvent::RequestErrorReceived {
                request_id,
                error_code,
                retry_interval,
                reason,
                error_details,
            })) => {
                handle_request_error_received(
                    state,
                    request_id,
                    error_code,
                    retry_interval,
                    reason,
                    error_details,
                )
                .await
            }
            Some(ClientEvent::Session(SessionEvent::RequestTerminated {
                request_id,
                kind: RequestKind::Publish,
                reason: TerminationReason::PeerStreamFin | TerminationReason::PeerStreamReset { .. },
            })) => handle_publish_request_terminated(state, request_id).await,
            Some(ClientEvent::Session(SessionEvent::RequestTerminated {
                request_id,
                kind,
                reason: TerminationReason::MalformedTrack { reason },
            })) => handle_malformed_track_terminated(state, request_id, kind, reason),
            Some(ClientEvent::Session(SessionEvent::CloseSession(err))) => {
                handle_close_session(state, err).await
            }
            Some(ClientEvent::Session(SessionEvent::PeerClosed(err))) => {
                handle_peer_closed(state, err).await
            }
            Some(ClientEvent::Session(SessionEvent::ResetDataStream {
                stream_id,
                error_code,
                ..
            })) => handle_reset_data_stream(state, stream_id, error_code).await,
            Some(ClientEvent::Request(request)) => handle_incoming_request(state, request).await,
            Some(ClientEvent::RequestUpdate(update)) => {
                handle_incoming_request_update(state, update).await
            }
            Some(ClientEvent::Session(SessionEvent::PublishSkippedReceived {
                request_id,
                track_namespace,
                track_name,
            })) => {
                handle_publish_skipped_received(state, request_id, track_namespace, track_name)
                    .await
            }
            _ => Ok(false),
        }
    }
    .await;
    apply_client_event_outcome(state, outcome).await
}

/// バックグラウンドの session 移行の結果を受けて、移行先へ切り替える
///
/// 移行に成功した場合は、旧 session の購読と stream task を止めて、移行先の session と
/// 再発行済みの要求へ状態を差し替える。
/// 移行先の session へ切り替える前に、request 単位移行の side session を止める
///
/// abort 済みの side session が送信済みのイベントは移行後の状態を壊しうるため、
/// 集約チャネルを作り直して捨てる。
pub(super) async fn stop_migrated_side_sessions(state: &mut PipelineState) {
    let PipelineState {
        request_migration_tasks,
        request_migration_sessions,
        request_migration_tx,
        request_migration_rx,
        ..
    } = state;
    // request 単位移行の side session をすべて止める。移行先の session は
    // 全 track を張り直すため、同じ track を 2 つの session から受信
    // しないようにする
    let side_session_count = request_migration_tasks.len();
    for handle in request_migration_tasks.drain(..) {
        handle.abort();
        let _ = handle.await;
    }
    request_migration_sessions.clear();
    // abort 済みの side session が送信済みのイベントは、移行後の状態を
    // 壊しうる (古い request id で購読の状態を消すなど)。集約チャネルを
    // 作り直して、これらのイベントを捨てる
    let (new_tx, new_rx) =
        tokio::sync::mpsc::channel::<RequestMigrationEvent>(REQUEST_MIGRATION_EVENT_CHANNEL_SIZE);
    *request_migration_tx = new_tx;
    *request_migration_rx = new_rx;
    if side_session_count > 0 {
        tracing::info!(
            "Stopped the request migration side sessions after a full session migration: count={side_session_count}"
        );
    }
}

/// 旧 session の stream task と、旧 session に紐づく受信状態を捨てる
pub(super) async fn reset_migrated_stream_state(state: &mut PipelineState) {
    let PipelineState {
        join_set,
        pending_streams,
        pending_subgroups,
        video_decode_order,
        object_mode_video,
        audio,
        group_switch,
        audio_catch_up,
        ..
    } = state;
    // 旧 session の stream task を止める。abort したあとに回収することで、
    // 切替のあと旧 data_plane しか持たない task が sink へ書かないことを
    // 保証する (§6.6.1 の移行をアプリへ透過にするため)
    join_set.abort_all();
    let drained = tokio::time::timeout(MIGRATION_STREAM_DRAIN_TIMEOUT, async {
        while join_set.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!(
            "Timed out waiting for the old stream tasks to stop; switching the session anyway"
        );
    }
    // 旧 session で受理済みの stream は新しい data_plane では処理できない
    pending_streams.clear();
    // 旧 session の Track Alias で保留中の Subgroup も捨てる。alias は
    // session ごとに払い直されるため、残すと新 session の stream が
    // 保留枠を奪われたうえ、別の track の chunk として解釈されうる
    pending_subgroups.lock().await.reset();
    // 旧 session の復号順と追いつきの状態を捨てる。新 session の live を
    // 古い Group として誤って拒否しないためである
    video_decode_order.lock().await.reset();
    // object モードの並べ替えも捨てる。復号器は同じコーデックを
    // 続けて復号できるため残す
    object_mode_video.reset().await;
    // cmaf 音声の object モードの並べ替えも捨てる。保留中の音声は配送せず、
    // 移行後の購読で取り直す
    if let Some(setup) = audio.as_ref()
        && let Some(object_mode) = setup.audio_object_mode()
    {
        object_mode.reset().await;
    }
    // Group の切り替え gate も初期化する。旧 session の stream task は
    // abort しても await 点でしか止まらず、drain の打ち切り後も動き得る
    // ため、世代を進めて旧い task の begin_stream / end_stream /
    // admit を無視する
    group_switch.reset();
    audio_catch_up
        .lock()
        .expect("audio catch up の lock が poison されていないこと")
        .reset();
    // SAP Type timeline の受信状態は移行先でも引き継ぐ。購読は最後に受信した Location から
    // 張り直し、重複した Object は apply_object が無視する。Group の途中で移行した場合は
    // 次の独立 timeline までは旧 session の record を使い続けられる。
}

/// 移行先の購読境界を、旧 session で最後に受信した位置へ更新する
pub(super) fn advance_migration_boundaries(state: &mut PipelineState) {
    let PipelineState {
        audio_delivery_order,
        video_delivery_order,
        last_received_locations,
        migration_boundary_snapshot,
        ..
    } = state;
    // 音声の購読境界を「旧 session で最後に受信した Location」へ更新する。
    // 移行先の購読はその位置を Location Filter の Absolute Start (0x02) に
    // して張り直すため、境界と同じ位置だけが再送される。移行先の Largest
    // Object を境界にすると、移行中に抜けた音声 (最後の受信位置より後) を
    // 境界以下として捨ててしまう (draft-ietf-moq-transport-23 §9.19.9
    // (LOCATION FILTER Parameter) Table 6。draft 由来の仕様であり将来
    // 変更されうる)
    let audio_boundary = last_received_locations
        .lock()
        .expect("last locations の lock が poison されていないこと")
        .audio;
    audio_delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .reset_for_migration(audio_boundary);
    tracing::info!(
        "Updated the audio subscription boundary for the migrated session: audio_boundary={audio_boundary:?}"
    );
    // 映像の購読境界も更新する。候補は旧 session の stream task を止めた
    // あとに読み直した最後の受信位置である (選び方は
    // select_video_subscription_boundary)
    let video_boundary_candidates = VideoBoundaryCandidates {
        snapshot: migration_boundary_snapshot
            .take()
            .and_then(|locations| locations.video),
        reread: last_received_locations
            .lock()
            .expect("last locations の lock が poison されていないこと")
            .video,
    };
    let video_boundary_candidate = select_video_subscription_boundary(
        ResubscribeRoute::SessionMigration,
        video_boundary_candidates,
    );
    let video_boundary = {
        let mut order = video_delivery_order
            .lock()
            .expect("video delivery order lock is not poisoned");
        order.advance_boundary(video_boundary_candidate);
        order.boundary()
    };
    tracing::info!(
        "Updated the video subscription boundary for the migrated session: candidates={video_boundary_candidates:?}, candidate={video_boundary_candidate:?}, boundary={video_boundary:?}"
    );
}

/// 移行先の alias 表から datagram 受信タスク用の表を作る
pub(super) fn build_migrated_datagram_map(
    state: &mut PipelineState,
    resubscribed: &Resubscribed,
) -> std::sync::Arc<HashMap<u64, TrackSubscription>> {
    // alias 表を移行先のものへ差し替える (alias は peer が決めるため変わる)
    let PipelineState { track_map, .. } = state;
    let mut map = track_map
        .write()
        .expect("track_map lock must not be poisoned");
    map.clear();
    if let Some(ref sub) = resubscribed.catalog {
        insert_track_subscription(&mut map, sub.track_alias, TrackKind::Catalog);
    }
    if let Some(ref sub) = resubscribed.video {
        insert_track_subscription(&mut map, sub.track_alias, TrackKind::Video);
    }
    if let Some(ref sub) = resubscribed.audio {
        insert_track_subscription(&mut map, sub.track_alias, TrackKind::Audio);
    }
    if let Some(ref sub) = resubscribed.sap_timeline {
        insert_track_subscription(&mut map, sub.track_alias, TrackKind::SapTimeline);
    }
    std::sync::Arc::new(map.clone())
}

/// 移行先の session へ状態を差し替える
///
/// 旧 session は STOP_SENDING を送ってから別タスクで NO_ERROR で閉じる。
pub(super) fn switch_to_migrated_session(
    state: &mut PipelineState,
    outcome: MigrationOutcome,
    datagram_map: std::sync::Arc<HashMap<u64, TrackSubscription>>,
    new_wt_session_state: Option<tokio::sync::watch::Receiver<WtSessionState>>,
) {
    let MigrationOutcome {
        client: new_client,
        recv_acceptor,
        data_plane,
        resubscribed,
        url,
    } = outcome;
    // datagram 受信タスクには、旧 session を閉じる前に新しい handle /
    // data_plane / alias 表を渡す。閉じた後だと旧接続の受信エラーでタスクが
    // 終了してしまう
    advance_session_generation(state, &new_client, &data_plane, &datagram_map);
    // 旧 session は STOP_SENDING を送ってから NO_ERROR で閉じる (§6.6.1 /
    // §9.2)。GOAWAY の Timeout は待たず、main ループを塞がないよう別タスクで
    // 行う
    close_old_after_migration(state, new_client);
    apply_migrated_session_state(
        state,
        url,
        recv_acceptor,
        data_plane,
        resubscribed,
        new_wt_session_state,
    );
}

/// session の世代を進め、datagram 受信タスクへ新しい session を渡す
///
/// 新しい session の世代を進める。Audio Config の検証済み世代と比べることで、移行前の
/// session の遅延 Object が新しい session の検証状態を進めないようにする。
pub(super) fn advance_session_generation(
    state: &mut PipelineState,
    client: &MoqtClient,
    data_plane: &DataPlaneHandle,
    track_map: &std::sync::Arc<HashMap<u64, TrackSubscription>>,
) {
    let PipelineState {
        session_generation,
        datagram_session_tx,
        ..
    } = state;
    let new_generation = {
        *session_generation = session_generation.saturating_add(1);
        session_generation
    };
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: std::sync::Arc::clone(track_map),
        generation: *new_generation,
    });
}

/// 旧 session を STOP_SENDING を送ってから別タスクで NO_ERROR で閉じる
///
/// GOAWAY の Timeout は待たず、main ループを塞がないよう別タスクで行う。PUBLISH_DONE で
/// Terminated になった購読と Session が回収済みの購読は STOP_SENDING を送らない
/// (active_requests から外れている)。
pub(super) fn close_old_after_migration(state: &mut PipelineState, new_client: MoqtClient) {
    let PipelineState {
        task_monitor,
        client,
        active_requests,
        publish_done_pending,
        old_session_closers,
        ..
    } = state;
    let old_request_ids: Vec<u64> = active_requests.iter().copied().collect();
    // 終了待ち entry は Session 入れ替えで request_id がすべて新しくなるため
    // 解消する (張り直した track と旧 request_id のどちらも、移行後の poll で
    // 誤って終了しない)
    publish_done_pending.clear();
    let old_client = std::mem::replace(client, new_client);
    old_session_closers.push(spawn_old_session_close(
        task_monitor,
        old_client,
        old_request_ids,
    ));
}

/// 移行先の session を現在の session として状態へ反映する
///
/// ここから先が移行先への切替である。関連する状態を 1 か所でまとめて差し替え、
/// 旧 session の値と混ざらないようにする。
pub(super) fn apply_migrated_session_state(
    state: &mut PipelineState,
    new_url: ServerUrl,
    recv_acceptor: transport::StreamAcceptor,
    data_plane: DataPlaneHandle,
    resubscribed: Resubscribed,
    new_wt_session_state: Option<tokio::sync::watch::Receiver<WtSessionState>>,
) {
    let PipelineState {
        url,
        recv_acceptor: current_recv_acceptor,
        data_plane: current_data_plane,
        active_requests,
        migration_pending_tracks,
        fetch_targets,
        fetch_requests,
        video_request_id,
        audio_request_id,
        video_alias,
        audio_alias,
        sap_timeline_request_id,
        sap_timeline_alias,
        sap_timeline_state,
        catalog_request_id,
        catalog_alias,
        catalog_compression,
        resubscribe_plan,
        wt_session_state_rx,
        ..
    } = state;
    // 別 origin へ移行したあとは、その session で起きた request stream GOAWAY や
    // 連鎖移行でも旧 origin の選択済みトークンを送らないよう、再購読 plan を
    // 移行先 URL の cat_tokens を使う指定へ更新する (authInfo が無い track は空のまま)
    if !same_origin(url, &new_url) {
        resubscribe_plan.use_url_auth_tokens();
    }
    *url = new_url;
    *current_recv_acceptor = recv_acceptor;
    *current_data_plane = data_plane;
    *catalog_request_id = resubscribed.catalog.as_ref().map(|sub| sub.request_id);
    *catalog_alias = resubscribed.catalog.as_ref().map(|sub| sub.track_alias);
    *catalog_compression = resubscribed.catalog_compression;
    *video_request_id = resubscribed.video.as_ref().map(|sub| sub.request_id);
    *video_alias = resubscribed.video.as_ref().map(|sub| sub.track_alias);
    *audio_request_id = resubscribed.audio.as_ref().map(|sub| sub.request_id);
    *audio_alias = resubscribed.audio.as_ref().map(|sub| sub.track_alias);
    *sap_timeline_request_id = resubscribed.sap_timeline.as_ref().map(|sub| sub.request_id);
    *sap_timeline_alias = resubscribed
        .sap_timeline
        .as_ref()
        .map(|sub| sub.track_alias);
    if let Some(ref sub) = resubscribed.sap_timeline {
        match catalog_track_compression(&sub.track_properties) {
            Ok(compression) => sap_timeline_state
                .lock()
                .expect("SAP timeline state lock must not be poisoned")
                .set_compression(compression),
            Err(e) => tracing::warn!(
                "Failed to read MSF_COMPRESSION for the migrated SAP type timeline subscription; keeping the previous compression: {e}"
            ),
        }
    }
    // メディア FETCH の対応表を移行先のものへ差し替える。Request ID は
    // session ごとに払い出されるため、旧 session の表で移行先の FETCH 応答
    // stream を振り分けることはできない
    *fetch_targets = std::sync::Arc::new(std::sync::Mutex::new(resubscribed.fetch_targets));
    *fetch_requests = resubscribed.fetch_requests;
    // 移行先の subscription を active 側に載せ替える
    active_requests.clear();
    if let Some(ref sub) = resubscribed.catalog {
        active_requests.insert(sub.request_id);
    }
    if let Some(ref sub) = resubscribed.video {
        active_requests.insert(sub.request_id);
    }
    if let Some(ref sub) = resubscribed.audio {
        active_requests.insert(sub.request_id);
    }
    if let Some(ref sub) = resubscribed.sap_timeline {
        active_requests.insert(sub.request_id);
    }
    // 移行先で張り直した media track は再開したため、移行待ちをクリアする
    // (恒久終了の track は維持する)
    migration_pending_tracks.clear();
    *wt_session_state_rx = new_wt_session_state;
    tracing::info!("Migrated the session to {}", url.authority);
}

/// 移行先の session で SUBSCRIBE_TRACKS を張り直す
pub(super) async fn resend_subscribe_tracks_on_migrated_session(state: &mut PipelineState) {
    let PipelineState {
        subscribe_tracks,
        client,
        subscribe_tracks_namespace,
        tracks_request_id,
        publish_subscriptions,
        handoff_pending,
        handoff_roles,
        publish_targets,
        fallback_tracks,
        ..
    } = state;
    // SUBSCRIBE_TRACKS は session 単位の namespace 要求であり、移行先で
    // 張り直す必要がある。旧 session の PUBLISH 購読と Request ID は
    // 移行先では無効なので破棄し、新しい PUBLISH は役割ごとに handoff で待つ
    publish_subscriptions.clear();
    // 旧 session で drain 待ちだった新しい PUBLISH の stream task は、移行先の
    // 新しい PUBLISH を待たずに終了させる
    let canceled_handoffs = handoff_pending.len();
    for (_, pending) in handoff_pending.drain() {
        pending.handoff.cancel();
    }
    if canceled_handoffs > 0 {
        tracing::info!(
            "Canceled the pending PUBLISH handoffs on migration: count={canceled_handoffs}"
        );
    }
    handoff_roles.clear();
    for target in publish_targets.iter() {
        if !fallback_tracks.contains(&target.kind) {
            handoff_roles.insert(target.kind);
        }
    }
    *tracks_request_id = None;
    if *subscribe_tracks {
        match client
            .subscribe_tracks(subscribe_tracks_namespace.clone(), MessageParameters::new())
            .await
        {
            Ok(request_id) => {
                *tracks_request_id = Some(request_id);
                tracing::info!(
                    "Re-sent SUBSCRIBE_TRACKS on the migrated session: \
                                         request_id={request_id}"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to re-send SUBSCRIBE_TRACKS on the migrated \
                                         session: {e}"
                );
            }
        }
    }
}

/// 移行に成功した結果を購読状態へ適用する
pub(super) async fn apply_migrated_session(
    state: &mut PipelineState,
    outcome: MigrationOutcome,
) -> LoopFlow {
    stop_migrated_side_sessions(state).await;
    reset_migrated_stream_state(state).await;
    advance_migration_boundaries(state);
    let datagram_map = build_migrated_datagram_map(state, &outcome.resubscribed);
    let new_wt_session_state = outcome.client.wt_session_state();
    switch_to_migrated_session(state, outcome, datagram_map, new_wt_session_state);
    resend_subscribe_tracks_on_migrated_session(state).await;
    LoopFlow::Continue
}

/// バックグラウンドの session 移行の結果を受けて、移行先へ切り替える
///
/// 移行に成功した場合は受信ループを続け、失敗した場合は終了経路へ進む。
pub(super) async fn handle_migration_result(
    state: &mut PipelineState,
    result: std::result::Result<MigrationResult, ()>,
) -> LoopFlow {
    {
        let PipelineState {
            migration_in_progress,
            migration_rx,
            migration_task,
            ..
        } = state;
        // バックグラウンドの移行タスクの結果を受ける。成功した場合は
        // ここで 1 か所にまとめて移行先へ切り替える
        *migration_in_progress = false;
        *migration_rx = None;
        *migration_task = None;
    }
    match result {
        Ok(Ok(outcome)) => apply_migrated_session(state, outcome).await,
        Ok(Err(failure)) => {
            // 期限超過・再試行不能なエラーである。旧 session はまだ生きており、
            // GOAWAY は subscription state に影響しないため、購読を STOP_SENDING で
            // 終了してから既存の後始末へ進む
            tracing::warn!("Failed to migrate the session: {failure}");
            LoopFlow::Break
        }
        Err(()) => {
            // 移行タスクが結果を送らずに終了した。移行を続けられないため、
            // 旧 session の終了経路へ進む
            tracing::warn!("The migration task ended without a result");
            LoopFlow::Break
        }
    }
}

/// request 単位移行の side session から届いたイベントを処理する
///
/// 再発行の成功 / 失敗に応じて購読の状態を更新し、side session の終了では同じ URL の slot を
/// 捨てる。
/// side session で request の再発行に成功したときの処理
///
/// side session の進行状態を確立済みへ進め、移行済みの購読を新しい Request ID / alias へ
/// 差し替える。
pub(super) async fn handle_side_session_migrated(
    state: &mut PipelineState,
    url: String,
    request: MigratedRequest,
    old_request_id: u64,
    new_request_id: u64,
) -> LoopFlow {
    let url_display = side_session_url_display(&url);
    {
        let PipelineState {
            request_migration_sessions,
            ..
        } = state;
        // side session の進行状態を「確立済み」へ進める。同じ URL の次の
        // request はこの session に相乗りする
        if let Some(slot) = request_migration_sessions.get_mut(&url) {
            slot.state = SideSessionState::Established;
        }
    }
    match request {
        MigratedRequest::Subscribe(kind) => {
            let pending_disposition =
                detach_migrated_subscription(state, kind, old_request_id).await;
            apply_migrated_subscription_state(
                state,
                kind,
                &url_display,
                old_request_id,
                new_request_id,
                pending_disposition,
            )
        }
        MigratedRequest::Fetch => {
            handle_migrated_fetch(state, &url_display, old_request_id, new_request_id).await
        }
    }
}

/// 旧 session から移行済みとなった購読を main ループの管理から外す
///
/// 旧 session の request stream を閉じ、旧 alias と request id、FETCH の対応表を外す。
/// 移行の開始から成功までの間に旧 session で PUBLISH_DONE を受けていた場合は、その
/// disposition を返して呼び出し側へ引き継ぐ (track の恒久終了を移行成功で失わないため)。
pub(super) async fn detach_migrated_subscription(
    state: &mut PipelineState,
    kind: TrackKind,
    old_request_id: u64,
) -> Option<PublishDoneKind> {
    let PipelineState {
        client,
        active_requests,
        publish_done_pending,
        migration_pending_tracks,
        track_map,
        fetch_targets,
        fetch_requests,
        video_request_id,
        audio_request_id,
        video_alias,
        audio_alias,
        sap_timeline_request_id,
        sap_timeline_alias,
        catalog_request_id,
        catalog_alias,
        ..
    } = state;
    // 旧 session の request stream を閉じる (§9.2 の "close the
    // old request stream using the appropriate mechanism")。
    // 購読が既に Terminated の場合は状態機械に拒否されるが、
    // 移行自体は成功しているため警告に留める
    if let Err(e) = client.stop_sending(old_request_id).await {
        tracing::warn!(
            "Failed to send STOP_SENDING for the migrated request {old_request_id}: {e}"
        );
    }
    // 旧 alias を外す。以後の Object は side session が配送する
    let old_alias = match kind {
        TrackKind::Catalog => catalog_alias.take(),
        TrackKind::Video => video_alias.take(),
        TrackKind::Audio => audio_alias.take(),
        TrackKind::SapTimeline => sap_timeline_alias.take(),
        // 移行は catalog / 映像 / 音声 / SAP timeline を対象とするため
        // 到達しない
        TrackKind::Discard => None,
    };
    {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        if let Some(alias) = old_alias {
            map.remove(&alias);
        }
    }
    // 以後その track は side session が配送するため、main ループの
    // 再発行・期限処理の対象から外す。request id を `None` にすると
    // `goaway_request_kind` の照合対象からも外れる
    match kind {
        TrackKind::Catalog => *catalog_request_id = None,
        TrackKind::Video => *video_request_id = None,
        TrackKind::Audio => *audio_request_id = None,
        TrackKind::SapTimeline => *sap_timeline_request_id = None,
        TrackKind::Discard => {}
    }
    active_requests.remove(&old_request_id);
    // 移行の開始から成功までの間に旧 session で PUBLISH_DONE を
    // 受けていた場合は disposition を引き継ぐ。track の恒久終了を
    // 移行成功で失わないようにするためである
    let pending_disposition = publish_done_pending
        .remove(&old_request_id)
        .map(|(_, disposition)| disposition);
    migration_pending_tracks.remove(&kind);
    // 旧 session のこの track の FETCH は side session の再発行で
    // 置き換わるため、main ループの対応表から外す
    lock_fetch_targets(fetch_targets).retain(|_, target| Some(*target) != fetch_target_of(kind));
    // 映像の購読を移行すると、それに伴う FETCH も side session が
    // 発行し直す。main ループに残った FETCH の再発行用の指定は
    // 対象を失っているため捨てる
    if kind == TrackKind::Video {
        fetch_requests.clear();
    }
    pending_disposition
}

/// 移行済みの購読を main ループの状態へ反映する
///
/// 旧 session で受けていた PUBLISH_DONE の disposition を反映し、datagram 受信タスクへ
/// 新しい alias 表を渡す。
pub(super) fn apply_migrated_subscription_state(
    state: &mut PipelineState,
    kind: TrackKind,
    url_display: &str,
    old_request_id: u64,
    new_request_id: u64,
    pending_disposition: Option<PublishDoneKind>,
) -> LoopFlow {
    let PipelineState {
        client,
        data_plane,
        track_map,
        permanently_ended_tracks,
        migration_pending_tracks,
        subscribe_video,
        subscribe_audio,
        session_generation,
        datagram_session_tx,
        peer_ended,
        ..
    } = state;
    match pending_disposition {
        Some(PublishDoneKind::TrackEnded | PublishDoneKind::Error) => {
            tracing::warn!("The {kind:?} track ended permanently during the request migration");
            permanently_ended_tracks.insert(kind);
            if all_media_tracks_ended(
                *subscribe_video,
                *subscribe_audio,
                permanently_ended_tracks,
                migration_pending_tracks,
            ) {
                tracing::info!("All media tracks ended permanently: ending the pipeline");
                *peer_ended = true;
                return LoopFlow::Break;
            }
        }
        Some(PublishDoneKind::GoingAway) | None => {}
    }
    // datagram 受信タスクへ新しい alias 表を渡す。旧 session の
    // 遅延した datagram を移行後の track として配送しないためである
    let datagram_map = Arc::new(
        track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone(),
    );
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: datagram_map,
        generation: *session_generation,
    });
    tracing::info!(
        "Migrated the {kind:?} request to the new session: \
                             *url={url_display}, old_request_id={old_request_id}, \
                             new_request_id={new_request_id}"
    );
    LoopFlow::Continue
}

/// 移行済みのメディア FETCH を main ループの管理から外す
///
/// 旧 session の request stream を閉じる。応答は side session が受けるため、main ループの
/// 対応表から外す。
pub(super) async fn handle_migrated_fetch(
    state: &mut PipelineState,
    url_display: &str,
    old_request_id: u64,
    new_request_id: u64,
) -> LoopFlow {
    let PipelineState {
        client,
        fetch_targets,
        fetch_requests,
        ..
    } = state;
    stop_fetch_request_stream(client, old_request_id).await;
    lock_fetch_targets(fetch_targets).remove(&old_request_id);
    fetch_requests.remove(&old_request_id);
    tracing::info!(
        "Migrated the media FETCH request to the new session: \
                             *url={url_display}, old_request_id={old_request_id}, \
                             new_request_id={new_request_id}"
    );
    LoopFlow::Continue
}

/// side session で request の再発行に失敗したときの処理
pub(super) async fn handle_side_session_failed(
    state: &mut PipelineState,
    url: String,
    request: MigratedRequest,
    old_request_id: u64,
    reason: String,
) -> LoopFlow {
    let url_display = side_session_url_display(&url);
    // SAP Type timeline は映像の補助情報であり、移行に失敗しても映像 / 音声の再生は
    // 止めない。旧購読の alias と request を整理し、SAP timeline なしで処理を続ける
    if request == MigratedRequest::Subscribe(TrackKind::SapTimeline) {
        tracing::warn!(
            "Failed to migrate the SAP type timeline request to a new session; continuing without it: url={url_display}, request_id={old_request_id}: {reason}"
        );
        let _ = detach_migrated_subscription(state, TrackKind::SapTimeline, old_request_id).await;
        return LoopFlow::Continue;
    }
    let PipelineState {
        client,
        fetch_targets,
        fetch_requests,
        ..
    } = state;
    match request {
        MigratedRequest::Subscribe(kind) => {
            // 期限切れ・接続失敗・再発行失敗である。control GOAWAY の移行
            // 失敗と同じく警告を出し、旧 session の終了経路へ進む
            tracing::warn!(
                "Failed to migrate the {kind:?} request to a new session: \
                                     *url={url_display}, request_id={old_request_id}: {reason}"
            );
            return LoopFlow::Break;
        }
        MigratedRequest::Fetch => {
            // FETCH は欠落した Group を補う補助であり、移行に失敗しても購読は
            // 続く。旧 session の request を終端し、対応表から外す
            tracing::warn!(
                "Failed to migrate the FETCH request to a new session: \
                                     *url={url_display}, request_id={old_request_id}: {reason}"
            );
            stop_fetch_request_stream(client, old_request_id).await;
            lock_fetch_targets(fetch_targets).remove(&old_request_id);
            fetch_requests.remove(&old_request_id);
        }
    }
    LoopFlow::Continue
}

/// side session で観測した session イベントを処理する
pub(super) async fn handle_side_session_session_event(
    state: &mut PipelineState,
    url: String,
    kind: Option<TrackKind>,
    event: SessionEvent,
) -> LoopFlow {
    let url_display = side_session_url_display(&url);
    match event {
        SessionEvent::PublishDoneReceived {
            request_id,
            status_code,
            stream_count,
            ..
        } => {
            return handle_side_session_publish_done(
                state,
                &url_display,
                kind,
                request_id,
                status_code,
                stream_count,
            );
        }
        SessionEvent::RequestErrorReceived {
            request_id,
            error_code,
            retry_interval,
            reason,
            ..
        } => {
            tracing::warn!(
                "Received REQUEST_ERROR on the request migration side session: \
                                     *url={url_display}, kind={kind:?}, request_id={request_id}, \
                                     error_code={error_code:#x}, \
                                     retry_interval={retry_interval}, reason={}",
                reason.as_str(),
            );
        }
        SessionEvent::GoawayReceived {
            new_session_uri,
            timeout,
            on_request_stream,
        } => {
            tracing::warn!(
                "Received GOAWAY on the request migration side session: \
                                     *url={url_display}, timeout={timeout}, \
                                     on_request_stream={on_request_stream:?}, \
                                     new_session_uri_len={}",
                new_session_uri.len(),
            );
        }
        SessionEvent::CloseSession(err) => {
            tracing::warn!(
                "The request migration side session closed: url={url_display}, \
                                     {:#x} {}",
                err.code,
                err.reason,
            );
        }
        SessionEvent::PeerClosed(err) => {
            tracing::warn!(
                "The request migration side session was closed by peer: url={url_display}, \
                                     {:#x} {}",
                err.code,
                err.reason,
            );
        }
        other => {
            tracing::debug!(
                "Ignoring a session event on the request migration side session: \
                                     *url={url_display}, event={other:?}"
            );
        }
    }
    LoopFlow::Continue
}

/// side session の PUBLISH_DONE を処理し、恒久終了の track を状態へ反映する
///
/// 移行済みの購読の終端である。main ループの PUBLISH_DONE と同じ分類でログに残し、
/// 恒久終了だけ状態へ反映する。side session の購読の cleanup は main ループが所有する
/// `MoqtClient` では観測できないため、drain 完了は待たない。
pub(super) fn handle_side_session_publish_done(
    state: &mut PipelineState,
    url_display: &str,
    kind: Option<TrackKind>,
    request_id: u64,
    status_code: u64,
    stream_count: u64,
) -> LoopFlow {
    let PipelineState {
        permanently_ended_tracks,
        migration_pending_tracks,
        subscribe_video,
        subscribe_audio,
        peer_ended,
        ..
    } = state;
    let disposition = publish_done_kind(normalize_publish_done_code(status_code));
    tracing::info!(
        "Received PUBLISH_DONE on the request migration side session: \
                             *url={url_display}, kind={kind:?}, request_id={request_id}, \
                             status_code={status_code}, \
                             normalized_status_code={}, \
                             stream_count={stream_count}, \
                             disposition={disposition:?}",
        normalize_publish_done_code(status_code),
    );
    match (kind, disposition) {
        (Some(kind), PublishDoneKind::TrackEnded | PublishDoneKind::Error) => {
            permanently_ended_tracks.insert(kind);
            // 全 media track が終了したら pipeline を終える
            // (main ループの tick の終了判定と同じ規則)
            if matches!(kind, TrackKind::Video | TrackKind::Audio)
                && all_media_tracks_ended(
                    *subscribe_video,
                    *subscribe_audio,
                    permanently_ended_tracks,
                    migration_pending_tracks,
                )
            {
                tracing::info!("All media tracks ended permanently: ending the pipeline");
                *peer_ended = true;
                return LoopFlow::Break;
            }
        }
        (Some(kind), PublishDoneKind::GoingAway) => {
            // request stream の GOAWAY は受けるが、side session の
            // 購読をさらに移行する経路は持たない
            tracing::info!(
                "The migrated {kind:?} track is going away on the side session: url={url_display}"
            );
        }
        (None, _) => {
            tracing::warn!(
                "PUBLISH_DONE on the side session does not belong to a migrated subscription: url={url_display}, request_id={request_id}"
            );
        }
    }
    LoopFlow::Continue
}

/// side session のタスクが終了したときの処理
///
/// 同じ URL で作り直した side session の slot を誤って捨てないよう世代を照合する。
pub(super) async fn handle_side_session_ended(
    state: &mut PipelineState,
    url: String,
    generation: u64,
    reason: String,
) -> LoopFlow {
    let PipelineState {
        request_migration_sessions,
        ..
    } = state;
    let url_display = side_session_url_display(&url);
    // 同じ URL で作り直した side session の slot を消さないよう、
    // 世代が一致する場合だけ slot を捨てる
    let same_session = request_migration_sessions
        .get(&url)
        .is_some_and(|slot| slot.generation == generation);
    if same_session {
        request_migration_sessions.remove(&url);
    }
    // 移行済みの track は配送されなくなるが、他の track の受信は続ける
    tracing::warn!(
        "The request migration side session ended: url={url_display}, \
                             generation={generation}, same_session={same_session}: {reason}"
    );
    LoopFlow::Continue
}

pub(super) async fn handle_side_session_event(
    state: &mut PipelineState,
    event: RequestMigrationEvent,
) -> LoopFlow {
    match event {
        RequestMigrationEvent::Migrated {
            url,
            request,
            old_request_id,
            new_request_id,
        } => {
            handle_side_session_migrated(state, url, request, old_request_id, new_request_id).await
        }
        RequestMigrationEvent::Failed {
            url,
            request,
            old_request_id,
            reason,
        } => handle_side_session_failed(state, url, request, old_request_id, reason).await,
        RequestMigrationEvent::SessionEvent { url, kind, event } => {
            handle_side_session_session_event(state, url, kind, event).await
        }
        RequestMigrationEvent::Ended {
            url,
            generation,
            reason,
        } => handle_side_session_ended(state, url, generation, reason).await,
    }
}

/// WebTransport の drain / close の状態変化を処理する
///
/// drain を観測したら session 移行を開始する。QUIC 直接接続と QMux では
/// `wt_session_state_rx` が `None` になり、この関数は呼ばれない。
pub(super) fn handle_webtransport_state_change(
    pipeline: &mut PipelineState,
    changed: std::result::Result<(), ()>,
) -> LoopFlow {
    if changed.is_err() {
        // 送信側 (セッションを所有するタスク) が消えた。以後の changed() は
        // 即座に Err を返して空回りするため、分岐を無効化する
        tracing::debug!(
            "The WebTransport session state watch is closed; drain detection is disabled"
        );
        pipeline.wt_session_state_rx = None;
        return LoopFlow::Continue;
    }
    let Some(state) = pipeline
        .wt_session_state_rx
        .as_mut()
        .map(|rx| *rx.borrow_and_update())
    else {
        // QUIC 直接接続と QMux では drain の通知が無い
        return LoopFlow::Continue;
    };
    match state {
        WtSessionState::Draining => start_transport_drain_migration(pipeline),
        // 終了の通知は通常の終了経路 (accept の終了 / next_event のエラー) に
        // 任せる
        WtSessionState::ClosedByPeer
        | WtSessionState::ClosedLocally
        | WtSessionState::ConnectionFailed => {
            tracing::debug!(
                "Observed the WebTransport session state {state:?}; the normal termination path handles it"
            );
        }
        WtSessionState::Active => {}
    }
    LoopFlow::Continue
}

/// 現在の session を移行先として、バックグラウンドの session 移行を開始する
///
/// drain だけが届いた場合は GOAWAY がまだ届いていないため、Timeout 0 (ローカルの既定値) を
/// 使う。既に移行中か、短期間に移行しすぎている場合は移行を始めない。
pub(super) fn start_transport_drain_migration(state: &mut PipelineState) {
    let PipelineState {
        url,
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        publish_done_pending,
        permanently_ended_tracks,
        resubscribe_plan,
        last_received_locations,
        migration_rx,
        migration_in_progress,
        migration_task,
        migration_boundary_snapshot,
        migration_limiter,
        ..
    } = state;
    match begin_migration(*migration_in_progress, migration_limiter, Instant::now()) {
        MigrationStart::AlreadyInProgress => {
            tracing::debug!("Ignoring a transport drain while a migration is in progress");
        }
        MigrationStart::RateLimited => {
            // drain は session の利用を禁じない (MAY continue)
            // ため、移行を始めずに GOAWAY か通常の終了を待つ
            tracing::warn!(
                "Refusing to migrate on transport drain: too many migrations within {:?}",
                MIGRATION_LIMIT_WINDOW,
            );
        }
        MigrationStart::Start => {
            let deadline = MigrationDeadline::after_goaway(Instant::now(), 0);
            let last_locations = *last_received_locations
                .lock()
                .expect("last locations の lock が poison されていないこと");
            let request = MigrationRequest {
                url: url.clone(),
                transport: *transport,
                cert: cert.clone(),
                insecure: *insecure,
                multipath: multipath.clone(),
                plan: {
                    let (plan, resolve_as_ended) = plan_for_migration(
                        resubscribe_plan,
                        permanently_ended_tracks,
                        publish_done_pending,
                    );
                    for (request_id, kind) in resolve_as_ended {
                        // 移行開始時点で恒久終了扱いに切り替える
                        // (cleanup 完了を待たずに plan から外す)
                        publish_done_pending.remove(&request_id);
                        permanently_ended_tracks.insert(kind);
                    }
                    plan
                },
                last_locations,
                deadline,
            };
            *migration_boundary_snapshot = Some(last_locations);
            let (task, receiver) = spawn_migration(task_monitor, request);
            *migration_task = Some(task);
            *migration_rx = Some(receiver);
            *migration_in_progress = true;
            tracing::info!(
                "Started a background migration on transport drain: local_default={}, last_locations={:?}",
                deadline.uses_local_default(),
                last_locations,
            );
        }
    }
}

/// 自側からセッションを終了コード付きで閉じる
///
/// 書式違反を検出した stream task からの依頼を受けて呼ばれる。
pub(super) async fn handle_session_termination(
    state: &mut PipelineState,
    termination: SessionError,
) -> LoopFlow {
    let PipelineState {
        client,
        session_terminated,
        ..
    } = state;
    // 自側から終了コード付きで閉じる
    close_session(client, termination).await;
    *session_terminated = true;
    LoopFlow::Break
}

/// 100 ms 周期の tick で session の時計と統計を進める
///
/// 停滞の切り分け用の診断ログ、購読の終端待ちの解消、映像の受信位置の後退の検出、
/// datagram 受信タスクへの session の差し替え通知をまとめて行う。
/// 100 ms 周期の tick で session の時計と統計を進める
///
/// 停滞の切り分け用の診断ログ、配送の累計ログ、購読の終端待ちの解消、
/// datagram 受信タスクへの session の差し替え通知を行う。
pub(super) async fn handle_tick(state: &mut PipelineState) -> LoopFlow {
    let now_ms = Instant::now().duration_since(state.start).as_millis() as u64;
    state.client.tick_now();
    // 停滞の切り分け用の任意診断。MOQT_STREAM_DIAG=1 のときだけ出す。
    // 100ms ごとに、stream 枠の残数・映像の表示待ち・受信済み object 数を
    // 記録し、どこで止まったかを後から追えるようにする。
    if stream_diag_enabled() {
        let free_slots =
            MAX_CONCURRENT_STREAMS.saturating_sub(state.stream_slots.available_permits());
        tracing::info!(
            "STREAMDIAG t={}ms total_streams={} free_slots={} display_backlog={} active_tasks={}",
            now_ms,
            state.total_streams,
            free_slots,
            state.display_backlog.load(Ordering::Relaxed),
            state.join_set.len(),
        );
    }
    // 音声の配送で落とした Object の累計が、前回のログから増えていれば出す。
    // 1 件ごとの debug ログは既定の RUST_LOG で消えるため、原因の切り分けには
    // 増えたときだけ info で出す
    let counters = state
        .audio_delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .counters();
    log_audio_delivery_counters(&mut state.logged_audio_delivery_counters, counters);
    // 映像の購読境界以下として落とした Object の累計も、増えていれば出す
    let video_before_boundary = state
        .video_delivery_order
        .lock()
        .expect("video delivery order lock is not poisoned")
        .before_boundary_objects();
    log_video_boundary_counter(
        &mut state.logged_video_boundary_objects,
        video_before_boundary,
    );
    if resolve_publish_done_pending(state).await {
        return LoopFlow::Break;
    }
    remove_ended_discard_subscriptions(state).await;
    LoopFlow::Continue
}

/// PUBLISH_DONE で終端待ちになった購読の cleanup 状態を確認し、終了できる track を閉じる
pub(super) async fn resolve_publish_done_pending(state: &mut PipelineState) -> bool {
    // PUBLISH_DONE で Terminated になった購読の cleanup 状態を 100 ms tick で
    // 観測する。`Some(true)` (drain timer 満了または Stream Count 超過かつ open
    // stream 0) または `None` (Session が回収済み) になった時点で track を終了させる
    let ready_to_end: Vec<(u64, TrackKind, PublishDoneKind)> = {
        let PipelineState {
            client,
            publish_done_pending,
            ..
        } = state;
        let mut ready_to_end: Vec<(u64, TrackKind, PublishDoneKind)> = Vec::new();
        for (request_id, (kind, disposition)) in publish_done_pending.iter() {
            match client.subscription_cleanup_ready(*request_id) {
                Some(true) | None => {
                    ready_to_end.push((*request_id, *kind, *disposition));
                }
                Some(false) => {
                    // drain 中。late-arriving object を受信経路で処理して待つ
                }
            }
        }
        ready_to_end
    };
    for (request_id, kind, disposition) in ready_to_end {
        if finish_pending_subscription(state, request_id, kind, disposition).await {
            return true;
        }
    }
    false
}

/// cleanup の完了した購読を 1 つ終了させ、pipeline を終えるべきか返す
pub(super) async fn finish_pending_subscription(
    state: &mut PipelineState,
    request_id: u64,
    kind: TrackKind,
    disposition: PublishDoneKind,
) -> bool {
    let role = state
        .publish_subscriptions
        .get(&request_id)
        .map(|subscription| subscription.kind);
    detach_ended_subscription(state, request_id, kind);
    if let Some(role) = role
        && matches!(role, TrackKind::Video | TrackKind::Audio)
    {
        activate_handoff(state, role).await;
    }
    record_ended_track(state, request_id, kind, disposition, "PUBLISH_DONE")
}

/// cleanup の完了した購読を track_map と datagram 受信タスクの alias 表から外す
pub(super) fn detach_ended_subscription(
    state: &mut PipelineState,
    request_id: u64,
    kind: TrackKind,
) {
    let PipelineState {
        client,
        data_plane,
        publish_done_pending,
        track_map,
        fetch_targets,
        video_alias,
        audio_alias,
        sap_timeline_alias,
        publish_subscriptions,
        catalog_alias,
        session_generation,
        datagram_session_tx,
        ..
    } = state;
    publish_done_pending.remove(&request_id);
    let alias = match kind {
        TrackKind::Catalog => *catalog_alias,
        TrackKind::Video => *video_alias,
        TrackKind::Audio => *audio_alias,
        TrackKind::SapTimeline => *sap_timeline_alias,
        TrackKind::Discard => publish_subscriptions.get(&request_id).map(|s| s.alias),
    };
    // track_map と datagram 受信タスクの alias 表の両方から該当 alias を
    // 除去する。catalog は fill fetch stream が Request ID で振り分けられる
    // ため `fetch_targets` からも除去する
    {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        if let Some(alias) = alias {
            map.remove(&alias);
        }
        let map_for_datagram = map.clone();
        let _ = datagram_session_tx.send(DatagramSession {
            handle: client.handle(),
            data_plane: data_plane.clone(),
            track_map: Arc::new(map_for_datagram),
            generation: *session_generation,
        });
    }
    match kind {
        TrackKind::Catalog => {
            // fill fetch stream は Request ID で振り分けられるため、
            // 対応表から外す
            lock_fetch_targets(fetch_targets).remove(&request_id);
        }
        TrackKind::Video | TrackKind::Audio | TrackKind::SapTimeline => {}
        TrackKind::Discard => {
            // PUBLISH 由来の購読は恒久終了にしない。同じ Full Track Name の新しい
            // PUBLISH が届くまで、終端済みの記録を残して待つ
            if let Some(subscription) = publish_subscriptions.get_mut(&request_id) {
                subscription.state = PublishSubscriptionState::Draining;
            }
        }
    }
}

/// 終了した購読を track 種別ごとに状態へ反映し、pipeline を終えるべきか返す
///
/// `cause` はログに出す終了理由 (`PUBLISH_DONE` / `malformed track`) である。終了理由に
/// よらず、`TrackEnded` / `Error` は恒久終了、`GoingAway` は移行待ちとして扱う。
pub(super) fn record_ended_track(
    state: &mut PipelineState,
    request_id: u64,
    kind: TrackKind,
    disposition: PublishDoneKind,
    cause: &'static str,
) -> bool {
    let PipelineState {
        permanently_ended_tracks,
        migration_pending_tracks,
        subscribe_video,
        subscribe_audio,
        peer_ended,
        ..
    } = state;
    match kind {
        TrackKind::Catalog => {
            // catalog も恒久終了の状態機械に乗せる (`TrackEnded` / `Error`
            // は恒久終了として記録し、移行先で購読し直さない。最後の
            // `catalog_state` を使う)。`GoingAway` は移行待ちとして
            // `migration_pending_tracks` に登録する (後着の request stream
            // GOAWAY で tick で解消済みの Terminated 済み購読へ STOP_SENDING
            // を送らないための記録。再発行成功時と session 移行成功時に集合から
            // 外れる。全 media 終了の判定は video / audio のみを見るため
            // catalog の登録は media の終了判定に影響しない)
            match disposition {
                PublishDoneKind::TrackEnded | PublishDoneKind::Error => {
                    permanently_ended_tracks.insert(kind);
                }
                PublishDoneKind::GoingAway => {
                    migration_pending_tracks.insert(kind);
                }
            }
            tracing::info!(
                "Catalog subscription ended by {cause} (disposition={:?}, request_id={request_id})",
                disposition,
            );
        }
        TrackKind::Video | TrackKind::Audio | TrackKind::SapTimeline => match disposition {
            PublishDoneKind::TrackEnded | PublishDoneKind::Error => {
                permanently_ended_tracks.insert(kind);
                tracing::info!(
                    "Track ended permanently by {cause}: kind={kind:?}, \
                                 request_id={request_id}"
                );
            }
            PublishDoneKind::GoingAway => {
                migration_pending_tracks.insert(kind);
                tracing::info!(
                    "Track pending migration by {cause}: kind={kind:?}, \
                                 request_id={request_id}"
                );
            }
        },
        TrackKind::Discard => {
            tracing::info!(
                "PUBLISH-originated subscription ended: \
                             request_id={request_id}, disposition={disposition:?}"
            );
        }
    }
    // 全 media track が恒久的に終了し、移行待ちも無ければ pipeline を終える
    if matches!(kind, TrackKind::Video | TrackKind::Audio)
        && all_media_tracks_ended(
            *subscribe_video,
            *subscribe_audio,
            permanently_ended_tracks,
            migration_pending_tracks,
        )
    {
        tracing::info!("All media tracks ended permanently: ending the pipeline");
        *peer_ended = true;
        return true;
    }
    false
}

/// 新しい PUBLISH の Track Properties が変わったときに復号器・録画器を作り直す
fn reinitialize_handoff_track(
    state: &mut PipelineState,
    kind: TrackKind,
    properties: &TrackProperties,
) -> Result<()> {
    let PipelineState {
        config,
        catalog_state,
        video_info,
        audio_info,
        video,
        audio,
        video_codec,
        audio_codec,
        audio_params,
        audio_decoder,
        recorder,
        recorder_sender,
        subscribe_video,
        playback,
        object_mode_video,
        stream_media,
        datagram_media,
        ..
    } = state;
    let catalog = catalog_state.catalog();
    tracing::info!("Reinitializing the handed-off track: kind={kind:?}");
    match kind {
        TrackKind::Video => {
            let Some(info) = video_info.as_mut() else {
                return Ok(());
            };
            let track_video_config =
                initialize_video_from_publish(info, properties, catalog, &config.clear_keys)?;
            let mut setup =
                MediaTrackSetup::new(info.packaging, info.init.clone(), info.decryption.clone());
            setup.track_video_config = track_video_config;
            *video = Some(setup);
            *video_codec = Some(info.codec.clone());
            *object_mode_video = build_object_mode_video(*playback, Some(info), video.as_ref());
        }
        TrackKind::Audio => {
            let Some(info) = audio_info.as_mut() else {
                return Ok(());
            };
            initialize_audio_from_publish(info, properties, catalog, &config.clear_keys)?;
            let setup =
                MediaTrackSetup::new(info.packaging, info.init.clone(), info.decryption.clone())
                    .with_audio_object_mode(
                        info.packaging == MsfPackaging::Cmaf
                            && info.stream_mapping == StreamMapping::Object,
                    );
            *audio = Some(setup);
            *audio_codec = Some(info.codec.clone());
            *audio_params = Some((
                info.samplerate,
                match info.channel_config.as_str() {
                    "1" => 1,
                    "2" => 2,
                    other => {
                        return Err(Error::Other(format!(
                            "unsupported audio channel_config: {other}"
                        )));
                    }
                },
            ));
        }
        _ => return Ok(()),
    }
    let resources = prepare_recorders_and_decoders(RecorderSetup {
        config,
        playback: *playback,
        recording_requested: config.mp4.is_some(),
        subscribe_video: *subscribe_video,
        video_info,
        audio_info,
        audio_params: *audio_params,
        audio_codec: audio_codec.as_deref(),
    })?;
    // 音声の Track Properties が変わっていない映像の引き継ぎでは、再生中の音声デコーダを
    // 差し替えない。差し替えると既存の音声 stream task と新しい task で復号状態が分裂する
    if kind == TrackKind::Audio || audio_decoder.is_none() {
        *audio_decoder = resources.audio_decoder;
    } else if kind == TrackKind::Video {
        tracing::info!(
            "Keeping the existing audio decoder across the video handoff reinitialization"
        );
    }
    // 録画を開始済みなら既存の録画器を維持する。同じ MP4 パスで録画器を作り直すと、
    // 次のサンプル書き出し時に既存ファイルを truncate して旧録画を壊すためである
    if recorder.is_none() {
        *recorder = resources.recorder;
        *recorder_sender = resources.recorder_sender;
    } else {
        tracing::info!(
            "Keeping the existing recorder across handoff reinitialization to avoid truncating the MP4 file"
        );
    }
    {
        let mut snapshot = datagram_media
            .write()
            .expect("datagram media lock must not be poisoned");
        snapshot.audio_decoder = audio_decoder.clone();
        snapshot.recorder = recorder_sender.clone();
        snapshot.audio_codec = audio_codec.clone();
        snapshot.audio_params = *audio_params;
        snapshot.video = video.clone();
        snapshot.audio = audio.clone();
        snapshot.generation = snapshot.generation.saturating_add(1);
    }
    *stream_media
        .write()
        .expect("stream media lock must not be poisoned") = StreamMediaSnapshot {
        video: video.clone(),
        audio: audio.clone(),
        video_codec: video_codec.clone(),
        audio_codec: audio_codec.clone(),
        audio_params: *audio_params,
        audio_decoder: audio_decoder.clone(),
        recorder: recorder_sender.clone(),
        object_mode_video: std::sync::Arc::clone(object_mode_video),
    };
    Ok(())
}

/// 待機中の新しい PUBLISH を同じ役割へ引き継ぐ
async fn activate_handoff(state: &mut PipelineState, kind: TrackKind) {
    let Some(request_id) = state
        .handoff_pending
        .get(&kind)
        .map(|pending| pending.request_id)
    else {
        return;
    };
    // PUBLISH_OK を先に送る。送信に失敗した場合は再初期化も切り替え境界の更新も行わない
    if let Err(e) = state.client.send_request_ok(request_id).await {
        tracing::warn!("Failed to accept the handed-off PUBLISH: request_id={request_id}, {e}");
        if let Some(pending) = state.handoff_pending.remove(&kind) {
            pending.handoff.cancel();
            let datagram_map = {
                let mut map = state
                    .track_map
                    .write()
                    .expect("track_map lock must not be poisoned");
                map.remove(&pending.alias);
                Arc::new(map.clone())
            };
            let _ = state.datagram_session_tx.send(DatagramSession {
                handle: state.client.handle(),
                data_plane: state.data_plane.clone(),
                track_map: datagram_map,
                generation: state.session_generation,
            });
        }
        return;
    }
    let old_properties = state
        .publish_subscriptions
        .values()
        .find(|subscription| subscription.kind == kind)
        .map(|subscription| subscription.track_properties.clone())
        .or_else(|| state.applied_publish_properties.get(&kind).cloned());
    let new_properties = state
        .handoff_pending
        .get(&kind)
        .map(|pending| pending.track_properties.clone());
    if let Some(new_properties) = new_properties
        && old_properties.as_ref() != Some(&new_properties)
        && let Err(e) = reinitialize_handoff_track(state, kind, &new_properties)
    {
        tracing::warn!("Failed to reinitialize the handed-off track: kind={kind:?}, {e}");
    }
    let PipelineState {
        client,
        data_plane,
        track_map,
        publish_subscriptions,
        handoff_pending,
        handoff_roles,
        applied_publish_properties,
        session_generation,
        datagram_session_tx,
        video_decode_order,
        video_delivery_order,
        audio_delivery_order,
        object_mode_video,
        last_received_locations,
        audio,
        ..
    } = state;
    let Some(pending) = handoff_pending.remove(&kind) else {
        return;
    };
    publish_subscriptions.retain(|_, subscription| {
        !(subscription.kind == kind && subscription.state == PublishSubscriptionState::Draining)
    });
    let boundary = last_received_locations
        .lock()
        .expect("last_received_locations lock must not be poisoned")
        .get(kind)
        .or(pending.largest_object);
    match kind {
        TrackKind::Video => {
            video_decode_order.lock().await.reset();
            video_delivery_order
                .lock()
                .expect("video_delivery_order lock must not be poisoned")
                .advance_boundary(boundary);
            object_mode_video.reset().await;
        }
        TrackKind::Audio => {
            audio_delivery_order
                .lock()
                .expect("audio_delivery_order lock must not be poisoned")
                .set_boundary(boundary);
        }
        _ => {}
    }
    if kind == TrackKind::Audio
        && let Some(object_mode) = audio.as_ref().and_then(|setup| setup.audio_object_mode())
    {
        object_mode.reset().await;
    }
    // 切り替え境界を更新してから handoff を解除する。解除を先にすると
    // datagram 受信タスクが古い境界のまま新しい Object を処理し得る
    let datagram_map = {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        if let Some(entry) = map.get_mut(&pending.alias) {
            entry.handoff = None;
        }
        Arc::new(map.clone())
    };
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: datagram_map,
        generation: *session_generation,
    });
    publish_subscriptions.insert(
        pending.request_id,
        PublishSubscription {
            id: pending.id,
            namespace: pending.namespace,
            track_name: pending.track_name,
            kind,
            alias: pending.alias,
            state: PublishSubscriptionState::Established,
            track_properties: pending.track_properties.clone(),
        },
    );
    applied_publish_properties.insert(kind, pending.track_properties.clone());
    handoff_roles.remove(&kind);
    tracing::info!(
        "Handed off to a new PUBLISH subscription: request_id={}, kind={kind:?}, alias={}",
        pending.request_id,
        pending.alias,
    );
    pending.handoff.activate();
}

/// 終端した SUBSCRIBE_TRACKS 由来の購読の alias を track_map から外し、待機中の新しい PUBLISH を引き継ぐ
pub(super) async fn remove_ended_discard_subscriptions(state: &mut PipelineState) {
    let ended: Vec<(u64, TrackKind)> = {
        let PipelineState {
            client,
            publish_done_pending,
            publish_subscriptions,
            ..
        } = state;
        publish_subscriptions
            .iter()
            .filter(|(request_id, _)| !publish_done_pending.contains_key(request_id))
            .filter(|(request_id, subscription)| {
                subscription.state == PublishSubscriptionState::Draining
                    || client.subscription_cleanup_ready(**request_id).is_none()
            })
            .filter(|(request_id, _)| {
                matches!(
                    client.subscription_cleanup_ready(**request_id),
                    Some(true) | None
                )
            })
            .map(|(request_id, subscription)| (*request_id, subscription.kind))
            .collect()
    };
    let pending_roles: Vec<TrackKind> = {
        let PipelineState {
            handoff_pending,
            publish_subscriptions,
            ..
        } = state;
        handoff_pending
            .keys()
            .filter(|kind| {
                !publish_subscriptions
                    .values()
                    .any(|subscription| subscription.kind == **kind)
            })
            .copied()
            .collect()
    };
    if !ended.is_empty() {
        let PipelineState {
            client,
            data_plane,
            track_map,
            publish_subscriptions,
            handoff_roles,
            session_generation,
            datagram_session_tx,
            ..
        } = state;
        let datagram_map = {
            let mut map = track_map
                .write()
                .expect("track_map lock must not be poisoned");
            for (request_id, _) in &ended {
                if let Some(subscription) = publish_subscriptions.remove(request_id) {
                    if matches!(subscription.kind, TrackKind::Video | TrackKind::Audio) {
                        handoff_roles.insert(subscription.kind);
                    }
                    map.remove(&subscription.alias);
                }
            }
            Arc::new(map.clone())
        };
        let _ = datagram_session_tx.send(DatagramSession {
            handle: client.handle(),
            data_plane: data_plane.clone(),
            track_map: datagram_map,
            generation: *session_generation,
        });
    }
    if !ended.is_empty() {
        tracing::info!(
            "Removed the ended PUBLISH-originated subscriptions: request_ids={:?}",
            ended
                .iter()
                .map(|(request_id, _)| *request_id)
                .collect::<Vec<_>>()
        );
    }
    for (_, kind) in ended {
        activate_handoff(state, kind).await;
    }
    for role in pending_roles {
        activate_handoff(state, role).await;
    }
}

/// 受信ループを抜けた後に、移行タスクと stream task を止め、セッションと録画を閉じる
///
/// どの終了経路からも録画の finalize に到達できるよう、stream task の join には上限を設ける。
pub(super) async fn finish_pipeline(mut state: PipelineState) -> Result<()> {
    abort_background_tasks(&mut state).await;
    stop_subscriptions(&mut state).await;
    join_stream_tasks(&mut state).await;
    close_session_and_finalize(&mut state).await
}

/// 進行中の移行タスクと side session、旧 session の終了タスクを打ち切る
///
/// 確立済みの移行先 session は `MoqtClient` の drop で transport が閉じる。ここでの打ち切りは
/// 異常ではない (run 自体の終了が先に決まった)。
pub(super) async fn abort_background_tasks(state: &mut PipelineState) {
    let PipelineState {
        migration_task,
        old_session_closers,
        request_migration_sessions,
        request_migration_tasks,
        ..
    } = state;

    // 進行中の移行タスクを打ち切る。確立済みの移行先 session は `MoqtClient` の drop で
    // transport が閉じる。ここでの打ち切りは異常ではない (run 自体の終了が先に決まった)
    if let Some(handle) = migration_task.take() {
        handle.abort();
        let _ = handle.await;
        tracing::debug!("Aborted the in-flight migration task");
    }
    // request 単位移行の side session もすべて打ち切る。各 side session の `MoqtClient` は
    // タスクの終了で drop され、transport が閉じる
    let side_session_count = request_migration_tasks.len();
    for handle in request_migration_tasks.drain(..) {
        handle.abort();
        let _ = handle.await;
    }
    request_migration_sessions.clear();
    if side_session_count > 0 {
        tracing::debug!(
            "Aborted the in-flight request migration side sessions: count={side_session_count}"
        );
    }
    // 旧 session の終了タスクは best-effort である。run の終了を待たせないよう打ち切る
    // (旧 session の transport は `MoqtClient` の drop で閉じる)
    for handle in old_session_closers.drain(..) {
        handle.abort();
    }
}

/// 受信中の購読へ STOP_SENDING を送り、終了待ちの購読を整理する
///
/// peer が購読を終了させた場合は送信先が既に Terminated であり、STOP_SENDING は state machine に
/// 拒否されるため送らない。stream task の join より先に送るのは、受信待ちの live stream で
/// join が終わらないことを防ぐためである。
pub(super) async fn stop_subscriptions(state: &mut PipelineState) {
    let PipelineState {
        client,
        active_requests,
        video_request_id,
        audio_request_id,
        catalog_request_id,
        sap_timeline_request_id,
        termination_rx,
        peer_ended,
        session_terminated,
        fatal_error,
        ..
    } = state;
    // select! で別の終了要因 (accept の終了 / GOAWAY / PUBLISH_DONE / peer の close /
    // shutdown など) が先に成立していても、既に届いている終了依頼があればそのコードで閉じる
    // (draft-ietf-moq-transport-23 §8.3 の MUST を終了コード 0x0 で上書きしない)。
    if fatal_error.is_none()
        && !*session_terminated
        && let Ok(termination) = termination_rx.try_recv()
    {
        close_session(client, termination).await;
        *session_terminated = true;
    }

    // transport 自体のエラーで抜けた場合は接続が死んでいるため、GOAWAY / 正常 close は送らない
    // peer が subscription を終了させた場合は送信先の購読が既に Terminated であり、
    // STOP_SENDING は state machine に拒否される (draft-ietf-moq-transport-23 §3.1
    // (Subscriptions) は Pending / Established のみ STOP_SENDING を認める)。
    // stream task の join より先に送るのは、受信待ちの live stream で join が終わらない
    // ことを防ぐためである。
    // transport 自体のエラーで抜けた場合も接続が生存している可能性があるため、
    // 接続死活の判定と独立に best-effort で送る。
    // GOAWAY 起因の停止に GOING_AWAY (§12.5) ではなく CANCELLED を使うのは、
    // tokio-moq の stop_sending API がコードを指定できないためである。
    if should_stop_sending(*peer_ended, *session_terminated) {
        // 対象は「まだ active な購読」だけである ([`stop_sending_targets`] を参照)。PUBLISH
        // DONE で Terminated になった購読と Session が回収済みの購読は拒否されるため、
        // STOP_SENDING 失敗の警告を出さない
        for (kind, rid) in stop_sending_targets(
            *video_request_id,
            *audio_request_id,
            *catalog_request_id,
            *sap_timeline_request_id,
            active_requests,
        ) {
            if let Err(e) = client.stop_sending(rid).await {
                // `should_stop_sending` のガードにより、ここでは peer_ended / session_terminated は
                // どちらも偽である (peer 起点の終了では送らず、その他の失敗だけがここに来る)
                log_failure(
                    format_args!("Failed to send STOP_SENDING for {kind:?}: {e}"),
                    is_connection_closed(&e),
                );
            }
        }
    }
}

/// stream task の終了を待つ
///
/// peer が STOP_SENDING に従わない場合でも録画の finalize に到達できるよう上限を設ける。
pub(super) async fn join_stream_tasks(state: &mut PipelineState) {
    let PipelineState {
        join_set,
        fatal_error,
        ..
    } = state;
    // transport 自体のエラーで抜けた場合は、live stream の FIN を待たずにタスクを打ち切る
    if fatal_error.is_some() {
        join_set.abort_all();
    }
    // peer が STOP_SENDING に従わない場合でも録画の finalize に到達できるよう上限を設ける
    let join_deadline = tokio::time::Instant::now() + STREAM_JOIN_TIMEOUT;
    loop {
        match tokio::time::timeout_at(join_deadline, join_set.join_next()).await {
            Ok(Some(Ok(()))) => {}
            // abort による打ち切りは異常ではない
            Ok(Some(Err(e))) if e.is_cancelled() => {}
            Ok(Some(Err(e))) => tracing::warn!("Stream task panicked: {e}"),
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    "Timed out waiting for stream tasks; aborting them to complete shutdown"
                );
                join_set.abort_all();
                break;
            }
        }
    }
}

/// session を正常終了し、datagram 受信タスクと録画を停止する
///
/// 自側で終了コード付きに閉じた場合は、閉じた session へ GOAWAY / 正常 close を送らない。
pub(super) async fn close_session_and_finalize(state: &mut PipelineState) -> Result<()> {
    let PipelineState {
        client,
        recorder,
        datagram_task,
        peer_ended,
        session_terminated,
        fatal_error,
        total_streams,
        ..
    } = state;
    // transport 自体のエラーで抜けた場合は接続が死んでいるため、GOAWAY / 正常 close は送らない
    let session_alive = fatal_error.is_none();
    // 自側で終了コード付きに閉じた場合は、閉じた session へ GOAWAY / 正常 close を送らない
    if session_alive && should_close_gracefully(*session_terminated) {
        if let Err(e) = client.send_goaway(Vec::new(), 5000).await {
            // `should_close_gracefully` のガードにより session_terminated はここでは偽である
            log_failure(
                format_args!("Failed to send GOAWAY: {e}"),
                *peer_ended || is_connection_closed(&e),
            );
        }

        if let Err(e) = client.close(0, "").await {
            log_failure(
                format_args!("Failed to close session gracefully: {e}"),
                *peer_ended || is_connection_closed(&e),
            );
        }
    }

    // datagram 受信タスクを止める。このタスクはデコード済み音声フレームの送信側を保持して
    // いるため、残したままだとプレイヤーが「音声チャネルの切断」を観測できず、終了できない
    // (接続は既に閉じており、datagram の受信を続ける意味も無い)。
    datagram_task.abort();
    let _ = datagram_task.await;

    // 録画を finalize してライタースレッドの終了を待つ。ここまでで stream task はすべて
    // 終了している
    if let Some(recorder) = recorder.take()
        && let Err(e) = recorder.finish()
    {
        tracing::error!("Failed to finalize MP4 recording: {e}");
        if fatal_error.is_none() {
            *fatal_error = Some(e);
        }
    }

    if let Some(e) = fatal_error.take() {
        return Err(e);
    }

    tracing::info!("Pipeline stopped: {total_streams} streams received");
    Ok(())
}

/// データストリームを受信し、main ループと終了処理を実行する
///
/// 受け取った状態を分解してローカル変数として扱い、stream の accept・session イベント・
/// 移行の結果・tick を select! で待つ。ループを抜けた後は stream task と移行タスクを止め、
/// 録画を finalize して結果を返す。
pub(super) async fn run_data_stream_loop(mut state: PipelineState) -> Result<()> {
    'main: loop {
        if state.subscribe_tracks && state.catalog_complete {
            tracing::info!("Startup catalog is complete; ending the pipeline");
            break 'main;
        }
        spawn_pending_streams(&mut state);

        // SUBSCRIBE_TRACKS の PUBLISH 待ちの間に受け取ったイベントを先に処理する。
        // 待ちの間に catalog 更新や他の要求が届いても取りこぼさない。
        while let Some(event) = state.pending_client_events.pop_front() {
            if matches!(
                handle_client_event(&mut state, Ok(Some(event))).await,
                LoopFlow::Break
            ) {
                break 'main;
            }
        }

        // 水が多すぎるときは accept を止める。select! の分岐に入らなければ
        // 接続が stream を保持する
        let accepting = state.pending_streams.len() < MAX_CONCURRENT_STREAMS * 4;

        tokio::select! {
            result = state.recv_acceptor.accept_recv_stream(), if accepting => {
                if matches!(
                    handle_accepted_stream(&mut state, result),
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            Some(object) = state.catalog_rx.recv() => {
                if matches!(handle_catalog_object(&mut state, object), LoopFlow::Break) {
                    break 'main;
                }
            }
            notable = state.client.next_event() => {
                if matches!(
                    handle_client_event(&mut state, notable).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            result = async {
                // 移行の結果は oneshot で届く。移行していないときは発火しない
                match state.migration_rx.as_mut() {
                    Some(rx) => rx.await.map_err(|_| ()),
                    None => std::future::pending().await,
                }
            }, if state.migration_in_progress => {
                if matches!(
                    handle_migration_result(&mut state, result).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            Some(event) = state.request_migration_rx.recv() => {
                if matches!(
                    handle_side_session_event(&mut state, event).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            changed = async {
                // WebTransport の drain (WT_DRAIN_SESSION / HTTP/3 GOAWAY) を観測する
                // (draft-ietf-webtrans-http3-16 §4.7 / draft-ietf-webtrans-http2-16 §6.13)。
                // draft 由来の仕様であり将来変更されうる。QUIC 直接接続と QMux では
                // `wt_session_state_rx` が `None` になり、この分岐は発火しない
                match state.wt_session_state_rx.as_mut() {
                    Some(rx) => rx.changed().await.map_err(|_| ()),
                    None => std::future::pending().await,
                }
            } => {
                if matches!(
                    handle_webtransport_state_change(&mut state, changed),
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            Some(termination) = state.termination_rx.recv() => {
                if matches!(
                    handle_session_termination(&mut state, termination).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            _ = state.tick_interval.tick() => {
                if matches!(handle_tick(&mut state).await, LoopFlow::Break) {
                    break 'main;
                }
            }
            _ = state.shutdown_monitor.recv() => {
                tracing::info!("Shutdown signal received");
                break 'main;
            }
            _ = &mut state.player_stop => {
                // プレイヤーの終了 (ウィンドウを閉じた等) でも録画を finalize するため、
                // pipeline を止めて run の後始末 (Recorder の join) へ進む
                tracing::info!("Player stopped, stopping pipeline");
                break 'main;
            }
        }
    }

    finish_pipeline(state).await
}
