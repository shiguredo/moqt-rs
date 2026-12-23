//! 音声入力のエンコードと MOQT 送信

use super::*;

pub(super) struct AudioInputContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) namespace: &'a mut TrackNamespace,
    /// カタログの公開状態 (cmaf のカタログ確定前はメディアを保持する)
    pub(super) catalog: &'a mut CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    pub(super) cmaf: &'a mut Option<CmafPublishState>,
    pub(super) audio_encoder: &'a mut Option<AudioEncoder>,
    pub(super) audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    pub(super) audio_catch_up_logged_dropped_frames: &'a mut u64,
    pub(super) audio_samples_per_frame: &'a mut Option<usize>,
    pub(super) audio_timescale: &'a mut Option<u64>,
    pub(super) audio_config: &'a mut Option<Vec<u8>>,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) audio_frame_count: &'a mut u64,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) session_ended: &'a mut bool,
    pub(super) audio_pcm_buf: &'a mut Vec<i16>,
    pub(super) audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    pub(super) audio_fade_next_head: &'a mut bool,
    pub(super) audio_clock: &'a mut AudioTimestampClock,
    pub(super) capture_residuals: &'a mut CaptureClockResiduals,
    pub(super) audio_timeline: &'a mut AudioCaptureTimeline,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
    pub(super) audio_config_sent: &'a mut bool,
    /// 開いている音声の Subgroup writer (LOCMAF の音声だけが使う)
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// LOCMAF の音声 track の in-group 参照状態
    pub(super) locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    /// 直前に開始した映像 Group の ID (音声 Group をキーフレーム境界に揃えるために使う)
    pub(super) started_video_group_id: &'a mut Option<u64>,
    /// LOCMAF の音声 Group の境界を決める状態
    pub(super) locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
}

impl AudioInputContext<'_> {
    /// LOCMAF の音声 Object を送るための context を組み立てる
    pub(super) fn locmaf_audio(&mut self) -> LocmafAudioContext<'_> {
        LocmafAudioContext {
            namespace: &mut *self.namespace,
            audio_publish_target: &mut *self.audio_publish_target,
            audio_request_id: &mut *self.audio_request_id,
            data_plane: &mut *self.data_plane,
            handle: &mut *self.handle,
            client: &mut *self.client,
            peer_subscriptions: &mut *self.peer_subscriptions,
            audio_group_id: &mut *self.audio_group_id,
            current_audio_writer: &mut *self.current_audio_writer,
            locmaf_audio_group_state: &mut *self.locmaf_audio_group_state,
            media_cache: &mut *self.media_cache,
            session_ended: &mut *self.session_ended,
        }
    }
}

/// 音声入力が閉じたときに、フェード用に保持している最後のチャンクを送るための context
///
/// LOCMAF の音声は [`flush_locmaf_audio_fade`] が扱うため、この context には LOCMAF の
/// 送出に必要な状態を持たせない。
pub(super) struct AudioFadeContext<'a> {
    pub(super) config: &'a mut Config,
    /// カタログの公開状態 (未公開のメディアを送出しないために使う)
    pub(super) catalog: &'a mut CatalogState,
    /// cmaf の配信状態
    pub(super) cmaf: &'a mut Option<CmafPublishState>,
    pub(super) audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    pub(super) audio_encoder: &'a mut Option<AudioEncoder>,
    pub(super) audio_config_sent: &'a mut bool,
    pub(super) audio_timescale: &'a mut Option<u64>,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) namespace: &'a mut TrackNamespace,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) audio_config: &'a mut Option<Vec<u8>>,
    pub(super) client: &'a mut MoqtClient,
}

/// フェード用に保持している最後の音声チャンクを cmaf / loc として送る
///
/// LOCMAF の音声は [`flush_locmaf_audio_fade`] が送る。
pub(super) async fn flush_audio_fade(context: AudioFadeContext<'_>) -> Result<()> {
    let AudioFadeContext {
        config,
        catalog,
        cmaf,
        audio_fade_pending,
        audio_encoder,
        audio_config_sent,
        audio_timescale,
        audio_publish_target,
        handle,
        data_plane,
        audio_request_id,
        audio_group_id,
        namespace,
        media_cache,
        audio_config,
        client,
    } = context;
    // カタログの初回送出が完了していない cmaf では、未公開のメディアを送出しない
    if is_deferred_packaging(config.packaging) && !catalog.publication.can_publish_media() {
        return Ok(());
    }
    let Some((chunk, timestamp)) = audio_fade_pending.take() else {
        return Ok(());
    };
    let encoder = audio_encoder.as_mut().expect("audio encoder enabled");
    let encoded = encoder.encode(&chunk).await?;
    // cmaf は 1 sample を 1 chunk として組み立て、Properties を載せない。フェードの chunk も
    // 同じ音声 track の組み立て状態 (sequence_number と直前の tfdt) の続きから組む
    let (payload, properties) = if config.packaging == Packaging::Cmaf {
        let payload = build_cmaf_audio_chunk(cmaf, &encoded, timestamp)?;
        (payload, LocProperties::new())
    } else {
        let audio_config = if *audio_config_sent {
            None
        } else {
            audio_config.as_deref()
        };
        (
            encoded,
            build_audio_loc_properties(timestamp, *audio_timescale, audio_config),
        )
    };
    let has_properties = !is_deferred_packaging(config.packaging);
    // request 単位移行で side session へ移した track は、その session の
    // handle / data plane で Object を送る ([`publish_sink`])
    let (audio_handle, audio_data_plane) =
        publish_sink(audio_publish_target.as_ref(), handle, data_plane);
    if config.audio_datagram && has_properties {
        let mut writer = DatagramWriter::new(
            audio_handle,
            audio_data_plane,
            audio_request_id.expect("audio request_id enabled"),
            AUDIO_TRACK_ALIAS,
            *audio_group_id,
            DEFAULT_PUBLISHER_PRIORITY,
            config.datagram_max_size,
            config.audio_redundancy,
        );
        let object_location = writer.next_object_location();
        let outcome = writer.write_object(&payload, &properties).await?;
        if outcome == ObjectFilterOutcome::Pass {
            *audio_config_sent = true;
            media_cache.insert(
                namespace,
                AUDIO_TRACK_NAME.as_bytes(),
                object_location,
                &properties,
                payload.into(),
            )?;
        }
    } else {
        let audio_request_id = audio_request_id.expect("audio request_id enabled");
        let mut writer = SubgroupWriter::new(
            audio_handle,
            audio_data_plane,
            audio_request_id,
            AUDIO_TRACK_ALIAS,
            *audio_group_id,
            SubgroupIdMode::Zero,
            0,
            DEFAULT_PUBLISHER_PRIORITY,
            has_properties,
            publish_start_location(client, audio_publish_target.as_ref(), audio_request_id),
        )
        .await?;
        let object_location = writer.next_object_location();
        let outcome = writer.write_object(&payload, &properties).await?;
        if outcome == ObjectFilterOutcome::Pass {
            *audio_config_sent = true;
            if has_properties {
                media_cache.insert(
                    namespace,
                    AUDIO_TRACK_NAME.as_bytes(),
                    object_location,
                    &properties,
                    payload.into(),
                )?;
            } else {
                media_cache.insert_without_properties(
                    namespace,
                    AUDIO_TRACK_NAME.as_bytes(),
                    object_location,
                    payload.into(),
                );
            }
        }
        writer
            .finish(publish_start_location(
                client,
                audio_publish_target.as_ref(),
                audio_request_id,
            ))
            .await?;
    }
    Ok(())
}

/// フェード用に保持している最後の音声チャンクを LOCMAF の Object として送る
///
/// LOCMAF の音声も音声エンコーダを通り、フェードのために 1 チャンクを保持している。
/// 入力が尽きたときにここで捨てると、最後の 1 フレームが無言で失われる。
///
/// 開いたままの subgroup は終了処理 (`finish_publish_streams`) が閉じる。
pub(super) async fn flush_locmaf_audio_fade(context: &mut AudioInputContext<'_>) -> Result<()> {
    // カタログの初回送出が完了していない LOCMAF では、未公開のメディアを送出しない
    if !context.catalog.publication.can_publish_media() {
        return Ok(());
    }
    let Some((chunk, timestamp)) = context.audio_fade_pending.take() else {
        return Ok(());
    };
    let encoder = context
        .audio_encoder
        .as_mut()
        .expect("audio encoder enabled");
    let encoded = encoder.encode(&chunk).await?;
    // 保持していたチャンクは直前に送った Object と時間的に連続している。新しい Group を
    // 始めるかは、通常のチャンクと同じ規則 (映像のキーフレーム境界、映像が無ければ時間窓) で
    // 決める (draft-einarsson-moq-locmaf-02 §3)
    let starts_group = context
        .locmaf_audio_grouping
        .starts_group(LocmafAudioGroupBoundary {
            video_enabled: context.config.video_enabled,
            started_video_group_id: *context.started_video_group_id,
            writer_open: context.current_audio_writer.is_some(),
            timestamp,
            timescale: locmaf_audio_timescale(context.cmaf)?,
            gop_duration_ms: context.config.gop_duration_ms,
        });
    // TIMESTAMP が壁時計なら送信の遅れを記録できる。再エンコードの TIMESTAMP は入力の
    // メディア時刻であり、読んだ壁時計との差が遅れにならない
    let send_timing = if context.audio_timescale.is_some() {
        AudioSendTiming::Media
    } else {
        AudioSendTiming::WallClock {
            timestamp_us: i64::try_from(timestamp).unwrap_or(i64::MAX),
            duration_us: i64::try_from(samples_to_micros(
                context
                    .audio_samples_per_frame
                    .expect("audio samples_per_frame enabled") as u64,
                AUDIO_SAMPLE_RATE,
            ))
            .unwrap_or(i64::MAX),
        }
    };
    let chunk = build_locmaf_audio_chunk(&mut *context.cmaf, encoded, timestamp)?;
    let mut locmaf = context.locmaf_audio();
    let sent = send_locmaf_audio_input(
        &mut locmaf,
        LocmafInput::Chunk {
            chunk: Box::new(chunk),
            starts_group,
        },
    )
    .await?;
    // 送った Object を通常の音声と同じ統計へ記録する
    if let Some(sent) = sent {
        record_audio_object_sent(
            &mut *context.audio_publish_catch_up,
            &mut *context.audio_frame_count,
            send_timing,
            sent,
        );
    }
    Ok(())
}

