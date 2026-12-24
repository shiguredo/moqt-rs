//! 受信側の配送状態と音声配送 (配送順と購読境界の判定は library の `msf::delivery_order`)

use super::*;
use moq_codec::emsg::{EventMessage, EventMessagePresentationTime};

/// デコード済み映像フレームの送り先
pub(super) struct FrameSink<'a> {
    pub(super) frame_tx: &'a std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// 表示待ちのフレーム数 (受信側が増やし、表示側が減らす)
    pub(super) display_backlog: &'a std::sync::atomic::AtomicI64,
}

/// 映像の購読境界以下として送出しなかった Object の累計が、前回のログから増えていれば info で出す
///
/// 累計が増えたときだけ info に出す。`previous` は前回ログを出した時点の累計で、増えていない
/// ときは更新しない (同じ内容を出し続けてログを埋もれさせないため)。累計の意味は
/// [`VideoDeliveryOrder::before_boundary_objects`] を参照。
pub(super) fn log_video_boundary_counter(previous: &mut u64, current: u64) {
    if current == *previous {
        return;
    }
    tracing::info!("Video delivery counters: before_boundary={current}");
    *previous = current;
}

/// 音声配送の累計が前回のログから増えていれば info で出す
///
/// 落とした Object の内訳は原因の切り分けに使う。1 件ごとの debug ログは既定の RUST_LOG では
/// 消えるため、累計が増えたときだけ info に出す。`previous` は前回ログを出した時点の累計で、
/// 増えていないときは更新しない (同じ内容を出し続けてログを埋もれさせないため)。
pub(super) fn log_audio_delivery_counters(
    previous: &mut AudioDeliveryCounters,
    current: AudioDeliveryCounters,
) {
    if current == *previous {
        return;
    }
    tracing::info!(
        "Audio delivery counters: duplicated={}, stale={}, before_boundary={}",
        current.duplicate_objects,
        current.stale_objects,
        current.before_boundary_objects,
    );
    *previous = current;
}

/// cmaf の Event Message Box (`emsg`) の内容を 1 イベント 1 回 info ログへ出す
///
/// `message_data` の内容はログに出さず、長さだけを出す。`scheme_id_uri` と `value` は
/// 制御文字を含み得るため Debug 表記で出す。Track 種別は `"video"` または `"audio"` を
/// 渡す。Group ID と Object ID はイベントを運んだ media Object の位置である。
pub(super) fn log_cmaf_event_messages(
    track_kind: &str,
    location: Location,
    event_messages: &[EventMessage],
) {
    for message in event_messages {
        let (presentation_time_kind, presentation_time) = match message.presentation_time {
            EventMessagePresentationTime::Delta(delta) => ("delta", u64::from(delta)),
            EventMessagePresentationTime::Absolute(time) => ("absolute", time),
        };
        tracing::info!(
            "Received a cmaf event message (track={}, group_id={}, object_id={}, scheme_id_uri={:?}, value={:?}, timescale={}, presentation_time_kind={}, presentation_time={}, id={}, message_data_len={})",
            track_kind,
            location.group_id,
            location.object_id,
            message.scheme_id_uri,
            message.value,
            message.timescale,
            presentation_time_kind,
            presentation_time,
            message.id,
            message.message_data.len(),
        );
    }
}

/// datagram で届いた音声 Object の位置
///
/// OBJECT_DATAGRAM のヘッダが位置を持つ (draft-ietf-moq-transport-23 §11.2.1)。
pub(super) fn datagram_object_location(datagram: &ObjectDatagram) -> Location {
    Location {
        group_id: datagram.group_id,
        object_id: datagram.object_id,
    }
}

/// subgroup stream で届いた音声 Object の位置
///
/// Group ID は Subgroup Header が持ち (draft-ietf-moq-transport-23 §11.3.1)、Object ID は
/// Subgroup 内のデルタが解決済みの値を使う。呼び出し側が別の Group ID を渡せないよう、
/// Header そのものを受け取る。
pub(super) fn subgroup_object_location(
    header: &SubgroupHeader,
    object: &DecodedSubgroupObject,
) -> Location {
    Location {
        group_id: header.group_id,
        object_id: object.object_id,
    }
}

