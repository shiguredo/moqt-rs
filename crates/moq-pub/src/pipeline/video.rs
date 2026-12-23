//! 映像入力のエンコードと MOQT 送信

use super::*;

pub(super) struct VideoInputContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) namespace: &'a mut TrackNamespace,
    /// カタログの公開状態 (cmaf のカタログ確定前はメディアを保持する)
    pub(super) catalog: &'a mut CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    pub(super) cmaf: &'a mut Option<CmafPublishState>,
    pub(super) video_encoder: &'a mut Option<encoder::VideoEncoder>,
    pub(super) video_timescale: &'a mut Option<u64>,
    pub(super) reencode_video_timescale: &'a mut Option<u64>,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) video_group_id: &'a mut u64,
    pub(super) started_video_group_id: &'a mut Option<u64>,
    pub(super) current_video_writer: &'a mut Option<SubgroupWriter>,
    pub(super) current_sap_timeline_writer: &'a mut Option<SubgroupWriter>,
    pub(super) locmaf_group_state: &'a mut Option<LocmafGroupState>,
    pub(super) video_object_id: &'a mut u64,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) gop_tracker: &'a mut GopTracker,
    pub(super) session_ended: &'a mut bool,
    pub(super) video_clock: &'a mut WallClockMapper,
    pub(super) capture_residuals: &'a mut CaptureClockResiduals,
    pub(super) pending_video_timestamps: &'a mut VecDeque<u64>,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) video_publish_target: &'a mut Option<PublishTarget>,
    pub(super) video_request_id: &'a mut Option<u64>,
    pub(super) sap_timeline_publish_target: &'a mut Option<PublishTarget>,
    pub(super) sap_timeline_request_id: &'a mut Option<u64>,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
}

/// 映像入力 1 件をエンコードして送信する
/// 映像入力の変換・エンコード・送信の本体
/// 入力フレームをエンコード済みフレーム列へ変換する
pub(super) async fn encode_video_input_frames(
    context: &mut VideoInputContext<'_>,
    video_input: VideoInput,
) -> Result<(Vec<EncodedFrame>, std::vec::IntoIter<Option<u64>>)> {
    let (mut encoded_frames, input_timestamp, output_timescale) = match video_input {
        // LOCMAF の入力は `run_video_input_body` がエンコーダを通さずに処理する
        VideoInput::Locmaf(_) => {
            return Err(Error::Other(
                "LOCMAF input must be handled before video encoding".to_string(),
            ));
        }
        VideoInput::Raw(frame) => {
            let encoder = context
                .video_encoder
                .as_mut()
                .expect("video encoder enabled");
            // live capture の Timestamp は capture のメディア時刻を epoch
            // マイクロ秒へ換算する。起源はカメラとマイクで異なるため、
            // 換算は映像と音声で別々の時計が持つ
            let timestamp_us = map_capture_timestamp_us(
                context.video_clock,
                context.capture_residuals,
                frame.timestamp_us,
                wall_clock_now_us()?,
            )?;
            (
                encode_video_input(encoder, context.gop_tracker, &frame, timestamp_us)?,
                None,
                None,
            )
        }
        VideoInput::Encoded(frame) => (vec![frame], None, None),
        VideoInput::Reencode { frame, timestamp } => {
            let encoder = context
                .video_encoder
                .as_mut()
                .expect("video encoder enabled");
            // 入力サンプルの PTS (入力トラックの timescale 単位) をマイクロ秒へ
            // 換算して encoder へ渡す。encoder が載せた値は下の
            // `assign_input_timestamps` が入力の PTS で上書きするため、
            // 出力の Timestamp は入力トラックの timescale のままになる
            let timescale = context
                .reencode_video_timescale
                .expect("re-encode video input has a timescale");
            let media_us = media_time_to_micros(timestamp, timescale);
            (
                encode_video_input(encoder, context.gop_tracker, &frame, media_us)?,
                Some(timestamp),
                Some(timescale),
            )
        }
    };
    // 再エンコードでは出力フレームのタイムスタンプに入力サンプルの PTS を
    // 使う。0 フレームを返した入力の PTS は次に出力されたフレームへ引き継ぐ
    assign_input_timestamps(
        context.pending_video_timestamps,
        input_timestamp,
        output_timescale,
        &mut encoded_frames,
    );
    // 出力フレーム列から Group の開始を観測し、次のキーフレーム要求の基準を
    // 進める。戻り値はキーフレームごとの直前 Group 長であり、下のループで
    // debug ログに使う
    let observed_group_durations_us = observe_encoded_frames(
        context.gop_tracker,
        &encoded_frames,
        *context.video_timescale,
    )
    .into_iter();
    Ok((encoded_frames, observed_group_durations_us))
}

/// エンコード済みフレームを Group / Object として送信する
/// キーフレームで新しい Group を開始し、旧 writer を閉じる
/// Group 境界で peer 向けの映像 writer を閉じる
/// 旧映像 writer を終端する
pub(super) async fn close_video_writer(
    client: &MoqtClient,
    video_publish_target: &Option<PublishTarget>,
    video_request_id: u64,
    writer: SubgroupWriter,
) -> Result<()> {
    writer
        .finish(publish_start_location(
            client,
            video_publish_target.as_ref(),
            video_request_id,
        ))
        .await
}

/// Group 開始位置と次の Group ID を記録する
pub(super) fn mark_video_group_started(
    context: &mut VideoInputContext<'_>,
    observed_group_durations_us: &mut std::vec::IntoIter<Option<u64>>,
) -> Result<()> {
    *context.started_video_group_id = Some(*context.video_group_id);
    // 直前の Group の長さを出し、カタログへ宣言した
    // maxGopDuration / maxGroupDuration と実機で突き合わせられるようにする
    // (観測したキーフレームごとに 1 件ずつ取り出す)
    if let Some(previous_duration_us) = observed_group_durations_us.next().flatten() {
        tracing::debug!(
            "Previous video group lasted {} ms",
            previous_duration_us / 1_000
        );
    }
    tracing::debug!("Started new video group {}", context.video_group_id);
    *context.video_group_id = group_id::next_group_id(*context.video_group_id)?;
    Ok(())
}