/// 音声入力が閉じたときの終了処理
///
/// フェードのために保持している最後のチャンクを送ってからループを抜ける。
pub(super) async fn finish_audio_input(context: &mut AudioInputContext<'_>) -> Result<()> {
    tracing::info!("Audio input channel closed");
    // フェードのために符号化へ渡すチャンクを 1 つ保持している。送らないと最後の 1 フレームが
    // 失われるため、packaging に応じた経路で送ってから閉じる。LOCMAF の音声も音声エンコーダを
    // 通るため、ここで送る対象になる
    let outcome = if context.config.packaging == Packaging::Locmaf {
        flush_locmaf_audio_fade(context).await
    } else {
        let AudioInputContext {
            config,
            namespace,
            catalog,
            cmaf,
            audio_encoder,
            audio_timescale,
            audio_config,
            handle,
            audio_group_id,
            audio_fade_pending,
            audio_config_sent,
            media_cache,
            audio_publish_target,
            audio_request_id,
            data_plane,
            client,
            ..
        } = context;
        flush_audio_fade(AudioFadeContext {
            config,
            catalog,
            cmaf,
            audio_fade_pending,
            audio_encoder,
            audio_config_sent,
            audio_timescale,
            audio_publish_target,
            handle,
            data_plane,
            audio_request_id,
            audio_group_id,
            namespace,
            media_cache,
            audio_config,
            client,
        })
        .await
    };
    if let Err(e) = outcome {
        tracing::warn!("Failed to flush the held audio chunk: {e}");
    }
    Ok(())
}

/// 音声入力の変換・エンコード・送信の本体
pub(super) struct AudioProcessContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) namespace: &'a mut TrackNamespace,
    /// カタログの公開状態 (cmaf のカタログ確定前はメディアを保持する)
    pub(super) catalog: &'a mut CatalogState,
    /// cmaf の配信状態
    pub(super) cmaf: &'a mut Option<CmafPublishState>,
    pub(super) audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    pub(super) audio_catch_up_logged_dropped_frames: &'a mut u64,
    pub(super) audio_timescale: &'a mut Option<u64>,
    pub(super) audio_config: &'a mut Option<Vec<u8>>,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) audio_frame_count: &'a mut u64,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) audio_pcm_buf: &'a mut Vec<i16>,
    pub(super) audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    pub(super) audio_fade_next_head: &'a mut bool,
    pub(super) audio_timeline: &'a mut AudioCaptureTimeline,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
    pub(super) audio_encoder: &'a mut Option<AudioEncoder>,
    pub(super) audio_config_sent: &'a mut bool,
    /// 開いている音声の Subgroup writer (LOCMAF の音声だけが使う)
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// LOCMAF の音声 track の in-group 参照状態
    pub(super) locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    /// 直前に開始した映像 Group の ID (音声 Group をキーフレーム境界に揃えるために使う)
    pub(super) started_video_group_id: &'a mut Option<u64>,
    /// LOCMAF の音声 Group の境界を決める状態
    pub(super) locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
    /// session が終了したかどうか
    pub(super) session_ended: &'a mut bool,
}

/// 音声 PCM をチャンクごとにエンコードして送信する
pub(super) struct AudioPeerContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) audio_timescale: &'a mut Option<u64>,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
}

/// 受信 SUBSCRIBE の peer へ音声 Object を送る
/// peer へ音声 Object を datagram で送る
pub(super) async fn send_audio_to_peer_datagram(
    config: &mut Config,
    handle: &mut StreamHandle,
    data_plane: &mut DataPlaneHandle,
    audio_group_id: &mut u64,
    peer: &mut PeerSubscription,
    encoded: &[u8],
    properties: &LocProperties,
) -> Result<()> {
    let mut writer = DatagramWriter::new(
        handle,
        data_plane,
        peer.request_id,
        peer.alias,
        *audio_group_id,
        DEFAULT_PUBLISHER_PRIORITY,
        config.datagram_max_size,
        config.audio_redundancy,
    );
    let outcome = writer.write_object(encoded, properties).await;
    match outcome {
        Ok(outcome) => {
            if outcome == ObjectFilterOutcome::Pass {
                peer.audio_config_sent = true;
            }
        }
        Err(e) => {
            if is_peer_stream_reset(&e) {
                // datagram は Session の outgoing stream 追跡
                // (`data_streams.outgoing`) を持たないため、
                // 終端通知 (`send_data_stream_closed`) の対象外である
                tracing::info!(
                    "Peer audio datagram was reset by peer; dropping the subscription: request_id={}",
                    peer.request_id
                );
                peer.ended = true;
            } else {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// peer へ音声 Object を stream で送る
pub(super) struct AudioPeerStreamContext<'a> {
    /// session の stream handle
    pub(super) handle: &'a mut StreamHandle,
    /// data plane の handle
    pub(super) data_plane: &'a mut DataPlaneHandle,
    /// 音声の Group ID
    pub(super) audio_group_id: &'a mut u64,
    /// 購読フィルタの開始位置を引くための client
    pub(super) client: &'a mut MoqtClient,
    /// 送信先の購読
    pub(super) peer: &'a mut PeerSubscription,
    /// 送る Object の Properties (cmaf では空)
    pub(super) properties: &'a LocProperties,
    /// Subgroup に Properties を載せるか (cmaf では偽)
    pub(super) has_properties: bool,
}

pub(super) async fn send_audio_to_peer_stream(
    context: AudioPeerStreamContext<'_>,
    encoded: &[u8],
) -> Result<()> {
    let AudioPeerStreamContext {
        handle,
        data_plane,
        audio_group_id,
        client,
        peer,
        properties,
        has_properties,
    } = context;
    let writer_result = SubgroupWriter::new(
        handle,
        data_plane,
        peer.request_id,
        peer.alias,
        *audio_group_id,
        SubgroupIdMode::Zero,
        0,
        DEFAULT_PUBLISHER_PRIORITY,
        has_properties,
        client.subscription_filter_start(peer.request_id),
    )
    .await;
    match writer_result {
        Ok(mut writer) => {
            let (write_error, write_passed) = match writer.write_object(encoded, properties).await {
                Ok(outcome) => (None, outcome == ObjectFilterOutcome::Pass),
                Err(e) => (Some(e), false),
            };
            let finish_error = writer
                .finish(client.subscription_filter_start(peer.request_id))
                .await
                .err();
            if let Some(e) = write_error.or(finish_error) {
                if is_peer_stream_reset(&e) {
                    // writer の `write_object` / `finish` は、失敗を
                    // 返す前に Session へ終端を通知済みである。writer を
                    // 捨てても Session の追跡は終端される
                    tracing::info!(
                        "Peer audio stream was reset by peer; dropping the subscription: request_id={}",
                        peer.request_id
                    );
                    peer.ended = true;
                } else {
                    return Err(e);
                }
            } else if write_passed {
                peer.audio_config_sent = true;
            }
        }
        Err(e) => {
            if is_transport_session_end(&e) {
                return Err(e);
            }
            tracing::warn!(
                "Failed to open a peer audio stream: request_id={}, {e}",
                peer.request_id
            );
        }
    }
    Ok(())
}

pub(super) async fn send_audio_to_peer_subscriptions(
    context: AudioPeerContext<'_>,
    timestamp: u64,
    audio_config: Option<&[u8]>,
    _properties: &LocProperties,
    encoded: &[u8],
) -> Result<()> {
    let AudioPeerContext {
        config,
        audio_timescale,
        peer_subscriptions,
        handle,
        audio_group_id,
        data_plane,
        client,
    } = context;
    // cmaf の Object は Properties を載せない。audio_config は LOC の Audio Config
    // プロパティのための値であり、cmaf では使わない
    let has_properties = !is_deferred_packaging(config.packaging);
    for peer in peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Audio || peer.ended {
            continue;
        }
        let audio_config_for_peer = if peer.audio_config_sent {
            None
        } else {
            audio_config
        };
        let peer_properties = if has_properties {
            build_audio_loc_properties(timestamp, *audio_timescale, audio_config_for_peer)
        } else {
            LocProperties::new()
        };
        if config.audio_datagram && has_properties {
            send_audio_to_peer_datagram(
                config,
                handle,
                data_plane,
                audio_group_id,
                peer,
                encoded,
                &peer_properties,
            )
            .await?;
        } else {
            send_audio_to_peer_stream(
                AudioPeerStreamContext {
                    handle,
                    data_plane,
                    audio_group_id,
                    client,
                    peer,
                    properties: &peer_properties,
                    has_properties,
                },
                encoded,
            )
            .await?;
        }
    }
    Ok(())
}

pub(super) struct AudioSendContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) namespace: &'a mut TrackNamespace,
    pub(super) audio_config_sent: &'a mut bool,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
}