/// 音声 Object を再生経路へ流すための共有状態
///
/// 音声 Object は subgroup stream と datagram の両方で届く (draft-ietf-moq-loc-05 §4.1)。
/// 経路に依存しない値をここへまとめ、重複の判定 → 購読境界の判定 → 録画 → Audio Config の
/// 検証 → 送出順の判定 → デコード → catch-up の観測 → デコード済みフレームの送出という順序が
/// 経路ごとに食い違わないようにする。重複と境界以下は Audio Config の検証だけを行い、復号・
/// 送出、録画、catch-up の観測をしない。
pub(super) struct AudioDelivery<'a> {
    /// デコード済み音声フレームの送り先
    pub(super) audio_tx: &'a AudioFrameSender,
    /// Audio Config の処理 (Opus はここで検証し、AAC は録画器が解釈する) を試みた
    /// session の世代
    /// (購読で 1 つ共有する)
    ///
    /// 移行のたびに main ループが session の世代を進める。自分が読む session の世代が
    /// これより新しければ、その session で最初に届いた Audio Config として処理する。
    pub(super) audio_config_validated_generation: &'a std::sync::atomic::AtomicU64,
    /// この配送経路が読む session の世代
    pub(super) session_generation: u64,
    /// catalog の codec 種別 (Audio Config の中身は codec 依存のため)
    pub(super) codec: AudioCodecKind,
    /// catalog が宣言したサンプルレート (Audio Config の検証に使う)
    pub(super) catalog_sample_rate: u32,
    /// catalog が宣言したチャンネル数 (Audio Config の検証に使う)
    pub(super) catalog_channels: u8,
    /// 録画先 (`--mp4` 指定時のみ)
    pub(super) recorder: Option<&'a RecorderSender>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    pub(super) termination_tx: &'a tokio::sync::mpsc::Sender<SessionError>,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    ///
    /// 復号器の中に溜まった音で遅れが固定されたら、復号器を作り直して live へ戻す。
    /// 状態はストリーム経路と datagram 経路で共有する。
    pub(super) catch_up: &'a std::sync::Mutex<AudioReceiveCatchUp>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    ///
    /// 購読より前に publish された Group は relay の replay で届きうる。`SUBSCRIBE_OK` の
    /// Largest Object 以下の音声は送出も録画も復号もしない (境界の位置の Object が live と
    /// replay の両方で届いても二重にならない)。同じ識別子の Object の 2 回目 (datagram の
    /// 冗長化による copy) も落とす。境界より後でも、送出済みの位置より古い音声は復号・
    /// 送出しない。位置を比較できないときだけ TIMESTAMP を使う。この判定は datagram 経路と
    /// subgroup stream 経路で共有する。
    pub(super) delivery_order: &'a std::sync::Mutex<AudioDeliveryOrder>,
}

/// LOCMAF の音声 sample 1 つの送出結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocmafSampleDelivery {
    /// 送出した
    Delivered,
    /// 復号に失敗したため、この Object の残りの sample を処理しない
    DecryptionFailed,
    /// 送出先が閉じた
    Closed,
}

/// この Audio Config を処理すべきか
///
/// 処理を試みた session の世代を単調非減少に記録し、自分の session の世代がそれより新しければ
/// true を返す。`fetch_max` は更新前の値を返すため、移行前の session の Object が後から
/// 届いても、移行後の session の記録を巻き戻さない。
pub(super) fn claim_audio_config_generation(
    audio_config_validated_generation: &std::sync::atomic::AtomicU64,
    session_generation: u64,
) -> bool {
    audio_config_validated_generation.fetch_max(session_generation, Ordering::AcqRel)
        < session_generation
}

/// 音声 Object の payload 表現
///
/// `Bytes` は受信バッファの範囲を共有し、スライスは datagram の一時バッファを借用する。
/// 録画とログはスライスを使い、復号は入力の表現に応じてコピーを避ける。
#[derive(Debug, Clone, Copy)]
enum AudioPayload<'a> {
    /// `Bytes` の範囲を共有する payload
    Bytes(&'a Bytes),
    /// datagram などから借用した payload
    Slice(&'a [u8]),
}

impl<'a> AudioPayload<'a> {
    /// 録画とログに使うスライスを返す
    fn as_slice(self) -> &'a [u8] {
        match self {
            Self::Bytes(payload) => payload.as_ref(),
            Self::Slice(payload) => payload,
        }
    }
}

