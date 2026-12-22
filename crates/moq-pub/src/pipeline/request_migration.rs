//! GOAWAY による request 単位移行 (side session)

use super::*;

pub(super) struct RequestMigrationContext<'a> {
    pub(super) handle: &'a mut StreamHandle,
    pub(super) catalog: &'a mut CatalogState,
    pub(super) current_video_writer: &'a mut Option<SubgroupWriter>,
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    pub(super) current_sap_timeline_writer: &'a mut Option<SubgroupWriter>,
    pub(super) locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) gop_tracker: &'a mut GopTracker,
    pub(super) session_ended: &'a mut bool,
    pub(super) request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    pub(super) migrating_tracks: &'a mut Vec<PublishTrack>,
    pub(super) video_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) sap_timeline_publish_target: &'a mut Option<PublishTarget>,
    pub(super) catalog_publish_target: &'a mut Option<PublishTarget>,
    pub(super) catalog_request_id: &'a mut u64,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) video_request_id: &'a mut Option<u64>,
    pub(super) sap_timeline_request_id: &'a mut Option<u64>,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
    pub(super) audio_config_sent: &'a mut bool,
}

/// request 単位移行の side session から届いたイベントを処理する
pub(super) async fn handle_request_migration_event(
    state: &mut PublisherPipelineState<'_>,
    event: RequestMigrationEvent,
) -> Result<LoopFlow> {
    let mut context = RequestMigrationContext {
        handle: &mut *state.handle,
        catalog: &mut *state.catalog,
        current_video_writer: &mut *state.current_video_writer,
        current_audio_writer: &mut *state.current_audio_writer,
        current_sap_timeline_writer: &mut *state.current_sap_timeline_writer,
        locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
        peer_subscriptions: &mut *state.peer_subscriptions,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        request_migration_sessions: &mut *state.request_migration_sessions,
        migrating_tracks: &mut *state.migrating_tracks,
        video_publish_target: &mut *state.video_publish_target,
        audio_publish_target: &mut *state.audio_publish_target,
        sap_timeline_publish_target: &mut *state.sap_timeline_publish_target,
        catalog_publish_target: &mut *state.catalog_publish_target,
        catalog_request_id: &mut *state.catalog_request_id,
        audio_request_id: &mut *state.audio_request_id,
        video_request_id: &mut *state.video_request_id,
        sap_timeline_request_id: &mut *state.sap_timeline_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
        audio_config_sent: &mut *state.audio_config_sent,
    };
    match event {
        RequestMigrationEvent::Migrated {
            url,
            kind,
            old_request_id,
            new_request_id,
            new_track_alias,
            data_plane,
            handle,
        } => {
            handle_migrated_request(
                &mut context,
                MigratedRequest {
                    url,
                    kind,
                    old_request_id,
                    new_request_id,
                    new_track_alias,
                    data_plane,
                    handle,
                },
            )
            .await;
        }
        RequestMigrationEvent::Ended { url } => {
            return Ok(handle_side_session_ended(&mut context, &url));
        }
        RequestMigrationEvent::Failed {
            url,
            kind,
            old_request_id,
            reason,
        } => {
            return Ok(handle_migrated_request_failed(
                &mut context,
                &url,
                kind,
                old_request_id,
                &reason,
            ));
        }
        RequestMigrationEvent::SessionEvent { url, event } => {
            log_side_session_event(&url, event);
        }
    }
    Ok(LoopFlow::Continue)
}

/// side session への移行に成功した request
pub(super) struct MigratedRequest {
    /// 移行先の URL (side session を共有する単位)
    pub(super) url: ServerUrl,
    /// 移行した track 種別
    pub(super) kind: PublishTrack,
    /// 旧 session の request id
    pub(super) old_request_id: u64,
    /// side session で再発行した PUBLISH の request id
    pub(super) new_request_id: u64,
    /// 再発行に使った Track Alias
    pub(super) new_track_alias: u64,
    /// side session の Object 送信用ハンドル
    pub(super) data_plane: DataPlaneHandle,
    /// side session のストリーム開設用ハンドル
    pub(super) handle: StreamHandle,
}

