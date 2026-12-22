//! session の終了処理、購読計画、再購読と移行の共通状態

use super::*;

/// 停滞の切り分け用の診断ログを出すかどうか。
///
/// `MOQT_STREAM_DIAG=1` を設定したときだけ有効にする。100ms ごとに
/// 受信ループの内訳を出すため、常時有効にすると計測そのものが結果を歪める。
pub(super) fn stream_diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MOQT_STREAM_DIAG").is_ok_and(|v| v == "1"))
}

/// 終了コード付きでセッションを閉じ、結果をログに残す
///
/// 失敗しても `?` では伝播させない (閉じた事実を `Session closed: {:#x} {}` の形式で
/// 記録して終了する)。呼び出し側は「送信して閉じた」ことを `session_terminated` に反映する。
pub(super) async fn close_session(client: &mut MoqtClient, termination: SessionError) {
    if let Err(e) = client
        .close(termination.code, termination.reason.clone())
        .await
    {
        tracing::warn!("Failed to close session: {e}");
    }
    tracing::warn!(
        "Session closed: {:#x} {}",
        termination.code,
        termination.reason,
    );
}

/// 正常終了の後始末で STOP_SENDING を送るか
///
/// peer が subscription / session を終了させた場合 (購読は既に Terminated で、
/// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) により
/// STOP_SENDING は拒否される) と、自側で終了コード付きに閉じた場合 (session が
/// Closing / Closed で状態機械に拒否される) は送らない。
/// GOAWAY は subscription state に影響しないため、この条件には含めない。
pub(super) fn should_stop_sending(peer_ended: bool, session_terminated: bool) -> bool {
    !peer_ended && !session_terminated
}

/// shutdown 時の STOP_SENDING 対象を判定する
///
/// 対象は「まだ active な購読」のみである。PUBLISH_DONE を受けた購読
/// (`active_requests` から外れた request id) と、`video_request_id` などを参照できても
/// 終端済みで active でない購読は、`Session::stop_sending` が Terminated を拒否するため
/// 対象外にする (STOP_SENDING 失敗の警告を再発させない)。全部 media track が恒久終了して
/// `peer_ended` を立てる終了経路では `should_stop_sending` が偽になるため、外側の
/// 全体ゲートで送らない。残った catalog は session close で終わる。
pub(super) fn stop_sending_targets(
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    catalog_request_id: Option<u64>,
    sap_timeline_request_id: Option<u64>,
    active_requests: &HashSet<u64>,
) -> Vec<(TrackKind, u64)> {
    let mut targets = Vec::new();
    if let Some(rid) = video_request_id
        && active_requests.contains(&rid)
    {
        targets.push((TrackKind::Video, rid));
    }
    if let Some(rid) = audio_request_id
        && active_requests.contains(&rid)
    {
        targets.push((TrackKind::Audio, rid));
    }
    if let Some(rid) = catalog_request_id
        && active_requests.contains(&rid)
    {
        targets.push((TrackKind::Catalog, rid));
    }
    if let Some(rid) = sap_timeline_request_id
        && active_requests.contains(&rid)
    {
        targets.push((TrackKind::SapTimeline, rid));
    }
    targets
}

/// 全 media track が恒久的に終了し、移行待ちも無いか
///
/// catalog だけが残っていても media が無ければパイプラインを終える (catalog の終了では
/// media が終了した扱いにしない)。media の移行待ち (`migration_pending_tracks` の Video /
/// Audio) がある間は、移行先で再開する可能性があるため終えない。catalog が GoingAway で
/// `migration_pending_tracks` に載っていても、この判定には影響しない。
///
/// 購読していない track (`subscribe_video` / `subscribe_audio` が偽) は、終了を待たずに
/// 終了済みとして扱う。SAP Type timeline は映像の補助情報であり、その終了や移行待ちは
/// media の終了判定に含めない。
pub(super) fn all_media_tracks_ended(
    subscribe_video: bool,
    subscribe_audio: bool,
    permanently_ended_tracks: &HashSet<TrackKind>,
    migration_pending_tracks: &HashSet<TrackKind>,
) -> bool {
    let video_done = permanently_ended_tracks.contains(&TrackKind::Video);
    let audio_done = permanently_ended_tracks.contains(&TrackKind::Audio);
    let media_done = (video_done || !subscribe_video) && (audio_done || !subscribe_audio);
    let media_migration_pending = migration_pending_tracks
        .iter()
        .any(|kind| matches!(kind, TrackKind::Video | TrackKind::Audio));
    media_done && !media_migration_pending
}

/// 正常終了の後始末で GOAWAY と正常 close (`close(0, "")`) を送るか
///
/// 自側で終了コード付きに閉じた場合は送らない (閉じた session への送信は拒否され、
/// 誤解を招く警告ログになる)。
pub(super) fn should_close_gracefully(session_terminated: bool) -> bool {
    !session_terminated
}

/// LOC Properties の書式違反を受けてセッション終了を main ループへ依頼する
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は書式違反の受信を
/// セッション終了の対象とする MUST を定める。Properties の解釈経路 (`deliver` 系) は
/// [`request_session_termination_for_decode_error`] の分類対象外であり、
/// `MessageError::data_plane_session_termination_code` で終了コードを決める
/// (Object の直列化の破損は MALFORMED_OBJECT / MALFORMED_KEY_VALUE などに写る)。
///
/// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1 (Malformed
/// Tracks) 条件 9 の malformed Track はここへ渡さない ([`skip_object_on_properties_error`]
/// が Object を捨てるだけに留める)。セッション終了を依頼された場合、呼び出し側はこの後
/// その stream の処理を打ち切る。transport close を送出できるのは `MoqtClient` を所有する
/// main ループだけであり (`DataPlaneHandle` は `Session` しか共有していない)、stream task から
/// 直接 `Session::close` を呼ぶと main ループが `SessionEvent::CloseSession` を観測できない
/// まま accept 分岐が接続クローズを拾い、`Session closed: ...` のログが落ちる。そのため終了
/// コードと理由を渡し、close は I/O 層である main ループが行う。
///
/// `try_send` が失敗するのは、別の終了依頼が既に積まれている (容量 1 のため理由を問わず
/// 2 件目は入らない) か、main ループが受信ループを終えて受信側を drop した場合である。
/// 複数の stream が同時に失敗した場合は最初の 1 件のコードで閉じる。受信ループの終了後は
/// join の前に 1 件だけ回収し、それ以降に届いた依頼は破棄される。
pub(super) fn request_session_termination(
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
    error: &MessageError,
) {
    // データプレーンの decode エラーは Object のシリアライズ単位で分類する
    // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
    let code = error
        .data_plane_session_termination_code()
        .unwrap_or(shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION);
    let reason = error.reason();
    if termination_tx
        .try_send(SessionError::new(code, reason))
        .is_err()
    {
        tracing::debug!("Session termination is already requested or the main loop has stopped");
        return;
    }
    tracing::warn!("Closing session on LOC property error: {code:#x} {reason}");
}

