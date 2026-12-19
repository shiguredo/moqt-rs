//! FETCH と fill fetch stream への応答

use super::*;

/// fill fetch stream を開いて FETCH_HEADER の直後で reset する
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams): fill fetch
/// stream には REQUEST_ERROR が無く、publisher は fill の失敗を reset で伝える。無応答にすると
/// peer が fill を待ち続けるため、応答できない場合も stream を開いて reset する。
pub(super) async fn reject_fill_fetch(client: &mut MoqtClient, request_id: u64) {
    if let Err(e) = client.reject_fill_fetch(request_id).await {
        tracing::warn!("Failed to reject fill fetch (request_id={request_id}): {e}");
    }
}

/// FETCH の初回成功応答に載せるパラメータを組み立てる
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): FETCH_OK が運べるのは EXPIRES と
/// LARGEST_OBJECT である。Largest Object が要求範囲内なら応答はそこへ切り詰められ、
/// LARGEST_OBJECT を載せなければならない (§3.2 (Fetch))。この example は Session を経由せず
/// に Object を書くため Session は Track の Largest Object を観測できない。自前のキャッシュが
/// 把握している値をここで渡す。
pub(super) fn fetch_ok_parameters(largest_in_range: Option<Location>) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    if let Some(largest) = largest_in_range {
        parameters.set_largest_object(largest.group_id, largest.object_id);
    }
    parameters
}

/// FETCH の LOCATION_FILTER から要求 range を決める
///
/// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.3.1 (Location Filters) / §9.19.9 (LOCATION
/// FILTER Parameter): Start の省略時は track の先頭 `{0, 0}`、End の省略時は Largest Object
/// である。要求が Largest Object より先を指しても publisher が持つのは Largest Object まで
/// であるため、`end` は Largest Object でクランプする。
///
/// Largest Object が無い (まだ 1 件も publish していない) track でも、境界の解決を Session と
/// 揃えて先頭側に解決する。この場合に配れる Object は無く、応答は
/// [`FetchPlan::NoPublishedObjects`] として決まり、呼び出し側が
/// `REQUEST_INVALID_RANGE` で拒否する (draft-ietf-moq-transport-23 §3.2 (Fetch))。
///
/// 戻り値の `end` は Largest Object でクランプ済みなので、`largest == end` が
/// 「Largest Object が要求範囲内」の判定になる。範囲内なら FETCH_OK に LARGEST_OBJECT を
/// 載せて応答をそこへ切り詰める MUST があり、範囲外なら要求の End Location が応答範囲の
/// 終端になる (§3.2 (Fetch))。
pub(super) fn fetch_request_range(
    filter: Option<&LocationFilter>,
    largest: Option<Location>,
) -> (Location, Location) {
    let start = filter
        .and_then(|filter| filter.effective_start_location(largest.as_ref()))
        .unwrap_or(Location {
            group_id: 0,
            object_id: 0,
        });
    let end = filter
        .and_then(|filter| {
            filter.effective_end_location(largest.as_ref(), LocationFilterContext::Fetch)
        })
        .or(largest)
        .unwrap_or(start);
    let end = match largest {
        Some(largest) => end.min(largest),
        None => end,
    };
    (start, end)
}

