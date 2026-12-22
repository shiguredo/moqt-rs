//! 接続、カタログ購読、メディア準備、受信ループの実行時状態の組み立て

use super::*;

/// 接続とカタログ購読の結果
///
/// [`run`] の前半 (接続・タイムアウト設定・カタログ購読・カタログの解決) で作り、後半
/// (トラックの購読・録画器とチャネルの準備) へ渡す。
pub(super) struct CatalogSession {
    /// 現在の session を駆動するクライアント
    pub(super) client: MoqtClient,
    /// 現在の session の data stream の受信口
    pub(super) recv_acceptor: transport::StreamAcceptor,
    /// 受信 stream を Session へ登録するためのハンドル
    pub(super) data_plane: DataPlaneHandle,
    /// SUBSCRIBE_TRACKS に使う namespace prefix
    pub(super) subscribe_tracks_namespace: TrackNamespace,
    /// session 移行で catalog を張り直すときに使う namespace
    pub(super) catalog_namespace_for_migration: TrackNamespace,
    /// catalog 購読の結果
    pub(super) catalog_sub: SubscribeResult,
    /// 起動時の catalog の圧縮方式
    pub(super) initial_catalog_compression: Option<MsfCompression>,
    /// 適用済みのカタログ状態
    pub(super) catalog_state: MsfCatalogReceiver,
    /// catalog から解決したビデオトラック情報
    pub(super) video_info: Option<VideoTrackInfo>,
    /// catalog から解決したオーディオトラック情報
    pub(super) audio_info: Option<AudioTrackInfo>,
    /// 選択した映像 track に対応する SAP Type timeline track (購読しない場合は `None`)
    pub(super) sap_timeline: Option<SapTimelineInfo>,
    /// 映像トラックを購読するか
    pub(super) subscribe_video: bool,
    /// 音声トラックを購読するか
    pub(super) subscribe_audio: bool,
    /// 選択した映像 track の targetLatency の材料
    pub(super) video_latency: Option<SubscribedTrackLatency>,
    /// 選択した音声 track の targetLatency の材料
    pub(super) audio_latency: Option<SubscribedTrackLatency>,
    /// カタログの `targetLatency` をプレイヤーへ渡すセル
    ///
    /// Track Property からの初期化失敗で別の候補へ切り替えたとき、
    /// `targetLatency` を再計算して反映するために保持する。
    pub(super) target_latency_ms: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// 映像トラックを購読しているかをプレイヤーへ渡すセル
    pub(super) video_subscribed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 現在受信前提の購読の request id
    pub(super) active_requests: HashSet<u64>,
    /// PUBLISH_DONE の終端待ち
    pub(super) publish_done_pending: HashMap<u64, (TrackKind, PublishDoneKind)>,
    /// 恒久的に終了した track
    pub(super) permanently_ended_tracks: HashSet<TrackKind>,
    /// 移行待ち (GOING_AWAY) の track
    pub(super) migration_pending_tracks: HashSet<TrackKind>,
}

/// トラック購読と実行時状態の準備に使う入力
///
/// [`prepare_runtime`] へ、[`run`] の引数のうち購読の確立後に受け取るものをまとめて渡す。
pub(super) struct RuntimeSetup<'a> {
    /// パイプラインの設定
    pub(super) config: &'a Config,
    /// 再生するか
    pub(super) playback: bool,
    /// 生成するタスクのメトリクスを収集する monitor
    pub(super) task_monitor: &'a tokio_metrics::TaskMonitor,
    /// デコード済み映像フレームの送り先
    pub(super) frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    pub(super) audio_tx: AudioFrameSender,
    /// 表示待ちの映像フレーム数
    pub(super) display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// graceful shutdown の契機を受信する monitor
    pub(super) shutdown_monitor: tokio_utils::ShutdownMonitor,
    /// 再生側の終了を伝える受信器
    pub(super) player_stop: tokio::sync::oneshot::Receiver<()>,
}

/// 接続を確立した session の状態
///
/// カタログ購読の前に確定する値をまとめ、カタログ購読の関数へ渡す。
pub(super) struct ConnectedSession {
    /// 現在の session を駆動するクライアント
    pub(super) client: MoqtClient,
    /// 現在の session の data stream の受信口
    pub(super) recv_acceptor: transport::StreamAcceptor,
    /// 受信 stream を Session へ登録するためのハンドル
    pub(super) data_plane: DataPlaneHandle,
    /// SUBSCRIBE_TRACKS に使う namespace prefix
    pub(super) subscribe_tracks_namespace: TrackNamespace,
    /// catalog 購読に使う namespace
    pub(super) catalog_namespace: TrackNamespace,
}

