//! MSF カタログの状態・構築・送信・送り直し

use super::*;

/// カタログ JSON を組み立てるための入力
///
/// 起動時と GOAWAY 移行後の双方で同じ入力から MSF カタログを組み立てる。移行先の `cat` が
/// 変わったときは authInfo を載せ替える必要があるため
/// (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))、エンコーダ / MP4 リーダーへの参照では
/// なく、組み立てに必要な値だけを所有して保持する。
/// packaging と CMAF Header は [`CatalogVideoTrack`] / [`CatalogAudioTrack`] が保持し、
/// [`CatalogContext::track_params`] が [`VideoTrackParams`] / [`AudioTrackParams`] へ渡す。
pub(super) struct CatalogContext {
    /// Track Namespace の draft-ietf-moq-msf-02 §5.2.2 (Track namespace) の `/` 区切り表現
    pub(super) namespace_text: String,
    /// 映像トラック名
    pub(super) track_name: String,
    /// 音声・映像で共通の同期用メタデータ
    pub(super) sync: CatalogSyncParams,
    /// カタログに載せる映像トラック (映像を配信しない場合は `None`)
    pub(super) video: Option<CatalogVideoTrack>,
    /// カタログに載せる音声トラック (音声を配信しない場合は `None`)
    pub(super) audio: Option<CatalogAudioTrack>,
    /// カタログ root に載せる Content Protection
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): 保護された track を持つ配信は、
    /// root の配列に DRM システムごとの entry を載せる。平文の配信では空。
    pub(super) content_protections: Vec<CmsfContentProtection>,
}

/// カタログに載せる映像トラックの値
pub(super) struct CatalogVideoTrack {
    /// このトラックの packaging
    pub(super) packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) の生 bytes
    ///
    /// `locmaf` のときだけ `Some` になり、カタログの inline の initDataList entry に載る。
    pub(super) init_segment: Option<Vec<u8>>,
    /// RFC 6381 形式の codec 文字列 (例: `av01.0.08M.08`)
    pub(super) codec: String,
    /// 映像幅 (px)
    pub(super) width: u32,
    /// 映像高さ (px)
    pub(super) height: u32,
    /// フレームレート
    ///
    /// `locmaf` ではカタログに載せないため `None` になる。
    pub(super) fps: Option<u32>,
    /// 単位は kbps。
    pub(super) bitrate: u32,
    /// 映像トラックの最大 Group 長 (ms)
    ///
    /// `maxGopDuration` / `maxGroupDuration` に同じ値を載せる。Group 長を宣言しない経路
    /// (MP4 パススルー) では `None`。
    pub(super) max_group_duration_ms: Option<u64>,
    /// loc / cmaf packaging の Object を MOQT Stream へ割り当てるモード
    pub(super) stream_mapping: StreamMapping,
    /// キーフレームの Object に Video Config を載せるか (catalog の initRef の判定に使う)
    pub(super) video_config_in_objects: bool,
    /// この track が参照する Content Protection エントリの `refID`
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 保護された track だけが
    /// root の entry を参照する。平文の track は `None`。
    pub(super) content_protection_ref_ids: Option<Vec<String>>,
}

/// カタログに載せる音声トラックの値
pub(super) struct CatalogAudioTrack {
    /// このトラックの packaging
    pub(super) packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) の生 bytes
    ///
    /// `locmaf` のときだけ `Some` になる。`--input-cmaf-audio` の音声トラック、または
    /// `--input-cmaf` と併用した音声トラックで設定する。
    pub(super) init_segment: Option<Vec<u8>>,
    /// RFC 6381 形式の codec 文字列 (例: `opus`)
    pub(super) codec: String,
    /// サンプリングレート (Hz)
    pub(super) samplerate: u32,
    /// MSF の channelConfig (mono = "1")
    pub(super) channel_config: String,
    /// 単位は kbps。
    pub(super) bitrate: u32,
    /// Object に Audio Config を載せるか (catalog の initRef の判定に使う)
    pub(super) audio_config_in_objects: bool,
    /// この track が参照する Content Protection エントリの `refID`
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 保護された track だけが
    /// root の entry を参照する。平文の track は `None`。
    pub(super) content_protection_ref_ids: Option<Vec<String>>,
}

impl CatalogContext {
    /// カタログの track パラメータを組み立てる
    ///
    /// 戻り値は [`VideoTrackParams`] と [`AudioTrackParams`] であり、
    /// どちらも `self` の文字列を借用する。
    pub(super) fn track_params(
        &self,
    ) -> (Option<VideoTrackParams<'_>>, Option<AudioTrackParams<'_>>) {
        let video = self.video.as_ref().map(|video| VideoTrackParams {
            track_name: &self.track_name,
            namespace: &self.namespace_text,
            packaging: video.packaging,
            init_segment: video.init_segment.as_deref(),
            codec: &video.codec,
            width: video.width,
            height: video.height,
            fps: video.fps,
            bitrate: video.bitrate,
            max_group_duration_ms: video.max_group_duration_ms,
            stream_mapping: video.stream_mapping,
            video_config_in_objects: video.video_config_in_objects,
            content_protection_ref_ids: video.content_protection_ref_ids.clone(),
        });
        let audio = self.audio.as_ref().map(|audio| AudioTrackParams {
            track_name: AUDIO_TRACK_NAME,
            namespace: &self.namespace_text,
            packaging: audio.packaging,
            init_segment: audio.init_segment.as_deref(),
            codec: &audio.codec,
            samplerate: audio.samplerate,
            channel_config: &audio.channel_config,
            bitrate: audio.bitrate,
            audio_config_in_objects: audio.audio_config_in_objects,
            content_protection_ref_ids: audio.content_protection_ref_ids.clone(),
        });
        (video, audio)
    }