/// side session で PUBLISH を再発行できた request を処理する
///
/// side session の確立と PUBLISH の再発行に成功したため、旧 session の当該 PUBLISH を終端し、
/// 以降の Object は side session へ送る。draft-ietf-moq-transport-23 §9.2 (GOAWAY) の
/// "close the old request stream using the appropriate mechanism"
pub(super) async fn handle_migrated_request(
    context: &mut RequestMigrationContext<'_>,
    request: MigratedRequest,
) {
    let MigratedRequest {
        url,
        kind,
        old_request_id,
        new_request_id,
        new_track_alias,
        data_plane,
        handle,
    } = request;
    match kind {
        PublishTrack::Video => {
            handle_migrated_video(context, old_request_id, new_request_id, handle, data_plane)
                .await;
        }
        PublishTrack::Audio => {
            handle_migrated_audio(context, old_request_id, new_request_id, handle, data_plane)
                .await;
        }
        PublishTrack::SapTimeline => {
            handle_migrated_sap_timeline(
                context,
                old_request_id,
                new_request_id,
                handle,
                data_plane,
            )
            .await;
        }
        PublishTrack::Catalog => {
            handle_migrated_catalog(context, old_request_id, new_request_id, handle, data_plane)
                .await;
        }
        PublishTrack::Unknown => {}
    }
    context.migrating_tracks.retain(|track| *track != kind);
    tracing::info!(
        "Migrated the {kind:?} PUBLISH to another session: url={}, old_request_id={old_request_id}, new_request_id={new_request_id}, track_alias={new_track_alias}",
        side_session_url_display(&url)
    );
}

/// 映像 track の PUBLISH を side session へ移す
pub(super) async fn handle_migrated_video(
    context: &mut RequestMigrationContext<'_>,
    old_request_id: u64,
    new_request_id: u64,
    migrated_handle: StreamHandle,
    migrated_data_plane: DataPlaneHandle,
) {
    // open 中の subgroup stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、
    // 先に writer を終端する
    if let Some(writer) = context.current_video_writer.take() {
        let start_location = context
            .video_request_id
            .and_then(|request_id| context.client.subscription_filter_start(request_id));
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing video subgroup stream after a request migration: {e}"
            );
        }
    }
    send_publish_done_best_effort(context.client, old_request_id, "video").await;
    *context.video_request_id = Some(new_request_id);
    // 新しい session では旧 Group を継続できないため、次のキーフレームで新しい Group を
    // 開始する。映像の writer は Group の先頭 (キーフレーム) でだけ作るため、ここでは作らず、
    // 次のキーフレームで side session の handle / data plane から作り直す
    context.gop_tracker.request_new_group();
    *context.video_publish_target = Some(PublishTarget {
        old_request_id,
        handle: migrated_handle,
        data_plane: migrated_data_plane,
    });
}

/// 音声 track の PUBLISH を side session へ移す
pub(super) async fn handle_migrated_audio(
    context: &mut RequestMigrationContext<'_>,
    old_request_id: u64,
    new_request_id: u64,
    migrated_handle: StreamHandle,
    migrated_data_plane: DataPlaneHandle,
) {
    // open 中の audio subgroup stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、
    // 先に writer を終端する。LOCMAF の音声は group の全 Object を単一の Subgroup に載せる
    // ため、新しい session では次の group の先頭から開き直す
    if let Some(writer) = context.current_audio_writer.take() {
        let start_location = context
            .audio_request_id
            .and_then(|request_id| context.client.subscription_filter_start(request_id));
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing audio subgroup stream after a request migration: {e}"
            );
        }
        if let Some(state) = context.locmaf_audio_group_state.as_mut() {
            state.reset();
        }
    }
    send_publish_done_best_effort(context.client, old_request_id, "audio").await;
    *context.audio_request_id = Some(new_request_id);
    // 新しい session の最初の音声 Object に Audio Config を載せ直す
    *context.audio_config_sent = false;
    *context.audio_publish_target = Some(PublishTarget {
        old_request_id,
        handle: migrated_handle,
        data_plane: migrated_data_plane,
    });
}

/// catalog track の PUBLISH を side session へ移し、カタログを送り直す
pub(super) async fn handle_migrated_catalog(
    context: &mut RequestMigrationContext<'_>,
    old_request_id: u64,
    new_request_id: u64,
    migrated_handle: StreamHandle,
    migrated_data_plane: DataPlaneHandle,
) {
    send_publish_done_best_effort(context.client, old_request_id, "catalog").await;
    *context.catalog_request_id = new_request_id;
    *context.catalog_publish_target = Some(PublishTarget {
        old_request_id,
        handle: migrated_handle,
        data_plane: migrated_data_plane,
    });
    // 新しい session でカタログを次の Group で送り直す
    // (draft-ietf-moq-msf-02 §5 (Catalog) / §6.1 (Group numbering))
    let sink = catalog_sink(
        context.client,
        context.catalog_publish_target.as_ref(),
        context.handle,
        context.data_plane,
        *context.catalog_request_id,
    );
    // カタログ未確定 (cmaf の確定前) は side session でも未確定のまま続け、確定した時点で
    // その時点の送り先へ送る
    if context.catalog.publication.can_republish() {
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
                "Failed to republish the catalog on the request migration side session: {e}"
            );
        }
    }
}