/// 音声 Object を datagram または stream で送信する
/// 音声 Object を datagram で送信する
pub(super) async fn send_audio_datagram(
    context: AudioDatagramContext<'_>,
    encoded: &Bytes,
    properties: &LocProperties,
) -> Result<AudioObjectSent> {
    let AudioDatagramContext {
        config,
        namespace,
        audio_config_sent,
        media_cache,
        audio_publish_target,
        audio_request_id,
        audio_group_id,
        handle,
        data_plane,
    } = context;
    let (audio_handle, audio_data_plane) =
        publish_sink(audio_publish_target.as_ref(), handle, data_plane);
    let audio_request_id = audio_request_id.expect("audio request id enabled");
    // datagram の送信は完了が返らない (fire-and-forget)。書き込みの
    // 戻りを完了とみなすため、投入の直前の時刻を控える
    let queued_wall_clock_ms = wall_clock_now_us()? / 1_000;
    let mut writer = DatagramWriter::new(
        audio_handle,
        audio_data_plane,
        audio_request_id,
        AUDIO_TRACK_ALIAS,
        *audio_group_id,
        DEFAULT_PUBLISHER_PRIORITY,
        config.datagram_max_size,
        config.audio_redundancy,
    );
    let object_location = writer.next_object_location();
    let outcome = writer.write_object(encoded, properties).await?;
    // datagram は完了が返らないため、書き込みの戻りを送出の完了とみなす
    let completed_wall_clock_ms = wall_clock_now_us()? / 1_000;
    if outcome == ObjectFilterOutcome::Pass {
        *audio_config_sent = true;
        media_cache.insert(
            namespace,
            AUDIO_TRACK_NAME.as_bytes(),
            object_location,
            properties,
            encoded.clone(),
        )?;
    }
    Ok(AudioObjectSent {
        outcome,
        queued_wall_clock_ms,
        completed_wall_clock_ms,
    })
}

/// 音声 Object を stream で送信する
pub(super) async fn send_audio_stream(
    context: AudioStreamContext<'_>,
    encoded: &Bytes,
    properties: &LocProperties,
    has_properties: bool,
) -> Result<AudioObjectSent> {
    let AudioStreamContext {
        namespace,
        audio_config_sent,
        media_cache,
        audio_publish_target,
        audio_request_id,
        audio_group_id,
        handle,
        data_plane,
        client,
    } = context;
    let (audio_handle, audio_data_plane) =
        publish_sink(audio_publish_target.as_ref(), handle, data_plane);
    let audio_request_id = audio_request_id.expect("audio request id enabled");
    let start_location =
        publish_start_location(client, audio_publish_target.as_ref(), audio_request_id);
    // has_properties は SUBGROUP_HEADER の PROPERTIES ビットに対応し、
    // ヘッダと全オブジェクトで一致が必須 (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header))
    // LOC の音声ストリームは毎フレーム LOC プロパティを付与し、cmaf は Properties を
    // 載せない
    // ストリームの生成と書き込みの待ち (backpressure) を含めて測る
    let queued_wall_clock_ms = wall_clock_now_us()? / 1_000;
    let mut writer = SubgroupWriter::new(
        audio_handle,
        audio_data_plane,
        audio_request_id,
        AUDIO_TRACK_ALIAS,
        *audio_group_id,
        SubgroupIdMode::Zero,
        0,
        DEFAULT_PUBLISHER_PRIORITY,
        has_properties,
        start_location,
    )
    .await?;
    let object_location = writer.next_object_location();
    let outcome = writer.write_object(encoded, properties).await?;
    if outcome == ObjectFilterOutcome::Pass {
        *audio_config_sent = true;
        if has_properties {
            media_cache.insert(
                namespace,
                AUDIO_TRACK_NAME.as_bytes(),
                object_location,
                properties,
                encoded.clone(),
            )?;
        } else {
            media_cache.insert_without_properties(
                namespace,
                AUDIO_TRACK_NAME.as_bytes(),
                object_location,
                encoded.clone(),
            );
        }
    }
    writer
        .finish(publish_start_location(
            client,
            audio_publish_target.as_ref(),
            audio_request_id,
        ))
        .await?;
    let completed_wall_clock_ms = wall_clock_now_us()? / 1_000;
    Ok(AudioObjectSent {
        outcome,
        queued_wall_clock_ms,
        completed_wall_clock_ms,
    })
}

pub(super) struct AudioDatagramContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) namespace: &'a mut TrackNamespace,
    pub(super) audio_config_sent: &'a mut bool,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) data_plane: &'a mut DataPlaneHandle,
}

pub(super) struct AudioStreamContext<'a> {
    pub(super) namespace: &'a mut TrackNamespace,
    pub(super) audio_config_sent: &'a mut bool,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
}

pub(super) async fn send_audio_object(
    context: AudioSendContext<'_>,
    encoded: &Bytes,
    properties: &LocProperties,
) -> Result<AudioObjectSent> {
    let AudioSendContext {
        config,
        namespace,
        audio_config_sent,
        media_cache,
        audio_publish_target,
        audio_request_id,
        audio_group_id,
        handle,
        data_plane,
        client,
    } = context;
    let (_audio_handle, _audio_data_plane) =
        publish_sink(audio_publish_target.as_ref(), handle, data_plane);
    // cmaf の Object は Subgroup 0 に置く (draft-ietf-moq-msf-02 §6)。音声も datagram を
    // 使わず subgroup で送り、Properties を載せない (draft-ietf-moq-cmsf-02 §3.3)
    let has_properties = !is_deferred_packaging(config.packaging);
    if config.audio_datagram && has_properties {
        return send_audio_datagram(
            AudioDatagramContext {
                config: &mut *config,
                namespace: &mut *namespace,
                audio_config_sent: &mut *audio_config_sent,
                media_cache: &mut *media_cache,
                audio_publish_target: &mut *audio_publish_target,
                audio_request_id: &mut *audio_request_id,
                audio_group_id: &mut *audio_group_id,
                handle: &mut *handle,
                data_plane: &mut *data_plane,
            },
            encoded,
            properties,
        )
        .await;
    }
    send_audio_stream(
        AudioStreamContext {
            namespace: &mut *namespace,
            audio_config_sent: &mut *audio_config_sent,
            media_cache: &mut *media_cache,
            audio_publish_target: &mut *audio_publish_target,
            audio_request_id: &mut *audio_request_id,
            audio_group_id: &mut *audio_group_id,
            handle: &mut *handle,
            data_plane: &mut *data_plane,
            client: &mut *client,
        },
        encoded,
        properties,
        has_properties,
    )
    .await
}

pub(super) struct AudioEncodeContext<'a> {
    pub(super) audio_pcm_buf: &'a mut Vec<i16>,
    pub(super) audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    pub(super) audio_catch_up_logged_dropped_frames: &'a mut u64,
    pub(super) audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    pub(super) audio_fade_next_head: &'a mut bool,
}

/// バッファから 1 チャンクを取り出してエンコードする
pub(super) async fn encode_audio_chunk(
    encoder: &mut AudioEncoder,
    context: AudioEncodeContext<'_>,
    samples_per_frame: usize,
    accepted: bool,
    timestamp: u64,
    duration_us: u64,
) -> Result<Option<(Vec<u8>, u64)>> {
    let AudioEncodeContext {
        audio_pcm_buf,
        audio_publish_catch_up,
        audio_catch_up_logged_dropped_frames,
        audio_fade_pending,
        audio_fade_next_head,
    } = context;
    let chunk: Vec<i16> = audio_pcm_buf.drain(..samples_per_frame).collect();
    if !accepted {
        let stats = audio_publish_catch_up.snapshot();
        // 状態が変わったときだけログに出す (毎フレーム出すとログが埋まる)
        if stats.dropped_frames != *audio_catch_up_logged_dropped_frames {
            *audio_catch_up_logged_dropped_frames = stats.dropped_frames;
            tracing::warn!(
                "Dropping audio chunks to catch up (dropped_frames={}, dropped_ms={}, lag_ms={:?}, pending_ms={}, starts={})",
                stats.dropped_frames,
                stats.dropped_ms,
                stats.lag_ms,
                stats.pending_ms,
                stats.catch_up_starts,
            );
        }
    }
    // 棄却で飛んだ境目をフェードで繋ぐ。保持しているチャンクを符号化する
    // 直前に、次のチャンクの判定を見て末尾を落とす。捨てた直後のチャンクは
    // 先頭を落とす
    let to_encode = match (audio_fade_pending.take(), accepted) {
        (Some((mut held, held_timestamp)), false) => {
            fade_splice_edge_i16(
                &mut [held.as_mut_slice()],
                AUDIO_SAMPLE_RATE,
                AudioSpliceEdge::Tail,
            );
            *audio_fade_next_head = true;
            Some((held, held_timestamp))
        }
        (Some((held, held_timestamp)), true) => {
            *audio_fade_pending = Some((
                fade_chunk_head_if_dropped(chunk, audio_fade_next_head),
                timestamp,
            ));
            Some((held, held_timestamp))
        }
        (None, false) => {
            *audio_fade_next_head = true;
            None
        }
        (None, true) => {
            *audio_fade_pending = Some((
                fade_chunk_head_if_dropped(chunk, audio_fade_next_head),
                timestamp,
            ));
            None
        }
    };
    let Some((chunk, timestamp)) = to_encode else {
        return Ok(None);
    };
    let encoded = encoder.encode(&chunk).await?;
    audio_publish_catch_up.record_encoded_chunk(AudioPublishCatchUpChunk {
        timestamp_us: i64::try_from(timestamp).unwrap_or(i64::MAX),
        duration_us: Some(i64::try_from(duration_us).unwrap_or(i64::MAX)),
    });
    // 最初の audio object にだけ Audio Config を付与する。
    // フィルタ不通過で Skip された場合は次回のオブジェクトに付与し直す
    // (Skip 時に audio_config_sent を立てると Audio Config が永遠に届かず、
    // フィルタを通過する後続フレームが Opus デコード不能になる)。
    Ok(Some((encoded, timestamp)))
}