/// Properties の再 decode 失敗を分類し、この Object を捨てて配送を続けるかを返す
///
/// 返り値は「この Object だけを捨てて配送を続けるか」である。
///
/// - `MalformedTrack`: draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) /
///   §12.1 (Malformed Tracks) 条件 9 の malformed Track は、セッション終了ではなく同じ
///   Track の購読 / fetch の cancel を求める。Session の data plane が同じ Object Properties
///   を decode して既に cancel しているため、ここでセッションを閉じると無関係な Track まで
///   巻き込む。セッション終了は依頼せず、`true` を返してこの Object を捨てる
/// - それ以外: draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の書式違反で
///   あり、[`request_session_termination`] へ渡して `false` を返す (配送を打ち切る)
///
/// どちらの場合もアプリへは配送しない (Properties を解釈できない Object は正しい表示時刻や
/// コーデック設定を持たない)。
pub(super) fn skip_object_on_properties_error(
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
    error: &MessageError,
) -> bool {
    if let MessageError::MalformedTrack(reason) = error {
        tracing::warn!("Skipping an object of a malformed track: {reason}");
        return true;
    }
    request_session_termination(termination_tx, error);
    false
}

/// data stream の decoder が返した復号エラーを受けてセッション終了を main ループへ依頼する
///
/// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) / §11.1.2 (Object Properties) の
/// MUST に従い、不正な header / Object / Properties はセッション終了を要求する。
/// `UnexpectedEof` と `MalformedTrack` は
/// [`shiguredo_moqt::error::MessageError::data_stream_termination_code`] が `None` を返すため依頼しない
/// (前者はデータ不足として decoder が吸収し、後者は §12.1 の cancel 対象である)。
pub(super) fn request_session_termination_for_decode_error(
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
    error: &MessageError,
) {
    let Some(code) = error.data_stream_termination_code() else {
        return;
    };
    let reason = error.reason();
    if termination_tx
        .try_send(SessionError::new(code, reason))
        .is_err()
    {
        tracing::debug!("Session termination is already requested or the main loop has stopped");
        return;
    }
    tracing::warn!("Closing session on data stream decode error: {code:#x} {reason}");
}

/// peer request を拒否するときの REQUEST_ERROR コードと理由を返す
///
/// draft-ietf-moq-transport-23 §9.8 (PUBLISH): "A subscriber receiving a PUBLISH for a Track
/// it does not wish to receive SHOULD send PUBLISH_ERROR with error code UNINTERESTED"。
/// PUBLISH_ERROR は §1.5 (Response Message Naming) の shorthand で wire 上は REQUEST_ERROR
/// である。UNINTERESTED (0x20) は PUBLISH / PUBLISH_NAMESPACE への応答用 (§12.3) であり、
/// それ以外の request は従来どおり NOT_SUPPORTED とする。
pub(super) fn request_rejection(message: &ControlMessage) -> (u64, &'static str) {
    match message {
        ControlMessage::Publish(_) => (
            shiguredo_moqt::error::REQUEST_UNINTERESTED,
            "subscriber is not interested in this track",
        ),
        _ => (
            shiguredo_moqt::error::REQUEST_NOT_SUPPORTED,
            "subscriber does not serve requests",
        ),
    }
}

/// SUBSCRIBE_TRACKS の結果として届いた PUBLISH を受理するか
///
/// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter) は、PUBLISH が
/// 起因する namespace 購読の Request ID を運ぶ。自側が送った SUBSCRIBE_TRACKS の Request ID と
/// 一致する場合だけ受理する。SUBSCRIBE_TRACKS を送っていない状態や、値が一致しない PUBLISH は
/// 従来どおり不要な PUBLISH として拒否する。
pub(super) fn accepts_subscribe_tracks_publish(
    publish: &Publish,
    tracks_request_id: Option<u64>,
) -> bool {
    match tracks_request_id {
        Some(request_id) => publish.parameters.subscribe_tracks_id() == Some(request_id),
        None => false,
    }
}

/// 既に SUBSCRIBE している Full Track Name の PUBLISH か
///
/// `subscribed` は catalog / 映像 / 音声で購読している Full Track Name の一覧である。
/// 同じ Track を SUBSCRIBE と PUBLISH の両方で購読すると同じ Object を 2 系統で受け取るため、
/// 重複を判別して Object を捨てるために使う。
pub(super) fn is_already_subscribed_publish(
    publish: &Publish,
    subscribed: &[(TrackNamespace, Vec<u8>)],
) -> bool {
    subscribed.iter().any(|(namespace, track_name)| {
        namespace == &publish.track_namespace && track_name == &publish.track_name
    })
}

/// session で共有する保留バッファ
///
/// Track Alias 未確立の Subgroup ストリームを保持するバッファは、session (run) スコープで
/// 1 つ共有する。stream task ごとに持つと per-session の上限が per-stream の上限としてしか
/// 働かないためである。各 stream task は自分の entry の識別子を保持し、
/// [`shiguredo_moqt::pending_subgroup_buffer::PendingSubgroupBuffer::take_ready_for`] で
/// 自分の通知だけを引き取る。
pub(super) type SharedPendingSubgroupBuffer =
    std::sync::Arc<tokio::sync::Mutex<PendingSubgroupBuffer>>;

/// data stream の同時処理枠
///
/// `MAX_CONCURRENT_STREAMS` 本を上限に stream task が 1 枠ずつ保持する。CPU を使わない
/// 待機 (PUBLISH の到着を待つ fill の保留) の間は [`StreamSlot::release`] で枠を手放し、
/// 待機が明けたら [`StreamSlot::reacquire`] で取り直す。枠を保持したまま待つと、保留が
/// 上限本そろったときに他の stream の処理が保留の期限まで止まるためである。手放している
/// 間もセマフォの総数は変わらないので、同時に処理する stream 数は上限を超えない。
pub(super) struct StreamSlot {
    /// 枠の総数を管理するセマフォ (session スコープで共有)
    pub(super) semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    /// 現在保持している枠 (手放している間は `None`)
    pub(super) permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl StreamSlot {
    pub(super) fn new(
        semaphore: std::sync::Arc<tokio::sync::Semaphore>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        Self {
            semaphore,
            permit: Some(permit),
        }
    }

    /// 枠を手放す
    pub(super) fn release(&mut self) {
        self.permit = None;
    }

    /// 手放した枠を取り直す
    pub(super) async fn reacquire(&mut self) {
        if self.permit.is_some() {
            return;
        }
        // セマフォは session の生存中に close されないため、取得の失敗は起こらない
        self.permit = Some(
            std::sync::Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .expect("stream slot semaphore must not be closed"),
        );
    }
}

/// FETCH 応答の配送先の対応表
///
/// 自側が発行した FETCH と、catalog 購読の fill fetch の Request ID から配送先を引く。
/// request 単位移行の side session では再発行のたびに新しい Request ID を足すため、
/// 移行タスクと複数の stream task から `Arc<Mutex<...>>` で共有する。ロックは await を
/// またがない短い処理に限る。
pub(super) type SharedFetchTargets = std::sync::Arc<std::sync::Mutex<HashMap<u64, FetchTarget>>>;

/// FETCH 応答の対応表をロックする
///
/// ロックの失敗 (poison) はプログラムの不具合であり、受信を続けても正しい配送ができない
/// ため `expect` で停止する。ロックを保持したまま await しないこと。
pub(super) fn lock_fetch_targets(
    fetch_targets: &SharedFetchTargets,
) -> std::sync::MutexGuard<'_, HashMap<u64, FetchTarget>> {
    fetch_targets
        .lock()
        .expect("fetch targets lock is not poisoned")
}

