//! 受信 data stream の振り分けと Subgroup / FETCH stream の処理

use super::*;

/// 受け入れた 1 本の data stream を処理する
///
/// stream の入口と出口で診断ログと Session の会計の後始末を行う。処理の本体は
/// [`handle_stream_body`] に分け、早期 return があっても入口と出口を 1 か所で記録できる
/// ようにしている。
pub(super) async fn handle_incoming_stream(
    mut stream: transport::RecvStream,
    slot: &mut StreamSlot,
    ctx: &mut StreamTaskContext,
) {
    let started = Instant::now();
    let raw_stream_id = stream.stream_id();
    if stream_diag_enabled() {
        tracing::info!(
            "STREAMDIAG stream #{} enter: stream_id={raw_stream_id}",
            ctx.stream_num
        );
    }
    handle_stream_body(&mut stream, slot, ctx).await;
    // stream の読みが終わったら STOP_SENDING 指示の登録を破棄する (登録を残すと
    // 指示が出た stream 数に比例してメモリが増える)
    ctx.data_plane
        .clear_data_stream_stop_sending(DataStreamId(raw_stream_id));
    // 診断時は stream ごとの滞在時間を残す。枠を長時間占有する stream を特定する
    if stream_diag_enabled() {
        tracing::info!(
            "STREAMDIAG stream #{} exit: stream_id={raw_stream_id} elapsed_ms={}",
            ctx.stream_num,
            started.elapsed().as_millis()
        );
    }
}

/// 受信した data stream の種別を読み、種別ごとの処理へ振り分ける
///
/// `stream_reader::peek_stream_type` が読んだバイトは `buffered` に残るため、種別ごとの
/// 処理は decoder へそのまま渡して先頭のヘッダを復号できる。
pub(super) async fn handle_stream_body(
    stream: &mut transport::RecvStream,
    slot: &mut StreamSlot,
    ctx: &mut StreamTaskContext,
) {
    let stream_id = DataStreamId(stream.stream_id());
    let mut buffered = Vec::new();
    let (stream_type_id, stream_type) =
        match stream_reader::peek_stream_type(stream, &mut buffered).await {
            Ok(StreamRead::Value(value)) => value,
            Ok(StreamRead::Closed(end)) => {
                tracing::debug!("Stream #{}: closed before type: {end:?}", ctx.stream_num);
                return;
            }
            Err(e) => {
                log_failure(
                    format_args!(
                        "Stream #{}: failed to peek stream type: {e}",
                        ctx.stream_num
                    ),
                    is_transport_session_end(&e),
                );
                return;
            }
        };
    if let Err(e) = ctx
        .data_plane
        .recv_data_stream_type(stream_id, stream_type_id)
    {
        // MoqtClient の登録 API は全エラーを `TransportError::Internal` に写すため、
        // ここはセッション終了でも warn のままにする
        tracing::warn!(
            "Stream #{}: failed to register data stream type: {e}",
            ctx.stream_num
        );
        return;
    }
    match stream_type {
        StreamType::Fetch => handle_fetch_stream(stream, stream_id, &buffered, slot, ctx).await,
        // draft-ietf-moq-transport-23 §11.5.1 (Padding Streams):
        // パディングバイトを読み捨てる。session には recv_data_stream_type で登録済み。
        StreamType::Padding => {
            let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        }
        StreamType::Subgroup => handle_subgroup_stream(stream, stream_id, &buffered, ctx).await,
    }
}

/// FETCH 応答 stream を処理する
///
/// ヘッダの登録を配送先の判定より先に行い、配送先ごとの処理へ振り分ける。配送先が無い
/// 応答は Session の会計だけを閉じて読み捨てる。
pub(super) async fn handle_fetch_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    buffered: &[u8],
    slot: &mut StreamSlot,
    ctx: &StreamTaskContext,
) {
    let Some((mut fetch_decoder, fetch_header)) =
        register_fetch_stream(stream, stream_id, buffered, slot, ctx).await
    else {
        return;
    };
    // 配送先の判定は、FETCH ヘッダを読んだ時点の対応表で行う。request 単位移行の
    // side session では再発行のたびに表が増えるため、ロックを取って複製する
    // (ロックは await をまたがない)
    let fetch_targets = lock_fetch_targets(&ctx.fetch_targets).clone();
    match fetch_stream_action(fetch_header.request_id, &fetch_targets) {
        // Session は受理したが、このアプリに配送先が無い FETCH 応答である。読み捨てる
        FetchStreamAction::Ignore => {
            tracing::debug!(
                "Stream #{}: dropping a fetch stream (request_id={} does not belong to this subscriber)",
                ctx.stream_num,
                fetch_header.request_id,
            );
            let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        }
        FetchStreamAction::DeliverVideo => {
            deliver_video_fetch_response(stream, stream_id, &mut fetch_decoder, ctx).await;
        }
        FetchStreamAction::DeliverCatalog => {
            deliver_catalog_fetch_response(stream, stream_id, &mut fetch_decoder, ctx).await;
        }
    }
}

/// FETCH 応答 stream のヘッダを読み、Session へ登録する
///
/// 登録に成功したときだけ decoder とヘッダを返す。保留の期限・上限の超過で Session が
/// 破棄した場合も `None` を返す (Session の会計も解放済み)。
pub(super) async fn register_fetch_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    buffered: &[u8],
    slot: &mut StreamSlot,
    ctx: &StreamTaskContext,
) -> Option<(FetchStreamDecoder, FetchHeader)> {
    let mut fetch_decoder = FetchStreamDecoder::new();
    fetch_decoder.push(buffered);
    let fetch_header = loop {
        match fetch_decoder.try_decode_header() {
            Ok(Some(header)) => break header,
            Ok(None) => {
                match receive_registered_stream_data(stream, &ctx.data_plane, stream_id).await {
                    Ok(Some(data)) => fetch_decoder.push_bytes(data),
                    Ok(None) => return None,
                    Err(e) => {
                        log_failure(
                            format_args!(
                                "Stream #{}: failed to read fetch header: {e}",
                                ctx.stream_num
                            ),
                            is_transport_session_end(&e),
                        );
                        return None;
                    }
                }
            }
            Err(e) => {
                request_session_termination_for_decode_error(&ctx.termination_tx, &e);
                tracing::warn!(
                    "Stream #{}: failed to decode fetch header: {e}",
                    ctx.stream_num
                );
                let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
                return None;
            }
        }
    };
    // Session への登録を配送先の判定より先に行う。fill fetch stream の Request ID は
    // 起因メッセージのものであり、PUBLISH 起点の初回 fill は fetch_targets に現れない
    // (fetch_targets は自側が発行した要求の Request ID だけを持つ)。登録を先に行うことで、
    // PUBLISH の受理待ちの保留・会計の解放を DataPlaneHandle に一任できる。
    // 保留待ちは PUBLISH の到着を最長 5 秒待つため、その間は stream の同時処理枠を
    // 手放す。枠を保持したまま待つと、保留が MAX_CONCURRENT_STREAMS 本そろったときに
    // 他の stream の処理が保留の期限まで止まる。
    slot.release();
    let registered =
        match register_fetch_header(stream, &ctx.data_plane, stream_id, &fetch_header).await {
            Ok(registered) => registered,
            Err(e) => {
                // MoqtClient の登録 API は全エラーを `TransportError::Internal` に
                // 写すため、ここはセッション終了でも warn のままにする
                tracing::warn!(
                    "Stream #{}: failed to register fetch header (request_id={}): {e}",
                    ctx.stream_num,
                    fetch_header.request_id,
                );
                let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
                return None;
            }
        };
    slot.reacquire().await;
    if !registered {
        // 保留の期限・上限の超過で破棄済みである。Session の会計も解放済み
        return None;
    }
    Some((fetch_decoder, fetch_header))
}