pub(super) struct AudioDeliverContext<'a> {
    pub(super) config: &'a mut Config,
    pub(super) namespace: &'a mut TrackNamespace,
    /// cmaf の配信状態 (chunk の組み立てに使う)
    pub(super) cmaf: &'a mut Option<CmafPublishState>,
    pub(super) audio_config_sent: &'a mut bool,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) audio_frame_count: &'a mut u64,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) client: &'a mut MoqtClient,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) audio_timescale: &'a mut Option<u64>,
    pub(super) audio_config: &'a mut Option<Vec<u8>>,
    /// 開いている音声の Subgroup writer (LOCMAF の音声だけが使う)
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// LOCMAF の音声 track の in-group 参照状態
    pub(super) locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    /// 直前に開始した映像 Group の ID (音声 Group をキーフレーム境界に揃えるために使う)
    pub(super) started_video_group_id: &'a mut Option<u64>,
    /// LOCMAF の音声 Group の境界を決める状態
    pub(super) locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
    /// session が終了したかどうか
    pub(super) session_ended: &'a mut bool,
}

/// live LOCMAF の音声 chunk の decode timeline の直前の状態
///
/// draft-einarsson-moq-locmaf-02 §12.2 は delta header の BMDT を直前の chunk の effective な
/// sample duration の合計から導出する。導出が成り立つのは decode timeline が連続している
/// 場合だけであり、CMAF もその連続性を要求する。
#[derive(Debug, Clone, Copy)]
pub(super) struct AudioDecodeTimeline {
    /// 直前の chunk の BMDT
    pub(super) base_media_decode_time: u64,
    /// 直前の chunk の尺 (音声 track の timescale)
    pub(super) duration: u32,
}

impl AudioDecodeTimeline {
    /// 次の chunk の BMDT を決め、状態をその値へ進める
    ///
    /// capture の TIMESTAMP が直前の chunk の終端から半チャンク以内なら、capture の時計の
    /// 揺れとみなして終端に揃える。離れている場合は chunk の取りこぼしや入力の splice に
    /// よる不連続とみなし、TIMESTAMP をそのまま使う。不連続とみなした chunk は導出値と
    /// 一致しないため、呼び出し側は full header で送る (§12.2)。
    pub(super) fn advance(&mut self, timestamp: u64, duration: u32) -> u64 {
        let expected = self
            .base_media_decode_time
            .saturating_add(u64::from(self.duration));
        // 取りこぼしは 1 chunk 以上 (この実装では 20 ms) のずれになるため、半チャンクを
        // 境にすれば時計の揺れと不連続を分けられる
        let tolerance = u64::from(duration) / 2;
        let base_media_decode_time = if timestamp.abs_diff(expected) <= tolerance {
            expected
        } else {
            timestamp
        };
        self.base_media_decode_time = base_media_decode_time;
        self.duration = duration;
        base_media_decode_time
    }
}

/// cmaf の音声 1 sample を chunk に組み立てる
///
/// `--clear-key` が設定されている場合は full-sample で暗号化し、chunk の moof に
/// `senc` / `saiz` / `saio` を載せる。
///
/// # Errors
///
/// cmaf の配信状態か音声 track が無い、または track の writer が cmaf 用でない場合に
/// エラーになる。
pub(super) fn build_cmaf_audio_chunk(
    cmaf: &mut Option<CmafPublishState>,
    encoded: &[u8],
    timestamp: u64,
) -> Result<Vec<u8>> {
    let cmaf = cmaf
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
    let encryption = cmaf.encryption.as_ref();
    let (payload, encryption_info) = match encryption {
        Some(encryption) => {
            let (payload, info) = encrypt_cmaf_sample(encryption, encoded, Vec::new())?;
            (Cow::Owned(payload), Some(info))
        }
        None => (Cow::Borrowed(encoded), None),
    };
    let track = cmaf
        .audio
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF audio track is not configured".to_string()))?;
    let duration = track.duration;
    let (payload, _) = match &mut track.writer {
        DeferredTrackWriter::Cmaf(writer) => match encryption_info.as_ref() {
            Some(encryption_info) => writer.write_with_encryption(
                &payload,
                duration,
                true,
                timestamp,
                Some(encryption_info),
            )?,
            None => writer.write(&payload, duration, true, timestamp)?,
        },
        // LOCMAF の音声は 1 sample = 1 Object であり、この経路を通らない
        DeferredTrackWriter::Locmaf(_) => {
            return Err(Error::Other(
                "CMAF packaging is not initialized for the audio track".to_string(),
            ));
        }
    };
    Ok(payload)
}

/// LOCMAF の音声 1 サンプルを、暗号化して chunk に組み立てる
///
/// 音声は full-sample 暗号化なので subsample を渡さない。ライブ入力の通常の音声と、
/// 入力が尽きたときに送る [`flush_locmaf_audio_fade`] の最後のチャンクが同じ組み立てを通る。
///
/// # Errors
///
/// LOCMAF の配信状態か音声 track が無い、または track の writer が LOCMAF 用でない場合に
/// エラーになる。
pub(super) fn build_locmaf_audio_chunk(
    cmaf: &mut Option<CmafPublishState>,
    encoded: impl Into<Bytes>,
    timestamp: u64,
) -> Result<LocmafChunk> {
    let encoded = encoded.into();
    let cmaf = cmaf
        .as_mut()
        .ok_or_else(|| Error::Other("LOCMAF publishing state is not initialized".to_string()))?;
    let encryption = cmaf.encryption.as_ref();
    let track = cmaf
        .audio
        .as_mut()
        .ok_or_else(|| Error::Other("LOCMAF audio track is not configured".to_string()))?;
    let (payload, cenc) = match encryption {
        Some(encryption) => {
            let (payload, cenc) = encrypt_locmaf_sample(encryption, &encoded, Vec::new())?;
            (Some(Bytes::from(payload)), Some(cenc))
        }
        None => (None, None),
    };
    let duration = track.duration;
    // live capture の TIMESTAMP は capture の時計の補正で数百マイクロ秒揺れる。LOCMAF の
    // delta header は直前の chunk の尺から BMDT を導出するため (§12.2)、揺れを吸収して
    // decode timeline を連続させる
    let timestamp = match track.decode_timeline.as_mut() {
        Some(timeline) => timeline.advance(timestamp, duration),
        None => {
            track.decode_timeline = Some(AudioDecodeTimeline {
                base_media_decode_time: timestamp,
                duration,
            });
            timestamp
        }
    };
    let mdat_payload = match payload {
        Some(payload) => payload,
        None => encoded,
    };
    match &mut track.writer {
        // 平文の配信ではサンプルをそのまま渡し、chunk の `mdat_payload` へ所有権を移す
        DeferredTrackWriter::Locmaf(writer) => {
            Ok(writer.write(mdat_payload, duration, true, timestamp, cenc)?)
        }
        DeferredTrackWriter::Cmaf(_) => Err(Error::Other(
            "LOCMAF packaging is not initialized for the audio track".to_string(),
        )),
    }
}

/// LOCMAF の音声 track の timescale を返す
///
/// 音声 Group の時間窓を track の timescale へ換算するために使う。
///
/// # Errors
///
/// LOCMAF の配信状態か音声 track が無い場合にエラーになる。
pub(super) fn locmaf_audio_timescale(cmaf: &Option<CmafPublishState>) -> Result<u32> {
    cmaf.as_ref()
        .and_then(|cmaf| cmaf.audio.as_ref())
        .map(|track| track.timescale)
        .ok_or_else(|| Error::Other("LOCMAF audio track is not configured".to_string()))
}

/// 音声 Group の境界を決める入力
pub(super) struct LocmafAudioGroupBoundary {
    /// 映像を配信するか
    pub(super) video_enabled: bool,
    /// 直前に開始した映像 Group の ID
    ///
    /// 映像の Group が始まるたびに進むため、音声側はこの値の変化でキーフレーム境界を
    /// 観測する。`None` はまだ映像の Group が始まっていないことを表す。
    pub(super) started_video_group_id: Option<u64>,
    /// 音声の Subgroup writer が開いているか
    ///
    /// 開いていない場合 (最初の Object、peer の reset の直後) は、その Object から
    /// Group を始める必要がある。
    pub(super) writer_open: bool,
    /// 送ろうとしている Object の TIMESTAMP (音声 track の timescale)
    pub(super) timestamp: u64,
    /// 音声 track の timescale
    pub(super) timescale: u32,
    /// 時間窓で区切るときの長さ (ms)
    pub(super) gop_duration_ms: u32,
}

/// 音声 Group の境界の基準
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocmafAudioGroupAnchor {
    /// 映像の Group。`None` は音声 Group を開始した時点で映像の Group が無かったことを表す
    Video(Option<u64>),
    /// 時間窓。音声 Group の先頭 Object の TIMESTAMP を起点にする
    Time(u64),
}

/// LOCMAF の音声 Group の境界を決める状態
///
/// draft-einarsson-moq-locmaf-02 §3 は「Audio MOQT groups typically have the same
/// duration as the video MOQT groups with which they will be muxed, to enable joint
/// tune-in.」とし、Group の境界をランダムアクセスポイントに揃える。ライブ LOCMAF の音声は
/// 1 sample ごとに Group を進めず、映像を配信するときはキーフレームで始まる映像の Group に、
/// 映像を配信しないときは `--gop-duration` の時間窓に揃える。
///
/// 同じ Group の Object は単一の Subgroup に載せ、Group の先頭 Object だけを full LOCMAF
/// chunk にする (§3 の MUST)。音声の Group を跨ぐときは [`begin_locmaf_audio_group`] が
/// [`LocmafGroupState::reset`] を呼び、参照状態を捨てて次の Object を full header にする。
pub(super) struct LocmafAudioGrouping {
    /// 直近に開始した音声 Group の境界の基準
    pub(super) anchor: Option<LocmafAudioGroupAnchor>,
}

impl LocmafAudioGrouping {
    /// 音声 Group をまだ開始していない状態を作る
    pub(super) fn new() -> Self {
        Self { anchor: None }
    }