/// FETCH 計画のログ用の種別名を返す
///
/// [`FetchPlan::Serve`] は保持 Object の payload を `Debug` に含むため、
/// ログには種別名だけを出す。
pub(super) fn fetch_plan_kind(plan: &FetchPlan<'_>) -> &'static str {
    match plan {
        FetchPlan::NoPublishedObjects => "no_published_objects",
        FetchPlan::UnsupportedGroupOrder => "unsupported_group_order",
        FetchPlan::EmptyRange => "empty_range",
        FetchPlan::AllUnknown { .. } => "all_unknown",
        FetchPlan::Serve { .. } => "serve",
    }
}

/// メディア (映像 / 音声) の FETCH に応答する
///
/// 配る Object と End of Unknown Range は [`MediaCache::plan`] が決める。ここでは要求
/// range の解決と、FETCH_OK と 1 本の FETCH 応答ストリームの書き出しを行う
/// (draft-ietf-moq-transport-23 §3.2 (Fetch) / §11.4 (Fetch Streams))。
/// 応答は「End of Unknown Range (必要なら) → Object → (全滅なら End of Unknown Range)」を
/// 順に書き、FIN で閉じる。
///
/// 呼び出し元の [`serve_peer_request`] は、Full Track Name がこの example の配信している
/// 映像 / 音声 track であることを [`published_track`] で検証済みである。そのため namespace は
/// `config.namespace` と一致し、ここでは track の配信有無を判定しない。
pub(super) async fn serve_media_fetch(
    client: &mut MoqtClient,
    request_id: u64,
    fetch: &Fetch,
    config: &Config,
    media_cache: &mut MediaCache,
) -> Result<()> {
    let track_name = fetch.track_name.as_slice();
    // draft-ietf-moq-transport-23 §3.3.3 (Combining Filters) は publisher に「すべてのフィルタを
    // 通過した Object だけを送る」MUST を課す。この example はメディアの保持にフィルタ評価を
    // 持たないため、フィルタ付きの FETCH は昇順の保持範囲を返さず拒否する (§1.6 の
    // 「未対応のメッセージには NOT_SUPPORTED で応答する」に従う)
    if fetch.parameters.has_range_filters() {
        tracing::warn!(
            "Rejecting media FETCH with a range filter (request_id={request_id}, track={}): filters are not supported",
            String::from_utf8_lossy(&fetch.track_name),
        );
        client
            .send_request_error(
                request_id,
                REQUEST_NOT_SUPPORTED,
                "range filters are not supported",
            )
            .await?;
        return Ok(());
    }
    // 要求された Location Filter から range を解決する。wire 経路では decode 層が不正な
    // 符号化を弾くため、ここでの失敗はアプリが手組みしたメッセージだけが到達する
    let filter = match fetch.parameters.location_filter_typed() {
        Ok(filter) => filter,
        Err(e) => {
            tracing::warn!(
                "Rejecting media FETCH with invalid filter (request_id={request_id}): {e}"
            );
            client
                .send_request_error(
                    request_id,
                    REQUEST_INVALID_FILTER,
                    "invalid location filter",
                )
                .await?;
            return Ok(());
        }
    };
    let largest = media_cache.largest(&config.namespace, track_name);
    let (start, end) = fetch_request_range(filter.as_ref(), largest);
    // draft-ietf-moq-transport-23 §3.2 (Fetch): Largest Object が要求範囲内なら応答は
    // そこへ切り詰められ、LARGEST_OBJECT を FETCH_OK に載せなければならない。
    // `end` は Largest Object でクランプ済みのため、一致すれば範囲内である。
    let largest_in_range = largest.filter(|largest| *largest == end);
    let plan = media_cache.plan(
        &config.namespace,
        track_name,
        fetch.parameters.group_order(),
        start,
        end,
        false,
    );
    tracing::debug!(
        "Media FETCH plan selected: request_id={request_id}, track={}, start={start:?}, \
         end={end:?}, plan={}",
        String::from_utf8_lossy(track_name),
        fetch_plan_kind(&plan),
    );
    let entries = plan.entries();
    match &plan {
        FetchPlan::NoPublishedObjects => {
            // draft-ietf-moq-transport-23 §3.2 は「Object が publish されていない track への
            // FETCH」に INVALID_RANGE を返す MUST を課す
            tracing::warn!(
                "Rejecting FETCH for a track without published objects: {}",
                String::from_utf8_lossy(track_name),
            );
            client
                .send_request_error(
                    request_id,
                    REQUEST_INVALID_RANGE,
                    "no objects have been published for the track",
                )
                .await?;
        }
        FetchPlan::EmptyRange => {
            // 要求 range に存在する Object が無い。FETCH_OK を返し、FETCH_HEADER だけの
            // stream を FIN で閉じる (draft-ietf-moq-transport-23 §3.2.1 (Fetch Object
            // Delivery))
            client
                .send_fetch_ok(
                    request_id,
                    fetch_ok_parameters(largest_in_range),
                    TrackProperties::new(),
                )
                .await?;
            let writer = client.open_fetch_response(request_id).await?;
            writer.finish().await?;
            tracing::info!(
                "Served media FETCH with an empty range (request_id={request_id}, track={}, \
                 start={start:?}, end={end:?})",
                String::from_utf8_lossy(track_name),
            );
        }
        FetchPlan::UnsupportedGroupOrder => {
            // draft-ietf-moq-transport-23 §3.2.1 (Fetch) は要求された group order で送る MUST を
            // 課す。降順で返す実装を持たないため、昇順で返さず拒否する
            tracing::warn!(
                "Rejecting FETCH with a descending group order (request_id={request_id}, track={})",
                String::from_utf8_lossy(track_name),
            );
            client
                .send_request_error(
                    request_id,
                    REQUEST_NOT_SUPPORTED,
                    "descending group order is not supported",
                )
                .await?;
        }
        FetchPlan::AllUnknown { .. } => {
            // 要求 range 全体が不明である。End of Unknown Range を 1 件だけ書く
            // (draft-ietf-moq-transport-23 §11.4.2 (End of Range))。応答範囲の終端は要求と
            // LARGEST_OBJECT から Session が決めるため、ここでは要求 range の終端を渡す
            serve_fetch_entries(
                client,
                request_id,
                track_name,
                end,
                largest_in_range,
                &entries,
            )
            .await?;
        }
        FetchPlan::Serve { .. } => {
            // 応答範囲の終端は要求 range の終端 (Largest Object でクランプ済み)
            serve_fetch_entries(
                client,
                request_id,
                track_name,
                end,
                largest_in_range,
                &entries,
            )
            .await?;
        }
    }
    Ok(())
}

/// fill fetch stream の応答に使う要求
#[derive(Debug, Clone, Copy)]
pub(super) struct FillFetchRequest {
    /// fill fetch stream を開いた起因メッセージの Request ID
    pub(super) request_id: u64,
    /// 起因メッセージが属する購読の Request ID
    pub(super) subscription_request_id: u64,
    /// fill range の先頭
    pub(super) start: Location,
    /// fill range の終端
    pub(super) end: Location,
    /// fill fetch stream に実効 Range Filters があるか
    pub(super) has_range_filters: bool,
}

/// fill fetch の要求値から `MediaCache::plan` を呼ぶ
///
/// `FillFetchRequest::has_range_filters` をそのまま plan に渡す。イベントから要求までの
/// 伝播と plan の marker 条件を分けてテストできるよう、副作用のない関数にしている。
pub(super) fn plan_media_fill_fetch<'a>(
    media_cache: &'a mut MediaCache,
    namespace: &TrackNamespace,
    track_name: &[u8],
    group_order: Option<u8>,
    request: &FillFetchRequest,
) -> FetchPlan<'a> {
    media_cache.plan(
        namespace,
        track_name,
        group_order,
        request.start,
        request.end,
        request.has_range_filters,
    )
}