/// 映像の FETCH 応答を live と同じ配送経路へ流す
pub(super) async fn deliver_video_fetch_response(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    fetch_decoder: &mut FetchStreamDecoder,
    ctx: &StreamTaskContext,
) {
    let Some(codec) = ctx.video_codec.as_deref() else {
        tracing::warn!(
            "Stream #{}: video FETCH response arrived but video is not configured",
            ctx.stream_num
        );
        let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
        let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        return;
    };
    let sink = FrameSink {
        frame_tx: &ctx.frame_tx,
        display_backlog: &ctx.display_backlog,
    };
    let delivery = VideoObjectDelivery {
        video_decode_order: &ctx.video_decode_order,
        video_delivery_order: &ctx.video_delivery_order,
        sink: &sink,
        recorder: ctx.recorder.as_ref(),
        last_received_locations: &ctx.last_received_locations,
        termination_tx: &ctx.termination_tx,
        track_video_config: ctx
            .video
            .as_ref()
            .and_then(MediaTrackSetup::track_video_config),
    };
    // object モードの cmaf は、live と同じ並べ替えと共有復号器で FETCH 応答も処理する。
    // cmaf の Group モードは初期化済み demuxer を使う sample 単位の配送経路へ流す。
    // LOCMAF は streamMapping を定義しないため常に Group モードである。
    if ctx.object_mode_video.is_object_mode() {
        // object モードでは、FETCH で取得した Group の続きがライブの Subgroup で届く。
        // FETCH もライブと同じ復号器で復号し、ライブの delta が FETCH で復号した参照を
        // 使えるようにする (ライブの object モードと同じく、表示待ちの超過でも復号を止めない)
        read_video_fetch_stream(
            stream,
            &ctx.data_plane,
            stream_id,
            fetch_decoder,
            ctx.stream_num,
            VideoFetchDecoding::ObjectMode(&ctx.object_mode_video),
            &delivery,
        )
        .await;
        return;
    }
    if let Some(setup) = ctx.video.as_ref().filter(|setup| setup.init().is_some()) {
        // locmaf / cmaf の映像は sample 単位の配送経路へ流す。どちらも FETCH 応答は 1 本の
        // stream で複数の Group を運ぶため、Group ごとの状態を切り替える。LOCMAF は Object の
        // 再構成状態を、cmaf は初期化済みの demuxer を Group をまたいで使い回す
        let track = setup
            .init()
            .expect("the filter keeps the tracks that have the init segment");
        let unsupported = setup
            .unsupported
            .as_deref()
            .expect("the locmaf / cmaf track carries the unsupported state");
        let skip_decode = ctx.display_backlog.load(Ordering::Relaxed) > MAX_DISPLAY_BACKLOG;
        // 鍵が無い保護された track と、復号に失敗した track は復号器を作らない
        let mut video_decoder = if !setup.video_decoding_enabled() {
            None
        } else {
            match build_stream_video_decoder(
                ctx.playback,
                skip_decode,
                codec,
                ctx.stream_num,
                ctx.recorder.is_some(),
            ) {
                Ok(decoder) => decoder,
                Err(e) => {
                    tracing::warn!(
                        "Stream #{}: failed to create video decoder: {e}",
                        ctx.stream_num
                    );
                    let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
                    let _ =
                        drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
                    return;
                }
            }
        };
        let decoding = if setup.is_locmaf() {
            VideoFetchDecoding::Locmaf {
                groups: Box::new(LocmafGroupReceiverSet::new(std::sync::Arc::clone(track))),
                decoder: video_decoder.as_mut(),
                unsupported,
                decryption: setup.decryption(),
            }
        } else {
            VideoFetchDecoding::Cmaf {
                receiver: Box::new(CmafObjectReceiver::new(std::sync::Arc::clone(track))),
                decoder: video_decoder.as_mut(),
                unsupported,
                prft: setup
                    .prft()
                    .map(|state| state.as_ref())
                    .expect("the cmaf track carries the prft state"),
                decryption: setup.decryption(),
            }
        };
        read_video_fetch_stream(
            stream,
            &ctx.data_plane,
            stream_id,
            fetch_decoder,
            ctx.stream_num,
            decoding,
            &delivery,
        )
        .await;
        return;
    }
    // 復号器は live の Subgroup stream と同じく stream ごとに作る。
    // 表示待ちが上限を超えているときは live と同じ規則でデコードだけを
    // スキップし、読み切って録画は続ける
    let skip_decode = ctx.display_backlog.load(Ordering::Relaxed) > MAX_DISPLAY_BACKLOG;
    let mut video_decoder = match build_stream_video_decoder(
        ctx.playback,
        skip_decode,
        codec,
        ctx.stream_num,
        ctx.recorder.is_some(),
    ) {
        Ok(decoder) => decoder,
        Err(e) => {
            tracing::warn!(
                "Stream #{}: failed to create video decoder: {e}",
                ctx.stream_num
            );
            let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
            let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
            return;
        }
    };
    read_video_fetch_stream(
        stream,
        &ctx.data_plane,
        stream_id,
        fetch_decoder,
        ctx.stream_num,
        VideoFetchDecoding::PerStream(video_decoder.as_mut()),
        &delivery,
    )
    .await;
}