/// 接続を確立し、SETUP ハンドシェイクとタイムアウト設定を行う
///
/// 名前解決、解決したアドレスのフォールバック、transport ごとの分岐は tokio_moq の共通の
/// 接続経路が担う (GOAWAY 後の移行でも同じ経路を使う)。
pub(super) async fn connect_subscriber(
    config: &Config,
    namespace: TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<ConnectedSession> {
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

    // 1. 接続確立と SETUP ハンドシェイク
    //
    // 名前解決、解決したアドレスのフォールバック、transport ごとの分岐は
    // tokio_moq の共通の接続経路が担う (GOAWAY 後の移行でも同じ経路を使う)。
    let (mut client, recv_acceptor) = tokio_moq::connect(
        &tokio_moq::ConnectParams {
            url: &config.url,
            transport: config.transport,
            cert: config.cert.as_deref(),
            insecure: config.insecure,
            impl_name: "moq-sub",
            max_filter_ranges: None,
            // subscriber は WebTransport 経路で datagram を継続受信する
            receive_datagrams: true,
            // subscriber は datagram を送らない
            datagram_max_size: None,
            multipath: config.multipath.clone(),
            happy_eyeballs: happy_eyeballs::Config::default(),
        },
        task_monitor,
    )
    .await?;

    // CLI で §8.8 表現としてパース済みの namespace をそのまま使う
    // `config` から move して受け取る。購読呼び出しを catalog track の namespace に変える 1 行の
    // 変更は、move 済みの値の再利用としてコンパイルエラーになる
    // SUBSCRIBE_TRACKS の prefix と、GOAWAY 移行後に同じ prefix で送り直すための複製。
    // `namespace` は catalog の購読で move するため、先に複製を取っておく
    let subscribe_tracks_namespace = namespace.clone();
    let data_plane = client.data_plane();

    // 2. タイムアウト設定
    client.set_control_message_timeout_ms(Some(30000));
    client.set_data_stream_timeout_ms(Some(30000));
    tracing::info!(
        "Session timeouts: control={:?}ms, data={:?}ms",
        client.control_message_timeout_ms(),
        client.data_stream_timeout_ms(),
    );

    Ok(ConnectedSession {
        client,
        recv_acceptor,
        data_plane,
        subscribe_tracks_namespace,
        catalog_namespace: namespace,
    })
}

/// FILL_PARAMETERS 付き SUBSCRIBE でカタログを取得し、購読する track を決める
///
/// カタログを購読して fill fetch stream と購読で届くカタログを解決し、映像 / 音声の
/// 購読可否と `targetLatency` の反映までを担う。
pub(super) async fn subscribe_catalog(
    connected: ConnectedSession,
    config: &Config,
    target_latency_ms: &std::sync::Arc<std::sync::atomic::AtomicI64>,
    video_subscribed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<CatalogSession> {
    let ConnectedSession {
        mut client,
        mut recv_acceptor,
        data_plane,
        subscribe_tracks_namespace,
        catalog_namespace: namespace,
    } = connected;

    // 3. カタログを FILL_PARAMETERS 付き SUBSCRIBE で取得する
    // 移行 (GOAWAY) で catalog を張り直すときに使う namespace
    let catalog_namespace_for_migration = namespace.clone();
    let catalog_sub = subscribe_catalog_track(&mut client, config, &namespace).await?;

    // 現在受信前提の購読の request id。PUBLISH_DONE を受けた request はここから外し、
    // shutdown 時の STOP_SENDING 対象を絞る
    let mut active_requests: HashSet<u64> = HashSet::new();
    active_requests.insert(catalog_sub.request_id);
    // PUBLISH_DONE で Terminated になった購読の終了待ち
    //
    // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) は購読単位の終端であり、
    // §12.4 (Publish Done Codes) は status ごとに意味が異なる。1 track の終了で
    // `peer_ended` を立ててパイプライン全体を終了させるのではなく、終了待ちの
    // request を Session の cleanup_ready の完了まで追い、cleanup できた track だけを
    // 終了させる
    let publish_done_pending: HashMap<u64, (TrackKind, PublishDoneKind)> = HashMap::new();
    // 恒久的に終了した track (media に加えて catalog も) と、移行待ち
    // (GOING_AWAY) の track。全 media 終了の判定は video / audio のみを見るため、
    // catalog がこの集合に載っても media の終了判定には影響しない
    //
    // 起動時の購読 (catalog / video / audio) は、購読を確立したときに active_requests へ
    // 登録する。reissue / session 移行の経路は張り直した new request_id を登録する。reissue
    // 成功時 / session 移行成功時に `migration_pending_tracks` は解除される
    let permanently_ended_tracks: HashSet<TrackKind> = HashSet::new();
    let migration_pending_tracks: HashSet<TrackKind> = HashSet::new();

    // fill fetch stream と購読で届くカタログを読み、MSF の配置規則で適用する
    let initial_catalog_compression = catalog_track_compression(&catalog_sub.track_properties)?;
    let CatalogResolution {
        state: catalog_state,
        video: video_info,
        audio: audio_info,
        video_latency,
        audio_latency,
        sap_timeline,
    } = resolve_initial_catalog(
        &mut recv_acceptor,
        &data_plane,
        &catalog_sub,
        namespace,
        initial_catalog_compression,
        &config.clear_keys,
        &catalog_fragment(&config.url),
    )
    .await?;
    log_catalog_tracks(&video_info, &audio_info);
    let (subscribe_video, subscribe_audio) =
        select_subscription_targets(config, &video_info, &audio_info, video_subscribed)?;
    // 映像を購読しない構成では、対応する SAP Type timeline も購読しない
    let sap_timeline = if subscribe_video { sap_timeline } else { None };
    if let Some(sap) = &sap_timeline {
        tracing::info!(
            "Catalog SAP type timeline track: namespace={}, name={}",
            serialize_namespace(&sap.namespace),
            sap.track_name,
        );
    }
    apply_catalog_target_latency(
        &catalog_state,
        target_latency_ms,
        video_latency,
        audio_latency,
        subscribe_video,
        subscribe_audio,
    );

    Ok(CatalogSession {
        client,
        recv_acceptor,
        data_plane,
        subscribe_tracks_namespace,
        catalog_namespace_for_migration,
        catalog_sub,
        initial_catalog_compression,
        catalog_state,
        video_info,
        audio_info,
        sap_timeline,
        subscribe_video,
        subscribe_audio,
        video_latency,
        audio_latency,
        target_latency_ms: std::sync::Arc::clone(target_latency_ms),
        video_subscribed: std::sync::Arc::clone(video_subscribed),
        active_requests,
        publish_done_pending,
        permanently_ended_tracks,
        migration_pending_tracks,
    })
}

/// FILL_PARAMETERS 付き SUBSCRIBE でカタログトラックを購読する
///
/// MSF は catalog の取得に "SUBSCRIBE with a Joining FETCH (offset = 0)" を MUST とする
/// (draft-ietf-moq-msf-02 §5 (Catalog))。Joining FETCH は draft-20 で削除され
/// (draft-ietf-moq-transport-23 Appendix A.4 の "Since draft-ietf-moq-transport-19" に記録)、
/// §3.5 (Joining an Ongoing Track) が示す購読パターンに置き換わった:
///
/// 1. catalog track を Location Filter Next Object (§9.19.9 Table 6 の Type 0x05) と
///    FILL_PARAMETERS (§9.19.15) で SUBSCRIBE する。FILL 内側の Location Filter は
///    現在 Group の先頭から埋める Relative Start (Type 0x01 の StartGroup=1) にする
/// 2. publisher は fill range を fill fetch stream (§3.4) で送る。購読より前に publish
///    された独立カタログがこれで届き、以後の delta は購読で届く。どちらも同じ
///    `MsfCatalogReceiver` へ到着順に適用する
///
/// Group ID を 0 と仮定してはならない。publisher は再起動時に以前 publish したどの
/// Group ID よりも大きい値から始める MUST があり (draft-ietf-moq-msf-02 §6.1
/// (Group numbering))、Unix epoch ミリ秒を開始値にする実装が一般的である。
///
/// C4M 認可トークンは `MoqtClient` が URL の C4M トークンをすべて付けるため、ここでは
/// 指定しない (draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization))。
pub(super) async fn subscribe_catalog_track(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<SubscribeResult> {
    let catalog_params = with_rendezvous_timeout(
        catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
        config.rendezvous_timeout_ms,
    );
    let catalog_sub = client
        .subscribe_track_with_parameters(
            namespace.clone(),
            MSF_CATALOG_TRACK_NAME.to_vec(),
            catalog_params,
        )
        .await?;
    tracing::info!(
        "Subscribed to catalog track: alias={}, request_id={}, largest_object={:?}",
        catalog_sub.track_alias,
        catalog_sub.request_id,
        catalog_sub.largest_object,
    );
    Ok(catalog_sub)
}

/// fill fetch stream と購読で届くカタログを読み、MSF の配置規則で適用する
pub(super) async fn resolve_initial_catalog(
    recv_acceptor: &mut transport::StreamAcceptor,
    data_plane: &DataPlaneHandle,
    catalog_sub: &SubscribeResult,
    namespace: TrackNamespace,
    compression: Option<MsfCompression>,
    clear_keys: &[ClearKey],
    fragment: &str,
) -> Result<CatalogResolution> {
    receive_catalog(
        recv_acceptor,
        data_plane,
        catalog_sub.request_id,
        catalog_sub.track_alias,
        namespace,
        compression,
        clear_keys,
        fragment,
    )
    .await
}

/// catalog から解決したトラックの情報をログに出す
pub(super) fn log_catalog_tracks(
    video_info: &Option<VideoTrackInfo>,
    audio_info: &Option<AudioTrackInfo>,
) {
    if let Some(v) = video_info {
        tracing::info!(
            "Catalog video track: namespace={}, name={}, codec={}, {}x{} @ {} fps",
            serialize_namespace(&v.namespace),
            v.track_name,
            v.codec,
            v.width,
            v.height,
            v.fps,
        );
    }
    if let Some(a) = audio_info {
        tracing::info!(
            "Catalog audio track: namespace={}, name={}, codec={}, samplerate={}, channel_config={}",
            serialize_namespace(&a.namespace),
            a.track_name,
            a.codec,
            a.samplerate,
            a.channel_config,
        );
    }
}

/// 購読する track を決め、プレイヤーへ映像購読の有無を渡す
///
/// cli で無効化されたトラックは購読しない。映像トラックを購読しているかをプレイヤーへ
/// 渡す。音声だけの購読では、プレイヤーが到着基準の再生の遅れに下限を足し、目標の時刻を
/// 守らない並べ方にする。
pub(super) fn select_subscription_targets(
    config: &Config,
    video_info: &Option<VideoTrackInfo>,
    audio_info: &Option<AudioTrackInfo>,
    video_subscribed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(bool, bool)> {
    let subscribe_video = config.video_enabled && video_info.is_some();
    let subscribe_audio = config.audio_enabled && audio_info.is_some();
    if !subscribe_video && !subscribe_audio {
        return Err(Error::Other(
            "no tracks to subscribe (catalog does not provide enabled video/audio track)"
                .to_string(),
        ));
    }
    let audio_only_subscription = is_audio_only_subscription(subscribe_video, subscribe_audio);
    video_subscribed.store(subscribe_video, std::sync::atomic::Ordering::Relaxed);
    if audio_only_subscription {
        tracing::info!(
            "Subscribing to the audio track only; the audio playout uses the audio-only arrival delay floor"
        );
    }
    Ok((subscribe_video, subscribe_audio))
}

/// カタログの targetLatency をプレイヤーへ渡す
///
/// プレイヤーは時間軸の総遅延の目標として反映する。対象は実際に購読する track の
/// render group に属する track に限る (別の render group の宣言値を購読中の track に
/// 適用しない。draft-ietf-moq-msf-02 §5.2.9 は同じ render group の track が同一の
/// targetLatency を持つことを MUST とする)。
pub(super) fn apply_catalog_target_latency(
    catalog_state: &MsfCatalogReceiver,
    target_latency_ms: &std::sync::Arc<std::sync::atomic::AtomicI64>,
    video_latency: Option<SubscribedTrackLatency>,
    audio_latency: Option<SubscribedTrackLatency>,
    subscribe_video: bool,
    subscribe_audio: bool,
) {
    let subscribed_latencies = subscribed_track_latencies(
        video_latency,
        audio_latency,
        subscribe_video,
        subscribe_audio,
    );
    let catalog_target_latency_ms = match catalog_state.catalog() {
        Some(catalog) => catalog_target_latency_ms(&catalog.tracks, &subscribed_latencies),
        None => None,
    };
    if let Some(catalog_target_latency_ms) = catalog_target_latency_ms {
        target_latency_ms.store(
            catalog_target_latency_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        tracing::info!("Using catalog targetLatency: {catalog_target_latency_ms}ms");
    }
}

/// 接続を確立し、タイムアウトを設定してカタログを購読・解決する
///
/// カタログの購読は FILL_PARAMETERS 付き SUBSCRIBE で行い、fill fetch stream と購読で
/// 届くカタログを解決する。解決した track の選択 (映像 / 音声の購読可否) と
/// `targetLatency` の反映までを担う。
pub(super) async fn connect_and_subscribe_catalog(
    config: &Config,
    namespace: TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
    target_latency_ms: &std::sync::Arc<std::sync::atomic::AtomicI64>,
    video_subscribed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<CatalogSession> {
    let connected = connect_subscriber(config, namespace, task_monitor).await?;
    subscribe_catalog(connected, config, target_latency_ms, video_subscribed).await
}

/// トラックを購読し、録画器・デコーダ・チャネルを用意して受信ループの状態を組み立てる
///
/// カタログが示す映像 / 音声トラックを購読し、MP4 録画とデコーダを準備する。その後、
/// stream task と datagram 受信タスクが使うチャネルと共有状態を作り、[`PipelineState`] を返す。
/// 映像トラックの購読結果
pub(super) enum VideoSubscribeOutcome {
    /// 購読を確立した
    Subscribed {
        /// SUBSCRIBE_OK の Track Property 0x0D で運ばれた LOC の Video Config
        track_video_config: Option<Vec<u8>>,
    },
    /// Track Property からの初期化に失敗して購読をキャンセルした、または authInfo の
    /// 認可トークンを解決できなかったため購読しなかった
    Unusable {
        /// 購読を試した track 名 (次の候補を選ぶときに除外する)
        track_name: String,
    },
}

/// 音声トラックの購読結果
pub(super) enum AudioSubscribeOutcome {
    /// 購読を確立した
    Subscribed {
        /// 音声のサンプルレートとチャンネル数
        params: (u32, u8),
    },
    /// Track Property からの初期化に失敗して購読をキャンセルした、または authInfo の
    /// 認可トークンを解決できなかったため購読しなかった
    Unusable {
        /// 購読を試した track 名 (次の候補を選ぶときに除外する)
        track_name: String,
    },
}

/// 映像トラックの購読に使う main ループ側の状態
pub(super) struct SubscribeVideoContext<'a> {
    /// 現在の session を駆動するクライアント
    pub(super) client: &'a mut MoqtClient,
    /// catalog から解決した映像トラック情報
    ///
    /// Track Property から CMAF Header を取得する track は、購読の確立後にこの値を更新する。
    pub(super) video_info: &'a mut Option<VideoTrackInfo>,
    /// 適用済みのカタログ状態 (Track Property から CMAF Header を解決するときに使う)
    pub(super) catalog_state: &'a MsfCatalogReceiver,
    /// 復号に使う ClearKey
    pub(super) clear_keys: &'a [ClearKey],
    /// パイプラインの設定
    pub(super) config: &'a Config,
    /// Track Alias から購読エントリを引く表
    pub(super) track_map: &'a mut HashMap<u64, TrackSubscription>,
    /// 現在受信前提の購読の request id
    pub(super) active_requests: &'a mut HashSet<u64>,
    /// 自側が発行した FETCH の配送先
    pub(super) fetch_targets: &'a SharedFetchTargets,
    /// 再発行に使うメディア FETCH の要求内容
    pub(super) fetch_requests: &'a mut HashMap<u64, FetchRequestTarget>,
    /// 映像購読の request id
    pub(super) video_request_id: &'a mut Option<u64>,
    /// 映像購読の track alias
    pub(super) video_alias: &'a mut Option<u64>,
    /// 映像の購読境界 (SUBSCRIBE_OK の Largest Object)
    pub(super) video_largest_object: &'a mut Option<Location>,
    /// 映像の codec (catalog の値)
    pub(super) video_codec: &'a mut Option<String>,
    /// 再生するか
    pub(super) playback: bool,
    /// 録画するか
    pub(super) recording_requested: bool,
}

/// 初期化データを解決できなかった購読をキャンセルする
///
/// 購読は既に確立しているため、alias を [`TrackKind::Discard`] にして、届き始めた
/// data stream を読み捨てる。request は STOP_SENDING で閉じる。購読を確立したが採用
/// しなかった track は、平文として配送経路へ流さない。
async fn cancel_unusable_subscription(
    client: &mut MoqtClient,
    track_map: &mut HashMap<u64, TrackSubscription>,
    track_alias: u64,
    request_id: u64,
    track_name: &str,
) {
    insert_track_subscription(track_map, track_alias, TrackKind::Discard);
    if let Err(e) = client.stop_sending(request_id).await {
        tracing::warn!(
            "Failed to cancel a media subscription after rejecting its initialization data: track={:?}, request_id={}, {e}",
            track_name,
            request_id
        );
    }
}

/// 映像トラックを購読し、直近の Group の FETCH と復号器の確認を行う
///
/// 購読より前に publish された Group は購読では届かないため、SUBSCRIBE_OK の Largest Object を
/// 基準に直近の Group を FETCH で要求する。再生する場合は復号器を 1 つ作って利用可能か
/// 確認する (録画のみの場合は復号器が無くても録画を続ける)。
///
/// cmaf の track-property の initRef を指す track は、SUBSCRIBE_OK の Track Property から
/// CMAF Header を取得して保護を判定する。欠落・不正・保護判定で購読不可になった場合は
/// 購読をキャンセルし、[`VideoSubscribeOutcome::Unusable`] を返す。authInfo の認可トークンを
/// 解決できない場合も SUBSCRIBE を送らずに `Unusable` を返す。
pub(super) async fn subscribe_video_track(
    context: SubscribeVideoContext<'_>,
) -> Result<VideoSubscribeOutcome> {
    let SubscribeVideoContext {
        client,
        video_info,
        catalog_state,
        clear_keys,
        config,
        track_map,
        active_requests,
        fetch_targets,
        fetch_requests,
        video_request_id,
        video_alias,
        video_largest_object,
        video_codec,
        playback,
        recording_requested,
    } = context;

    let (namespace, track_name, auth_tokens, codec, deferred_init) = {
        let Some(v) = video_info.as_ref() else {
            return Err(Error::Other("video_info is None".to_string()));
        };
        let auth_tokens = match v.auth_tokens.to_subscribe_auth(config.subscribe_tracks) {
            Some(auth_tokens) => auth_tokens,
            None => {
                tracing::warn!(
                    "Not subscribing to the video track {:?}: no usable authInfo token is available",
                    v.track_name
                );
                return Ok(VideoSubscribeOutcome::Unusable {
                    track_name: v.track_name.clone(),
                });
            }
        };
        (
            v.namespace.clone(),
            v.track_name.clone(),
            auth_tokens,
            v.codec.clone(),
            v.deferred_init.clone(),
        )
    };
    let video_target = SubscribeTarget {
        namespace: namespace.clone(),
        track_name: track_name.as_bytes().to_vec(),
        auth_tokens,
    };
    let video_sub = video_target
        .subscribe(
            client,
            // 起動時は前の session が無いため Location Filter を載せない
            with_rendezvous_timeout(
                video_subscribe_parameters(None),
                config.rendezvous_timeout_ms,
            ),
        )
        .await?;
    let track_video_config = if let Some(deferred) = deferred_init.as_ref() {
        // cmaf の track-property の initRef は、SUBSCRIBE_OK の Track Property (video は
        // VIDEO_CONFIG 0x0D) が CMAF Header (ftyp + moov) を運ぶ
        // (draft-ietf-moq-cmsf-02 §3.1 (Initialization data))。
        let Some(catalog) = catalog_state.catalog() else {
            tracing::warn!(
                "Not subscribing to the cmaf video track {:?}: the catalog is not available",
                track_name
            );
            cancel_unusable_subscription(
                client,
                track_map,
                video_sub.track_alias,
                video_sub.request_id,
                &track_name,
            )
            .await;
            return Ok(VideoSubscribeOutcome::Unusable {
                track_name: track_name.clone(),
            });
        };
        let property_bytes = video_sub
            .track_properties
            .find_bytes(deferred.property_type);
        let Some(resolved) = resolve_deferred_cmaf_init(
            deferred,
            property_bytes,
            catalog,
            TrackRole::Video,
            &codec,
            clear_keys,
        ) else {
            cancel_unusable_subscription(
                client,
                track_map,
                video_sub.track_alias,
                video_sub.request_id,
                &track_name,
            )
            .await;
            return Ok(VideoSubscribeOutcome::Unusable {
                track_name: track_name.clone(),
            });
        };
        let init_resolution = resolved
            .init
            .as_ref()
            .and_then(|init| init.sample_entry().video_resolution());
        let current = video_info
            .as_ref()
            .expect("video_info is Some while resolving its init");
        let width = if deferred.track.width.is_some() {
            current.width
        } else {
            match init_resolution {
                Some((width, _)) => u32::from(width),
                None => {
                    tracing::warn!(
                        "Not subscribing to the cmaf video track {:?}: the CMAF Header has no video resolution and the catalog does not declare width",
                        track_name
                    );
                    cancel_unusable_subscription(
                        client,
                        track_map,
                        video_sub.track_alias,
                        video_sub.request_id,
                        &track_name,
                    )
                    .await;
                    return Ok(VideoSubscribeOutcome::Unusable {
                        track_name: track_name.clone(),
                    });
                }
            }
        };
        let height = if deferred.track.height.is_some() {
            current.height
        } else {
            match init_resolution {
                Some((_, height)) => u32::from(height),
                None => {
                    tracing::warn!(
                        "Not subscribing to the cmaf video track {:?}: the CMAF Header has no video resolution and the catalog does not declare height",
                        track_name
                    );
                    cancel_unusable_subscription(
                        client,
                        track_map,
                        video_sub.track_alias,
                        video_sub.request_id,
                        &track_name,
                    )
                    .await;
                    return Ok(VideoSubscribeOutcome::Unusable {
                        track_name: track_name.clone(),
                    });
                }
            }
        };
        let v = video_info
            .as_mut()
            .expect("video_info is Some while updating its init");
        v.width = width;
        v.height = height;
        v.init = resolved.init;
        v.protected = resolved.protection.protected;
        v.decryption = resolved.protection.decryption;
        v.deferred_init = None;
        // 0x0D は cmaf では CMAF Header そのものであり、LOC の Video Config フォールバック
        // ではない。cmaf の Object 配送に LOC の Video Config を混ぜない
        None
    } else {
        // LOC の Video Config は Object Property だけでなく Track Property でも通知され得る。
        // Shaka Player と同じく、Object Property が無い場合のフォールバックとして保持する
        // (draft-ietf-moq-msf-02 §12.2 (Initialization Data))。
        video_sub
            .track_properties
            .find_bytes(PROP_VIDEO_CONFIG)
            .map(<[u8]>::to_vec)
    };
    tracing::info!(
        "Subscribed to video track: alias={}, request_id={}",
        video_sub.track_alias,
        video_sub.request_id,
    );
    insert_track_subscription(track_map, video_sub.track_alias, TrackKind::Video);
    *video_alias = Some(video_sub.track_alias);
    *video_request_id = Some(video_sub.request_id);
    active_requests.insert(video_sub.request_id);
    *video_largest_object = video_sub.largest_object;

    // REQUEST_UPDATE で video subscription の subscriber priority を変更するサンプル
    //
    // SUBSCRIBE と同じ認可トークンを REQUEST_UPDATE にも MUST 付与する
    // (draft-ietf-moq-msf-02 §11.5.3)。`SubscribeTarget` の認可トークン指定に従う。
    let mut params = shiguredo_moqt::message_parameter::MessageParameters::new();
    params.push(shiguredo_moqt::message_parameter::MessageParameter {
        param_type: shiguredo_moqt::message_parameter::PARAM_SUBSCRIBER_PRIORITY,
        value: shiguredo_moqt::message_parameter::MessageParameterValue::Uint8(192),
    });
    if let Err(e) = video_target
        .send_request_update(client, video_sub.request_id, params)
        .await
    {
        tracing::warn!("Failed to send REQUEST_UPDATE for video subscription: {e}");
    }

    // 購読より前に publish された Group は購読では届かない。SUBSCRIBE_OK の
    // Largest Object を基準に直近の Group を FETCH で要求し、映像はその範囲の
    // キーフレームから復号を始められるようにする (draft-ietf-moq-transport-23 §3.5.1)。
    // 購読の優先度を変えたあとに発行する (§9.19.7 の SUBSCRIBER PRIORITY を
    // FETCH 応答にも効かせるため)
    if let Some((request_id, request)) =
        fetch_recent_video_groups(client, &video_target, video_sub.largest_object).await
    {
        lock_fetch_targets(fetch_targets).insert(request_id, FetchTarget::Video);
        fetch_requests.insert(request_id, request);
    }

    let v = video_info
        .as_ref()
        .expect("video_info is Some after a successful subscription");
    // ビデオデコーダの初期化確認 (再生を行わない場合はデコードしないため省略する)。
    // 録画中はデコーダが使えなくても録画を続けるため、警告に留める。
    //
    // 鍵が無い保護された track は復号できないため、デコーダのプローブも行わない。
    // カタログの codec をそのまま受け入れる (再生しないことはカタログ解決時に警告済み)
    if playback && v.decodable() {
        match decoder::build_video_decoder(&v.codec) {
            Ok(_probe) => {
                drop(_probe);
                tracing::info!("Video decoder available (codec={})", v.codec);
            }
            Err(e) if recording_requested => {
                tracing::warn!(
                    "Video decoder is unavailable; recording without video playback: {e}"
                );
            }
            Err(e) => return Err(e),
        }
    }
    *video_codec = Some(v.codec.clone());
    Ok(VideoSubscribeOutcome::Subscribed { track_video_config })
}

/// 音声トラックの購読に使う main ループ側の状態
pub(super) struct SubscribeAudioContext<'a> {
    /// 現在の session を駆動するクライアント
    pub(super) client: &'a mut MoqtClient,
    /// catalog から解決した音声トラック情報
    ///
    /// Track Property から CMAF Header を取得する track は、購読の確立後にこの値を更新する。
    pub(super) audio_info: &'a mut Option<AudioTrackInfo>,
    /// 適用済みのカタログ状態 (Track Property から CMAF Header を解決するときに使う)
    pub(super) catalog_state: &'a MsfCatalogReceiver,
    /// 復号に使う ClearKey
    pub(super) clear_keys: &'a [ClearKey],
    /// パイプラインの設定
    pub(super) config: &'a Config,
    /// Track Alias から購読エントリを引く表
    pub(super) track_map: &'a mut HashMap<u64, TrackSubscription>,
    /// 現在受信前提の購読の request id
    pub(super) active_requests: &'a mut HashSet<u64>,
    /// 音声購読の request id
    pub(super) audio_request_id: &'a mut Option<u64>,
    /// 音声購読の track alias
    pub(super) audio_alias: &'a mut Option<u64>,
    /// 音声の購読境界 (SUBSCRIBE_OK の Largest Object)
    pub(super) audio_largest_object: &'a mut Option<Location>,
}

/// 音声トラックを購読し、catalog の channelConfig をサンプルレートとチャンネル数へ解決する
///
/// cmaf の track-property の initRef を指す track は、SUBSCRIBE_OK の Track Property
/// (audio は AUDIO_CONFIG 0x0F) から CMAF Header を取得して保護を判定する。欠落・不正・
/// 保護判定で購読不可になった場合は購読をキャンセルし、
/// [`AudioSubscribeOutcome::Unusable`] を返す。authInfo の認可トークンを解決できない場合も
/// SUBSCRIBE を送らずに `Unusable` を返す。
pub(super) async fn subscribe_audio_track(
    context: SubscribeAudioContext<'_>,
) -> Result<AudioSubscribeOutcome> {
    let SubscribeAudioContext {
        client,
        audio_info,
        catalog_state,
        clear_keys,
        config,
        track_map,
        active_requests,
        audio_request_id,
        audio_alias,
        audio_largest_object,
    } = context;

    let (namespace, track_name, auth_tokens, codec, samplerate, channel_config, deferred_init) = {
        let Some(a) = audio_info.as_ref() else {
            return Err(Error::Other("audio_info is None".to_string()));
        };
        let auth_tokens = match a.auth_tokens.to_subscribe_auth(config.subscribe_tracks) {
            Some(auth_tokens) => auth_tokens,
            None => {
                tracing::warn!(
                    "Not subscribing to the audio track {:?}: no usable authInfo token is available",
                    a.track_name
                );
                return Ok(AudioSubscribeOutcome::Unusable {
                    track_name: a.track_name.clone(),
                });
            }
        };
        (
            a.namespace.clone(),
            a.track_name.clone(),
            auth_tokens,
            a.codec.clone(),
            a.samplerate,
            a.channel_config.clone(),
            a.deferred_init.clone(),
        )
    };
    let audio_target = SubscribeTarget {
        namespace,
        track_name: track_name.as_bytes().to_vec(),
        auth_tokens,
    };
    let audio_sub = audio_target
        .subscribe(
            client,
            // 起動時は前の session が無く、パイプラインが載せるパラメータは無い
            with_rendezvous_timeout(
                audio_subscribe_parameters(None),
                config.rendezvous_timeout_ms,
            ),
        )
        .await?;
    if let Some(deferred) = deferred_init.as_ref() {
        // cmaf の track-property の initRef は、SUBSCRIBE_OK の Track Property (audio は
        // AUDIO_CONFIG 0x0F) が CMAF Header (ftyp + moov) を運ぶ
        // (draft-ietf-moq-cmsf-02 §3.1 (Initialization data))。
        let Some(catalog) = catalog_state.catalog() else {
            tracing::warn!(
                "Not subscribing to the cmaf audio track {:?}: the catalog is not available",
                track_name
            );
            cancel_unusable_subscription(
                client,
                track_map,
                audio_sub.track_alias,
                audio_sub.request_id,
                &track_name,
            )
            .await;
            return Ok(AudioSubscribeOutcome::Unusable {
                track_name: track_name.clone(),
            });
        };
        let property_bytes = audio_sub
            .track_properties
            .find_bytes(deferred.property_type);
        let Some(resolved) = resolve_deferred_cmaf_init(
            deferred,
            property_bytes,
            catalog,
            TrackRole::Audio,
            &codec,
            clear_keys,
        ) else {
            cancel_unusable_subscription(
                client,
                track_map,
                audio_sub.track_alias,
                audio_sub.request_id,
                &track_name,
            )
            .await;
            return Ok(AudioSubscribeOutcome::Unusable {
                track_name: track_name.clone(),
            });
        };
        let a = audio_info
            .as_mut()
            .expect("audio_info is Some while updating its init");
        a.init = resolved.init;
        a.protected = resolved.protection.protected;
        a.decryption = resolved.protection.decryption;
        a.deferred_init = None;
        validate_audio_init_against_catalog(
            &a.codec,
            a.samplerate,
            &a.channel_config,
            a.init.as_deref(),
        );
    }
    tracing::info!(
        "Subscribed to audio track: alias={}, request_id={}",
        audio_sub.track_alias,
        audio_sub.request_id,
    );
    insert_track_subscription(track_map, audio_sub.track_alias, TrackKind::Audio);
    *audio_alias = Some(audio_sub.track_alias);
    *audio_request_id = Some(audio_sub.request_id);
    active_requests.insert(audio_sub.request_id);
    *audio_largest_object = audio_sub.largest_object;

    let channels = match channel_config.as_str() {
        "1" => 1u8,
        "2" => 2u8,
        other => {
            return Err(Error::Other(format!(
                "unsupported audio channel_config: {other}"
            )));
        }
    };
    Ok(AudioSubscribeOutcome::Subscribed {
        params: (samplerate, channels),
    })
}

/// 録音器とデコーダの準備に使う入力
pub(super) struct RecorderSetup<'a> {
    /// パイプラインの設定
    pub(super) config: &'a Config,
    /// 再生するか
    pub(super) playback: bool,
    /// 録画するか
    pub(super) recording_requested: bool,
    /// 映像トラックを購読するか
    pub(super) subscribe_video: bool,
    /// catalog から解決した映像トラック情報
    pub(super) video_info: &'a Option<VideoTrackInfo>,
    /// catalog から解決した音声トラック情報
    pub(super) audio_info: &'a Option<AudioTrackInfo>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    pub(super) audio_params: Option<(u32, u8)>,
    /// 音声の codec (catalog の値)
    pub(super) audio_codec: Option<&'a str>,
}

/// 録音器と共有デコーダを準備した結果
pub(super) struct PreparedResources {
    /// 購読で共有する音声デコーダ
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画先の録画器 (`--mp4` 指定時のみ)
    pub(super) recorder: Option<Recorder>,
    /// 録画器への送り口 (`--mp4` 指定時のみ)
    pub(super) recorder_sender: Option<RecorderSender>,
}

/// 音声デコーダ、MP4 録画のセットアップ、録画器を準備する
///
/// デコーダは録画のセットアップより先に作る。AAC は AudioToolbox の出力がステレオ固定で
/// catalog の channelConfig と食い違うことがあり、再生と録画に渡すチャンネル数を
/// デコーダの出力に合わせるためである。
/// 録画対象のトラック情報を確定してライタースレッドを起動する
pub(super) fn start_media_recorder(
    config: &Config,
    subscribe_video: bool,
    video_info: &Option<VideoTrackInfo>,
    audio_info: &Option<AudioTrackInfo>,
    audio_params: Option<(u32, u8)>,
    audio_codec: Option<&str>,
) -> Result<(Option<Recorder>, Option<RecorderSender>)> {
    // 録画対象のトラック情報を確定してライタースレッドを起動する。stream task が動き出す前に
    // 起動するため、最初のサンプルより先にセットアップが反映される。
    let mut video_setup = if subscribe_video {
        let v = video_info.as_ref().expect("video_info is Some");
        Some(VideoSetup {
            codec: v.codec.clone(),
            fps: v.fps,
            width: v.width,
            height: v.height,
            sample_entry: v.init.as_ref().map(|init| init.sample_entry().clone()),
        })
    } else {
        None
    };
    // locmaf / cmaf の track は CMAF Header の stsd に sample entry を持つため、Opus だけで
    // なく AAC もその entry のまま録画できる。
    let init_audio_entry = audio_info
        .as_ref()
        .and_then(|audio| audio.init.as_ref())
        .map(|init| init.sample_entry().clone());
    // LOC の MP4 録画の音声トラックは Opus と AAC-LC に対応する。bare `mp4a` は AAC-LC を
    // 特定しない (RFC 6381 §3.3) ため、音声の録画対象には入れるが、Audio Config が AAC-LC と
    // 解析できた場合だけ sample entry を作る (録画器が判定する)。それ以外の codec は音声を
    // 録画せず警告する (映像のみの MP4 になる)
    let mut audio_setup = match (audio_params, audio_codec, init_audio_entry) {
        (Some((sample_rate, channels)), Some(codec), Some(sample_entry)) => Some(AudioSetup {
            sample_rate,
            channels,
            codec: codec.to_string(),
            sample_entry: Some(sample_entry),
        }),
        (Some((sample_rate, channels)), Some(codec), None) if is_recordable_audio_codec(codec) => {
            Some(AudioSetup {
                sample_rate,
                channels,
                codec: codec.to_string(),
                sample_entry: None,
            })
        }
        (Some(_), Some(codec), None) if config.mp4.is_some() => {
            tracing::warn!(
                "MP4 recording supports Opus and AAC-LC audio for loc packaging; audio is not recorded (catalog codec: {codec})"
            );
            None
        }
        _ => None,
    };

    // 録画する track に CENC で保護されたものが含まれる場合だけ fragmented MP4 にする。
    // CENC の per-sample 情報は非 fragmented MP4 の `Mp4FileMuxer` では表現できない
    // (ISO/IEC 23001-7:2023 7.2)。保護が 1 つも含まれない場合は従来の非 fragmented の
    // 経路をそのまま使う。
    let video_protected =
        video_setup.is_some() && video_info.as_ref().is_some_and(|video| video.protected);
    let audio_protected =
        audio_setup.is_some() && audio_info.as_ref().is_some_and(|audio| audio.protected);
    // 録画しない場合は形式も録画対象も決めない (警告も出さない)
    let fragmented = config.mp4.is_some() && (video_protected || audio_protected);
    let mut pssh_boxes = Vec::new();
    if fragmented {
        // loc packaging の track は chunk 単位の sample 列と CMAF Header の sample entry を
        // 持たないため、fragmented 経路の録画対象から外す。locmaf と cmaf はどちらも
        // CMAF Header の sample entry と per-sample の暗号化情報を持つため録画できる
        let mut excluded = Vec::new();
        if let Some(video) = video_info.as_ref()
            && video_setup.is_some()
            && video.init.is_none()
        {
            excluded.push(format!("{} (not LOCMAF or cmaf)", video.track_name));
            video_setup = None;
        }
        if let Some(audio) = audio_info.as_ref()
            && audio_setup.is_some()
            && audio.init.is_none()
        {
            excluded.push(format!("{} (not LOCMAF or cmaf)", audio.track_name));
            audio_setup = None;
        }
        if !excluded.is_empty() {
            tracing::warn!(
                "Excluding tracks that cannot be written as fragmented MP4 from the recording: tracks={excluded:?}"
            );
        }
        // 録画する track の CMAF Header の pssh を和集合にする (映像、音声の順)。
        // 同一の box だけを重複から除く。カタログの pssh は Base64 文字列であり init
        // segment の box と同一とは限らないため、init segment を正とする
        let mut append_pssh = |locmaf: &CmafTrack| {
            for pssh_box in locmaf.pssh_boxes() {
                if !pssh_boxes.contains(pssh_box) {
                    pssh_boxes.push(pssh_box.clone());
                }
            }
        };
        if video_setup.is_some()
            && let Some(init) = video_info.as_ref().and_then(|video| video.init.as_ref())
        {
            append_pssh(init);
        }
        if audio_setup.is_some()
            && let Some(init) = audio_info.as_ref().and_then(|audio| audio.init.as_ref())
        {
            append_pssh(init);
        }
    }
    let recorder = match config.mp4.as_deref() {
        Some(path) => Some(Recorder::start(
            path,
            Setup {
                video: video_setup,
                audio: audio_setup,
                fragmented,
                pssh_boxes,
            },
        )?),
        None => None,
    };
    let recorder_sender = recorder.as_ref().map(|recorder| recorder.sender());
    Ok((recorder, recorder_sender))
}

pub(super) fn prepare_recorders_and_decoders(
    inputs: RecorderSetup<'_>,
) -> Result<PreparedResources> {
    let RecorderSetup {
        config,
        playback,
        recording_requested,
        subscribe_video,
        video_info,
        audio_info,
        audio_params,
        audio_codec,
    } = inputs;

    // 音声は 1 object = 1 subgroup stream で届く (LOC draft-ietf-moq-loc-05 §4.1)。
    // stream ごとにデコーダを作り直すと 20 ms ごとにデコーダ状態が失われ、
    // フレーム境界で波形が不連続になってノイズになる。
    // subscription で 1 つのデコーダを共有し、Audio Config の検証済み世代も共有する。
    // 録画中または映像再生中は、音声デコーダが使えなくても録画と映像再生を続けるため
    // 警告に留める。音声だけの購読でデコーダが無い場合は従来どおり起動を失敗させる。
    //
    // デコーダは録画のセットアップより先に作る。AAC は AudioToolbox の出力がステレオ固定で
    // catalog の channelConfig と食い違うことがあり、再生と録画に渡すチャンネル数を
    // デコーダの出力に合わせるためである。
    //
    // CENC で保護された track は、鍵があり復号できる場合だけデコーダを作る。復号できない
    // 保護された track は録画だけを行う。判定はカタログ解決時の
    // [`resolve_cmaf_protection`] が track ごとに 1 回だけ行う。
    let audio_decodable = audio_info.as_ref().is_none_or(AudioTrackInfo::decodable);
    let audio_decoder = if !audio_decodable {
        None
    } else {
        match (playback, audio_params, audio_codec) {
            (true, Some((sample_rate, channels)), Some(codec)) => {
                match AudioDecoder::build(codec, sample_rate, channels) {
                    Ok(decoder) => {
                        tracing::info!(
                            "Audio decoder available (codec={}, sample_rate={}, channels={})",
                            codec,
                            sample_rate,
                            decoder.channels()
                        );
                        // AAC は入力がモノラルでも AudioToolbox がステレオへアップミックスする。
                        // catalog の channelConfig と食い違っても再生と録画は継続する
                        // (Opus の OpusHead 検証と同じ方針)
                        if decoder.channels() != channels {
                            tracing::warn!(
                                "Audio decoder output channels {} do not match catalog channelConfig {} (playback continues)",
                                decoder.channels(),
                                channels,
                            );
                        }
                        Some(decoder)
                    }
                    // 録画中は録画だけを続け、映像を購読している場合は音声なしで映像再生を
                    // 続ける。Shaka Player のページが音声 LOC の開始失敗時に音声を外して
                    // 再試行するのと同じく、音声だけで起動全体を失敗させない。
                    Err(e) if recording_requested || subscribe_video => {
                        tracing::warn!(
                            "Audio decoder is unavailable; continuing without audio playback: {e}"
                        );
                        None
                    }
                    Err(e) => return Err(e),
                }
            }
            // `audio_params` が Some なら catalog の audio track は codec を持つ
            // (extract_audio_info が codec を必須とする) ため、この経路は型上の防御である
            (true, Some(_), None) => {
                tracing::warn!("Audio track has no codec; audio playback is disabled");
                None
            }
            _ => None,
        }
    };

    let (recorder, recorder_sender) = start_media_recorder(
        config,
        subscribe_video,
        video_info,
        audio_info,
        audio_params,
        audio_codec,
    )?;

    // stream task は `Arc<Mutex<...>>` でデコーダを共有する
    let audio_decoder =
        audio_decoder.map(|decoder| std::sync::Arc::new(tokio::sync::Mutex::new(decoder)));
    Ok(PreparedResources {
        audio_decoder,
        recorder,
        recorder_sender,
    })
}

/// チャネル生成に使う、購読の確立後に用意できる値
pub(super) struct ChannelSetupInputs<'a> {
    /// 現在の session を駆動するクライアント
    pub(super) client: &'a MoqtClient,
    /// 受信 stream を Session へ登録するためのハンドル
    pub(super) data_plane: &'a DataPlaneHandle,
    /// 生成するタスクのメトリクスを収集する monitor
    pub(super) task_monitor: &'a tokio_metrics::TaskMonitor,
    /// Track Alias から購読エントリを引く表 (Arc で共有する前のもの)
    pub(super) track_map: HashMap<u64, TrackSubscription>,
    /// デコード済み音声フレームの送り先
    pub(super) audio_tx: &'a AudioFrameSender,
    /// 購読で共有する音声デコーダ
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 音声のサンプルレートとチャンネル数
    pub(super) audio_params: Option<(u32, u8)>,
    /// 音声の codec
    pub(super) audio_codec: Option<String>,
    /// 録画先の録画器
    pub(super) recorder: Option<Recorder>,
    /// 録画器への送り口
    pub(super) recorder_sender: Option<RecorderSender>,
    /// 音声の購読境界
    pub(super) audio_largest_object: Option<Location>,
    /// 映像の購読境界
    pub(super) video_largest_object: Option<Location>,
    /// 購読した映像 track の packaging と CMAF Header の情報 (未購読なら `None`)
    pub(super) video: Option<MediaTrackSetup>,
    /// 購読した音声 track の packaging と CMAF Header の情報 (未購読なら `None`)
    pub(super) audio: Option<MediaTrackSetup>,
    /// SAP Type timeline の受信状態 (stream task と main ループで共有する)
    pub(super) sap_timeline_state: std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
}

/// 受信ループと stream task が使うチャネル・共有状態
pub(super) struct StreamChannels {
    /// session の世代
    pub(super) session_generation: u64,
    /// Audio Config の処理を試みた session の世代
    pub(super) audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 受信側の音声の追いつき
    pub(super) audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定
    pub(super) audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// datagram 受信タスクが使うメディアの共有状態
    pub(super) datagram_media: std::sync::Arc<std::sync::RwLock<DatagramMediaSnapshot>>,
    /// 映像の購読境界と送出順の判定
    pub(super) video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// Track Alias から購読エントリを引く表
    pub(super) track_map: std::sync::Arc<std::sync::RwLock<HashMap<u64, TrackSubscription>>>,
    /// パイプライン開始時刻
    pub(super) start: Instant,
    /// 100 ms 周期の tick
    pub(super) tick_interval: tokio::time::Interval,
    /// 受信した data stream の通し番号
    pub(super) total_streams: u64,
    /// stream task の join 集合
    pub(super) join_set: tokio::task::JoinSet<()>,
    /// data stream の同時処理枠
    pub(super) stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Track Alias 未確立の Subgroup の保留バッファ
    pub(super) pending_subgroups: SharedPendingSubgroupBuffer,
    /// 処理枠が空くのを待つ data stream
    pub(super) pending_streams: std::collections::VecDeque<transport::RecvStream>,
    /// 書式違反によるセッション終了の依頼
    pub(super) termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 書式違反によるセッション終了の依頼の受信
    pub(super) termination_rx: tokio::sync::mpsc::Receiver<SessionError>,
    /// catalog Object を main ループへ渡すチャネル
    pub(super) catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog Object の受信
    pub(super) catalog_rx: tokio::sync::mpsc::Receiver<MsfCatalogObject>,
    /// track ごとに最後に受信した Object の位置
    pub(super) last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// datagram 受信タスクへ session を差し替える通知
    pub(super) datagram_session_tx: tokio::sync::watch::Sender<DatagramSession>,
    /// datagram 受信タスク
    pub(super) datagram_task: tokio::task::JoinHandle<()>,
    /// peer が購読 / session を終了させたか
    pub(super) peer_ended: bool,
    /// GOAWAY を受信したか
    pub(super) goaway_received: bool,
    /// 自側でセッションを閉じたか
    pub(super) session_terminated: bool,
    /// パイプラインを異常終了させるエラー
    pub(super) fatal_error: Option<Error>,
    /// 前回ログを出した音声配送の累計
    pub(super) logged_audio_delivery_counters: AudioDeliveryCounters,
    /// 前回ログを出した映像境界の累計
    pub(super) logged_video_boundary_objects: u64,
    /// session 移行の結果の受信器
    pub(super) migration_rx: Option<tokio::sync::oneshot::Receiver<MigrationResult>>,
    /// session 移行が進行中か
    pub(super) migration_in_progress: bool,
    /// session 移行タスク
    pub(super) migration_task: Option<tokio::task::JoinHandle<()>>,
    /// 移行開始時点の受信位置
    pub(super) migration_boundary_snapshot: Option<LastReceivedLocations>,
    /// 移行の回数を抑える limiter
    pub(super) migration_limiter: MigrationLimiter,
    /// 旧 session を閉じるタスク
    pub(super) old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    pub(super) request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク
    pub(super) request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// side session からの移行結果の送信
    pub(super) request_migration_tx: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// side session からの移行結果の受信
    pub(super) request_migration_rx: tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    /// WebTransport の drain 状態の受信器
    pub(super) wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>>,
    /// 購読で共有する音声デコーダ
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画先の録画器 (`--mp4` 指定時のみ)
    pub(super) recorder: Option<Recorder>,
    /// 録画器への送り口 (`--mp4` 指定時のみ)
    pub(super) recorder_sender: Option<RecorderSender>,
    /// 音声のサンプルレートとチャンネル数
    pub(super) audio_params: Option<(u32, u8)>,
    /// 音声の codec
    pub(super) audio_codec: Option<String>,
    /// 購読した映像 track の packaging と CMAF Header の情報
    pub(super) video: Option<MediaTrackSetup>,
    /// 購読した音声 track の packaging と CMAF Header の情報
    pub(super) audio: Option<MediaTrackSetup>,
    /// SAP Type timeline の受信状態
    pub(super) sap_timeline_state: std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
}

/// 受信ループの実行状態とチャネル
pub(super) struct StreamLoopState {
    /// session の世代
    pub(super) session_generation: u64,
    /// Audio Config の処理を試みた session の世代
    pub(super) audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Track Alias から購読エントリを引く表
    pub(super) track_map: std::sync::Arc<std::sync::RwLock<HashMap<u64, TrackSubscription>>>,
    /// パイプライン開始時刻
    pub(super) start: Instant,
    /// 100 ms 周期の tick
    pub(super) tick_interval: tokio::time::Interval,
    /// 受信した data stream の通し番号
    pub(super) total_streams: u64,
    /// stream task の join 集合
    pub(super) join_set: tokio::task::JoinSet<()>,
    /// data stream の同時処理枠
    pub(super) stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Track Alias 未確立の Subgroup の保留バッファ
    pub(super) pending_subgroups: SharedPendingSubgroupBuffer,
    /// 処理枠が空くのを待つ data stream
    pub(super) pending_streams: std::collections::VecDeque<transport::RecvStream>,
    /// 書式違反によるセッション終了の依頼
    pub(super) termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 書式違反によるセッション終了の依頼の受信
    pub(super) termination_rx: tokio::sync::mpsc::Receiver<SessionError>,
    /// catalog Object を main ループへ渡すチャネル
    pub(super) catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog Object の受信
    pub(super) catalog_rx: tokio::sync::mpsc::Receiver<MsfCatalogObject>,
    /// peer が購読 / session を終了させたか
    pub(super) peer_ended: bool,
    /// GOAWAY を受信したか
    pub(super) goaway_received: bool,
    /// 自側でセッションを閉じたか
    pub(super) session_terminated: bool,
    /// パイプラインを異常終了させるエラー
    pub(super) fatal_error: Option<Error>,
    /// 前回ログを出した音声配送の累計
    pub(super) logged_audio_delivery_counters: AudioDeliveryCounters,
    /// 前回ログを出した映像境界の累計
    pub(super) logged_video_boundary_objects: u64,
}

/// 音声と映像の購読境界・追いつきの状態
pub(super) struct StreamDeliveryState {
    /// 受信側の音声の追いつき
    pub(super) audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定
    pub(super) audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// 映像の購読境界と送出順の判定
    pub(super) video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置
    pub(super) last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
}

/// バックグラウンド移行の実行状態
pub(super) struct StreamMigrationState {
    /// session 移行の結果の受信器
    pub(super) migration_rx: Option<tokio::sync::oneshot::Receiver<MigrationResult>>,
    /// session 移行が進行中か
    pub(super) migration_in_progress: bool,
    /// session 移行タスク
    pub(super) migration_task: Option<tokio::task::JoinHandle<()>>,
    /// 移行開始時点の受信位置
    pub(super) migration_boundary_snapshot: Option<LastReceivedLocations>,
    /// 移行の回数を抑える limiter
    pub(super) migration_limiter: MigrationLimiter,
    /// 旧 session を閉じるタスク
    pub(super) old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    pub(super) request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク
    pub(super) request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// side session からの移行結果の送信
    pub(super) request_migration_tx: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// side session からの移行結果の受信
    pub(super) request_migration_rx: tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    /// WebTransport の drain 状態の受信器
    pub(super) wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>>,
}

/// 受信ループと stream task のチャネル、共有状態、datagram 受信タスクを用意する
///
/// `run` の終了時に datagram 受信タスクを止められるよう、タスクのハンドルも返す。
pub(super) fn prepare_stream_channels(inputs: ChannelSetupInputs<'_>) -> StreamChannels {
    let delivery = prepare_delivery_state(&inputs);
    let loop_state = prepare_loop_state(&inputs.track_map);
    let (datagram_session_tx, datagram_task, datagram_media) =
        spawn_datagram_receiver(&inputs, &delivery, &loop_state);
    let migration = prepare_migration_state(inputs.client);
    let ChannelSetupInputs {
        audio_decoder,
        recorder,
        recorder_sender,
        audio_params,
        audio_codec,
        video,
        audio,
        sap_timeline_state,
        ..
    } = inputs;
    StreamChannels {
        session_generation: loop_state.session_generation,
        audio_config_validated_generation: loop_state.audio_config_validated_generation,
        audio_catch_up: delivery.audio_catch_up,
        audio_delivery_order: delivery.audio_delivery_order,
        datagram_media,
        video_delivery_order: delivery.video_delivery_order,
        track_map: loop_state.track_map,
        start: loop_state.start,
        tick_interval: loop_state.tick_interval,
        total_streams: loop_state.total_streams,
        join_set: loop_state.join_set,
        stream_slots: loop_state.stream_slots,
        pending_subgroups: loop_state.pending_subgroups,
        pending_streams: loop_state.pending_streams,
        termination_tx: loop_state.termination_tx,
        termination_rx: loop_state.termination_rx,
        catalog_tx: loop_state.catalog_tx,
        catalog_rx: loop_state.catalog_rx,
        last_received_locations: delivery.last_received_locations,
        datagram_session_tx,
        datagram_task,
        peer_ended: loop_state.peer_ended,
        goaway_received: loop_state.goaway_received,
        session_terminated: loop_state.session_terminated,
        fatal_error: loop_state.fatal_error,
        logged_audio_delivery_counters: loop_state.logged_audio_delivery_counters,
        logged_video_boundary_objects: loop_state.logged_video_boundary_objects,
        migration_rx: migration.migration_rx,
        migration_in_progress: migration.migration_in_progress,
        migration_task: migration.migration_task,
        migration_boundary_snapshot: migration.migration_boundary_snapshot,
        migration_limiter: migration.migration_limiter,
        old_session_closers: migration.old_session_closers,
        request_migration_sessions: migration.request_migration_sessions,
        request_migration_tasks: migration.request_migration_tasks,
        request_migration_tx: migration.request_migration_tx,
        request_migration_rx: migration.request_migration_rx,
        wt_session_state_rx: migration.wt_session_state_rx,
        audio_decoder,
        recorder,
        recorder_sender,
        audio_params,
        audio_codec,
        video,
        audio,
        sap_timeline_state,
    }
}

/// 音声と映像の購読境界・追いつきの状態を用意する
pub(super) fn prepare_delivery_state(inputs: &ChannelSetupInputs<'_>) -> StreamDeliveryState {
    // 受信側の追いつきの状態。ストリーム経路と datagram 経路で共有する
    let audio_catch_up = Arc::new(std::sync::Mutex::new(AudioReceiveCatchUp::new()));
    // 音声の購読境界と送出順の状態。datagram 経路と subgroup stream 経路で共有する
    let audio_delivery_order = Arc::new(std::sync::Mutex::new(AudioDeliveryOrder::new(
        inputs.audio_largest_object,
    )));
    // 映像の購読境界の状態。live の Subgroup stream と FETCH 応答経路で共有する
    let video_delivery_order = Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(
        inputs.video_largest_object,
    )));
    // track ごとに最後に受信した Object の位置。移行後の再購読の Location Filter に使う。
    // stream task と datagram task、main ループ (catalog) が共有する
    let last_received_locations: Arc<std::sync::Mutex<LastReceivedLocations>> =
        Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
    StreamDeliveryState {
        audio_catch_up,
        audio_delivery_order,
        video_delivery_order,
        last_received_locations,
    }
}