    /// この音声 Object で新しい Group を始めるかを返す
    ///
    /// 始める場合は境界の基準を更新する。境界を跨いだ呼び出しは、その Object を
    /// full LOCMAF chunk として送る (draft-einarsson-moq-locmaf-02 §3 / §7.1)。
    pub(super) fn starts_group(&mut self, boundary: LocmafAudioGroupBoundary) -> bool {
        let starts = if !boundary.writer_open {
            // Subgroup writer が無いときは、どの Object からでも Group を開き直す必要がある
            true
        } else if boundary.video_enabled {
            // 映像の Group が進んだら次の音声 Object から新しい Group にする。映像の Group は
            // キーフレームで始まるため、これで音声の Group もキーフレーム境界に揃う
            !matches!(
                self.anchor,
                Some(LocmafAudioGroupAnchor::Video(id)) if id == boundary.started_video_group_id
            )
        } else {
            // 映像が無いため時間窓で区切る
            !self.within_window(&boundary)
        };
        if starts {
            self.anchor = Some(if boundary.video_enabled {
                LocmafAudioGroupAnchor::Video(boundary.started_video_group_id)
            } else {
                LocmafAudioGroupAnchor::Time(boundary.timestamp)
            });
        }
        starts
    }

    /// TIMESTAMP が直近の Group の時間窓の中にあるかを返す
    pub(super) fn within_window(&self, boundary: &LocmafAudioGroupBoundary) -> bool {
        let Some(LocmafAudioGroupAnchor::Time(started)) = self.anchor else {
            return false;
        };
        // 窓の長さは track の timescale へ換算する。掛け算は ms と timescale のどちらも
        // u32 であり u64 に収まるが、念のため飽和させる
        let window = u64::from(boundary.gop_duration_ms)
            .saturating_mul(u64::from(boundary.timescale))
            / 1_000;
        match boundary.timestamp.checked_sub(started) {
            Some(elapsed) => elapsed < window,
            // TIMESTAMP が戻った (入力の周回など)。時間窓では連続していると見なせないため
            // 境界として扱う
            None => false,
        }
    }
}

/// エンコード済み音声 1 チャンクを送信し、購読・カウンタを更新する
pub(super) async fn deliver_audio_chunk(
    context: AudioDeliverContext<'_>,
    encoded: Bytes,
    timestamp: u64,
    send_timestamp_us: i64,
    send_duration_us: i64,
    is_reencode: bool,
) -> Result<()> {
    let AudioDeliverContext {
        config,
        namespace,
        cmaf,
        audio_config_sent,
        media_cache,
        audio_publish_catch_up,
        audio_publish_target,
        audio_request_id,
        audio_group_id,
        audio_frame_count,
        handle,
        data_plane,
        client,
        peer_subscriptions,
        audio_timescale,
        audio_config,
        current_audio_writer,
        locmaf_audio_group_state,
        started_video_group_id,
        locmaf_audio_grouping,
        session_ended,
    } = context;
    // Object の TIMESTAMP が壁時計かどうかは送信経路によらず同じ規則であり、送信統計の
    // 記録で使う。ここで 1 度だけ決める
    let send_timing = if is_reencode {
        AudioSendTiming::Media
    } else {
        AudioSendTiming::WallClock {
            timestamp_us: send_timestamp_us,
            duration_us: send_duration_us,
        }
    };
    // LOCMAF は暗号化したサンプルを LOCMAF Object にして、既存の LOCMAF 音声送信経路へ流す
    if config.packaging == Packaging::Locmaf {
        let chunk = build_locmaf_audio_chunk(cmaf, encoded, timestamp)?;
        // 音声の Group は Object ごとに進めない。映像を配信するときはキーフレームで始まる
        // 映像の Group に揃え、映像を配信しないときは `--gop-duration` の時間窓で区切る
        // (draft-einarsson-moq-locmaf-02 §3)
        let starts_group = locmaf_audio_grouping.starts_group(LocmafAudioGroupBoundary {
            video_enabled: config.video_enabled,
            started_video_group_id: *started_video_group_id,
            writer_open: current_audio_writer.is_some(),
            timestamp,
            timescale: locmaf_audio_timescale(cmaf)?,
            gop_duration_ms: config.gop_duration_ms,
        });
        let mut locmaf = LocmafAudioContext {
            namespace: &mut *namespace,
            audio_publish_target: &mut *audio_publish_target,
            audio_request_id: &mut *audio_request_id,
            data_plane: &mut *data_plane,
            handle: &mut *handle,
            client: &mut *client,
            peer_subscriptions: &mut *peer_subscriptions,
            audio_group_id: &mut *audio_group_id,
            current_audio_writer: &mut *current_audio_writer,
            locmaf_audio_group_state: &mut *locmaf_audio_group_state,
            media_cache: &mut *media_cache,
            session_ended: &mut *session_ended,
        };
        let sent = send_locmaf_audio_input(
            &mut locmaf,
            LocmafInput::Chunk {
                chunk: Box::new(chunk),
                starts_group,
            },
        )
        .await?;
        // LOCMAF の音声も通常の音声と同じ統計を通す。Group の全 Object を単一の Subgroup に
        // 載せるため、Object ごとの Group ID の加算はここでは行わない (Group の先頭で
        // `begin_locmaf_audio_group` が進める)
        if let Some(sent) = sent {
            record_audio_object_sent(audio_publish_catch_up, audio_frame_count, send_timing, sent);
        }
        return Ok(());
    }
    // cmaf は 1 sample を 1 chunk として組み立て、Properties を載せない。chunk のバイト列は
    // ここで 1 回だけ組み立て、PUBLISH / 受信 SUBSCRIBE / media_cache で同じものを使う
    let (payload, properties) = if config.packaging == Packaging::Cmaf {
        (
            Bytes::from(build_cmaf_audio_chunk(cmaf, &encoded, timestamp)?),
            LocProperties::new(),
        )
    } else {
        let audio_config = if *audio_config_sent {
            None
        } else {
            audio_config.as_deref()
        };
        (
            encoded,
            build_audio_loc_properties(timestamp, *audio_timescale, audio_config),
        )
    };
    // LOC draft-ietf-moq-loc-05 §4.1 (Application with one audio track): 1 音声フレーム = 1 Object = 1 Group
    let sent = send_audio_object(
        AudioSendContext {
            config: &mut *config,
            namespace: &mut *namespace,
            audio_config_sent: &mut *audio_config_sent,
            media_cache: &mut *media_cache,
            audio_publish_target: &mut *audio_publish_target,
            audio_request_id: &mut *audio_request_id,
            audio_group_id: &mut *audio_group_id,
            handle: &mut *handle,
            data_plane: &mut *data_plane,
            client: &mut *client,
        },
        &payload,
        &properties,
    )
    .await?;
    // 送信の遅れは PUBLISH 購読への送出までを測る。受信 SUBSCRIBE の購読者への送出は
    // 含めない
    record_audio_object_sent(audio_publish_catch_up, audio_frame_count, send_timing, sent);
    // PUBLISH 側の audio_config_sent は send_audio_object が更新する。peer 購読は
    // 購読ごとの audio_config_sent を持つため、Audio Config は cmaf 以外なら常に渡し、
    // 各購読の最初の Object にだけ載せる
    let is_cmaf = config.packaging == Packaging::Cmaf;
    let peer_audio_config = if is_cmaf {
        None
    } else {
        audio_config.as_deref()
    };
    // 受信 SUBSCRIBE の購読 (音声) にも同じ Object を送る
    // (draft-ietf-moq-transport-23 §3.1 の MUST)。フィルタと PAUSED は
    // Session が subscription ごとに評価する。Audio Config は購読ごとの
    // 最初の Object に付与する (`audio_config_sent` を購読ごとに持つ)。
    // datagram モードの購読は Object ごとに writer を作り、subgroup
    // モードの購読は 1 object = 1 stream で PUBLISH 側と同じ形で送る。
    // 送信統計 (`record_audio_object_sent`) は PUBLISH 購読の Pass を基準に
    // するためここでは行わない
    let peer_context = AudioPeerContext {
        config: &mut *config,
        audio_timescale: &mut *audio_timescale,
        peer_subscriptions: &mut *peer_subscriptions,
        handle: &mut *handle,
        audio_group_id: &mut *audio_group_id,
        data_plane: &mut *data_plane,
        client: &mut *client,
    };
    // cmaf の購読者には Audio Config を載せない (Properties 自体を載せない)
    send_audio_to_peer_subscriptions(
        peer_context,
        timestamp,
        peer_audio_config,
        &properties,
        &payload,
    )
    .await?;
    *audio_group_id = group_id::next_group_id(*audio_group_id)?;
    Ok(())
}

pub(super) struct AudioTimingContext<'a> {
    pub(super) audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    pub(super) audio_timeline: &'a mut AudioCaptureTimeline,
}