/// SAP Type timeline track の PUBLISH を side session へ移す
pub(super) async fn handle_migrated_sap_timeline(
    context: &mut RequestMigrationContext<'_>,
    old_request_id: u64,
    new_request_id: u64,
    migrated_handle: StreamHandle,
    migrated_data_plane: DataPlaneHandle,
) {
    // open 中の subgroup stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、
    // 先に writer を終端する。timeline は次の Group の先頭 Object から開き直す
    if let Some(writer) = context.current_sap_timeline_writer.take() {
        let start_location = context
            .sap_timeline_request_id
            .and_then(|request_id| context.client.subscription_filter_start(request_id));
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing SAP Type timeline subgroup stream after a request migration: {e}"
            );
        }
    }
    send_publish_done_best_effort(context.client, old_request_id, "sap timeline").await;
    *context.sap_timeline_request_id = Some(new_request_id);
    *context.sap_timeline_publish_target = Some(PublishTarget {
        old_request_id,
        handle: migrated_handle,
        data_plane: migrated_data_plane,
    });
}

/// side session が終了したときの処理
///
/// side session を共有するすべての track が送れなくなる。対象 URL の slot を削除し、
/// パイプラインを終了する。`*_publish_target` を `None` にすると「未移行」の意味になり、
/// main session の別 request の id で送信してしまうため、control GOAWAY の移行失敗と同じく
/// パイプラインを終了する扱いにする
pub(super) fn handle_side_session_ended(
    context: &mut RequestMigrationContext<'_>,
    url: &ServerUrl,
) -> LoopFlow {
    context
        .request_migration_sessions
        .remove(&side_session_key(url));
    tracing::warn!(
        "The request migration side session ended: url={}; ending the pipeline",
        side_session_url_display(url)
    );
    *context.session_ended = true;
    LoopFlow::Break
}

/// request 単位移行の PUBLISH 再発行に失敗したときの処理
///
/// 1 本の PUBLISH の再発行失敗である。control GOAWAY の移行失敗と同じく警告を出し、
/// 旧 session の終了経路へ進む。
///
/// テスト (peer_integration_tests の移行期限切れ) はこの文言の "Failed to migrate the" を
/// 待って期限切れを観測する。文言を変えるときはテストの needle も更新する
pub(super) fn handle_migrated_request_failed(
    context: &mut RequestMigrationContext<'_>,
    url: &ServerUrl,
    kind: PublishTrack,
    old_request_id: u64,
    reason: &str,
) -> LoopFlow {
    tracing::warn!(
        "Failed to migrate the {kind:?} PUBLISH to another session: url={}, request_id={old_request_id}: {reason}",
        side_session_url_display(url)
    );
    *context.session_ended = true;
    LoopFlow::Break
}

/// side session で観測した session イベントをログに残す
///
/// 移行済みの PUBLISH について side session で観測したイベントをログに残す。side session の
/// 後始末は main ループが所有する `MoqtClient` では行えないため、記録だけに留める
pub(super) fn log_side_session_event(url: &ServerUrl, event: SessionEvent) {
    match event {
        SessionEvent::PublishDoneReceived {
            request_id,
            status_code,
            stream_count,
            reason,
        } => {
            tracing::info!(
                "Received PUBLISH_DONE on the request migration side session: authority={}, request_id={request_id}, status_code={status_code}, stream_count={stream_count}, reason={}",
                url.authority,
                reason.as_str(),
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
                "Received REQUEST_ERROR on the request migration side session: authority={}, request_id={request_id}, error_code={error_code:#x}, retry_interval={retry_interval}, reason={}",
                url.authority,
                reason.as_str(),
            );
        }
        SessionEvent::GoawayReceived {
            new_session_uri,
            timeout,
            on_request_stream,
        } => {
            // side session の GOAWAY はさらに移行しない。移行対象の購読は relay が管理する
            // ため、ログだけ残す
            tracing::warn!(
                "Received GOAWAY on the request migration side session: authority={}, timeout={timeout}, on_request_stream={on_request_stream:?}, new_session_uri_len={}",
                url.authority,
                new_session_uri.len(),
            );
        }
        SessionEvent::CloseSession(err) => {
            tracing::warn!(
                "The request migration side session closed: authority={}, {:#x} {}",
                url.authority,
                err.code,
                err.reason,
            );
        }
        SessionEvent::PeerClosed(err) => {
            tracing::warn!(
                "The request migration side session was closed by peer: authority={}, {:#x} {}",
                url.authority,
                err.code,
                err.reason,
            );
        }
        other => {
            tracing::debug!(
                "Ignoring a session event on the request migration side session: authority={}, event={other:?}",
                url.authority,
            );
        }
    }
}