    /// 指定した C4M トークンでカタログ JSON を組み立てる
    ///
    /// 移行先の `cat` が変わったとき、この関数で authInfo を載せ替える。
    /// 送信は行わない (送信は [`crate::catalog::send_catalog`] / [`republish_catalog_at_group`])。
    #[cfg(test)]
    pub(super) fn json(&self, cat_tokens: &[Vec<u8>]) -> Result<Vec<u8>> {
        self.json_with_emsg(cat_tokens, None)
    }

    /// Event Message の宣言を載せたカタログ JSON を組み立てる
    ///
    /// cmaf の映像 track に `emsg` を宣言するときは、設定から作った
    /// [`CatalogEmsgParams`] を渡す。宣言する `emsg` が無いときは `emsg` に `None` を渡す。
    pub(super) fn json_with_emsg(
        &self,
        cat_tokens: &[Vec<u8>],
        emsg: Option<CatalogEmsgParams<'_>>,
    ) -> Result<Vec<u8>> {
        let (video, audio) = self.track_params();
        build_catalog_json_with_emsg(
            video.as_ref(),
            audio.as_ref(),
            self.sync,
            cat_tokens,
            &self.content_protections,
            emsg,
        )
        .map_err(Error::from)
    }

    /// `emsg` と SAP Type timeline track を含むカタログ JSON を組み立てる
    ///
    /// `sap_timeline` が真のとき、映像 track に依存する SAP Type timeline track を
    /// `tracks` に追加する。cmaf 映像の Group / Object 境界を配信する track として
    /// 組み立てる。
    pub(super) fn json_with_emsg_and_sap_timeline(
        &self,
        cat_tokens: &[Vec<u8>],
        emsg: Option<CatalogEmsgParams<'_>>,
        sap_timeline: bool,
    ) -> Result<Vec<u8>> {
        if !sap_timeline {
            return self.json_with_emsg(cat_tokens, emsg);
        }
        let (video, audio) = self.track_params();
        let depends = [MsfDependency::TrackName(self.track_name.clone())];
        let event_timelines = [EventTimelineTrackParams {
            track_name: SAP_TIMELINE_TRACK_NAME,
            namespace: &self.namespace_text,
            event_type: CMSF_SAP_TYPE_EVENT_TYPE,
            depends: &depends,
            is_live: true,
        }];
        build_catalog_json_with_event_timelines_and_emsg(
            video.as_ref(),
            audio.as_ref(),
            &event_timelines,
            self.sync,
            cat_tokens,
            &self.content_protections,
            emsg,
        )
        .map_err(Error::from)
    }
}

/// カタログの映像 track に載せる Event Message の宣言を設定から作る
///
/// `--emsg-scheme-uri` が指定されているときだけ [`CatalogEmsgParams`] を返す。
/// `--emsg-value` が無ければ `value` は `None` になり、任意の value に一致する宣言になる。
pub(super) fn catalog_emsg_params(config: &Config) -> Option<CatalogEmsgParams<'_>> {
    Some(CatalogEmsgParams {
        scheme_id_uri: config.emsg_scheme_uri.as_deref()?,
        value: config.emsg_value.as_deref(),
    })
}

/// 送信できる状態のカタログ
pub(super) struct PublishedCatalog {
    /// 最後に送ったカタログ Object の Group ID
    pub(super) group_id: u64,
    /// 送ったカタログ JSON
    pub(super) json: Vec<u8>,
}

/// カタログ Object を送出した結果
///
/// 購読フィルタの結果とワイヤ送信のエラーを分けて持つ。filter が Pass でも送信に失敗した
/// 場合、購読者の Largest Object の記録条件には影響するため、結果を捨てられない。
pub(super) struct CatalogPublishResult {
    /// PUBLISH 購読のフィルタ結果 (判定まで進まなかった場合は `None`)
    pub(super) publish_filter: Option<ObjectFilterOutcome>,
    /// PUBLISH 側のワイヤ送信エラー
    pub(super) publish_error: Option<Error>,
    /// 受信 SUBSCRIBE の購読のどれかでフィルタを通過したか
    pub(super) peer_filter_passed: bool,
    /// 受信 SUBSCRIBE の購読のどれかに正常に送出したか
    pub(super) peer_delivered: bool,
}

impl CatalogPublishResult {
    /// 何も送出しなかった結果
    pub(super) fn empty() -> Self {
        Self {
            publish_filter: None,
            publish_error: None,
            peer_filter_passed: false,
            peer_delivered: false,
        }
    }

    /// PUBLISH 側に正常に送出したか
    ///
    /// 正常な送出とは、フィルタが Pass で、Object の書き込みと `finish` が成功したことを
    /// 指す。
    pub(super) fn publish_delivered(&self) -> bool {
        self.publish_filter == Some(ObjectFilterOutcome::Pass) && self.publish_error.is_none()
    }

    /// 完全カタログを PUBLISH または受信 SUBSCRIBE の購読に正常に送出したか
    pub(super) fn delivered(&self) -> bool {
        self.publish_delivered() || self.peer_delivered
    }

    /// PUBLISH または受信 SUBSCRIBE の購読のどれかでフィルタを通過したか
    pub(super) fn filter_passed(&self) -> bool {
        self.publish_filter == Some(ObjectFilterOutcome::Pass) || self.peer_filter_passed
    }
}

/// カタログの公開状態 (I/O を持たない)
///
/// cmaf ではカタログを配信開始時に確定せず、最初の sample が揃ってから確定する。
/// そのため「送信できるカタログ (`published`)」「最後に公開した Location」「完全カタログの
/// 初回送出が完了したか」を分けて持つ。loc も同じ型を使い、起動時の送信結果から
/// 公開済みの状態で始める。
pub(super) struct CatalogPublication {
    /// 送信できるカタログ (未確定の場合は `None`)
    pub(super) published: Option<PublishedCatalog>,
    /// 最後に公開したカタログ Object の Location (未公開の場合は `None`)
    pub(super) location: Option<Location>,
    /// 完全カタログの初回送出が完了したか
    pub(super) initially_delivered: bool,
}

impl CatalogPublication {
    /// カタログ未確定の状態を作る (cmaf)
    pub(super) fn deferred() -> Self {
        Self {
            published: None,
            location: None,
            initially_delivered: false,
        }
    }