/// data stream の処理タスクが使う購読の状態
///
/// stream ごとに変わる値 (stream そのもの、処理枠、stream 番号) はタスク起動時に別引数で
/// 渡し、購読で 1 つだけ作る状態とチャネルをここへまとめる。stream task はこの構造体を
/// 所有するため、タスクの生存中は参照が有効である。
/// stream task が使うメディアの現在値
///
/// handoff で Track Properties が変わると復号器・録画器・MediaTrackSetup が作り直される。
/// 待機中の stream task が古い clone を使い続けないよう、タスク起動時ではなく handoff
/// 完了後にこの共有状態から読み直す。
#[derive(Clone)]
pub(super) struct StreamMediaSnapshot {
    /// 映像の setup
    pub(super) video: Option<MediaTrackSetup>,
    /// 音声の setup
    pub(super) audio: Option<MediaTrackSetup>,
    /// 映像の codec
    pub(super) video_codec: Option<String>,
    /// 音声の codec
    pub(super) audio_codec: Option<String>,
    /// 音声のサンプルレートとチャンネル数
    pub(super) audio_params: Option<(u32, u8)>,
    /// 音声デコーダ
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画器への送り口
    pub(super) recorder: Option<RecorderSender>,
    /// object モードの映像状態
    pub(super) object_mode_video: std::sync::Arc<ObjectModeVideo>,
}

pub(super) struct StreamTaskContext {
    /// 受信した data stream を Session へ登録するためのハンドル
    pub(super) data_plane: DataPlaneHandle,
    /// Track Alias から購読エントリを引く表 (session 移行のたびに差し替える)
    pub(super) track_map: HashMap<u64, TrackSubscription>,
    /// 自側が発行した FETCH の配送先 (Request ID → 配送先)
    pub(super) fetch_targets: SharedFetchTargets,
    /// 映像の codec (catalog の値)
    pub(super) video_codec: Option<String>,
    /// 音声の codec (catalog の値)
    pub(super) audio_codec: Option<String>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    pub(super) audio_params: Option<(u32, u8)>,
    /// デコード済み映像フレームの送り先
    pub(super) frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    pub(super) audio_tx: AudioFrameSender,
    /// このタスクが処理する stream の通し番号
    pub(super) stream_num: u64,
    /// 表示待ちの映像フレーム数
    pub(super) display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// 映像の復号順の判定 (購読で 1 つ共有する)
    pub(super) video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// 映像の購読境界と送出順の判定 (購読で 1 つ共有する)
    pub(super) video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// object モードの並べ替えと復号器の共有状態 (購読で 1 つ共有する)
    pub(super) object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    pub(super) group_switch: GroupSwitchHandle,
    /// 音声デコーダ (購読で 1 つ共有する)
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// handoff 後に読み直すメディアの共有状態
    pub(super) media: std::sync::Arc<std::sync::RwLock<StreamMediaSnapshot>>,
    /// Audio Config の処理を試みた session の世代 (購読で 1 つ共有する)
    pub(super) audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// このタスクが読む session の世代
    pub(super) session_generation: u64,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    pub(super) audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    pub(super) audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置 (再購読の Location Filter に使う)
    pub(super) last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    pub(super) termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// カタログの Object を main ループへ渡すチャネル
    pub(super) catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog の圧縮方式
    pub(super) catalog_compression: Option<MsfCompression>,
    /// catalog の変数置換に使う現在の session URL の fragment
    ///
    /// `resolve_catalog_variables` に渡す `#` 以降全体。fragment が無い場合は空文字列。
    pub(super) catalog_fragment: String,
    /// Track Alias 未確立の Subgroup ストリームの保留バッファ
    pub(super) pending_subgroups: SharedPendingSubgroupBuffer,
    /// 再生するか
    pub(super) playback: bool,
    /// 録画先 (`--mp4` 指定時のみ)
    pub(super) recorder: Option<RecorderSender>,
    /// 購読した映像 track の packaging と CMAF Header の情報 (未購読なら `None`)
    pub(super) video: Option<MediaTrackSetup>,
    /// 購読した音声 track の packaging と CMAF Header の情報 (未購読なら `None`)
    pub(super) audio: Option<MediaTrackSetup>,
    /// SAP Type timeline の受信状態 (stream task 間で共有する)
    pub(super) sap_timeline_state: std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
}

impl StreamTaskContext {
    /// handoff 完了後に共有状態から最新のメディアを読み直す
    pub(super) fn refresh_media(&mut self) {
        let snapshot = self
            .media
            .read()
            .expect("stream media lock must not be poisoned")
            .clone();
        self.video = snapshot.video;
        self.audio = snapshot.audio;
        self.video_codec = snapshot.video_codec;
        self.audio_codec = snapshot.audio_codec;
        self.audio_params = snapshot.audio_params;
        self.audio_decoder = snapshot.audio_decoder;
        self.recorder = snapshot.recorder;
        self.object_mode_video = snapshot.object_mode_video;
    }
}

/// 受け入れた data stream の処理タスクを起動する。
///
/// `permit` はこの stream の処理枠である。タスクの終了時に手放すので、
/// 処理中は同時実行数が `MAX_CONCURRENT_STREAMS` を超えない。
pub(super) fn spawn_stream_task(
    join_set: &mut tokio::task::JoinSet<()>,
    task_monitor: &tokio_metrics::TaskMonitor,
    stream: transport::RecvStream,
    permit: tokio::sync::OwnedSemaphorePermit,
    stream_slots: &std::sync::Arc<tokio::sync::Semaphore>,
    context: StreamTaskContext,
) {
    let slots = std::sync::Arc::clone(stream_slots);
    join_set.spawn(task_monitor.clone().instrument(async move {
        let mut slot = StreamSlot::new(slots, permit);
        let mut context = context;
        handle_incoming_stream(stream, &mut slot, &mut context).await;
        // stream の処理が終わるまで枠を保持する
        drop(slot);
    }));
}

/// 購読インスタンスを識別する ID
///
/// プロセス内で一意な連番とし、session 内でも当然一意である。session 移行をまたぐ
/// 同一性は保証しない。役割は [`TrackKind`] が表し、同じ役割の複数購読を区別するために使う。
#[derive(PartialEq, Eq, Debug, Clone, Copy, Hash)]
pub(super) struct SubscriptionId(u64);