/// データストリーム受信ループの実行状態とチャネルを用意する
pub(super) fn prepare_loop_state(track_map: &HashMap<u64, TrackSubscription>) -> StreamLoopState {
    let session_generation: u64 = 1;
    let audio_config_validated_generation =
        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    // 移行 (GOAWAY) では peer が決める track alias が変わりうるため、書き換え可能にする。
    // 読み出しは短い区間に限り、await をまたいでロックを保持しない
    let track_map: Arc<std::sync::RwLock<HashMap<u64, TrackSubscription>>> =
        Arc::new(std::sync::RwLock::new(track_map.clone()));

    // 7. データストリーム受信ループ
    let start = Instant::now();
    let mut tick_interval = tokio::time::interval(std::time::Duration::from_millis(100));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let total_streams: u64 = 0;
    let join_set = tokio::task::JoinSet::new();
    // 同時に処理する data stream 数を制限する。
    //
    // 制限しないと AV1 / Opus のデコードが CPU を使い切り、同じ runtime で動く
    // QUIC エンドポイントの I/O が飢えて受信パケットが落ちる。落ちたパケットで
    // relay 側の輻輳ウィンドウが最小値まで崩壊し、配送が止まる。
    //
    // 枠が埋まっている間は新しく accept した stream を `pending_streams` に積み、
    // ループの先頭で枠が空いた分だけ流し込む。`select!` の分岐の中で permit を
    // 待ってはならない。分岐の中で待つと、permit が返るまで `client.next_event()`
    // が poll されず、session の ACK 送信とタイマー処理が止まる。QUIC の endpoint は
    // バックグラウンドで駆動しているが、MOQT session の進行は `next_event()` の poll に
    // 依存するため、ここが止まると受信も送信も完全に停止し、relay 側の輻輳ウィンドウが
    // 最小値へ落ちて復帰しない。
    let stream_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_STREAMS));
    // Track Alias 未確立の Subgroup ストリームの保留バッファ。stream task ごとに持つと
    // per-session の上限が per-stream の上限としてしか働かず、未知 alias のストリームが
    // 枠の数だけ同時に届いたときに合計を抑えられないため、session で 1 つ共有する。
    // 各 task は自分の entry の識別子を保持して `take_ready_for` を呼ぶため、他の task の
    // entry を引き取ることはない。
    //
    // `Mutex` を使うのは、バッファが複数の stream task から共有され、どの操作も await を
    // またがない短い同期処理で完結するためである。状態を 1 つのタスクへ所有させてチャネルで
    // 操作を依頼する構成は、チャンク 1 つごとに往復が増えて受信経路が応答待ちになるため採らない。
    let pending_subgroups: SharedPendingSubgroupBuffer =
        std::sync::Arc::new(tokio::sync::Mutex::new(PendingSubgroupBuffer::new(
            DEFAULT_PENDING_SUBGROUP_BUFFER_OPTIONS,
        )));
    // 枠待ちの stream。accept 済みだがまだ処理を開始していない
    let pending_streams: std::collections::VecDeque<transport::RecvStream> =
        std::collections::VecDeque::new();
    // stream task からのセッション終了依頼。close は I/O 層である main ループが行う。
    // 送信側の原本を main ループが保持するため、受信ループが動いている間このチャネルは
    // 閉じない (`select!` の受信分岐は `Some` のみを受ける)。
    let (termination_tx, termination_rx) = tokio::sync::mpsc::channel::<SessionError>(1);
    // catalog の更新は状態を所有する main ループが適用する。stream task は読み出した
    // Object をこのチャネルへ渡す
    let (catalog_tx, catalog_rx) =
        tokio::sync::mpsc::channel::<MsfCatalogObject>(CATALOG_CHANNEL_SIZE);

    // peer が subscription / session を終了させて受信ループを抜けたか。
    // この場合の subscription は Terminated であり、STOP_SENDING は不要である
    let peer_ended = false;
    // GOAWAY を受信したか。GOAWAY は subscription state に影響しないため、peer_ended とは
    // 分けて扱う (購読は Established のままなので cleanup で STOP_SENDING を送れる)
    let goaway_received = false;
    // 自側の判断 (LOC の書式違反など) でセッションを閉じて受信ループを抜けたか。
    // 閉じた session への GOAWAY / 正常 close は状態機械に拒否され、誤解を招く
    // 警告ログになるため送らない
    let session_terminated = false;
    // transport 自体のエラーで受信ループを抜けたか。後始末 (stream task の join と録画の
    // finalize) を終えてから `run` の戻り値として返す
    let fatal_error: Option<Error> = None;
    // 音声配送の累計を最後にログへ出した時点の値。100 ms の tick で増えたときだけ出す
    let logged_audio_delivery_counters = AudioDeliveryCounters::default();
    // 映像の購読境界以下として落とした Object の累計を最後にログへ出した値。同じく tick で
    // 増えたときだけ出す
    let logged_video_boundary_objects: u64 = 0;

    StreamLoopState {
        session_generation,
        audio_config_validated_generation,
        track_map,
        start,
        tick_interval,
        total_streams,
        join_set,
        stream_slots,
        pending_subgroups,
        pending_streams,
        termination_tx,
        termination_rx,
        catalog_tx,
        catalog_rx,
        peer_ended,
        goaway_received,
        session_terminated,
        fatal_error,
        logged_audio_delivery_counters,
        logged_video_boundary_objects,
    }
}