impl AudioDelivery<'_> {
    /// `Bytes` で受け取った音声 Object 1 つを再生経路へ流す
    ///
    /// `location` は Object の位置であり、購読の境界と比べて
    /// 購読より前に publish された音声を落とす。位置が分からない場合は境界と比べられないため
    /// live として扱う。直近に届いた Object と同じ識別子であれば (publisher が datagram を
    /// 冗長化して送った 2 回目)、購読の境界と比べる前に捨てる。
    ///
    /// `decoder` が `None` のとき (再生しない指定、デコーダを生成できないとき) は
    /// 録画だけを行う (購読の境界以下は Audio Config の検証だけを行い、録画も復号もしない)。
    /// 返り値は呼び出し側が処理を継続してよいかどうかで、`false` は LOC Properties の書式違反で
    /// セッション終了を依頼したか、デコード済みフレームの送り先が閉じたことを表す。malformed
    /// Track (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1
    /// (Malformed Tracks) 条件 9) はセッション終了を依頼せず、この Object だけを捨てて `true`
    /// を返す ([`skip_object_on_properties_error`])。
    ///
    /// Properties の書式違反は「配送する Object」だけを対象にする。フィルタ不通過などで
    /// 配送しない Object は呼び出し側がこの関数を呼ばない。
    ///
    /// 復号の出力を観測するときは、受信の入口の入力の遅れ (Object の到着 − LOC TIMESTAMP) も
    /// 渡す。判定は、出力の遅れから入力の遅れを引いた「復号が足している遅れ」で行う
    /// ([`shiguredo_moqt::playout::catch_up`] を参照)。
    pub(super) async fn deliver_bytes(
        &self,
        location: Option<Location>,
        properties_bytes: Option<&[u8]>,
        payload: &Bytes,
        decoder: Option<&mut AudioDecoder>,
    ) -> bool {
        self.deliver_inner(
            location,
            properties_bytes,
            AudioPayload::Bytes(payload),
            decoder,
        )
        .await
    }

    /// スライスで受け取った音声 Object 1 つを再生経路へ流す
    ///
    /// datagram の payload を `Bytes` へ写さずに配送する経路で使う。
    pub(super) async fn deliver(
        &self,
        location: Option<Location>,
        properties_bytes: Option<&[u8]>,
        payload: &[u8],
        decoder: Option<&mut AudioDecoder>,
    ) -> bool {
        self.deliver_inner(
            location,
            properties_bytes,
            AudioPayload::Slice(payload),
            decoder,
        )
        .await
    }

    async fn deliver_inner(
        &self,
        location: Option<Location>,
        properties_bytes: Option<&[u8]>,
        payload: AudioPayload<'_>,
        decoder: Option<&mut AudioDecoder>,
    ) -> bool {
        let payload_slice = payload.as_slice();
        // 書式違反は配送の有無や検証済み世代に関わらず毎 Object で検出するため、
        // ここでは常に抽出する (検証は下の世代判定で session ごとに 1 回に絞る)
        let audio_config = match extract_audio_config(properties_bytes) {
            Ok(config) => config,
            Err(e) => return skip_object_on_properties_error(self.termination_tx, &e),
        };
        let (timestamp, timescale) = match extract_timestamp_timescale(properties_bytes) {
            Ok(ts) => ts,
            Err(e) => return skip_object_on_properties_error(self.termination_tx, &e),
        };
        // TIMESTAMP の種類を求める。壁時計の TIMESTAMP を持つ音だけが、受信側の時間軸へ
        // 観測して表示時刻を決められる (TIMESCALE を持つ音はメディア時刻である)
        let timestamp_kind = shiguredo_moqt::loc::timestamp_kind(timestamp, timescale);
        // 重複の判定と購読の境界の判定は録画より前に行う。境界以下の音声は購読より前に
        // publish された分であり、送出も録画も復号もしない (境界の位置の Object が live と
        // relay の replay の両方で届いても、どちらもここで落ちるため二重にならない)。
        // Audio Config の検証だけは Properties から行うため、この時点では return しない。
        //
        // 同じ識別子の Object を publisher が複数回送ることがある (datagram は再送されない
        // ため、RFC 9221 §3)。2 回目はここで捨て、録画、Audio Config の検証、復号、送出へ
        // 渡さない。覚えるのは最初の 1 回だけで、重複した到着では窓を変えない
        let (duplicate, before_boundary, boundary) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let duplicate = delivery_order.is_duplicate(location);
            // 重複は境界と比べる前に落とすため、重複した Object で境界以下の累計を二重に
            // 数えない (累計は「落とした理由」の内訳として読む)
            let before_boundary = !duplicate && delivery_order.is_before_boundary(location);
            (duplicate, before_boundary, delivery_order.boundary())
        };
        if duplicate {
            // 同じ Object の 2 回目は直後に届くため warn にはしない
            tracing::debug!("Skipping a duplicated audio object: location={location:?}");
            return true;
        }
        if before_boundary {
            // 購読のたびに数 Object 出るため warn にはしない
            tracing::debug!(
                "Skipping an audio object before the subscription boundary: \
                 location={location:?}, boundary={boundary:?}"
            );
        } else if let Some(recorder) = self.recorder {
            record_audio_object(
                recorder,
                timestamp,
                timescale,
                audio_config.as_deref(),
                self.codec,
                payload_slice,
            );
        }
        // Audio Config を含む Object を受信した session ごとに、最初の 1 回だけ
        // 処理する (途中参加で Audio Config を受信しない場合はスキップされる)。subgroup stream と
        // datagram のどちらで届いても 1 回で済むよう、状態は購読で共有する。
        // 処理済みの世代と自分の session の世代を比べるため、移行前の session の Object が
        // 後から届いても、移行後の session の処理状態を巻き戻さない。
        if let Some(config_bytes) = audio_config.as_deref()
            && claim_audio_config_generation(
                self.audio_config_validated_generation,
                self.session_generation,
            )
        {
            match self.codec {
                AudioCodecKind::Opus => {
                    match shiguredo_moqt::loc::audio_config::OpusHead::parse(config_bytes) {
                        Some(head) => {
                            for warning in validate_audio_config(
                                &head,
                                self.catalog_sample_rate,
                                self.catalog_channels,
                            ) {
                                tracing::warn!("{warning}");
                            }
                        }
                        None => {
                            tracing::warn!(
                                "Failed to parse Audio Config (OpusHead): len={}, head={:02x?}",
                                config_bytes.len(),
                                &config_bytes[..config_bytes.len().min(8)],
                            );
                        }
                    }
                }
                AudioCodecKind::Aac => {
                    // AAC (mp4a.*) の Audio Config は AudioSpecificConfig であり、OpusHead とは
                    // 別の形式である。録画の sample entry は録画器が Audio Config から構築し、
                    // 再生のデコーダは catalog のサンプルレートとチャンネル数で構成する
                    tracing::debug!(
                        "Audio Config (AudioSpecificConfig) is used for MP4 recording: len={}",
                        config_bytes.len(),
                    );
                }
                AudioCodecKind::Other => {
                    tracing::debug!(
                        "Audio Config is not interpreted for codecs other than opus and aac: len={}",
                        config_bytes.len(),
                    );
                }
            }
        }
        if before_boundary {
            // 境界以下の音声は復号しない。復号器は datagram と subgroup stream で 1 つを
            // 共有しており、live の音声を復号したあとに古い音声で状態を進めると、次に
            // 届く live の音声が不連続になるためである (Audio Config は Properties から検証
            // できるため、復号しなくても適用は落ちない)。送出も録画もしない。catch-up の観測へも
            // 渡さない (古い TIMESTAMP で遅れが跳ね、復号器が作り直される)
            return true;
        }
        let Some(decoder) = decoder else {
            return true;
        };
        let pts_us = shiguredo_moqt::loc::timestamp_us(timestamp, timescale);
        // 遅着した古い音声で復号器の状態を進めると、次の音声が不連続になるため、復号前に
        // 順序を判定する。配信時計の補正と遅着を区別するため、分かる限り Object の位置を使う。
        // ロックは await をまたがない (判定だけの同期処理)。
        let (admission, previous_location, previous_pts_us) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let previous_location = delivery_order.last_location();
            let previous_pts_us = delivery_order.last_pts_us();
            (
                delivery_order.admit(location, pts_us),
                previous_location,
                previous_pts_us,
            )
        };
        if admission == AudioDeliveryAdmission::Stale {
            // 境界より後の live の音声が並び替わって届いた場合である (draft-ietf-moq-transport-23
            // §2.2 (Subgroups) / §2.3.1 (Group IDs))。購読より前に publish された音声は
            // 境界の判定で既に落ちている。異常ではないため warn にはしない
            tracing::debug!(
                "Skipping an audio object that is older than the delivered frame: \
                 location={location:?}, last_location={previous_location:?}, \
                 pts_us={pts_us:?}, last_pts_us={previous_pts_us:?}"
            );
            return true;
        }
        // 受信の入口で測った入力の遅れを求めるため、復号へ渡す直前の到着の壁時計を残す。
        // 復号は入力と 1 対 1 で対応するため (Opus は同期、AAC は専用スレッドの完了待ち)、
        // この観測はそのまま復号の出力の観測と対応する
        let arrival_us = crate::wall_clock_us();
        let pcm = match &payload {
            AudioPayload::Bytes(payload) => decoder.decode_bytes(payload).await,
            AudioPayload::Slice(payload) => decoder.decode(payload).await,
        };
        let pcm = match pcm {
            Ok(pcm) => pcm,
            Err(e) => {
                tracing::warn!(
                    "Audio decode error: {e}, payload_len={}",
                    payload_slice.len()
                );
                return true;
            }
        };
        // 復号の出力が揃った時点で 2 つの時計を読む。壁時計は A/V の観測に使い、
        // 単調時計は再生予約までの待ち時間に使う。プレイヤー側の滞留を A/V の学習に混ぜない。
        let decoded_at = Instant::now();
        let decoded_us = crate::wall_clock_us();
        // サンプルレートとチャンネル数はデコーダの出力を使う。AAC は AudioToolbox の出力が
        // ステレオ固定で catalog の channelConfig と食い違うことがあるが、そのまま再生を
        // 継続する (validate_audio_config の警告と同じ方針)
        let sample_rate = decoder.sample_rate();
        let channels = decoder.channels();
        // 復号の出力が送られた TIMESTAMP からどれだけ遅れて出てきたかを観測する。復号器の
        // 中に溜まった音で遅れが固定されたら、復号器を作り直して live へ戻す。壁時計の
        // TIMESTAMP を持つ音でだけ、受信の入口の入力の遅れ (Object の到着 − TIMESTAMP) を
        // 測って渡す。判定は、出力の遅れから入力の遅れを引いた「復号が足している遅れ」で
        // 行うため、経路が遅いだけの状態では作り直さない
        if let Some(pts_us) = pts_us {
            let now_us = crate::wall_clock_us();
            let lag_us = now_us.saturating_sub(pts_us);
            // 壁時計の TIMESTAMP を持つ音だけ、受信の入口の入力の遅れを測る
            let input_lag_us =
                receive_input_lag_us(loc_wall_clock_us(timestamp, timescale, pts_us), arrival_us);
            // 端末間遅延 (publisher が載せた壁時計の TIMESTAMP から受信まで) を 5 秒に
            // 1 回 debug で出す。relay が peer 窓のぶんだけ送信バッファへデータを溜めて
            // いるとこの値が伸びるため、受信側が広告する窓の大きさの影響を見る診断である。
            // TIMESTAMP が壁時計でない音では測れない (input_lag_us が None)
            if let Some(lag_us) = input_lag_us {
                log_audio_end_to_end_lag(arrival_us, lag_us);
            }
            // ロックは await をまたがない (観測と判定だけの同期処理)
            let (decision, stats) = {
                let mut catch_up = self
                    .catch_up
                    .lock()
                    .expect("audio catch up の lock が poison されていないこと");
                let decision = catch_up.observe(AudioReceiveCatchUpObservation {
                    now_us,
                    lag_us,
                    input_lag_us,
                    duration_us: pcm_duration_us(pcm.len(), usize::from(channels), sample_rate),
                    timestamp_us: pts_us,
                });
                (decision, catch_up.snapshot())
            };
            if decision.rebuild_decoder {
                tracing::info!(
                    "Rebuilding the audio decoder to catch up (lag {}ms, input_lag {}ms, decode_lag {}ms, starts {})",
                    lag_us / 1_000,
                    optional_ms_log(stats.input_lag_ms),
                    optional_ms_log(stats.decode_lag_ms),
                    stats.catch_up_starts,
                );
                if let Err(e) = decoder.reset() {
                    tracing::warn!("Failed to rebuild the audio decoder: {e}");
                }
            }
        }
        let frame = DecodedAudioFrame {
            pcm,
            sample_rate,
            channels,
            location,
            pts_us: pts_us.unwrap_or(0),
            arrival_us,
            decoded_us,
            timestamp_kind,
        };
        self.audio_tx.send(frame, decoded_at)
    }

    /// LOCMAF の音声 Object 1 つを sample 単位で再生経路へ流す
    ///
    /// draft-einarsson-moq-locmaf-02 §7 / §9 / §15: Object を CMAF chunk に戻して demux した
    /// sample を 1 sample ずつ復号・送出・録画する。重複と購読境界の判定は Object 単位で
    /// 行い、規則は LOC 経路 ([`Self::deliver`]) と同じである。
    ///
    /// cmaf の音声も、分割と検証を終えた sample 列をこの関数へ渡す (CMSF-02 §3.3)。
    /// prft で壁時計の時刻が付いた sample は、換算した時刻を PTS とし、Object の到着から
    /// 入力の遅れを測って catch-up の観測と端末間遅延のログへ渡す。壁時計の時刻を持たない
    /// LOCMAF の sample は、従来どおり遅れを観測せずメディア時刻として扱う。
    ///
    /// 音声の OpusHead の catalog との整合は、CMAF Header の dOps から作った OpusHead を
    /// 使って起動時に検証済みである。ここでは Properties を持たない Object をそのまま
    /// 復号する。
    ///
    /// CENC で保護された track の sample は、`decryption` があるときだけ復号してから
    /// デコーダへ渡す ([`CencDecryption`] を参照)。録画には暗号化された sample をそのまま
    /// 渡すため、復号したデータで [`LocmafSample`] を書き換えない。復号に失敗した track は
    /// 復号不可として記録し、以後は録画だけを続ける (ログは track ごとに 1 回)。
    ///
    /// 戻り値は呼び出し側が処理を継続してよいかどうかである (`false` は送出先が閉じた
    /// ことを表す)。
    pub(super) async fn deliver_locmaf_object(
        &self,
        location: Location,
        samples: &[LocmafSample],
        timescale: u32,
        decoder: Option<&mut AudioDecoder>,
        decryption: Option<&CencDecryption>,
    ) -> bool {
        self.deliver_locmaf_object_with_events(
            location,
            samples,
            &[],
            timescale,
            decoder,
            decryption,
        )
        .await
    }

    /// Event Message のログも行う [`Self::deliver_locmaf_object`]
    ///
    /// cmaf の音声 Object は Event Message Box (`emsg`) を運ぶことがある。重複や購読境界
    /// 以下として落とした Object ではログを出さず、受け付けた Object についてだけ
    /// [`log_cmaf_event_messages`] を呼ぶ。LOCMAF の音声は `emsg` を運ばないため、空の
    /// slice を渡す。
    pub(super) async fn deliver_locmaf_object_with_events(
        &self,
        location: Location,
        samples: &[LocmafSample],
        event_messages: &[EventMessage],
        timescale: u32,
        decoder: Option<&mut AudioDecoder>,
        decryption: Option<&CencDecryption>,
    ) -> bool {
        let (duplicate, before_boundary, boundary) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let duplicate = delivery_order.is_duplicate(Some(location));
            let before_boundary = !duplicate && delivery_order.is_before_boundary(Some(location));
            (duplicate, before_boundary, delivery_order.boundary())
        };
        if duplicate {
            tracing::debug!("Skipping a duplicated LOCMAF audio object: location={location:?}");
            return true;
        }
        if before_boundary {
            tracing::debug!(
                "Skipping a LOCMAF audio object before the subscription boundary: location={location:?}, boundary={boundary:?}"
            );
            return true;
        }

        // 録画は復号の可否に関わらず行う
        if let Some(recorder) = self.recorder {
            record_cmaf_audio_samples(recorder, samples, timescale);
        }
        // 復号に失敗した track は以後の sample を復号しない (録画だけを続ける)
        if decryption.is_some_and(CencDecryption::is_failed) {
            log_cmaf_event_messages("audio", location, event_messages);
            return true;
        }
        let Some(decoder) = decoder else {
            log_cmaf_event_messages("audio", location, event_messages);
            return true;
        };
        let Some(first) = samples.first() else {
            log_cmaf_event_messages("audio", location, event_messages);
            return true;
        };
        // prft で壁時計の時刻が付いた sample は、換算した時刻を PTS として使う
        let first_pts_us = audio_sample_pts_us(first, timescale);
        let (admission, previous_location, previous_pts_us) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let previous_location = delivery_order.last_location();
            let previous_pts_us = delivery_order.last_pts_us();
            (
                delivery_order.admit(Some(location), Some(first_pts_us)),
                previous_location,
                previous_pts_us,
            )
        };
        if admission == AudioDeliveryAdmission::Stale {
            tracing::debug!(
                "Skipping a LOCMAF audio object that is older than the delivered frame: location={location:?}, last_location={previous_location:?}, pts_us={first_pts_us}, last_pts_us={previous_pts_us:?}"
            );
            return true;
        }

        log_cmaf_event_messages("audio", location, event_messages);
        // 到着は Object 単位の時刻を使い、複数 sample の Object では同じ値を使う
        let object_arrival_us = crate::wall_clock_us();
        for sample in samples {
            match self
                .deliver_locmaf_sample(
                    location,
                    sample,
                    timescale,
                    decoder,
                    decryption,
                    object_arrival_us,
                )
                .await
            {
                LocmafSampleDelivery::Delivered => {}
                // 復号に失敗した track は以後の sample を復号しないため、この Object の
                // 残りを打ち切って録画だけを続ける
                LocmafSampleDelivery::DecryptionFailed => return true,
                LocmafSampleDelivery::Closed => return false,
            }
        }
        true
    }

    /// LOCMAF の音声 sample 1 つを復号してデコードし、再生経路へ送る
    ///
    /// 保護された sample は復号してからデコーダへ渡す。復号に失敗した track は
    /// [`CencDecryption::mark_failed`] で記録し、以後の sample を復号しない。
    pub(super) async fn deliver_locmaf_sample(
        &self,
        location: Location,
        sample: &LocmafSample,
        timescale: u32,
        decoder: &mut AudioDecoder,
        decryption: Option<&CencDecryption>,
        object_arrival_us: i64,
    ) -> LocmafSampleDelivery {
        let decrypted = match decrypt_sample_for_decoder(decryption, sample) {
            Ok(decrypted) => decrypted,
            Err(e) => {
                log_decryption_failure(decryption, "audio", &e);
                return LocmafSampleDelivery::DecryptionFailed;
            }
        };
        let pts_us = audio_sample_pts_us(sample, timescale);
        let timestamp_kind = match sample.wall_clock_us {
            Some(_) => TimestampKind::WallClock,
            None => TimestampKind::MediaTime,
        };
        // 壁時計の時刻を持つ sample は Object の到着を、持たない sample (LOCMAF) は
        // 従来どおり復号の直前の時刻を到着として使う
        let arrival_us = match sample.wall_clock_us {
            Some(_) => object_arrival_us,
            None => crate::wall_clock_us(),
        };
        let pcm = match decrypted {
            Some(decrypted) => {
                let payload = Bytes::from(decrypted);
                decoder.decode_bytes(&payload).await
            }
            None => decoder.decode_bytes(&sample.data).await,
        };
        let pcm = match pcm {
            Ok(pcm) => pcm,
            Err(e) => {
                tracing::warn!("Audio decode error: {e}, payload_len={}", sample.data.len());
                return LocmafSampleDelivery::Delivered;
            }
        };
        let decoded_at = Instant::now();
        let decoded_us = crate::wall_clock_us();
        let sample_rate = decoder.sample_rate();
        let channels = decoder.channels();
        // 壁時計の時刻を持つ sample (prft 付きの cmaf) だけ、受信の入口の入力の遅れと
        // 出力の遅れを観測する。LOCMAF の音声の時刻はメディア時刻であるため壁時計との
        // 対応を持たず、従来どおり両方とも「未観測」として渡す。ここで `now_us - pts_us`
        // を遅れとして渡すと、epoch でないメディア時刻では常に巨大な遅れになり、
        // catch-up が毎回デコーダを作り直してしまう
        let now_us = crate::wall_clock_us();
        let (lag_us, input_lag_us) = match sample.wall_clock_us {
            Some(wall_clock_us) => {
                let input_lag_us = receive_input_lag_us(Some(wall_clock_us), object_arrival_us);
                (now_us.saturating_sub(wall_clock_us), input_lag_us)
            }
            // 遅れは「未観測」を表す 0 にする (0 は catch-up の開始条件を満たさない)
            None => (0, None),
        };
        // 端末間遅延 (prft の壁時計から Object の到着まで) を 5 秒に 1 回 debug で出す
        if let Some(input_lag_us) = input_lag_us {
            log_audio_end_to_end_lag(object_arrival_us, input_lag_us);
        }
        let (decision, stats) = {
            let mut catch_up = self
                .catch_up
                .lock()
                .expect("audio catch up の lock が poison されていないこと");
            let decision = catch_up.observe(AudioReceiveCatchUpObservation {
                now_us,
                lag_us,
                input_lag_us,
                duration_us: pcm_duration_us(pcm.len(), usize::from(channels), sample_rate),
                timestamp_us: pts_us,
            });
            (decision, catch_up.snapshot())
        };
        if decision.rebuild_decoder {
            tracing::info!(
                "Rebuilding the audio decoder to catch up (lag {}ms, input_lag {}ms, decode_lag {}ms, starts {})",
                lag_us / 1_000,
                optional_ms_log(stats.input_lag_ms),
                optional_ms_log(stats.decode_lag_ms),
                stats.catch_up_starts,
            );
            if let Err(e) = decoder.reset() {
                tracing::warn!("Failed to rebuild the audio decoder: {e}");
            }
        }
        let frame = DecodedAudioFrame {
            pcm,
            sample_rate,
            channels,
            location: Some(location),
            pts_us,
            arrival_us,
            decoded_us,
            timestamp_kind,
        };
        if !self.audio_tx.send(frame, decoded_at) {
            return LocmafSampleDelivery::Closed;
        }
        LocmafSampleDelivery::Delivered
    }
}