impl SubscriptionId {
    /// プロセス内で一意な次の ID を採番する
    ///
    /// session をまたいでも重複しない値にしておき、session 移行で古い購読と新しい
    /// 購読を同じ ID として扱わないようにする。
    pub(super) fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

/// Track Alias から引く購読エントリ
///
/// `id` は購読インスタンス、`kind` は役割を表す。alias は 1 つの
/// `TrackSubscription` だけを指す (同じ alias を共有する並行購読は扱わない)。
#[derive(PartialEq, Eq, Debug, Clone)]
pub(super) struct TrackSubscription {
    /// 購読インスタンスの ID
    pub(super) id: SubscriptionId,
    /// 購読の役割
    pub(super) kind: TrackKind,
    /// 新しい PUBLISH の引き継ぎ待ちなら、完了を待つ通知
    pub(super) handoff: Option<std::sync::Arc<HandoffSignal>>,
}

impl TrackSubscription {
    /// 役割から新しい購読エントリを作る
    fn new(kind: TrackKind) -> Self {
        Self {
            id: SubscriptionId::next(),
            kind,
            handoff: None,
        }
    }
}

/// Track Alias の購読エントリを登録し、採番した ID を返す
pub(super) fn insert_track_subscription(
    track_map: &mut HashMap<u64, TrackSubscription>,
    alias: u64,
    kind: TrackKind,
) -> SubscriptionId {
    let subscription = TrackSubscription::new(kind);
    let id = subscription.id;
    track_map.insert(alias, subscription);
    id
}

/// 新しい PUBLISH の待機バッファが空になるまで stream task を止める通知
///
/// 新しい PUBLISH の alias を track_map に登録した時点で `HandoffSignal` を作り、
/// stream task は `wait` で旧 PUBLISH の drain 完了を待つ。PUBLISH_OK を送る前に
/// stream task が読み進めないよう、track の購読エントリに持たせる。
pub(super) struct HandoffSignal {
    /// 引き継ぎが完了したか
    ready: std::sync::atomic::AtomicBool,
    /// 待機中の新しい PUBLISH が終端して引き継ぎが中止されたか
    canceled: std::sync::atomic::AtomicBool,
    /// 完了を待つ stream task へ通知する
    notify: tokio::sync::Notify,
}

impl PartialEq for HandoffSignal {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for HandoffSignal {}

impl std::fmt::Debug for HandoffSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandoffSignal")
    }
}

impl HandoffSignal {
    /// 未完了の通知を作る
    pub(super) fn new() -> Self {
        Self {
            ready: std::sync::atomic::AtomicBool::new(false),
            canceled: std::sync::atomic::AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// 引き継ぎを完了し、待っている stream task を起こす
    pub(super) fn activate(&self) {
        self.ready.store(true, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }

    /// 待機中の新しい PUBLISH が終端したため、引き継ぎを中止して待っている stream task を起こす
    pub(super) fn cancel(&self) {
        self.canceled
            .store(true, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }

    /// 引き継ぎが完了するまで待つ
    ///
    /// 引き継ぎが完了したときは `true`、待機中の新しい PUBLISH が終端して中止されたときは
    /// `false` を返す。`false` の場合は stream を配送してはならない。
    pub(super) async fn wait(&self) -> bool {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.ready.load(std::sync::atomic::Ordering::Acquire) {
                return true;
            }
            if self.canceled.load(std::sync::atomic::Ordering::Acquire) {
                return false;
            }
            notified.await;
        }
    }
}

/// SUBSCRIBE_TRACKS の結果として受理した PUBLISH 購読の状態
#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub(super) enum PublishSubscriptionState {
    /// PUBLISH_OK を送る前
    Pending,
    /// PUBLISH_OK を送り、購読が確立した
    Established,
    /// PUBLISH_DONE で終端し、同じ役割の新しい PUBLISH を待っている
    Draining,
}

/// PUBLISH 購読の Request ID ごとの状態
///
/// PUBLISH 購読は自側の SUBSCRIBE ではないため、`video_request_id` / `audio_request_id`
/// には入れず、この構造で Request ID から購読の識別子と役割を引く。
#[derive(PartialEq, Debug, Clone)]
pub(super) struct PublishSubscription {
    /// 購読インスタンスの ID
    pub(super) id: SubscriptionId,
    /// 公開された Track の完全な namespace
    pub(super) namespace: TrackNamespace,
    /// 公開された Track 名
    pub(super) track_name: Vec<u8>,
    /// 購読の役割
    pub(super) kind: TrackKind,
    /// データストリームで使う Track Alias
    pub(super) alias: u64,
    /// 購読の状態
    pub(super) state: PublishSubscriptionState,
    /// PUBLISH の Track Properties
    pub(super) track_properties: TrackProperties,
}

/// 旧 PUBLISH の drain 完了を待っている新しい PUBLISH
///
/// 同じ Full Track Name の新しい PUBLISH を PUBLISH_OK まで保留し、旧 PUBLISH の
/// 購読が回収された時点で同じ役割へ引き継ぐ。PUBLISH_OK を送るまでデータストリームは
/// Session が受理しないため、待機中の Object は保留バッファに置かれる。
#[derive(PartialEq, Debug, Clone)]
pub(super) struct PendingPublishHandoff {
    /// 新しい PUBLISH の Request ID
    pub(super) request_id: u64,
    /// 新しい購読の ID
    pub(super) id: SubscriptionId,
    /// 公開された Track の完全な namespace
    pub(super) namespace: TrackNamespace,
    /// 公開された Track 名
    pub(super) track_name: Vec<u8>,
    /// 購読の役割
    pub(super) kind: TrackKind,
    /// データストリームで使う Track Alias
    pub(super) alias: u64,
    /// PUBLISH の Track Properties
    pub(super) track_properties: TrackProperties,
    /// PUBLISH の LARGEST_OBJECT
    pub(super) largest_object: Option<Location>,
    /// 待機中の stream task を起こす通知
    pub(super) handoff: std::sync::Arc<HandoffSignal>,
}

/// 再生に使う PUBLISH 購読の対象
///
/// catalog から選択した video / audio の Full Track Name と役割を保持する。PUBLISH が
/// この一覧に一致し、まだ同じ役割の PUBLISH を再生に使っていない場合だけ、その役割へ
/// 写像する。
#[derive(PartialEq, Eq, Debug, Clone)]
pub(super) struct PublishPlaybackTarget {
    /// 対象 Track の namespace
    pub(super) namespace: TrackNamespace,
    /// 対象 Track 名
    pub(super) track_name: Vec<u8>,
    /// 対象 Track の役割
    pub(super) kind: TrackKind,
}

/// トラック種別 (data stream 処理で使用)
#[derive(PartialEq, Eq, Debug, Clone, Copy, Hash)]
pub(super) enum TrackKind {
    Video,
    Audio,
    /// カタログトラック
    ///
    /// 購読は LARGEST_OBJECT の取得と、以後に配られるカタログ (独立カタログと delta) の
    /// 受信に使う (draft-ietf-moq-msf-02 §5 (Catalog))。購読で届くカタログは、stream task が
    /// 読み出した Object を main ループへ渡し、`MsfCatalogReceiver` を所有する main ループが
    /// MSF の配置規則で適用する。
    Catalog,
    /// SAP Type timeline track
    ///
    /// 映像 track に対応する Event Timeline track であり、選択した映像 track の `depends` と
    /// `eventType` が一致する場合だけ購読する。timeline Object は data stream で受け取り、
    /// [`SapTimelineState`] へ適用する。SAP timeline の終了は映像 / 音声の再生終了を意味
    /// しないため、`all_media_tracks_ended` の判定には含めない。
    SapTimeline,
    /// 再生・録画に使わない購読
    ///
    /// SUBSCRIBE_TRACKS の結果として受理した PUBLISH 購読と、初期化データを解決できなかった
    /// SUBSCRIBE 購読、`MSF_COMPRESSION` が不正な SUBSCRIBE 由来 SAP Type timeline 購読で使う。
    /// いずれも alias の解決と stream の会計は Session に任せ、受信した Object は読み捨てる。
    Discard,
}

/// 移行先の session で張り直す購読の指定
///
/// catalog は PUBLISH_DONE で恒久終了した場合 (最後の `catalog_state` を使う場合) は
/// `None` になる。
#[derive(Clone)]
pub(super) struct ResubscribePlan {
    /// catalog track の namespace (購読する場合)
    pub(super) catalog_namespace: Option<TrackNamespace>,
    /// 映像トラック (購読する場合)
    pub(super) video: Option<SubscribeTarget>,
    /// 音声トラック (購読する場合)
    pub(super) audio: Option<SubscribeTarget>,
    /// SAP Type timeline トラック (購読する場合)
    pub(super) sap_timeline: Option<SubscribeTarget>,
    /// 張り直す SUBSCRIBE に載せる RENDEZVOUS_TIMEOUT (ミリ秒)
    ///
    /// publisher が一時的に居なくなった場合に relay が購読を保持する時間である。
    /// 起動時と同じ値を移行先・再発行先でも使う (draft-ietf-moq-transport-23 §9.19.6)。
    pub(super) rendezvous_timeout_ms: u64,
}

impl ResubscribePlan {
    /// 別 origin へ移行するときは選択済みの認可トークンを送らない
    pub(super) fn use_url_auth_tokens(&mut self) {
        if let Some(target) = &mut self.video {
            target.use_url_auth_tokens();
        }
        if let Some(target) = &mut self.audio {
            target.use_url_auth_tokens();
        }
        if let Some(target) = &mut self.sap_timeline {
            target.use_url_auth_tokens();
        }
    }
}

/// 購読する track の指定
#[derive(Clone)]
pub(super) struct SubscribeTarget {
    /// 購読に使う namespace
    pub(super) namespace: TrackNamespace,
    /// track 名
    pub(super) track_name: Vec<u8>,
    /// 要求で提示する認可トークンの指定
    pub(super) auth_tokens: SubscribeAuthTokens,
}

/// 要求で提示する認可トークンの指定
///
/// draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization) に従い、要求ごとに URL 由来の
/// `cat_tokens` を使うか、呼び出し側が選んだトークンを明示するかを表す。トークンは
/// draft-ietf-moq-transport-23 §9.19.2 (AUTHORIZATION_TOKEN Parameter) で提示する。
/// draft 由来であり将来の改版で変わる可能性がある。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SubscribeAuthTokens {
    /// 既存 API の挙動 (URL 由来の `cat_tokens` を使う)
    UrlTokens,
    /// 明示したトークン集合を使う (空なら URL 由来の `cat_tokens` を自動付与しない)
    Explicit(Vec<AuthorizationToken>),
}

impl SubscribeTarget {
    /// 選択済みの認可トークンを URL 由来の `cat_tokens` に置き換える
    ///
    /// 別 origin へ移行するときは選択済みトークンを送らず、移行先 URL の `cat_tokens` を
    /// 使う (credential の漏洩を避ける)。`authInfo` が無い track を表す空のトークン集合は
    /// URL の `cat_tokens` へ置き換えず、トークン無しのままにする。
    pub(super) fn use_url_auth_tokens(&mut self) {
        if let SubscribeAuthTokens::Explicit(tokens) = &self.auth_tokens
            && !tokens.is_empty()
        {
            self.auth_tokens = SubscribeAuthTokens::UrlTokens;
        }
    }

