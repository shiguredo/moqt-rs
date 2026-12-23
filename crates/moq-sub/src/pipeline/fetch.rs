//! FETCH 応答の配送先と映像 FETCH stream の読み取り

use super::*;

/// FETCH 応答 stream の配送先
///
/// 自側が FETCH を発行するのは映像と catalog (catalog 購読の fill fetch) だけである。音声の
/// 明示 FETCH は発行しないため、音声を配送先に持たないことを型で保証する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchTarget {
    /// 映像のメディア FETCH
    Video,
    /// catalog 購読の fill fetch
    Catalog,
}

/// FETCH 応答 stream をどう扱うか
///
/// メディアの FETCH は映像だけを対象にする。音声の明示 FETCH は起動・再購読・再発行の
/// いずれでも発行しない (購読境界の規則により起動・再生・録画への寄与が無いため。音声の
/// 購読境界の規則は将来の fill 経路の防御として残す)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchStreamAction {
    /// 映像の FETCH 応答。映像の配送経路へ流す
    DeliverVideo,
    /// catalog 購読の fill fetch 応答。カタログの状態へ適用する
    DeliverCatalog,
    /// 配送先が無い、または自側が発行していない要求の応答。読み捨てる
    Ignore,
}

/// FETCH 応答 stream の Request ID から配送先を決める
///
/// `fetch_targets` は自側が発行した映像のメディア FETCH の Request ID と、catalog 購読の
/// Request ID を「Request ID → 配送先」で記録した対応表である。FILL_PARAMETERS 付き
/// SUBSCRIBE へは publisher が fill fetch stream を返すため
/// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))、その Request ID も登録して
/// カタログとして適用する。
///
/// 表に無い Request ID でも「自側の要求と対応しない」とは限らない。PUBLISH 起点の初回 fill は
/// peer の PUBLISH の Request ID を載せるため (§3.4.1 (Opening and Closing Fill Fetch
/// Streams)。このアプリは PUBLISH に UNINTERESTED を返すため配送先は無い)、表に現れない。
/// したがって本関数の `Ignore` は「このアプリに配送先が無い」ことだけを意味し、Session への
/// 登録 (FETCH_HEADER の受理と stream の会計) は呼び出し側が本関数より先に行う。
/// 音声の明示 FETCH は発行しないため、音声の Request ID も登録されない。
pub(super) fn fetch_stream_action(
    request_id: u64,
    fetch_targets: &HashMap<u64, FetchTarget>,
) -> FetchStreamAction {
    match fetch_targets.get(&request_id) {
        Some(FetchTarget::Video) => FetchStreamAction::DeliverVideo,
        Some(FetchTarget::Catalog) => FetchStreamAction::DeliverCatalog,
        None => FetchStreamAction::Ignore,
    }
}

/// FETCH 応答 stream から次の entry と Object の payload を読む
///
/// `Ok(None)` は stream の終端 (FIN / RESET_STREAM / Session からの STOP_SENDING 指示) を
/// 表す。`Err` は wire の書式違反、Session への登録失敗、payload を読み切る前の終端を
/// 表し、呼び出し側が読み取りを打ち切る (ログは呼び出し側が出す)。
/// End of Range / End of Group / End of Track の entry は payload を持たないため
/// payload は空になる (draft-ietf-moq-transport-23 §11.4.2 (End of Range) /
/// §11.4.2.2 (Prior Object Fields))。
pub(super) async fn read_fetch_entry(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut FetchStreamDecoder,
) -> Result<Option<(DecodedFetchEntry, Bytes)>> {
    loop {
        let entry = match decoder.try_decode_entry()? {
            Some(entry) => entry,
            None => match receive_registered_stream_data_outcome(stream, data_plane, stream_id)
                .await?
            {
                RegisteredStreamData::Data(data) => {
                    decoder.push_bytes(data);
                    continue;
                }
                RegisteredStreamData::End(end) => {
                    report_mid_object_fin_if_needed(data_plane, stream_id, &end, &decoder.finish());
                    return Ok(None);
                }
                RegisteredStreamData::StoppedBySession => return Ok(None),
            },
        };
        // entry を読むたびに Session の activity を更新する。Object と End of Range /
        // marker のどれも DATA_STREAM_TIMEOUT の activity に含まれる
        // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
        // 失敗は読み取りを打ち切る (この stream の会計が進まない)
        data_plane.recv_fetch_entry(stream_id, &entry)?;
        let payload = match &entry {
            // payload_length == 0 の Object (Object Status のみ) は payload を持たない
            DecodedFetchEntry::Object(obj) if obj.payload_length > 0 => loop {
                if let Some(payload) = decoder.try_read_payload() {
                    break payload;
                }
                match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await? {
                    RegisteredStreamData::Data(data) => decoder.push_bytes(data),
                    RegisteredStreamData::End(end) => {
                        report_mid_object_fin_if_needed(
                            data_plane,
                            stream_id,
                            &end,
                            &decoder.finish(),
                        );
                        return Err(Error::Other(
                            "stream closed before fetch payload".to_string(),
                        ));
                    }
                    RegisteredStreamData::StoppedBySession => {
                        return Err(Error::Other(
                            "stream stopped before fetch payload".to_string(),
                        ));
                    }
                }
            },
            _ => Bytes::new(),
        };
        return Ok(Some((entry, payload)));
    }
}