/// datagram 受信タスクを起動し、session を差し替える watch チャネルを返す
///
/// OBJECT_DATAGRAM の type 分岐と wire の書式検証は Session が行う (`recv_datagram`)。
/// Session は payload をアプリへ返さないため、メディアとして使う Object はこのタスクで
/// decode し、subgroup stream と同じ配送経路へ流す。終了依頼のチャネルを必要とするため、
/// チャネルを用意した後で起動する。
pub(super) fn spawn_datagram_receiver(
    inputs: &ChannelSetupInputs<'_>,
    delivery: &StreamDeliveryState,
    loop_state: &StreamLoopState,
) -> (
    tokio::sync::watch::Sender<DatagramSession>,
    tokio::task::JoinHandle<()>,
    std::sync::Arc<std::sync::RwLock<DatagramMediaSnapshot>>,
) {
    // 移行 (GOAWAY) で session を差し替えたら、新しい handle / data_plane と alias 表を
    // このチャネルでまとめて渡す。alias は peer が SUBSCRIBE_OK で決めるため session ごとに
    // 変わりうる。handle と表を別々に更新すると、旧 session の datagram を新しい表で解釈する
    // 窓ができるため、1 つの値にして同時に切り替える。
    // タスクを起動し直さないのは、デコーダと配送経路の状態をそのまま引き継ぐためである
    let datagram_track_map = Arc::new(
        loop_state
            .track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone(),
    );
    // 最後の値は session 移行のたびに進む epoch である。datagram 受信タスクは、届いた
    // Object をどの session のものとして Audio Config の検証状態に反映するかをこの値で決める。
    let (datagram_session_tx, datagram_session_rx) = tokio::sync::watch::channel(DatagramSession {
        handle: inputs.client.handle(),
        data_plane: inputs.data_plane.clone(),
        track_map: Arc::clone(&datagram_track_map),
        generation: loop_state.session_generation,
    });
    let datagram_media = std::sync::Arc::new(std::sync::RwLock::new(DatagramMediaSnapshot {
        audio_decoder: inputs.audio_decoder.clone(),
        recorder: inputs.recorder_sender.clone(),
        audio_codec: inputs.audio_codec.clone(),
        audio_params: inputs.audio_params,
        video: inputs.video.clone(),
        audio: inputs.audio.clone(),
        generation: 0,
    }));
    // datagram の受信は専用タスクへ分け、音声 Object の配送状態は stream task と同じものを
    // 共有する。session 移行のたびに handle / data_plane / alias 表と世代を watch チャネルで
    // まとめて渡し、タスクは起動し直さない (デコーダと配送経路の状態を引き継ぐため)。
    let datagram_task = tokio::spawn(
        inputs.task_monitor.clone().instrument(run_datagram_task(
            DatagramTaskContext {
                audio_decoder: inputs.audio_decoder.clone(),
                media: std::sync::Arc::clone(&datagram_media),
                media_generation: 0,
                audio_config_validated_generation: Arc::clone(
                    &loop_state.audio_config_validated_generation,
                ),
                audio_codec: inputs.audio_codec.clone(),
                recorder: inputs.recorder_sender.clone(),
                termination_tx: loop_state.termination_tx.clone(),
                audio_tx: inputs.audio_tx.clone(),
                audio_catch_up: Arc::clone(&delivery.audio_catch_up),
                audio_delivery_order: Arc::clone(&delivery.audio_delivery_order),
                last_received_locations: Arc::clone(&delivery.last_received_locations),
                audio_params: inputs.audio_params,
                video_packaging: inputs.video.as_ref().map(|setup| setup.packaging),
                audio_packaging: inputs.audio.as_ref().map(|setup| setup.packaging),
                audio_object_mode: inputs
                    .audio
                    .as_ref()
                    .is_some_and(MediaTrackSetup::is_audio_object_mode),
                cmaf_audio: inputs
                    .audio
                    .as_ref()
                    .filter(|setup| setup.is_cmaf())
                    .and_then(|setup| setup.init())
                    .map(|track| CmafObjectReceiver::new(Arc::clone(track))),
                audio_unsupported: inputs
                    .audio
                    .as_ref()
                    .and_then(|setup| setup.unsupported.clone()),
                cmaf_audio_prft: inputs
                    .audio
                    .as_ref()
                    .and_then(|setup| setup.prft().cloned()),
                cmaf_audio_decryption: inputs
                    .audio
                    .as_ref()
                    .and_then(|setup| setup.decryption.clone()),
            },
            datagram_session_rx,
        )),
    );
    (datagram_session_tx, datagram_task, datagram_media)
}