pub(super) async fn begin_video_group(
    context: &mut VideoInputContext<'_>,
    observed_group_durations_us: &mut std::vec::IntoIter<Option<u64>>,
) -> Result<()> {
    // writer の作成と終端で同じ値を使うため、ここで request_id を
    // 確定させる (`.expect()` の重複も避ける)
    let video_request_id = context.video_request_id.expect("video request_id enabled");
    // request 単位移行で side session へ移した track は、その session
    // の context.handle / data plane で Object を送る ([`publish_sink`])
    let (video_handle, video_data_plane) = publish_sink(
        context.video_publish_target.as_ref(),
        context.handle,
        context.data_plane,
    );
    // cmaf の Object は Properties を載せない実装判断である (draft-ietf-moq-cmsf-02 §3.3 は
    // payload が moof + mdat を含むことを定める)。SUBGROUP_HEADER の PROPERTIES ビットを
    // 立てない (draft-ietf-moq-transport-23 §11.3.1)
    let has_properties = !is_deferred_packaging(context.config.packaging);
    // 映像は 1 group = 1 unidirectional stream で送る
    // (draft-ietf-moq-loc-05 §4.2)。datagram 配送は音声トラックだけに
    // 指定でき、キーフレーム (IDR) が 1 QUIC datagram に収まらない
    // 映像では使わない。
    if let Some(writer) = context.current_video_writer.take() {
        close_video_writer(
            context.client,
            context.video_publish_target,
            video_request_id,
            writer,
        )
        .await?;
    }
    // 受信 SUBSCRIBE の購読 (video) の writer も同じ Group 境界で
    // 閉じて開き直す (受信 SUBSCRIBE は次の Group のキーフレームの
    // 先頭から配信するため。Group の途中で受理した購読は次の Group
    // から届く)。PUBLISH 済みの購読と同じ Object を送る
    // (draft-ietf-moq-transport-23 §3.1 の MUST)
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await
        {
            tracing::debug!(
                "Failed to finish a peer video stream: request_id={}, {e}",
                peer.request_id
            );
        }
        if !peer.ended && context.config.stream_mapping == StreamMapping::Group {
            let writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                *context.video_group_id,
                SubgroupIdMode::Zero,
                0,
                DEFAULT_PUBLISHER_PRIORITY,
                has_properties,
                context.client.subscription_filter_start(peer.request_id),
            )
            .await?;
            peer.writer = Some(writer);
        }
    }
    // object モードは Object ごとに Subgroup を開くため、Group の
    // 開始時点では開かない。Object ID は Group の先頭から数え直す
    if context.config.stream_mapping == StreamMapping::Object {
        *context.video_object_id = 0;
    }
    // has_properties は SUBGROUP_HEADER の PROPERTIES ビットに対応し、
    // ヘッダと全オブジェクトで一致が必須 (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header))
    // LOC の映像ストリームには毎フレーム LOC プロパティを付与するため true を渡す。
    // cmaf は Properties を載せないため false になる
    if context.config.stream_mapping == StreamMapping::Group {
        *context.current_video_writer = Some(
            SubgroupWriter::new(
                video_handle,
                video_data_plane,
                video_request_id,
                VIDEO_TRACK_ALIAS,
                *context.video_group_id,
                SubgroupIdMode::Zero,
                0,
                DEFAULT_PUBLISHER_PRIORITY,
                has_properties,
                publish_start_location(
                    context.client,
                    context.video_publish_target.as_ref(),
                    video_request_id,
                ),
            )
            .await?,
        );
    }
    // 「現在の Group ID」は Session へ登録できた Group を記録する。
    // writer の作成前に記録すると、直前の Group の終端 (peer の
    // STOP_SENDING など) や writer の作成が失敗した場合に、送られて
    // いない Group を現在の Group として NEW_GROUP_REQUEST を
    // 誤って無視し得る
    mark_video_group_started(context, observed_group_durations_us)?;
    Ok(())
}

/// 受信 SUBSCRIBE の peer へ同じ Object を送る
pub(super) async fn send_video_to_peer_subscriptions(
    context: &mut VideoInputContext<'_>,
    ef: &EncodedFrame,
    object_id: u64,
) -> Result<()> {
    let properties = build_video_loc_properties(ef, *context.video_timescale);
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        if context.config.stream_mapping == StreamMapping::Object
            && let Some(group_id) = context.started_video_group_id
        {
            // object モードの購読にも、この Object だけを載せる Subgroup を
            // 開く。PUBLISH 済みの購読と同じ Object ID と Subgroup ID に
            // なる (draft-ietf-moq-transport-23 §3.1 の MUST)
            let mut writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                *group_id,
                SubgroupIdMode::FirstObjectId,
                object_id,
                DEFAULT_PUBLISHER_PRIORITY,
                true,
                context.client.subscription_filter_start(peer.request_id),
            )
            .await?;
            let write_result = writer.write_object(&ef.data, &properties).await;
            let finish_result = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await;
            if let Err(e) = write_result.and(finish_result) {
                if is_peer_stream_reset(&e) {
                    // writer の `write_object` / `finish` は、peer の
                    // STOP_SENDING に起因する失敗を返す前に Session へ
                    // 終端 (`send_data_stream_closed(Reset)`) を通知済み
                    // である。ここで writer を捨てても Session の追跡は
                    // 終端され、保留 PUBLISH_DONE の flush 条件を満たす
                    tracing::info!(
                        "Peer video stream was reset by peer; dropping the subscription: request_id={}",
                        peer.request_id
                    );
                    peer.ended = true;
                } else {
                    return Err(e);
                }
            }
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(&ef.data, &properties).await {
            if is_peer_stream_reset(&e) {
                // `write_object` は STOP_SENDING に起因する失敗を返す前に
                // Session へ終端を通知済みである。writer を捨てても Session
                // の追跡は終端され、後着の STOP_SENDING 観測が再オープン
                // 禁止を記録する
                tracing::info!(
                    "Peer video stream was reset by peer; dropping the subscription: request_id={}",
                    peer.request_id
                );
                peer.writer = None;
                peer.ended = true;
            } else {
                return Err(e);
            }
        }
    }
    Ok(())
}