/// sample の音声 PTS (マイクロ秒) を返す
///
/// prft で換算した壁時計の時刻を持つ sample はその時刻を、持たない sample は DTS を
/// mdhd の timescale でマイクロ秒に換算したメディア時刻を返す。
pub(super) fn audio_sample_pts_us(sample: &LocmafSample, timescale: u32) -> i64 {
    sample
        .wall_clock_us
        .unwrap_or_else(|| decode_time_us(sample.decode_time, timescale))
}

/// PCM (S16 interleaved) の長さをマイクロ秒で返す
///
/// チャンネル数とサンプルレートが 0 のときは 0 を返す。端数は四捨五入する
/// (moqt-js の `numberOfFrames / sampleRate * 1_000_000` を `Math.round` するのと同じ向き)。
pub(super) fn pcm_duration_us(pcm_len: usize, channels: usize, sample_rate: u32) -> i64 {
    if channels == 0 || sample_rate == 0 {
        return 0;
    }
    let frames = pcm_len / channels;
    i64::try_from(frames)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000_000)
        .saturating_add(i64::from(sample_rate) / 2)
        / i64::from(sample_rate)
}

/// ミリ秒の観測値をログ用の文字列にする
///
/// 測れなかった値 (`None`) は `none` にする。追いつきの観測値は測れない場合があり、そのまま
/// 数を出すと測れなかったことがログから分からなくなるためである。
pub(super) fn optional_ms_log(value: Option<i64>) -> String {
    value.map_or_else(|| "none".to_string(), |value| value.to_string())
}