/// チャンクのタイムスタンプと追いつき判定を行う
///
/// `reencode_timeline` は再エンコードのときだけ渡す。渡したときはその時刻を使い、
/// 渡さないとき (live capture) は `audio_timeline` の時刻を使う。どちらも、
/// 時刻を返すと同時に次のチャンクの時刻へ進める。
pub(super) fn prepare_audio_chunk_timing(
    context: AudioTimingContext<'_>,
    reencode_timeline: Option<&mut ReencodeChunkTimeline>,
    samples_per_frame: usize,
    is_reencode: bool,
) -> Result<(u64, u64, i64, i64, bool)> {
    let AudioTimingContext {
        audio_publish_catch_up,
        audio_timeline,
    } = context;
    let timestamp = match reencode_timeline {
        // 再エンコードは入力の時刻から 1 チャンク分ずつ進める。同じ入力から
        // 切り出した複数 Object が同じ Timestamp にならない
        Some(timeline) => {
            timeline.next_chunk_timestamp(samples_per_frame as u64, AUDIO_SAMPLE_RATE)
        }
        // live capture はバッファ先頭の時刻から切り出し位置までを
        // サンプル数で進める。同じ capture フレーム由来の複数 Object が
        // 同じ Timestamp にならない
        None => audio_timeline.next_chunk_timestamp_us(samples_per_frame as u64, AUDIO_SAMPLE_RATE),
    };
    // 読み出しの遅れと符号化のキューから、このチャンクを符号化するかを
    // 決める。live capture の TIMESTAMP は音声の時計の補正を通した epoch
    // マイクロ秒であるため、補正は 0 として渡す
    let now_us = wall_clock_now_us()?;
    let duration_us = samples_to_micros(samples_per_frame as u64, AUDIO_SAMPLE_RATE);
    // TIMESTAMP と長さは、判定・符号化・送信の記録で同じ値を使う
    let send_timestamp_us = i64::try_from(timestamp).unwrap_or(i64::MAX);
    let send_duration_us = i64::try_from(duration_us).unwrap_or(i64::MAX);
    let accepted = audio_publish_catch_up.evaluate(AudioPublishCatchUpFrame {
        now_ms: now_us / 1_000,
        timestamp_us: send_timestamp_us,
        read_wall_clock_us: now_us,
        applied_offset_us: if is_reencode { None } else { Some(0) },
        duration_us: Some(send_duration_us),
    });
    Ok((
        timestamp,
        duration_us,
        send_timestamp_us,
        send_duration_us,
        accepted,
    ))
}

pub(super) async fn process_audio_chunks(
    context: AudioProcessContext<'_>,
    samples_per_frame: usize,
    input_timestamp: Option<u64>,
    is_reencode: bool,
) -> Result<()> {
    let AudioProcessContext {
        config,
        namespace,
        catalog,
        cmaf,
        audio_publish_catch_up,
        audio_catch_up_logged_dropped_frames,
        audio_timescale,
        audio_config,
        handle,
        audio_group_id,
        audio_frame_count,
        peer_subscriptions,
        audio_pcm_buf,
        audio_fade_pending,
        audio_fade_next_head,
        audio_timeline,
        audio_config_sent,
        media_cache,
        audio_publish_target,
        audio_request_id,
        data_plane,
        client,
        audio_encoder,
        current_audio_writer,
        locmaf_audio_group_state,
        started_video_group_id,
        locmaf_audio_grouping,
        session_ended,
    } = context;
    let encoder = audio_encoder.as_mut().expect("audio encoder enabled");
    // 再エンコードでは、入力の時刻を起点にチャンクごとに 1 チャンク分ずつ進める。
    // live capture では None のままで、時刻は audio_timeline が進める
    let mut reencode_timeline = input_timestamp.map(|timestamp| {
        // 再エンコードの入力音声トラックのタイムスケール
        let timescale = audio_timescale.expect("re-encode audio input has a timescale");
        ReencodeChunkTimeline::new(timestamp, timescale)
    });
    while audio_pcm_buf.len() >= samples_per_frame {
        // TIMESTAMP を先に決める。読み出しの遅れは「読んだ壁時計 − TIMESTAMP」
        // であり、判定に要る。時刻はこのチャンクを捨てる場合も進む。
        // 捨てたチャンクの分も入力の時間軸は進んでいるためである
        let (timestamp, duration_us, send_timestamp_us, send_duration_us, accepted) =
            prepare_audio_chunk_timing(
                AudioTimingContext {
                    audio_publish_catch_up: &mut *audio_publish_catch_up,
                    audio_timeline: &mut *audio_timeline,
                },
                reencode_timeline.as_mut(),
                samples_per_frame,
                is_reencode,
            )?;
        // 捨てる場合もバッファからは取り出す (符号化へ渡さない)
        let Some((encoded, timestamp)) = encode_audio_chunk(
            encoder,
            AudioEncodeContext {
                audio_pcm_buf: &mut *audio_pcm_buf,
                audio_publish_catch_up: &mut *audio_publish_catch_up,
                audio_catch_up_logged_dropped_frames: &mut *audio_catch_up_logged_dropped_frames,
                audio_fade_pending: &mut *audio_fade_pending,
                audio_fade_next_head: &mut *audio_fade_next_head,
            },
            samples_per_frame,
            accepted,
            timestamp,
            duration_us,
        )
        .await?
        else {
            continue;
        };
        // cmaf のカタログが確定して完全カタログの初回送出が完了するまでは、エンコード
        // だけを行って sample を保持する。音声は 1 フレームを 1 sample とする
        if is_deferred_packaging(config.packaging) && !catalog.publication.can_publish_media() {
            let cmaf = cmaf.as_mut().ok_or_else(|| {
                Error::Other("CMAF publishing state is not initialized".to_string())
            })?;
            cmaf.gate.record_audio_sample(encoded.len())?;
            cmaf.buffer.audio.push_back(BufferedCmafSample {
                data: encoded.into(),
                video_config: None,
                timestamp,
                keyframe: true,
                duration_us,
            });
            continue;
        }
        deliver_audio_chunk(
            AudioDeliverContext {
                config: &mut *config,
                namespace: &mut *namespace,
                cmaf: &mut *cmaf,
                audio_config_sent: &mut *audio_config_sent,
                media_cache: &mut *media_cache,
                audio_publish_catch_up: &mut *audio_publish_catch_up,
                audio_publish_target: &mut *audio_publish_target,
                audio_request_id: &mut *audio_request_id,
                audio_group_id: &mut *audio_group_id,
                audio_frame_count: &mut *audio_frame_count,
                handle: &mut *handle,
                data_plane: &mut *data_plane,
                client: &mut *client,
                peer_subscriptions: &mut *peer_subscriptions,
                audio_timescale: &mut *audio_timescale,
                audio_config: &mut *audio_config,
                current_audio_writer: &mut *current_audio_writer,
                locmaf_audio_group_state: &mut *locmaf_audio_group_state,
                started_video_group_id: &mut *started_video_group_id,
                locmaf_audio_grouping: &mut *locmaf_audio_grouping,
                session_ended: &mut *session_ended,
            },
            encoded.into(),
            timestamp,
            send_timestamp_us,
            send_duration_us,
            is_reencode,
        )
        .await?;
    }
    Ok(())
}

/// LOCMAF の音声 Object を送るための context
///
/// ライブ入力のエンコード経路と `--input-cmaf-audio` の入力経路の両方から使う。
pub(super) struct LocmafAudioContext<'a> {
    pub(super) namespace: &'a mut TrackNamespace,
    pub(super) audio_publish_target: &'a mut Option<PublishTarget>,
    pub(super) audio_request_id: &'a mut Option<u64>,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) client: &'a mut MoqtClient,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) audio_group_id: &'a mut u64,
    pub(super) current_audio_writer: &'a mut Option<SubgroupWriter>,
    pub(super) locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    pub(super) media_cache: &'a mut MediaCache,
    pub(super) session_ended: &'a mut bool,
}