pub(super) async fn send_encoded_video_frames(
    context: &mut VideoInputContext<'_>,
    encoded_frames: Vec<EncodedFrame>,
    mut observed_group_durations_us: std::vec::IntoIter<Option<u64>>,
) -> Result<()> {
    if is_deferred_packaging(context.config.packaging) {
        for ef in encoded_frames {
            send_cmaf_video_frame(context, ef).await?;
        }
        return Ok(());
    }
    for ef in encoded_frames {
        if ef.is_keyframe {
            begin_video_group(context, &mut observed_group_durations_us).await?;
        }
        let properties = build_video_loc_properties(&ef, *context.video_timescale);
        // object モードでこの Object に割り当てる Group 内の Object ID。
        // 書き込みの成否に関わらず 1 つ消費する (同じ Object ID を別の Object に
        // 使わないため)
        let object_id = *context.video_object_id;
        if context.config.stream_mapping == StreamMapping::Object
            && let Some(group_id) = context.started_video_group_id
        {
            // 1 Object を 1 Subgroup に載せる。Subgroup ID を最初の Object ID
            // から決めるモード (FirstObjectId) は Object ごとに一意になり、
            // Group 内で衝突しない。FIRST_OBJECT はこの Subgroup の最初の
            // Object が publisher によりその Subgroup に最初に公開された
            // Object であることを示すため true になる
            // (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header))
            let video_request_id = context.video_request_id.expect("video request_id enabled");
            let (video_handle, video_data_plane) = publish_sink(
                context.video_publish_target.as_ref(),
                context.handle,
                context.data_plane,
            );
            *context.current_video_writer = Some(
                SubgroupWriter::new(
                    video_handle,
                    video_data_plane,
                    video_request_id,
                    VIDEO_TRACK_ALIAS,
                    *group_id,
                    SubgroupIdMode::FirstObjectId,
                    object_id,
                    DEFAULT_PUBLISHER_PRIORITY,
                    true,
                    publish_start_location(
                        context.client,
                        context.video_publish_target.as_ref(),
                        video_request_id,
                    ),
                )
                .await?,
            );
            *context.video_object_id += 1;
        }
        if let Some(writer) = context.current_video_writer.as_mut() {
            // 保持する Location と SUBGROUP_OBJECT に載る Object ID を一致させる
            // ため、書き込む前に writer が使う Location を取る
            let object_location = writer.next_object_location();
            let outcome = writer.write_object(&ef.data, &properties).await?;
            if outcome == ObjectFilterOutcome::Pass {
                // フィルタを通過して実際に送った Object だけを保持する。送って
                // いない Object を FETCH で配ると購読のフィルタを迂回する
                context.media_cache.insert(
                    context.namespace,
                    context.config.track_name.as_bytes(),
                    object_location,
                    &properties,
                    ef.data.clone(),
                )?;
            }
        }
        if context.config.stream_mapping == StreamMapping::Object
            && let Some(writer) = context.current_video_writer.take()
        {
            // object モードでは 1 Object を書いたら Subgroup を閉じる。
            // 次の Object は新しい Subgroup に載せる
            let video_request_id = context.video_request_id.expect("video request_id enabled");
            writer
                .finish(publish_start_location(
                    context.client,
                    context.video_publish_target.as_ref(),
                    video_request_id,
                ))
                .await?;
        }
        // 受信 SUBSCRIBE の購読にも同じ Object を送る
        // (draft-ietf-moq-transport-23 §3.1 の "the publisher MUST send the
        // Object once for each matching subscription")。フィルタと PAUSED は
        // Session が subscription ごとに評価するため、Pass の成否は送信側の
        // 状態に使わない (context.media_cache / 送信統計は PUBLISH 購読の writer の
        // Pass を基準にする)。購読が reset された stream だけを捨てる
        send_video_to_peer_subscriptions(context, &ef, object_id).await?;
    }
    Ok(())
}