/// バックグラウンド移行の状態を用意する
///
/// 移行の結果は oneshot で main ループへ返す。移行のたびに作るため、受信器は `Option` で
/// 保持し、`migration_in_progress` が真の間だけ受信分岐を有効にする。
pub(super) fn prepare_migration_state(client: &MoqtClient) -> StreamMigrationState {
    // 進行中の移行タスク。run の終了時に打ち切る
    let migration_task: Option<tokio::task::JoinHandle<()>> = None;
    // 進行中の移行で再購読の Location Filter に渡したスナップショット。
    // VideoBoundaryCandidates の snapshot として選択関数へ渡し、選ばれた候補と実効境界は
    // 切替時にログへ出す (session 移行では再読み値が選ばれるため境界の決定には影響しない。
    // select_video_subscription_boundary を参照)
    let migration_boundary_snapshot: Option<LastReceivedLocations> = None;
    // 短期間に連続する移行を制限する (移行先がまた GOAWAY を返す構成への防御)
    let migration_limiter = MigrationLimiter::new(MIGRATION_LIMIT_WINDOW, MIGRATION_LIMIT_MAX);
    // 移行後に旧 session を終了するタスク。run の終了時に打ち切る
    let old_session_closers: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // request 単位の移行 (別 URL の request stream GOAWAY) の状態
    //
    // 当該 request だけを専用タスクが確立した side session で受信し、移行の結果と side
    // session のイベントは共有の mpsc で main ループへ返す。side session は接続先 URL
    // ごとに 1 本であり、同じ URL を指す複数の request の移行を 1 本の session に
    // 相乗りさせる。別の URL の side session は同時に何本あってもよい。
    let request_migration_sessions: HashMap<String, SideSessionSlot> = HashMap::new();
    // 進行中の side session のタスク。run の終了時と、session 全体の移行に成功した
    // ときにすべて打ち切る
    let request_migration_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    // 全 side session のイベントを 1 本に集約する。受信器は main ループが 1 つだけ持つ。
    // session 全体の移行に成功したときは、abort 済みの side session が送信済みのイベントを
    // 捨てるため、チャネルを作り直す (sender は main ループだけが持つ)
    let (request_migration_tx, request_migration_rx) =
        tokio::sync::mpsc::channel::<RequestMigrationEvent>(REQUEST_MIGRATION_EVENT_CHANNEL_SIZE);
    // WebTransport の drain (WT_DRAIN_SESSION / HTTP/3 GOAWAY) を観測する。
    // QUIC 直接接続と QMux では drain の通知が無いため `None` になる
    let wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>> =
        client.wt_session_state();
    StreamMigrationState {
        migration_rx: None,
        migration_in_progress: false,
        migration_task,
        migration_boundary_snapshot,
        migration_limiter,
        old_session_closers,
        request_migration_sessions,
        request_migration_tasks,
        request_migration_tx,
        request_migration_rx,
        wt_session_state_rx,
    }
}
/// 映像・音声の購読で更新する状態
pub(super) struct MediaSubscriptionState {
    /// Track Alias から購読エントリを引く表
    pub(super) track_map: HashMap<u64, TrackSubscription>,
    /// 自側が発行した FETCH の配送先
    pub(super) fetch_targets: SharedFetchTargets,
    /// 再発行に使うメディア FETCH の要求内容
    pub(super) fetch_requests: HashMap<u64, FetchRequestTarget>,
    /// 映像の codec (catalog の値)
    pub(super) video_codec: Option<String>,
    /// 映像購読の request id
    pub(super) video_request_id: Option<u64>,
    /// 音声購読の request id
    pub(super) audio_request_id: Option<u64>,
    /// 映像購読の track alias
    pub(super) video_alias: Option<u64>,
    /// 音声購読の track alias
    pub(super) audio_alias: Option<u64>,
    /// SAP Type timeline 購読の request id
    pub(super) sap_timeline_request_id: Option<u64>,
    /// SAP Type timeline 購読の track alias
    pub(super) sap_timeline_alias: Option<u64>,
    /// SAP Type timeline の受信状態 (stream task と main ループで共有する)
    pub(super) sap_timeline_state: std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
    /// 音声の購読境界 (SUBSCRIBE_OK の Largest Object)
    pub(super) audio_largest_object: Option<Location>,
    /// 映像の購読境界 (SUBSCRIBE_OK の Largest Object)
    pub(super) video_largest_object: Option<Location>,
    /// 映像の復号順の判定 (購読で 1 つ共有する)
    pub(super) video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    pub(super) group_switch: std::sync::Arc<SharedGroupSwitchGate>,
    /// object モードの並べ替えと復号器の共有状態 (購読で 1 つ共有する)
    pub(super) object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    pub(super) audio_params: Option<(u32, u8)>,
    /// 音声の codec (catalog の値)
    pub(super) audio_codec: Option<String>,
    /// 購読した映像 track の packaging と CMAF Header の情報
    pub(super) video: Option<MediaTrackSetup>,
    /// 購読した音声 track の packaging と CMAF Header の情報
    pub(super) audio: Option<MediaTrackSetup>,
    /// SUBSCRIBE へフォールバックした映像 track の LOC Video Config
    pub(super) fallback_video_track_config: Option<Vec<u8>>,
}

/// SUBSCRIBE_TRACKS の結果を管理する状態
pub(super) struct TrackSubscriptionState {
    /// SUBSCRIBE_TRACKS で購読する track の一覧
    pub(super) subscribed_tracks: Vec<(TrackNamespace, Vec<u8>)>,
    /// SUBSCRIBE_TRACKS の request id
    pub(super) tracks_request_id: Option<u64>,
    /// PUBLISH 起点の購読の Request ID ごとの状態
    pub(super) publish_subscriptions: HashMap<u64, PublishSubscription>,
    /// 旧 PUBLISH の drain 完了を待っている新しい PUBLISH (役割ごと)
    pub(super) handoff_pending: HashMap<TrackKind, PendingPublishHandoff>,
    /// 移行後に新しい PUBLISH を handoff で待つ役割
    pub(super) handoff_roles: HashSet<TrackKind>,
    /// 再生に使う PUBLISH 購読の対象
    pub(super) publish_targets: Vec<PublishPlaybackTarget>,
    /// SUBSCRIBE へフォールバックした役割
    pub(super) fallback_tracks: HashSet<TrackKind>,
    /// SUBSCRIBE_TRACKS の PUBLISH 待ちの間に受け取った未処理の client イベント
    pub(super) pending_client_events: std::collections::VecDeque<ClientEvent>,
}

/// 移行と再発行に使う catalog 購読の状態
pub(super) struct CatalogSubscriptionState {
    /// 再購読 / 再発行の計画
    pub(super) resubscribe_plan: ResubscribePlan,
    /// catalog 購読の request id
    pub(super) catalog_request_id: Option<u64>,
    /// catalog 購読の track alias
    pub(super) catalog_alias: Option<u64>,
    /// catalog の圧縮方式
    pub(super) catalog_compression: Option<MsfCompression>,
}

/// トラックを購読し、録画器・デコーダ・チャネルを用意して受信ループの状態を組み立てる
///
/// カタログが示す映像 / 音声トラックを購読し、MP4 録画とデコーダを準備する。その後、
/// stream task と datagram 受信タスクが使うチャネルと共有状態を作り、[`PipelineState`] を返す。
pub(super) async fn prepare_runtime(
    mut session: CatalogSession,
    inputs: RuntimeSetup<'_>,
) -> Result<PipelineState> {
    let recording_requested = inputs.config.mp4.is_some();
    let mut media = prepare_media_state(&session);
    let mut subscriptions;
    if inputs.config.subscribe_tracks {
        // SUBSCRIBE_TRACKS で video / audio の PUBLISH を受けるモードでは、media の
        // SUBSCRIBE を送らない。catalog と SAP Type timeline は従来どおり SUBSCRIBE で
        // 取得し、選択した video / audio の PUBLISH を待ってから再生を準備する。
        subscriptions = prepare_track_subscriptions(&mut session, inputs.config).await;
        let startup_aborted = complete_subscribe_tracks_media(
            &mut session,
            &mut media,
            &mut subscriptions,
            inputs.config,
            inputs.playback,
            recording_requested,
        )
        .await?;
        // SAP Type timeline は最終的に確定した映像 track から選び、PUBLISH 待ちの
        // フォールバックで映像候補が変わった場合の古い購読を残さない
        if !startup_aborted {
            subscribe_sap_timeline_only(&mut session, &mut media, inputs.config).await;
        }
    } else {
        subscribe_media_tracks(
            &mut session,
            inputs.config,
            inputs.playback,
            recording_requested,
            &mut media,
        )
        .await?;
        subscriptions = prepare_track_subscriptions(&mut session, inputs.config).await;
    }
    let mut catalog = prepare_catalog_subscription(&session, inputs.config);
    if inputs.config.subscribe_tracks {
        // SUBSCRIBE_TRACKS で受ける video / audio は、移行先でも SUBSCRIBE_TRACKS を
        // 再送して新しい PUBLISH を handoff で引き継ぐ。SUBSCRIBE で張り直すと PUBLISH と
        // 二重の購読になるため、再購読の計画からは SUBSCRIBE へフォールバックした役割だけを
        // 残す。
        if !subscriptions.fallback_tracks.contains(&TrackKind::Video) {
            catalog.resubscribe_plan.video = None;
        }
        if !subscriptions.fallback_tracks.contains(&TrackKind::Audio) {
            catalog.resubscribe_plan.audio = None;
        }
    }
    let resources = prepare_recorders_and_decoders(RecorderSetup {
        config: inputs.config,
        playback: inputs.playback,
        recording_requested,
        subscribe_video: session.subscribe_video,
        video_info: &session.video_info,
        audio_info: &session.audio_info,
        audio_params: media.audio_params,
        audio_codec: media.audio_codec.as_deref(),
    })?;
    let channels = prepare_stream_channels(ChannelSetupInputs {
        client: &session.client,
        data_plane: &session.data_plane,
        task_monitor: inputs.task_monitor,
        // `track_map` と `audio_codec` は stream へ渡した後も `PipelineState` の組み立てで
        // 使うため、ここでは複製を渡す (どちらも起動時に 1 回だけの複製である)
        track_map: media.track_map.clone(),
        audio_tx: &inputs.audio_tx,
        audio_decoder: resources.audio_decoder,
        audio_params: media.audio_params,
        audio_codec: media.audio_codec.clone(),
        recorder: resources.recorder,
        recorder_sender: resources.recorder_sender,
        audio_largest_object: media.audio_largest_object,
        video_largest_object: media.video_largest_object,
        video: media.video.clone(),
        audio: media.audio.clone(),
        sap_timeline_state: std::sync::Arc::clone(&media.sap_timeline_state),
    });
    Ok(build_pipeline_state(
        session,
        inputs,
        media,
        subscriptions,
        catalog,
        channels,
    ))
}

/// 映像・音声の購読で更新する状態を初期化する
pub(super) fn prepare_media_state(session: &CatalogSession) -> MediaSubscriptionState {
    let mut track_map: HashMap<u64, TrackSubscription> = HashMap::new();
    // カタログの購読は TrackKind::Catalog として登録し、届いた Object は main ループが適用する
    insert_track_subscription(
        &mut track_map,
        session.catalog_sub.track_alias,
        TrackKind::Catalog,
    );
    // 自側が発行した FETCH (映像と catalog の fill) の対応表 (Request ID → 配送先)。
    // 応答 Object は通常の再生経路へ流すが、どの track の応答かは FETCH 応答 stream の
    // FETCH_HEADER が運ぶ Request ID でしか分からないため、ここで記録する。
    // catalog 購読の Request ID も登録する。FILL_PARAMETERS 付き SUBSCRIBE には publisher が
    // fill fetch stream を返し (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))、その
    // FETCH_HEADER は起因 SUBSCRIBE の Request ID を運ぶ。移行後に catalog を張り直したとき
    // の fill をカタログとして適用するため、種別をここで対応づける。
    // 移行 (GOAWAY) では、張り直した購読に対して発行した FETCH の対応表へ差し替える
    // (Request ID は session ごとに払い出される)
    //
    // request 単位移行の side session は、再発行のたびに新しい Request ID をこの表へ足す。
    // stream task がヘッダを読んだ時点の内容で配送先を決められるよう、`Arc<Mutex<...>>`
    // で共有する (ロックは await をまたがない)。
    let fetch_targets: SharedFetchTargets =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    lock_fetch_targets(&fetch_targets).insert(session.catalog_sub.request_id, FetchTarget::Catalog);
    // 自側が発行したメディア FETCH の再発行に必要な指定 (Request ID → 要求内容)。
    // request stream の GOAWAY で同じ namespace / track name / range の FETCH を
    // 発行し直せるようにする
    let fetch_requests: HashMap<u64, FetchRequestTarget> = HashMap::new();
    let video_codec: Option<String> = None;
    let video_request_id: Option<u64> = None;
    let audio_request_id: Option<u64> = None;
    // peer が SUBSCRIBE_OK で決める track alias は移行で変わりうるため、現在の値を保持する
    let video_alias: Option<u64> = None;
    let audio_alias: Option<u64> = None;
    let sap_timeline_request_id: Option<u64> = None;
    let sap_timeline_alias: Option<u64> = None;
    // SAP Type timeline の受信状態。timeline Object は複数の Subgroup stream で並行に
    // 届くため、stream task 間で 1 つの状態を共有する
    let sap_timeline_state = std::sync::Arc::new(std::sync::Mutex::new(SapTimelineState::new()));
    // 音声の購読境界 (SUBSCRIBE_OK の Largest Object)。境界以下は購読より前に publish された
    // 音声であり、Audio Config の検証だけを行い、送出も録画も復号もしない
    let audio_largest_object: Option<Location> = None;
    // 映像の購読境界 (SUBSCRIBE_OK の Largest Object)。境界以下は購読より前に publish された
    // 映像であり、復号はするが表示しない
    let video_largest_object: Option<Location> = None;
    // 映像 Object を復号してよいかの判定状態は購読で 1 つ持つ。Group ごとに別の Subgroup
    // ストリームで届くため (draft-ietf-moq-transport-23 §2.2 (Subgroups))、stream ごとに
    // 判定を持つと「前の Group の Object が次の Group のキーフレームより後に届く」場合を
    // 判定できない。映像のトラックを切り替えて decoder を作り直す経路を足すときは、
    // この状態を reset してから次のキーフレームで復号を始め直すこと。
    let video_decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
    // Group の切り替えで次の Group の映像 Object を保留する gate は購読で 1 つ持つ。
    // stream task 間で共有し、session 移行の直前に世代を進めて状態を捨てる
    let group_switch = std::sync::Arc::new(SharedGroupSwitchGate::new());
    // Audio Config の解釈 (codec 判定) と音声デコーダの生成に使う catalog の audio codec
    let audio_codec = session.audio_info.as_ref().map(|a| a.codec.clone());
    // 購読する track の packaging と CMAF Header の情報を、stream task、FETCH 応答、
    // datagram 受信タスク、side session へ配る。対応外 (0 でない composition time offset
    // など) になったことを track ごとに 1 つだけ共有するため、ここで組み立てる
    let video = session
        .video_info
        .as_ref()
        .filter(|_| session.subscribe_video)
        .map(|video| {
            MediaTrackSetup::new(
                video.packaging,
                video.init.clone(),
                video.decryption.clone(),
            )
        });
    let audio = session
        .audio_info
        .as_ref()
        .filter(|_| session.subscribe_audio)
        .map(|audio| {
            MediaTrackSetup::new(
                audio.packaging,
                audio.init.clone(),
                audio.decryption.clone(),
            )
        });
    // object モードの並べ替えと復号器は、Track Property から初期化データを解決した
    // 購読の確立後に組み立てる。ここでは購読前の仮の状態だけを置く
    let object_mode_video = std::sync::Arc::new(ObjectModeVideo::new(
        StreamMapping::Group,
        false,
        None,
        None,
    ));
    MediaSubscriptionState {
        track_map,
        fetch_targets,
        fetch_requests,
        video_codec,
        video_request_id,
        audio_request_id,
        video_alias,
        audio_alias,
        sap_timeline_request_id,
        sap_timeline_alias,
        sap_timeline_state,
        audio_largest_object,
        video_largest_object,
        video_decode_order,
        group_switch,
        object_mode_video,
        audio_params: None,
        audio_codec,
        video,
        audio,
        fallback_video_track_config: None,
    }
}