/// 同じ side session を共有する移行先 URL のキーを作る
///
/// 1 本の side session を共有できるのは、接続先が同じ URL の PUBLISH だけである。
/// [`shiguredo_moqt::moqt_uri::same_session_url`] と同じく authority、path、fragment で識別する。
/// fragment まで含めるのは、MSF fragment が track の namespace と認可トークン (cat) を
/// 変えうるためである。path は空か `/` で始まるため、authority との境界は曖昧にならない。
///
/// この文字列はログに出さない。fragment には認可トークンが含まれうるためである。
pub(super) fn side_session_key(url: &ServerUrl) -> String {
    use std::hash::{Hash, Hasher};

    fn hash(value: &str) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    // userinfo は同一性に使わない (認可情報であり、接続先の識別には authority の host / port で足りる)
    let authority = url.authority.rsplit('@').next().unwrap_or(&url.authority);
    let (path, query) = match url.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url.path.as_str(), None),
    };
    let (fragment_type, fragment_value) = match &url.fragment {
        Some(fragment) => (fragment.fragment_type.as_str(), fragment.value.as_str()),
        None => ("", ""),
    };
    let query_state = if query.is_some() { "q1" } else { "q0" };
    format!(
        "{}{}#{query_state}{:016x}#{}:{}",
        authority,
        path,
        hash(query.unwrap_or("")),
        hash(fragment_type),
        hash(fragment_value),
    )
}

/// side session の URL をログ表示用に整形する
///
/// query と fragment は実値ではなくハッシュを出し、authority の userinfo を除く。
/// 認可トークンを含み得る実値をログへ出さないための表示用関数であり、
/// 同一性のキーには [`side_session_key`] を使う。
pub(super) fn side_session_url_display(url: &ServerUrl) -> String {
    use std::hash::{Hash, Hasher};

    fn hash(value: &str) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    let authority = url.authority.rsplit('@').next().unwrap_or(&url.authority);
    let (path, query) = match url.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url.path.as_str(), None),
    };
    let (fragment_type, fragment_value) = match &url.fragment {
        Some(fragment) => (fragment.fragment_type.as_str(), fragment.value.as_str()),
        None => ("", ""),
    };
    let fragment = format!("{}:{}", hash(fragment_type), hash(fragment_value));
    match query {
        Some(query) => format!(
            "moqt://{authority}{path}?query={:016x}#{fragment}",
            hash(query)
        ),
        None => format!("moqt://{authority}{path}#{fragment}"),
    }
}

/// URL ごとに共有する side session へ送るコマンド
///
/// main ループは移行先 URL ごとに 1 本の side session を確立し、同じ URL を指す複数の
/// PUBLISH の移行要求をこのコマンドでまとめて送る。[`SideSessionCommand::Publish`] を
/// 受けたタスクは、確立済みの side session で PUBLISH を再発行する。
#[derive(Debug, Clone, Copy)]
pub(super) enum SideSessionCommand {
    /// 移行対象の PUBLISH を side session で再発行する
    Publish {
        /// 移行する track 種別
        kind: PublishTrack,
        /// 旧 session の request id (PUBLISH_DONE による終端は main ループが行う)
        old_request_id: u64,
        /// この PUBLISH の移行期限 (GOAWAY の Timeout から作る)
        deadline: MigrationDeadline,
    },
}

/// 移行先 URL ごとの side session
///
/// 同じ URL を指す複数の PUBLISH は、ここが持つコマンド送信チャネルで 1 本の side
/// session を共有する。main ループは送信に失敗したときと side session の終了を観測した
/// ときに slot を削除する。
pub(super) struct SideSessionSlot {
    /// side session へ PUBLISH の再発行を依頼するチャネル
    pub(super) commands: mpsc::Sender<SideSessionCommand>,
}