/// FILL_PARAMETERS 付き購読のために開かれた fill fetch stream に応答する
///
/// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §3.4.1 (Opening and Closing Fill
/// Fetch Streams): FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE を処理した publisher は、
/// 起因メッセージの Request ID を載せた FETCH_HEADER に続けて fill range の Object を書き、
/// FIN で閉じる。FETCH_OK は送らない。応答できない場合は FETCH_HEADER の直後で reset して
/// 失敗を伝える (無応答にすると peer が fill を待ち続ける)。
///
/// カタログは従来どおり現在のカタログ Object 1 つだけを返し、映像 / 音声は
/// [`MediaCache::plan`] が決めた fill range の Object と End of Range を返す。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(super) async fn serve_fill_fetch_stream(
    client: &mut MoqtClient,
    config: &Config,
    catalog: &CatalogState,
    media_cache: &mut MediaCache,
    request: FillFetchRequest,
) {
    match client.subscription_track_name(request.subscription_request_id) {
        Some(track) if track == MSF_CATALOG_TRACK_NAME => {
            serve_catalog_fill_fetch(client, catalog, request).await;
        }
        Some(track) => {
            // SUBSCRIBE は配信中の track だけを受理しているが、namespace の一致も含めて
            // published_track で改めて照合する。映像 / 音声 / SAP Type timeline 以外は
            // MediaCache に対応する保持が無いため reset する (§3.4.1)
            match published_track(config, &config.namespace, &track) {
                Some(
                    PublishedTrack::Video | PublishedTrack::Audio | PublishedTrack::SapTimeline,
                ) => {
                    serve_media_fill_fetch(client, config, media_cache, request, &track).await;
                }
                _ => {
                    tracing::warn!(
                        "Rejecting fill fetch for an unsupported track: track={}",
                        String::from_utf8_lossy(&track),
                    );
                    reject_fill_fetch(client, request.request_id).await;
                }
            }
        }
        None => {
            // subscription を引けない経路 (回収済みなど) も reset で伝える
            tracing::warn!(
                "Rejecting fill fetch for an unresolved subscription: request_id={}",
                request.request_id,
            );
            reject_fill_fetch(client, request.request_id).await;
        }
    }
}