    /// 起動時にカタログを送信済みの状態を作る (loc)
    pub(super) fn initial(group_id: u64, json: Vec<u8>, location: Location) -> Self {
        Self {
            published: Some(PublishedCatalog { group_id, json }),
            location: Some(location),
            initially_delivered: true,
        }
    }

    /// カタログを確定する (Group ID の払い出しまでは済んでいる前提)
    pub(super) fn confirm(&mut self, group_id: u64, json: Vec<u8>) {
        self.published = Some(PublishedCatalog { group_id, json });
        self.location = None;
        self.initially_delivered = false;
    }

    /// カタログを送信してよいか (送り直しと `cat_tokens_changed` の作り直しの判定)
    pub(super) fn can_republish(&self) -> bool {
        self.published.is_some()
    }

    /// メディアの Object を公開できるか
    ///
    /// 完全カタログの初回送出が完了するまでは公開しない。`location` は filter 通過後に
    /// 送信が失敗しても更新され得るため、location の有無ではなく初回送出の完了で判定する。
    pub(super) fn can_publish_media(&self) -> bool {
        self.published.is_some() && self.initially_delivered
    }

    /// 送信できるカタログ JSON
    pub(super) fn json(&self) -> Option<&[u8]> {
        self.published
            .as_ref()
            .map(|catalog| catalog.json.as_slice())
    }

    /// 次に送るカタログの Group ID の元になる、最後に送った Group ID
    pub(super) fn group_id(&self) -> Option<u64> {
        self.published.as_ref().map(|catalog| catalog.group_id)
    }

    /// カタログ Object の送出結果を状態へ反映する
    ///
    /// `group_id` は今回の送出に使った Group ID である。
    /// - `location` の更新規則は packaging で分ける
    ///   - cmaf / locmaf: PUBLISH または受信 SUBSCRIBE の購読フィルタが 1 つでも Pass なら
    ///     更新する (session 層が Largest Object を記録する条件と揃える)
    ///   - loc: PUBLISH 購読のフィルタが Pass で、かつ PUBLISH 側の送出エラーが無い場合だけ
    ///     更新する (従来どおり)
    /// - 完全カタログを正常に送出したら初回送出完了にする。再送で初めて成功した場合も同じ
    pub(super) fn record_publish_result(
        &mut self,
        packaging: Packaging,
        group_id: u64,
        result: &CatalogPublishResult,
    ) {
        let update_location = match packaging {
            Packaging::Loc => result.publish_delivered(),
            Packaging::Cmaf | Packaging::Locmaf => result.filter_passed(),
        };
        if update_location {
            self.location = Some(Location {
                group_id,
                object_id: 0,
            });
        }
        if result.delivered() {
            self.initially_delivered = true;
        }
    }
}

/// カタログの公開状態と、その組み立てに使う入力
pub(super) struct CatalogState {
    /// カタログの組み立てに使う入力
    pub(super) context: CatalogContext,
    /// 公開状態
    pub(super) publication: CatalogPublication,
    /// 接続中に追加された Track の定義
    pub(super) dynamic_tracks: Vec<MsfTrack>,
}

impl CatalogState {
    /// cmaf / locmaf のカタログ状態を作る (カタログは確定まで未公開になる)
    pub(super) fn deferred(context: CatalogContext) -> Self {
        Self {
            context,
            publication: CatalogPublication::deferred(),
            dynamic_tracks: Vec::new(),
        }
    }

    /// 送信できるカタログ JSON
    pub(super) fn json(&self) -> Option<&[u8]> {
        self.publication.json()
    }

    /// 動的 Track を catalog に追加する
    pub(super) fn add_dynamic_track(&mut self, track: MsfTrack) {
        if let Some(existing) = self
            .dynamic_tracks
            .iter_mut()
            .find(|existing| existing.name == track.name)
        {
            *existing = track;
        } else {
            self.dynamic_tracks.push(track);
        }
    }

    /// 動的 Track を catalog から削除する
    pub(super) fn remove_dynamic_track(&mut self, track_name: &[u8]) {
        self.dynamic_tracks
            .retain(|track| track.name.as_bytes() != track_name);
    }

    /// 現在の固定 Track と動的 Track から公開中のカタログ JSON を作り直す
    pub(super) fn refresh_published_json(
        &mut self,
        cat_tokens: &[Vec<u8>],
        emsg: Option<CatalogEmsgParams<'_>>,
        sap_timeline: bool,
    ) -> Result<()> {
        let json = self.json_with_emsg_and_sap_timeline(cat_tokens, emsg, sap_timeline)?;
        if let Some(published) = self.publication.published.as_mut() {
            published.json = json;
        }
        Ok(())
    }

    /// 固定 Track と動的 Track を含むカタログ JSON を組み立てる
    pub(super) fn json_with_emsg_and_sap_timeline(
        &self,
        cat_tokens: &[Vec<u8>],
        emsg: Option<CatalogEmsgParams<'_>>,
        sap_timeline: bool,
    ) -> Result<Vec<u8>> {
        let fixed = self
            .context
            .json_with_emsg_and_sap_timeline(cat_tokens, emsg, sap_timeline)?;
        if self.dynamic_tracks.is_empty() {
            return Ok(fixed);
        }
        let document = MsfCatalogDocument::decode(&fixed, MsfCompression::None)?;
        let MsfCatalogDocument::Full(mut catalog) = document else {
            return Err(Error::Other(
                "fixed catalog was not a full catalog document".to_string(),
            ));
        };
        catalog.tracks.extend(self.dynamic_tracks.clone());
        Ok(MsfCatalogDocument::Full(catalog).encode(MsfCompression::None)?)
    }
}

/// カタログをカタログ確定まで遅延する packaging か
///
/// cmaf と locmaf は、最初の sample から init segment を作るため、起動時にはカタログを
/// 確定できない。
pub(super) fn is_deferred_packaging(packaging: Packaging) -> bool {
    matches!(packaging, Packaging::Cmaf | Packaging::Locmaf)
}