/// URL ごとに共有する request 移行 side session から main ループへ送るイベント
///
/// side session の確立と PUBLISH の再発行の結果と、side session で観測した session
/// イベントを main ループへ渡す。main ループは `MoqtClient` を 1 つだけ所有するため、
/// 移行対象の PUBLISH は専用タスクが確立した side session で扱う
/// (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "re-issue that specific request on a
/// session at the specified URI"。draft 由来の仕様であり将来変更されうる)。
///
/// 同じ移行先 URL の PUBLISH は 1 本の side session を共有するため、どの side session の
/// イベントかを `url` で識別する。
pub(super) enum RequestMigrationEvent {
    /// side session の確立と PUBLISH の再発行に成功した
    Migrated {
        /// 移行先の URL (side session を共有する単位)
        url: ServerUrl,
        /// 移行した track 種別
        kind: PublishTrack,
        /// 旧 session の request id (main ループが PUBLISH_DONE で終端する)
        old_request_id: u64,
        /// side session で再発行した PUBLISH の request id
        new_request_id: u64,
        /// 再発行に使った Track Alias (track ごとに固定)
        new_track_alias: u64,
        /// side session の Object 送信用ハンドル
        data_plane: DataPlaneHandle,
        /// side session のストリーム開設用ハンドル
        handle: StreamHandle,
    },
    /// 1 本の PUBLISH の再発行失敗 (期限切れ・接続失敗・再発行の失敗)
    ///
    /// session 全体の終了 ([`Self::Ended`]) と区別する。
    Failed {
        /// 移行先の URL (side session を共有する単位)
        url: ServerUrl,
        /// 移行できなかった track 種別
        kind: PublishTrack,
        /// 移行できなかった旧 session の request id
        old_request_id: u64,
        /// ログに出す失敗の説明
        reason: String,
    },
    /// side session で観測した session イベント (PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close)
    ///
    /// 1 本の side session は複数の track を扱う。PUBLISH_DONE / REQUEST_ERROR は request id を
    /// 持つためどの track のものか分かるが、session 全体のイベント (GOAWAY / close) は track に
    /// 紐づかない。そのためここでは track 種別を持たない。
    SessionEvent {
        /// イベントの発生元の side session の URL
        url: ServerUrl,
        /// side session で観測したイベント
        event: SessionEvent,
    },
    /// side session が終了した。その session を共有する移行済みの track はもう送れない
    Ended {
        /// 終了した side session の URL
        url: ServerUrl,
    },
}

/// URL ごとに共有する request 移行 side session を確立するための要求
pub(super) struct RequestMigrationRequest {
    /// 移行先の URL (GOAWAY の New Session URI)
    pub(super) url: ServerUrl,
    /// 接続と PUBLISH に使う設定 (main ループの設定を複製する)
    pub(super) config: Config,
    /// 送信する namespace
    pub(super) namespace: TrackNamespace,
}

/// side session タスクの `tokio::select!` が返す「何が起きたか」
///
/// `MoqtClient` はタスクが 1 つだけ所有するため、`select!` の腕では `client` を借用する
/// future だけを待ち、結果を受けて `client` を使う処理は `select!` の外で行う。その
/// 受け渡しに使う。腕ごとに完了した事実だけを持ち、判定は select の後で行う。
pub(super) enum SideSessionStep {
    /// `MoqtClient::next_event` の結果
    Event(std::result::Result<Option<ClientEvent>, TransportError>),
    /// side session が data stream を受理した結果
    Accepted(std::result::Result<Option<transport::RecvStream>, TransportError>),
    /// main ループからの PUBLISH 再発行要求 (チャネルが閉じたら `None`)
    Command(Option<SideSessionCommand>),
    /// 100 ms 周期の tick
    Tick,
}

/// URL ごとに共有する request 移行 side session を起動する
///
/// タスクは移行に成功した後も side session の受信を続け、同じ URL を指す 2 本目以降の
/// PUBLISH をコマンドで受け取って同じ session で再発行する。main ループは JoinHandle を
/// 保持し、run の終了時と session 全体の移行成功時に abort する (session 全体の移行が
/// 成功したときは、移行先の session が全 track を張り直すため abort する)。イベントは
/// 複数のタスクで共有するチャネルへ送る。
///
/// 戻り値のコマンド送信チャネルは main ループが URL ごとの [`SideSessionSlot`] に保持する。
pub(super) fn spawn_request_migration(
    task_monitor: &tokio_metrics::TaskMonitor,
    request: RequestMigrationRequest,
    initial: SideSessionCommand,
    events: mpsc::Sender<RequestMigrationEvent>,
) -> (
    tokio::task::JoinHandle<()>,
    mpsc::Sender<SideSessionCommand>,
) {
    let (commands_tx, commands_rx) =
        mpsc::channel::<SideSessionCommand>(REQUEST_MIGRATION_COMMAND_CHANNEL_SIZE);
    let connect_monitor = task_monitor.clone();
    let instrument_monitor = task_monitor.clone();
    let handle = tokio::spawn(instrument_monitor.instrument(async move {
        run_request_migration(request, initial, commands_rx, connect_monitor, events).await;
    }));
    (handle, commands_tx)
}