    /// この track の認可トークン指定に従って SUBSCRIBE する
    pub(super) async fn subscribe(
        &self,
        client: &mut MoqtClient,
        parameters: MessageParameters,
    ) -> Result<SubscribeResult> {
        match &self.auth_tokens {
            SubscribeAuthTokens::Explicit(tokens) => client
                .subscribe_track_with_parameters_and_auth_tokens(
                    self.namespace.clone(),
                    self.track_name.clone(),
                    parameters,
                    tokens,
                )
                .await
                .map_err(Error::from),
            SubscribeAuthTokens::UrlTokens => client
                .subscribe_track_with_parameters(
                    self.namespace.clone(),
                    self.track_name.clone(),
                    parameters,
                )
                .await
                .map_err(Error::from),
        }
    }

    /// この track の認可トークン指定に従って REQUEST_UPDATE を送信する
    pub(super) async fn send_request_update(
        &self,
        client: &mut MoqtClient,
        request_id: u64,
        parameters: MessageParameters,
    ) -> Result<()> {
        match &self.auth_tokens {
            SubscribeAuthTokens::Explicit(tokens) => client
                .send_request_update_with_parameters_and_auth_tokens(request_id, parameters, tokens)
                .await
                .map_err(Error::from),
            SubscribeAuthTokens::UrlTokens => client
                .send_request_update(request_id, parameters)
                .await
                .map_err(Error::from),
        }
    }