/// 購読した映像 track の状態から object モードの並べ替えと復号器を組み立てる
///
/// object モードと Group モードの切替、および cmaf の初期化データを購読後に解決した
/// 結果を反映するため、購読の確立後に呼ぶ。
pub(super) fn build_object_mode_video(
    playback: bool,
    video_info: Option<&VideoTrackInfo>,
    setup: Option<&MediaTrackSetup>,
) -> std::sync::Arc<ObjectModeVideo> {
    let mapping = video_info.map_or(StreamMapping::Group, |video| video.stream_mapping);
    let codec = video_info.map(|video| video.codec.as_str());
    let cmaf = setup.filter(|setup| setup.is_cmaf()).and_then(|setup| {
        Some(ObjectModeCmaf {
            track: setup.init.clone()?,
            unsupported: setup.unsupported.clone()?,
            prft: setup.prft.clone()?,
            decryption: setup.decryption.clone(),
        })
    });
    std::sync::Arc::new(ObjectModeVideo::new(mapping, playback, codec, cmaf))
}

/// 購読の確定後に、映像 / 音声の track 状態と object モードの状態を組み立て直す
///
/// Track Property から CMAF Header を解決した結果と、候補のフォールバックで変わった
/// `video_info` / `audio_info` を `MediaSubscriptionState` へ反映する。
fn rebuild_media_track_setups(
    session: &CatalogSession,
    media: &mut MediaSubscriptionState,
    playback: bool,
    track_video_config: Option<Vec<u8>>,
) {
    media.video = session
        .video_info
        .as_ref()
        .filter(|_| session.subscribe_video)
        .map(|video| {
            let mut setup = MediaTrackSetup::new(
                video.packaging,
                video.init.clone(),
                video.decryption.clone(),
            );
            setup.track_video_config = track_video_config;
            setup
        });
    media.audio = session
        .audio_info
        .as_ref()
        .filter(|_| session.subscribe_audio)
        .map(|audio| {
            MediaTrackSetup::new(
                audio.packaging,
                audio.init.clone(),
                audio.decryption.clone(),
            )
            .with_audio_object_mode(
                audio.packaging == MsfPackaging::Cmaf
                    && audio.stream_mapping == StreamMapping::Object,
            )
        });
    media.video_codec = session
        .video_info
        .as_ref()
        .filter(|_| session.subscribe_video)
        .map(|video| video.codec.clone());
    media.audio_codec = session
        .audio_info
        .as_ref()
        .filter(|_| session.subscribe_audio)
        .map(|audio| audio.codec.clone());
    media.object_mode_video = build_object_mode_video(
        playback,
        session
            .video_info
            .as_ref()
            .filter(|_| session.subscribe_video),
        media.video.as_ref(),
    );
}

/// 使えなかった映像 track を除いて次の映像候補を選ぶ
fn next_video_candidate(
    session: &CatalogSession,
    config: &Config,
    excluded: &HashSet<String>,
) -> Option<(VideoTrackInfo, Option<SubscribedTrackLatency>)> {
    let catalog = session.catalog_state.catalog()?;
    let (info, latency) = select_video_info_excluding(
        catalog,
        &session.catalog_namespace_for_migration,
        &config.clear_keys,
        excluded,
    );
    info.map(|info| (info, latency))
}

/// 使えなかった音声 track を除いて次の音声候補を選ぶ
fn next_audio_candidate(
    session: &CatalogSession,
    config: &Config,
    excluded: &HashSet<String>,
) -> Option<(AudioTrackInfo, Option<SubscribedTrackLatency>)> {
    let catalog = session.catalog_state.catalog()?;
    let (info, latency) = select_audio_info_excluding(
        catalog,
        &session.catalog_namespace_for_migration,
        &config.clear_keys,
        excluded,
    );
    info.map(|info| (info, latency))
}

/// SAP Type timeline の購読に使う状態
struct SubscribeSapTimelineContext<'a> {
    /// 現在の session を駆動するクライアント
    client: &'a mut MoqtClient,
    /// 購読する SAP Type timeline track の情報
    info: &'a SapTimelineInfo,
    /// パイプラインの設定
    config: &'a Config,
    /// Track Alias から購読エントリを引く表
    track_map: &'a mut HashMap<u64, TrackSubscription>,
    /// 現在受信前提の購読の request id
    active_requests: &'a mut HashSet<u64>,
    /// SAP Type timeline 購読の request id
    request_id: &'a mut Option<u64>,
    /// SAP Type timeline 購読の track alias
    alias: &'a mut Option<u64>,
    /// SAP Type timeline の受信状態
    state: &'a std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
}

/// SAP Type timeline track を購読し、Track Property から圧縮方式を解決する
///
/// SAP Type timeline は映像の補助情報であり、購読できなくても映像 / 音声の再生は止めない。
/// 購読に失敗した場合や `MSF_COMPRESSION` が不正な場合は警告を出して `false` を返し、
/// 呼び出し側は SAP timeline なしで処理を続ける。`MSF_EVENT_TIMELINE_HEADER` は
/// この example では使わないため読まない (draft-ietf-moq-cmsf-02 §3.8.1)。
async fn subscribe_sap_timeline_track(context: SubscribeSapTimelineContext<'_>) -> bool {
    let SubscribeSapTimelineContext {
        client,
        info,
        config,
        track_map,
        active_requests,
        request_id,
        alias,
        state,
    } = context;
    let auth_tokens = match info.auth_tokens.to_subscribe_auth(config.subscribe_tracks) {
        Some(auth_tokens) => auth_tokens,
        None => {
            tracing::warn!(
                "Not subscribing to the SAP type timeline track {:?}: no usable authInfo token is available",
                info.track_name
            );
            return false;
        }
    };
    let sap_target = SubscribeTarget {
        namespace: info.namespace.clone(),
        track_name: info.track_name.as_bytes().to_vec(),
        auth_tokens,
    };
    let sub = match sap_target
        .subscribe(
            client,
            with_rendezvous_timeout(
                audio_subscribe_parameters(None),
                config.rendezvous_timeout_ms,
            ),
        )
        .await
    {
        Ok(sub) => sub,
        Err(e) => {
            tracing::warn!(
                "Failed to subscribe to the SAP type timeline track {:?}; continuing without it: {e}",
                info.track_name
            );
            return false;
        }
    };
    // Event Timeline の payload は Track Property の MSF_COMPRESSION で圧縮されている
    // (draft-ietf-moq-msf-02 §8.4)。未サポートの値なら購読をキャンセルする。
    let compression = match catalog_track_compression(&sub.track_properties) {
        Ok(compression) => compression,
        Err(e) => {
            tracing::warn!(
                "Not subscribing to the SAP type timeline track {:?}: its MSF_COMPRESSION track property is invalid: {e}",
                info.track_name
            );
            insert_track_subscription(track_map, sub.track_alias, TrackKind::Discard);
            if let Err(e) = client.stop_sending(sub.request_id).await {
                tracing::warn!(
                    "Failed to cancel the SAP type timeline subscription: track={:?}, request_id={}, {e}",
                    info.track_name,
                    sub.request_id
                );
            }
            return false;
        }
    };
    *request_id = Some(sub.request_id);
    *alias = Some(sub.track_alias);
    insert_track_subscription(track_map, sub.track_alias, TrackKind::SapTimeline);
    active_requests.insert(sub.request_id);
    state
        .lock()
        .expect("SAP timeline state lock must not be poisoned")
        .set_compression(compression);
    tracing::info!(
        "Subscribed to the SAP type timeline track: namespace={}, name={}, alias={}, request_id={}, compression={compression:?}",
        serialize_namespace(&info.namespace),
        info.track_name,
        sub.track_alias,
        sub.request_id,
    );
    true
}

/// 映像と音声、および対応する SAP Type timeline のトラックを購読する
///
/// Track Property から CMAF Header を取得する cmaf の track は、購読の確立後に初期化
/// データと保護を解決する。解決できなかった場合はその track の購読をキャンセルし、同じ
/// カタログの次の候補へ進む。
pub(super) async fn subscribe_media_tracks(
    session: &mut CatalogSession,
    config: &Config,
    playback: bool,
    recording_requested: bool,
    media: &mut MediaSubscriptionState,
) -> Result<()> {
    let mut track_video_config: Option<Vec<u8>> = None;
    let mut audio_params: Option<(u32, u8)> = None;
    let mut selection_changed = false;
    if session.subscribe_video {
        let mut excluded: HashSet<String> = HashSet::new();
        loop {
            let outcome = subscribe_video_track(SubscribeVideoContext {
                client: &mut session.client,
                video_info: &mut session.video_info,
                catalog_state: &session.catalog_state,
                clear_keys: &config.clear_keys,
                config,
                track_map: &mut media.track_map,
                active_requests: &mut session.active_requests,
                fetch_targets: &media.fetch_targets,
                fetch_requests: &mut media.fetch_requests,
                video_request_id: &mut media.video_request_id,
                video_alias: &mut media.video_alias,
                video_largest_object: &mut media.video_largest_object,
                video_codec: &mut media.video_codec,
                playback,
                recording_requested,
            })
            .await?;
            match outcome {
                VideoSubscribeOutcome::Subscribed {
                    track_video_config: bytes,
                } => {
                    track_video_config = bytes;
                    break;
                }
                VideoSubscribeOutcome::Unusable { track_name } => {
                    excluded.insert(track_name);
                    if let Some((info, latency)) = next_video_candidate(session, config, &excluded)
                    {
                        session.video_info = Some(info);
                        session.video_latency = latency;
                        selection_changed = true;
                        continue;
                    }
                    session.video_info = None;
                    session.subscribe_video = false;
                    session.video_latency = None;
                    selection_changed = true;
                    break;
                }
            }
        }
    }
    if session.subscribe_audio {
        let mut excluded: HashSet<String> = HashSet::new();
        loop {
            let outcome = subscribe_audio_track(SubscribeAudioContext {
                client: &mut session.client,
                audio_info: &mut session.audio_info,
                catalog_state: &session.catalog_state,
                clear_keys: &config.clear_keys,
                config,
                track_map: &mut media.track_map,
                active_requests: &mut session.active_requests,
                audio_request_id: &mut media.audio_request_id,
                audio_alias: &mut media.audio_alias,
                audio_largest_object: &mut media.audio_largest_object,
            })
            .await?;
            match outcome {
                AudioSubscribeOutcome::Subscribed { params } => {
                    audio_params = Some(params);
                    break;
                }
                AudioSubscribeOutcome::Unusable { track_name } => {
                    excluded.insert(track_name);
                    if let Some((info, latency)) = next_audio_candidate(session, config, &excluded)
                    {
                        session.audio_info = Some(info);
                        session.audio_latency = latency;
                        selection_changed = true;
                        continue;
                    }
                    session.audio_info = None;
                    session.subscribe_audio = false;
                    session.audio_latency = None;
                    selection_changed = true;
                    break;
                }
            }
        }
    }
    // SAP Type timeline は、初期選択から映像 track が別候補へ切り替わった場合に備えて
    // 最終的に確定した映像 track から選び直す。映像を購読していない場合は購読しない。
    let sap_timeline = if session.subscribe_video {
        session.catalog_state.catalog().and_then(|catalog| {
            select_sap_timeline_for_video(
                catalog,
                session.video_info.as_ref(),
                &session.catalog_namespace_for_migration,
            )
        })
    } else {
        None
    };
    session.sap_timeline = sap_timeline;
    if let Some(info) = session.sap_timeline.clone() {
        let subscribed = subscribe_sap_timeline_track(SubscribeSapTimelineContext {
            client: &mut session.client,
            info: &info,
            config,
            track_map: &mut media.track_map,
            active_requests: &mut session.active_requests,
            request_id: &mut media.sap_timeline_request_id,
            alias: &mut media.sap_timeline_alias,
            state: &media.sap_timeline_state,
        })
        .await;
        if !subscribed {
            // 購読できなかった SAP timeline を移行計画に残さない
            session.sap_timeline = None;
        }
    }
    if !session.subscribe_video && !session.subscribe_audio {
        return Err(Error::Other(
            "no usable tracks found in catalog (no supported codec or no usable authInfo token)"
                .to_string(),
        ));
    }
    if selection_changed {
        apply_catalog_target_latency(
            &session.catalog_state,
            &session.target_latency_ms,
            session.video_latency,
            session.audio_latency,
            session.subscribe_video,
            session.subscribe_audio,
        );
        session
            .video_subscribed
            .store(session.subscribe_video, Ordering::Relaxed);
        if !session.subscribe_video && session.subscribe_audio {
            tracing::info!(
                "Subscribing to the audio track only after the video track was not selected (unsupported codec, initialization failure, or unusable authInfo); the audio playout uses the audio-only arrival delay floor"
            );
        }
    }
    media.audio_params = audio_params;
    rebuild_media_track_setups(session, media, playback, track_video_config);
    Ok(())
}

/// SUBSCRIBE_TRACKS を送り、重複判定に使う一覧と request id を返す
///
/// `--subscribe-tracks` が無効なときは catalog / 映像 / 音声の購読を確立したあとに送る。
/// 有効なときは catalog と SAP Type timeline だけを SUBSCRIBE で確立し、video / audio は
/// SUBSCRIBE_TRACKS の PUBLISH で受けるため、重複判定の一覧に video / audio を入れない。
/// 送信または応答に失敗した場合は、呼び出し側が選択した video / audio を SUBSCRIBE へ
/// フォールバックする。
///
/// 既に SUBSCRIBE している Full Track Name を PUBLISH でも購読すると同じ Object を
/// 2 系統で受け取るため、重複判定に使う一覧をここで作る。
pub(super) async fn prepare_track_subscriptions(
    session: &mut CatalogSession,
    config: &Config,
) -> TrackSubscriptionState {
    let mut subscribed_tracks: Vec<(TrackNamespace, Vec<u8>)> = vec![(
        session.subscribe_tracks_namespace.clone(),
        MSF_CATALOG_TRACK_NAME.to_vec(),
    )];
    // SUBSCRIBE_TRACKS で media を受けるモードでは video / audio の SUBSCRIBE を送らない
    // ため、重複判定の対象にも入れない。catalog と SAP Type timeline は従来どおり
    // SUBSCRIBE で受けるため、重複判定に残す。
    let media_subscribed = !config.subscribe_tracks;
    if media_subscribed
        && session.subscribe_video
        && let Some(info) = &session.video_info
    {
        subscribed_tracks.push((info.namespace.clone(), info.track_name.as_bytes().to_vec()));
    }
    if media_subscribed
        && session.subscribe_audio
        && let Some(info) = &session.audio_info
    {
        subscribed_tracks.push((info.namespace.clone(), info.track_name.as_bytes().to_vec()));
    }
    if session.subscribe_video
        && let Some(info) = &session.sap_timeline
    {
        subscribed_tracks.push((info.namespace.clone(), info.track_name.as_bytes().to_vec()));
    }
    let mut tracks_request_id: Option<u64> = None;
    if config.subscribe_tracks {
        match session
            .client
            .subscribe_tracks(
                session.subscribe_tracks_namespace.clone(),
                MessageParameters::new(),
            )
            .await
        {
            Ok(request_id) => {
                tracks_request_id = Some(request_id);
                tracing::info!(
                    "Sent SUBSCRIBE_TRACKS: request_id={request_id}, namespace={}",
                    serialize_namespace(&session.subscribe_tracks_namespace),
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to send SUBSCRIBE_TRACKS; continuing without the namespace subscription: {e}"
                );
            }
        }
    }
    // 再生に使う PUBLISH 購読の対象を catalog の選択から作る。catalog の track は
    // SUBSCRIBE で受けるため対象に含めない。SAP Type timeline も SUBSCRIBE のままとする。
    let mut publish_targets = Vec::new();
    if config.subscribe_tracks {
        if session.subscribe_video
            && let Some(info) = &session.video_info
        {
            publish_targets.push(PublishPlaybackTarget {
                namespace: info.namespace.clone(),
                track_name: info.track_name.as_bytes().to_vec(),
                kind: TrackKind::Video,
            });
        }
        if session.subscribe_audio
            && let Some(info) = &session.audio_info
        {
            publish_targets.push(PublishPlaybackTarget {
                namespace: info.namespace.clone(),
                track_name: info.track_name.as_bytes().to_vec(),
                kind: TrackKind::Audio,
            });
        }
    }
    TrackSubscriptionState {
        subscribed_tracks,
        tracks_request_id,
        publish_subscriptions: HashMap::new(),
        handoff_pending: HashMap::new(),
        handoff_roles: HashSet::new(),
        publish_targets,
        fallback_tracks: HashSet::new(),
        pending_client_events: std::collections::VecDeque::new(),
    }
}

