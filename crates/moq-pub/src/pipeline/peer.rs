//! 受信 SUBSCRIBE / SUBSCRIBE_TRACKS の購読状態と peer 要求への応答

use super::*;

/// この example が配信している track の種別
///
/// 受信した SUBSCRIBE / FETCH の Full Track Name を [`published_track`] で照合した結果である。
/// 受理した受信 SUBSCRIBE の情報
///
/// draft-ietf-moq-transport-23 §3.1: 受信 SUBSCRIBE の購読は、自側が送った PUBLISH 購読と
/// 並行して Object を送る (追加の subgroup stream / datagram / PUBLISH_DONE)。Track Alias
/// は購読ごとに採番する (§3.1 の "A publisher MAY assign the same or different Track
/// Aliases to these subscriptions.")。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AcceptedPeerSubscribe {
    /// 受信 SUBSCRIBE の Request ID
    pub(super) request_id: u64,
    /// 配信する track
    pub(super) track: PublishedTrack,
    /// 動的 Track の Track Name (`track` が `Dynamic` のときだけ)
    pub(super) dynamic_track_name: Option<Vec<u8>>,
    /// SUBSCRIBE_OK に載せた Track Alias (購読ごとに一意)
    pub(super) alias: u64,
}

/// 受信 SUBSCRIBE と SUBSCRIBE_TRACKS 由来の派生 PUBLISH で確立した購読の送出状態
///
/// `writer` は subgroup 送出の購読 (映像 / 音声 subgroup / catalog) が持つ。音声 datagram
/// は Object ごとに `DatagramWriter` を作るため保持しない。`ended` は購読が終端した
/// (peer の STOP_SENDING / RESET_STREAM、Session の回収) ことを表し、送出を止める。
/// `request_id` は受信 SUBSCRIBE では peer の Request ID、派生 PUBLISH では自側が
/// 送った PUBLISH の Request ID である。RequestErrorReceived はこの ID で照合する。
pub(super) struct PeerSubscription {
    pub(super) request_id: u64,
    pub(super) track: PublishedTrack,
    /// 動的 Track の Track Name (`track` が `Dynamic` のときだけ)
    pub(super) dynamic_track_name: Option<Vec<u8>>,
    pub(super) alias: u64,
    pub(super) writer: Option<SubgroupWriter>,
    /// 動的 Track の Group 単位 writer が開いている Group ID
    pub(super) dynamic_writer_group: Option<u64>,
    pub(super) audio_config_sent: bool,
    pub(super) ended: bool,
}

/// 受理した SUBSCRIBE_TRACKS の状態
#[derive(Default)]
pub(super) struct SubscribeTracksState {
    /// 受理した要求の記録
    pub(super) requests: Vec<SubscribeTracksRequest>,
    /// PUBLISH_OK を待っている派生 PUBLISH
    ///
    /// PUBLISH_OK を受けるまで `peer_subscriptions` へ移さない。これにより
    /// Pending の派生 PUBLISH へ Object を送らない。
    pub(super) pending_publishes: Vec<PeerSubscription>,
}

/// 受理した SUBSCRIBE_TRACKS 要求の記録
pub(super) struct SubscribeTracksRequest {
    /// SUBSCRIBE_TRACKS の Request ID
    pub(super) request_id: u64,
    /// 要求された namespace prefix
    pub(super) prefix: TrackNamespace,
    /// 要求のパラメータ
    pub(super) parameters: MessageParameters,
    /// この要求で PUBLISH を送信済みの track 名
    pub(super) sent_published: HashSet<Vec<u8>>,
    /// この要求で PUBLISH_SKIPPED を送信済みの track 名
    pub(super) sent_skipped: HashSet<Vec<u8>>,
}