/// cmaf の 1 sample 分の chunk を組み立て、PUBLISH / 購読者 / FETCH 用の保持へ配る
///
/// chunk のバイト列は 1 sample につき 1 回だけ組み立て、同じ Object を送るすべての経路で
/// 同じものを使う。経路は PUBLISH の writer、受信 SUBSCRIBE の購読者、`media_cache` である。
/// cmaf の Object は Properties を載せないため、`SubgroupWriter` には
/// `has_properties: false` を渡して作られた writer を使う。streamMapping が `object` の
/// ときは 1 Object を Object ID と同じ Subgroup ID の Subgroup に載せる
/// (draft-ietf-moq-cmsf-02 §3.5 (Stream mapping))。`--clear-key` が設定されている場合は、
/// sample を CENC で暗号化し、chunk の moof に `senc` / `saiz` / `saio` を載せる。
/// `--emsg-scheme-uri` が設定されている場合は、キーフレーム Object の chunk の先頭に
/// Event Message box を 1 つ載せる (draft-ietf-moq-cmsf-02 §3.7.5 (Event messages))。
pub(super) async fn send_cmaf_video_frame(
    context: &mut VideoInputContext<'_>,
    ef: EncodedFrame,
) -> Result<()> {
    if context.config.packaging == Packaging::Locmaf {
        return send_live_locmaf_video_frame(context, ef).await;
    }
    {
        let cmaf = context
            .cmaf
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
        record_cmaf_video_sample_entry(cmaf, &ef)?;
    }
    if ef.is_keyframe {
        // Group の境界は CMAF Fragment の境界と一致させる。キーフレームで新しい Group を
        // 開始し、先行ピクチャを持たない SAP type 1 の Object で始める
        // (draft-ietf-moq-cmsf-02 §3.4)
        let mut no_group_durations = Vec::<Option<u64>>::new().into_iter();
        begin_video_group(context, &mut no_group_durations).await?;
    }
    let keyframe = ef.is_keyframe;
    let timestamp = ef.timestamp;
    let cmaf = context
        .cmaf
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
    let (encrypted_payload, encryption_info) = match cmaf.encryption.as_ref() {
        Some(encryption) => {
            let track = cmaf
                .video
                .as_mut()
                .ok_or_else(|| Error::Other("CMAF video track is not configured".to_string()))?;
            let subsamples = track
                .subsample
                .as_mut()
                .ok_or_else(|| {
                    Error::Other(
                        "the video subsample state is not initialized; CENC subsample encryption needs a supported sample entry"
                            .to_string(),
                    )
                })?
                .subsamples(&ef.data)?;
            let (payload, info) = encrypt_cmaf_sample(encryption, &ef.data, subsamples)?;
            (Some(payload), Some(info))
        }
        None => (None, None),
    };
    let track = cmaf
        .video
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF video track is not configured".to_string()))?;
    let duration = track.duration;
    let timescale = track.timescale;
    // Event Message box は Group の先頭 Object (キーフレーム) にだけ載せる。
    // `id` は track 内で 0 から単調増加する
    let emsg_box = if keyframe {
        match track.emsg.as_mut() {
            Some(emsg) => Some(emsg.encode_next(timestamp, timescale)?),
            None => None,
        }
    } else {
        None
    };
    let input_payload: &[u8] = match &encrypted_payload {
        Some(payload) => payload,
        None => &ef.data,
    };
    let (chunk_payload, _) = match &mut track.writer {
        DeferredTrackWriter::Cmaf(writer) => writer.write_with_encryption_and_emsg(
            input_payload,
            duration,
            keyframe,
            timestamp,
            encryption_info.as_ref(),
            emsg_box.as_deref(),
        )?,
        DeferredTrackWriter::Locmaf(_) => {
            return Err(Error::Other(
                "CMAF packaging is not initialized for the video track".to_string(),
            ));
        }
    };
    let payload = Bytes::from(chunk_payload);
    let properties = LocProperties::new();
    let object_mode = context.config.stream_mapping == StreamMapping::Object;
    // object モードでは Group の開始より前の Object を送れない。writer を持たない
    // ときと同じく、次のキーフレームから再開する
    let object_id = if object_mode {
        let Some(group_id) = *context.started_video_group_id else {
            tracing::debug!("Skipping a CMAF video sample without an open subgroup stream");
            return Ok(());
        };
        let video_request_id = context.video_request_id.expect("video request_id enabled");
        let object_id = *context.video_object_id;
        *context.video_object_id += 1;
        let (video_handle, video_data_plane) = publish_sink(
            context.video_publish_target.as_ref(),
            context.handle,
            context.data_plane,
        );
        *context.current_video_writer = Some(
            SubgroupWriter::new(
                video_handle,
                video_data_plane,
                video_request_id,
                VIDEO_TRACK_ALIAS,
                group_id,
                SubgroupIdMode::FirstObjectId,
                object_id,
                DEFAULT_PUBLISHER_PRIORITY,
                false,
                publish_start_location(
                    context.client,
                    context.video_publish_target.as_ref(),
                    video_request_id,
                ),
            )
            .await?,
        );
        object_id
    } else {
        0
    };
    // PUBLISH の writer へ書き、フィルタを通過した Object だけを FETCH 用に保持する
    let media_location = if let Some(writer) = context.current_video_writer.as_mut() {
        let location = writer.next_object_location();
        let outcome = writer.write_object(&payload, &properties).await?;
        if outcome == ObjectFilterOutcome::Pass {
            context.media_cache.insert_without_properties(
                context.namespace,
                context.config.track_name.as_bytes(),
                location,
                payload.clone(),
            );
        }
        Some(location)
    } else {
        // peer の reset や session 移行で writer を閉じた後、同じ Group の残りを
        // 中途半端に送らない。次のキーフレーム (Group の先頭) から再開する
        tracing::debug!("Skipping a CMAF video sample without an open subgroup stream");
        return Ok(());
    };
    if object_mode {
        // object モードでは 1 Object を書いたら Subgroup を閉じる
        let video_request_id = context.video_request_id.expect("video request_id enabled");
        if let Some(writer) = context.current_video_writer.take() {
            writer
                .finish(publish_start_location(
                    context.client,
                    context.video_publish_target.as_ref(),
                    video_request_id,
                ))
                .await?;
        }
    }
    // 受信 SUBSCRIBE の購読者にも同じ bytes を送る
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        if object_mode {
            let Some(group_id) = *context.started_video_group_id else {
                continue;
            };
            let mut writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                group_id,
                SubgroupIdMode::FirstObjectId,
                object_id,
                DEFAULT_PUBLISHER_PRIORITY,
                false,
                context.client.subscription_filter_start(peer.request_id),
            )
            .await?;
            let write_result = writer.write_object(&payload, &properties).await;
            let finish_result = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await;
            if let Err(e) = write_result.and(finish_result) {
                if is_peer_stream_reset(&e) {
                    tracing::info!(
                        "Peer video stream was reset by peer; dropping the subscription: request_id={}",
                        peer.request_id
                    );
                    peer.ended = true;
                } else {
                    return Err(e);
                }
            }
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(&payload, &properties).await {
            if is_peer_stream_reset(&e) {
                tracing::info!(
                    "Peer video stream was reset by peer; dropping the subscription: request_id={}",
                    peer.request_id
                );
                peer.writer = None;
                peer.ended = true;
            } else {
                return Err(e);
            }
        }
    }
    if context.config.sap_timeline
        && let Some(location) = media_location
    {
        send_sap_timeline_object(context, location, timestamp, timescale).await?;
    }
    Ok(())
}

pub(super) async fn run_video_input_body(
    context: &mut VideoInputContext<'_>,
    video_input: VideoInput,
) -> Result<()> {
    // CMAF 入力はエンコード済み sample の列ではなく CMAF chunk を運ぶため、
    // エンコーダと LOC property の経路を通さず LOCMAF の Object を組み立てて送る
    let video_input = match video_input {
        VideoInput::Locmaf(input) => return send_locmaf_input(context, input).await,
        other => other,
    };
    // カメラ / 疑似キャプチャは生フレームをエンコードし、MP4 パススルーは
    // エンコード済みサンプルをそのまま送り、MP4 再エンコードはデコード済みの
    // 生フレームをエンコードする
    // `output_timescale` は、encoder が付けた Timestamp がマイクロ秒である
    // ことを示す。入力より出力が多いときに、その値を入力の単位へ戻すために使う
    let (encoded_frames, observed_group_durations_us) =
        encode_video_input_frames(context, video_input).await?;
    // cmaf のカタログが確定して完全カタログの初回送出が完了するまでは、エンコードだけを
    // 行って sample を保持する。映像は最初のキーフレームから保持し、Group の先頭を
    // キーフレームにする
    if is_deferred_packaging(context.config.packaging)
        && !context.catalog.publication.can_publish_media()
    {
        return buffer_cmaf_video_frames(context, encoded_frames);
    }
    send_encoded_video_frames(context, encoded_frames, observed_group_durations_us).await
}