/// FETCH 応答の Object 以外の entry をログに残す
///
/// Object 以外の entry は配送しない。End of Range の 4 種は取得できなかった理由が異なる
/// (存在しない / 不明 / 期限切れ / Gone) ため、それぞれ別のメッセージで残す
/// (draft-ietf-moq-transport-23 §3.2.2 (Gaps in a Fetch Stream) /
/// §11.4.2 (End of Range))。Gone は元の publisher が再配送できないだけで存在自体は
/// 否定されていない状態であり (同 §2.1.2 (Object States))、存在しないと確定した
/// non-existent と混同しないよう別の理由として扱う。
/// End of Group / End of Track は直前の Object が Group / Track の最終 Object であることを
/// 示す marker であり (同 §11.4.2.2 (Prior Object Fields))、応答の終端としてログに残すだけで
/// 配送しない。Object の entry では何もしない。
pub(super) fn log_fetch_boundary(stream_num: u64, entry: &DecodedFetchEntry) {
    let (reason, group_id, object_id) = match entry {
        DecodedFetchEntry::Object(_) => return,
        DecodedFetchEntry::EndOfNonExistentRange {
            group_id,
            object_id,
        } => ("non-existent", *group_id, *object_id),
        DecodedFetchEntry::EndOfUnknownRange {
            group_id,
            object_id,
        } => ("unknown", *group_id, *object_id),
        DecodedFetchEntry::EndOfTimedOutRange {
            group_id,
            object_id,
        } => ("timed-out", *group_id, *object_id),
        DecodedFetchEntry::EndOfGoneRange {
            group_id,
            object_id,
        } => ("gone", *group_id, *object_id),
        DecodedFetchEntry::EndOfGroup { group_id } => {
            tracing::info!("Stream #{stream_num}: FETCH group ended: group={group_id}");
            return;
        }
        DecodedFetchEntry::EndOfTrack { group_id } => {
            tracing::info!("Stream #{stream_num}: FETCH track ended: group={group_id}");
            return;
        }
    };
    tracing::info!(
        "Stream #{stream_num}: FETCH could not retrieve a {reason} range: \
         group={group_id}, object={object_id}"
    );
}