/// 映像の FETCH 応答を復号する先
pub(super) enum VideoFetchDecoding<'a> {
    /// FETCH 応答 stream ごとに作った復号器 (group モード)。再生しない場合と、表示待ちの
    /// 超過で復号を省く場合は `None`
    PerStream(Option<&'a mut decoder::VideoDecoder>),
    /// ライブと共有する object モードの復号器と並べ替え
    ObjectMode(&'a ObjectModeVideo),
    /// LOCMAF の sample 単位の配送経路
    ///
    /// FETCH 応答は 1 本の stream で複数の Group を運ぶため、Group ID ごとに再構成状態を
    /// 切り替える ([`LocmafGroupReceiverSet`])。
    Locmaf {
        /// Group ID ごとの再構成状態
        groups: Box<LocmafGroupReceiverSet>,
        /// FETCH 応答 stream ごとに作った復号器
        decoder: Option<&'a mut decoder::VideoDecoder>,
        /// 対応外になったことを共有する状態
        unsupported: &'a crate::locmaf::LocmafUnsupportedTrack,
        /// 保護された track を復号する状態 (鍵が無ければ `None`)
        decryption: Option<&'a CencDecryption>,
    },
    /// cmaf の sample 単位の配送経路
    ///
    /// cmaf の Object は moof + mdat そのものであり、LOCMAF の再構成状態
    /// ([`LocmafGroupReceiverSet`]) に流すと再構成に失敗して全 Object を捨てる。そのため
    /// 初期化済みの demuxer を持つ受信状態を別に持つ。
    Cmaf {
        /// 初期化済みの demuxer と track の情報
        receiver: Box<CmafObjectReceiver>,
        /// FETCH 応答 stream ごとに作った復号器
        decoder: Option<&'a mut decoder::VideoDecoder>,
        /// 対応外になったことを共有する状態
        unsupported: &'a crate::locmaf::LocmafUnsupportedTrack,
        /// prft の対応を共有する状態
        prft: &'a CmafPrftState,
        /// 保護された track を復号する状態 (鍵が無ければ `None`)
        decryption: Option<&'a CencDecryption>,
    },
}

/// catalog の fill fetch 応答をカタログの状態へ適用する
///
/// fill fetch stream で届く完全な catalog を、購読で届く catalog と同じ `MsfCatalogReceiver` へ
/// 適用するため main ループへ渡す (draft-ietf-moq-msf-02 §5 (Catalog))。
pub(super) async fn deliver_catalog_fetch_response(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    fetch_decoder: &mut FetchStreamDecoder,
    ctx: &StreamTaskContext,
) {
    match read_catalog_fetch_objects(
        stream,
        &ctx.data_plane,
        stream_id,
        fetch_decoder,
        ctx.catalog_compression,
        &ctx.catalog_fragment,
    )
    .await
    {
        Ok(objects) => {
            for object in objects {
                // 移行後の再購読の Location Filter に使う位置も記録する
                record_last_location(
                    &ctx.last_received_locations,
                    TrackKind::Catalog,
                    object.location,
                );
                if ctx.catalog_tx.send(object).await.is_err() {
                    // main ループが終了した
                    return;
                }
            }
        }
        Err(e) => {
            if let Error::Moqt(error) = &e {
                request_session_termination_for_decode_error(&ctx.termination_tx, error);
            }
            tracing::warn!(
                "Stream #{}: failed to read catalog fetch stream: {e}",
                ctx.stream_num
            );
            // 読み切れなかった stream を Session の会計から外す
            // (既存の Fetch 失敗経路と同じ扱い。残すと timeout まで open のままで
            // cleanup が進まない)
            let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
            let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        }
    }
}

/// video stream の decoder を必要に応じて生成する
///
/// 再生しない場合と、表示待ちの超過でデコードをスキップする場合は `None` を返す。
/// 録画中は decoder が使えなくても録画を継続するため `None` を返して警告する。
pub(super) fn build_stream_video_decoder(
    playback: bool,
    skip_decode: bool,
    codec: &str,
    stream_num: u64,
    recording: bool,
) -> Result<Option<decoder::VideoDecoder>> {
    if !playback || skip_decode {
        if skip_decode {
            tracing::debug!("Stream #{stream_num}: skipping video decode (recording continues)");
        }
        return Ok(None);
    }
    match decoder::build_video_decoder(codec) {
        Ok(decoder) => Ok(Some(decoder)),
        Err(e) if recording => {
            tracing::warn!(
                "Stream #{stream_num}: failed to create video decoder; recording without video playback: {e}"
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Subgroup stream を処理する
///
/// ヘッダを読んで Session へ登録し、Track Alias から決まる track 種別ごとの処理へ
/// 振り分ける。映像の Group 破棄 (表示待ちの超過) は、track 種別が分かってから行う。
pub(super) async fn handle_subgroup_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    buffered: &[u8],
    ctx: &mut StreamTaskContext,
) {
    let mut sg_decoder = SubgroupStreamDecoder::new();
    sg_decoder.push(buffered);
    let Some(header) = read_subgroup_header(stream, stream_id, &mut sg_decoder, ctx).await else {
        return;
    };
    // 新しい PUBLISH の引き継ぎ待ちなら、旧 PUBLISH の drain 完了と PUBLISH_OK を
    // 待ち、再初期化後のメディアを読み直してから処理を続ける
    if let Some(handoff) = ctx
        .track_map
        .get(&header.track_alias)
        .and_then(|subscription| subscription.handoff.clone())
    {
        tracing::info!(
            "Waiting for the pending PUBLISH handoff to complete before processing the stream: alias={}",
            header.track_alias
        );
        if !handoff.wait().await {
            // 待機中の新しい PUBLISH が終端して引き継ぎが中止された。alias は既に
            // track_map から外れているため、この stream の Object は配送せずに読み捨てる
            tracing::info!(
                "Discarding the stream because the pending PUBLISH handoff was canceled: alias={}",
                header.track_alias
            );
            return;
        }
        ctx.refresh_media();
    }
    // 再生の間引きで video group を破棄するのは録画していない場合だけにする。
    // 録画中は group を読み切って録画し、デコードだけをスキップする。
    //
    // object モードでは Subgroup を破棄しない。1 つの Subgroup は 1 Object であり、
    // 破棄すると Group 内の Object ID が欠けて、以降の delta を復号できなくなる
    // (次の Group のキーフレームまで復号が止まる)。
    let skip_decode = !ctx.object_mode_video.is_object_mode()
        && ctx
            .track_map
            .get(&header.track_alias)
            .is_some_and(|subscription| subscription.kind == TrackKind::Video)
        && ctx.display_backlog.load(Ordering::Relaxed) > MAX_DISPLAY_BACKLOG;
    if skip_decode && ctx.recorder.is_none() {
        tracing::debug!(
            "Stream #{}: dropping video group (display backlog={})",
            ctx.stream_num,
            ctx.display_backlog.load(Ordering::Relaxed)
        );
        let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
        let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        return;
    }
    if !register_subgroup_header(
        stream,
        &ctx.data_plane,
        stream_id,
        &header,
        &mut sg_decoder,
        ctx.stream_num,
        &ctx.pending_subgroups,
    )
    .await
    {
        return;
    }
    let kind = ctx
        .track_map
        .get(&header.track_alias)
        .map(|subscription| subscription.kind);
    tracing::debug!(
        "Stream #{}: alias={}, group={}, kind={kind:?}",
        ctx.stream_num,
        header.track_alias,
        header.group_id,
    );
    match kind {
        Some(TrackKind::Video) => {
            handle_subgroup_video_stream(stream, stream_id, &header, &mut sg_decoder, ctx).await
        }
        Some(TrackKind::Audio) => {
            handle_subgroup_audio_stream(stream, stream_id, &header, &mut sg_decoder, ctx).await
        }
        Some(TrackKind::Catalog) => {
            handle_subgroup_catalog_stream(stream, stream_id, &header, &mut sg_decoder, ctx).await
        }
        Some(TrackKind::SapTimeline) => {
            handle_subgroup_sap_timeline_stream(stream, stream_id, &header, &mut sg_decoder, ctx)
                .await
        }
        Some(TrackKind::Discard) => {
            // 再生・録画に使わない購読である。Session への header 登録と stream の会計は
            // 済んでいるため、Object を読み捨てて会計だけ閉じる
            tracing::debug!(
                "Stream #{}: discarding objects for a discarded subscription: alias={}",
                ctx.stream_num,
                header.track_alias,
            );
            let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        }
        None => {
            tracing::warn!(
                "Stream #{}: unknown track alias={}",
                ctx.stream_num,
                header.track_alias,
            );
            let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        }
    }
}

/// Subgroup stream のヘッダを読む
///
/// ヘッダが読めるまで Session からデータを受け取る。stream の終端と読み取りエラーでは
/// `None` を返し、復号エラーではセッション終了を依頼して stream を読み捨てる。
pub(super) async fn read_subgroup_header(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
    ctx: &StreamTaskContext,
) -> Option<SubgroupHeader> {
    let header = loop {
        match sg_decoder.try_decode_header() {
            Ok(Some(header)) => break header,
            Ok(None) => {
                match receive_registered_stream_data(stream, &ctx.data_plane, stream_id).await {
                    Ok(Some(data)) => sg_decoder.push_bytes(data),
                    Ok(None) => return None,
                    Err(e) => {
                        log_failure(
                            format_args!(
                                "Stream #{}: failed to read subgroup header: {e}",
                                ctx.stream_num
                            ),
                            is_transport_session_end(&e),
                        );
                        return None;
                    }
                }
            }
            Err(e) => {
                request_session_termination_for_decode_error(&ctx.termination_tx, &e);
                tracing::warn!(
                    "Stream #{}: failed to read subgroup header: {e}",
                    ctx.stream_num
                );
                let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
                return None;
            }
        }
    };
    Some(header)
}

/// Subgroup stream で届く映像 Object を処理する
///
/// object モードでは購読で共有する並べ替えバッファと復号器へ流し、group モードでは
/// stream ごとに復号器を作って Group の切り替え gate を通す。
pub(super) async fn handle_subgroup_video_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    sg_decoder: &mut SubgroupStreamDecoder,
    ctx: &StreamTaskContext,
) {
    let Some(codec) = ctx.video_codec.as_deref() else {
        tracing::warn!(
            "Stream #{}: video stream arrived but video is not configured",
            ctx.stream_num
        );
        let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
        let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        return;
    };
    let sink = FrameSink {
        frame_tx: &ctx.frame_tx,
        display_backlog: &ctx.display_backlog,
    };
    let delivery = VideoObjectDelivery {
        video_decode_order: &ctx.video_decode_order,
        video_delivery_order: &ctx.video_delivery_order,
        sink: &sink,
        recorder: ctx.recorder.as_ref(),
        last_received_locations: &ctx.last_received_locations,
        termination_tx: &ctx.termination_tx,
        track_video_config: ctx
            .video
            .as_ref()
            .and_then(MediaTrackSetup::track_video_config),
    };
    if ctx.object_mode_video.is_object_mode() {
        decode_subgroup_video_object_mode(stream, stream_id, header, sg_decoder, ctx, &delivery)
            .await;
        return;
    }
    decode_subgroup_video_group_mode(stream, stream_id, header, sg_decoder, ctx, codec, delivery)
        .await;
}

/// object モードの Subgroup stream で届く映像 Object を購読で共有する復号器へ流す
///
/// object モードでは 1 Group の複数 Subgroup を Object ID 順に並べ替え、購読で共有する
/// 1 つの復号器へ直列に流す。stream ごとに復号器を作らない。
pub(super) async fn decode_subgroup_video_object_mode(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    sg_decoder: &mut SubgroupStreamDecoder,
    ctx: &StreamTaskContext,
    delivery: &VideoObjectDelivery<'_>,
) {
    let frames = decode_object_mode_video_stream(
        stream,
        &ctx.data_plane,
        stream_id,
        header.group_id,
        sg_decoder,
        &ctx.object_mode_video,
        delivery,
    )
    .await;
    tracing::debug!(
        "Stream #{}: video object group {} complete ({frames} frames)",
        ctx.stream_num,
        header.group_id,
    );
}

/// group モードの Subgroup stream で届く映像 Object を stream ごとの復号器で復号する
///
/// 表示待ちが上限を超えているときは復号器を作らず、読み切って録画だけを続ける。gate を
/// 通すのは再生する (復号器を持つ) stream だけであり、録画のみの場合は復号しないため
/// 保留する理由が無い。
pub(super) async fn decode_subgroup_video_group_mode(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    sg_decoder: &mut SubgroupStreamDecoder,
    ctx: &StreamTaskContext,
    codec: &str,
    delivery: VideoObjectDelivery<'_>,
) {
    // 表示待ちが上限を超えているときは復号器を作らず、読み切って録画だけを続ける
    let skip_decode = ctx.display_backlog.load(Ordering::Relaxed) > MAX_DISPLAY_BACKLOG;
    // 鍵が無い保護された track と、復号に失敗した track は復号器を作らない
    let decodable = ctx
        .video
        .as_ref()
        .is_none_or(MediaTrackSetup::video_decoding_enabled);
    let mut decoder = if !decodable {
        None
    } else {
        match build_stream_video_decoder(
            ctx.playback,
            skip_decode,
            codec,
            ctx.stream_num,
            ctx.recorder.is_some(),
        ) {
            Ok(decoder) => decoder,
            Err(e) => {
                tracing::warn!(
                    "Stream #{}: failed to create video decoder: {e}",
                    ctx.stream_num
                );
                let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
                let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
                return;
            }
        }
    };
    // gate を通すのは再生する (decoder を持つ) stream だけである。録画のみの
    // 場合は復号しないため、保留する理由が無い
    let gate_enabled = decoder.is_some();
    if gate_enabled {
        ctx.group_switch.begin_stream(header.group_id, stream_id.0);
    }
    // LOCMAF の Object は property block ではなく LOCMAF の要素列であり、cmaf の Object は
    // moof + mdat そのものである。どちらも LOC の配送経路ではなく sample 単位の経路へ流す。
    // stream task は track の再構成情報と対応外の状態を購読から受け取る
    let video = ctx.video.as_ref();
    let locmaf = match video {
        Some(setup) if setup.is_locmaf() => Some(LocmafStreamState {
            track: setup
                .init()
                .expect("the LOCMAF track carries the init segment"),
            unsupported: setup
                .unsupported
                .as_deref()
                .expect("the LOCMAF track carries the unsupported state"),
            decryption: setup.decryption(),
        }),
        _ => None,
    };
    let cmaf = match video {
        Some(setup) if setup.is_cmaf() => Some(CmafStreamState {
            track: setup
                .init()
                .expect("the cmaf track carries the init segment"),
            unsupported: setup
                .unsupported
                .as_deref()
                .expect("the cmaf track carries the unsupported state"),
            prft: setup
                .prft()
                .map(|state| state.as_ref())
                .expect("the cmaf track carries the prft state"),
            decryption: setup.decryption(),
        }),
        _ => None,
    };
    let video_context = VideoStreamContext {
        delivery,
        group_switch: &ctx.group_switch,
        locmaf,
        cmaf,
    };
    let frames = decode_video_stream(
        stream,
        &ctx.data_plane,
        stream_id,
        header.group_id,
        sg_decoder,
        decoder.as_mut(),
        &video_context,
    )
    .await;
    // decode_video_stream の return 経路 (FIN / RESET_STREAM / STOP_SENDING /
    // 読み取りエラー / 配送の打ち切り) はすべてここで吸収し、begin と end を
    // 1 対 1 にする
    if gate_enabled {
        ctx.group_switch.end_stream(header.group_id, stream_id.0);
    }
    tracing::debug!(
        "Stream #{}: video group {} complete ({frames} frames)",
        ctx.stream_num,
        header.group_id,
    );
}

/// Subgroup stream で届く音声 Object を処理する
///
/// デコーダは subscription で 1 つを共有する。stream ごとに作ると 20 ms ごとに
/// 状態が失われ、フレーム境界で波形が不連続になる。
pub(super) async fn handle_subgroup_audio_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    sg_decoder: &mut SubgroupStreamDecoder,
    ctx: &StreamTaskContext,
) {
    let Some((sample_rate, channels)) = ctx.audio_params else {
        tracing::warn!(
            "Stream #{}: audio stream arrived but audio is not configured",
            ctx.stream_num
        );
        let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
        let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
        return;
    };
    // Audio Config の中身はコーデック依存 (draft-ietf-moq-loc-05 §2.3.3.1 (Audio Config))
    // のため、catalog の codec に応じて OpusHead / AudioSpecificConfig として解釈する。
    // 再生のデコーダは catalog のサンプルレートとチャンネル数だけで構成できるため、
    // 検証は OpusHead の catalog との整合に限る。
    // 検証済み世代は subscription で共有する: decode_audio_stream は subgroup stream
    // ごとに呼ばれるが、OpusHead はセッションで 1 回しか送られないため、共有しないと
    // 2 本目以降の stream が OpusHead を待ち続けて音声が途切れる。datagram 配送の
    // 音声とも共有する。
    let delivery = AudioDelivery {
        audio_tx: &ctx.audio_tx,
        audio_config_validated_generation: &ctx.audio_config_validated_generation,
        session_generation: ctx.session_generation,
        codec: ctx
            .audio_codec
            .as_deref()
            .map_or(AudioCodecKind::Other, AudioCodecKind::from_codec),
        catalog_sample_rate: sample_rate,
        catalog_channels: channels,
        recorder: ctx.recorder.as_ref(),
        termination_tx: &ctx.termination_tx,
        catch_up: ctx.audio_catch_up.as_ref(),
        delivery_order: ctx.audio_delivery_order.as_ref(),
    };
    let audio_context = AudioSubgroupContext {
        header,
        delivery: &delivery,
        last_received_locations: &ctx.last_received_locations,
        audio: ctx.audio.clone(),
    };
    // cmaf 音声の object モードでは、Group 内の複数 Subgroup stream を Object ID 順に
    // 並べ替えてから配送する。並べ替えと配送の直列化は購読で共有する AudioObjectMode が
    // 行うため、ここでは復号器を先にロックしない。
    if ctx
        .audio
        .as_ref()
        .is_some_and(MediaTrackSetup::is_audio_object_mode)
    {
        let objects = decode_audio_object_mode_stream(
            stream,
            &ctx.data_plane,
            stream_id,
            sg_decoder,
            ctx.audio_decoder.as_ref(),
            &audio_context,
        )
        .await;
        tracing::debug!(
            "Stream #{}: audio group {} complete ({} objects)",
            ctx.stream_num,
            header.group_id,
            objects,
        );
        return;
    }
    // 再生を行わない場合はロックを取らずに録画だけを行う
    let mut decoder = match ctx.audio_decoder.as_ref() {
        Some(decoder) => Some(decoder.lock().await),
        None => None,
    };
    let chunks = decode_audio_stream(
        stream,
        &ctx.data_plane,
        stream_id,
        sg_decoder,
        decoder.as_deref_mut(),
        &audio_context,
    )
    .await;
    tracing::debug!(
        "Stream #{}: audio group {} complete ({chunks} chunks)",
        ctx.stream_num,
        header.group_id,
    );
}

/// Subgroup stream で届くカタログを main ループへ渡す
///
/// 購読の確立後に配られたカタログを読み、状態 (`MsfCatalogReceiver`) を所有する main ループへ
/// 渡す。状態を stream task 側に持たせないのは、複数の Group の stream が同時に
/// 走りうるためである。ヘッダは既に登録済みであるため、ヘッダ登録を含む
/// `read_catalog_subgroup_stream` は呼ばない (同じ stream への再登録は session error 0x3 に
/// なる)。
pub(super) async fn handle_subgroup_catalog_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    sg_decoder: &mut SubgroupStreamDecoder,
    ctx: &StreamTaskContext,
) {
    match read_catalog_objects(
        stream,
        &ctx.data_plane,
        stream_id,
        sg_decoder,
        header,
        ctx.catalog_compression,
        &ctx.catalog_fragment,
    )
    .await
    {
        Ok(objects) => {
            for object in objects {
                if ctx.catalog_tx.send(object).await.is_err() {
                    // main ループが終了した
                    return;
                }
            }
        }
        Err(e) => {
            if let Error::Moqt(error) = &e {
                request_session_termination_for_decode_error(&ctx.termination_tx, error);
            }
            tracing::warn!(
                "Stream #{}: failed to read catalog stream: {e}",
                ctx.stream_num
            );
            // 読み切れなかった stream を Session の会計から外す。残すと timeout まで
            // open_incoming_subgroup_count が戻らず、cleanup_ready() が false のまま
            // になって forget_subscription と GOAWAY drain が進まない
            // (fill fetch の失敗経路と同じ扱い)
            let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
        }
    }
}

/// Subgroup stream で届く SAP Type timeline Object を処理する
///
/// timeline Object の payload は Event Timeline の JSON であり、Track Property の
/// `MSF_COMPRESSION` に従って圧縮されている (draft-ietf-moq-msf-02 §8.4)。解析・検証に
/// 失敗しても media の再生は止めず、英語の警告を出して次の Object へ進む。
/// `MSF_EVENT_TIMELINE_HEADER` Track Property はこの example では使わないため読まない
/// (draft-ietf-moq-cmsf-02 §3.8.1)。
pub(super) async fn handle_subgroup_sap_timeline_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    sg_decoder: &mut SubgroupStreamDecoder,
    ctx: &StreamTaskContext,
) {
    loop {
        let object = match sg_decoder.try_decode_object() {
            Ok(Some(object)) => object,
            Ok(None) => {
                match receive_registered_stream_data(stream, &ctx.data_plane, stream_id).await {
                    Ok(Some(data)) => {
                        sg_decoder.push_bytes(data);
                        continue;
                    }
                    Ok(None) => return,
                    Err(e) => {
                        log_failure(
                            format_args!(
                                "Stream #{}: failed to read SAP type timeline stream: {e}",
                                ctx.stream_num
                            ),
                            is_transport_session_end(&e),
                        );
                        return;
                    }
                }
            }
            Err(e) => {
                request_session_termination_for_decode_error(&ctx.termination_tx, &e);
                tracing::warn!(
                    "Stream #{}: failed to decode a SAP type timeline object header: {e}",
                    ctx.stream_num
                );
                let _ = drain_registered_stream_to_end(stream, &ctx.data_plane, stream_id).await;
                return;
            }
        };
        let accepted = match ctx.data_plane.recv_subgroup_object(stream_id, &object) {
            Ok(TrackDataAcceptance::Accepted) => true,
            Ok(
                TrackDataAcceptance::UnknownTrackAlias
                | TrackDataAcceptance::FilteredOut
                | TrackDataAcceptance::Discarded,
            ) => false,
            Err(e) => {
                tracing::warn!(
                    "Stream #{}: failed to register a SAP type timeline object: {e}",
                    ctx.stream_num
                );
                let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
                return;
            }
        };
        if object.payload_length == 0 {
            continue;
        }
        // 配送しない Object でも payload は wire 上に存在するため読み出して消費する
        let payload = match read_sap_timeline_payload(stream, ctx, stream_id, sg_decoder).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(
                    "Stream #{}: failed to read a SAP type timeline payload: {e}",
                    ctx.stream_num
                );
                let _ = ctx.data_plane.send_data_stream_stop_sending(stream_id);
                return;
            }
        };
        if !accepted {
            continue;
        }
        let location = Location {
            group_id: header.group_id,
            object_id: object.object_id,
        };
        // 移行後の再購読の Location Filter に使うため、適用結果に関わらず受信位置を記録する
        record_last_location(
            &ctx.last_received_locations,
            TrackKind::SapTimeline,
            location,
        );
        let (outcome, records) = {
            let mut state = ctx
                .sap_timeline_state
                .lock()
                .expect("SAP timeline state lock must not be poisoned");
            let outcome = state.apply_object(location, &payload);
            (outcome, state.records().len())
        };
        match outcome {
            Ok(CmsfSapTypeTimelineOutcome::Replaced) => {
                tracing::info!(
                    "Applied the independent SAP type timeline: group_id={}, object_id={}, records={records}",
                    location.group_id,
                    location.object_id,
                );
            }
            Ok(CmsfSapTypeTimelineOutcome::IncrementalApplied) => {
                tracing::info!(
                    "Applied the incremental SAP type timeline: group_id={}, object_id={}, records={records}",
                    location.group_id,
                    location.object_id,
                );
            }
            Ok(CmsfSapTypeTimelineOutcome::Ignored(reason)) => {
                tracing::debug!(
                    "Ignored a SAP type timeline object: group_id={}, object_id={}, reason={reason}",
                    location.group_id,
                    location.object_id,
                );
            }
            Err(e) => {
                // timeline の解析・検証失敗は media の再生を止めない
                tracing::warn!(
                    "Ignoring an invalid SAP type timeline object: group_id={}, object_id={}, {e}",
                    location.group_id,
                    location.object_id,
                );
            }
        }
    }
}

