//! カタログの受信、トラック選択、保護と復号の解決

use super::*;

/// カタログの取得結果
pub(super) struct CatalogResolution {
    /// 適用済みのカタログ状態 (購読で届く更新の適用に引き継ぐ)
    pub(super) state: MsfCatalogReceiver,
    /// catalog から解決したビデオトラック情報
    pub(super) video: Option<VideoTrackInfo>,
    /// catalog から解決したオーディオトラック情報
    pub(super) audio: Option<AudioTrackInfo>,
    /// 解決した映像 track の targetLatency の決定に使う情報
    pub(super) video_latency: Option<SubscribedTrackLatency>,
    /// 解決した音声 track の targetLatency の決定に使う情報
    pub(super) audio_latency: Option<SubscribedTrackLatency>,
    /// 選択した映像 track に対応する SAP Type timeline track
    ///
    /// 映像 track を選択できた場合だけ選ぶ。timeline track の namespace 解決に失敗した
    /// 場合は警告を出して `None` にする (映像 / 音声の購読は止めない)。
    pub(super) sap_timeline: Option<SapTimelineInfo>,
}

/// カタログが届くまで待つ上限
///
/// publisher がまだ catalog を publish していない場合は、購読 (Next Object) で最初の
/// 独立したカタログが届くまで待つ。待ち続けないよう上限を設ける。
pub(super) const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// カタログ購読の SUBSCRIBER_PRIORITY
///
/// draft-ietf-moq-msf-02 Appendix A.1.3: 購読者はカタログ購読に他の同時購読より高い
/// subscriber priority を使うこと (SHOULD)。MOQT §5.1 は値が小さいほど優先度が高いため、
/// media の既定値 128 より小さい 64 を使う。
pub(super) const CATALOG_SUBSCRIBER_PRIORITY: u8 = 64;

/// catalog の Track Properties から MSF_COMPRESSION を解決する
///
/// Track Property が無ければ `None` を返す。Object Property との併用を検出できるよう、
/// 「property が無い」と「値 0 (非圧縮)」を区別する。未サポート値は
/// draft-ietf-moq-msf-02 §12.1 の MUST NOT attempt to process に従いエラーにする。
pub(super) fn catalog_track_compression(
    properties: &TrackProperties,
) -> Result<Option<MsfCompression>> {
    properties
        .msf_compression()
        .map(MsfCompression::try_from)
        .transpose()
        .map_err(Error::from)
}

/// 購読できない LOCMAF の track をカタログの走査で 1 回だけ警告する
///
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): 受信側は、未対応の版の LOCMAF
/// track と `packagingMetadata` に `version` キーを持たない LOCMAF track を購読してはならない
/// (MUST NOT)。CMAF Header は `initRef` の `inline` entry からしか取り出せないため、
/// それ以外を指す track も購読しない。Content Protection を持つ track は購読対象に含める
/// ため、ここでは警告しない (保護の判定は [`resolve_cmaf_protection`] が行う)。
///
/// 選別そのものは [`select_track`] の述語が行う。ここでは、除外された track があることを
/// 運用者が気づけるよう、カタログごとに 1 回だけ英語で警告する。
pub(super) fn warn_unusable_locmaf_tracks(catalog: &MsfCatalog) {
    let mut version_rejected = Vec::new();
    let mut init_ref_rejected = Vec::new();
    for track in &catalog.tracks {
        if !matches!(track.packaging, MsfPackaging::Locmaf) {
            continue;
        }
        let usable_version = match track.locmaf_version() {
            Some(version) if version == LOCMAF_VERSION => true,
            Some(version) => {
                version_rejected.push(format!("{} (version={version})", track.name));
                false
            }
            None => {
                version_rejected.push(format!("{} (no version)", track.name));
                false
            }
        };
        // CMAF Header は `initRef` の `inline` entry からしか取り出せない。選別は
        // [`select_track`] の述語が行うため、ここでは同じ判定を警告のために繰り返す
        if usable_version && !locmaf_init_ref_is_inline(catalog, track) {
            init_ref_rejected.push(track.name.clone());
        }
    }
    if !version_rejected.is_empty() {
        tracing::warn!(
            "Not subscribing to LOCMAF tracks with an unsupported or missing packaging version: tracks={version_rejected:?}"
        );
    }
    if !init_ref_rejected.is_empty() {
        tracing::warn!(
            "Not subscribing to LOCMAF tracks whose initRef does not point at an inline initDataList entry: tracks={init_ref_rejected:?}"
        );
    }
}

/// catalog の変数置換に使う fragment 文字列を作る
///
/// `ServerUrl.fragment` は `#` を含まないため、`resolve_catalog_variables` の契約に
/// 合わせて `fragment_type:value` の形にする。fragment が無い場合は空文字列を返す。
pub(super) fn catalog_fragment(url: &ServerUrl) -> String {
    match &url.fragment {
        Some(fragment) => format!("{}:{}", fragment.fragment_type, fragment.value),
        None => String::new(),
    }
}