/// 1 本の PUBLISH の再発行失敗を main ループへ通知する
///
/// main ループが既に終了している場合 (移行結果を読む者がいない) は通知できないが、
/// side session はこのタスクの終了で閉じるため、失敗を捨ててよい。
pub(super) async fn send_request_migration_failure(
    events: &mpsc::Sender<RequestMigrationEvent>,
    url: &ServerUrl,
    kind: PublishTrack,
    old_request_id: u64,
    reason: String,
) {
    let _ = events
        .send(RequestMigrationEvent::Failed {
            url: url.clone(),
            kind,
            old_request_id,
            reason,
        })
        .await;
}

/// side session で 1 本の PUBLISH を再発行し、成功を main ループへ通知する
///
/// 期限が残っていなければ PUBLISH の応答を待たずに失敗として扱う。期限の途中で応答待ちを
/// 打ち切る場合も、session を放置すると peer が timeout まで資源を保持するため NO_ERROR で
/// 閉じる。1 本の PUBLISH の失敗は session 全体の終了ではないため
/// [`RequestMigrationEvent::Failed`] で報告し、戻り値 `false` で呼び出し側に side session を
/// 終えさせる (失敗した track の PUBLISH はもう送れない)。
pub(super) async fn reissue_publish_on_side_session(
    client: &mut MoqtClient,
    request: &RequestMigrationRequest,
    events: &mpsc::Sender<RequestMigrationEvent>,
    command: SideSessionCommand,
) -> bool {
    let SideSessionCommand::Publish {
        kind,
        old_request_id,
        deadline,
    } = command;

    let remaining = deadline.remaining();
    if remaining.is_zero() {
        close_session_after_failed_publish(client).await;
        send_request_migration_failure(
            events,
            &request.url,
            kind,
            old_request_id,
            "the migration deadline expired before re-issuing the PUBLISH".to_string(),
        )
        .await;
        return false;
    }
    let published = tokio::time::timeout(remaining, async {
        match kind {
            PublishTrack::Video => {
                publish_video_track(client, &request.config, &request.namespace).await
            }
            PublishTrack::Audio => {
                publish_audio_track(client, &request.config, &request.namespace).await
            }
            PublishTrack::SapTimeline => {
                publish_sap_timeline_track(client, &request.config, &request.namespace).await
            }
            PublishTrack::Catalog => publish_catalog_track(client, &request.namespace).await,
            // 移行の対象は PUBLISH した track だけである。main ループは Unknown を
            // 移行に回さないため到達しない
            PublishTrack::Unknown => Err(Error::Other(
                "a request-scoped GOAWAY migration requires a published track".to_string(),
            )),
        }
    })
    .await;
    let new_request_id = match published {
        Ok(Ok(new_request_id)) => new_request_id,
        Ok(Err(e)) => {
            close_session_after_failed_publish(client).await;
            send_request_migration_failure(
                events,
                &request.url,
                kind,
                old_request_id,
                format!("failed to re-issue the PUBLISH on the new session: {e}"),
            )
            .await;
            return false;
        }
        Err(_) => {
            close_session_after_failed_publish(client).await;
            send_request_migration_failure(
                events,
                &request.url,
                kind,
                old_request_id,
                "the PUBLISH re-issue did not complete within the migration deadline".to_string(),
            )
            .await;
            return false;
        }
    };
    let Some(new_track_alias) = track_alias(kind) else {
        // Unknown は上の PUBLISH で Failed になるため到達しない
        close_session_after_failed_publish(client).await;
        send_request_migration_failure(
            events,
            &request.url,
            kind,
            old_request_id,
            "the migrated PUBLISH has no track alias".to_string(),
        )
        .await;
        return false;
    };
    let data_plane = client.data_plane();
    let handle = client.handle();
    tracing::info!(
        "Re-issued the PUBLISH on the request migration side session: authority={}, kind={kind:?}, old_request_id={old_request_id}, new_request_id={new_request_id}, track_alias={new_track_alias}",
        request.url.authority
    );
    events
        .send(RequestMigrationEvent::Migrated {
            url: request.url.clone(),
            kind,
            old_request_id,
            new_request_id,
            new_track_alias,
            data_plane,
            handle,
        })
        .await
        .is_ok()
}