/// カタログ track の fill fetch stream に応答する
///
/// 送るのは現在のカタログ Object 1 つだけである。これが fill range に入らない場合
/// (過去 Group だけを指す range など) は応答できないため reset で失敗を伝える。
pub(super) async fn serve_catalog_fill_fetch(
    client: &mut MoqtClient,
    catalog: &CatalogState,
    request: FillFetchRequest,
) {
    let Some(location) = catalog.publication.location else {
        // カタログ未確定 (cmaf の確定前) は Largest Object が無い
        tracing::info!(
            "Rejecting catalog fill fetch before the catalog is published: request_id={}",
            request.request_id
        );
        reject_fill_fetch(client, request.request_id).await;
        return;
    };
    let Some(catalog_json) = catalog.json() else {
        tracing::info!(
            "Rejecting catalog fill fetch without a catalog JSON: request_id={}",
            request.request_id
        );
        reject_fill_fetch(client, request.request_id).await;
        return;
    };
    if location < request.start || location > request.end {
        tracing::info!(
            "Rejecting catalog fill fetch outside the requested range: request_id={}, location={:?}",
            request.request_id,
            location,
        );
        reject_fill_fetch(client, request.request_id).await;
    } else if let Err(e) = client
        .send_fill_fetch_response(
            request.request_id,
            location.group_id,
            location.object_id,
            catalog_json,
            CATALOG_PUBLISHER_PRIORITY,
        )
        .await
    {
        // 失敗しても publisher は停止しない。Terminated / 回収済みの
        // subscription は通常の失敗条件である (§3.4.1)
        tracing::warn!(
            "Failed to serve catalog fill fetch (request_id={}): {e}",
            request.request_id
        );
    } else {
        tracing::info!(
            "Served catalog fill fetch (request_id={}, group={})",
            request.request_id,
            location.group_id,
        );
    }
}