/// カタログの track が使う packaging を返す
///
/// moq-pub は 1 つの配信で映像 / 音声に同じ packaging を使うため、先頭の track から決める。
/// track が 1 つも無い場合はカタログを組み立てられないため、loc として扱う (呼び出し前に
/// カタログの構築が成功していることが前提である)。
pub(super) fn catalog_packaging(context: &CatalogContext) -> Packaging {
    let packaging = context
        .video
        .as_ref()
        .map(|video| video.packaging)
        .or_else(|| context.audio.as_ref().map(|audio| audio.packaging));
    match packaging {
        Some(MsfPackaging::Cmaf) => Packaging::Cmaf,
        Some(MsfPackaging::Locmaf) => Packaging::Locmaf,
        _ => Packaging::Loc,
    }
}

/// エンコーダ経路の映像トラックをカタログ用に組み立てる
///
/// キーフレームを時間ベースで要求する経路では、Group が 1 キーフレーム間隔で進む。
/// Group 長の宣言は、時間ベースの判定が境界のフレームで行われることを踏まえた
/// [`catalog_max_duration_ms`] の値にし、`maxGopDuration` と `maxGroupDuration` の
/// 両方へ同じ値を載せる (draft-ietf-moq-msf-02 §5.2.25 / §5.2.26)。
///
/// `stream_mapping` は配信設定 `--stream-mapping` の値であり、Group 長の宣言とは独立して
/// catalog の `packagingMetadata` に載るため、呼び出し側から受け取る。
/// `video_config_in_objects` はエンコーダがキーフレームに Video Config を載せるかであり、
/// catalog の initRef (draft-ietf-moq-msf-02 §12.2) の判定に使う。
#[expect(
    clippy::too_many_arguments,
    reason = "catalog の映像 track に載せる値を 1 つずつ受け取るため"
)]
pub(super) fn catalog_video_track(
    codec: String,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    gop_duration_ms: u32,
    stream_mapping: StreamMapping,
    video_config_in_objects: bool,
) -> CatalogVideoTrack {
    CatalogVideoTrack {
        packaging: MsfPackaging::Loc,
        init_segment: None,
        codec,
        width,
        height,
        fps: Some(fps),
        bitrate,
        // 時間ベースの判定は入力フレームの Timestamp の差分で行うため、宣言は公称 fps で
        // 境界の 1 フレーム分を見込んだ値にする
        max_group_duration_ms: Some(catalog_max_duration_ms(fps, gop_duration_ms)),
        stream_mapping,
        video_config_in_objects,
        // エンコーダ経路は CENC で保護しない
        content_protection_ref_ids: None,
    }
}

/// カタログの送信用パラメータを組み立てる
///
/// 起動時の初回送信で使う。JSON の組み立てと送信は [`crate::catalog::send_catalog`] が担う。
pub(super) fn catalog_params<'a>(
    context: &'a CatalogContext,
    handle: &'a StreamHandle,
    data_plane: &'a DataPlaneHandle,
    catalog_request_id: u64,
    group_id: u64,
    start_location: Option<Location>,
    cat_tokens: &'a [Vec<u8>],
) -> crate::catalog::CatalogParams<'a> {
    let (video, audio) = context.track_params();
    crate::catalog::CatalogParams {
        handle,
        data_plane,
        catalog_request_id,
        catalog_alias: CATALOG_TRACK_ALIAS,
        group_id,
        start_location,
        sync: context.sync,
        cat_tokens,
        content_protections: &context.content_protections,
        video,
        audio,
    }
}

/// 移行先の C4M トークンが変わったか
///
/// 移行先 URL の `cat` が変わると、catalog の track に載せる authInfo を作り直す必要がある
/// (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))。authInfo は現在トークンの有無だけを
/// 見るため値の変化では JSON は変わらないが、将来 authInfo が値を参照する変更に備えて
/// 並びも含めて比較する。
pub(super) fn cat_tokens_changed(previous: &[Vec<u8>], next: &[Vec<u8>]) -> bool {
    previous != next
}

pub(super) struct CatalogRepublishContext<'a> {
    pub(super) client: &'a mut MoqtClient,
    pub(super) catalog_publish_target: &'a mut Option<PublishTarget>,
    pub(super) handle: &'a mut StreamHandle,
    pub(super) data_plane: &'a mut DataPlaneHandle,
    pub(super) catalog_request_id: &'a mut u64,
    pub(super) catalog: &'a mut CatalogState,
    pub(super) peer_subscriptions: &'a mut Vec<PeerSubscription>,
    pub(super) session_ended: &'a mut bool,
}

/// カタログを次の Group の先頭へ送り直す
pub(super) async fn handle_catalog_republish(
    state: &mut PublisherPipelineState<'_>,
) -> Result<LoopFlow> {
    let context = CatalogRepublishContext {
        client: &mut *state.client,
        catalog_publish_target: &mut *state.catalog_publish_target,
        handle: &mut *state.handle,
        data_plane: &mut *state.data_plane,
        catalog_request_id: &mut *state.catalog_request_id,
        catalog: &mut *state.catalog,
        peer_subscriptions: &mut *state.peer_subscriptions,
        session_ended: &mut *state.session_ended,
    };
    let CatalogRepublishContext {
        client,
        catalog_publish_target,
        handle,
        data_plane,
        catalog_request_id,
        catalog,
        peer_subscriptions,
        session_ended,
    } = context;
    // 独立したカタログを新しい Group の先頭に置き直す
    // (draft-ietf-moq-msf-02 §5 (Catalog) / §6.1 (Group numbering))。
    // relay の cache から落ちる前に送り直すことで、配信開始後に購読を始めた相手も
    // cache のカタログを FETCH で取得できる。
    let publish_error = republish_catalog_if_ready(
        client,
        catalog_publish_target.as_ref(),
        handle,
        data_plane,
        *catalog_request_id,
        catalog,
        peer_subscriptions,
    )
    .await;
    handle_catalog_publish_error(client, session_ended, publish_error).await
}