/// この example が配信している track の種別
///
/// 受信した SUBSCRIBE / FETCH の Full Track Name を [`published_track`] で照合した結果である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublishedTrack {
    /// 映像 track (`--track-name`)
    Video,
    /// 音声 track ([`AUDIO_TRACK_NAME`])
    Audio,
    /// SAP Type timeline track ([`SAP_TIMELINE_TRACK_NAME`])
    SapTimeline,
    /// MSF カタログ track ([`MSF_CATALOG_TRACK_NAME`])
    Catalog,
    /// 接続中に追加された動的 Track
    Dynamic,
}

/// 動的 Track の状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DynamicTrackState {
    /// PUBLISH_OK 待ち
    Pending,
    /// PUBLISH_OK を受けて配信中
    Established,
}

/// 接続中に追加された Track の registry entry
pub(super) struct DynamicTrack {
    /// Track Name
    pub(super) track_name: Vec<u8>,
    /// PUBLISH の Request ID
    pub(super) request_id: u64,
    /// Track Alias
    pub(super) alias: u64,
    /// PUBLISH の状態
    pub(super) state: DynamicTrackState,
    /// catalog に載せる Track 定義
    pub(super) msf_track: MsfTrack,
    /// Object の配送方式
    pub(super) delivery: TrackDelivery,
    /// PUBLISH に載せた Track Properties
    ///
    /// SUBSCRIBE_TRACKS から派生 PUBLISH を送るときにも同じ Track Properties を使う。
    pub(super) publish_properties: TrackProperties,
    /// 同じ Track Name の再追加を区別する世代 ID
    pub(super) generation: u64,
    /// Object 転送タスクのハンドル
    pub(super) task: tokio::task::JoinHandle<()>,
}

/// 受信した Full Track Name がこの example の配信している track かを判定する
///
/// draft-ietf-moq-transport-23 §2.4.1 (Track Naming): Track は Track Namespace と Track Name から
/// なる Full Track Name で識別され、各フィールドはバイト単位で比較する。namespace が
/// `config.namespace` と完全一致しない要求は、track 名が同じでも別の track であるため `None` を
/// 返す。配信していない映像 / 音声 / SAP Type timeline も `None` になる。catalog は
/// 映像・音声の有無に関係なく常に PUBLISH するため、namespace が一致すれば
/// `Some(Catalog)` を返す。
///
/// `--track-name` は catalog / audio (音声を配信する場合) と重ならないことを CLI が保証するため、
/// 判定の順序で結果は変わらない。この節番号はドラフト由来であり将来変更される可能性がある。
pub(super) fn published_track(
    config: &Config,
    namespace: &TrackNamespace,
    name: &[u8],
) -> Option<PublishedTrack> {
    published_track_with_dynamic(config, namespace, name, &[])
}

/// 動的 Track も含めて受信した Full Track Name の種別を判定する
pub(super) fn published_track_with_dynamic(
    config: &Config,
    namespace: &TrackNamespace,
    name: &[u8],
    dynamic_tracks: &[DynamicTrack],
) -> Option<PublishedTrack> {
    if *namespace != config.namespace {
        return None;
    }
    if config.video_enabled && name == config.track_name.as_bytes() {
        Some(PublishedTrack::Video)
    } else if config.audio_enabled && name == AUDIO_TRACK_NAME.as_bytes() {
        Some(PublishedTrack::Audio)
    } else if config.sap_timeline && name == SAP_TIMELINE_TRACK_NAME.as_bytes() {
        Some(PublishedTrack::SapTimeline)
    } else if name == MSF_CATALOG_TRACK_NAME {
        Some(PublishedTrack::Catalog)
    } else if dynamic_tracks.iter().any(|track| {
        track.track_name.as_slice() == name && track.state == DynamicTrackState::Established
    }) {
        Some(PublishedTrack::Dynamic)
    } else {
        None
    }
}