/// カタログを取得する
///
/// 次の 2 経路で届く Object を到着順に適用する
/// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §3.5 (Joining an Ongoing Track))。
///
/// 1. fill fetch stream (`fill_request_id` は起因 SUBSCRIBE の Request ID。FETCH_HEADER に
///    載る値と一致することを確認してから読む)。購読より前に publish された独立カタログが届く
/// 2. 購読 (Next Object) で届くカタログの Subgroup stream。以後の独立カタログと delta が届く
///
/// fill fetch stream が届かない場合 (publisher が Largest Object をまだ広告していない、
/// または fill に対応していない) も、購読で最初の独立したカタログが届くまで待つ。
/// fill の読み取りに失敗しても購読は生かしたままにして、届いた Object だけで解決を試みる。
///
/// 期限はカタログ取得の開始からの絶対時刻で、全 stream の読みに共有される。期限を超えて
/// 分割配信される fill は受信済みの Object ごと破棄する。また fill 非対応の publisher では、購読での再 publish が
/// `CATALOG_TIMEOUT` より後になると期限切れで終了する (MSF は fill を伴う購読を MUST と
/// するため、本 example は fill 非対応の publisher を対象にしない)。
///
/// これにより draft-ietf-moq-msf-02 §5 (Catalog) が求める「最新の完全なカタログと、
/// それに続く delta update」を 1 つの状態 [`MsfCatalogReceiver`] へまとめて適用できる。
///
/// `fragment` は catalog を取得した URI の `#` 以降全体 (`msf:` を含む) であり、
/// 受信した catalog Object の変数置換に使う。fragment が無い場合は空文字列を渡す。
#[expect(
    clippy::too_many_arguments,
    reason = "受信 stream・購読の識別・catalog namespace・圧縮方式・復号鍵・fragment を 1 回の catalog 取得で渡すため"
)]
pub(super) async fn receive_catalog(
    recv_acceptor: &mut transport::StreamAcceptor,
    data_plane: &DataPlaneHandle,
    fill_request_id: u64,
    catalog_alias: u64,
    catalog_namespace: TrackNamespace,
    compression: Option<MsfCompression>,
    clear_keys: &[ClearKey],
    fragment: &str,
) -> Result<CatalogResolution> {
    let deadline = tokio::time::Instant::now() + CATALOG_TIMEOUT;
    // 継承の解決と比較は MOQT の Track Namespace のバイト値で行うため、catalog track の
    // namespace をそのまま状態へ渡す (draft-ietf-moq-msf-02 §5.2.2 / §11.2)
    let mut state = MsfCatalogReceiver::new(catalog_namespace.clone());
    while state.catalog().is_none() {
        let accepted =
            match tokio::time::timeout_at(deadline, recv_acceptor.accept_recv_stream()).await {
                Ok(accepted) => accepted?,
                // 期限までにカタログが決まらなかった
                Err(_) => break,
            };
        let Some(mut stream) = accepted else {
            return Err(Error::Other(
                "no more data streams while waiting for the catalog".to_string(),
            ));
        };
        let stream_id = DataStreamId(stream.stream_id());
        let mut buf = Vec::new();
        // 種別の読みにも期限を掛ける。stall した stream で待ち続けない
        let (stream_type_id, stream_type) = match tokio::time::timeout_at(
            deadline,
            stream_reader::peek_stream_type(&mut stream, &mut buf),
        )
        .await
        {
            Ok(Ok(StreamRead::Value(value))) => value,
            Ok(Ok(StreamRead::Closed(end))) => {
                // 種別を持たない stream は無視して次の stream を待つ
                tracing::debug!("Catalog wait: stream closed before type: {end:?}");
                continue;
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                tracing::warn!(
                    "Catalog wait: stream type did not arrive within {}ms",
                    CATALOG_TIMEOUT.as_millis()
                );
                break;
            }
        };
        data_plane.recv_data_stream_type(stream_id, stream_type_id)?;
        match stream_type {
            StreamType::Padding => {
                // 仕様: draft-ietf-moq-transport-23 §11.5.1 (Padding Streams)
                let _ = drain_registered_stream_to_end(&mut stream, data_plane, stream_id).await;
            }
            StreamType::Fetch => {
                // fill fetch stream は FETCH_HEADER に起因 SUBSCRIBE の Request ID を載せる
                // (draft-ietf-moq-transport-23 §3.4)。購読で届くカタログと同じ状態へ適用する
                // 読みにも期限を適用する。fill fetch stream が stall すると期限が効かず、
                // 購読で届くカタログを待つ経路へ戻れなくなる
                match tokio::time::timeout_at(
                    deadline,
                    read_catalog_fetch_stream(
                        &mut stream,
                        data_plane,
                        stream_id,
                        &buf,
                        fill_request_id,
                        compression,
                        fragment,
                    ),
                )
                .await
                {
                    Ok(Ok(objects)) => {
                        for object in objects {
                            apply_catalog_object(&mut state, object)?;
                        }
                    }
                    // fill の失敗 (REQUEST_ERROR / RESET / 不一致) は購読の失敗ではない。
                    // 購読で届くカタログを待つ。読み切れなかった stream を Session の会計から
                    // 外すため `send_data_stream_stop_sending` を呼ぶ (呼ばないと受信 FETCH stream が
                    // 残り、FETCH stream の data stream timeout でセッションが落ちる)
                    Ok(Err(e)) => {
                        tracing::warn!("Catalog fill fetch failed: {e}");
                        let _ = data_plane.send_data_stream_stop_sending(stream_id);
                    }
                    Err(_) => {
                        tracing::warn!(
                            "Catalog fill fetch did not finish within {}ms",
                            CATALOG_TIMEOUT.as_millis()
                        );
                        let _ = data_plane.send_data_stream_stop_sending(stream_id);
                    }
                }
            }
            StreamType::Subgroup => {
                // 読みにも期限を掛ける。stall した stream で待ち続けない
                match tokio::time::timeout_at(
                    deadline,
                    read_catalog_subgroup_stream(
                        &mut stream,
                        data_plane,
                        stream_id,
                        &buf,
                        catalog_alias,
                        compression,
                        fragment,
                    ),
                )
                .await
                {
                    Ok(Ok(objects)) => {
                        for object in objects {
                            apply_catalog_object(&mut state, object)?;
                        }
                    }
                    // 読み切れなかった stream を Session の会計から外す。起動時の取得は最初の
                    // `tick` より前に走るため data stream timeout の会計には入っていないが、
                    // 受信 stream と購読の後始末のために fill fetch の失敗経路と同じ扱いにする
                    Ok(Err(e)) => {
                        tracing::warn!("Failed to read catalog stream: {e}");
                        let _ = data_plane.send_data_stream_stop_sending(stream_id);
                    }
                    Err(_) => {
                        tracing::warn!(
                            "Catalog stream did not finish within {}ms",
                            CATALOG_TIMEOUT.as_millis()
                        );
                        let _ = data_plane.send_data_stream_stop_sending(stream_id);
                    }
                }
            }
        }
        // 読み終わった stream の STOP_SENDING 指示の登録を破棄する
        data_plane.clear_data_stream_stop_sending(stream_id);
    }

    let Some(catalog) = state.catalog() else {
        return Err(Error::Other(format!(
            "catalog did not arrive within {}ms",
            CATALOG_TIMEOUT.as_millis()
        )));
    };
    // targetLatency は再生側の時間軸が総遅延の目標に使う。どの track を購読するかは
    // 呼び出し側が決めるため、ここでは選択した track の情報だけを返し、値の決定は呼び出し側で行う
    warn_unusable_locmaf_tracks(catalog);
    // 候補ごとに初期化と保護の判定を行い、使えない track は飛ばして次を試す。Shaka Player は
    // 1 本の track の失敗で他の track の再生を止めないため、同じ振る舞いに揃える。
    let (video, video_latency) = select_video_info(catalog, &catalog_namespace, clear_keys);
    // 音声トラックは本 example がデコードできる codec (opus / mp4a.* (AAC)) から選ぶ。
    // codec の文字列は draft-ietf-moq-msf-02 §5.2.19 (Codec) が定める RFC 6381 の表記である。
    // デコードできない codec を購読すると、録画中でも再生時にデコーダを生成できずに失敗する。
    let (audio, audio_latency) = select_audio_info(catalog, &catalog_namespace, clear_keys);
    // SAP Type timeline は選択した映像 track に対応するものだけを選ぶ。映像 track が
    // 選ばれていない場合は購読しない。
    let sap_timeline = select_sap_timeline_for_video(catalog, video.as_ref(), &catalog_namespace);
    if video.is_none() && audio.is_none() {
        return Err(Error::Other(
            "no usable tracks found in catalog (no supported codec)".to_string(),
        ));
    }
    Ok(CatalogResolution {
        state,
        video,
        audio,
        video_latency,
        audio_latency,
        sap_timeline,
    })
}

/// track の authInfo から通常の per-track 購読経路で提示する認可トークンを解決する
///
/// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) は `authInfo` の存在が認可必須で
/// あることを示し、§11.5.1 (Discovering Authorization Requirements) は track ごとに
/// 認可要件を判断することを定める。§5.2.43 (Token Delivery via URI) は URI fragment の
/// 変数置換でトークンを配送する。§11.5.3 (Presenting Authorization) は track に紐づく
/// トークンを SUBSCRIBE / FETCH / REQUEST_UPDATE へ MUST で付与することを定める。
/// draft-ietf-moq-c4m-02 §8.2.1 (CAT Token Type) が CAT トークンの型を定める。これらの
/// 仕様は draft 由来であり将来の改版で変わる可能性がある。
///
/// `authInfo` が無い track は認可不要として空のトークン集合を返す。`authInfo` がある
/// track は `cat` scheme の値を URI の `cat` と同じ規則でデコードしてトークンにする。
/// 利用可能なトークンが 1 つも無い場合は [`TrackAuthTokens::Unavailable`] を返す。
fn resolve_track_auth_tokens(track: &MsfTrack) -> TrackAuthTokens {
    let Some(auth_info) = track.auth_info.as_ref() else {
        // authInfo が無い track は認可不要である。空のトークン集合を明示して購読することで、
        // URL 由来の cat_tokens をこの track の要求へ自動付与させない
        return TrackAuthTokens::Explicit(Vec::new());
    };
    let mut tokens = Vec::new();
    for info in auth_info {
        if let Some(token) = info.cat_token_value() {
            tokens.push(AuthorizationToken::cat_use_value(&token));
        }
    }
    if tokens.is_empty() {
        return TrackAuthTokens::Unavailable;
    }
    TrackAuthTokens::Explicit(tokens)
}

/// 選択した映像 track に対応する SAP Type timeline track をカタログから選ぶ
///
/// draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline): timeline track は `packaging` が
/// `eventtimeline`、`eventType` が `CMSF_SAP_TYPE_EVENT_TYPE`、`depends` に対象の media
/// track 名をちょうど 1 要素持つ。選択規則は
/// [`select_sap_type_timeline_track`] が担い、ここでは namespace の解決と、解決できない
/// track を警告付きで除外する処理を行う。timeline を購読できなくても映像 / 音声の再生は
/// 止めない。
pub(super) fn select_sap_timeline_info(
    catalog: &MsfCatalog,
    media_track_name: &str,
    inherited_namespace: &TrackNamespace,
) -> Option<SapTimelineInfo> {
    let track = select_sap_type_timeline_track(catalog, media_track_name)?;
    let auth_tokens = resolve_track_auth_tokens(track);
    let namespace = match resolve_track_namespace(track, inherited_namespace) {
        Ok(namespace) => namespace,
        Err(e) => {
            tracing::warn!(
                "Not subscribing to the SAP type timeline track {:?}: failed to resolve its track namespace: {e}",
                track.name
            );
            return None;
        }
    };
    Some(SapTimelineInfo {
        namespace,
        track_name: track.name.clone(),
        auth_tokens,
    })
}