/// URL ごとに共有する request 移行 side session タスクの本体
///
/// 次の順に進む。
///
/// 1. 移行先の session を [`connect_with_retry`] で確立する。接続の設定・期限・指数的な
///    再試行は control GOAWAY の移行 ([`establish_publisher_session_with_retry`]) と同じで
///    ある。期限は最初の PUBLISH の移行期限 (GOAWAY の Timeout) を使う。
/// 2. main ループと同じタイムアウトを設定する。
/// 3. 最初の PUBLISH を再発行する。期限が残っていなければ接続を閉じて失敗にする。
/// 4. 成功を `Migrated` として main ループへ通知し、side session の受信ループを回す。
/// 5. 受信ループでは同じ URL を指す追加の PUBLISH をコマンドで受け取り、同じ session で
///    再発行する。session イベントの転送と 100 ms 周期の tick も行い、peer request は
///    REQUEST_NOT_SUPPORTED で拒否する。この example は side session で peer の要求を
///    処理しない (移行した PUBLISH の購読は relay が管理する)。
///
/// 1 本の PUBLISH の再発行失敗 (`Failed`) と session 全体の終了 (`Ended`) を区別して
/// main ループへ通知する。session が終了した場合は、その session を共有する移行済みの
/// track がすべて送れなくなるため `Ended` を送る。期限 ([`MigrationDeadline`]) は GOAWAY の
/// Timeout から作る。期限内に接続と再発行を終えられなければ `Failed` を送って終了し、
/// main ループは control GOAWAY の移行失敗と同じ終了経路へ進む。移行に成功した後の期限は
/// 旧 session を peer が閉じる時刻であり、side session の寿命ではないため `Failed` にしない。
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は draft 由来の仕様であり、将来変更されうる。
pub(super) async fn run_request_migration(
    request: RequestMigrationRequest,
    initial: SideSessionCommand,
    mut commands: mpsc::Receiver<SideSessionCommand>,
    task_monitor: tokio_metrics::TaskMonitor,
    events: mpsc::Sender<RequestMigrationEvent>,
) {
    // 1. 移行先の session を確立する
    //
    // 接続の失敗は connect_with_retry が期限内で再試行済みであるため、ここでは再試行しない
    // (同じ設定で失敗し続けるだけになる)。認可トークンの引き継ぎは migration_target が
    // 済ませている (同一 origin のときだけ引き継ぐ)。
    //
    // 期限は最初の PUBLISH のものを使う。同じ URL の 2 本目以降の GOAWAY は、確立済みの
    // session にコマンドとして届くため、ここでの接続期限には影響しない。
    let SideSessionCommand::Publish { deadline, .. } = initial;
    let params = publisher_connect_params(&request.config, &request.url);
    let connected =
        tokio_moq::connect_with_retry(&params, deadline, RetryPolicy::default(), &task_monitor)
            .await;
    let (mut client, mut recv_acceptor) = match connected {
        Ok(connected) => connected,
        Err(e) => {
            // 接続できなかった。この session で移行する最初の PUBLISH を Failed として
            // 報告する。待ち行列に残ったコマンドの track も移行できないが、main ループは
            // Failed を受けてパイプラインを終了するため、個別には報告しない
            let SideSessionCommand::Publish {
                kind,
                old_request_id,
                ..
            } = initial;
            send_request_migration_failure(
                &events,
                &request.url,
                kind,
                old_request_id,
                format!("failed to connect to the migration target: {e}"),
            )
            .await;
            return;
        }
    };
    tracing::info!(
        "Established the request migration side session: authority={}",
        request.url.authority
    );

    // 2. main ループと同じタイムアウトを設定する
    configure_publisher_session(&mut client);

    // 3. 最初の PUBLISH を再発行する
    //
    // 失敗は Failed として報告済みである。session を確立できていても移行先として使え
    // ないため、Ended は送らずにこのタスクを終える
    if !reissue_publish_on_side_session(&mut client, &request, &events, initial).await {
        return;
    }

    // 4. side session の受信ループ
    //
    // tick の周期は main ループと同じ 100 ms にする。`MoqtClient` の tick は session の
    // タイマー (control message timeout / data stream timeout / GOAWAY deadline) を進める
    // ため、ここが止まると side session の進行も止まる。
    let mut tick_interval = tokio::time::interval(Duration::from_millis(100));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    'receive: loop {
        let step = tokio::select! {
            event = client.next_event() => SideSessionStep::Event(event),
            accepted = recv_acceptor.accept_recv_stream() => {
                SideSessionStep::Accepted(accepted)
            }
            command = commands.recv() => SideSessionStep::Command(command),
            _ = tick_interval.tick() => SideSessionStep::Tick,
        };
        match step {
            SideSessionStep::Event(Ok(Some(ClientEvent::Session(event)))) => {
                // PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close は main ループへ渡す。
                // main ループが先に終了した場合は移行結果を読む者がいないため、side
                // session の受信を終える
                if events
                    .send(RequestMigrationEvent::SessionEvent {
                        url: request.url.clone(),
                        event,
                    })
                    .await
                    .is_err()
                {
                    break 'receive;
                }
            }
            SideSessionStep::Event(Ok(Some(ClientEvent::Request(peer_request)))) => {
                // side session では main ループと同じく peer request を処理しない。応答を
                // 返さないと peer の control message timeout を招くため拒否する
                tracing::warn!(
                    "Rejecting an unexpected peer request on the request migration side session: authority={}, request_id={}",
                    request.url.authority,
                    peer_request.request_id
                );
                if let Err(e) = client
                    .send_request_error(
                        peer_request.request_id,
                        REQUEST_NOT_SUPPORTED,
                        "publisher does not serve requests on the request migration side session",
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to reject a peer request on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                    break 'receive;
                }
            }
            SideSessionStep::Event(Ok(Some(ClientEvent::RequestUpdate(update)))) => {
                // draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 受信側は必ず 1 通の
                // REQUEST_OK / REQUEST_ERROR で応答する MUST
                tracing::info!(
                    "Received REQUEST_UPDATE on the request migration side session: authority={}, request_id={}",
                    request.url.authority,
                    update.request_id
                );
                if !update.is_acknowledged()
                    && let Err(e) = client.send_request_ok(update.request_id).await
                {
                    tracing::warn!(
                        "Failed to send REQUEST_OK on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                    break 'receive;
                }
            }
            SideSessionStep::Event(Ok(None)) => {
                tracing::info!(
                    "The request migration side session ended: authority={}",
                    request.url.authority
                );
                break 'receive;
            }
            SideSessionStep::Event(Err(e)) => {
                tracing::warn!(
                    "Request migration side session event error: authority={}, {e}",
                    request.url.authority
                );
                break 'receive;
            }
            SideSessionStep::Accepted(Ok(Some(mut stream))) => {
                // この example は side session で data stream を処理しない。受け取ったまま
                // 放置すると peer が flow control で待ち続けるため、未対応を表すコードで
                // 拒否する
                tracing::warn!(
                    "Rejecting an unexpected data stream on the request migration side session: authority={}, stream_id={}",
                    request.url.authority,
                    stream.stream_id()
                );
                // data stream の reset code は §12.5 の CANCELLED を使う
                // (REQUEST_NOT_SUPPORTED は §12.3 の REQUEST_ERROR コードであり、
                // §12.5 の 0x3 は SESSION_CLOSED を意味する)
                if let Err(e) = stream.stop_sending(0x1).await {
                    tracing::debug!(
                        "Failed to stop an unexpected data stream on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                }
            }
            SideSessionStep::Accepted(Ok(None)) => {
                tracing::info!(
                    "No more data streams on the request migration side session: authority={}",
                    request.url.authority
                );
                break 'receive;
            }
            SideSessionStep::Accepted(Err(e)) => {
                // セッション終了と接続クローズは期待される終了であるため info に揃える
                if is_connection_closed(&e) {
                    tracing::info!(
                        "Request migration side session closed by transport: authority={}, {e}",
                        request.url.authority
                    );
                } else {
                    tracing::warn!(
                        "Failed to accept a data stream on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                }
                break 'receive;
            }
            SideSessionStep::Tick => {
                // main ループと同じく、session のタイマーを進める
                client.tick_now();
            }
            SideSessionStep::Command(Some(command)) => {
                // 同じ移行先 URL を指す 2 本目以降の PUBLISH は、確立済みの session で
                // 再発行する。1 本の再発行の失敗は Failed として報告済みであり、session
                // 全体の終了ではないため Ended は送らない。main ループは Failed を受けて
                // パイプラインを終了するため、このタスクもここで終える
                if !reissue_publish_on_side_session(&mut client, &request, &events, command).await {
                    return;
                }
            }
            SideSessionStep::Command(None) => {
                // main ループが slot を破棄した (run の終了)。新しい PUBLISH の依頼は
                // 来ないため side session を終える
                tracing::debug!(
                    "The request migration command channel closed: authority={}",
                    request.url.authority
                );
                break 'receive;
            }
        }
    }
    // side session を失ったことを main ループへ伝える。この session を共有する移行済みの
    // track はすべて送れなくなるためである
    let _ = events
        .send(RequestMigrationEvent::Ended {
            url: request.url.clone(),
        })
        .await;
}