    /// この track の認可トークン指定に従って FETCH を発行する
    pub(super) async fn fetch(
        &self,
        client: &mut MoqtClient,
        parameters: MessageParameters,
    ) -> Result<u64> {
        match &self.auth_tokens {
            SubscribeAuthTokens::Explicit(tokens) => client
                .fetch_with_parameters_and_auth_tokens(
                    self.namespace.clone(),
                    self.track_name.clone(),
                    parameters,
                    tokens,
                )
                .await
                .map_err(Error::from),
            SubscribeAuthTokens::UrlTokens => client
                .fetch(self.namespace.clone(), self.track_name.clone(), parameters)
                .await
                .map_err(Error::from),
        }
    }
}

/// メディア FETCH を再発行するための指定
///
/// request stream の GOAWAY は request 単位の移行を求める (draft-ietf-moq-transport-23
/// §9.2 (GOAWAY))。FETCH は同じ要求内容で発行し直す必要があるため、発行時の namespace /
/// track name、認可トークンの指定、メッセージパラメータ (要求 range を含む) を Request ID と
/// ともに保持する。
/// 仕様は draft 由来であり将来変更されうる。
#[derive(Clone)]
pub(super) struct FetchRequestTarget {
    /// FETCH を発行する track の指定 (namespace / track name / 認可トークン)
    pub(super) target: SubscribeTarget,
    /// FETCH に載せたメッセージパラメータ (要求 range を含む)
    pub(super) parameters: MessageParameters,
}

/// 張り直した購読の結果
///
/// catalog は `plan.catalog_namespace` が `None` (PUBLISH_DONE で恒久終了した場合) の
/// 場合は `None` になり、最後の `catalog_state` を使う。
pub(super) struct Resubscribed {
    /// catalog の購読 (購読する場合)
    pub(super) catalog: Option<SubscribeResult>,
    /// 移行先の catalog 購読の MSF_COMPRESSION
    ///
    /// 移行後の catalog stream task が圧縮された catalog を展開できるよう、SUBSCRIBE_OK の
    /// Track Properties から解決した値を保持する。
    pub(super) catalog_compression: Option<MsfCompression>,
    /// 映像の購読 (購読する場合)
    pub(super) video: Option<SubscribeResult>,
    /// 音声の購読 (購読する場合)
    pub(super) audio: Option<SubscribeResult>,
    /// SAP Type timeline の購読 (購読する場合)
    pub(super) sap_timeline: Option<SubscribeResult>,
    /// 移行先で発行した FETCH の対応表 (Request ID → 配送先)
    ///
    /// Request ID は session ごとに払い出されるため、旧 session の対応表は移行先では
    /// 使えない。移行に成功した時点でこの表へ差し替える
    pub(super) fetch_targets: HashMap<u64, FetchTarget>,
    /// 移行先で発行した FETCH の再発行に必要な指定 (Request ID → 要求内容)
    ///
    /// 移行先の Request ID で request stream の GOAWAY が届いたときに、同じ要求を
    /// 発行し直せるようにする
    pub(super) fetch_requests: HashMap<u64, FetchRequestTarget>,
}

/// GOAWAY による移行開始時の plan 組み立てと、恒久終了扱いにする終了待ち entry の列挙
///
/// `base` は起動時の購読指定である。plan は次の規則で構成する。
///
/// - `permanently_ended_tracks` に含まれる track (cleanup 完了済みの恒久終了) は
///   plan から除外する。catalog が恒久終了した場合は catalog の購読も張り直さず、
///   最後の `catalog_state` を使う (`ResubscribePlan.catalog_namespace` を `None` にする)
/// - 終了待ち entry (`pending`) の disposition も参照する。`TrackEnded` / `Error` の
///   entry は plan から除外し、返り値の `resolve_as_ended` に載せて呼び出し側が
///   `permanently_ended_tracks` へ移して entry を解消させる (移行開始から cleanup 完了まで
///   の窓で plan に載せないため)。`GoingAway` の entry は plan に含める (移行先で張り
///   直すため; base は恒久終了でない限り plan に載っている)。`GoingAway` の entry の
///   解消は移行成功時に行う
///
/// draft-ietf-moq-transport-23 §12.4 の status code による track の恒久終了を移行経路で
/// 侵入させないための規則である。
pub(super) fn plan_for_migration(
    base: &ResubscribePlan,
    permanently_ended_tracks: &HashSet<TrackKind>,
    pending: &HashMap<u64, (TrackKind, PublishDoneKind)>,
) -> (ResubscribePlan, Vec<(u64, TrackKind)>) {
    // cleanup 完了済みの恒久終了と、終了待ち entry の TrackEnded / Error を plan から
    // 外す対象として集める
    let mut exclude_kinds: HashSet<TrackKind> = HashSet::new();
    let mut resolve_as_ended: Vec<(u64, TrackKind)> = Vec::new();
    for kind in permanently_ended_tracks {
        exclude_kinds.insert(*kind);
    }
    for (request_id, (kind, disposition)) in pending {
        // SUBSCRIBE_TRACKS の結果として受理した PUBLISH は移行先で張り直さない。
        // track の恒久終了として記録すると媒体トラックの終了判定に混ざるため、
        // 計画からは外すだけにする (移行成功時に publish_done_pending ごと破棄される)
        if *kind == TrackKind::Discard {
            continue;
        }
        match disposition {
            PublishDoneKind::TrackEnded | PublishDoneKind::Error => {
                // 新たに恒久終了扱いにする track (既に恒久終了済みなら 2 つ目以降の
                // PUBLISH_DONE で解消だけ起こる) を解消対象に載せる。cleanup 完了を
                // 待たずに plan から外す
                exclude_kinds.insert(*kind);
                resolve_as_ended.push((*request_id, *kind));
            }
            PublishDoneKind::GoingAway => {
                // plan に含める (base が恒久終了でなければ載る)
            }
        }
    }
    let plan = ResubscribePlan {
        catalog_namespace: if exclude_kinds.contains(&TrackKind::Catalog) {
            None
        } else {
            base.catalog_namespace.clone()
        },
        video: if exclude_kinds.contains(&TrackKind::Video) {
            None
        } else {
            base.video.clone()
        },
        audio: if exclude_kinds.contains(&TrackKind::Audio) {
            None
        } else {
            base.audio.clone()
        },
        sap_timeline: if exclude_kinds.contains(&TrackKind::SapTimeline) {
            None
        } else {
            base.sap_timeline.clone()
        },
        rendezvous_timeout_ms: base.rendezvous_timeout_ms,
    };
    (plan, resolve_as_ended)
}

/// request stream の GOAWAY を受けた request の再発行の可否
///
/// 終端済み購読 (終了待ち entry あり / tick 解消済み) が request stream の GOAWAY を後着
/// させたときの判定を 1 か所にまとめる (`publish_done_pending` が tick で空になった後に
/// 判定しても状態が崩れないよう、`permanently_ended_tracks` も参照する)。
///
/// - `permanently_ended_tracks` に含まれる track は恒久終了したため再発行しない
///   (`None` を返す)
/// - 終了待ち entry の disposition が `TrackEnded` / `Error` の request は恒久終了のため
///   再発行しない。entry は解消しない (cleanup 経路と後続の plan 組み立ての disposition
///   参照を維持する)
/// - 終了待ち entry の disposition が `GoingAway` の request と、entry が無い request
///   (Established または tick 解消済みの移行待ち) は再発行する
pub(super) fn reissue_request_target(
    kind: TrackKind,
    pending: Option<PublishDoneKind>,
    permanently_ended_tracks: &HashSet<TrackKind>,
) -> Option<TrackKind> {
    if permanently_ended_tracks.contains(&kind) {
        return None;
    }
    match pending {
        Some(PublishDoneKind::TrackEnded) | Some(PublishDoneKind::Error) => None,
        Some(PublishDoneKind::GoingAway) | None => Some(kind),
    }
}

/// request の再発行の前に STOP_SENDING を送るか
///
/// `Session::stop_sending` は Terminated を拒否するため、PUBLISH_DONE 済みの購読 (終了待ち
/// entry が残っている場合) と、tick で解消済みの移行待ち (`migration_pending_tracks` に
/// 載っている kind) には送らない (STOP_SENDING 失敗の警告を再発させない)。Established の通常
/// 再発行では送る。`permanently_ended_tracks` に含まれる track は再発行しないため
/// 判定対象外である (安全側として送らない)。
pub(super) fn reissue_send_stop_sending(
    pending: Option<PublishDoneKind>,
    permanently_ended_tracks: &HashSet<TrackKind>,
    migration_pending_tracks: &HashSet<TrackKind>,
    kind: TrackKind,
) -> bool {
    if permanently_ended_tracks.contains(&kind) {
        return false;
    }
    // 移行待ち (tick 解消済み) の subscription は PUBLISH_DONE 受信時点で Terminated に
    // 遷移しているため、送っても拒否される
    match pending {
        Some(PublishDoneKind::TrackEnded) | Some(PublishDoneKind::Error) => false,
        Some(PublishDoneKind::GoingAway) => false,
        None if migration_pending_tracks.contains(&kind) => false,
        None => true,
    }
}

/// GOAWAY または transport drain による再購読の経路
#[derive(Debug, Clone, Copy)]
pub(super) enum ResubscribeRoute {
    /// session 移行。旧 session の stream task を止めて新しい data plane へ切り替える経路
    SessionMigration,
    /// request stream 単位の再発行。同じ session で購読を張り直す経路
    RequestReissue,
}

/// 再購読で購読の境界の候補になる位置
///
/// どちらを使うかは経路で決まる ([`select_video_subscription_boundary`])。どちらも
/// `Option<Location>` であり、呼び出し側で取り違えても型では検出できないため、名前付きの
/// フィールドで渡す。
#[derive(Debug, Clone, Copy)]
pub(super) struct VideoBoundaryCandidates {
    /// 再購読の開始時に Location Filter へ渡した開始位置
    pub(super) snapshot: Option<Location>,
    /// 再購読の完了後に読み直した最後の受信位置
    ///
    /// session 移行では旧 session の stream task を止めて切り替える直前、request stream 単位の
    /// 再発行では再発行の完了後に読み直した値である。
    pub(super) reread: Option<Location>,
}

/// 再購読のあとに映像へ適用する購読の境界の候補を選ぶ
///
/// GOAWAY または transport drain による再購読では、新しい `SUBSCRIBE_OK` の Largest Object を
/// 境界にしない。Largest Object は「publisher がそのメッセージを処理した時点で、その Track で
/// 最大の Location」であるため (draft-ietf-moq-transport-23 §3.1.4 (Largest Object))、移行中・
/// 再発行中に publish された Object を境界以下として捨ててしまう。境界は経路ごとに次の位置を
/// 使う。
///
/// - session 移行は、旧 session の stream task を止めて新しい data plane へ切り替える直前に
///   `last_received_locations` から読み直した値 (`reread`) を使う。再購読の開始時に
///   Location Filter へ渡したスナップショット (`snapshot`) を使うと、移行中に旧 session で
///   受信した Object を新しい購読の再送分として送出し直す
/// - request stream 単位の再発行は、再発行の前に取得した最後に受信した Location
///   (`snapshot`) を使う。`record_last_location` は Object の送出前に記録するため、再発行の
///   完了後に読み直した値を境界にすると、記録済みだがまだ送出していない Object を境界以下
///   として落とす競合がある
///
/// この選択は `VideoDeliveryOrder::advance_boundary` に渡され、境界は後退しない。記録が
/// 送出前に行われるため、切り替え直前に記録された Object が送出されないまま境界以下になる
/// 競合は残るが、対象は高々数 Object である。
///
/// draft 由来の仕様に依存する判断であり、将来変更される可能性がある。
pub(super) fn select_video_subscription_boundary(
    route: ResubscribeRoute,
    candidates: VideoBoundaryCandidates,
) -> Option<Location> {
    match route {
        ResubscribeRoute::SessionMigration => candidates.reread,
        ResubscribeRoute::RequestReissue => candidates.snapshot,
    }
}

/// track ごとに最後に受信した Object の Location
///
/// セッション移行では、再購読の Location Filter を「最後に届いた Object の位置」から
/// 始めることで、移行中に publish された Object の取りこぼしを抑える
/// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER
/// Parameter) Table 6 の Type 0x02 (Absolute Start))。Object は各 stream task が配送経路へ
/// 流すため、`Arc<Mutex<...>>` で共有し、配送のたびに最大値を記録する。
///
/// 記録するのは「配送経路へ流した Object」に限る。フィルタで落とした Object や payload を
/// 持たない Object は、再開位置として意味を持たないため記録しない。購読の境界以下として
/// 送出しなかった Object も、購読より前に publish された分を含むため再購読の開始位置として
/// 記録する。Group ID / Object ID は単調に増えるとは限らない (Group Order が降順の
/// publisher もいる) ため、単純な代入ではなく最大値を残す。`Location` の順序は
/// (group_id, object_id) の辞書順である (§8.2)。
///
/// draft 由来の仕様に依存する値であり、将来変更される可能性がある。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LastReceivedLocations {
    /// catalog track で最後に受信した Object の Location
    pub(super) catalog: Option<Location>,
    /// 映像 track で最後に受信した Object の Location
    pub(super) video: Option<Location>,
    /// 音声 track で最後に受信した Object の Location
    pub(super) audio: Option<Location>,
    /// SAP Type timeline track で最後に受信した Object の Location
    pub(super) sap_timeline: Option<Location>,
}