/// cmaf の映像 sample をカタログ確定まで保持する
///
/// 最初のキーフレームより前の sample は捨てる。エンコーダ経路ではキーフレームごとに
/// sample entry を組み直し、最初の sample entry から変わっていたらエラーにする。
pub(super) fn buffer_cmaf_video_frames(
    context: &mut VideoInputContext<'_>,
    encoded_frames: Vec<EncodedFrame>,
) -> Result<()> {
    let cmaf = context
        .cmaf
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
    for ef in encoded_frames {
        record_cmaf_video_sample_entry(cmaf, &ef)?;
        // キーフレームでない先頭 sample は `record_video_sample` が捨てる
        if !cmaf
            .gate
            .record_video_sample(ef.is_keyframe, ef.data.len())?
        {
            continue;
        }
        cmaf.buffer.video.push_back(BufferedCmafSample {
            data: ef.data,
            video_config: ef.video_config,
            timestamp: ef.timestamp,
            keyframe: ef.is_keyframe,
            duration_us: 0,
        });
    }
    Ok(())
}

/// cmaf の映像 sample entry をキーフレームから組み直し、変化を検出する
///
/// `--input-mp4` のパススルーは元の MP4 の sample entry をそのまま使うため、組み直さない
/// (組み直した entry は元の entry と一致しない)。配信中に entry が変わると init segment の
/// 差し替えと購読側の再初期化が必要になり、本実装の範囲を超えるためエラーにする。
pub(super) fn record_cmaf_video_sample_entry(
    cmaf: &mut CmafPublishState,
    ef: &EncodedFrame,
) -> Result<()> {
    let Some(track) = cmaf.video.as_mut() else {
        return Ok(());
    };
    if !track.from_encoder || !ef.is_keyframe {
        return Ok(());
    }
    let clear_entry =
        cmaf_packaging::video_sample_entry(track.codec, ef.video_config.as_deref(), &ef.data)?;
    let subsample = video_subsample_state(&clear_entry);
    let entry = match cmaf.encryption.as_ref() {
        Some(encryption) => {
            // 対応しない sample entry を暗号化すると、カタログと init segment だけが保護を
            // 宣言してサンプルは平文のまま送ることになる。起動時の gate
            // ([`validate_clear_key_config`]) がエンコーダ経路のコーデックを限定しているため
            // 公開された入口からは到達しないが、sample entry が対応外ならここで失敗させる
            if subsample.is_none() {
                return Err(Error::Other(
                    "CENC video encryption supports avc1, hvc1, hev1, av01, and vp09 sample entries"
                        .to_string(),
                ));
            }
            protect_entry(&clear_entry, encryption)?
        }
        None => clear_entry,
    };
    match track.sample_entry.as_ref() {
        Some(initial) => ensure_cmaf_sample_entry_unchanged(initial, &entry),
        None => {
            track.sample_entry = Some(entry);
            track.subsample = subsample;
            Ok(())
        }
    }
}

/// ライブ LOCMAF の映像 1 フレームを暗号化して送る
pub(super) async fn send_live_locmaf_video_frame(
    context: &mut VideoInputContext<'_>,
    ef: EncodedFrame,
) -> Result<()> {
    let keyframe = ef.is_keyframe;
    let timestamp = ef.timestamp;
    let chunk = {
        let cmaf = context.cmaf.as_mut().ok_or_else(|| {
            Error::Other("LOCMAF publishing state is not initialized".to_string())
        })?;
        record_cmaf_video_sample_entry(cmaf, &ef)?;
        let encryption = cmaf.encryption.as_ref();
        let track = cmaf
            .video
            .as_mut()
            .ok_or_else(|| Error::Other("LOCMAF video track is not configured".to_string()))?;
        let (payload, cenc) = match encryption {
            Some(encryption) => {
                // 暗号化する track の sample entry は最初のキーフレームで確定している。対応しない
                // sample entry は `record_cmaf_video_sample_entry` が拒否するため、ここで
                // `None` になるのは実装の不整合である
                let subsamples = track
                    .subsample
                    .as_mut()
                    .ok_or_else(|| {
                        Error::Other(
                            "the video subsample state is not initialized; CENC subsample encryption needs a supported sample entry"
                                .to_string(),
                        )
                    })?
                    .subsamples(&ef.data)?;
                let (payload, cenc) = encrypt_locmaf_sample(encryption, &ef.data, subsamples)?;
                (Some(payload), Some(cenc))
            }
            None => (None, None),
        };
        let duration = track.duration;
        let mdat_payload = match payload {
            Some(payload) => Bytes::from(payload),
            None => ef.data,
        };
        match &mut track.writer {
            // 平文の配信ではサンプルをそのまま渡し、chunk の `mdat_payload` へ所有権を移す
            DeferredTrackWriter::Locmaf(writer) => {
                Box::new(writer.write(mdat_payload, duration, keyframe, timestamp, cenc)?)
            }
            DeferredTrackWriter::Cmaf(_) => {
                return Err(Error::Other(
                    "LOCMAF packaging is not initialized for the video track".to_string(),
                ));
            }
        }
    };
    send_locmaf_input(
        context,
        LocmafInput::Chunk {
            chunk,
            starts_group: keyframe,
        },
    )
    .await
}

