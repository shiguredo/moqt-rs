//! SAP Type timeline track の Object 生成と送出
//!
//! cmaf 映像の 1 Object に対して、SAP type と media presentation time を記録した
//! SAP Type timeline Object を 1 つ作る。Group の先頭 Object (Object ID 0) は independent
//! timeline、それ以降は incremental update として送る (draft-ietf-moq-cmsf-02 §3.8.3
//! (SAP Type timeline updating))。
//!
//! 現在の moq-pub は B フレームを扱わず、cmaf の 1 Object は 1 sample である。そのため
//! Group 先頭 Object は SAP type 1、それ以外は SAP type 0 とし、T_SAP と最早 presentation
//! time はどちらもその Object の timestamp のミリ秒 floor 換算になる。

use super::*;

/// timestamp を track の timescale からミリ秒へ floor 換算する
///
/// SAP Type timeline の record はミリ秒単位の media presentation time を持つ
/// (draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline))。負の時刻は生成しない。
pub(super) fn sap_timeline_time_ms(timestamp: u64, timescale: u32) -> Result<i64> {
    let timescale = u128::from(timescale);
    if timescale == 0 {
        return Err(Error::Other(
            "the SAP Type timeline timescale must not be zero".to_string(),
        ));
    }
    let millis = (u128::from(timestamp) * 1000) / timescale;
    i64::try_from(millis).map_err(|_| {
        Error::Other(format!(
            "the SAP Type timeline presentation time {millis} ms exceeds i64::MAX"
        ))
    })
}

/// 1 つの media Object に対応する SAP Type timeline Object を全配送経路へ送る
///
/// `location` は対応する media Object の Group ID / Object ID であり、timeline Object の
/// Group ID / Object ID と Subgroup の Group ID にそのまま使う。timeline は 1 Group の
/// 全 Object を Subgroup ID 0 の 1 本の stream に載せる。
///
/// Group の先頭 Object では、前の Group の writer を閉じて同じ Group 用の writer を開く。
/// 受信 SUBSCRIBE の購読者も同じ Group 境界で writer を開き直す。Group の途中で受理した
/// 購読には次の Group の先頭 Object から届く (映像の group mapping と同じ規則)。
pub(super) async fn send_sap_timeline_object(
    context: &mut VideoInputContext<'_>,
    location: Location,
    timestamp: u64,
    timescale: u32,
) -> Result<()> {
    let Some(request_id) = *context.sap_timeline_request_id else {
        return Ok(());
    };
    let sap_type = if location.object_id == 0 { 1 } else { 0 };
    let time_ms = sap_timeline_time_ms(timestamp, timescale)?;
    let record = CmsfSapTypeRecord {
        group_id: location.group_id,
        object_id: location.object_id,
        sap_type,
        time_ms,
    };
    let records = [record];
    let timeline = MsfEventTimeline::try_from(records.as_slice())?;
    let payload = encode_event_timeline(&timeline, MsfCompression::None)?;
    // SAP timeline の JSON は小さいため `Vec` で組み立て、送信と `MediaCache` の
    // 1 回だけ `Bytes` へ写して共有する (小さい JSON を `Bytes` で組み立てる利点はない)。
    let payload_bytes = Bytes::copy_from_slice(&payload);
    let properties = LocProperties::new();

    if location.object_id == 0 {
        // 前の Group の PUBLISH writer を閉じ、新しい Group 用の writer を開く
        if let Some(writer) = context.current_sap_timeline_writer.take() {
            writer
                .finish(publish_start_location(
                    context.client,
                    context.sap_timeline_publish_target.as_ref(),
                    request_id,
                ))
                .await?;
        }
        let (handle, data_plane) = publish_sink(
            context.sap_timeline_publish_target.as_ref(),
            context.handle,
            context.data_plane,
        );
        let writer = SubgroupWriter::new(
            handle,
            data_plane,
            request_id,
            SAP_TIMELINE_TRACK_ALIAS,
            location.group_id,
            SubgroupIdMode::Zero,
            0,
            DEFAULT_PUBLISHER_PRIORITY,
            false,
            publish_start_location(
                context.client,
                context.sap_timeline_publish_target.as_ref(),
                request_id,
            ),
        )
        .await?;
        *context.current_sap_timeline_writer = Some(writer);

        // 受信 SUBSCRIBE の timeline 購読も Group の先頭で writer を開き直す
        for peer in context.peer_subscriptions.iter_mut() {
            if peer.track != PublishedTrack::SapTimeline || peer.ended {
                continue;
            }
            if let Some(writer) = peer.writer.take()
                && let Err(e) = writer
                    .finish(context.client.subscription_filter_start(peer.request_id))
                    .await
            {
                if is_peer_stream_reset(&e) {
                    tracing::info!(
                        "Peer SAP Type timeline stream was reset by peer; dropping the subscription: request_id={}",
                        peer.request_id
                    );
                    peer.ended = true;
                    continue;
                }
                tracing::debug!(
                    "Failed to finish a peer SAP Type timeline stream: request_id={}, {e}",
                    peer.request_id
                );
            }
            if peer.ended {
                continue;
            }
            let writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                location.group_id,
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

    // PUBLISH 経路へ書く。writer が無い場合は Group の途中 (移行直後など) の Object なので、
    // 次の Group の先頭から再開する
    let Some(writer) = context.current_sap_timeline_writer.as_mut() else {
        return Ok(());
    };
    let outcome = writer.write_object(&payload_bytes, &properties).await?;
    if outcome == ObjectFilterOutcome::Pass {
        context.media_cache.insert_without_properties(
            context.namespace,
            SAP_TIMELINE_TRACK_NAME.as_bytes(),
            location,
            payload_bytes.clone(),
        );
    }

    // 受信 SUBSCRIBE の購読者にも同じ bytes を送る
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::SapTimeline || peer.ended {
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(&payload_bytes, &properties).await {
            if is_peer_stream_reset(&e) {
                tracing::info!(
                    "Peer SAP Type timeline stream was reset by peer; dropping the subscription: request_id={}",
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