/// カタログ送出のエラーの扱い
///
/// カタログの送出は、カタログの初回送出の確定 ([`finalize_cmaf_catalog`]) と、次の Group への
/// 送り直し ([`handle_catalog_republish`]) の 2 か所から呼ばれる。どちらも同じ分類で扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CatalogSendErrorKind {
    /// エラーではない
    None,
    /// transport によるセッション終了。ループを抜ける
    SessionEnded,
    /// peer によるカタログの stream の終端。続ける
    PeerStreamReset,
    /// MOQT メッセージの encode / decode 失敗。終了コード付きで閉じる
    MessageError,
}

/// カタログ送出のエラーを 3 分類へ写す (I/O を持たない)
///
/// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) の STOP_SENDING は
/// 該当ストリームだけの終端であり、セッションは継続する。セッションの終了と、MOQT メッセージの
/// 不正は区別して扱う。
pub(super) fn classify_catalog_send_error(publish_error: Option<&Error>) -> CatalogSendErrorKind {
    let Some(e) = publish_error else {
        return CatalogSendErrorKind::None;
    };
    if is_transport_session_end(e) {
        return CatalogSendErrorKind::SessionEnded;
    }
    if is_peer_stream_reset(e) {
        return CatalogSendErrorKind::PeerStreamReset;
    }
    CatalogSendErrorKind::MessageError
}

/// カタログ送出の PUBLISH 側エラーを [`classify_catalog_send_error`] の分類で扱う
///
/// - セッション終了: ループを抜ける (`session_ended` を立てる)
/// - peer によるストリーム終端: ログを出して続ける
/// - MOQT メッセージの encode / decode 失敗: 終了コード付きで閉じ、エラーを返す
/// - エラーが無い: そのまま続ける
pub(super) async fn handle_catalog_publish_error(
    client: &mut MoqtClient,
    session_ended: &mut bool,
    publish_error: Option<Error>,
) -> Result<LoopFlow> {
    let kind = classify_catalog_send_error(publish_error.as_ref());
    let Some(e) = publish_error else {
        return Ok(LoopFlow::Continue);
    };
    match kind {
        CatalogSendErrorKind::SessionEnded => {
            tracing::info!("Session closed by transport");
            *session_ended = true;
            Ok(LoopFlow::Break)
        }
        CatalogSendErrorKind::PeerStreamReset => {
            // peer がカタログの Subgroup stream を cancel した。送信前に採番は進めてあるため、
            // 同じ Location を再送せず次の間隔で送り直す
            tracing::info!("Catalog subgroup stream was reset by peer; continuing");
            Ok(LoopFlow::Continue)
        }
        CatalogSendErrorKind::MessageError => {
            close_on_message_error(client, &e).await;
            Err(e)
        }
        CatalogSendErrorKind::None => Ok(LoopFlow::Continue),
    }
}

/// カタログに載せる映像 / 音声トラック
pub(super) struct CatalogTracks {
    /// カタログに載せる映像トラック (映像を配信しない場合は `None`)
    pub(super) video: Option<CatalogVideoTrack>,
    /// カタログに載せる音声トラック (音声を配信しない場合は `None`)
    pub(super) audio: Option<CatalogAudioTrack>,
    /// カタログ root に載せる Content Protection
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): CENC で保護された CMAF 入力を
    /// 配信するときだけ、CMAF Header の pssh から組み立てた entry を持つ。
    pub(super) content_protections: Vec<CmsfContentProtection>,
}

/// ライブ LOCMAF / cmaf の 1 track 分の ClearKey の Content Protection を組み立てる
///
/// `ref_id_prefix` は映像が `cp-`、音声が `cp-audio-` である。1 つのカタログに両方を並べても
/// `refID` が衝突しないよう、track ごとに変える (draft-ietf-moq-cmsf-02 §5.2.2)。
pub(super) fn build_live_encryption_content_protections(
    encryption: &LiveEncryption,
    config: &Config,
    ref_id_prefix: &str,
) -> Result<drm::ContentProtectionOutcome> {
    drm::build_content_protections(
        Some(&encryption.tenc),
        std::slice::from_ref(&encryption.pssh),
        DrmOptions {
            system: Some(DrmSystem::ClearKey),
            // 認証トークンを含みうるため、値はログとエラーに出さない
            la_url: config.drm_la_url.as_deref(),
            cert_url: None,
        },
        ref_id_prefix,
    )
}