/// 選択した映像 track に対応する SAP Type timeline track を選ぶ
///
/// 映像 track が選択されていない場合は timeline を購読しない。呼び出し側は、選択した
/// 映像 track が確定したあとにこの関数を呼ぶ。
pub(super) fn select_sap_timeline_for_video(
    catalog: &MsfCatalog,
    video: Option<&VideoTrackInfo>,
    inherited_namespace: &TrackNamespace,
) -> Option<SapTimelineInfo> {
    let video = video?;
    select_sap_timeline_info(catalog, &video.track_name, inherited_namespace)
}

/// 破棄する fetch stream の会計を解放し、peer に STOP_SENDING を送出する
///
/// 保留の期限・上限の超過では [`DataPlaneHandle`] が Session の会計を解放済みであるため、
/// `recv_data_stream_closed` を送ると「unknown stream id」になる。ただし期限到達と PUBLISH の
/// 受理が競合した場合は受理済みの stream を取り逃す可能性があるため、`send_data_stream_stop_sending`
/// で会計を解放し直す (未登録ならエラーになるだけで副作用はない)。
/// peer へは「この stream は不要」を STOP_SENDING で伝える (draft-ietf-moq-transport-23 §12.5
/// (Stream Reset Error Codes) の CANCELLED)。
pub(super) async fn stop_sending_discarded_fetch_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) {
    let _ = data_plane.send_data_stream_stop_sending(stream_id);
    if let Err(e) = stream.stop_sending(STREAM_CANCELLED).await {
        tracing::warn!(
            "Failed to send STOP_SENDING for a discarded fetch stream: stream_id={}, {e}",
            stream_id.0
        );
    }
}

/// FETCH_HEADER を Session に登録し、受理されるまで待つ
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams): FILL_PARAMETERS
/// 付き PUBLISH を送った publisher は初回 fill の fill fetch stream を開く。PUBLISH と fill の
/// 到着順序は保証されないため、Session が未登録の Request ID を返した場合は
/// [`DataPlaneHandle::wait_fetch_header_registration`] で PUBLISH の受理 (または保留の期限・
/// 上限の超過) を待つ。保留の期限・上限を超えた場合は stream と Session の会計が
/// `DataPlaneHandle` 側で破棄されるため、本関数は `false` を返して読み取りを打ち切らせる。
///
/// 読み切り (`drain_registered_stream_to_end`) は呼び出し側の責務である。登録できなかった
/// stream は Session の会計が既に無いため、drain せずに STOP_SENDING で打ち切る。
pub(super) async fn register_fetch_header(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    fetch_header: &FetchHeader,
) -> Result<bool> {
    match data_plane.recv_fetch_header(stream_id, fetch_header)? {
        FetchHeaderRegistration::Accepted => Ok(true),
        FetchHeaderRegistration::Pending(pending) => {
            match data_plane.wait_fetch_header_registration(pending).await {
                FetchHeaderResolution::Accepted => Ok(true),
                FetchHeaderResolution::Discarded => {
                    tracing::warn!(
                        "Discarded a fetch stream whose request was not registered before the \
                         hold expired: stream_id={}, request_id={}",
                        stream_id.0,
                        fetch_header.request_id,
                    );
                    stop_sending_discarded_fetch_stream(stream, data_plane, stream_id).await;
                    Ok(false)
                }
            }
        }
        FetchHeaderRegistration::Rejected => {
            tracing::warn!(
                "Discarded a fetch stream because too many fetch headers are awaiting their \
                 PUBLISH: stream_id={}, request_id={}",
                stream_id.0,
                fetch_header.request_id,
            );
            stop_sending_discarded_fetch_stream(stream, data_plane, stream_id).await;
            Ok(false)
        }
    }
}

/// fill fetch stream (FETCH 系の uni stream) を読み切り、catalog Object を取り出す
///
/// 読み出しの終端検知は `receive_registered_stream_data` に任せる。同関数が
/// `recv_data_stream_closed` で終端を通知しており、Session は受信 fetch stream の終端を
/// `recv_fetch_data_stream_closed` へ dispatch して FETCH 状態に記録する。ここで改めて
/// drain したり fetch の終端を通知したりすると二重通知になり
/// 「unknown stream id」「fetch stream event on terminated fetch」で失敗する。
pub(super) async fn read_catalog_fetch_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    buf: &[u8],
    expected_request_id: u64,
    compression: Option<MsfCompression>,
    fragment: &str,
) -> Result<Vec<MsfCatalogObject>> {
    let mut decoder = FetchStreamDecoder::new();
    decoder.push(buf);
    let fetch_header = loop {
        if let Some(h) = decoder.try_decode_header()? {
            break h;
        }
        match receive_registered_stream_data(stream, data_plane, stream_id).await? {
            Some(data) => decoder.push_bytes(data),
            None => {
                return Err(Error::Other(
                    "stream closed before fetch header".to_string(),
                ));
            }
        }
    };
    // 自側が発行した購読の fill であるため Request ID は既知だが、PUBLISH 起点の fill と
    // 同じ経路を通す (登録の成否を 1 か所に集約する)
    if !register_fetch_header(stream, data_plane, stream_id, &fetch_header).await? {
        return Err(Error::Other(format!(
            "fetch header was discarded before registration: request_id={}",
            fetch_header.request_id,
        )));
    }
    if fetch_header.request_id != expected_request_id {
        let _ = drain_registered_stream_to_end(stream, data_plane, stream_id).await;
        return Err(Error::Other(format!(
            "unexpected fetch request_id: expected={expected_request_id}, got={}",
            fetch_header.request_id,
        )));
    }
    read_catalog_fetch_objects(
        stream,
        data_plane,
        stream_id,
        &mut decoder,
        compression,
        fragment,
    )
    .await
}

/// FETCH_HEADER を登録済みの fetch stream から catalog Object を読み切る
///
/// FETCH_HEADER の decode と `DataPlaneHandle::recv_fetch_header` による登録は呼び出し側の
/// 責務である。登録済みの stream へ同じヘッダを再登録すると
/// `session error` になるため、ヘッダの扱いは [`read_catalog_fetch_stream`] と
/// [`handle_stream_body`] に残し、本関数は entry のループだけを担う。読み出しの終端検知は
/// [`receive_registered_stream_data`] に任せる (同関数が `recv_data_stream_closed` で終端を
/// 通知しており、ここで改めて drain すると二重通知になる)。
pub(super) async fn read_catalog_fetch_objects(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut FetchStreamDecoder,
    compression: Option<MsfCompression>,
    fragment: &str,
) -> Result<Vec<MsfCatalogObject>> {
    let mut objects = Vec::new();
    loop {
        let entry = match decoder.try_decode_entry()? {
            Some(e) => e,
            None => match receive_registered_stream_data_outcome(stream, data_plane, stream_id)
                .await?
            {
                RegisteredStreamData::Data(data) => {
                    decoder.push_bytes(data);
                    continue;
                }
                RegisteredStreamData::End(end) => {
                    report_mid_object_fin_if_needed(data_plane, stream_id, &end, &decoder.finish());
                    break;
                }
                RegisteredStreamData::StoppedBySession => break,
            },
        };
        data_plane.recv_fetch_entry(stream_id, &entry)?;
        let payload = match &entry {
            DecodedFetchEntry::Object(obj) if obj.payload_length > 0 => loop {
                if let Some(p) = decoder.try_read_payload() {
                    break p;
                }
                match receive_registered_stream_data(stream, data_plane, stream_id).await? {
                    Some(data) => decoder.push_bytes(data),
                    None => {
                        return Err(Error::Other(
                            "stream closed before catalog payload".to_string(),
                        ));
                    }
                }
            },
            _ => Bytes::new(),
        };
        // Object 以外 (End of Range / End of Group / End of Track) は catalog の Object では
        // ないため捨てる。marker は直前の Object が Group / Track の終端であることを示すだけで
        // (draft-ietf-moq-transport-23 §11.4.2.2 (Prior Object Fields))、catalog の値そのものを
        // 持たない。
        let DecodedFetchEntry::Object(obj) = &entry else {
            continue;
        };
        let location = Location {
            group_id: obj.group_id,
            object_id: obj.object_id,
        };
        objects.push(MsfCatalogObject::decode_with_object_properties(
            location,
            &payload,
            obj.properties_bytes.as_deref(),
            compression,
            fragment,
        )?);
    }
    Ok(objects)
}