/// SAP Type timeline の Subgroup stream から次の Object の payload を読み出す
///
/// stream の終端では `None` を返す。FIN が Object の途中で届いた場合は既存の media 経路と
/// 同じく警告を残して `None` にする。
async fn read_sap_timeline_payload(
    stream: &mut transport::RecvStream,
    ctx: &StreamTaskContext,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
) -> Result<Option<Bytes>> {
    loop {
        if let Some(payload) = sg_decoder.try_read_payload() {
            return Ok(Some(payload));
        }
        match receive_registered_stream_data_outcome(stream, &ctx.data_plane, stream_id).await? {
            RegisteredStreamData::Data(data) => sg_decoder.push_bytes(data),
            RegisteredStreamData::End(end) => {
                report_mid_object_fin_if_needed(
                    &ctx.data_plane,
                    stream_id,
                    &end,
                    &sg_decoder.finish(),
                );
                return Ok(None);
            }
            RegisteredStreamData::StoppedBySession => return Ok(None),
        }
    }
}

/// Subgroup header を Session へ登録する
///
/// Track Alias が未確立 (`UnknownTrackAlias`) の場合は、draft-ietf-moq-transport-23
/// §3.1.3.1 (Unknown Track Alias) の "buffer it briefly" に従い、購読が確立するまで
/// 短時間ストリームを保持する。保持の上限とタイムアウトは
/// [`shiguredo_moqt::pending_subgroup_buffer::PendingSubgroupBuffer`] が管理する。
///
/// 保持している間に読んだチャンクは、確立を検出した時点で `decoder` へ積み直す。decoder は
/// header を復号済みであり、保留中はストリームを読んでも decoder へ積んでいないため、
/// 積み直すだけで続きから復号できる。
///
/// 保留バッファは session で 1 つ共有する。この関数は自分の entry の識別子を保持し、
/// `take_ready_for` で自分の通知だけを引き取るため、他の stream task が保持する entry を
/// 引き取ることはない。バッファを task ローカルに持つと per-session の上限が per-stream の
/// 上限としてしか働かない。
///
/// 購読の確立は 2 つの経路で検出する。
///
/// - `recv_subgroup_header` の再試行が `Accepted` を返す (Session が alias を解決できる)。
///   この task は自分で header を受理した (検出元)。`note_subscriber` で同じ alias の全
///   entry に通知したあと、次のループで自分の entry を引き取ったら再試行せずに復帰する。
///   受理済みの stream への 2 度目の SUBGROUP_HEADER は session の契約
///   (`draft-ietf-moq-transport-23` §12.2 の `UNEXPECTED_MESSAGE` (0x303)) で拒否されるため、
///   検出元での再試行は行わない
/// - 別の task が検出元となった場合 (受信ループ実行中の `reissue_request` による購読確立や、
///   同一 alias の並行 stream task による確立検出)、その通知で起きた task (検出先) は
///   `Subscriber` を引き取った時点では自分の stream の header が未受理であり、復帰の前に
///   自分の `recv_subgroup_header` を再試行して `Accepted` を確認する
///
/// 検出先の再試行の処理:
///
/// - `Accepted` → チャンクを戻して復帰する。この経路で `note_subscriber` を呼ぶ必要は無い
///   (各 task が自分の再試行で検出するため)
/// - `UnknownTrackAlias` → 保留を続ける。entry は引き取りの直後に削除されるため、チャンクと
///   期限を task ローカルで保持する (`continue_pending_subscriber_locally` 参照)
/// - `Discarded` / `FilteredOut` → 通常の再試行分岐と同じく `abort_subgroup_stream` で会計を
///   閉じて破棄する
/// - エラー → 通常の再試行分岐の `Err` と同じく会計を閉じずに破棄する
///
/// `note_subscriber` は理由設定済みの entry に対して no-op であり、entry の引き取りは 1 回限り
/// であるため、複数 task が各自の再試行でいくら `Accepted` を観測しても重複処理は起こらない。
///
/// FIN の終端通知は遅らせる (`draft-ietf-moq-transport-23` §3.1.3.1 の保持)。保持中に FIN を
/// 読んだ場合は entry を理由未設定のまま維持して読み出しを止め、検出先の再試行と同じく
/// 自分の `recv_subgroup_header` 再試行で確立を待つ (購読の確立は別 task の `note_subscriber`
/// でも起こる)。確立後に保持チャンクを decoder へ戻すと、decode ループが `End(Fin)` を
/// 観測して初めて session の `recv_data_stream_closed` を 1 度だけ通るため、FIN の会計
/// 通知は二重にならない。期限切れ / RESET_STREAM / STOP_SENDING 指示による abort では
/// 会計を `send_data_stream_stop_sending` で閉じるため、FIN の通知は成功経路・破棄経路の
/// どちらでも 1 回以内である。移植元の moqt-js (外部リポジトリ) は FIN の時点で subscriber
/// が居なければ entry を破棄する。本 example は保持を継続して購読の確立を待つ点が異なる
/// (`draft-ietf-moq-transport-23` §3.1.3.1 の保持の目的を FIN 済みの stream でも果たすため)。
///
/// 戻り値が false の場合は header を登録できず、ストリームを破棄した
/// (会計から外して読み捨て済み。wire の STOP_SENDING は送らない)。
///
/// 保留は stream task の同時実行枠を最大 `timeout_us` (既定 5 秒) 占有する。未知の alias の
/// ストリームが枠の数だけ同時に届くと、その間は新しいストリームの処理が始まらない。
/// 保持量は per-stream の上限に加え、session 共有のバッファの per-session の上限でも抑えられ、
/// 占有は期限で解消するため、無制限には増えない。
pub(super) async fn register_subgroup_header(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    decoder: &mut SubgroupStreamDecoder,
    stream_num: u64,
    pending_subgroups: &SharedPendingSubgroupBuffer,
) -> bool {
    match data_plane.recv_subgroup_header(stream_id, header) {
        Ok(TrackDataAcceptance::Accepted) => return true,
        Ok(TrackDataAcceptance::UnknownTrackAlias) => {}
        // draft-ietf-moq-transport-23 §3.1.3 (Track Alias): キャンセル済み subscription へ
        // 遅れて届いた Object。未知 alias と違い確実に不要なので保持しない。
        Ok(TrackDataAcceptance::Discarded) => {
            tracing::debug!(
                "Stream #{stream_num}: discarding objects for cancelled track alias={}",
                header.track_alias,
            );
            abort_subgroup_stream(stream, data_plane, stream_id).await;
            return false;
        }
        // draft-ietf-moq-transport-23 §3.1 (Subscriptions): フィルタ再適用の結果
        // どの subscription にも属さなかった Object。セッションは閉じずに捨てる。
        Ok(TrackDataAcceptance::FilteredOut) => {
            tracing::debug!(
                "Stream #{stream_num}: object filtered out for track alias={}",
                header.track_alias,
            );
            abort_subgroup_stream(stream, data_plane, stream_id).await;
            return false;
        }
        Err(e) => {
            // MoqtClient の登録 API は全エラーを `TransportError::Internal` に写すため、
            // ここはセッション終了でも warn のままにする
            tracing::warn!("Stream #{stream_num}: failed to register subgroup header: {e}");
            return false;
        }
    }

    // 保留経路。バッファは session で共有し、この task は自分の entry の識別子だけを保持する。
    // 引き取りは `take_ready_for` で行うため、他の task の entry を引き取ることはない。
    let options = DEFAULT_PENDING_SUBGROUP_BUFFER_OPTIONS;
    let added_us = monotonic_now_us();
    let id = {
        let mut pending = pending_subgroups.lock().await;
        pending.add(header.track_alias, added_us)
    };
    let deadline_us = added_us.saturating_add(options.timeout_us);
    // 検出元フラグ。自分のループ再試行で `Accepted` を観測した task は、引き取り後に
    // 自分の再試行を行ってはいけない (session は受理済み stream への 2 度目の
    // SUBGROUP_HEADER を UNEXPECTED_MESSAGE (0x303) で拒否する)
    let mut detected_self = false;
    // FIN を観測して読み出しを止めた状態。保持チャンクは捨てず、Session への会計通知は
    // 保持解除後の decode ループで行うため、entry は理由未設定のまま保持する
    let mut hold_fin = false;
    tracing::debug!(
        "Stream #{stream_num}: holding subgroup stream until the track alias={} is established",
        header.track_alias,
    );
    loop {
        // 通知済み (購読の確立 / 期限切れ / 上限超過 / 終端) の自分の entry を引き取る。
        // 引き取りと削除を 1 回のロックで行い、ロックを await またぎにしない
        let taken = {
            let mut pending = pending_subgroups.lock().await;
            let ready = pending.take_ready_for(id, monotonic_now_us());
            if let Some(ready) = &ready {
                pending.remove(ready.id);
            }
            ready
        };
        if let Some(ready) = taken {
            match ready.reason {
                PendingNotifyReason::Subscriber => {
                    // 検出元は自分で `Accepted` を観測済みのため再試行せずに復帰する。
                    // 検出先は自分の `recv_subgroup_header` を再試行して受理を確認してから
                    // 復帰する (session は受理済み stream への 2 度目の SUBGROUP_HEADER を
                    // UNEXPECTED_MESSAGE (0x303) で拒否する)
                    let buffered: usize = ready.chunks.iter().map(Bytes::len).sum();
                    let retry = if detected_self {
                        None
                    } else {
                        Some(match data_plane.recv_subgroup_header(stream_id, header) {
                            Ok(TrackDataAcceptance::Accepted) => PendingSubscriberRetry::Accepted,
                            Ok(TrackDataAcceptance::UnknownTrackAlias) => {
                                PendingSubscriberRetry::UnknownTrackAlias
                            }
                            Ok(TrackDataAcceptance::Discarded) => PendingSubscriberRetry::Discarded,
                            Ok(TrackDataAcceptance::FilteredOut) => {
                                PendingSubscriberRetry::FilteredOut
                            }
                            Err(e) => PendingSubscriberRetry::Error(e.to_string()),
                        })
                    };
                    return match pending_subscriber_action(detected_self, retry.as_ref()) {
                        PendingSubscriberAction::Resume => {
                            // 購読が確立した。保持したチャンクを decoder へ戻して続きを読む
                            for chunk in ready.chunks {
                                decoder.push_bytes(chunk);
                            }
                            tracing::debug!(
                                "Stream #{stream_num}: released the held subgroup stream \
                                 (track alias={}, buffered={} bytes)",
                                ready.track_alias,
                                buffered,
                            );
                            true
                        }
                        PendingSubscriberAction::HoldLocal => {
                            // UnknownTrackAlias。entry は削除済みのため task ローカルで
                            // 保留を続ける
                            let hold = LocalPendingHold {
                                chunks: ready.chunks,
                                deadline_us,
                                already_fin: hold_fin,
                            };
                            continue_pending_subscriber_locally(
                                stream, data_plane, stream_id, header, decoder, stream_num, hold,
                            )
                            .await
                        }
                        PendingSubscriberAction::AbortDiscard => {
                            // 既存の再試行分岐と同じく会計を閉じて破棄する。entry は
                            // 引き取り済み・削除済みのため remove は不要である
                            if let Some(PendingSubscriberRetry::Discarded) = retry {
                                tracing::debug!(
                                    "Stream #{stream_num}: discarding objects for cancelled \
                                     track alias={}",
                                    ready.track_alias,
                                );
                            }
                            if let Some(PendingSubscriberRetry::FilteredOut) = retry {
                                tracing::debug!(
                                    "Stream #{stream_num}: object filtered out for \
                                     track alias={}",
                                    ready.track_alias,
                                );
                            }
                            abort_subgroup_stream(stream, data_plane, stream_id).await;
                            false
                        }
                        PendingSubscriberAction::DiscardQuietly => {
                            // 既存の再試行分岐の `Err` と同じく会計を閉じずに破棄する
                            let message = match &retry {
                                Some(PendingSubscriberRetry::Error(e)) => e.clone(),
                                _ => "recv_subgroup_header retry did not run".to_string(),
                            };
                            tracing::warn!(
                                "Stream #{stream_num}: failed to register subgroup header: \
                                 {message}"
                            );
                            false
                        }
                    };
                }
                // 購読が確立しないまま保持の上限を過ぎた。破棄した理由を残す
                PendingNotifyReason::Timeout => {
                    tracing::warn!(
                        "Stream #{stream_num}: dropping the held subgroup stream \
                         (track alias={} was not established within {} ms)",
                        ready.track_alias,
                        options.timeout_us / 1000,
                    );
                }
                PendingNotifyReason::OverflowPerStream => {
                    tracing::warn!(
                        "Stream #{stream_num}: dropping the held subgroup stream \
                         (per-stream buffer overflow: track alias={}, limit={} bytes)",
                        ready.track_alias,
                        options.per_stream_max_bytes,
                    );
                }
                PendingNotifyReason::OverflowPerSession => {
                    tracing::warn!(
                        "Stream #{stream_num}: dropping the held subgroup stream \
                         (per-session buffer overflow: track alias={}, limit={} bytes)",
                        ready.track_alias,
                        options.per_session_max_bytes,
                    );
                }
                // session が閉じた。以降の受信は失敗するため保留を打ち切る
                PendingNotifyReason::SessionClose => {
                    tracing::debug!(
                        "Stream #{stream_num}: session closed while holding the subgroup stream \
                         (track alias={})",
                        ready.track_alias,
                    );
                }
                // FIN / RESET_STREAM / Session の STOP_SENDING 指示でストリームが終わった
                PendingNotifyReason::EndOfStream => {
                    tracing::debug!(
                        "Stream #{stream_num}: stream ended while holding the subgroup stream \
                         (track alias={})",
                        ready.track_alias,
                    );
                }
            }
            abort_subgroup_stream(stream, data_plane, stream_id).await;
            return false;
        }

        // 購読の確立を再試行する。確立していれば Session が alias を解決して受理する
        match data_plane.recv_subgroup_header(stream_id, header) {
            Ok(TrackDataAcceptance::Accepted) => {
                // 確立を検出した (検出元)。entry を引き取り待ちにして次のループでチャンクを戻す
                detected_self = true;
                pending_subgroups
                    .lock()
                    .await
                    .note_subscriber(header.track_alias);
                continue;
            }
            Ok(TrackDataAcceptance::UnknownTrackAlias) => {}
            Ok(TrackDataAcceptance::Discarded) => {
                tracing::debug!(
                    "Stream #{stream_num}: discarding objects for cancelled track alias={}",
                    header.track_alias,
                );
                pending_subgroups.lock().await.remove(id);
                abort_subgroup_stream(stream, data_plane, stream_id).await;
                return false;
            }
            Ok(TrackDataAcceptance::FilteredOut) => {
                tracing::debug!(
                    "Stream #{stream_num}: object filtered out for track alias={}",
                    header.track_alias,
                );
                pending_subgroups.lock().await.remove(id);
                abort_subgroup_stream(stream, data_plane, stream_id).await;
                return false;
            }
            Err(e) => {
                tracing::warn!("Stream #{stream_num}: failed to register subgroup header: {e}");
                pending_subgroups.lock().await.remove(id);
                return false;
            }
        }

        // 期限までは読み続けて保持する。読まないと peer のフロー制御が止まり、確立が
        // 遅れたぶんだけ転送が滞る (draft-ietf-moq-transport-23 §3.1.3.1 は
        // "withhold stream flow control" も MAY とするが、本 example は上限付きで読む)
        let remaining_us = deadline_us.saturating_sub(monotonic_now_us());
        if remaining_us <= 0 {
            // 期限切れ。次のループで take_ready_for が Timeout を返す
            continue;
        }
        // FIN を観測したあとは読み出しを止める。待機は保持の期限 (`deadline_us`) までの
        // 周期待ち (`LocalPendingHold` 用の poll 間隔) と STOP_SENDING 指示の監視で行い、
        // 終端済み stream の即時再配信による busy loop を作らない。購読の確立は次のループの
        // 自分の再試行 (`recv_subgroup_header`) と、他 task の `note_subscriber` で観測する
        if hold_fin {
            tokio::select! {
                biased;
                stop_code = data_plane.wait_data_stream_stop_sending(stream_id) => {
                    // STOP_SENDING 指示。既存の読み出しヘルパと同じく指示の登録を破棄して
                    // stream を止め、終端分岐 (abort) で会計を閉じる
                    data_plane.clear_data_stream_stop_sending(stream_id);
                    if let Err(e) = stream.stop_sending(stop_code).await {
                        tracing::warn!(
                            "Failed to send STOP_SENDING for data stream: \
                             stream_id={}, error_code={stop_code:#x} {e}",
                            stream_id.0
                        );
                    }
                    pending_subgroups.lock().await.note_end_of_stream(id);
                }
                _ = tokio::time::sleep(std::time::Duration::from_micros(
                    remaining_us.min(LOCAL_PENDING_HOLD_POLL_INTERVAL_US).saturating_sub(1)
                        as u64,
                )) => {}
            }
            continue;
        }
        match tokio::time::timeout(
            std::time::Duration::from_micros(remaining_us as u64),
            receive_pending_hold_stream_outcome(stream, data_plane, stream_id),
        )
        .await
        {
            Ok(Ok(RegisteredStreamData::Data(data))) => {
                pending_subgroups.lock().await.push(id, data)
            }
            Ok(Ok(RegisteredStreamData::End(end))) => {
                match pending_hold_end_decision(Some(&end)) {
                    PendingHoldEnd::KeepHoldingWithFin => {
                        // FIN。保持チャンクは捨てず、Session への会計通知を遅らせる。
                        // "通知は最初の 1 回だけ有効" の契約により `note_end_of_stream` を
                        // 呼ばない (後から `note_subscriber` で引き取りできるようにする)。
                        // 読み出しは止める (終端済み stream は FIN を即時に再配信する)
                        hold_fin = true;
                    }
                    PendingHoldEnd::AbortDiscard => {
                        // RESET_STREAM。ストリームの内容が欠けている可能性があるため既存
                        // どおり破棄する。session への会計通知は abort 経路の
                        // `send_data_stream_stop_sending` で行い、ここでは呼ばない
                        pending_subgroups.lock().await.note_end_of_stream(id);
                    }
                }
            }
            Ok(Ok(RegisteredStreamData::StoppedBySession)) => {
                // Session の STOP_SENDING 指示 (DATA_STREAM_TIMEOUT など)。既存の読み出し
                // ヘルパが指示の登録を破棄して stream を止めたため、終端分岐 (abort) で
                // 会計を閉じる
                pending_subgroups.lock().await.note_end_of_stream(id);
            }
            Ok(Err(e)) => {
                log_failure(
                    format_args!("Stream #{stream_num}: failed to read held subgroup stream: {e}"),
                    is_transport_session_end(&e),
                );
                pending_subgroups.lock().await.remove(id);
                return false;
            }
            // 期限切れ。次のループで take_ready_for が Timeout を返す
            Err(_) => {}
        }
    }
}

/// 保留を打ち切った Subgroup ストリームを Session の会計から外し、終端の通知まで読み捨てる
///
/// `send_data_stream_stop_sending` は Session の会計を閉じる通知であり、subgroup stream では
/// wire の STOP_SENDING を送らない (wire の送出は timeout 経路で I/O 層が行う)。会計を閉じないと
/// timeout まで受信 stream が残り、購読の `cleanup_ready()` と GOAWAY drain が進まない。
/// peer が終端を返さない場合この drain は待ち続ける (既知の制限)。
pub(super) async fn abort_subgroup_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) {
    let _ = data_plane.send_data_stream_stop_sending(stream_id);
    // 読み捨てには Session 通知を遅らせる読み出しを使う。FIN を session に未通知のまま
    // abort した stream では、会計は `send_data_stream_stop_sending` で 1 度だけ閉じる
    let _ = drain_registered_stream_quietly(stream, data_plane, stream_id).await;
}