/// 映像 / 音声 track の fill fetch stream に応答する
///
/// fill fetch stream は FETCH_OK を送らず、FETCH_HEADER の後に [`FetchPlan::entries`] が
/// 決めた Object と End of Range を書いて FIN で閉じる (draft-ietf-moq-transport-23
/// §3.4 / §3.4.1)。FETCH では REQUEST_ERROR で拒否する `NoPublishedObjects` と
/// `UnsupportedGroupOrder` は、fill fetch stream に REQUEST_ERROR が無いため reset で
/// 伝える。空 range は FETCH_HEADER だけを書いて FIN (FETCH の空応答と同じ本文)、
/// `AllUnknown` は End of Unknown Range を書いて FIN にする (§3.2.1 / §3.2.2)。
///
/// GROUP_ORDER は購読の値を解決する。`FILL_PARAMETERS` 内側の GROUP_ORDER で上書きできる
/// (draft-ietf-moq-transport-23 §9.19.8) が、`SessionEvent::OpenFillFetchStream` は
/// 解決後の GROUP_ORDER を運ばないため、ここでは購読の GROUP_ORDER だけを使う。
/// 降順は FETCH と同様に昇順で返さず reset する。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(super) async fn serve_media_fill_fetch(
    client: &mut MoqtClient,
    config: &Config,
    media_cache: &mut MediaCache,
    request: FillFetchRequest,
    track_name: &[u8],
) {
    let group_order = client.subscription_group_order(request.subscription_request_id);
    let plan = plan_media_fill_fetch(
        media_cache,
        &config.namespace,
        track_name,
        group_order,
        &request,
    );
    tracing::debug!(
        "Media fill fetch plan selected: request_id={}, track={}, start={:?}, end={:?}, plan={}",
        request.request_id,
        String::from_utf8_lossy(track_name),
        request.start,
        request.end,
        fetch_plan_kind(&plan),
    );
    let (entries, entry_count) = match &plan {
        FetchPlan::NoPublishedObjects => {
            tracing::warn!(
                "Rejecting fill fetch for a track without published objects: request_id={}, track={}",
                request.request_id,
                String::from_utf8_lossy(track_name),
            );
            reject_fill_fetch(client, request.request_id).await;
            return;
        }
        FetchPlan::UnsupportedGroupOrder => {
            tracing::warn!(
                "Rejecting fill fetch with an unsupported group order (request_id={}, track={})",
                request.request_id,
                String::from_utf8_lossy(track_name),
            );
            reject_fill_fetch(client, request.request_id).await;
            return;
        }
        // FETCH は FETCH_OK と FETCH_HEADER だけの stream を返す。fill fetch stream は
        // FETCH_OK を送らないため、FETCH_HEADER だけを書いて FIN で閉じる
        FetchPlan::EmptyRange => (Vec::new(), None),
        FetchPlan::AllUnknown { .. } | FetchPlan::Serve { .. } => {
            let entries = plan.entries();
            let entry_count = entries.len();
            (entries, Some(entry_count))
        }
    };
    let result = async {
        let mut writer = client.open_fill_fetch_response(request.request_id).await?;
        write_fetch_response_entries(&mut writer, &entries).await?;
        writer.finish().await
    }
    .await
    .map_err(Error::from);
    log_media_fill_fetch_result(result, request, track_name, entry_count);
}

/// 映像 / 音声の fill fetch stream 応答結果をログに残す
///
/// 送信失敗で publisher を停止しない。peer による fill fetch stream の cancel /
/// Terminated / 回収済みの subscription は通常の失敗条件である (§3.4.1)。
pub(super) fn log_media_fill_fetch_result(
    result: Result<()>,
    request: FillFetchRequest,
    track_name: &[u8],
    entry_count: Option<usize>,
) {
    match result {
        Ok(()) => match entry_count {
            Some(entries) => {
                tracing::info!(
                    "Served media fill fetch (request_id={}, track={}, entries={}, start={:?}, end={:?})",
                    request.request_id,
                    String::from_utf8_lossy(track_name),
                    entries,
                    request.start,
                    request.end,
                );
            }
            None => {
                tracing::info!(
                    "Served media fill fetch with an empty range (request_id={}, track={}, start={:?}, end={:?})",
                    request.request_id,
                    String::from_utf8_lossy(track_name),
                    request.start,
                    request.end,
                );
            }
        },
        Err(e) => {
            tracing::warn!(
                "Failed to serve media fill fetch (request_id={}, track={}): {e}",
                request.request_id,
                String::from_utf8_lossy(track_name),
            );
        }
    }
}