/// MOQT relay が転送してきた要求 (SUBSCRIBE / FETCH) に応答する
///
/// relay は subscriber の SUBSCRIBE / FETCH を publisher 側 session の新しい
/// request stream として転送する (draft-ietf-moq-transport-23 §6.3 (Session initialization))。
/// 本 publisher は video / audio / SAP Type timeline / catalog の SUBSCRIBE に SUBSCRIBE_OK を返し
/// (以後の Object は継続して送信中の subgroup stream で届く)、catalog とメディア (映像 /
/// 音声) の FETCH には要求された range を判定したうえで FETCH_OK と FETCH 応答ストリームを返す。
/// 未知の track と未対応の要求種別は REQUEST_ERROR で拒否する
/// (draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR))。
/// SUBSCRIBE_TRACKS は core が受理した要求だけが `SubscribeTracksReceived` として
/// アプリへ届くため、この関数では応答せず、イベント側で処理する。
///
/// `gop_tracker` と `started_video_group_id` は、SUBSCRIBE に載った `NEW_GROUP_REQUEST`
/// (draft-ietf-moq-transport-23 §9.19.19) を映像のキーフレーム要求へ配線するために使う。
/// `media_cache` は publish 済みメディアの保持であり、メディアの FETCH に配る Object と
/// End of Unknown Range を決めるために使う。
#[expect(
    clippy::too_many_arguments,
    reason = "main ループが持つ peer 受付の状態をまとめて渡すため"
)]
pub(super) async fn serve_peer_request(
    client: &mut MoqtClient,
    request: IncomingRequest,
    config: &Config,
    catalog: &CatalogState,
    gop_tracker: &mut GopTracker,
    started_video_group_id: Option<u64>,
    media_cache: &mut MediaCache,
    track_aliases: &mut TrackAliasAllocator,
    dynamic_tracks: &[DynamicTrack],
) -> Result<Option<AcceptedPeerSubscribe>> {
    let request_id = request.request_id;
    match request.message {
        ControlMessage::Subscribe(subscribe) => {
            let track_name: &[u8] = &subscribe.track_name;
            // Track Name だけでなく Track Namespace も照合する。別 namespace の SUBSCRIBE を
            // 受理すると、別の track の購読として自分のコンテンツを配ってしまう
            let published = published_track_with_dynamic(
                config,
                &subscribe.track_namespace,
                track_name,
                dynamic_tracks,
            );
            match published {
                Some(track) => {
                    // 受信 SUBSCRIBE ごとに一意な Track Alias を採番する
                    // (draft-ietf-moq-transport-23 §3.1: "A publisher MAY assign the same or
                    // different Track Aliases to these subscriptions.")。購読ごとの stream は
                    // `SubgroupTracker::open` が同一 (track_alias, group_id, subgroup_id) の
                    // 並行 stream を PROTOCOL_VIOLATION で拒否するため (§11.3 の SHOULD NOT)、
                    // alias を分けて header field values を分ける
                    let peer_alias = track_aliases.allocate();
                    // 購読者は DYNAMIC_GROUPS を知らずに SUBSCRIBE へ NEW_GROUP_REQUEST を
                    // 載せられる (§9.19.19)。Group の途中で参加した購読者が新しい Group を
                    // 要求する経路であり、映像トラックのときだけ受け付ける。MP4 パススルーは
                    // キーフレームを要求できないため受け付けない
                    let new_group_request = accepted_new_group_request(
                        track == PublishedTrack::Video && !video_passthrough(config),
                        &subscribe.parameters,
                        started_video_group_id,
                    );
                    // 映像トラックの SUBSCRIBE_OK にも PUBLISH と同じ DYNAMIC_GROUPS を載せる。
                    // 購読者はこの値で publisher が動的 Group に対応しているかを知り
                    // (draft-ietf-moq-transport-23 §3.5.1)、REQUEST_UPDATE で
                    // NEW_GROUP_REQUEST を送れるようになる (§9.19.19 の MUST NOT)
                    let subscribe_properties = subscribe_ok_properties(
                        track,
                        video_passthrough(config),
                        config.cache_duration_ms,
                    );
                    client
                        .send_subscribe_ok(
                            request_id,
                            peer_alias,
                            MessageParameters::new(),
                            subscribe_properties,
                        )
                        .await?;
                    tracing::info!(
                        "Accepted SUBSCRIBE (request_id={request_id}, track={}, alias={peer_alias})",
                        String::from_utf8_lossy(track_name),
                    );
                    // 購読が成立している要求だけを受け付ける
                    if let Some(next_group_id) = new_group_request {
                        gop_tracker.request_new_group();
                        tracing::info!(
                            "Received NEW_GROUP_REQUEST in SUBSCRIBE: next_group_id={next_group_id}"
                        );
                    }
                    let dynamic_track_name =
                        (track == PublishedTrack::Dynamic).then(|| track_name.to_vec());
                    return Ok(Some(AcceptedPeerSubscribe {
                        request_id,
                        track,
                        dynamic_track_name,
                        alias: peer_alias,
                    }));
                }
                None => {
                    tracing::warn!(
                        "Rejecting SUBSCRIBE for unknown track: namespace={}, track={}",
                        serialize_namespace(&subscribe.track_namespace),
                        String::from_utf8_lossy(track_name),
                    );
                    client
                        .send_request_error(request_id, REQUEST_DOES_NOT_EXIST, "unknown track")
                        .await?;
                }
            }
        }
        ControlMessage::Fetch(fetch) => {
            // Track Name だけでなく Track Namespace も照合する。別 namespace の FETCH に自分の
            // namespace のコンテンツを返さない (draft-ietf-moq-transport-23 §2.4.1)
            let Some(published) = published_track_with_dynamic(
                config,
                &fetch.track_namespace,
                &fetch.track_name,
                dynamic_tracks,
            ) else {
                tracing::warn!(
                    "Rejecting FETCH for unknown track: namespace={}, track={}",
                    serialize_namespace(&fetch.track_namespace),
                    String::from_utf8_lossy(&fetch.track_name),
                );
                client
                    .send_request_error(request_id, REQUEST_DOES_NOT_EXIST, "unknown track")
                    .await?;
                return Ok(None);
            };
            if published == PublishedTrack::Dynamic {
                tracing::warn!(
                    "Rejecting FETCH for a dynamic track: namespace={}, track={}",
                    serialize_namespace(&fetch.track_namespace),
                    String::from_utf8_lossy(&fetch.track_name),
                );
                client
                    .send_request_error(
                        request_id,
                        REQUEST_NOT_SUPPORTED,
                        "fetch for a dynamic track is not supported",
                    )
                    .await?;
                return Ok(None);
            }
            if published == PublishedTrack::Catalog {
                // カタログは Object を選別する経路を持たないため、Range Filter 付きの
                // FETCH は FETCH_OK を送る前に拒否する
                if fetch.parameters.has_range_filters() {
                    tracing::warn!(
                        "Rejecting catalog FETCH with a range filter (request_id={request_id}, track={}): filters are not supported",
                        String::from_utf8_lossy(&fetch.track_name),
                    );
                    client
                        .send_request_error(
                            request_id,
                            REQUEST_NOT_SUPPORTED,
                            "range filters are not supported",
                        )
                        .await?;
                    return Ok(None);
                }
                // 要求された Location Filter から range を解決し、範囲外の Object を
                // 送らないようにする (draft-ietf-moq-transport-23 §3.2 (Fetch) /
                // §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER Parameter))。
                // wire 経路では decode 層が不正な符号化を弾くため、ここでの失敗は
                // アプリが手組みしたメッセージだけが到達する
                let filter = fetch.parameters.location_filter_typed().map_err(|e| {
                    Error::Other(format!("invalid catalog fetch location filter: {e}"))
                });
                let filter = match filter {
                    Ok(filter) => filter,
                    Err(e) => {
                        tracing::warn!("Rejecting catalog FETCH with invalid filter: {e}");
                        client
                            .send_request_error(
                                request_id,
                                REQUEST_INVALID_FILTER,
                                "invalid location filter",
                            )
                            .await?;
                        return Ok(None);
                    }
                };
                // カタログが未確定 (cmaf の確定前) または未公開の場合は、Object が無い
                // track への FETCH として INVALID_RANGE を返す
                // (draft-ietf-moq-transport-23 §3.2 (Fetch))
                let (Some(catalog_location), Some(catalog_json)) =
                    (catalog.publication.location, catalog.json())
                else {
                    tracing::warn!(
                        "Rejecting catalog FETCH before the catalog is published (request_id={request_id})"
                    );
                    client
                        .send_request_error(
                            request_id,
                            REQUEST_INVALID_RANGE,
                            "no objects have been published for the track",
                        )
                        .await?;
                    return Ok(None);
                };
                match crate::catalog::catalog_fetch_response(
                    filter.as_ref(),
                    Some(catalog_location),
                ) {
                    crate::catalog::CatalogFetchResponse::Object { end_location } => {
                        // 要求範囲にカタログ自身の Location (この track の Largest Object) が
                        // 含まれるため、LARGEST_OBJECT として渡して応答範囲をそこへ切り詰める
                        // (draft-ietf-moq-transport-23 §3.2 (Fetch))
                        client
                            .send_fetch_ok(
                                request_id,
                                fetch_ok_parameters(Some(end_location)),
                                TrackProperties::new(),
                            )
                            .await?;
                        client
                            .send_fetch_response(
                                request_id,
                                catalog_location.group_id,
                                catalog_location.object_id,
                                catalog_json,
                                None,
                                CATALOG_PUBLISHER_PRIORITY,
                            )
                            .await?;
                        tracing::info!(
                            "Served catalog FETCH (request_id={request_id}, group={})",
                            catalog_location.group_id,
                        );
                    }
                    crate::catalog::CatalogFetchResponse::Empty { end_location } => {
                        // 要求 range に Object が無い場合は FETCH_OK と FETCH_HEADER だけの
                        // 空ストリームを返す (draft-ietf-moq-transport-23 §3.2.1 (Fetch Object
                        // Delivery))。Largest Object は要求範囲外なので LARGEST_OBJECT は載せず、
                        // 応答範囲の終端は要求の End Location になる (§3.2 (Fetch))
                        client
                            .send_fetch_ok(
                                request_id,
                                fetch_ok_parameters(None),
                                TrackProperties::new(),
                            )
                            .await?;
                        client.send_empty_fetch_response(request_id).await?;
                        tracing::info!(
                            "Served empty catalog FETCH (request_id={request_id}, end={:?})",
                            end_location,
                        );
                    }
                    crate::catalog::CatalogFetchResponse::InvalidRange => {
                        tracing::warn!(
                            "Rejecting catalog FETCH with out-of-range filter (request_id={request_id})"
                        );
                        client
                            .send_request_error(request_id, REQUEST_INVALID_RANGE, "invalid range")
                            .await?;
                    }
                }
            } else {
                serve_media_fetch(client, request_id, &fetch, config, media_cache).await?;
            }
        }
        // SUBSCRIBE_TRACKS は core が受理した要求だけが `SubscribeTracksReceived` として
        // アプリへ届く。`ClientEvent::Request` は core が自動拒否した要求にも届くため、
        // ここでは応答せず、イベント側 (`handle_publisher_session_event`) で処理する。
        ControlMessage::SubscribeTracks(_) => {}
        other => {
            tracing::warn!("Rejecting unsupported peer request: {other:?}");
            client
                .send_request_error(request_id, REQUEST_NOT_SUPPORTED, "unsupported request")
                .await?;
        }
    }
    Ok(None)
}