/// 1 サンプル分を暗号化して LOCMAF の cenc を組み立てる
///
/// `subsamples` が空なら full-sample 暗号化、空でなければ subsample 暗号化になる。映像は
/// [`VideoSubsampleState::subsamples`] が組み立てた並びを渡し、音声は空を渡す。
pub(super) fn encrypt_locmaf_sample(
    encryption: &LiveEncryption,
    data: &[u8],
    subsamples: Vec<Subsample>,
) -> Result<(Vec<u8>, LocmafCenc)> {
    let iv = cenc::random_iv(usize::from(LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE))
        .map_err(|e| Error::Other(format!("failed to generate an IV: {e}")))?;
    // cenc を先に組み立てておくと、IV と subsample を clone せずに
    // `SampleEncryption` へ move できる
    let cenc = locmaf_packaging::build_cenc(&iv, &subsamples)
        .map_err(|e| Error::Other(format!("failed to build the LOCMAF cenc: {e}")))?;
    let sample = SampleEncryption { iv, subsamples };
    let encrypted = cenc::encrypt_sample(&encryption.key, &encryption.track, &sample, data)
        .map_err(|e| Error::Other(format!("failed to encrypt the LOCMAF sample: {e}")))?;
    Ok((encrypted, cenc))
}

/// 配信中の sample entry が最初のものから変わっていないことを確かめる
///
/// `SampleEntry` は `PartialEq` を実装しているため、組み直した entry をそのまま比べられる。
/// 変化を検出したら英語のエラーログを出してエラーを返す。
pub(super) fn ensure_cmaf_sample_entry_unchanged(
    initial: &SampleEntry,
    current: &SampleEntry,
) -> Result<()> {
    if initial == current {
        return Ok(());
    }
    tracing::error!(
        "The CMAF sample entry changed while publishing; replacing the init segment is out of scope"
    );
    Err(Error::Other(
        "the CMAF sample entry changed while publishing".to_string(),
    ))
}

/// CMAF segment の先頭で LOCMAF の group を開始する
///
/// 1 group = 1 CMAF segment であり、group の全 Object を単一の subgroup に載せる
/// (draft-einarsson-moq-locmaf-02 §3)。LOCMAF の Object は Properties を載せないため、
/// `SubgroupWriter` には `has_properties: false` を渡す。
pub(super) async fn begin_locmaf_group(context: &mut VideoInputContext<'_>) -> Result<()> {
    let video_request_id = context.video_request_id.expect("video request_id enabled");
    let (video_handle, video_data_plane) = publish_sink(
        context.video_publish_target.as_ref(),
        context.handle,
        context.data_plane,
    );
    if let Some(writer) = context.current_video_writer.take() {
        close_video_writer(
            context.client,
            context.video_publish_target,
            video_request_id,
            writer,
        )
        .await?;
    }
    // 受信 SUBSCRIBE の購読も同じ group 境界で writer を閉じて開き直す。
    // Group の途中で受理した購読は次の Group から届く
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await
        {
            tracing::debug!(
                "Failed to finish a peer video stream: request_id={}, {e}",
                peer.request_id
            );
        }
        if !peer.ended {
            let writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                *context.video_group_id,
                SubgroupIdMode::Zero,
                0,
                DEFAULT_PUBLISHER_PRIORITY,
                false,
                context.client.subscription_filter_start(peer.request_id),
            )
            .await?;
            peer.writer = Some(writer);
        }
    }
    *context.current_video_writer = Some(
        SubgroupWriter::new(
            video_handle,
            video_data_plane,
            video_request_id,
            VIDEO_TRACK_ALIAS,
            *context.video_group_id,
            SubgroupIdMode::Zero,
            0,
            DEFAULT_PUBLISHER_PRIORITY,
            false,
            publish_start_location(
                context.client,
                context.video_publish_target.as_ref(),
                video_request_id,
            ),
        )
        .await?,
    );
    // 送信した group を記録してから次の group id へ進める
    *context.started_video_group_id = Some(*context.video_group_id);
    tracing::debug!("Started new CMAF group {}", context.video_group_id);
    *context.video_group_id = group_id::next_group_id(*context.video_group_id)?;
    // group の先頭では参照状態を捨て、最初の moof を持つ Object を full header にする
    if let Some(state) = context.locmaf_group_state.as_mut() {
        state.reset();
    }
    Ok(())
}