/// catalog の Subgroup stream を読み切り、catalog Object を取り出す
///
/// `catalog_alias` 以外の track alias の stream は catalog のものではないため読み捨てる。
pub(super) async fn read_catalog_subgroup_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    buf: &[u8],
    catalog_alias: u64,
    compression: Option<MsfCompression>,
    fragment: &str,
) -> Result<Vec<MsfCatalogObject>> {
    let mut decoder = SubgroupStreamDecoder::new();
    decoder.push(buf);
    let header = loop {
        match decoder.try_decode_header()? {
            Some(header) => break header,
            None => match receive_registered_stream_data(stream, data_plane, stream_id).await? {
                Some(data) => decoder.push_bytes(data),
                None => {
                    return Err(Error::Other(
                        "stream closed before subgroup header".to_string(),
                    ));
                }
            },
        }
    };
    if header.track_alias != catalog_alias {
        tracing::debug!(
            "Catalog: subgroup stream for another track alias={}",
            header.track_alias,
        );
        let _ = drain_registered_stream_to_end(stream, data_plane, stream_id).await;
        return Ok(Vec::new());
    }
    match data_plane.recv_subgroup_header(stream_id, &header) {
        Ok(TrackDataAcceptance::Accepted) => {}
        Ok(TrackDataAcceptance::UnknownTrackAlias) => {
            return Err(Error::Other(format!(
                "unknown track alias for the catalog: {}",
                header.track_alias
            )));
        }
        Ok(TrackDataAcceptance::FilteredOut | TrackDataAcceptance::Discarded) => {
            let _ = drain_registered_stream_to_end(stream, data_plane, stream_id).await;
            return Ok(Vec::new());
        }
        Err(e) => {
            return Err(Error::Other(format!(
                "failed to register subgroup header: {e}"
            )));
        }
    }
    read_catalog_objects(
        stream,
        data_plane,
        stream_id,
        &mut decoder,
        &header,
        compression,
        fragment,
    )
    .await
}

/// 登録済みの catalog の Subgroup stream から Object を読み切る
///
/// ヘッダの登録 (`DataPlaneHandle::recv_subgroup_header`) は呼び出し側の責務である。
/// 登録に成功した stream へ同じヘッダを再登録すると `session error 0x3: subgroup header
/// already received for stream id` になるため、ヘッダの decode と登録は
/// [`read_catalog_subgroup_stream`] に残し、本関数は Object のループだけを担う。
/// `decoder` は呼び出し側が保持する復号器であり、`header` はその復号結果である
/// (`SubgroupStreamDecoder` は復号済みのヘッダを保持しない)。
pub(super) async fn read_catalog_objects(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut SubgroupStreamDecoder,
    header: &SubgroupHeader,
    compression: Option<MsfCompression>,
    fragment: &str,
) -> Result<Vec<MsfCatalogObject>> {
    let mut objects = Vec::new();
    loop {
        let object = match decoder.try_decode_object()? {
            Some(object) => object,
            None => match receive_registered_stream_data(stream, data_plane, stream_id).await? {
                Some(data) => {
                    decoder.push_bytes(data);
                    continue;
                }
                None => break,
            },
        };
        let accepted = match data_plane.recv_subgroup_object(stream_id, &object) {
            Ok(TrackDataAcceptance::Accepted) => true,
            // header 受理済み stream では `UnknownTrackAlias` は返らない契約だが、
            // 型上あり得るため防御的に読み捨てる
            Ok(
                TrackDataAcceptance::UnknownTrackAlias
                | TrackDataAcceptance::FilteredOut
                | TrackDataAcceptance::Discarded,
            ) => false,
            Err(e) => {
                return Err(Error::Other(format!(
                    "failed to register catalog object: {e}"
                )));
            }
        };
        if object.payload_length == 0 {
            continue;
        }
        // 配送しない Object でも payload は wire 上に存在するため読み出して消費する。
        // 残すと次の `try_decode_object` が ProtocolViolation になる
        let payload = read_catalog_payload(stream, data_plane, stream_id, decoder).await?;
        if !accepted {
            continue;
        }
        let location = Location {
            group_id: header.group_id,
            object_id: object.object_id,
        };
        objects.push(MsfCatalogObject::decode_with_object_properties(
            location,
            &payload,
            object.properties_bytes.as_deref(),
            compression,
            fragment,
        )?);
    }
    Ok(objects)
}

/// Subgroup stream から次の Object の payload を読み出す
pub(super) async fn read_catalog_payload(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut SubgroupStreamDecoder,
) -> Result<Bytes> {
    loop {
        if let Some(payload) = decoder.try_read_payload() {
            return Ok(payload);
        }
        match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await? {
            RegisteredStreamData::Data(data) => decoder.push_bytes(data),
            RegisteredStreamData::End(end) => {
                report_mid_object_fin_if_needed(data_plane, stream_id, &end, &decoder.finish());
                return Err(Error::Other(
                    "stream closed before catalog payload".to_string(),
                ));
            }
            RegisteredStreamData::StoppedBySession => {
                return Err(Error::Other(
                    "stream stopped before catalog payload".to_string(),
                ));
            }
        }
    }
}

/// 受信した catalog Object を状態へ適用し、結果をログに出す
///
/// draft-ietf-moq-msf-02 §5 (Catalog) の配置規則の判定は [`MsfCatalogReceiver::apply`]
/// が行う。適用しなかった Object は理由付きで debug に出す。
pub(super) fn apply_catalog_object(
    state: &mut MsfCatalogReceiver,
    object: MsfCatalogObject,
) -> Result<()> {
    let location = object.location;
    match state.apply(object)? {
        MsfCatalogApplyOutcome::Replaced => {
            if let Some(catalog) = state.catalog() {
                tracing::info!(
                    "Applied MSF catalog (group={}, object={}): tracks=[{}]",
                    location.group_id,
                    location.object_id,
                    track_names(catalog),
                );
            }
        }
        MsfCatalogApplyOutcome::DeltaApplied => {
            if let Some(catalog) = state.catalog() {
                tracing::info!(
                    "Applied MSF catalog delta (group={}, object={}): tracks=[{}]",
                    location.group_id,
                    location.object_id,
                    track_names(catalog),
                );
            }
        }
        MsfCatalogApplyOutcome::Ignored(reason) => {
            tracing::debug!(
                "Ignored MSF catalog object (group={}, object={}): {reason}",
                location.group_id,
                location.object_id,
            );
        }
    }
    Ok(())
}