/// カタログに載せる映像 / 音声トラックを組み立てる
///
/// エンコーダは `Sync` ではないため、非同期のカタログ送信へはエンコーダの参照ではなく
/// 組み立て済みの値を渡す (async fn の引数に残すと `run` の future が `Send` にならない)。
///
/// Content Protection は映像と音声の entry を連結したものをカタログ root に載せる
/// (draft-ietf-moq-cmsf-02 §5.2.1)。保護された track が 1 つも無ければ空になる。
///
/// # Errors
///
/// - 映像と音声で DRM システムが異なる入力に `--drm-system` 未指定の `--drm-la-url` を
///   指定した ([`drm::concatenate_content_protections`] を参照)
pub(super) fn prepare_catalog_tracks(
    config: &Config,
    inputs: &PreparedInputs,
    video: &PreparedVideoEncoder,
    audio: &PreparedAudioEncoder,
) -> Result<CatalogTracks> {
    // 保護された CMAF 入力だけが Content Protection を持つ。映像と音声の両方が保護されて
    // いる場合も、root の contentProtections に両方の entry を並べ、各 track は自分の
    // refID だけを参照する。異なる DRM システムをまたぐ `--drm-la-url` の検査は
    // 連結時点で行う
    let content_protections = drm::concatenate_content_protections(
        inputs
            .cmaf_reader
            .as_ref()
            .map(|reader| reader.content_protections())
            .unwrap_or_default(),
        inputs
            .cmaf_audio_reader
            .as_ref()
            .map(|reader| reader.content_protections())
            .unwrap_or_default(),
        DrmOptions {
            system: config.drm_system,
            la_url: config.drm_la_url.as_deref(),
            cert_url: config.drm_cert_url.as_deref(),
        },
    )?;
    let mut tracks = CatalogTracks {
        video: if let Some(reader) = inputs.cmaf_reader.as_ref() {
            // CMAF 入力は LOCMAF packaging で配信する。カタログには CMAF Header を
            // inline の initDataList entry として載せるため、init segment を保持する
            let info = reader.info();
            Some(CatalogVideoTrack {
                packaging: MsfPackaging::Locmaf,
                init_segment: Some(reader.init_segment().to_vec()),
                codec: info.codec.clone(),
                width: info.width,
                height: info.height,
                // LOCMAF は framerate を要求しない (cmaf と違い optional)。CMAF Header から
                // framerate を求めないため載せない
                fps: None,
                bitrate: info.bitrate_kbps,
                // 1 group = 1 CMAF segment であり、Group 長は入力の segment 長で決まる。
                // LOCMAF では maxGroupDuration を載せない
                max_group_duration_ms: None,
                // LOCMAF は streamMapping を定義しないため使われない
                stream_mapping: config.stream_mapping,
                // LOCMAF の Object に Video Config を載せない
                video_config_in_objects: false,
                // 保護された CMAF 入力では、CMAF Header の pssh から作った
                // Content Protection の entry を参照する (draft-ietf-moq-cmsf-02 §5.2.2)
                content_protection_ref_ids: reader
                    .content_protection_ref_ids()
                    .map(<[String]>::to_vec),
            })
        } else {
            match (&inputs.mp4_reader, video.encoder.as_ref()) {
                (Some(reader), _) => {
                    let info = reader.info();
                    Some(CatalogVideoTrack {
                        packaging: MsfPackaging::Loc,
                        init_segment: None,
                        codec: info.codec.clone(),
                        width: info.width,
                        height: info.height,
                        fps: Some(info.fps),
                        bitrate: info.bitrate_kbps,
                        // MP4 パススルーは Group が MP4 のキーフレームで進み、--gop-duration を
                        // 使わないため、Group 長を宣言しない。MP4 から最大キーフレーム間隔を
                        // 算出するには VideoTrackInfo に値を持たせる必要がある (本変更の範囲外)
                        max_group_duration_ms: None,
                        stream_mapping: config.stream_mapping,
                        // MP4 パススルーが扱う avc1 / hvc1 / hev1 / av01 は、sample entry の構成情報を
                        // キーフレームの Object に Video Config として載せる
                        video_config_in_objects: true,
                        // MP4 パススルーは CENC で保護しない
                        content_protection_ref_ids: None,
                    })
                }
                (None, Some(enc)) => Some(catalog_video_track(
                    enc.catalog_codec_string().to_string(),
                    video.encode_width,
                    video.encode_height,
                    video.encode_fps,
                    config.bitrate,
                    config.gop_duration_ms,
                    config.stream_mapping,
                    enc.carries_video_config(),
                )),
                (None, None) => None,
            }
        },
        audio: if let Some(reader) = inputs.cmaf_audio_reader.as_ref() {
            // CMAF 音声入力は LOCMAF packaging で配信する。映像と同じく、カタログには
            // CMAF Header を inline の initDataList entry として載せるため init segment を
            // 保持する。codec 設定は CMAF Header の sample entry に含まれ、initRef の
            // inline entry で届くため、Audio Config を Object property では送らない
            let info = reader.info();
            Some(CatalogAudioTrack {
                packaging: MsfPackaging::Locmaf,
                init_segment: Some(reader.init_segment().to_vec()),
                codec: info.codec.clone(),
                samplerate: info.samplerate,
                // draft-ietf-moq-msf-02 §5.2.30 (Channel configuration) の string 表現
                channel_config: info.channel_count.to_string(),
                // 入力の全 sample から求めた 1 秒窓の最大ビットレート (kbps)
                bitrate: info.bitrate_kbps,
                // LOCMAF の Object に Audio Config を載せない
                audio_config_in_objects: false,
                // 保護された音声の CMAF 入力では、CMAF Header の pssh から作った
                // Content Protection の entry を参照する (draft-ietf-moq-cmsf-02 §5.2.2)
                content_protection_ref_ids: reader
                    .content_protection_ref_ids()
                    .map(<[String]>::to_vec),
            })
        } else {
            audio.encoder.as_ref().map(|enc| CatalogAudioTrack {
                packaging: MsfPackaging::Loc,
                init_segment: None,
                codec: enc.catalog_codec_string().to_string(),
                samplerate: AUDIO_SAMPLE_RATE,
                channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                bitrate: config.audio_bitrate,
                // Opus (OpusHead) / AAC (AudioSpecificConfig) とも、Audio Config を Object に載せる
                audio_config_in_objects: true,
                // エンコーダ経路は CENC で保護しない
                content_protection_ref_ids: None,
            })
        },
        content_protections,
    };
    // cmaf / locmaf では init segment をカタログ確定時に設定するため、ここでは空に
    // しておく。Object には Video Config / Audio Config を載せないため、
    // object-property の initRef も載せない (draft-ietf-moq-cmsf-02 §3.1 / §3.3)
    if is_deferred_packaging(config.packaging) {
        let msf_packaging = if config.packaging == Packaging::Locmaf {
            MsfPackaging::Locmaf
        } else {
            MsfPackaging::Cmaf
        };
        if let Some(video) = tracks.video.as_mut() {
            video.packaging = msf_packaging;
            video.init_segment = None;
            video.video_config_in_objects = false;
        }
        if let Some(audio) = tracks.audio.as_mut() {
            audio.packaging = msf_packaging;
            audio.init_segment = None;
            audio.audio_config_in_objects = false;
        }
    }
    // ライブ LOCMAF / cmaf の ClearKey は、暗号化する track の Content Protection を起動時に
    // 組み立てられる。pssh と tenc は sample entry に依存しない。暗号化の設定は packaging が
    // LOCMAF または cmaf のときだけ組み立てられる ([`live_encryption`])
    if let Some(encryption) = live_encryption(config)? {
        let mut content_protections = Vec::new();
        if tracks.video.is_some() {
            let outcome = build_live_encryption_content_protections(&encryption, config, "cp-")?;
            if let Some(video) = tracks.video.as_mut() {
                video.content_protection_ref_ids = outcome.content_protection_ref_ids;
            }
            content_protections.extend(outcome.content_protections);
        }
        if tracks.audio.is_some() {
            let outcome =
                build_live_encryption_content_protections(&encryption, config, "cp-audio-")?;
            if let Some(audio) = tracks.audio.as_mut() {
                audio.content_protection_ref_ids = outcome.content_protection_ref_ids;
            }
            content_protections.extend(outcome.content_protections);
        }
        tracks.content_protections = content_protections;
    }
    Ok(tracks)
}