/// 1 つの LOCMAF Object を組み立てて PUBLISH / 購読者 / FETCH 用の保持へ配る
///
/// 組み立てた bytes は PUBLISH、受信 SUBSCRIBE の購読者、`media_cache` で同じものを使う。
/// 経路ごとに組み立てると同じ Location の payload が変わり、MOQT の Malformed 条件に触れる。
pub(super) async fn send_locmaf_object(
    context: &mut VideoInputContext<'_>,
    payload: Bytes,
) -> Result<()> {
    let properties = LocProperties::new();
    let writer = context
        .current_video_writer
        .as_mut()
        .expect("LOCMAF subgroup writer is open");
    let location = writer.next_object_location();
    let outcome = writer.write_object(&payload, &properties).await?;
    if outcome == ObjectFilterOutcome::Pass {
        // フィルタを通過して実際に送った Object だけを保持する
        context.media_cache.insert_without_properties(
            context.namespace,
            context.config.track_name.as_bytes(),
            location,
            payload.clone(),
        );
    }
    // 受信 SUBSCRIBE の購読者にも同じ bytes を送る
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(&payload, &properties).await {
            if is_peer_stream_reset(&e) {
                tracing::info!(
                    "Peer video stream was reset by peer; dropping the subscription: request_id={}",
                    peer.request_id
                );
                peer.writer = None;
                peer.ended = true;
            } else {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// CMAF chunk 1 件を LOCMAF の Object として送る
///
/// group の最初の chunk は full header、以降は delta header で組み立てる。次の場合は
/// full header に切り替える (draft-einarsson-moq-locmaf-02 §7.1 / §12.2 / §8.4)。
///
/// - `encode_delta` が [`LocmafError::ChunkMismatch`] を返したとき (BMDT の導出と合わない)
/// - rawBoxes Object を出した直後 (参照状態を捨てるため、次の moof は full header になる)
pub(super) async fn send_locmaf_input(
    context: &mut VideoInputContext<'_>,
    input: LocmafInput,
) -> Result<()> {
    if input.starts_group() {
        begin_locmaf_group(context).await?;
    } else if context.current_video_writer.is_none() {
        // 購読者の reset や session 移行で書き込み先を閉じた後、同じ segment の残りを
        // 中途半端な group として送らない。次の segment (group) の先頭から再開する
        tracing::debug!("Skipping a LOCMAF chunk without an open subgroup stream");
        return Ok(());
    }

    let payload = match input {
        LocmafInput::Chunk { chunk, .. } => {
            let state = context
                .locmaf_group_state
                .as_mut()
                .expect("LOCMAF group state is initialized");
            let object = encode_locmaf_object(state, &chunk).map_err(locmaf_encode_error)?;
            object.encode().map_err(locmaf_encode_error)?
        }
        LocmafInput::RawBoxes { boxes, .. } => {
            let object = LocmafObject::new_raw_boxes(boxes).map_err(locmaf_encode_error)?;
            let payload = object.encode().map_err(locmaf_encode_error)?;
            // rawBoxes Object は in-group の参照状態を捨てる (§9.3)。次の moof を持つ
            // Object は full header になる
            if let Some(state) = context.locmaf_group_state.as_mut() {
                state.reset();
            }
            payload
        }
    };
    send_locmaf_object(context, payload.into()).await
}

/// LOCMAF の codec エラーを publisher のエラーへ写す
pub(super) fn locmaf_encode_error(error: LocmafError) -> Error {
    Error::Other(format!("failed to encode a LOCMAF object: {error}"))
}

/// effective 値の chunk から LOCMAF Object を組み立てる
///
/// 参照状態が無いとき (group の先頭、rawBoxes の直後、新しい segment の先頭) は full header
/// で出す (draft-einarsson-moq-locmaf-02 §7.1 / §9.3)。参照状態があるときは delta header を
/// 試し、BMDT が前の chunk の尺の合計から導出した値と合わない (`ChunkMismatch`) 場合は
/// full header に切り替える (§12.2 は、ずれた chunk を full header で出す MUST を課す)。
pub(super) fn encode_locmaf_object(
    state: &mut LocmafGroupState,
    chunk: &LocmafChunk,
) -> std::result::Result<LocmafObject, LocmafError> {
    if !state.has_reference() {
        return state.encode_full(chunk);
    }
    match state.encode_delta(chunk) {
        Ok(object) => Ok(object),
        Err(LocmafError::ChunkMismatch) => {
            tracing::debug!(
                "LOCMAF chunk does not continue the previous timeline; sending a full header"
            );
            state.encode_full(chunk)
        }
        Err(e) => Err(e),
    }
}

/// 映像入力の処理結果をループの流れへ写す
pub(super) async fn handle_video_input_outcome(
    context: &mut VideoInputContext<'_>,
    outcome: Result<()>,
) -> Result<LoopFlow> {
    match outcome {
        Ok(()) => {}
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        Err(e) if is_peer_stream_reset(&e) => {
            // peer が subgroup stream を cancel した (§11.3.2)。該当ストリームの
            // writer を捨て、次の group id へ進める。STOP_SENDING を受けた
            // Subgroup の再オープンは購読を再開する REQUEST_UPDATE (PAUSED 1→0) の受理まで
            // 禁止されるため、同じ group id (この example は subgroup id 0 固定) を
            // 使うと `send_subgroup_header` が拒否される。
            // writer の `write_object` / `finish` は、失敗を返す前に Session へ終端
            // (`send_data_stream_closed(Reset)`) を通知済みである。writer を捨てても
            // Session の追跡は終端され、保留 PUBLISH_DONE の flush 条件を満たす
            *context.current_video_writer = None;
            if let Some(state) = context.locmaf_group_state.as_mut() {
                state.reset();
            }
            if context.config.stream_mapping == StreamMapping::Group {
                *context.video_group_id = group_id::next_group_id(*context.video_group_id)?;
                tracing::info!(
                    "Subgroup stream was reset by peer; dropping the current video group"
                );
            } else {
                // object モードでは Subgroup は 1 Object ごとに閉じる。peer が reset
                // したのはその Object だけであり、Group の残りは別の Subgroup で
                // 送り続けられる
                tracing::info!(
                    "Subgroup stream was reset by peer; dropping the current video object"
                );
            }
        }
        Err(e) => {
            // MOQT メッセージの encode / decode 失敗は終了コード付きで閉じる
            close_on_message_error(context.client, &e).await;
            return Err(e);
        }
    }
    Ok(LoopFlow::Continue)
}

pub(super) async fn handle_video_input(
    state: &mut PublisherPipelineState<'_>,
    video_input: Option<VideoInput>,
) -> Result<LoopFlow> {
    let mut context = VideoInputContext {
        config: &mut *state.config,
        namespace: &mut *state.namespace,
        catalog: &mut *state.catalog,
        cmaf: &mut *state.cmaf,
        video_encoder: &mut *state.video_encoder,
        video_timescale: &mut *state.video_timescale,
        reencode_video_timescale: &mut *state.reencode_video_timescale,
        handle: &mut *state.handle,
        video_group_id: &mut *state.video_group_id,
        started_video_group_id: &mut *state.started_video_group_id,
        current_video_writer: &mut *state.current_video_writer,
        locmaf_group_state: &mut *state.locmaf_group_state,
        video_object_id: &mut *state.video_object_id,
        peer_subscriptions: &mut *state.peer_subscriptions,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        video_clock: &mut *state.video_clock,
        capture_residuals: &mut *state.capture_residuals,
        pending_video_timestamps: &mut *state.pending_video_timestamps,
        media_cache: &mut *state.media_cache,
        video_publish_target: &mut *state.video_publish_target,
        video_request_id: &mut *state.video_request_id,
        current_sap_timeline_writer: &mut *state.current_sap_timeline_writer,
        sap_timeline_publish_target: &mut *state.sap_timeline_publish_target,
        sap_timeline_request_id: &mut *state.sap_timeline_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
    };
    let Some(video_input) = video_input else {
        tracing::info!("Video input channel closed");
        // cmaf でカタログを確定できていないまま入力が尽きた場合、初期化に必要な sample を
        // 揃えられないためメディアを公開せずに英語のエラーを返す
        if is_deferred_packaging(state.config.packaging)
            && !state.catalog.publication.can_republish()
        {
            return Err(Error::Other(
                "video input ended before the CMAF catalog could be finalized".to_string(),
            ));
        }
        return Ok(LoopFlow::Break);
    };
    let outcome = run_video_input_body(&mut context, video_input).await;
    handle_video_input_outcome(&mut context, outcome).await
}

/// 出力フレームに入力サンプルの PTS を割り当てる
///
/// 再エンコードでは出力フレームのタイムスタンプに入力サンプルの PTS を使う。
/// 0 フレームを返した入力の PTS は次に出力されたフレームへ引き継ぐ。
///
/// 入力より出力が多い場合、余ったフレームには encoder が付けたマイクロ秒の値が残る。
/// そのまま送ると入力トラックの timescale 単位の値と混ざり、購読側が別の時刻として解釈する。
/// `output_timescale` が `Some` のときは、余ったフレームの値を入力の単位へ戻す。
/// `None` のとき (live capture と、エンコード済みサンプルをそのまま送る経路) は、encoder か
/// 入力ファイルが付けた値がそのまま送る単位であるため、変換しない。
pub(super) fn assign_input_timestamps(
    pending: &mut VecDeque<u64>,
    input_timestamp: Option<u64>,
    output_timescale: Option<u64>,
    frames: &mut [EncodedFrame],
) {
    if let Some(timestamp) = input_timestamp {
        pending.push_back(timestamp);
    }
    for frame in frames {
        match pending.pop_front() {
            Some(timestamp) => frame.timestamp = timestamp,
            None => {
                if let Some(timescale) = output_timescale {
                    frame.timestamp = media_time_from_micros(frame.timestamp, timescale);
                }
            }
        }
    }
}

/// 出力フレームの Timestamp をマイクロ秒へ換算する
///
/// live capture はエンコーダが載せた値がそのまま Unix epoch マイクロ秒であり、MP4 の
/// 経路は入力トラックのタイムスケール単位である (`PROP_TIMESCALE` に載せる値と同じ)。
/// 時間ベースのキーフレーム要求は入力フレームのマイクロ秒と比較するため、単位を揃える。
pub(super) fn frame_timestamp_us(timestamp: u64, timescale: Option<u64>) -> u64 {
    match timescale {
        Some(timescale) => media_time_to_micros(timestamp, timescale),
        None => timestamp,
    }
}

/// 出力フレーム列から Group の開始を観測する
///
/// キーフレームを出力したフレームで [`GopTracker::observe_keyframe`] を呼び、次の
/// キーフレーム要求の基準を進める。戻り値は観測したキーフレームごとの直前 Group 長
/// (マイクロ秒) であり、最初のキーフレームは `None` になる。`run` はこの戻り値を
/// キーフレームごとの debug ログに使う。
///
/// エンコーダが時間ベースの要求ではなくフレーム数の上限でキーフレームを出した場合も、
/// ここで基準が進む。進めないと、その直後に時間ベースの要求が重なって 1 フレームの
/// Group ができる (実カデンスが公称 fps より速いと上限の方が先に発火する)。
///
/// `frame.timestamp` は live capture では Unix epoch マイクロ秒、MP4 の経路では入力
/// トラックの timescale 単位である。時間ベースの判定は入力フレームのマイクロ秒と比較する
/// ため、[`frame_timestamp_us`] で単位を揃えてから観測する。
pub(super) fn observe_encoded_frames(
    tracker: &mut GopTracker,
    frames: &[EncodedFrame],
    timescale: Option<u64>,
) -> Vec<Option<u64>> {
    let mut group_durations_us = Vec::new();
    for frame in frames {
        if !frame.is_keyframe {
            continue;
        }
        group_durations_us
            .push(tracker.observe_keyframe(frame_timestamp_us(frame.timestamp, timescale)));
    }
    group_durations_us
}

/// 1 つの入力フレームをエンコードする
///
/// 映像 Group の長さを時間ベースで決めるため、[`GopTracker::request_keyframe_if_due`]
/// の判定とエンコーダへのキーフレーム強制の受け渡しをここにまとめる。live capture と
/// MP4 再エンコードの両経路が本関数を通るため、どちらか一方だけ配線が外れた場合も
/// テストで検出できる。
///
/// `timestamp_us` は入力フレームのメディア時刻 (マイクロ秒)。エンコーダは先頭の出力
/// フレームへこの値を載せる。
pub(super) fn encode_video_input(
    encoder: &mut encoder::VideoEncoder,
    tracker: &mut GopTracker,
    frame: &VideoFrameOwned,
    timestamp_us: u64,
) -> Result<Vec<EncodedFrame>> {
    // 目標の Group 長を時間で決めるため、直前のキーフレームから `--gop-duration` が
    // 経過した入力フレームでキーフレームを強制する
    let force_keyframe = tracker.request_keyframe_if_due(timestamp_us);
    encoder.encode(frame, timestamp_us, force_keyframe)
}

/// 映像 LOC プロパティを構築する
///
/// `timescale` は入力ファイル由来のメディア時刻を送るときだけ渡す。live capture は
/// Unix epoch マイクロ秒を送るため `None` にし、`PROP_TIMESCALE` を付けない
/// (draft-ietf-moq-loc-05 §2.3.1.1 の既定)。
///
/// `timescale` を渡すときはキーフレームに限らず全 Object に `PROP_TIMESCALE` を付ける。
/// Timescale の無い Timestamp は Unix epoch マイクロ秒として解釈されるため
/// (draft-ietf-moq-loc-05 §2.3.1.1 / §2.3.1.2)、一部の Object にだけ付けると購読側が同じ
/// Track の中でメディア時刻と壁時計を取り違える。TIMESCALE の Scope は "Track, Object" であり
/// (§6.1 Table 1)、Object ごとに付与できる。この節番号はドラフト由来であり将来変更される
/// 可能性がある。
pub(super) fn build_video_loc_properties(
    frame: &EncodedFrame,
    timescale: Option<u64>,
) -> LocProperties {
    LocProperties::video_object(
        frame.timestamp,
        timescale,
        frame.is_keyframe,
        frame.video_config.as_deref(),
    )
}