/// 実際に購読する track の `targetLatency` の決定に使う情報を選ぶ
///
/// 購読しない track は対象から外す (`--no-video` / `--no-audio` の指定を反映する)。
pub(super) fn subscribed_track_latencies(
    video: Option<SubscribedTrackLatency>,
    audio: Option<SubscribedTrackLatency>,
    subscribe_video: bool,
    subscribe_audio: bool,
) -> Vec<SubscribedTrackLatency> {
    [
        if subscribe_video { video } else { None },
        if subscribe_audio { audio } else { None },
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// 映像の購読候補を順に試し、使える最初の track の情報と targetLatency の材料を返す
///
/// 候補の初期化データが壊れている、保護を鍵で復号できないなどの理由で使えない track は
/// 警告を残して次へ進む。Shaka Player は track ごとに失敗を閉じて残りを再生するため、
/// 1 本の失敗で起動全体を失敗させない。
///
/// 保護された cmaf は ClearKey で復号できる場合だけ購読する。復号できない保護 cmaf は
/// 録画も再生もできないため、同じ catalog の次の候補へ進む。保護された locmaf は鍵が
/// 無くても暗号化されたまま録画できるため、従来どおり候補に残す。
pub(super) fn select_video_info(
    catalog: &MsfCatalog,
    inherited_namespace: &TrackNamespace,
    clear_keys: &[ClearKey],
) -> (Option<VideoTrackInfo>, Option<SubscribedTrackLatency>) {
    select_video_info_excluding(catalog, inherited_namespace, clear_keys, &HashSet::new())
}

/// 映像の購読候補を、指定した track 名を除いて順に試す
///
/// Track Property から初期化データを取得する cmaf の購読で使えなかった候補を除いて
/// 次の候補を選ぶときに使う。規則は [`select_video_info`] と同じである。
pub(super) fn select_video_info_excluding(
    catalog: &MsfCatalog,
    inherited_namespace: &TrackNamespace,
    clear_keys: &[ClearKey],
    excluded: &HashSet<String>,
) -> (Option<VideoTrackInfo>, Option<SubscribedTrackLatency>) {
    select_media_info(
        catalog,
        TrackRole::Video,
        decoder::is_supported_video_codec,
        |track| extract_video_info(track, inherited_namespace, catalog, clear_keys),
        |track, info| {
            if info.packaging == MsfPackaging::Cmaf && info.protected && info.decryption.is_none() {
                tracing::warn!(
                    "Skipping the cmaf video track {:?}: its protection cannot be decrypted with the configured ClearKeys",
                    track.name
                );
                return false;
            }
            true
        },
        excluded,
        "video",
    )
}

/// 音声の購読候補を順に試し、使える最初の track の情報と targetLatency の材料を返す
///
/// 失敗した候補を飛ばして次を試す規則は [`select_video_info`] と同じである。保護された
/// cmaf は ClearKey で復号できる場合だけ購読し、保護された locmaf は鍵が無くても録画の
/// ために残す。
pub(super) fn select_audio_info(
    catalog: &MsfCatalog,
    inherited_namespace: &TrackNamespace,
    clear_keys: &[ClearKey],
) -> (Option<AudioTrackInfo>, Option<SubscribedTrackLatency>) {
    select_audio_info_excluding(catalog, inherited_namespace, clear_keys, &HashSet::new())
}

/// 音声の購読候補を、指定した track 名を除いて順に試す
///
/// Track Property から初期化データを取得する cmaf の購読で使えなかった候補を除いて
/// 次の候補を選ぶときに使う。規則は [`select_audio_info`] と同じである。
pub(super) fn select_audio_info_excluding(
    catalog: &MsfCatalog,
    inherited_namespace: &TrackNamespace,
    clear_keys: &[ClearKey],
    excluded: &HashSet<String>,
) -> (Option<AudioTrackInfo>, Option<SubscribedTrackLatency>) {
    select_media_info(
        catalog,
        TrackRole::Audio,
        decoder::is_supported_audio_codec,
        |track| extract_audio_info(track, inherited_namespace, catalog, clear_keys),
        |track, info| {
            // この example のデコーダと録画器は mono / stereo だけを扱う。5.1 などの
            // track は音声なしで映像再生を続けるため、候補から外して次を試す。
            if !matches!(info.channel_config.as_str(), "1" | "2") {
                tracing::warn!(
                    "Skipping the audio track {:?}: unsupported channelConfig {:?}",
                    track.name,
                    info.channel_config
                );
                return false;
            }
            if info.packaging == MsfPackaging::Cmaf && info.protected && info.decryption.is_none() {
                tracing::warn!(
                    "Skipping the cmaf audio track {:?}: its protection cannot be decrypted with the configured ClearKeys",
                    track.name
                );
                return false;
            }
            true
        },
        excluded,
        "audio",
    )
}

/// 購読候補を順に解決し、使える最初の track の情報と targetLatency の材料を返す
///
/// `resolve` は候補の初期化と保護を解決する。`accept` が偽を返した候補は飛ばして次の
/// 候補へ進む。`accept` は飛ばす理由を警告として残す。`Ok(None)` は初期化データが無い
/// ことを表し、呼び出し側は次の候補を試す。
pub(super) fn select_media_info<T>(
    catalog: &MsfCatalog,
    role: TrackRole,
    supported: impl Fn(&str) -> bool,
    mut resolve: impl FnMut(&MsfTrack) -> Result<Option<T>>,
    mut accept: impl FnMut(&MsfTrack, &T) -> bool,
    excluded: &HashSet<String>,
    kind: &str,
) -> (Option<T>, Option<SubscribedTrackLatency>) {
    for track in select_track_candidates(catalog, role, supported) {
        if excluded.contains(&track.name) {
            continue;
        }
        let latency = SubscribedTrackLatency {
            render_group: track.render_group,
            target_latency: track.target_latency,
        };
        match resolve(track) {
            Ok(Some(info)) if accept(track, &info) => return (Some(info), Some(latency)),
            Ok(Some(_)) => {}
            Ok(None) => {
                tracing::debug!(
                    "Skipping the {kind} track {:?}: no usable initialization data",
                    track.name
                );
            }
            Err(e) => {
                tracing::warn!("Skipping the {kind} track {:?}: {e}", track.name);
            }
        }
    }
    (None, None)
}

pub(super) fn extract_video_info(
    track: &MsfTrack,
    inherited_namespace: &TrackNamespace,
    catalog: &MsfCatalog,
    clear_keys: &[ClearKey],
) -> Result<Option<VideoTrackInfo>> {
    let auth_tokens = resolve_track_auth_tokens(track);
    let codec = track
        .codec
        .clone()
        .ok_or_else(|| Error::Other("catalog video track missing codec".to_string()))?;
    let fps = track.framerate.unwrap_or(30.0);
    // cmaf の track-property の initRef は、購読の確立後に SUBSCRIBE_OK の Track Property から
    // CMAF Header を取得する。それ以外は従来どおりカタログの initData から解決する
    // (draft-ietf-moq-cmsf-02 §3.1 (Initialization data))。
    let deferred_init = deferred_cmaf_init(track, catalog, TrackRole::Video)?;
    let (packaging, init, protection) = if deferred_init.is_some() {
        (track.packaging, None, ResolvedProtection::unprotected())
    } else {
        // locmaf / cmaf の track は initRef から CMAF Header を得る。取得できない locmaf は
        // 購読対象から外し (draft-einarsson-moq-locmaf-02 §5 / §6)、cmaf はエラーを返して
        // 呼び出し側が次の候補へ進む (draft-ietf-moq-cmsf-02 §3.1)
        let Some(ResolvedMediaInit {
            packaging,
            init,
            protection,
        }) = resolve_media_init(track, catalog, TrackRole::Video, &codec, clear_keys)?
        else {
            return Ok(None);
        };
        (packaging, init, protection)
    };
    // MSF-02 §5.2.27 / §5.2.28 (Width / Height) は SHOULD であり、catalog に無い track も
    // ある。cmaf / locmaf は CMAF Header の visual sample entry が解像度を持つため、catalog
    // に無い分をそこから補う。track-property の cmaf は購読後に取得するので、ここでは
    // 仮の 0 を入れておき、resolve 後に解像度を反映する。両方に無い track だけをエラーにする。
    let init_resolution = init
        .as_ref()
        .and_then(|track| track.sample_entry().video_resolution());
    let width = match (
        track.width,
        init_resolution.map(|(width, _)| u64::from(width)),
    ) {
        (Some(width), _) => width,
        (None, Some(width)) => width,
        (None, None) if deferred_init.is_some() => 0,
        (None, None) => {
            return Err(Error::Other(
                "video track missing width: not set in the catalog and not available from the init segment"
                    .to_string(),
            ));
        }
    };
    let height = match (
        track.height,
        init_resolution.map(|(_, height)| u64::from(height)),
    ) {
        (Some(height), _) => height,
        (None, Some(height)) => height,
        (None, None) if deferred_init.is_some() => 0,
        (None, None) => {
            return Err(Error::Other(
                "video track missing height: not set in the catalog and not available from the init segment"
                    .to_string(),
            ));
        }
    };
    let width = u32::try_from(width)
        .map_err(|_| Error::Other("catalog track width is out of u32 range".to_string()))?;
    let height = u32::try_from(height)
        .map_err(|_| Error::Other("catalog track height is out of u32 range".to_string()))?;
    // streamMapping は loc と cmaf の packaging で定義されたキーである
    // (draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) /
    //  draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) / §3.7.3 (Packaging metadata))。
    // locmaf は LOCMAF-02 §5 が streamMapping を定義せず、1 group の Object を単一の
    // subgroup に載せる (LOCMAF-02 §3) ため、packaging が定めない track は group モードとして
    // 扱う (draft-ietf-moq-msf-02 §6 (Media transmission): 各 Object は Subgroup 0 に置く SHOULD)。
    // MSF-02 §5.2.5 は packaging に定義されていないキーを無視することを MUST とする。
    let stream_mapping = match packaging {
        MsfPackaging::Locmaf => StreamMapping::Group,
        _ => track
            .stream_mapping()
            .map_err(|e| {
                Error::Other(format!(
                    "catalog video track {:?} has an invalid streamMapping: {e}",
                    track.name
                ))
            })?
            .unwrap_or(StreamMapping::Group),
    };
    Ok(Some(VideoTrackInfo {
        namespace: resolve_track_namespace(track, inherited_namespace)?,
        track_name: track.name.clone(),
        auth_tokens,
        codec,
        width,
        height,
        fps,
        stream_mapping,
        packaging,
        init,
        protected: protection.protected,
        decryption: protection.decryption,
        reinit_deferred_init: deferred_init.clone(),
        deferred_init,
    }))
}

pub(super) fn extract_audio_info(
    track: &MsfTrack,
    inherited_namespace: &TrackNamespace,
    catalog: &MsfCatalog,
    clear_keys: &[ClearKey],
) -> Result<Option<AudioTrackInfo>> {
    let auth_tokens = resolve_track_auth_tokens(track);
    // cmaf の音声は group / object の両方の stream mapping に対応する。object では
    // 1 Object が Object ID と等しい Subgroup ID の独立した Subgroup で届くため、購読で
    // 共有する並べ替え状態へ流す (draft-ietf-moq-cmsf-02 §3.5 (Stream mapping))。
    let stream_mapping = match track.packaging {
        MsfPackaging::Cmaf => track
            .stream_mapping()
            .map_err(|e| {
                Error::Other(format!(
                    "catalog audio track {:?} has an invalid streamMapping: {e}",
                    track.name
                ))
            })?
            .unwrap_or(StreamMapping::Group),
        _ => StreamMapping::Group,
    };
    let codec = track
        .codec
        .clone()
        .ok_or_else(|| Error::Other("catalog audio track missing codec".to_string()))?;
    let samplerate = u32::try_from(
        track
            .samplerate
            .ok_or_else(|| Error::Other("catalog audio track missing samplerate".to_string()))?,
    )
    .map_err(|_| Error::Other("catalog track samplerate is out of u32 range".to_string()))?;
    let channel_config = track
        .channel_config
        .clone()
        .ok_or_else(|| Error::Other("catalog audio track missing channelConfig".to_string()))?;
    // cmaf の track-property の initRef は、購読の確立後に SUBSCRIBE_OK の Track Property から
    // CMAF Header を取得する。それ以外は従来どおりカタログの initData から解決する
    // (draft-ietf-moq-cmsf-02 §3.1 (Initialization data))。
    let deferred_init = deferred_cmaf_init(track, catalog, TrackRole::Audio)?;
    let (packaging, init, protection) = if deferred_init.is_some() {
        (track.packaging, None, ResolvedProtection::unprotected())
    } else {
        let Some(ResolvedMediaInit {
            packaging,
            init,
            protection,
        }) = resolve_media_init(track, catalog, TrackRole::Audio, &codec, clear_keys)?
        else {
            return Ok(None);
        };
        (packaging, init, protection)
    };
    // locmaf / cmaf の Opus track は、catalog の samplerate / channelConfig と dOps から
    // 作った OpusHead の整合を確かめる (LOC 経路の validate_audio_config と同じ規則)。
    // track-property の cmaf は購読後の resolve でも同じ検証を行う。
    if deferred_init.is_none() {
        validate_audio_init_against_catalog(&codec, samplerate, &channel_config, init.as_deref());
    }
    Ok(Some(AudioTrackInfo {
        namespace: resolve_track_namespace(track, inherited_namespace)?,
        track_name: track.name.clone(),
        auth_tokens,
        codec,
        samplerate,
        channel_config,
        packaging,
        stream_mapping,
        init,
        protected: protection.protected,
        decryption: protection.decryption,
        reinit_deferred_init: deferred_init.clone(),
        deferred_init,
    }))
}

/// cmaf の track-property initData から購読後に CMAF Header を取得する予定を返す
///
/// `Ok(None)` は track-property を指していない (inline は従来の経路で解決する) ことを
/// 表す。track-property を指す場合は role に対応する Track Property の type を返す。
fn deferred_cmaf_init(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    role: TrackRole,
) -> Result<Option<DeferredCmafInit>> {
    if !matches!(track.packaging, MsfPackaging::Cmaf) {
        return Ok(None);
    }
    let Some(init_ref) = track.init_ref.as_deref() else {
        // initRef の欠如は従来の resolve がエラーにする
        return Ok(None);
    };
    let Some(entry) = catalog
        .init_data_list
        .iter()
        .find(|entry| entry.id == init_ref)
    else {
        // initRef の解決失敗は従来の resolve がエラーにする
        return Ok(None);
    };
    if entry.kind != MsfInitDataKind::TrackProperty {
        return Ok(None);
    }
    let expected = match track.role.as_deref() {
        Some("video") if role == TrackRole::Video => PROP_VIDEO_CONFIG,
        Some("audio") if role == TrackRole::Audio => PROP_AUDIO_CONFIG,
        other => {
            return Err(Error::Other(format!(
                "the cmaf track {:?} with role {other:?} MUST use an inline initDataList entry, but {init_ref:?} is a track-property entry",
                track.name
            )));
        }
    };
    let Some(property_type) = init_data_property_type(entry) else {
        return Err(Error::Other(format!(
            "the cmaf track {:?} references {init_ref:?} whose track-property data is not a valid property type",
            track.name
        )));
    };
    if property_type != expected {
        return Err(Error::Other(format!(
            "the cmaf track {:?} with role {:?} MUST reference the Track property type 0x{expected:02X}, but {init_ref:?} uses 0x{property_type:02X}",
            track.name, track.role
        )));
    }
    Ok(Some(DeferredCmafInit {
        property_type,
        track: track.clone(),
    }))
}

/// track-property の initDataList entry の `data` から property type を読む
///
/// draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List) の `0x` + 1〜16 桁の hex 表記で、
/// 2^62 - 1 以下に限る。
fn init_data_property_type(entry: &MsfInitData) -> Option<u64> {
    let hex = entry.data.strip_prefix("0x")?;
    if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u64::from_str_radix(hex, 16).ok()?;
    (value < (1_u64 << 62)).then_some(value)
}

/// Opus の CMAF Header が catalog の samplerate / channelConfig と整合するか確かめる
///
/// 再生のデコーダは catalog の値だけを使って構成するため、CMAF Header の dOps と
/// catalog の値が食い違う場合は警告だけを出して購読を続ける (LOC 経路と同じ方針)。
pub(super) fn validate_audio_init_against_catalog(
    codec: &str,
    samplerate: u32,
    channel_config: &str,
    init: Option<&CmafTrack>,
) {
    let Some(init) = init else {
        return;
    };
    if !decoder::is_opus_codec(codec) {
        return;
    }
    let Some(head) = init.opus_head() else {
        return;
    };
    let channels = match channel_config {
        "1" => Some(1u8),
        "2" => Some(2u8),
        _ => None,
    };
    if let Some(channels) = channels {
        for warning in validate_audio_config(head, samplerate, channels) {
            tracing::warn!("{warning}");
        }
    }
}

/// SUBSCRIBE_OK の Track Property から cmaf の CMAF Header を解決し、保護を判定する
///
/// `None` は購読対象から外すことを表す。Track Property の欠落・CMAF Header の不正・
/// 保護判定で購読不可になった場合は、平文として扱わず理由を英語で警告して `None` を返す。
/// 呼び出し側は購読をキャンセルして次の候補へ進む。
pub(super) fn resolve_deferred_cmaf_init(
    deferred: &DeferredCmafInit,
    property_bytes: Option<&[u8]>,
    catalog: &MsfCatalog,
    role: TrackRole,
    codec: &str,
    clear_keys: &[ClearKey],
) -> Option<ResolvedMediaInit> {
    let kind = match role {
        TrackRole::Video => "video",
        TrackRole::Audio => "audio",
    };
    let Some(bytes) = property_bytes else {
        tracing::warn!(
            "Not subscribing to the cmaf {kind} track {:?}: SUBSCRIBE_OK did not include the required Track Property 0x{:02X}",
            deferred.track.name,
            deferred.property_type
        );
        return None;
    };
    let init = match locmaf::decode_cmaf_init_segment(bytes, role, codec) {
        Ok(init) => Arc::new(init),
        Err(e) => {
            tracing::warn!(
                "Not subscribing to the cmaf {kind} track {:?}: failed to decode the CMAF Header from Track Property 0x{:02X}: {e}",
                deferred.track.name,
                deferred.property_type
            );
            return None;
        }
    };
    let protection = resolve_cmaf_protection(&deferred.track, catalog, &init, clear_keys)?;
    if protection.protected && protection.decryption.is_none() {
        tracing::warn!(
            "Skipping the cmaf {kind} track {:?}: its protection cannot be decrypted with the configured ClearKeys",
            deferred.track.name
        );
        return None;
    }
    Some(ResolvedMediaInit {
        packaging: MsfPackaging::Cmaf,
        init: Some(init),
        protection,
    })
}

/// 購読する track の packaging と CMAF Header の解決結果
pub(super) struct ResolvedMediaInit {
    /// 購読する track の packaging
    pub(super) packaging: MsfPackaging,
    /// CMAF Header から作った track の情報 (loc packaging の track は `None`)
    pub(super) init: Option<Arc<CmafTrack>>,
    /// 保護の判定結果
    pub(super) protection: ResolvedProtection,
}

/// 保護された track を再生するか録画だけを行うかの解決結果
pub(super) struct ResolvedProtection {
    /// CENC で保護された track か
    ///
    /// 録画の形式 (fragmented MP4) の決定に使う。保護されていても復号できない track は
    /// 録画だけを行うため、`protected` と `decryption` は独立である。
    pub(super) protected: bool,
    /// 復号して再生する設定 (鍵があり復号できるときだけ `Some`)
    pub(super) decryption: Option<Arc<CencDecryption>>,
}

impl ResolvedProtection {
    /// 保護されていない track の結果を作る
    pub(super) fn unprotected() -> Self {
        Self {
            protected: false,
            decryption: None,
        }
    }
}

/// track の packaging から CMAF Header を解決し、保護の有無を返す
///
/// `Ok(None)` は購読対象から外すことを表す。locmaf は取得できないヘッダを警告して外す
/// (draft-einarsson-moq-locmaf-02 §5 / §6)。cmaf はヘッダの前提を満たさない track で
/// エラーを返し、呼び出し側が track を飛ばして次の候補へ進む
/// (draft-ietf-moq-cmsf-02 §3.1)。
///
/// 保護の有無はカタログの `contentProtectionRefIDs` と CMAF Header の `tenc` の両方で
/// 判定する (draft-ietf-moq-cmsf-02 §5.2.2 / §5.3)。食い違う track は購読対象から外す
/// (警告は [`resolve_cmaf_protection`] が 1 回だけ出す)。
pub(super) fn resolve_media_init(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    role: TrackRole,
    codec: &str,
    clear_keys: &[ClearKey],
) -> Result<Option<ResolvedMediaInit>> {
    let init = match track.packaging {
        MsfPackaging::Locmaf => match resolve_locmaf_track(track, catalog, role, codec)? {
            Some(init) => Some(init),
            None => return Ok(None),
        },
        MsfPackaging::Cmaf => Some(resolve_cmaf_track(track, catalog, role, codec)?),
        _ => None,
    };
    let protection = match init.as_ref() {
        Some(init) => match resolve_cmaf_protection(track, catalog, init, clear_keys) {
            Some(protection) => protection,
            None => return Ok(None),
        },
        None => ResolvedProtection::unprotected(),
    };
    Ok(Some(ResolvedMediaInit {
        packaging: track.packaging,
        init,
        protection,
    }))
}

/// LOCMAF の track の initRef から CMAF Header を得て、再構成情報を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §5 / §6: initRef は全 role で必須であり、参照先の
/// initDataList entry の type に応じて CMAF Header を取り出す。本実装が取得できるのは
/// `inline` (Base64) の entry だけである。取得できない track は購読対象から外し、英語の
/// 警告を 1 回だけ出す。ヘッダが得られた後の前提検査の失敗はエラーとして返し、
/// 呼び出し側が次の候補へ進む。
pub(super) fn resolve_locmaf_track(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    role: TrackRole,
    codec: &str,
) -> Result<Option<Arc<CmafTrack>>> {
    let Some(init_ref) = track.init_ref.as_deref() else {
        tracing::warn!(
            "Not subscribing to the LOCMAF track {:?}: initRef is missing",
            track.name
        );
        return Ok(None);
    };
    let Some(entry) = catalog
        .init_data_list
        .iter()
        .find(|entry| entry.id == init_ref)
    else {
        tracing::warn!(
            "Not subscribing to the LOCMAF track {:?}: initRef {:?} does not match any initDataList entry",
            track.name,
            init_ref
        );
        return Ok(None);
    };
    if entry.kind != MsfInitDataKind::Inline {
        tracing::warn!(
            "Not subscribing to the LOCMAF track {:?}: the initDataList entry {:?} has type {:?}, but only the inline type is supported",
            track.name,
            init_ref,
            entry.kind
        );
        return Ok(None);
    }
    let bytes = Base64::decode_vec(&entry.data).map_err(|e| {
        Error::Other(format!(
            "catalog initData {:?} for the LOCMAF track {:?} is not Base64: {e}",
            entry.id, track.name
        ))
    })?;
    let locmaf = locmaf::decode_cmaf_init_segment(&bytes, role, codec)
        .map_err(|e| Error::Other(format!("LOCMAF track {:?}: {e}", track.name)))?;
    Ok(Some(Arc::new(locmaf)))
}

/// cmaf の track の initRef から CMAF Header を得て、解析情報を組み立てる
///
/// draft-ietf-moq-cmsf-02 §3.1 (Initialization data): cmaf の track は `initRef` を必須とし、
/// 参照先の initDataList entry は `inline` でなければならない。参照先が `inline` である
/// ことはカタログの decode が検査するが、この example はカタログの組み立てを経ない入力も
/// 扱うため、ここでも確かめて英語のエラーを返す。
pub(super) fn resolve_cmaf_track(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    role: TrackRole,
    codec: &str,
) -> Result<Arc<CmafTrack>> {
    let init_ref = track.init_ref.as_deref().ok_or_else(|| {
        Error::Other(format!(
            "the cmaf track {:?} does not declare an initRef",
            track.name
        ))
    })?;
    let entry = catalog
        .init_data_list
        .iter()
        .find(|entry| entry.id == init_ref)
        .ok_or_else(|| {
            Error::Other(format!(
                "the cmaf track {:?} has an initRef {init_ref:?} which does not match any initDataList entry",
                track.name
            ))
        })?;
    if entry.kind != MsfInitDataKind::Inline {
        return Err(Error::Other(format!(
            "the cmaf track {:?} has an initDataList entry {init_ref:?} of type {:?}, but only the inline type is supported",
            track.name, entry.kind
        )));
    }
    let bytes = Base64::decode_vec(&entry.data).map_err(|e| {
        Error::Other(format!(
            "catalog initData {:?} for the cmaf track {:?} is not Base64: {e}",
            entry.id, track.name
        ))
    })?;
    let init = locmaf::decode_cmaf_init_segment(&bytes, role, codec)
        .map_err(|e| Error::Other(format!("cmaf track {:?}: {e}", track.name)))?;
    Ok(Arc::new(init))
}

/// カタログと CMAF Header から track の保護を判定した結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CmafProtectionFacts {
    /// 保護されていない
    Unprotected,
    /// 保護されている
    Protected {
        /// CMAF Header の `schm.scheme_type` (`cenc` / `cbcs`)
        scheme: &'static str,
        /// 参照先の `contentProtections` が示す DRM システム ID
        system_ids: Vec<String>,
    },
}

/// カタログと CMAF Header から track の保護を判定する (ログを出さない)
///
/// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): `contentProtectionRefIDs`
/// を持つ track は CENC で保護されており、持たない track は保護されていない。一方、
/// §5.3 (Initialization data for protected tracks): 保護された track の CMAF Header は
/// `sinf` / `schm` / `schi` / `tenc` を持たなければならない。この 2 つが食い違う track は
/// 購読対象から外す。
///
/// 保護されている場合は、参照先の `contentProtections` の `scheme` がすべて同じで、
/// CMAF Header の `schm.scheme_type` と一致することを要求する。一致しない track も購読対象
/// から外す。
///
/// `Err` は購読対象から外す理由 (英語) である。警告は呼び出し側の
/// [`resolve_cmaf_protection`] が 1 回だけ出す。
pub(super) fn classify_cmaf_protection(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    init: &CmafTrack,
) -> std::result::Result<CmafProtectionFacts, String> {
    // draft-ietf-moq-cmsf-02 §5.1 (Relationship to MSF encryption fields): cmaf の track は
    // encryptionScheme と contentProtectionRefIDs の両方が無いときだけ平文である。
    // encryptionScheme は MOQT Object payload への object-level 暗号化を示すが、本実装は
    // その解除に対応していない。平文として扱わず、購読対象から外す。
    if track.encryption_scheme.is_some() {
        return Err(
            "the track uses object-level encryption (encryptionScheme), which this subscriber does not support"
                .to_string(),
        );
    }
    let catalog_ids = track.content_protection_ref_ids.as_deref();
    let init_protected = init.is_protected();
    match (catalog_ids, init_protected) {
        (None, false) => Ok(CmafProtectionFacts::Unprotected),
        (None, true) => Err(
            "the CMAF Header is CENC-protected but the catalog has no contentProtectionRefIDs (draft-ietf-moq-cmsf-02 §5.2.2)"
                .to_string(),
        ),
        (Some(_), false) => Err(
            "the catalog declares contentProtectionRefIDs but the CMAF Header is not CENC-protected (draft-ietf-moq-cmsf-02 §5.3)"
                .to_string(),
        ),
        (Some(ids), true) => {
            // root の contentProtections を refID で引き当てる
            let mut schemes: Vec<&str> = Vec::new();
            let mut system_ids = Vec::new();
            for id in ids {
                let Some(entry) = catalog
                    .content_protections
                    .iter()
                    .find(|entry| &entry.ref_id == id)
                else {
                    // カタログの decode が参照の解決を検証しているため通常は起きない
                    return Err(format!(
                        "contentProtectionRefIDs entry {id:?} is not declared in contentProtections"
                    ));
                };
                schemes.push(entry.scheme.as_str());
                system_ids.push(entry.drm_system.system_id.clone());
            }
            let Some(tenc) = init.track_defaults().tenc.as_ref() else {
                // `is_protected` が true なら tenc は必ず存在する
                return Err("the CMAF Header has no tenc defaults".to_string());
            };
            let scheme = match &tenc.scheme_type {
                b"cenc" => "cenc",
                b"cbcs" => "cbcs",
                other => {
                    return Err(format!(
                        "the CMAF Header uses the unsupported protection scheme '{}' (draft-ietf-moq-cmsf-02 §5.2.1.3)",
                        String::from_utf8_lossy(other)
                    ));
                }
            };
            if !schemes.iter().all(|catalog_scheme| *catalog_scheme == scheme) {
                return Err(format!(
                    "the catalog schemes {schemes:?} do not match the CMAF Header scheme '{scheme}'"
                ));
            }
            Ok(CmafProtectionFacts::Protected { scheme, system_ids })
        }
    }
}

/// カタログと CMAF Header の両方から track の保護を解決する
///
/// 判定は [`classify_cmaf_protection`] が行い、この関数は結果のログだけを担当する。
/// 購読対象から外す場合は理由を英語で 1 回だけ警告する。保護されている場合は、CMAF Header の
/// `pssh` の systemID が参照先の `contentProtections` にあるかを確かめる。`pssh` は
/// §5.2.1.4.5 で Optional であり、カタログの `pssh` と init segment の box も同一とは限らない
/// (Base64 表現であるため) ので、一致しない場合は警告に留める。
///
/// 保護されている track は、鍵があり `cenc` で復号できるときだけ再生する
/// ([`resolve_clear_key_decryption`] を参照)。復号できない track は購読と録画だけを行い、
/// その旨を警告する。
///
/// 戻り値は保護の解決結果である。`None` は購読対象から外すことを表す。
pub(super) fn resolve_cmaf_protection(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    init: &CmafTrack,
    clear_keys: &[ClearKey],
) -> Option<ResolvedProtection> {
    let facts = match classify_cmaf_protection(track, catalog, init) {
        Ok(facts) => facts,
        Err(reason) => {
            tracing::warn!(
                "Not subscribing to the CMAF track {:?}: {reason}",
                track.name
            );
            return None;
        }
    };
    let CmafProtectionFacts::Protected { scheme, system_ids } = facts else {
        return Some(ResolvedProtection::unprotected());
    };
    // CMAF Header の pssh が参照先の systemID と一致するかを確かめる
    for pssh_box in init.pssh_boxes() {
        let system_id = uuid_string(&pssh_box.system_id);
        // W3C Common SystemID は特定の DRM システムの ID ではなく、任意の DRM システムが
        // 共通形式の PSSH を運ぶために使う (draft-ietf-moq-cmsf-02 §5.4)。ClearKey の
        // PSSH がこの ID を持つのは正常であり、カタログに同じ systemID が無くても警告しない。
        if system_id.eq_ignore_ascii_case(CMSF_COMMON_SYSTEM_ID) {
            continue;
        }
        if !system_ids
            .iter()
            .any(|declared| declared.eq_ignore_ascii_case(&system_id))
        {
            tracing::warn!(
                "The CMAF Header of the protected track {:?} has a pssh box for systemID {system_id} which is not declared in the catalog contentProtections",
                track.name
            );
        }
    }
    let decryption = match resolve_clear_key_decryption(init, scheme, &system_ids, clear_keys) {
        Ok(decryption) => Some(decryption),
        Err(reason) => {
            tracing::info!(
                "Subscribing to the protected track {:?} without playback (scheme={scheme}, system_ids={system_ids:?})",
                track.name
            );
            // 復号できない理由は track ごとに 1 回だけ警告する
            tracing::warn!("Not playing the protected track {:?}: {reason}", track.name);
            None
        }
    };
    if let Some(decryption) = decryption.as_ref() {
        // KID はログに出してよい。鍵の値は出さない
        tracing::info!(
            "Resolved the ClearKey decryption for the protected track {:?} (KID {}, scheme={scheme}, system_ids={system_ids:?})",
            track.name,
            decryption.key.kid_uuid(),
        );
    }
    Some(ResolvedProtection {
        protected: true,
        decryption,
    })
}

/// 保護された track を復号する設定を解決する (ログを出さない)
///
/// 次のすべてを満たすときだけ復号できる。満たさない場合は `Err` に理由 (英語) を返す。
///
/// - packaging が locmaf または cmaf である
/// - `schm.scheme_type` が `cenc` である (`cbcs` のパターン暗号は未対応)
/// - カタログの `contentProtections` に ClearKey の system ID がある
/// - `tenc` が constant IV を持たず、実装が対応する大きさの per-sample IV を持つ
///   (`cenc` は per-sample IV を使う。ISO/IEC 23001-7:2023 9.2)
/// - 保護された映像 sample entry に avcC / hvcC がある (無い場合はデコーダを初期化できない。
///   in-band のみでパラメータセットを運ぶ `hev1` が該当し、この track は録画だけを行う)
/// - `tenc.default_KID` に一致する鍵が `--clear-key` で渡されている
pub(super) fn resolve_clear_key_decryption(
    init: &CmafTrack,
    scheme: &str,
    system_ids: &[String],
    clear_keys: &[ClearKey],
) -> std::result::Result<Arc<CencDecryption>, String> {
    if scheme != "cenc" {
        return Err(format!(
            "the '{scheme}' protection scheme is not supported for decryption"
        ));
    }
    if !system_ids
        .iter()
        .any(|system_id| system_id.eq_ignore_ascii_case(CMSF_CLEARKEY_SYSTEM_ID))
    {
        return Err(
            "the catalog contentProtections do not declare the ClearKey DRM system".to_string(),
        );
    }
    // 保護された映像 sample entry に avcC / hvcC が無いとデコーダを初期化できないため、
    // 復号しても再生できない。録画は sample entry と暗号化された sample をそのまま使うため
    // 続けられる。鍵の有無より先に判定し、再生できない理由として設定の不足を伝える
    if init.lacks_video_decoder_config() {
        return Err(
            "the protected video sample entry has no avcC/hvcC, so the video decoder cannot be initialized"
                .to_string(),
        );
    }
    // `classify_cmaf_protection` が保護を示した track は tenc を必ず持つため、ここでの不在は
    // 実装の不整合である
    let tenc = init
        .track_defaults()
        .tenc
        .as_ref()
        .expect("a protected CMAF track has tenc defaults");
    // cenc は per-sample IV を使い、constant IV を持たない (ISO/IEC 23001-7:2023 9.2)。
    // constant IV を持つ track は per-sample の IV で復号できないため復号しない
    if !tenc.default_constant_iv.is_empty() {
        return Err(
            "the cenc track carries a tenc default_constant_IV, which cenc does not use"
                .to_string(),
        );
    }
    // per-sample IV の大きさが実装の対応外なら復号しない
    let track_encryption = TrackEncryption::cenc(tenc.default_kid, tenc.default_per_sample_iv_size)
        .map_err(|e| e.to_string())?;
    let Some(key) = clear_keys
        .iter()
        .find(|key| key.kid() == tenc.default_kid)
        .cloned()
    else {
        return Err(format!(
            "no --clear-key matches the tenc.default_KID {}",
            uuid_string(&tenc.default_kid)
        ));
    };
    Ok(Arc::new(CencDecryption::new(key, track_encryption)))
}

/// 16 バイトの値を CMSF の UUID 表記 (`8-4-4-4-12`) にする
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.1 (System ID): systemID は
/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` 形式の UUID 文字列で通知する。
pub(super) fn uuid_string(bytes: &[u8; 16]) -> String {
    let mut text = String::new();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}