/// メディア FETCH 応答 stream から映像 Object を読み、live と同じ配送経路へ流す
///
/// `decoding` は復号する先である。group モードでは stream ごとに作る復号器であり、
/// キーフレームから復号を始める判定は live と共有する [`VideoDecodeOrder`] が持つ。object
/// モードでは live と共有する復号器であり、FETCH で渡した位置を live の並べ替えの起点にする
/// ([`ObjectModeVideo::deliver_fetched_object`])。FETCH で取得した Group が live で復号中の
/// Group より古い場合、その Object は `Stale` として復号されない (録画は live の録画が
/// 始まる前に届いた分だけが残る)。購読の境界の判定も live と共有する
/// ([`VideoDeliveryOrder`])。
pub(super) async fn read_video_fetch_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut FetchStreamDecoder,
    stream_num: u64,
    mut decoding: VideoFetchDecoding<'_>,
    delivery: &VideoObjectDelivery<'_>,
) {
    loop {
        let (entry, payload) = match read_fetch_entry(stream, data_plane, stream_id, decoder).await
        {
            Ok(Some(entry)) => entry,
            // FIN / RESET_STREAM / Session からの STOP_SENDING 指示で stream が終わった
            // (live の Subgroup stream と同じ扱い。セッションは閉じない)
            Ok(None) => {
                tracing::debug!("Stream #{stream_num}: video fetch stream ended");
                return;
            }
            Err(e) => {
                log_failure(
                    format_args!("Stream #{stream_num}: failed to read a video fetch entry: {e}"),
                    is_transport_session_end(&e),
                );
                // 読み切れなかった stream を Session の会計から外す (live の Subgroup stream と
                // 同じ扱い)。残すと timeout まで open のままになり、購読の cleanup が進まない
                let _ = drain_registered_stream_to_end(stream, data_plane, stream_id).await;
                return;
            }
        };
        let DecodedFetchEntry::Object(obj) = &entry else {
            log_fetch_boundary(stream_num, &entry);
            continue;
        };
        // payload を持たない Object (Object Status のみ) は live と同じく配送しない
        if obj.payload_length == 0 {
            // LOCMAF では Object Status も delta の参照連鎖を途切れさせるため、次の full
            // chunk または rawBoxes Object から再開する
            if let VideoFetchDecoding::Locmaf { groups, .. } = &mut decoding {
                groups.reset();
            }
            continue;
        }
        // 移行後の再購読で使う「最後に受信した位置」を記録する
        record_last_location(
            delivery.last_received_locations,
            TrackKind::Video,
            Location {
                group_id: obj.group_id,
                object_id: obj.object_id,
            },
        );
        let outcome = match &mut decoding {
            VideoFetchDecoding::PerStream(video_decoder) => {
                deliver_video_object(
                    obj.group_id,
                    obj.object_id,
                    obj.properties_bytes.as_deref(),
                    &payload,
                    video_decoder.as_deref_mut(),
                    delivery,
                )
                .await
            }
            VideoFetchDecoding::ObjectMode(object_mode_video) => {
                object_mode_video
                    .deliver_fetched_object(
                        obj.group_id,
                        obj.object_id,
                        obj.properties_bytes.as_deref(),
                        &payload,
                        delivery,
                    )
                    .await
            }
            VideoFetchDecoding::Locmaf {
                groups,
                decoder,
                unsupported,
                decryption,
            } => {
                // 同じ Group ID の間は同じ再構成状態を使い、Group ID が変わったら前の状態を
                // 捨てる (draft-einarsson-moq-locmaf-02 §3)
                let receiver = groups.receiver_for(obj.group_id);
                deliver_locmaf_video_object(
                    Location {
                        group_id: obj.group_id,
                        object_id: obj.object_id,
                    },
                    obj.properties_bytes.as_deref(),
                    &payload,
                    LocmafVideoReceiver {
                        receiver,
                        unsupported,
                        decryption: *decryption,
                    },
                    decoder.as_deref_mut(),
                    delivery,
                )
                .await
            }
            VideoFetchDecoding::Cmaf {
                receiver,
                decoder,
                unsupported,
                prft,
                decryption,
            } => {
                // cmaf の Object は moof + mdat そのものであり、初期化済みの demuxer を
                // FETCH 応答の Group をまたいで使い回す
                deliver_cmaf_video_object(
                    Location {
                        group_id: obj.group_id,
                        object_id: obj.object_id,
                    },
                    obj.properties_bytes.as_deref(),
                    &payload,
                    CmafVideoReceiver {
                        receiver,
                        unsupported,
                        prft,
                        decryption: *decryption,
                    },
                    decoder.as_deref_mut(),
                    delivery,
                )
                .await
            }
        };
        if video_fetch_stream_needs_cleanup(outcome) {
            // malformed Track はセッション終了ではなく購読 / fetch の cancel で済ませるが
            // (draft-ietf-moq-transport-23 §12.1 (Malformed Tracks))、FETCH 応答 stream を
            // Session の会計に残したままだと DATA_STREAM_TIMEOUT でセッションが閉じる
            // (同 §12.2 (Session Termination Codes))。読み切れなかった stream を会計から
            // 外す (他の Err 経路と同じ後始末)
            let _ = data_plane.send_data_stream_stop_sending(stream_id);
            let _ = drain_registered_stream_to_end(stream, data_plane, stream_id).await;
            return;
        }
        // セッション終了を依頼した場合は main ループが接続を閉じる。依頼が通らなかった
        // 場合も main ループは既に停止しているため、stream の後始末は要らない
        if matches!(outcome, VideoDelivery::Terminated) {
            return;
        }
    }
}

/// FETCH 応答の映像配送を打ち切った後、stream を Session の会計から外すかを返す
///
/// malformed Track はセッションを閉じず、同じ Track の購読 / fetch の cancel で扱う
/// (draft-ietf-moq-transport-23 §12.1 (Malformed Tracks))。ただし FETCH 応答 stream を
/// Session の `data_streams.incoming` に残したままだと、同 §12.2 (Session Termination
/// Codes) の DATA_STREAM_TIMEOUT でセッションが閉じる。STOP_SENDING で stream を会計から
/// 外し、残りのバイトを読み切る必要がある。
///
/// セッション終了を依頼した [`VideoDelivery::Terminated`] と、配送を続ける
/// [`VideoDelivery::Delivered`] では後始末しない。
pub(super) fn video_fetch_stream_needs_cleanup(delivery: VideoDelivery) -> bool {
    matches!(delivery, VideoDelivery::MalformedTrack)
}