impl LastReceivedLocations {
    /// 指定した track 種別の最後の Location を返す
    pub(super) fn get(&self, kind: TrackKind) -> Option<Location> {
        match kind {
            TrackKind::Catalog => self.catalog,
            TrackKind::Video => self.video,
            TrackKind::Audio => self.audio,
            TrackKind::SapTimeline => self.sap_timeline,
            // 再生・録画に使わない Discard の購読は再開位置を使わない
            TrackKind::Discard => None,
        }
    }

    /// 受信した Object の Location を記録する
    ///
    /// 同じ track で既に記録した位置より新しい場合だけ更新する。
    pub(super) fn record(&mut self, kind: TrackKind, location: Location) {
        let slot = match kind {
            TrackKind::Catalog => &mut self.catalog,
            TrackKind::Video => &mut self.video,
            TrackKind::Audio => &mut self.audio,
            TrackKind::SapTimeline => &mut self.sap_timeline,
            // 購読の再開に使わない track は位置を記録しない
            TrackKind::Discard => return,
        };
        *slot = Some(match *slot {
            Some(current) => current.max(location),
            None => location,
        });
    }
}

/// track ごとの最後の Location を共有状態へ記録する
///
/// stream task と main ループの両方から呼ぶ。ロックは await をまたがない短い同期処理で
/// 完結するため `std::sync::Mutex` を使う (`AudioReceiveCatchUp` などと同じ方針)。
pub(super) fn record_last_location(
    last_locations: &std::sync::Mutex<LastReceivedLocations>,
    kind: TrackKind,
    location: Location,
) {
    last_locations
        .lock()
        .expect("last locations の lock が poison されていないこと")
        .record(kind, location);
}