/// カタログの組み立てに使う入力を、接続済みの publisher から組み立てる
///
/// `prepare_catalog_tracks` の結果を所有し、ループまで持ち越す。cmaf では init segment を
/// カタログ確定時に設定するため、この時点では cmaf の track の init segment は空である。
pub(super) fn prepare_catalog_context(
    config: &Config,
    connected: &mut ConnectedPublisher,
    tracks: CatalogTracks,
) -> CatalogContext {
    // カタログの組み立てに使う入力を保持する。GOAWAY 移行で移行先の cat が変わったときに
    // 同じ入力から authInfo を載せ替えるため、エンコーダ / MP4 リーダーではなく値を所有する
    CatalogContext {
        namespace_text: std::mem::take(&mut connected.namespace_text),
        track_name: config.track_name.clone(),
        // 音声と映像を同じ時間軸で再生するため、両トラックへ同じ値を載せる
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video,
        audio: tracks.audio,
        content_protections: tracks.content_protections,
    }
}

/// loc の MSF カタログを組み立て、起動時に送信する
///
/// cmaf ではカタログを確定できないため、この関数を使わず [`CatalogState::deferred`] で
/// 未確定の状態から始める。
pub(super) async fn prepare_catalog(
    config: &Config,
    connected: &mut ConnectedPublisher,
    catalog_context: CatalogContext,
) -> Result<CatalogState> {
    // カタログの Group ID は 0 に固定しない。draft-ietf-moq-msf-02 §6.1 (Group numbering) は
    // Track の Group ID を一意で単調増加とする MUST を課し、publisher の再起動時には
    // 以前 publish したどの Group ID よりも大きい値から始める MUST を課す。同じ Track 名で
    // 配信し直しても Group ID が衝突しないよう、Unix epoch ミリ秒から払い出す
    let catalog_group_id = group_id::allocate_initial_group_id()?;
    // カタログの Location。FETCH 応答と fill fetch stream の範囲判定、FETCH_OK の
    // LARGEST_OBJECT に使う。受信 SUBSCRIBE への SUBSCRIBE_OK には、この値を渡さない
    let catalog_location = Location {
        group_id: catalog_group_id,
        object_id: 0,
    };
    let handle = connected.session.client.handle();
    // `cat` が指定された配信は、映像 / 音声の track に authInfo を載せる (§5.2.42)
    let catalog_json = crate::catalog::send_catalog(catalog_params(
        &catalog_context,
        &handle,
        &connected.session.data_plane,
        connected.session.catalog_request_id,
        catalog_group_id,
        connected
            .session
            .client
            .subscription_filter_start(connected.session.catalog_request_id),
        &config.url.cat_tokens,
    ))
    .await?;

    Ok(CatalogState {
        context: catalog_context,
        publication: CatalogPublication::initial(catalog_group_id, catalog_json, catalog_location),
        dynamic_tracks: Vec::new(),
    })
}

/// カタログの Object を送る session と、送信時点の購読の Start Location
///
/// カタログは受信 SUBSCRIBE の購読にも同じ Object を送るため、PUBLISH の送出先と受信
/// SUBSCRIBE の送出先が異なりうる (前者だけが side session へ移行しうる)。
pub(super) struct CatalogSink<'a> {
    /// ストリームを開くハンドル
    pub(super) handle: &'a StreamHandle,
    /// Session を駆動するハンドル
    pub(super) data_plane: &'a DataPlaneHandle,
    /// 送信時点の購読の Start Location (`None` は Location Filter 無し)
    pub(super) start_location: Option<Location>,
}

/// カタログの Object を送る session を選ぶ
///
/// `migrated` が `Some` なら side session の handle / data plane を使う
/// ([`publish_sink`] と同じ規則)。Start Location は [`publish_start_location`] で決める。
pub(super) fn catalog_sink<'a>(
    client: &MoqtClient,
    migrated: Option<&'a PublishTarget>,
    handle: &'a StreamHandle,
    data_plane: &'a DataPlaneHandle,
    catalog_request_id: u64,
) -> CatalogSink<'a> {
    let (handle, data_plane) = publish_sink(migrated, handle, data_plane);
    CatalogSink {
        handle,
        data_plane,
        start_location: publish_start_location(client, migrated, catalog_request_id),
    }
}

/// カタログが確定していれば、現在の送信先へ次の Group で送り直す
///
/// カタログ未確定 (cmaf の確定前) のときは送らずに `None` を返す。送信を試みた場合は
/// 送出の失敗を返すので、呼び出し側は文脈に合った warn ログを出す。
///
/// 送信先の session は [`catalog_sink`] が `catalog_publish_target` から選ぶ。
pub(super) async fn republish_catalog_if_ready(
    client: &MoqtClient,
    catalog_publish_target: Option<&PublishTarget>,
    handle: &StreamHandle,
    data_plane: &DataPlaneHandle,
    catalog_request_id: u64,
    catalog: &mut CatalogState,
    peer_subscriptions: &[PeerSubscription],
) -> Option<Error> {
    // カタログ未確定 (cmaf の確定前) は送出を飛ばす
    if !catalog.publication.can_republish() {
        return None;
    }
    let result = republish_catalog_at_next_group(
        client,
        catalog_sink(
            client,
            catalog_publish_target,
            handle,
            data_plane,
            catalog_request_id,
        ),
        handle,
        data_plane,
        catalog_request_id,
        catalog,
        peer_subscriptions,
    )
    .await;
    result.publish_error
}