/// SAP Type timeline track だけを購読する
///
/// SUBSCRIBE_TRACKS で video / audio の PUBLISH を受けるモードでも、SAP Type timeline は
/// 従来どおり SUBSCRIBE で取得する。購読できなくても映像 / 音声の再生は止めない。
async fn subscribe_sap_timeline_only(
    session: &mut CatalogSession,
    media: &mut MediaSubscriptionState,
    config: &Config,
) {
    let sap_timeline = if session.subscribe_video {
        session.catalog_state.catalog().and_then(|catalog| {
            select_sap_timeline_for_video(
                catalog,
                session.video_info.as_ref(),
                &session.catalog_namespace_for_migration,
            )
        })
    } else {
        None
    };
    session.sap_timeline = sap_timeline;
    if let Some(info) = session.sap_timeline.clone() {
        let subscribed = subscribe_sap_timeline_track(SubscribeSapTimelineContext {
            client: &mut session.client,
            info: &info,
            config,
            track_map: &mut media.track_map,
            active_requests: &mut session.active_requests,
            request_id: &mut media.sap_timeline_request_id,
            alias: &mut media.sap_timeline_alias,
            state: &media.sap_timeline_state,
        })
        .await;
        if !subscribed {
            session.sap_timeline = None;
        }
    }
}

