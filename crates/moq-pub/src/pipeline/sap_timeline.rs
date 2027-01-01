//! SAP Type timeline track の Object 生成と送出
//!
//! cmaf 映像の 1 Object に対して、SAP type と media presentation time を記録した
//! SAP Type timeline Object を 1 つ作る。Group の先頭 Object (Object ID 0) は independent
//! timeline、それ以降は incremental update として送る (draft-ietf-moq-cmsf-02 §3.8.3
//! (SAP Type timeline updating))。
//! independent timeline にはその時点でアクセス可能な全 Object の record を含め、
//! incremental update にはその Object の record だけを載せる。
//!
//! 現在の moq-pub は B フレームを扱わず、cmaf の 1 Object は 1 sample である。そのため
//! Group 先頭 Object は SAP type 1、それ以外は SAP type 0 とし、T_SAP と最早 presentation
//! time はどちらもその Object の timestamp のミリ秒 floor 換算になる。

use super::*;

/// アクセス可能な SAP Type timeline の record を保持する実装上の上限
///
/// draft-ietf-moq-cmsf-02 §3.8.3 は independent timeline にアクセス可能なすべての record を
/// 含める SHOULD を定めるが、record を無制限に保持すると長時間の配信でメモリが増え続ける。
/// 1 record は約 32 バイトであり、16,384 件で約 512 KiB に収まる。上限を超えた場合は古い
/// record から捨てる。これは仕様の制約ではなく実装上の防御的上限である。
const MAX_SAP_TIMELINE_RECORDS: usize = 16_384;

/// SAP Type timeline の record 履歴
///
/// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating): "The independent timeline
/// SHOULD contain the records for all Objects of the media track that are accessible at that
/// point." また "If the media track carries an accessibleWindowTime field (MSF Section 5.2.45),
/// the publisher SHOULD NOT include records for Objects outside that window" と定める。
///
/// Group の先頭 Object (Object ID 0) の independent timeline には、その時点でアクセス可能な
/// 全 record を Location 順で載せる。Object ID 1 以降の incremental update には、その
/// Object の record だけを載せる。
///
/// moq-pub はカタログに `accessibleWindowTime` を設定していないため、現状の呼び出しは
/// `accessible_window_time_ms` に `None` を渡す。代わりに media_cache の保持窓
/// (`cache_duration_ms`) を上限として使い、その外の Object は FETCH で配れないため record も
/// 含めない。将来 `accessibleWindowTime` を設定する場合は、その値も窓として使う。
/// 一定レートのライブ配信では wallclock の窓を media presentation time の差として扱える
/// (draft-ietf-moq-msf-02 §5.2.45)。
#[derive(Debug, Default)]
pub(super) struct SapTimelineRecords {
    /// これまでに送った record (Location の昇順)
    records: Vec<CmsfSapTypeRecord>,
}

impl SapTimelineRecords {
    /// 空の record 履歴を作る
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// record を履歴に追加し、この Object の timeline に載せる record 列を返す
    ///
    /// `accessible_window_time_ms` が `Some` のときは、その窓と media_cache の保持窓の
    /// 小さい方より古い record を除外する。`None` のときは media_cache の保持窓だけを使う。
    /// 戻り値は Location の昇順で、Object ID 0 の independent timeline には窓内の全 record を、
    /// Object ID 1 以降の incremental update には追加した record だけを返す。
    pub(super) fn push(
        &mut self,
        record: CmsfSapTypeRecord,
        accessible_window_time_ms: Option<u64>,
        cache_duration_ms: u64,
    ) -> Vec<CmsfSapTypeRecord> {
        // 同じ Location の record が再度届いた場合は置き換える。再送や移行で同じ Object を
        // 二重に記録すると、independent timeline に同じ Location が重複して並ぶためである。
        if let Some(last) = self.records.last_mut()
            && last.group_id == record.group_id
            && last.object_id == record.object_id
        {
            *last = record;
        } else {
            self.records.push(record);
        }

        // 窓の外の record を捨てる。media_cache の保持窓より前の Object は FETCH で配れない
        // ためアクセス可能ではない。accessibleWindowTime が設定されている場合は、その窓も
        // 上限に含める (draft-ietf-moq-msf-02 §5.2.45 / draft-ietf-moq-cmsf-02 §3.8.3)。
        let window_ms = accessible_window_time_ms.map_or(cache_duration_ms, |accessible| {
            accessible.min(cache_duration_ms)
        });
        let latest_ms = self
            .records
            .iter()
            .map(|record| record.time_ms)
            .max()
            .unwrap_or(record.time_ms);
        let threshold_ms = i128::from(latest_ms) - i128::from(window_ms);
        self.records
            .retain(|record| i128::from(record.time_ms) >= threshold_ms);

        // 仕様の SHOULD を満たすための履歴が実装上の上限を超えたら、古い方から捨てる。
        if self.records.len() > MAX_SAP_TIMELINE_RECORDS {
            let excess = self.records.len() - MAX_SAP_TIMELINE_RECORDS;
            self.records.drain(..excess);
        }

        if record.object_id == 0 {
            self.records.clone()
        } else {
            vec![record]
        }
    }
}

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
    // moq-pub はカタログに accessibleWindowTime を設定していないため `None` を渡す。
    // 将来設定する場合はその値を渡す。media_cache の保持窓は常に上限として使う。
    let cache_duration_ms = context.config.cache_duration_ms;
    let records = context
        .sap_timeline_records
        .push(record, None, cache_duration_ms);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// record 履歴が実装上の上限を超えないこと
    ///
    /// independent timeline に含める record は長時間の配信で増え続けるため、実装上の上限で
    /// 古い record から捨てる。上限を超えた後も Location 順を保つ。
    #[test]
    fn record_history_is_bounded_by_the_implementation_limit() {
        let mut records = SapTimelineRecords::new();
        for group_id in 0..MAX_SAP_TIMELINE_RECORDS as u64 {
            records.records.push(CmsfSapTypeRecord {
                group_id,
                object_id: 0,
                sap_type: 1,
                time_ms: 0,
            });
        }
        let result = records.push(
            CmsfSapTypeRecord {
                group_id: MAX_SAP_TIMELINE_RECORDS as u64,
                object_id: 0,
                sap_type: 1,
                time_ms: 0,
            },
            None,
            0,
        );
        assert_eq!(
            result.len(),
            MAX_SAP_TIMELINE_RECORDS,
            "record の数が上限を超えないこと"
        );
        assert_eq!(
            result.first().expect("先頭の record があること").group_id,
            1,
            "上限を超えたら最も古い record を捨てること"
        );
        assert_eq!(
            result.last().expect("末尾の record があること").group_id,
            MAX_SAP_TIMELINE_RECORDS as u64,
            "最後に追加した record が末尾に残ること"
        );
    }
}