/// カタログを指定 Group で送り直す
///
/// draft-ietf-moq-msf-02 §5 (Catalog): 独立したカタログは新しい Group の先頭 (Object 0) に
/// 置く。JSON は起動時に組み立てたものを再利用する (MAX_CACHE_DURATION などの告知値は
/// 接続先が変わっても同じである)。
///
/// `sink` はカタログの PUBLISH を送る session である。request 単位移行で side session へ
/// 移した場合はそちらへ、移行していない場合は main ループが持つ現在の session へ送る。
/// 受信 SUBSCRIBE の購読は旧 session に残るため、`peer_handle` / `peer_data_plane` へ送る。
#[expect(
    clippy::too_many_arguments,
    reason = "カタログ本体と受信 SUBSCRIBE で送出先の session が異なりうるため"
)]
pub(super) async fn republish_catalog_at_group(
    client: &MoqtClient,
    sink: CatalogSink<'_>,
    peer_handle: &StreamHandle,
    peer_data_plane: &DataPlaneHandle,
    catalog_request_id: u64,
    catalog_group: u64,
    catalog_json: &[u8],
    peer_subscriptions: &[PeerSubscription],
) -> CatalogPublishResult {
    let publish = crate::catalog::publish_catalog_object(
        sink.handle,
        sink.data_plane,
        catalog_request_id,
        CATALOG_TRACK_ALIAS,
        catalog_group,
        catalog_json,
        sink.start_location,
    )
    .await;
    let mut result = CatalogPublishResult {
        publish_filter: publish.filter,
        publish_error: publish.error,
        peer_filter_passed: false,
        peer_delivered: false,
    };
    // PUBLISH 側の送出エラーがあれば、受信 SUBSCRIBE の購読者への送出を行わずに返す
    // (従来の `.await?` と同じ順序)
    if result.publish_error.is_some() {
        return result;
    }
    // 受信 SUBSCRIBE で確立した catalog 購読にも同じ Object を送る
    // (draft-ietf-moq-transport-23 §3.1 の "the publisher MUST send the Object once for each
    // matching subscription")。各購読は独立した stream で受けるため、同じ Group の先頭に
    // 置ける。失敗しても main の catalog 送出を壊さない (購読が終端済みの可能性が高い)
    for peer in peer_subscriptions
        .iter()
        .filter(|peer| peer.track == PublishedTrack::Catalog && !peer.ended)
    {
        let peer_result = crate::catalog::publish_catalog_object(
            peer_handle,
            peer_data_plane,
            peer.request_id,
            peer.alias,
            catalog_group,
            catalog_json,
            client.subscription_filter_start(peer.request_id),
        )
        .await;
        if peer_result.filter == Some(ObjectFilterOutcome::Pass) {
            result.peer_filter_passed = true;
        }
        if peer_result.filter == Some(ObjectFilterOutcome::Pass) && peer_result.error.is_none() {
            result.peer_delivered = true;
        }
        if let Some(e) = peer_result.error {
            tracing::debug!(
                "Failed to send the catalog to a peer subscription: request_id={}, {e}",
                peer.request_id
            );
        }
    }
    result
}

/// カタログを次の Group で送り直し、送出結果を状態へ反映する
///
/// Group ID は送信の成否によらず先に進める。同じ Location を 2 度送ると購読側で重複として
/// 扱われ、失敗した Group を再送すると同じ Group の Object が二重に登録されうるためである
/// (draft-ietf-moq-msf-02 §6.1 (Group numbering))。
pub(super) async fn republish_catalog_at_next_group(
    client: &MoqtClient,
    sink: CatalogSink<'_>,
    peer_handle: &StreamHandle,
    peer_data_plane: &DataPlaneHandle,
    catalog_request_id: u64,
    catalog: &mut CatalogState,
    peer_subscriptions: &[PeerSubscription],
) -> CatalogPublishResult {
    let Some(current_group_id) = catalog.publication.group_id() else {
        // カタログが未確定のため送るものがない。呼び出し側が `can_republish` を確かめる
        return CatalogPublishResult::empty();
    };
    let Some(catalog_json) = catalog.json() else {
        return CatalogPublishResult::empty();
    };
    let next_group_id = match group_id::next_group_id(current_group_id) {
        Ok(next_group_id) => next_group_id,
        Err(e) => {
            return CatalogPublishResult {
                publish_error: Some(e),
                ..CatalogPublishResult::empty()
            };
        }
    };
    let result = republish_catalog_at_group(
        client,
        sink,
        peer_handle,
        peer_data_plane,
        catalog_request_id,
        next_group_id,
        catalog_json,
        peer_subscriptions,
    )
    .await;
    // Group ID は送信の成否によらず進める。同じ Location を 2 度送ると購読側で重複として
    // 扱われ、失敗した Group を再送すると同じ Group の Object が二重に登録されうるためである
    // (draft-ietf-moq-msf-02 §6.1 (Group numbering))
    if let Some(published) = catalog.publication.published.as_mut() {
        published.group_id = next_group_id;
    }
    catalog.publication.record_publish_result(
        catalog_packaging(&catalog.context),
        next_group_id,
        &result,
    );
    if result.filter_passed() {
        tracing::debug!("Republished the MSF catalog at group {next_group_id}");
    } else {
        // どの購読にも届かなかった (PAUSED=1 など)。Object は送られていないため、
        // FETCH 応答と LARGEST_OBJECT が指す Location は前回のままになる
        tracing::debug!("Catalog republish at group {next_group_id} was filtered out");
    }
    result
}