/// FETCH_OK を返し、entry を 1 本の応答 stream に書いて FIN する
///
/// entry の並びは [`FetchPlan::entries`] が決める。End of Range は位置に意味を持つ
/// ため、並びの決定と書き出しを分けてある (並びは単体テストで固定する)。
///
/// `end_location` は応答範囲の終端 (ログ用)、`largest_in_range` は要求範囲内にある
/// Largest Object である。FETCH_OK の応答範囲は Session が要求と LARGEST_OBJECT から導出する
/// ため、範囲内の Largest Object だけを LARGEST_OBJECT として渡す
/// (draft-ietf-moq-transport-23 §3.2 (Fetch))。
pub(super) async fn serve_fetch_entries(
    client: &mut MoqtClient,
    request_id: u64,
    track_name: &[u8],
    end_location: Location,
    largest_in_range: Option<Location>,
    entries: &[FetchResponseEntry<'_>],
) -> Result<()> {
    client
        .send_fetch_ok(
            request_id,
            fetch_ok_parameters(largest_in_range),
            TrackProperties::new(),
        )
        .await?;
    let mut writer = client.open_fetch_response(request_id).await?;
    write_fetch_response_entries(&mut writer, entries).await?;
    writer.finish().await?;
    tracing::info!(
        "Served media FETCH (request_id={request_id}, track={}, entries={}, end={end_location:?})",
        String::from_utf8_lossy(track_name),
        entries.len(),
    );
    Ok(())
}

/// [`FetchResponseWriter`] に Object と End of Range の entry を順に書く
///
/// FETCH 応答と fill fetch stream で、保持 Object の properties の有無と End of Range の
/// 書き方を同じにするために共通化する (draft-ietf-moq-transport-23 §3.4.1 / §11.4.2)。
/// entry の並びは [`FetchPlan::entries`] が決める。
pub(super) async fn write_fetch_response_entries(
    writer: &mut FetchResponseWriter,
    entries: &[FetchResponseEntry<'_>],
) -> std::result::Result<(), TransportError> {
    for entry in entries {
        match entry {
            FetchResponseEntry::NonExistent(location) => {
                writer.write_end_of_non_existent_range(*location).await?;
            }
            FetchResponseEntry::Unknown(location) => {
                writer.write_end_of_unknown_range(*location).await?;
            }
            FetchResponseEntry::Object(object) => {
                // Publisher Priority は元の配送と同じ固定値にする。FETCH 応答では同じ Subgroup の
                // Priority を変えられない (draft-ietf-moq-transport-23 §12.1 (Malformed Tracks))。
                // 元の配送が datagram でも、応答は 1 本の stream に載せるため Subgroup ID 0 の
                // Object として書く
                // LOC packaging の Object は Properties Length を含むブロックを運び、
                // LOCMAF packaging の Object は Properties フィールド自体を運ばない。
                // 保持した Object の値に合わせて FETCH 応答でも同じ形にする
                let input = FetchObjectInput {
                    group_id: object.location.group_id,
                    subgroup_id: 0,
                    object_id: object.location.object_id,
                    publisher_priority: DEFAULT_PUBLISHER_PRIORITY,
                    has_properties: object.has_properties,
                    is_datagram_origin: false,
                    payload_length: object.payload.len() as u64,
                };
                let properties_data = object
                    .has_properties
                    .then_some(object.properties_data.as_slice());
                writer
                    .write_object(&input, &object.payload, properties_data)
                    .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FillFetchRequest の has_range_filters が plan の marker 条件に伝わること
    #[test]
    fn fill_fetch_request_propagates_range_filters_to_plan() {
        let namespace = TrackNamespace::new(vec![b"live".to_vec()])
            .expect("テスト用の namespace が正当であること");
        let mut cache = MediaCache::new(60_000);
        cache.insert_without_properties(
            &namespace,
            b"cam",
            Location {
                group_id: 0,
                object_id: 5,
            },
            b"video",
        );

        let request_with_filters = FillFetchRequest {
            request_id: 1,
            subscription_request_id: 1,
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end: Location {
                group_id: 0,
                object_id: 5,
            },
            has_range_filters: true,
        };
        let plan =
            plan_media_fill_fetch(&mut cache, &namespace, b"cam", None, &request_with_filters);
        match plan {
            FetchPlan::Serve {
                leading_non_existent,
                ..
            } => assert_eq!(
                leading_non_existent,
                Some(Location {
                    group_id: 0,
                    object_id: 4,
                }),
                "Range Filters ありでは先頭の非存在区間を明示すること"
            ),
            other => panic!("Serve が期待される: {other:?}"),
        }

        let request_without_filters = FillFetchRequest {
            has_range_filters: false,
            ..request_with_filters
        };
        let plan = plan_media_fill_fetch(
            &mut cache,
            &namespace,
            b"cam",
            None,
            &request_without_filters,
        );
        match plan {
            FetchPlan::Serve {
                leading_non_existent,
                ..
            } => assert_eq!(
                leading_non_existent, None,
                "Range Filters なしでは未マーク gap として扱うこと"
            ),
            other => panic!("Serve が期待される: {other:?}"),
        }
    }
}
