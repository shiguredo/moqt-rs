//! datagram 受信タスクと音声の datagram 配送

use super::*;

/// datagram 受信タスクが読む session の宛先
///
/// session 移行のたびに handle / data_plane / alias 表 / 世代が同時に変わるため、1 つの値と
/// して watch チャネルで受け渡す。別々に更新すると、旧 session の datagram を新しい表で
/// 解釈する窓ができる。
#[derive(Clone)]
pub(super) struct DatagramSession {
    /// datagram を受信する handle
    pub(super) handle: transport::StreamHandle,
    /// datagram を Session へ登録するための handle
    pub(super) data_plane: DataPlaneHandle,
    /// Track Alias から購読エントリを引く表 (session ごとに変わる)
    pub(super) track_map: std::sync::Arc<HashMap<u64, TrackSubscription>>,
    /// この session の世代 (Audio Config の検証状態の判定に使う)
    pub(super) generation: u64,
}

/// datagram 受信タスクが使う購読の状態
///
/// datagram で届く音声 Object の配送は、subgroup stream と同じデコーダ・Audio Config の
/// 検証状態・追いつき・購読境界を共有する。session 移行のたびに handle と alias 表が
/// 変わるため、それらは watch チャネルで受け取る。
/// datagram 受信タスクが使うメディアの現在値
///
/// handoff で Track Properties が変わると復号器・録画器・cmaf init が作り直される。
/// datagram タスクは共有状態から毎回読み直し、generation が変わったときだけ
/// cmaf の受信状態を作り直す。
#[derive(Clone)]
pub(super) struct DatagramMediaSnapshot {
    /// 音声デコーダ
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画器への送り口
    pub(super) recorder: Option<RecorderSender>,
    /// 音声の codec
    pub(super) audio_codec: Option<String>,
    /// 音声のサンプルレートとチャンネル数
    pub(super) audio_params: Option<(u32, u8)>,
    /// 映像の setup
    pub(super) video: Option<MediaTrackSetup>,
    /// 音声の setup
    pub(super) audio: Option<MediaTrackSetup>,
    /// 再初期化の世代
    pub(super) generation: u64,
}

pub(super) struct DatagramTaskContext {
    /// 音声デコーダ (購読で 1 つ共有する)
    pub(super) audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// handoff 後に読み直すメディアの共有状態
    pub(super) media: std::sync::Arc<std::sync::RwLock<DatagramMediaSnapshot>>,
    /// 最後に cmaf 受信状態を作り直した世代
    pub(super) media_generation: u64,
    /// Audio Config の処理を試みた session の世代 (購読で 1 つ共有する)
    pub(super) audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 音声の codec (catalog の値)
    pub(super) audio_codec: Option<String>,
    /// 録画先 (`--mp4` 指定時のみ)
    pub(super) recorder: Option<RecorderSender>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    pub(super) termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// デコード済み音声フレームの送り先
    pub(super) audio_tx: AudioFrameSender,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    pub(super) audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    pub(super) audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置 (再購読の Location Filter に使う)
    pub(super) last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    pub(super) audio_params: Option<(u32, u8)>,
    /// 購読している映像 track の packaging (未購読なら `None`)
    pub(super) video_packaging: Option<MsfPackaging>,
    /// 購読している音声 track の packaging (未購読なら `None`)
    pub(super) audio_packaging: Option<MsfPackaging>,
    /// 購読している音声 track が cmaf の `streamMapping=object` か
    pub(super) audio_object_mode: bool,
    /// cmaf packaging の音声 track の受信状態 (track の情報と初期化済み demuxer)
    ///
    /// datagram は購読と同時に届くため、track の demuxer を clone して受信タスクが所有する。
    /// `deliver_datagram` が `&mut` で更新する。
    pub(super) cmaf_audio: Option<CmafObjectReceiver>,
    /// 音声 track が対応外になったことを共有する状態
    pub(super) audio_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// cmaf の音声 track の prft の対応を共有する状態
    pub(super) cmaf_audio_prft: Option<Arc<CmafPrftState>>,
    /// 保護された cmaf の音声 track を復号する状態 (鍵が無ければ `None`)
    pub(super) cmaf_audio_decryption: Option<Arc<CencDecryption>>,
}