/// LOCMAF の音声 Group を開始する
///
/// Group の全 Object を単一の subgroup に載せる (draft-einarsson-moq-locmaf-02 §3) ため、
/// Group の先頭で writer を開き直し、前の Group の writer を閉じる。`--input-cmaf-audio` は
/// CMAF segment の先頭で、ライブ入力は映像のキーフレーム境界 (映像を配信しないときは
/// `--gop-duration` の時間窓) でこの関数を呼ぶ。LOCMAF の Object は Properties を載せない
/// ため、`SubgroupWriter` には `has_properties: false` を渡す。音声の datagram 経路は使わない。
pub(super) async fn begin_locmaf_audio_group(context: &mut LocmafAudioContext<'_>) -> Result<()> {
    let audio_request_id = context.audio_request_id.expect("audio request_id enabled");
    let (audio_handle, audio_data_plane) = publish_sink(
        context.audio_publish_target.as_ref(),
        context.handle,
        context.data_plane,
    );
    if let Some(writer) = context.current_audio_writer.take()
        && let Err(e) = writer
            .finish(publish_start_location(
                context.client,
                context.audio_publish_target.as_ref(),
                audio_request_id,
            ))
            .await
    {
        // session の終了に伴う失敗だけを握りつぶし、それ以外は映像と同じく伝播する。
        // 握りつぶすと Session の outgoing stream 追跡が残り、PUBLISH_DONE を拒否されうる
        if !cleanup_finish_is_expected(*context.session_ended, &e) {
            return Err(e);
        }
        tracing::debug!("Audio subgroup stream was already closed: {e}");
    }
    // 受信 SUBSCRIBE の購読も同じ group 境界で writer を閉じて開き直す。Group の途中で
    // 受理した購読は次の Group から届く
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Audio || peer.ended {
            continue;
        }
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await
        {
            tracing::debug!(
                "Failed to finish a peer audio stream: request_id={}, {e}",
                peer.request_id
            );
        }
        if !peer.ended {
            let writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                *context.audio_group_id,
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
    *context.current_audio_writer = Some(
        SubgroupWriter::new(
            audio_handle,
            audio_data_plane,
            audio_request_id,
            AUDIO_TRACK_ALIAS,
            *context.audio_group_id,
            SubgroupIdMode::Zero,
            0,
            DEFAULT_PUBLISHER_PRIORITY,
            false,
            publish_start_location(
                context.client,
                context.audio_publish_target.as_ref(),
                audio_request_id,
            ),
        )
        .await?,
    );
    // 送信した group を記録してから次の group id へ進める
    tracing::debug!("Started new CMAF audio group {}", context.audio_group_id);
    *context.audio_group_id = group_id::next_group_id(*context.audio_group_id)?;
    // group の先頭では参照状態を捨て、最初の moof を持つ Object を full header にする
    if let Some(state) = context.locmaf_audio_group_state.as_mut() {
        state.reset();
    }
    Ok(())
}

/// 1 つの LOCMAF の音声 Object を組み立てて PUBLISH / 購読者 / FETCH 用の保持へ配る
///
/// 組み立てた bytes は PUBLISH、受信 SUBSCRIBE の購読者、`media_cache` で同じものを使う。
/// 経路ごとに組み立てると同じ Location の payload が変わり、MOQT の Malformed 条件に触れる。
pub(super) async fn send_locmaf_audio_object(
    context: &mut LocmafAudioContext<'_>,
    payload: Bytes,
) -> Result<AudioObjectSent> {
    let properties = LocProperties::new();
    // 送信の遅れを測るため、送信 API を呼ぶ直前の壁時計を控える
    let queued_wall_clock_ms = wall_clock_now_us()? / 1_000;
    let writer = context
        .current_audio_writer
        .as_mut()
        .expect("LOCMAF audio subgroup writer is open");
    let location = writer.next_object_location();
    let outcome = writer.write_object(&payload, &properties).await?;
    // 送信の遅れは PUBLISH 購読への送出までを測る。受信 SUBSCRIBE の購読者への送出は
    // 含めない
    let completed_wall_clock_ms = wall_clock_now_us()? / 1_000;
    if outcome == ObjectFilterOutcome::Pass {
        // フィルタを通過して実際に送った Object だけを保持する。LOCMAF の Object は
        // Properties を載せないため、`has_properties: false` で保持する
        context.media_cache.insert_without_properties(
            context.namespace,
            AUDIO_TRACK_NAME.as_bytes(),
            location,
            payload.clone(),
        );
    }
    // 受信 SUBSCRIBE の購読者にも同じ bytes を送る
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Audio || peer.ended {
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(&payload, &properties).await {
            if is_peer_stream_reset(&e) {
                tracing::info!(
                    "Peer audio stream was reset by peer; dropping the subscription: request_id={}",
                    peer.request_id
                );
                peer.writer = None;
                peer.ended = true;
            } else {
                return Err(e);
            }
        }
    }
    Ok(AudioObjectSent {
        outcome,
        queued_wall_clock_ms,
        completed_wall_clock_ms,
    })
}

/// CMAF chunk 1 件を LOCMAF の音声 Object として送る
///
/// group の最初の chunk は full header、以降は delta header で組み立てる。次の場合は
/// full header に切り替える (draft-einarsson-moq-locmaf-02 §7.1 / §12.2 / §8.4)。
///
/// - `encode_delta` が [`LocmafError::ChunkMismatch`] を返したとき (BMDT の導出と合わない)
/// - rawBoxes Object を出した直後 (参照状態を捨てるため、次の moof は full header になる)
pub(super) async fn send_locmaf_audio_input(
    context: &mut LocmafAudioContext<'_>,
    input: LocmafInput,
) -> Result<Option<AudioObjectSent>> {
    if input.starts_group() {
        begin_locmaf_audio_group(context).await?;
    } else if context.current_audio_writer.is_none() {
        // 購読者の reset や session 移行で書き込み先を閉じた後、同じ segment の残りを
        // 中途半端な group として送らない。次の segment (group) の先頭から再開する
        tracing::debug!("Skipping a LOCMAF audio chunk without an open subgroup stream");
        return Ok(None);
    }

    let payload = match input {
        LocmafInput::Chunk { chunk, .. } => {
            let state = context
                .locmaf_audio_group_state
                .as_mut()
                .expect("LOCMAF audio group state is initialized");
            let object = encode_locmaf_object(state, &chunk).map_err(locmaf_encode_error)?;
            object.encode().map_err(locmaf_encode_error)?
        }
        LocmafInput::RawBoxes { boxes, .. } => {
            let object = LocmafObject::new_raw_boxes(boxes).map_err(locmaf_encode_error)?;
            let payload = object.encode().map_err(locmaf_encode_error)?;
            // rawBoxes Object は in-group の参照状態を捨てる (§9.3)。次の moof を持つ
            // Object は full header になる
            if let Some(state) = context.locmaf_audio_group_state.as_mut() {
                state.reset();
            }
            payload
        }
    };
    send_locmaf_audio_object(context, payload.into())
        .await
        .map(Some)
}

pub(super) async fn run_audio_input_body(
    context: &mut AudioInputContext<'_>,
    audio_input: AudioInput,
) -> Result<()> {
    // CMAF 音声入力はエンコード済み sample ではなく CMAF chunk を運ぶため、音声エンコーダと
    // LOC property の経路を通さず LOCMAF の Object を組み立てて送る
    if let AudioInput::Locmaf(input) = audio_input {
        let mut locmaf = context.locmaf_audio();
        let sent = send_locmaf_audio_input(&mut locmaf, input).await?;
        // CMAF 入力の TIMESTAMP は入力のメディア時刻であり、読んだ壁時計との差が遅れに
        // ならないため、フレーム数だけを数える
        if let Some(sent) = sent {
            record_audio_object_sent(
                &mut *context.audio_publish_catch_up,
                &mut *context.audio_frame_count,
                AudioSendTiming::Media,
                sent,
            );
        }
        return Ok(());
    }
    let AudioInputContext {
        config,
        namespace,
        catalog,
        cmaf,
        audio_encoder,
        audio_publish_catch_up,
        audio_catch_up_logged_dropped_frames,
        audio_samples_per_frame,
        audio_timescale,
        audio_config,
        handle,
        audio_group_id,
        audio_frame_count,
        peer_subscriptions,
        session_ended,
        audio_pcm_buf,
        audio_fade_pending,
        audio_fade_next_head,
        audio_clock,
        capture_residuals,
        audio_timeline,
        audio_config_sent,
        media_cache,
        audio_publish_target,
        audio_request_id,
        data_plane,
        client,
        current_audio_writer,
        locmaf_audio_group_state,
        started_video_group_id,
        locmaf_audio_grouping,
    } = context;
    let (pcm, input_timestamp) = match audio_input {
        AudioInput::Raw(frame) => {
            // live capture の Timestamp は capture のメディア時刻を epoch
            // マイクロ秒へ換算する。起源はカメラとマイクで異なるため、
            // 換算は映像と音声で別々の時計が持つ
            let frame_epoch_us = map_audio_capture_timestamp_us(
                audio_clock,
                capture_residuals,
                frame.timestamp_us,
                wall_clock_now_us()?,
            )?;
            // バッファに残っているサンプルはこのフレームの直前のサンプルで
            // あるため、バッファ先頭の時刻はこのフレームの時刻から
            // サンプル数ぶん戻った位置になる。取りこぼしたフレームがあっても
            // その差をここで吸収でき、壁時計からずれない
            audio_timeline.observe_frame(
                frame_epoch_us,
                audio_pcm_buf.len() as u64,
                AUDIO_SAMPLE_RATE,
            );
            (extract_pcm_i16(&frame)?, None)
        }
        AudioInput::Reencode { frame, timestamp } => (extract_pcm_i16(&frame)?, Some(timestamp)),
        // 冒頭の分岐で LOCMAF の経路へ流しているため、ここには届かない
        AudioInput::Locmaf(_) => return Ok(()),
    };
    audio_pcm_buf.extend_from_slice(&pcm);
    // 再エンコードでは 1 つの入力から複数チャンクを取り出しても入力の
    // タイムスケールで 20 ms ずつ進める
    // 再エンコードでは TIMESTAMP が入力のタイムスケールであり壁時計ではない。
    // 読み出しの遅れを測れないため、追いつきの判定をしない
    let is_reencode = input_timestamp.is_some();
    let samples_per_frame = audio_samples_per_frame.expect("audio samples_per_frame enabled");
    let process_context = AudioProcessContext {
        config,
        namespace,
        catalog,
        cmaf,
        audio_publish_catch_up,
        audio_catch_up_logged_dropped_frames,
        audio_timescale,
        audio_config,
        handle,
        audio_group_id,
        audio_frame_count,
        peer_subscriptions,
        audio_pcm_buf,
        audio_fade_pending,
        audio_fade_next_head,
        audio_timeline,
        audio_config_sent,
        media_cache,
        audio_publish_target,
        audio_request_id,
        data_plane,
        client,
        audio_encoder,
        current_audio_writer,
        locmaf_audio_group_state,
        started_video_group_id,
        locmaf_audio_grouping,
        session_ended,
    };
    process_audio_chunks(
        process_context,
        samples_per_frame,
        input_timestamp,
        is_reencode,
    )
    .await
}

pub(super) async fn handle_audio_input(
    state: &mut PublisherPipelineState<'_>,
    audio_input: Option<AudioInput>,
) -> Result<LoopFlow> {
    // 借用が重ならないよう、判定に使う値を context の構築より先に読む
    let catalog_pending =
        is_deferred_packaging(state.config.packaging) && !state.catalog.publication.can_republish();
    let mut context = AudioInputContext {
        config: &mut *state.config,
        namespace: &mut *state.namespace,
        catalog: &mut *state.catalog,
        cmaf: &mut *state.cmaf,
        audio_encoder: &mut *state.audio_encoder,
        audio_publish_catch_up: &mut *state.audio_publish_catch_up,
        audio_catch_up_logged_dropped_frames: &mut *state.audio_catch_up_logged_dropped_frames,
        audio_samples_per_frame: &mut *state.audio_samples_per_frame,
        audio_timescale: &mut *state.audio_timescale,
        audio_config: &mut *state.audio_config,
        handle: &mut *state.handle,
        audio_group_id: &mut *state.audio_group_id,
        audio_frame_count: &mut *state.audio_frame_count,
        peer_subscriptions: &mut *state.peer_subscriptions,
        session_ended: &mut *state.session_ended,
        audio_pcm_buf: &mut *state.audio_pcm_buf,
        audio_fade_pending: &mut *state.audio_fade_pending,
        audio_fade_next_head: &mut *state.audio_fade_next_head,
        audio_clock: &mut *state.audio_clock,
        capture_residuals: &mut *state.capture_residuals,
        audio_timeline: &mut *state.audio_timeline,
        audio_config_sent: &mut *state.audio_config_sent,
        media_cache: &mut *state.media_cache,
        audio_publish_target: &mut *state.audio_publish_target,
        audio_request_id: &mut *state.audio_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
        current_audio_writer: &mut *state.current_audio_writer,
        locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
        started_video_group_id: &mut *state.started_video_group_id,
        locmaf_audio_grouping: &mut *state.locmaf_audio_grouping,
    };
    let Some(audio_input) = audio_input else {
        tracing::info!("Audio input channel closed");
        // cmaf でカタログを確定できていないまま入力が尽きた場合、初期化に必要な sample を
        // 揃えられないためメディアを公開せずに英語のエラーを返す
        if catalog_pending {
            return Err(Error::Other(
                "audio input ended before the CMAF catalog could be finalized".to_string(),
            ));
        }
        finish_audio_input(&mut context).await?;
        return Ok(LoopFlow::Break);
    };
    // 扱いは video 分岐と同じである。音声は 20 ms ごとに新しいストリームを開くため、
    // セッション終了後に `SubgroupWriter::new` が `ConnectionClosed` を返す経路に
    // 入りやすい。
    let outcome = run_audio_input_body(&mut context, audio_input).await;
    match outcome {
        Ok(()) => {}
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        Err(e) if is_peer_stream_reset(&e) => {
            // peer が音声の subgroup stream を cancel した (§11.3.2)。該当ストリーム
            // だけを終端し、次のフレームから新しい group で再開する。同じ group id を
            // 使うと再オープン禁止で拒否されるため、通常経路と同じくここで進める。
            // この分岐に届く writer の `write_object` / `finish` は、失敗を返す前に
            // Session へ終端を通知済みであり、writer を捨てても追跡は終端される
            *context.audio_group_id = group_id::next_group_id(*context.audio_group_id)?;
            // 終端した writer を保持し続けると、次の Object を追跡外の stream へ書いて
            // fatal エラーになる。手放して次の group から writer を開き直す
            *context.current_audio_writer = None;
            if let Some(state) = context.locmaf_audio_group_state.as_mut() {
                state.reset();
            }
            tracing::info!(
                "Audio subgroup stream was reset by peer; continuing with the next group"
            );
        }
        Err(e) => {
            // MOQT メッセージの encode / decode 失敗は終了コード付きで閉じる
            close_on_message_error(context.client, &e).await;
            return Err(e);
        }
    }
    Ok(LoopFlow::Continue)
}

/// 音声の配信の遅れの内訳を 1 行にまとめる
///
/// 読み出し・符号化のキュー・送信のキューのどこで遅れが溜まっているかを、1 行で読める
/// ようにする。
pub(super) fn format_audio_publish_stats(stats: &AudioPublishCatchUpStats) -> String {
    format!(
        "Audio publish stats: read_lag={}ms pending={}ms/{} lag={:?}ms limit={}ms floor={:?}ms dropped={}({}ms) catching_up={} starts={} send_queue={}ms/{} send_lag={:?} max_send_lag={:?}",
        stats.read_lag_ms,
        stats.pending_ms,
        stats.pending_frames,
        stats.lag_ms,
        stats.limit_ms,
        stats.floor_ms,
        stats.dropped_frames,
        stats.dropped_ms,
        stats.catching_up,
        stats.catch_up_starts,
        stats.send_queue_ms,
        stats.send_queue_frames,
        stats.send_lag_ms,
        stats.max_send_lag_ms,
    )
}

/// 音声 Object の送信の遅れを記録する
///
/// 受信側の到着の遅れは「配信側が足した分」と「経路」の合計である。前者を測らないと、
/// 到着の裾が配信側の符号化や送信の詰まりから来ているのか経路から来ているのかを分けられず、
/// どちらを直すべきかを判断できない。そのため、送信のキューへ入れた時刻と送出が終わった
/// 時刻を残す。
///
/// datagram の送信は完了が返らない (fire-and-forget) ため、書き込みの戻りを完了とみなす。
/// そのため `send_queue_ms` は datagram では 0 のままになる (writer の `write` は投入で
/// 解決し、ワイヤに出た時刻は分からない)。測っているのは「読んでから投入するまでの遅れ」
/// である (`AudioPublishCatchUp::record_send_start` / `record_send_complete` を参照)。
///
/// `queued_wall_clock_ms` と `completed_wall_clock_ms` は壁時計のミリ秒で渡す。他の記録
/// (`AudioPublishCatchUp::evaluate` の `now_ms` と、完了が返らない記録を捨てる判定) と
/// 同じ時計に揃えるためである。`timestamp_us` は送るフレームの TIMESTAMP であり、記録の
/// 対応づけに使う。1 つのフレームの開始と完了を同じ値で対応させるため、符号化のキューへ
/// 入れた記録 (`AudioPublishCatchUp::record_encoded_chunk`) が返す「覆った最初の投入の
/// TIMESTAMP」は使わない。
pub(super) fn record_audio_send(
    catch_up: &mut AudioPublishCatchUp,
    timestamp_us: i64,
    duration_us: i64,
    queued_wall_clock_ms: i64,
    completed_wall_clock_ms: i64,
) {
    catch_up.record_send_start(AudioPublishCatchUpSendStart {
        now_ms: queued_wall_clock_ms,
        timestamp_us,
        captured_wall_clock_ms: timestamp_us / 1_000,
        duration_ms: duration_us / 1_000,
    });
    catch_up.record_send_complete(AudioPublishCatchUpSendComplete {
        now_ms: completed_wall_clock_ms,
        timestamp_us,
        completed_wall_clock_ms,
    });
}

/// 音声 Object の TIMESTAMP の種類
///
/// 送信の遅れは「読んでから送り終えるまで」で測るため、TIMESTAMP が壁時計である入力だけ
/// 記録できる。再エンコードと CMAF 入力の TIMESTAMP は入力のメディア時刻であり、読んだ
/// 壁時計との差が遅れにならない。
#[derive(Debug, Clone, Copy)]
pub(super) enum AudioSendTiming {
    /// TIMESTAMP が壁時計 (Unix epoch マイクロ秒) のライブ入力
    WallClock {
        /// Object の TIMESTAMP (マイクロ秒)
        timestamp_us: i64,
        /// Object の長さ (マイクロ秒)
        duration_us: i64,
    },
    /// TIMESTAMP が入力のメディア時刻 (再エンコード / CMAF 入力)
    Media,
}

/// 音声 Object を 1 件書き終えた結果
pub(super) struct AudioObjectSent {
    /// PUBLISH 購読のフィルタの評価結果
    pub(super) outcome: ObjectFilterOutcome,
    /// 送信 API を呼ぶ直前の壁時計 (ms)
    pub(super) queued_wall_clock_ms: i64,
    /// PUBLISH 購読への送出が終わった壁時計 (ms)
    pub(super) completed_wall_clock_ms: i64,
}

/// 音声 Object を 1 件送ったことを統計へ記録する
///
/// 音声の送信経路は datagram / Subgroup / LOCMAF に分かれる。フレーム数の加算と送信の
/// 遅れの記録を経路ごとに書くと加算漏れが起きるため、すべての経路がこの関数を通す。
/// フレーム数はフィルタで Skip された Object も数え、送信の遅れはフィルタを通過して実際に
/// ワイヤへ送った Object だけを記録する (`record_audio_send` を参照)。
pub(super) fn record_audio_object_sent(
    catch_up: &mut AudioPublishCatchUp,
    audio_frame_count: &mut u64,
    timing: AudioSendTiming,
    sent: AudioObjectSent,
) {
    *audio_frame_count += 1;
    let AudioSendTiming::WallClock {
        timestamp_us,
        duration_us,
    } = timing
    else {
        return;
    };
    if sent.outcome != ObjectFilterOutcome::Pass {
        return;
    }
    record_audio_send(
        catch_up,
        timestamp_us,
        duration_us,
        sent.queued_wall_clock_ms,
        sent.completed_wall_clock_ms,
    );
}

/// 直前にチャンクを捨てていれば、その直後のチャンクの先頭を落とす
///
/// 捨てた境目の波形が飛ぶとクリックとして聞こえるため、繋ぎ目を滑らかにする。落としたら
/// 印を消す (落とすのは 1 チャンクだけである)。
pub(super) fn fade_chunk_head_if_dropped(mut chunk: Vec<i16>, next_head: &mut bool) -> Vec<i16> {
    if *next_head {
        *next_head = false;
        fade_splice_edge_i16(
            &mut [chunk.as_mut_slice()],
            AUDIO_SAMPLE_RATE,
            AudioSpliceEdge::Head,
        );
    }
    chunk
}

/// 音声 LOC プロパティを構築する
///
/// 組み立ての規則は [`LocProperties::audio_object`] が持つ。この関数は example の
/// `AudioFrameOwned` 由来の値を受けて呼ぶだけである。
pub(super) fn build_audio_loc_properties(
    timestamp: u64,
    timescale: Option<u64>,
    audio_config: Option<&[u8]>,
) -> LocProperties {
    LocProperties::audio_object(timestamp, timescale, audio_config)
}

/// `AudioFrameOwned` から i16 PCM を取り出す
///
/// デバイス由来のフォーマットは `S16` または `F32`。`F32` の場合は
/// `[-1.0, 1.0]` を `i16` フルスケールに線形マッピングする。
pub(super) fn extract_pcm_i16(frame: &AudioFrameOwned) -> Result<Vec<i16>> {
    if let Some(s) = frame.as_s16() {
        return Ok(s.to_vec());
    }
    if let Some(f) = frame.as_f32() {
        let mut out = Vec::with_capacity(f.len());
        for &v in f {
            let s = (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            out.push(s);
        }
        return Ok(out);
    }
    Err(Error::Other(
        "audio frame format is neither S16 nor F32".to_string(),
    ))
}