/// SUBSCRIBE_TRACKS の PUBLISH を待ち、選択した video / audio を再生できる状態にする
///
/// catalog から選択した video / audio は SUBSCRIBE せず、SUBSCRIBE_TRACKS の結果として
/// 届く PUBLISH で受ける。PUBLISH の Track Properties から初期化データを解決し、
/// 復号器・録画器を準備する。PUBLISH が届かない場合はその Track を SUBSCRIBE へ
/// フォールバックする。
pub(super) async fn complete_subscribe_tracks_media(
    session: &mut CatalogSession,
    media: &mut MediaSubscriptionState,
    subscriptions: &mut TrackSubscriptionState,
    config: &Config,
    playback: bool,
    recording_requested: bool,
) -> Result<bool> {
    let mut pending: HashSet<TrackKind> = subscriptions
        .publish_targets
        .iter()
        .map(|target| target.kind)
        .collect();
    let mut video_properties: Option<TrackProperties> = None;
    let mut audio_properties: Option<TrackProperties> = None;

    // 選択した Track の namespace が SUBSCRIBE_TRACKS の prefix の外にある場合は、
    // PUBLISH が届かないため先に SUBSCRIBE へフォールバックする。
    let prefix = session.subscribe_tracks_namespace.fields().to_vec();
    let outside: Vec<TrackKind> = subscriptions
        .publish_targets
        .iter()
        .filter(|target| !target.namespace.fields().starts_with(&prefix))
        .map(|target| target.kind)
        .collect();
    for kind in outside {
        fallback_publish_track(
            session,
            media,
            subscriptions,
            config,
            kind,
            playback,
            recording_requested,
        )
        .await?;
        pending.remove(&kind);
    }

    // SUBSCRIBE_TRACKS の送信または応答が失敗した場合は、選択した全 Track を
    // 従来の SUBSCRIBE 再生へフォールバックする。
    if subscriptions.tracks_request_id.is_none() {
        let remaining: Vec<TrackKind> = pending.iter().copied().collect();
        for kind in remaining {
            fallback_publish_track(
                session,
                media,
                subscriptions,
                config,
                kind,
                playback,
                recording_requested,
            )
            .await?;
            pending.remove(&kind);
        }
        if !session.subscribe_video && !session.subscribe_audio {
            return Err(Error::Other(
                "no usable tracks found in catalog (no supported codec)".to_string(),
            ));
        }
        let track_video_config = media.fallback_video_track_config.take();
        rebuild_media_track_setups(session, media, playback, track_video_config);
        media.audio_params = audio_params_for_session(session)?;
        return Ok(false);
    }

    let timeout_ms = session
        .client
        .control_message_timeout_ms()
        .unwrap_or(30_000);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut startup_aborted = false;
    while !pending.is_empty() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let event = match tokio::time::timeout(remaining, session.client.next_event()).await {
            Ok(Ok(Some(event))) => event,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => break,
        };
        match event {
            ClientEvent::RequestUpdate(update) => {
                // 起動待ちの間も REQUEST_UPDATE には必ず応答する MUST
                // (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE))
                // 同期待機中にクライアントが応答済みの更新には応答を重ねない。
                if !update.is_acknowledged()
                    && let Err(e) = session.client.send_request_ok(update.request_id).await
                {
                    tracing::warn!(
                        "Failed to send REQUEST_OK for request {} at startup: {e}",
                        update.request_id
                    );
                }
            }
            event @ ClientEvent::Session(SessionEvent::GoawayReceived {
                on_request_stream: Some(_),
                ..
            }) => {
                // request 単位の GOAWAY は main ループで該当 request を処理する。
                // 起動待ちは継続し、残りの PUBLISH 到着を待つ
                subscriptions.pending_client_events.push_back(event);
            }
            event @ ClientEvent::Session(
                SessionEvent::GoawayReceived {
                    on_request_stream: None,
                    ..
                }
                | SessionEvent::CloseSession(_)
                | SessionEvent::PeerClosed(_),
            ) => {
                // 終了・移行のイベントは起動待ちで消費せず main ループへ渡す
                subscriptions.pending_client_events.push_back(event);
                startup_aborted = true;
                break;
            }
            ClientEvent::Request(request) => {
                if let ControlMessage::Publish(publish) = &request.message {
                    if let Some((kind, properties, largest_object)) =
                        accept_publish_at_startup(session, media, subscriptions, &request, publish)
                            .await?
                    {
                        match kind {
                            TrackKind::Video => {
                                video_properties = Some(properties);
                                media.video_largest_object = largest_object;
                            }
                            TrackKind::Audio => {
                                audio_properties = Some(properties);
                                media.audio_largest_object = largest_object;
                            }
                            _ => {}
                        }
                        pending.remove(&kind);
                    }
                } else {
                    subscriptions
                        .pending_client_events
                        .push_back(ClientEvent::Request(request));
                }
            }
            ClientEvent::Session(SessionEvent::PublishSkippedReceived {
                track_namespace,
                track_name,
                ..
            }) => {
                tracing::info!(
                    "Received PUBLISH_SKIPPED at startup: namespace={}, track={}",
                    serialize_namespace(&track_namespace),
                    serialize_track_name(&track_name),
                );
                let kind = subscriptions
                    .publish_targets
                    .iter()
                    .find(|target| {
                        target.namespace == track_namespace
                            && target.track_name.as_slice() == track_name.as_slice()
                    })
                    .map(|target| target.kind);
                if let Some(kind) = kind
                    && pending.remove(&kind)
                {
                    tracing::warn!(
                        "PUBLISH_SKIPPED for a selected track; falling back to SUBSCRIBE: \
                         kind={kind:?}, namespace={}, track={}",
                        serialize_namespace(&track_namespace),
                        serialize_track_name(&track_name),
                    );
                    fallback_publish_track(
                        session,
                        media,
                        subscriptions,
                        config,
                        kind,
                        playback,
                        recording_requested,
                    )
                    .await?;
                }
            }
            ClientEvent::Session(SessionEvent::RequestErrorReceived { request_id, .. })
                if Some(request_id) == subscriptions.tracks_request_id =>
            {
                subscriptions.tracks_request_id = None;
                let remaining: Vec<TrackKind> = pending.iter().copied().collect();
                for kind in remaining {
                    fallback_publish_track(
                        session,
                        media,
                        subscriptions,
                        config,
                        kind,
                        playback,
                        recording_requested,
                    )
                    .await?;
                    pending.remove(&kind);
                }
            }
            event => subscriptions.pending_client_events.push_back(event),
        }
    }

    if startup_aborted {
        // session の終了・移行は main ループへ委ねる。旧 session でフォールバック
        // SUBSCRIBE を発行すると peer GOAWAY のため失敗するので、残りの Track は
        // 移行先の再購読に任せる
        pending.clear();
        // cmaf の track-property initRef は PUBLISH / SUBSCRIBE_OK の Track Properties が
        // 無いと解決できない。移行後の再購読では初期化できないため、未解決の cmaf track は
        // この起動では使わない (初期化なしで stream を受けて panic するのを避ける)
        if video_properties.is_none()
            && session
                .video_info
                .as_ref()
                .is_some_and(|video| video.deferred_init.is_some())
        {
            tracing::warn!(
                "Disabling the cmaf video track because its initialization data was not resolved before the session ended"
            );
            session.subscribe_video = false;
        }
        if audio_properties.is_none()
            && session
                .audio_info
                .as_ref()
                .is_some_and(|audio| audio.deferred_init.is_some())
        {
            tracing::warn!(
                "Disabling the cmaf audio track because its initialization data was not resolved before the session ended"
            );
            session.subscribe_audio = false;
        }
        if !session.subscribe_video {
            session.video_latency = None;
        }
        if !session.subscribe_audio {
            session.audio_latency = None;
        }
        apply_catalog_target_latency(
            &session.catalog_state,
            &session.target_latency_ms,
            session.video_latency,
            session.audio_latency,
            session.subscribe_video,
            session.subscribe_audio,
        );
        session.video_subscribed.store(
            session.subscribe_video,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    // 期限までに PUBLISH が届かなかった Track は SUBSCRIBE へフォールバックする。
    let remaining: Vec<TrackKind> = pending.iter().copied().collect();
    for kind in remaining {
        fallback_publish_track(
            session,
            media,
            subscriptions,
            config,
            kind,
            playback,
            recording_requested,
        )
        .await?;
    }

    // PUBLISH の Track Properties から cmaf の初期化データを解決する。解決できない
    // Track は SUBSCRIBE へフォールバックする。
    let mut track_video_config = None;
    if let Some(properties) = video_properties
        && session.subscribe_video
    {
        let Some(video_info) = session.video_info.as_mut() else {
            return Err(Error::Other("video_info is None".to_string()));
        };
        match initialize_video_from_publish(
            video_info,
            &properties,
            session.catalog_state.catalog(),
            &config.clear_keys,
        ) {
            Ok(config) => track_video_config = config,
            Err(e) => {
                tracing::warn!(
                    "Failed to initialize the video track from PUBLISH; falling back to SUBSCRIBE: {e}"
                );
                discard_publish_for_kind(media, subscriptions, TrackKind::Video);
                if startup_aborted {
                    session.subscribe_video = false;
                } else {
                    fallback_publish_track(
                        session,
                        media,
                        subscriptions,
                        config,
                        TrackKind::Video,
                        playback,
                        recording_requested,
                    )
                    .await?;
                }
            }
        }
    }
    if let Some(properties) = audio_properties
        && session.subscribe_audio
    {
        let Some(audio_info) = session.audio_info.as_mut() else {
            return Err(Error::Other("audio_info is None".to_string()));
        };
        if let Err(e) = initialize_audio_from_publish(
            audio_info,
            &properties,
            session.catalog_state.catalog(),
            &config.clear_keys,
        ) {
            tracing::warn!(
                "Failed to initialize the audio track from PUBLISH; falling back to SUBSCRIBE: {e}"
            );
            discard_publish_for_kind(media, subscriptions, TrackKind::Audio);
            if startup_aborted {
                session.subscribe_audio = false;
            } else {
                fallback_publish_track(
                    session,
                    media,
                    subscriptions,
                    config,
                    TrackKind::Audio,
                    playback,
                    recording_requested,
                )
                .await?;
            }
        }
    }
    let track_video_config =
        track_video_config.or_else(|| media.fallback_video_track_config.take());
    if startup_aborted {
        if !session.subscribe_video {
            session.video_latency = None;
        }
        if !session.subscribe_audio {
            session.audio_latency = None;
        }
        apply_catalog_target_latency(
            &session.catalog_state,
            &session.target_latency_ms,
            session.video_latency,
            session.audio_latency,
            session.subscribe_video,
            session.subscribe_audio,
        );
        session.video_subscribed.store(
            session.subscribe_video,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    if !session.subscribe_video && !session.subscribe_audio {
        return Err(Error::Other(
            "no usable tracks found in catalog (no supported codec)".to_string(),
        ));
    }
    rebuild_media_track_setups(session, media, playback, track_video_config);
    media.audio_params = audio_params_for_session(session)?;
    Ok(startup_aborted)
}

/// PUBLISH 由来の購読を再生に使わないよう読み捨てへ変える
fn discard_publish_for_kind(
    media: &mut MediaSubscriptionState,
    subscriptions: &mut TrackSubscriptionState,
    kind: TrackKind,
) {
    for subscription in subscriptions.publish_subscriptions.values_mut() {
        if subscription.kind == kind {
            subscription.kind = TrackKind::Discard;
            if let Some(entry) = media.track_map.get_mut(&subscription.alias) {
                entry.kind = TrackKind::Discard;
            }
        }
    }
}

/// 起動時の PUBLISH を受理し、選択した video / audio なら Track Properties を返す
async fn accept_publish_at_startup(
    session: &mut CatalogSession,
    media: &mut MediaSubscriptionState,
    subscriptions: &mut TrackSubscriptionState,
    request: &tokio_moq::moqt_client::IncomingRequest,
    publish: &Publish,
) -> Result<Option<(TrackKind, TrackProperties, Option<Location>)>> {
    if !accepts_subscribe_tracks_publish(publish, subscriptions.tracks_request_id) {
        tracing::warn!(
            "Rejecting a PUBLISH without a matching SUBSCRIBE_TRACKS_ID at startup: request_id={}",
            request.request_id,
        );
        session
            .client
            .send_request_error(
                request.request_id,
                shiguredo_moqt::error::REQUEST_UNINTERESTED,
                "SUBSCRIBE_TRACKS_ID does not match",
            )
            .await?;
        return Ok(None);
    }
    let alias = publish.track_alias;
    let namespace = publish.track_namespace.clone();
    let track_name = publish.track_name.clone();
    let duplicate = is_already_subscribed_publish(publish, &subscriptions.subscribed_tracks);
    let kind = if duplicate {
        TrackKind::Discard
    } else if let Some(target) = subscriptions.publish_targets.iter().find(|target| {
        target.namespace == namespace && target.track_name.as_slice() == track_name.as_slice()
    }) {
        if subscriptions.fallback_tracks.contains(&target.kind)
            || subscriptions
                .publish_subscriptions
                .values()
                .any(|subscription| subscription.kind == target.kind)
        {
            TrackKind::Discard
        } else {
            target.kind
        }
    } else {
        TrackKind::Discard
    };
    if media.track_map.contains_key(&alias) {
        tracing::warn!(
            "Rejecting a PUBLISH that reuses an existing track alias: \
             request_id={}, namespace={}, track={}, alias={alias}",
            request.request_id,
            serialize_namespace(&namespace),
            serialize_track_name(&track_name),
        );
        session
            .client
            .send_request_error(
                request.request_id,
                shiguredo_moqt::error::REQUEST_UNINTERESTED,
                "track alias is already used by another subscription",
            )
            .await?;
        return Ok(None);
    }
    let id = insert_track_subscription(&mut media.track_map, alias, kind);
    subscriptions.publish_subscriptions.insert(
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
    if let Err(e) = session.client.send_request_ok(request.request_id).await {
        media.track_map.remove(&alias);
        subscriptions
            .publish_subscriptions
            .remove(&request.request_id);
        tracing::warn!(
            "Failed to accept PUBLISH for SUBSCRIBE_TRACKS: request_id={}, {e}",
            request.request_id,
        );
        return Ok(None);
    }
    if let Some(subscription) = subscriptions
        .publish_subscriptions
        .get_mut(&request.request_id)
    {
        subscription.state = PublishSubscriptionState::Established;
    }
    tracing::info!(
        "Accepted PUBLISH for SUBSCRIBE_TRACKS: request_id={}, namespace={}, track={}, \
         alias={alias}, duplicate={duplicate}, kind={kind:?}",
        request.request_id,
        serialize_namespace(&namespace),
        serialize_track_name(&track_name),
    );
    if matches!(kind, TrackKind::Video | TrackKind::Audio) {
        let largest_object = publish
            .parameters
            .largest_object()
            .map(|(group_id, object_id)| Location {
                group_id,
                object_id,
            });
        Ok(Some((
            kind,
            publish.track_properties.clone(),
            largest_object,
        )))
    } else {
        Ok(None)
    }
}

/// 選択した Track を SUBSCRIBE へフォールバックする
async fn fallback_publish_track(
    session: &mut CatalogSession,
    media: &mut MediaSubscriptionState,
    subscriptions: &mut TrackSubscriptionState,
    config: &Config,
    kind: TrackKind,
    playback: bool,
    recording_requested: bool,
) -> Result<()> {
    subscriptions.fallback_tracks.insert(kind);
    let mut selection_changed = false;
    match kind {
        TrackKind::Video => {
            let mut excluded: HashSet<String> = HashSet::new();
            loop {
                let outcome = subscribe_video_track(SubscribeVideoContext {
                    client: &mut session.client,
                    video_info: &mut session.video_info,
                    catalog_state: &session.catalog_state,
                    clear_keys: &config.clear_keys,
                    config,
                    track_map: &mut media.track_map,
                    active_requests: &mut session.active_requests,
                    fetch_targets: &media.fetch_targets,
                    fetch_requests: &mut media.fetch_requests,
                    video_request_id: &mut media.video_request_id,
                    video_alias: &mut media.video_alias,
                    video_largest_object: &mut media.video_largest_object,
                    video_codec: &mut media.video_codec,
                    playback,
                    recording_requested,
                })
                .await?;
                match outcome {
                    VideoSubscribeOutcome::Subscribed { track_video_config } => {
                        media.fallback_video_track_config = track_video_config;
                        if let Some(info) = &session.video_info {
                            subscriptions.subscribed_tracks.push((
                                info.namespace.clone(),
                                info.track_name.as_bytes().to_vec(),
                            ));
                        }
                        break;
                    }
                    VideoSubscribeOutcome::Unusable { track_name } => {
                        excluded.insert(track_name);
                        if let Some((info, latency)) =
                            next_video_candidate(session, config, &excluded)
                        {
                            session.video_info = Some(info);
                            session.video_latency = latency;
                            selection_changed = true;
                            continue;
                        }
                        session.video_info = None;
                        session.subscribe_video = false;
                        session.video_latency = None;
                        session
                            .video_subscribed
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                        selection_changed = true;
                        tracing::warn!(
                            "No usable video track after SUBSCRIBE fallback; continuing without video"
                        );
                        break;
                    }
                }
            }
        }
        TrackKind::Audio => {
            let mut excluded: HashSet<String> = HashSet::new();
            loop {
                let outcome = subscribe_audio_track(SubscribeAudioContext {
                    client: &mut session.client,
                    audio_info: &mut session.audio_info,
                    catalog_state: &session.catalog_state,
                    clear_keys: &config.clear_keys,
                    config,
                    track_map: &mut media.track_map,
                    active_requests: &mut session.active_requests,
                    audio_request_id: &mut media.audio_request_id,
                    audio_alias: &mut media.audio_alias,
                    audio_largest_object: &mut media.audio_largest_object,
                })
                .await?;
                match outcome {
                    AudioSubscribeOutcome::Subscribed { .. } => {
                        if let Some(info) = &session.audio_info {
                            subscriptions.subscribed_tracks.push((
                                info.namespace.clone(),
                                info.track_name.as_bytes().to_vec(),
                            ));
                        }
                        break;
                    }
                    AudioSubscribeOutcome::Unusable { track_name } => {
                        excluded.insert(track_name);
                        if let Some((info, latency)) =
                            next_audio_candidate(session, config, &excluded)
                        {
                            session.audio_info = Some(info);
                            session.audio_latency = latency;
                            selection_changed = true;
                            continue;
                        }
                        session.audio_info = None;
                        session.subscribe_audio = false;
                        session.audio_latency = None;
                        selection_changed = true;
                        tracing::warn!(
                            "No usable audio track after SUBSCRIBE fallback; continuing without audio"
                        );
                        break;
                    }
                }
            }
        }
        _ => {}
    }
    if selection_changed {
        apply_catalog_target_latency(
            &session.catalog_state,
            &session.target_latency_ms,
            session.video_latency,
            session.audio_latency,
            session.subscribe_video,
            session.subscribe_audio,
        );
        session.video_subscribed.store(
            session.subscribe_video,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    Ok(())
}

/// PUBLISH の Track Properties から映像トラックの初期化データを解決する
pub(super) fn initialize_video_from_publish(
    video_info: &mut VideoTrackInfo,
    properties: &TrackProperties,
    catalog: Option<&MsfCatalog>,
    clear_keys: &[ClearKey],
) -> Result<Option<Vec<u8>>> {
    // handoff 後の再初期化では `deferred_init` は既に `None` になっているため、
    // 最初の解決に使った予定を `reinit_deferred_init` から読み直す
    let Some(deferred) = video_info
        .deferred_init
        .clone()
        .or_else(|| video_info.reinit_deferred_init.clone())
    else {
        return Ok(properties.find_bytes(PROP_VIDEO_CONFIG).map(<[u8]>::to_vec));
    };
    let Some(catalog) = catalog else {
        return Err(Error::Other(
            "catalog is not available for cmaf video initialization".to_string(),
        ));
    };
    let property_bytes = properties.find_bytes(deferred.property_type);
    let Some(resolved) = resolve_deferred_cmaf_init(
        &deferred,
        property_bytes,
        catalog,
        TrackRole::Video,
        &video_info.codec,
        clear_keys,
    ) else {
        return Err(Error::Other(
            "failed to resolve cmaf video initialization data from PUBLISH".to_string(),
        ));
    };
    let init_resolution = resolved
        .init
        .as_ref()
        .and_then(|init| init.sample_entry().video_resolution());
    let width = if deferred.track.width.is_some() {
        video_info.width
    } else {
        match init_resolution {
            Some((width, _)) => u32::from(width),
            None => {
                return Err(Error::Other(
                    "the CMAF Header has no video resolution and the catalog does not declare width"
                        .to_string(),
                ));
            }
        }
    };
    let height = if deferred.track.height.is_some() {
        video_info.height
    } else {
        match init_resolution {
            Some((_, height)) => u32::from(height),
            None => {
                return Err(Error::Other(
                    "the CMAF Header has no video resolution and the catalog does not declare height"
                        .to_string(),
                ));
            }
        }
    };
    video_info.width = width;
    video_info.height = height;
    video_info.init = resolved.init;
    video_info.protected = resolved.protection.protected;
    video_info.decryption = resolved.protection.decryption;
    video_info.deferred_init = None;
    Ok(None)
}

/// PUBLISH の Track Properties から音声トラックの初期化データを解決する
pub(super) fn initialize_audio_from_publish(
    audio_info: &mut AudioTrackInfo,
    properties: &TrackProperties,
    catalog: Option<&MsfCatalog>,
    clear_keys: &[ClearKey],
) -> Result<()> {
    // handoff 後の再初期化では `deferred_init` は既に `None` になっているため、
    // 最初の解決に使った予定を `reinit_deferred_init` から読み直す
    let Some(deferred) = audio_info
        .deferred_init
        .clone()
        .or_else(|| audio_info.reinit_deferred_init.clone())
    else {
        return Ok(());
    };
    let Some(catalog) = catalog else {
        return Err(Error::Other(
            "catalog is not available for cmaf audio initialization".to_string(),
        ));
    };
    let property_bytes = properties.find_bytes(deferred.property_type);
    let Some(resolved) = resolve_deferred_cmaf_init(
        &deferred,
        property_bytes,
        catalog,
        TrackRole::Audio,
        &audio_info.codec,
        clear_keys,
    ) else {
        return Err(Error::Other(
            "failed to resolve cmaf audio initialization data from PUBLISH".to_string(),
        ));
    };
    audio_info.init = resolved.init;
    audio_info.protected = resolved.protection.protected;
    audio_info.decryption = resolved.protection.decryption;
    audio_info.deferred_init = None;
    validate_audio_init_against_catalog(
        &audio_info.codec,
        audio_info.samplerate,
        &audio_info.channel_config,
        audio_info.init.as_deref(),
    );
    Ok(())
}

/// catalog の選択から音声のサンプルレートとチャンネル数を求める
fn audio_params_for_session(session: &CatalogSession) -> Result<Option<(u32, u8)>> {
    if !session.subscribe_audio {
        return Ok(None);
    }
    let Some(info) = session.audio_info.as_ref() else {
        return Ok(None);
    };
    let channels = match info.channel_config.as_str() {
        "1" => 1u8,
        "2" => 2u8,
        other => {
            return Err(Error::Other(format!(
                "unsupported audio channel_config: {other}"
            )));
        }
    };
    Ok(Some((info.samplerate, channels)))
}

/// 移行と再発行に使う catalog 購読の状態を組み立てる
///
/// 移行 (GOAWAY) で購読を張り直すための指定と、現在の session の Request ID / alias を
/// まとめる。
pub(super) fn prepare_catalog_subscription(
    session: &CatalogSession,
    config: &Config,
) -> CatalogSubscriptionState {
    // catalog は移行時に読み直さない。購読済みの指定をそのまま使えば、移行先の session で
    // 届く Object から同じ `MsfCatalogReceiver` が再び更新される。catalog が PUBLISH_DONE で
    // 恒久終了した場合は catalog_namespace を `None` にして張り直さない
    // (`permanently_ended_tracks` は本時点では空のため初期は購読を継続する)
    // 通常の per-track 経路では `authInfo` が利用不可の track は購読前に除外されるため、
    // ここで `to_subscribe_auth` が `None` を返すのは不変条件違反だが、その track は
    // 移行計画から外す。`--subscribe-tracks` モードは常に `UrlTokens` を返す。
    let resubscribe_plan = ResubscribePlan {
        catalog_namespace: Some(session.catalog_namespace_for_migration.clone()),
        // `subscribe_video` / `subscribe_audio` は catalog から得た track がある場合だけ真に
        // なるため、ここで `Option` の条件と購読の有無が一致する
        video: session
            .video_info
            .as_ref()
            .filter(|_| session.subscribe_video)
            .and_then(|info| {
                info.auth_tokens
                    .to_subscribe_auth(config.subscribe_tracks)
                    .map(|auth_tokens| SubscribeTarget {
                        namespace: info.namespace.clone(),
                        track_name: info.track_name.as_bytes().to_vec(),
                        auth_tokens,
                    })
            }),
        audio: session
            .audio_info
            .as_ref()
            .filter(|_| session.subscribe_audio)
            .and_then(|info| {
                info.auth_tokens
                    .to_subscribe_auth(config.subscribe_tracks)
                    .map(|auth_tokens| SubscribeTarget {
                        namespace: info.namespace.clone(),
                        track_name: info.track_name.as_bytes().to_vec(),
                        auth_tokens,
                    })
            }),
        sap_timeline: session.sap_timeline.as_ref().and_then(|info| {
            info.auth_tokens
                .to_subscribe_auth(config.subscribe_tracks)
                .map(|auth_tokens| SubscribeTarget {
                    namespace: info.namespace.clone(),
                    track_name: info.track_name.as_bytes().to_vec(),
                    auth_tokens,
                })
        }),
        rendezvous_timeout_ms: config.rendezvous_timeout_ms,
    };
    // 現在の catalog 購読の request id と alias。恒久終了後に session 移行で張り直さない
    // 場合は旧 session の値が新 session の request id (0 から採番) と衝突するため、
    // `None` にして照合対象から外す (media の `video_request_id` / `audio_request_id` と
    // 同じ `Option` の契約にする)
    let catalog_request_id: Option<u64> = Some(session.catalog_sub.request_id);
    let catalog_alias: Option<u64> = Some(session.catalog_sub.track_alias);
    // catalog track の MSF_COMPRESSION。SUBSCRIBE_OK の Track Property から解決する。
    // catalog の data stream はこの値で gzip かどうかを決める。
    let catalog_compression = session.initial_catalog_compression;
    CatalogSubscriptionState {
        resubscribe_plan,
        catalog_request_id,
        catalog_alias,
        catalog_compression,
    }
}

/// セットアップで集めた値を 1 つの [`PipelineState`] にまとめる
pub(super) fn build_pipeline_state(
    session: CatalogSession,
    inputs: RuntimeSetup<'_>,
    media: MediaSubscriptionState,
    subscriptions: TrackSubscriptionState,
    catalog: CatalogSubscriptionState,
    channels: StreamChannels,
) -> PipelineState {
    let stream_media = std::sync::Arc::new(std::sync::RwLock::new(StreamMediaSnapshot {
        video: channels.video.clone(),
        audio: channels.audio.clone(),
        video_codec: media.video_codec.clone(),
        audio_codec: channels.audio_codec.clone(),
        audio_params: channels.audio_params,
        audio_decoder: channels.audio_decoder.clone(),
        recorder: channels.recorder_sender.clone(),
        object_mode_video: std::sync::Arc::clone(&media.object_mode_video),
    }));
    // 起動時に受理した PUBLISH の Track Properties を、移行後の handoff で変更を
    // 判定できるよう役割ごとに保持する
    let mut applied_publish_properties = HashMap::new();
    for subscription in subscriptions.publish_subscriptions.values() {
        if matches!(subscription.kind, TrackKind::Video | TrackKind::Audio) {
            applied_publish_properties
                .insert(subscription.kind, subscription.track_properties.clone());
        }
    }
    PipelineState {
        url: inputs.config.url.clone(),
        transport: inputs.config.transport,
        cert: inputs.config.cert.clone(),
        insecure: inputs.config.insecure,
        multipath: inputs.config.multipath.clone(),
        subscribe_tracks: inputs.config.subscribe_tracks,
        catalog_complete: session
            .catalog_state
            .catalog()
            .is_some_and(|catalog| catalog.is_complete),
        task_monitor: inputs.task_monitor.clone(),
        shutdown_monitor: inputs.shutdown_monitor,
        player_stop: inputs.player_stop,
        frame_tx: inputs.frame_tx,
        audio_tx: inputs.audio_tx,
        display_backlog: inputs.display_backlog,
        playback: inputs.playback,
        config: inputs.config.clone(),
        video_info: session.video_info.clone(),
        audio_info: session.audio_info.clone(),
        client: session.client,
        recv_acceptor: session.recv_acceptor,
        subscribe_tracks_namespace: session.subscribe_tracks_namespace,
        catalog_state: session.catalog_state,
        data_plane: session.data_plane,
        active_requests: session.active_requests,
        publish_done_pending: session.publish_done_pending,
        permanently_ended_tracks: session.permanently_ended_tracks,
        migration_pending_tracks: session.migration_pending_tracks,
        subscribe_video: session.subscribe_video,
        subscribe_audio: session.subscribe_audio,
        track_map: channels.track_map,
        fetch_targets: media.fetch_targets,
        fetch_requests: media.fetch_requests,
        video_codec: media.video_codec,
        stream_media,
        datagram_media: channels.datagram_media,
        video_request_id: media.video_request_id,
        audio_request_id: media.audio_request_id,
        video_alias: media.video_alias,
        audio_alias: media.audio_alias,
        sap_timeline_request_id: media.sap_timeline_request_id,
        sap_timeline_alias: media.sap_timeline_alias,
        video_decode_order: media.video_decode_order,
        group_switch: media.group_switch,
        object_mode_video: media.object_mode_video,
        audio_params: channels.audio_params,
        audio_codec: channels.audio_codec,
        video: channels.video,
        audio: channels.audio,
        sap_timeline_state: channels.sap_timeline_state,
        subscribed_tracks: subscriptions.subscribed_tracks,
        tracks_request_id: subscriptions.tracks_request_id,
        publish_subscriptions: subscriptions.publish_subscriptions,
        handoff_pending: subscriptions.handoff_pending,
        handoff_roles: subscriptions.handoff_roles,
        applied_publish_properties,
        publish_targets: subscriptions.publish_targets,
        fallback_tracks: subscriptions.fallback_tracks,
        pending_client_events: subscriptions.pending_client_events,
        resubscribe_plan: catalog.resubscribe_plan,
        catalog_request_id: catalog.catalog_request_id,
        catalog_alias: catalog.catalog_alias,
        catalog_compression: catalog.catalog_compression,
        audio_decoder: channels.audio_decoder,
        recorder_sender: channels.recorder_sender,
        session_generation: channels.session_generation,
        audio_config_validated_generation: channels.audio_config_validated_generation,
        audio_catch_up: channels.audio_catch_up,
        audio_delivery_order: channels.audio_delivery_order,
        video_delivery_order: channels.video_delivery_order,
        start: channels.start,
        tick_interval: channels.tick_interval,
        total_streams: channels.total_streams,
        join_set: channels.join_set,
        stream_slots: channels.stream_slots,
        pending_subgroups: channels.pending_subgroups,
        pending_streams: channels.pending_streams,
        termination_tx: channels.termination_tx,
        termination_rx: channels.termination_rx,
        catalog_tx: channels.catalog_tx,
        catalog_rx: channels.catalog_rx,
        last_received_locations: channels.last_received_locations,
        datagram_session_tx: channels.datagram_session_tx,
        datagram_task: channels.datagram_task,
        peer_ended: channels.peer_ended,
        goaway_received: channels.goaway_received,
        session_terminated: channels.session_terminated,
        fatal_error: channels.fatal_error,
        logged_audio_delivery_counters: channels.logged_audio_delivery_counters,
        logged_video_boundary_objects: channels.logged_video_boundary_objects,
        migration_rx: channels.migration_rx,
        migration_in_progress: channels.migration_in_progress,
        migration_task: channels.migration_task,
        migration_boundary_snapshot: channels.migration_boundary_snapshot,
        migration_limiter: channels.migration_limiter,
        old_session_closers: channels.old_session_closers,
        request_migration_sessions: channels.request_migration_sessions,
        request_migration_tasks: channels.request_migration_tasks,
        request_migration_tx: channels.request_migration_tx,
        request_migration_rx: channels.request_migration_rx,
        recorder: channels.recorder,
        wt_session_state_rx: channels.wt_session_state_rx,
    }
}