impl DatagramTaskContext {
    /// handoff 完了後に共有状態から最新のメディアを読み直す
    pub(super) fn refresh_media(&mut self) {
        let snapshot = self
            .media
            .read()
            .expect("datagram media lock must not be poisoned")
            .clone();
        self.audio_decoder = snapshot.audio_decoder;
        self.recorder = snapshot.recorder;
        self.audio_codec = snapshot.audio_codec;
        self.audio_params = snapshot.audio_params;
        self.video_packaging = snapshot.video.as_ref().map(|setup| setup.packaging);
        self.audio_packaging = snapshot.audio.as_ref().map(|setup| setup.packaging);
        self.audio_object_mode = snapshot
            .audio
            .as_ref()
            .is_some_and(MediaTrackSetup::is_audio_object_mode);
        if self.media_generation != snapshot.generation {
            self.media_generation = snapshot.generation;
            self.cmaf_audio = snapshot
                .audio
                .as_ref()
                .filter(|setup| setup.is_cmaf())
                .and_then(|setup| setup.init())
                .map(|track| CmafObjectReceiver::new(std::sync::Arc::clone(track)));
            self.audio_unsupported = snapshot
                .audio
                .as_ref()
                .and_then(|setup| setup.unsupported.clone());
            self.cmaf_audio_prft = snapshot
                .audio
                .as_ref()
                .and_then(|setup| setup.prft().cloned());
            self.cmaf_audio_decryption = snapshot
                .audio
                .as_ref()
                .and_then(|setup| setup.decryption.clone());
        }
    }
}