/// 移行先の session で購読を張り直す
///
/// catalog は FILL_PARAMETERS 付き SUBSCRIBE で張り直す (draft-ietf-moq-msf-02 §5 (Catalog)
/// が catalog の取得に求める経路)。映像は SUBSCRIBE のあとに SUBSCRIBER_PRIORITY の
/// REQUEST_UPDATE を送る (起動時と同じ手順)。音声は SUBSCRIBE だけである。
/// 映像だけ、購読のあとに直近 Group の FETCH を発行する (起動時と同じ手順)。音声の明示
/// FETCH は発行しない。
///
/// `last_locations` は前の session で最後に受信した Object の位置である。映像 / 音声 /
/// SAP Type timeline はこれを Location Filter の Absolute Start (0x02) として SUBSCRIBE に
/// 載せ、移行中に publish された Object を取得し直す (draft-ietf-moq-transport-23 §3.3.1 / §9.19.9。
/// draft 由来の仕様であり将来変更されうる)。位置が分からない場合 (まだ 1 つも配送して
/// いない) はフィルタを載せず、起動時と同じ「購読後の live のみ」になる。
///
/// catalog だけは位置を使わない。catalog は「最新の完全なカタログと、それに続く delta」を
/// 状態へ適用し続ける必要があり (draft-ietf-moq-msf-02 §5 (Catalog))、移行中に更新が
/// 抜けた場合に delta だけを再開すると状態が壊れる。起動時と同じ Next Object の購読に
/// 戻し、移行後に publish される次のカタログ (独立カタログまたは delta) を受け直す。
/// 移行後の fill fetch stream は受信ループの stream task が catalog として適用する。
/// 起動時の `receive_catalog` だけが初期の fill を直接読む。
///
/// track alias は peer が SUBSCRIBE_OK で決めるため、起動時と同じ値になる保証はない。
/// 返った alias で `track_map` を更新するのは呼び出し側の責務である。
///
/// catalog の購読は `plan.catalog_namespace` が `None` の場合は張り直さない
/// (PUBLISH_DONE で catalog が恒久終了した場合は、最後の `catalog_state` を使う)。
///
/// catalog の MSF_COMPRESSION が未サポートの場合は Err を返す。移行の呼び出し側は
/// この失敗も他の購読失敗と同様に GOAWAY の期限まで再試行する。
pub(super) async fn resubscribe_tracks(
    client: &mut MoqtClient,
    plan: &ResubscribePlan,
    last_locations: &LastReceivedLocations,
) -> Result<Resubscribed> {
    let catalog = match &plan.catalog_namespace {
        Some(namespace) => {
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
            tracing::info!(
                "Resubscribed to catalog track: alias={}, request_id={}",
                sub.track_alias,
                sub.request_id,
            );
            Some(sub)
        }
        None => None,
    };

    let mut fetch_targets: HashMap<u64, FetchTarget> = HashMap::new();
    // FETCH の Request ID → 再発行に必要な指定。request stream の GOAWAY で同じ要求を
    // 発行し直せるようにする
    let mut fetch_requests: HashMap<u64, FetchRequestTarget> = HashMap::new();
    // catalog 購読の fill fetch stream をカタログとして適用するため、Request ID を登録する
    // (移行中に更新された catalog が fill の完全な catalog で届く)
    if let Some(sub) = &catalog {
        fetch_targets.insert(sub.request_id, FetchTarget::Catalog);
    }
    let video = match &plan.video {
        Some(target) => {
            let sub = target
                .subscribe(
                    client,
                    with_rendezvous_timeout(
                        video_subscribe_parameters(last_locations.get(TrackKind::Video)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            tracing::info!(
                "Resubscribed to video track: alias={}, request_id={}, filter_start={:?}",
                sub.track_alias,
                sub.request_id,
                last_locations.get(TrackKind::Video),
            );
            // 起動時と同じく SUBSCRIBER_PRIORITY を送る。C4M 認可トークンは購読時に
            // 選択したものを明示して渡す (draft-ietf-moq-msf-02 §11.5.3)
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
            // FETCH は購読の優先度を変えたあとに発行する。先に発行すると、FETCH 応答の
            // Object が既定の SUBSCRIBER_PRIORITY で届く
            // (draft-ietf-moq-transport-23 §9.19.7 (SUBSCRIBER PRIORITY Parameter) / §9.11)
            if let Some((request_id, request)) =
                fetch_recent_video_groups(client, target, sub.largest_object).await
            {
                fetch_targets.insert(request_id, FetchTarget::Video);
                fetch_requests.insert(request_id, request);
            }
            Some(sub)
        }
        None => None,
    };

    let audio = match &plan.audio {
        Some(target) => {
            let sub = target
                .subscribe(
                    client,
                    with_rendezvous_timeout(
                        audio_subscribe_parameters(last_locations.get(TrackKind::Audio)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            tracing::info!(
                "Resubscribed to audio track: alias={}, request_id={}, filter_start={:?}",
                sub.track_alias,
                sub.request_id,
                last_locations.get(TrackKind::Audio),
            );
            Some(sub)
        }
        None => None,
    };

    // SAP Type timeline は映像の補助情報であり、移行先で購読を張り直せなくても
    // 映像 / 音声の再生は止めない。失敗は警告に留めて購読なしで移行を続ける。
    let sap_timeline = match &plan.sap_timeline {
        Some(target) => {
            match target
                .subscribe(
                    client,
                    with_rendezvous_timeout(
                        audio_subscribe_parameters(last_locations.get(TrackKind::SapTimeline)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await
            {
                Ok(sub) => {
                    tracing::info!(
                        "Resubscribed to the SAP type timeline track: alias={}, request_id={}, filter_start={:?}",
                        sub.track_alias,
                        sub.request_id,
                        last_locations.get(TrackKind::SapTimeline),
                    );
                    Some(sub)
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to resubscribe to the SAP type timeline track; continuing without it: {e}"
                    );
                    None
                }
            }
        }
        None => None,
    };

    let catalog_compression = match &catalog {
        Some(sub) => catalog_track_compression(&sub.track_properties)?,
        None => None,
    };

    Ok(Resubscribed {
        catalog,
        catalog_compression,
        video,
        audio,
        sap_timeline,
        fetch_targets,
        fetch_requests,
    })
}

/// メディアの購読の track 種別を FETCH の配送先へ写す
///
/// `FetchTarget` を持つのは映像と catalog だけであり、音声は `None` になる (音声の明示
/// FETCH は発行しない)。再発行で同じ track の旧 Request ID を対応表から外すときに使う。
pub(super) fn fetch_target_of(kind: TrackKind) -> Option<FetchTarget> {
    match kind {
        TrackKind::Video => Some(FetchTarget::Video),
        TrackKind::Catalog => Some(FetchTarget::Catalog),
        TrackKind::Audio | TrackKind::SapTimeline | TrackKind::Discard => None,
    }
}

/// 購読した映像 track の直近 Group を FETCH で要求する
///
/// 音声の明示 FETCH は発行しない。音声は 1 Object = 1 Group で届き (draft-ietf-moq-loc-05
/// §4.1)、起動時の実測で明示 FETCH の起動・再生・録画への寄与が無かった。残る OpusHead の
/// 取得も再生に必須ではなく、録画は catalog の値で代替できる。映像だけを対象にすることは
/// 関数名 (`fetch_recent_video_groups`) で示す。
///
/// `largest` に Largest Object が無い場合は FETCH しない ([`plan_fetch_range`])。発行できたら
/// 「Request ID → 配送先」の対応表へ記録できるよう、Request ID と再発行に必要な指定
/// ([`FetchRequestTarget`]) を返す。FETCH_OK の受信時に記録するのではなく発行直後に
/// 記録するのは、応答 stream が FETCH_OK より先に届きうるためである。発行に失敗した場合
/// (Session が送信を拒否した場合を含む) は warn ログを残して live の購読を続ける
/// (FETCH は欠落した Group を埋めるための補助であり、live の受信を止める理由にはならない)。
///
/// peer が REQUEST_ERROR で拒否した場合は応答 stream が届かない。拒否は `MoqtClient::next_event`
/// の `SessionEvent::RequestErrorReceived` で届き、メインループがログに残して対応表から
/// 当該 Request ID を外す。live の購読は影響を受けない。
pub(super) async fn fetch_recent_video_groups(
    client: &mut MoqtClient,
    target: &SubscribeTarget,
    largest: Option<Location>,
) -> Option<(u64, FetchRequestTarget)> {
    let Some((start, end)) = plan_fetch_range(largest, FETCH_RECENT_GROUPS) else {
        tracing::info!(
            "Skipping FETCH for the video track: SUBSCRIBE_OK carried no Largest Object"
        );
        return None;
    };
    let parameters = fetch_range_parameters(start, end);
    match target.fetch(client, parameters.clone()).await {
        Ok(request_id) => {
            tracing::info!(
                "Sent FETCH for the recent groups: request_id={request_id}, \
                 start=({}, {}), end=({}, {})",
                start.group_id,
                start.object_id,
                end.group_id,
                end.object_id,
            );
            Some((
                request_id,
                FetchRequestTarget {
                    target: target.clone(),
                    parameters,
                },
            ))
        }
        Err(e) => {
            tracing::warn!("Failed to send FETCH for the video track: {e}");
            None
        }
    }
}

/// 音声だけを購読しているか
///
/// 映像トラックを購読しない構成 (catalog に無い、または `--no-video`) で音声だけが有効な
/// とき true である。音声の再生はこのときだけ到着基準の再生の遅れに下限を足し、目標の
/// 時刻を守らない並べ方にする (プレイヤーの `AudioPlayoutAssembly::set_audio_only`)。
pub(super) fn is_audio_only_subscription(subscribe_video: bool, subscribe_audio: bool) -> bool {
    subscribe_audio && !subscribe_video
}