/// datagram を受信し、音声 Object を subgroup stream と同じ配送経路へ流す
///
/// OBJECT_DATAGRAM の type 分岐と wire の書式検証は Session が行う (`recv_datagram`)。
/// Session は payload をアプリへ返さないため、メディアとして使う Object はこのタスクで
/// decode する。
///
/// session 移行で handle / data_plane / alias 表を差し替えるときは、その 3 つと世代を
/// 1 つの値として watch チャネルで受け取る。別々に更新すると、旧 session の datagram を
/// 新しい表で解釈する窓ができるためである。タスクを起動し直さないのは、デコーダと
/// 配送経路の状態をそのまま引き継ぐためである。
pub(super) async fn run_datagram_task(
    mut context: DatagramTaskContext,
    mut session: tokio::sync::watch::Receiver<DatagramSession>,
) {
    // Audio Config の処理とデコードは subgroup stream と共有する。datagram の音声は
    // 購読した audio track でしか届かないため、catalog の値はここで確定できる
    // (audio track を購読していなければ audio_params は None だが、その場合
    //  track_map に Audio が入らないため配送経路には来ない)。
    // メディアとして扱えないトラックの datagram を 1 回だけ記録するための alias
    let mut unsupported_aliases: HashSet<u64> = HashSet::new();
    // LOCMAF の track の datagram を 1 回だけ記録するための alias
    let mut locmaf_aliases: HashSet<u64> = HashSet::new();
    // cmaf 音声の object モードで無視した datagram を 1 回だけ記録するための alias
    let mut cmaf_audio_object_mode_aliases: HashSet<u64> = HashSet::new();
    // 最初の datagram を受け取ったことを 1 回だけ記録する。届いていないのか、届いて
    // いるのに配送経路へ流れていないのかを切り分けるために出す
    let mut datagram_received = false;
    // 引き継ぎ待ちの新しい PUBLISH の datagram を activate まで保持する
    let mut deferred_datagrams: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut current = session.borrow_and_update().clone();
    // `recv_datagrams` は transport から datagram を取り出した後に await しないため
    // (`StreamHandle::recv_datagrams`)、select が `changed()` を選んで future を捨てても
    // 取り出し済みの datagram は失われない。新 session の datagram は新 handle 側に残る
    'receive: loop {
        let received = tokio::select! {
            received = current.handle.recv_datagrams() => received,
            changed = session.changed() => {
                if changed.is_err() {
                    // 送信側 (`run`) がこのタスクを abort する前に drop した場合に限り到達する。
                    // 受信タスクは `run` の終了時に abort されるため、通常はここへ来ない
                    break 'receive;
                }
                current = session.borrow_and_update().clone();
                tracing::info!("Datagram receive task switched to the migrated session");
                if !retry_deferred_datagrams(
                    &mut deferred_datagrams,
                    &current,
                    &mut context,
                    &mut unsupported_aliases,
                    &mut locmaf_aliases,
                    &mut cmaf_audio_object_mode_aliases,
                )
                .await
                {
                    break 'receive;
                }
                continue 'receive;
            }
        };
        let datagrams = match received {
            Ok(datagrams) => datagrams,
            Err(e) => {
                // セッション終了 (§6) と接続クローズは期待される終了であるため、
                // 異常 (warn) ではなく info に揃える
                if matches!(e, TransportError::ConnectionClosed) {
                    tracing::info!("Datagram receive error: {e}");
                } else {
                    tracing::warn!("Datagram receive error: {e}");
                }
                // 旧 session のエラーでタスクを終わらせない。GOAWAY の移行中に旧接続が
                // 閉じることは §9.2 が許容しており (timeout 前の close)、ここで終了すると
                // 移行後の datagram (音声) を受信する者が居なくなる。
                // 移行の通知 (watch の更新) を待って新しい session へ切り替える。
                // 送信側 (`run`) が drop された場合だけ終わる (run は終了時に abort する)
                if session.changed().await.is_err() {
                    break 'receive;
                }
                current = session.borrow_and_update().clone();
                tracing::info!(
                    "Datagram receive task switched to the migrated session after a receive error"
                );
                if !retry_deferred_datagrams(
                    &mut deferred_datagrams,
                    &current,
                    &mut context,
                    &mut unsupported_aliases,
                    &mut locmaf_aliases,
                    &mut cmaf_audio_object_mode_aliases,
                )
                .await
                {
                    break 'receive;
                }
                continue 'receive;
            }
        };
        if !datagram_received && !datagrams.is_empty() {
            datagram_received = true;
            tracing::info!(
                "Received the first datagram batch from the relay: count={}",
                datagrams.len()
            );
        }
        // 空のバッチのときだけ受信ループを休める。`recv_datagrams` は QUIC と QMux では
        // 1 件以上届くまで待つため、バッチがあるときの sleep はそのまま受信から再生までの
        // 遅延になる。WebTransport の `take_buffered_datagrams` はバッファが空でも即座に
        // 返りうるため、空のときだけ sleep して空回りを防ぐ
        let batch_len = datagrams.len();
        for raw in datagrams {
            if !deliver_datagram(
                &raw,
                &current,
                &mut context,
                &mut unsupported_aliases,
                &mut locmaf_aliases,
                &mut cmaf_audio_object_mode_aliases,
                &mut deferred_datagrams,
            )
            .await
            {
                break 'receive;
            }
        }
        if should_sleep_after_datagram_batch(batch_len) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

/// 引き継ぎ待ちで保留した datagram を、handoff の activate 後に配送し直す
///
/// まだ引き継ぎが完了していない datagram は `deliver_datagram` が再び待機バッファへ戻す。
async fn retry_deferred_datagrams(
    deferred: &mut Vec<(u64, Vec<u8>)>,
    session: &DatagramSession,
    context: &mut DatagramTaskContext,
    unsupported_aliases: &mut HashSet<u64>,
    locmaf_aliases: &mut HashSet<u64>,
    cmaf_audio_object_mode_aliases: &mut HashSet<u64>,
) -> bool {
    let buffered = std::mem::take(deferred);
    for (generation, raw) in buffered {
        // session が移行したら旧 session の待機 datagram は配送しない
        if generation != session.generation {
            continue;
        }
        if !deliver_datagram(
            &raw,
            session,
            context,
            unsupported_aliases,
            locmaf_aliases,
            cmaf_audio_object_mode_aliases,
            deferred,
        )
        .await
        {
            return false;
        }
    }
    true
}

/// datagram 1 つを Session へ渡し、音声 Object なら配送経路へ流す
///
/// 戻り値は受信ループを続けるかどうかである。`false` は LOC Properties の書式違反で
/// セッション終了を依頼したか、再生側が終了したことを表す。`unsupported_aliases` は、
/// メディアとして扱えない track の datagram を 1 回だけ記録するために使う。
/// `locmaf_aliases` は、LOCMAF の track の datagram を 1 回だけ記録するために使う。
pub(super) async fn deliver_datagram(
    raw: &[u8],
    session: &DatagramSession,
    context: &mut DatagramTaskContext,
    unsupported_aliases: &mut HashSet<u64>,
    locmaf_aliases: &mut HashSet<u64>,
    cmaf_audio_object_mode_aliases: &mut HashSet<u64>,
    deferred: &mut Vec<(u64, Vec<u8>)>,
) -> bool {
    context.refresh_media();
    // type 分岐は Session が行う。未知 type は
    // draft-ietf-moq-transport-23 §11 (Data Streams and Datagrams) に従いセッションクローズになる。
    // アプリ側で decode を代行せず raw を渡すのは、wire の検証順序と終了コードを
    // Session に一本化するためである (payload は改めて decode する)
    let acceptance = match session.data_plane.recv_datagram(raw) {
        Ok(acceptance) => acceptance,
        Err(e) => {
            // Session がセッションを閉じる経路である。close は main ループが送る
            tracing::warn!("Failed to process datagram: {e}");
            return true;
        }
    };
    // Padding Datagram と、フィルタを通過しなかった Object / キャンセル済み
    // subscription の Object はメディアとして扱わない
    // (draft-ietf-moq-transport-23 §3.1 (Subscriptions) / §11.5.2 (Padding Datagrams))
    let DatagramAcceptance::Object(TrackDataAcceptance::Accepted) = acceptance else {
        return true;
    };
    // 種別の判定には、この handle と同時に受け取った表を使う
    match plan_datagram(
        raw,
        &session.track_map,
        context.video_packaging,
        context.audio_packaging,
        context.audio_object_mode,
    ) {
        DatagramAction::DeliverAudio { datagram, payload } => {
            // session の世代は切り替えのたびに変わるため、配送のたびに作る
            let delivery = datagram_audio_delivery(context, session.generation);
            // デコーダは subscription で 1 つを共有する。stream task と同じく
            // デコードが終わるまでロックを保持する
            let mut decoder = match context.audio_decoder.as_ref() {
                Some(decoder) => Some(decoder.lock().await),
                None => None,
            };
            // 移行後の再購読で使う「最後に受信した位置」を記録する
            let location = datagram_object_location(&datagram);
            record_last_location(&context.last_received_locations, TrackKind::Audio, location);
            delivery
                .deliver_slice(
                    Some(location),
                    datagram.properties_data.as_deref(),
                    payload,
                    decoder.as_deref_mut(),
                )
                .await
        }
        // 映像とカタログの datagram は本 example では扱わない。LOC の映像は
        // 1 group = 1 unidirectional stream で配送され (draft-ietf-moq-loc-05 §4.2)、
        // moq-pub も datagram では送らない
        DatagramAction::Unsupported { track_alias } => {
            if unsupported_aliases.insert(track_alias) {
                tracing::warn!(
                    "Ignoring media delivered as a datagram on an unsupported track: alias={track_alias}"
                );
            }
            true
        }
        DatagramAction::Locmaf { track_alias } => {
            if locmaf_aliases.insert(track_alias) {
                tracing::warn!(
                    "Ignoring a LOCMAF object delivered as a datagram: LOCMAF requires stream delivery (alias={track_alias})"
                );
            }
            true
        }
        DatagramAction::CmafAudio { datagram, payload } => {
            // 受信状態をいったん取り出す。音声の配送状態 (`AudioDelivery`) は他の
            // フィールドを借用するため、`context` の可変借用と同時には持てない
            let Some(mut receiver) = context.cmaf_audio.take() else {
                return true;
            };
            let unsupported = context.audio_unsupported.as_deref();
            let prft = context
                .cmaf_audio_prft
                .as_deref()
                .expect("the cmaf audio track carries the prft state");
            let mut decoder = match context.audio_decoder.as_ref() {
                Some(decoder) => Some(decoder.lock().await),
                None => None,
            };
            // 移行後の再購読で使う「最後に受信した位置」を記録する
            let location = datagram_object_location(&datagram);
            record_last_location(&context.last_received_locations, TrackKind::Audio, location);
            let delivery = AudioDelivery {
                audio_tx: &context.audio_tx,
                audio_config_validated_generation: &context.audio_config_validated_generation,
                session_generation: session.generation,
                codec: context
                    .audio_codec
                    .as_deref()
                    .map_or(AudioCodecKind::Other, AudioCodecKind::from_codec),
                catalog_sample_rate: context
                    .audio_params
                    .map_or(0, |(sample_rate, _)| sample_rate),
                catalog_channels: context.audio_params.map_or(0, |(_, channels)| channels),
                recorder: context.recorder.as_ref(),
                termination_tx: &context.termination_tx,
                catch_up: context.audio_catch_up.as_ref(),
                delivery_order: context.audio_delivery_order.as_ref(),
            };
            // CMAF 音声 datagram は draft-ietf-moq-cmsf-02 §3.5 でこの版の配送が定義されない
            // 互換経路である。ドラフト改定で扱いが変わる可能性がある。payload を
            // Bytes にして accept_object_bytes へ渡す。
            let delivered = deliver_cmaf_audio_object(
                location,
                &Bytes::copy_from_slice(payload),
                CmafAudioReceiver {
                    receiver: &mut receiver,
                    unsupported,
                    prft,
                    decryption: context.cmaf_audio_decryption.as_deref(),
                },
                &delivery,
                decoder.as_deref_mut(),
            )
            .await;
            context.cmaf_audio = Some(receiver);
            delivered
        }
        DatagramAction::CmafAudioObjectMode { track_alias } => {
            if cmaf_audio_object_mode_aliases.insert(track_alias) {
                tracing::warn!(
                    "Ignoring a cmaf audio object delivered as a datagram while streamMapping=object (alias={track_alias})"
                );
            }
            true
        }
        DatagramAction::Defer { track_alias } => {
            tracing::info!(
                "Deferring a datagram for the pending PUBLISH handoff: alias={track_alias}"
            );
            deferred.push((session.generation, raw.to_vec()));
            true
        }
        DatagramAction::Ignore => true,
    }
}

/// datagram 経路の音声配送状態を組み立てる
///
/// LOC の音声と cmaf の音声で同じ状態を共有する。session の世代は切り替えのたびに変わる
/// ため、配送のたびに作る。
pub(super) fn datagram_audio_delivery<'a>(
    context: &'a DatagramTaskContext,
    session_generation: u64,
) -> AudioDelivery<'a> {
    AudioDelivery {
        audio_tx: &context.audio_tx,
        audio_config_validated_generation: &context.audio_config_validated_generation,
        session_generation,
        codec: context
            .audio_codec
            .as_deref()
            .map_or(AudioCodecKind::Other, AudioCodecKind::from_codec),
        catalog_sample_rate: context
            .audio_params
            .map_or(0, |(sample_rate, _)| sample_rate),
        catalog_channels: context.audio_params.map_or(0, |(_, channels)| channels),
        recorder: context.recorder.as_ref(),
        termination_tx: &context.termination_tx,
        catch_up: context.audio_catch_up.as_ref(),
        delivery_order: context.audio_delivery_order.as_ref(),
    }
}
