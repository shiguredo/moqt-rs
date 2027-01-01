//! メディア Object の配送、sample 復号、受信 Object の検証

use super::*;
use moq_codec::emsg::EventMessage;
use std::collections::BTreeMap;

/// 単調増加するマイクロ秒時刻
///
/// [`shiguredo_moqt::pending_subgroup_buffer::PendingSubgroupBuffer`] は Sans-I/O のため
/// 時刻を引数 (マイクロ秒の `i64`) で受ける。example ではプロセス起動からの経過時間を渡す。
pub(super) fn monotonic_now_us() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    i64::try_from(start.elapsed().as_micros()).unwrap_or(i64::MAX)
}

/// Subgroup stream から配送対象の Object を 1 つ読んだ結果
///
/// 読み取りの終端とエラーは、呼び出し側が track 種別ごとの文言でログへ出す。復号エラーでは
/// セッション終了を依頼し、stream の読み捨てもこの関数内で始めている。
pub(super) enum SubgroupObjectRead {
    /// 配送対象の Object と、Application へ渡すかどうか
    Object {
        object: DecodedSubgroupObject,
        deliver: bool,
    },
    /// stream の終端 (FIN / RESET_STREAM / Session からの STOP_SENDING 指示)
    Ended,
    /// Object の復号エラー (セッション終了を依頼済み)
    DecodeFailed(MessageError),
    /// Session への帰属登録の失敗
    RegisterFailed(TransportError),
    /// 読み取りエラー
    ReadFailed(Error),
}

/// Subgroup stream から次の Object を 1 つ読み、Session へ帰属を登録する
///
/// 戻り値の `deliver` は Application へ渡すかどうかである。`FilteredOut` / `Discarded` の
/// Object も payload は wire 上に存在するため、呼び出し側が読み捨てる。
pub(super) async fn read_subgroup_object(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
) -> SubgroupObjectRead {
    loop {
        match sg_decoder.try_decode_object() {
            Ok(Some(object)) => {
                let deliver = match data_plane.recv_subgroup_object(stream_id, &object) {
                    Ok(TrackDataAcceptance::Accepted) => true,
                    // header 受理済み stream では `UnknownTrackAlias` は返らない契約だが、
                    // 型上あり得るため防御的に破棄する
                    Ok(
                        TrackDataAcceptance::UnknownTrackAlias
                        | TrackDataAcceptance::FilteredOut
                        | TrackDataAcceptance::Discarded,
                    ) => false,
                    Err(e) => return SubgroupObjectRead::RegisterFailed(e),
                };
                return SubgroupObjectRead::Object { object, deliver };
            }
            Ok(None) => {
                match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await {
                    Ok(RegisteredStreamData::Data(data)) => sg_decoder.push_bytes(data),
                    Ok(RegisteredStreamData::End(end)) => {
                        report_mid_object_fin_if_needed(
                            data_plane,
                            stream_id,
                            &end,
                            &sg_decoder.finish(),
                        );
                        return SubgroupObjectRead::Ended;
                    }
                    Ok(RegisteredStreamData::StoppedBySession) => {
                        return SubgroupObjectRead::Ended;
                    }
                    Err(e) => return SubgroupObjectRead::ReadFailed(e),
                }
            }
            Err(e) => {
                request_session_termination_for_decode_error(termination_tx, &e);
                let _ = drain_registered_stream_to_end(stream, data_plane, stream_id).await;
                return SubgroupObjectRead::DecodeFailed(e);
            }
        }
    }
}

/// 映像の Subgroup ストリームから次の Object を読み出す
///
/// 終端に達したときと読み出しに失敗したときは `None` を返す。失敗時はログを出し、
/// トランスポートのセッション終了かどうかを [`log_failure`] で切り分ける。
async fn read_next_video_object(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
) -> Option<(DecodedSubgroupObject, bool)> {
    match read_subgroup_object(stream, data_plane, stream_id, sg_decoder, termination_tx).await {
        SubgroupObjectRead::Object { object, deliver } => Some((object, deliver)),
        SubgroupObjectRead::Ended => None,
        SubgroupObjectRead::DecodeFailed(e) => {
            tracing::warn!("Failed to decode object: {e}");
            None
        }
        SubgroupObjectRead::RegisterFailed(e) => {
            tracing::warn!("Failed to register video object: {e}");
            None
        }
        SubgroupObjectRead::ReadFailed(e) => {
            log_failure(
                format_args!("Failed to read object: {e}"),
                is_transport_session_end(&e),
            );
            None
        }
    }
}

/// Subgroup stream から Object の payload を読み切る
///
/// `Ok(None)` は stream の終端 (FIN / RESET_STREAM / Session からの STOP_SENDING 指示) を
/// 表す。呼び出し側は読み取りを打ち切る。
pub(super) async fn read_subgroup_payload(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
) -> Result<Option<Bytes>> {
    loop {
        if let Some(payload) = sg_decoder.try_read_payload() {
            return Ok(Some(payload));
        }
        match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await? {
            RegisteredStreamData::Data(data) => sg_decoder.push_bytes(data),
            RegisteredStreamData::End(end) => {
                report_mid_object_fin_if_needed(data_plane, stream_id, &end, &sg_decoder.finish());
                return Ok(None);
            }
            RegisteredStreamData::StoppedBySession => return Ok(None),
        }
    }
}

/// object モードで並べ替える映像 Object
///
/// 受信した Subgroup の Object を、Group ID と Object ID が付いたまま並べ替えバッファへ
/// 渡す。payload と Properties は配送するまで保持する。
#[derive(Debug)]
pub(super) struct ObjectModeVideoObject {
    /// Object の Group ID
    pub(super) group_id: u64,
    /// Group 内の Object ID
    pub(super) object_id: u64,
    /// Object Properties の生バイト (Properties フィールドが無い場合は `None`)
    pub(super) properties_bytes: Option<Vec<u8>>,
    /// Object の payload
    ///
    /// 受信バッファの範囲を共有する。並べ替えのバイト上限はスライス長の合計で数え、
    /// 元の割り当て全体は含まない。
    pub(super) payload: Bytes,
    /// Object を受信した時刻 (受信側の壁時計、Unix epoch マイクロ秒)
    ///
    /// 欠けた Object を待つ期限は、並べ替えへ渡した時刻ではなくこの時刻から数える。
    pub(super) received_at_us: i64,
    /// cmaf の Object を解析した segment 列 (LOC 系の track では `None`)
    ///
    /// object モードの cmaf では、キーフレームを並べ替えに渡す前に payload を demux する
    /// 必要がある。解析結果を配送まで保持し、並べ替え後に sample 単位で流す。
    pub(super) cmaf_segments: Option<Vec<CmafObjectSegment>>,
}

/// 並べ替えの判断に使う映像 Object の種別
///
/// キーフレームの判定は復号と録画と同じ規則 ([`is_video_keyframe`]) を使い、Prior Object ID
/// Gap は Object Properties から読む (Property が無ければ 0)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VideoReorderMetadata {
    /// キーフレームかどうか
    pub(super) is_key_frame: bool,
    /// Prior Object ID Gap (draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap))
    pub(super) prior_object_id_gap: u64,
}

impl VideoReorderMetadata {
    /// Object Properties から読む
    ///
    /// 書式違反は「キーフレームでない」「Gap 0」に潰さず、呼び出し側が
    /// [`video_delivery_on_properties_error`] で扱う。
    pub(super) fn from_properties(
        properties_bytes: Option<&[u8]>,
        track_video_config: Option<&[u8]>,
    ) -> ExtractResult<Self> {
        let video_config = extract_video_config(properties_bytes)?;
        let video_config = video_config.as_deref().or(track_video_config);
        Ok(Self {
            is_key_frame: is_video_keyframe(properties_bytes, video_config)?,
            prior_object_id_gap: prior_object_id_gap_of(properties_bytes)?,
        })
    }
}

/// 映像 Object の配送に使う購読の状態
///
/// live の Subgroup stream、FETCH 応答 stream、object モードの配送が共有する。stream task
/// ごとに借用で渡す。並べ替えと復号器は [`ObjectModeVideo`] が共有する。
pub(super) struct VideoObjectDelivery<'a> {
    /// 映像の復号順の判定 (購読で共有する)
    pub(super) video_decode_order: &'a std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// 映像の購読境界と送出順の判定 (購読で共有する)
    pub(super) video_delivery_order: &'a std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// 復号済みフレームの送り先
    pub(super) sink: &'a FrameSink<'a>,
    /// 録画先 (`--mp4` 指定時のみ)
    pub(super) recorder: Option<&'a RecorderSender>,
    /// track ごとに最後に受信した Object の位置
    pub(super) last_received_locations: &'a std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// 書式違反によるセッション終了を依頼するチャネル
    pub(super) termination_tx: &'a tokio::sync::mpsc::Sender<SessionError>,
    /// Track Property で運ばれた LOC の Video Config (Object Property が無いときの補完)
    pub(super) track_video_config: Option<&'a [u8]>,
}

/// group モードの Subgroup stream で映像 Object を配送するときに使う購読の状態
///
/// [`VideoObjectDelivery`] に Group の切り替え gate を加えたものである。gate は live の
/// Subgroup stream だけで使うため、FETCH 応答と object モードは [`VideoObjectDelivery`] を
/// そのまま受け取る。
pub(super) struct VideoStreamContext<'a> {
    /// Object の配送経路
    pub(super) delivery: VideoObjectDelivery<'a>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    pub(super) group_switch: &'a GroupSwitchHandle,
    /// LOCMAF の映像 track の受信状態 (loc packaging の track は `None`)
    pub(super) locmaf: Option<LocmafStreamState<'a>>,
    /// cmaf の映像 track の受信状態 (cmaf packaging の track は `None`)
    pub(super) cmaf: Option<CmafStreamState<'a>>,
}

/// live の Subgroup ストリームで使う LOCMAF の track 情報
pub(super) struct LocmafStreamState<'a> {
    /// 初期化済みの demuxer と sample entry を持つ track
    pub(super) track: &'a Arc<CmafTrack>,
    /// 対応外になったことを共有する状態
    pub(super) unsupported: &'a crate::locmaf::LocmafUnsupportedTrack,
    /// 保護された track を復号する状態 (鍵が無ければ `None`)
    pub(super) decryption: Option<&'a CencDecryption>,
}

/// live の Subgroup ストリームで使う cmaf の track 情報
pub(super) struct CmafStreamState<'a> {
    /// 初期化済みの demuxer と sample entry を持つ track
    pub(super) track: &'a Arc<CmafTrack>,
    /// 対応外になったことを共有する状態
    pub(super) unsupported: &'a crate::locmaf::LocmafUnsupportedTrack,
    /// prft の対応を共有する状態
    pub(super) prft: &'a CmafPrftState,
    /// 保護された track を復号する状態 (鍵が無ければ `None`)
    pub(super) decryption: Option<&'a CencDecryption>,
}

/// object モードの cmaf 映像 track の状態
///
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) の `object` モードでは、1 Group の
/// 各 Object が Object ID と等しい Subgroup ID の独立した Subgroup で届く。並べ替えは
/// [`ObjectModeVideo`] が担い、cmaf の Object は demux して sample 単位で
/// [`deliver_video_samples`] へ流す。
pub(super) struct ObjectModeCmaf {
    /// CMAF Header から作った track
    pub(super) track: std::sync::Arc<CmafTrack>,
    /// 対応外になったことを共有する状態
    pub(super) unsupported: std::sync::Arc<crate::locmaf::LocmafUnsupportedTrack>,
    /// prft の対応を共有する状態
    pub(super) prft: std::sync::Arc<CmafPrftState>,
    /// 保護された track を復号する状態 (鍵が無ければ `None`)
    pub(super) decryption: Option<std::sync::Arc<CencDecryption>>,
}

/// object モードの映像 Object の並べ替えと復号器の共有状態
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) と
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) の `object` モードでは、
/// 1 Group が複数の Subgroup stream に分かれて届く。Group 内の到着順の入れ替わりを
/// [`VideoObjectReorderBuffer`] で短い期限の中で回復し、購読で 1 つの復号器へ直列に流す。
/// キーフレームと、直前から連続する delta は待たずに渡し、欠けは最初に保留した Object の
/// 受信から 20 ms (32 個 / 4 MiB) までだけ待つ。間に合わなかった delta は参照不明として
/// 捨て、次のキーフレームから復号を再開する。Group モードでは使わない。
///
/// 復号器を stream ごとに作ると、Group 内の複数 Subgroup の Object を同じ参照の連鎖で
/// 復号できず、delta の参照フレームが失われる。そのため購読で 1 つだけ作り、映像の FETCH
/// 応答もこの復号器で復号する ([`ObjectModeVideo::deliver_fetched_object`])。
///
/// 保留の期限は次の受信 (ライブの Object と FETCH 応答の Object) の時点で確定する。期限を
/// 過ぎた保留は復号へ渡さずに捨てるだけであり、確定がタイマーより遅れても、どの Object を
/// 復号するかは変わらない (次の受信は最初に期限を確かめる)。保留はその間も件数と
/// バイト数の上限の中に収まる。
///
/// 並べ替えで捨てた Object は録画しない。参照する Object が揃わない delta であり、録画に
/// 残しても復号できない。
pub(super) struct ObjectModeVideo {
    /// カタログが通知した stream mapping
    pub(super) mapping: StreamMapping,
    /// 並べ替えバッファと復号器
    ///
    /// 復号器を排他的に借りる `deliver_video_object` を保持したまま呼ぶため、stream task 間で
    /// 直列化する。actor にすると Object ごとに往復が増え、受信側の backpressure と
    /// 終了処理が複雑になるため Mutex を使う。ロックの保持は 1 Object の配送に限られる。
    pub(super) state: tokio::sync::Mutex<ObjectModeVideoState>,
    /// cmaf packaging の Object を sample 単位で配送する状態 (それ以外では `None`)
    pub(super) cmaf: Option<ObjectModeCmaf>,
}

/// [`ObjectModeVideo`] がロックで保護する状態
pub(super) struct ObjectModeVideoState {
    /// Group ごとの Object ID 順の並べ替えバッファ
    pub(super) reorder: VideoObjectReorderBuffer<ObjectModeVideoObject>,
    /// 購読で共有する映像の復号器
    ///
    /// 再生しない場合と、復号器を生成できなかった場合は `None`。
    pub(super) decoder: Option<decoder::VideoDecoder>,
}

/// object モードの cmaf Object を解析し、cmaf の chunk 列を返す
///
/// cmaf の Object は互いに独立であり、Object ごとに demux できる
/// (draft-ietf-moq-cmsf-02 §3.3 (Object Packaging))。対応外の composition time offset を
/// 検出した場合は track を対応外にして録画器へ伝え、`None` を返す。
fn parse_object_mode_cmaf_object(
    cmaf: &ObjectModeCmaf,
    group_id: u64,
    object_id: u64,
    payload: &Bytes,
    delivery: &VideoObjectDelivery<'_>,
) -> Option<Vec<CmafObjectSegment>> {
    if cmaf.unsupported.is_marked() {
        return None;
    }
    let mut receiver = CmafObjectReceiver::new(std::sync::Arc::clone(&cmaf.track));
    match receiver.accept_object_bytes(object_id, payload) {
        CmafObjectOutcome::Segments(segments) => Some(segments),
        CmafObjectOutcome::Dropped => None,
        CmafObjectOutcome::UnsupportedCompositionOffset => {
            if cmaf.unsupported.mark() {
                tracing::error!(
                    "The cmaf video track uses non-zero composition time offsets, which this subscriber does not support; discarding the track (group={}, object={})",
                    group_id,
                    object_id
                );
                if let Some(recorder) = delivery.recorder {
                    recorder.abandon_video();
                }
            }
            None
        }
    }
}

/// object モードの cmaf Object を sample 単位の配送経路へ流す
///
/// 組ごとに保持している Event Message も取り出し、[`deliver_video_samples`] へ渡す。
/// ログは並べ替え後の配送順で、Object の配送が確定した後に出す。
async fn deliver_cmaf_object_mode_samples(
    cmaf: &ObjectModeCmaf,
    location: Location,
    properties_bytes: Option<&[u8]>,
    mut segments: Vec<CmafObjectSegment>,
    video_decoder: Option<&mut decoder::VideoDecoder>,
    delivery: &VideoObjectDelivery<'_>,
) -> VideoDelivery {
    if cmaf.unsupported.is_marked() {
        return VideoDelivery::Delivered(0);
    }
    cmaf.prft.apply(&mut segments, cmaf.track.timescale());
    let mut event_messages = Vec::new();
    let mut samples = Vec::new();
    for segment in segments {
        event_messages.extend(segment.event_messages);
        samples.extend(segment.samples);
    }
    deliver_video_samples(
        location,
        properties_bytes,
        &samples,
        &event_messages,
        CmafVideoTrack {
            track: cmaf.track.as_ref(),
            decryption: cmaf.decryption.as_deref(),
        },
        video_decoder,
        delivery,
    )
    .await
}

impl ObjectModeVideo {
    /// stream mapping と映像の設定から作る
    ///
    /// `object` モードで再生する場合は、購読で共有する復号器をここで 1 つ作る。
    /// 復号器を生成できない場合は警告を残して復号なしで動く (録画は続く)。起動時の
    /// 復号器の確認 (`run`) が再生時にエラーにするため、通常はここで失敗しない。
    pub(super) fn new(
        mapping: StreamMapping,
        playback: bool,
        codec: Option<&str>,
        cmaf: Option<ObjectModeCmaf>,
    ) -> Self {
        let decoder = if mapping == StreamMapping::Object && playback {
            match codec {
                Some(codec) => match decoder::build_video_decoder(codec) {
                    Ok(decoder) => Some(decoder),
                    Err(e) => {
                        tracing::warn!(
                            "Failed to create the shared video decoder for object stream mapping; \
                             continuing without video playback: {e}"
                        );
                        None
                    }
                },
                None => None,
            }
        } else {
            None
        };
        Self {
            mapping,
            state: tokio::sync::Mutex::new(ObjectModeVideoState {
                reorder: VideoObjectReorderBuffer::new(),
                decoder,
            }),
            cmaf,
        }
    }

    /// object モードかどうか
    pub(super) fn is_object_mode(&self) -> bool {
        self.mapping == StreamMapping::Object
    }

    /// session 移行の直前に並べ替えの状態を捨てる
    ///
    /// 旧 session の Object を配送すると、新しい session の復号順の判定を古い位置で
    /// 汚すためである。復号器は同じコーデックを続けて復号できるため残す。
    pub(super) async fn reset(&self) {
        self.state.lock().await.reorder.reset();
    }

    /// ライブの Object を並べ替えへ追加し、復号へ渡してよい Object を順に流す
    ///
    /// 戻り値は配送の結果である。`MalformedTrack` / `Terminated` は呼び出し側が読み取りを
    /// 打ち切る必要がある。
    pub(super) async fn deliver_object(
        &self,
        object: ObjectModeVideoObject,
        delivery: &VideoObjectDelivery<'_>,
    ) -> VideoDelivery {
        let mut object = object;
        let mut cmaf_segments = None;
        let metadata = if let Some(cmaf) = self.cmaf.as_ref() {
            // cmaf の Object は LOC の Object Properties でキーフレームを通知しないため、
            // Object を demux して先頭 sample がキーフレームかを調べる。解析結果は
            // 並べ替え後の配送まで保持する。
            let Some(segments) = parse_object_mode_cmaf_object(
                cmaf,
                object.group_id,
                object.object_id,
                &object.payload,
                delivery,
            ) else {
                // 配送しない Object も移行後の再開位置は進める
                record_last_location(
                    delivery.last_received_locations,
                    TrackKind::Video,
                    Location {
                        group_id: object.group_id,
                        object_id: object.object_id,
                    },
                );
                return VideoDelivery::Delivered(0);
            };
            let is_key_frame = segments
                .first()
                .and_then(|segment| segment.samples.first())
                .is_some_and(|sample| sample.keyframe);
            let prior_object_id_gap =
                match prior_object_id_gap_of(object.properties_bytes.as_deref()) {
                    Ok(gap) => gap,
                    Err(e) => {
                        return video_delivery_on_properties_error(delivery.termination_tx, &e);
                    }
                };
            cmaf_segments = Some(segments);
            VideoReorderMetadata {
                is_key_frame,
                prior_object_id_gap,
            }
        } else {
            // キーフレームと Gap を読めない Object は並べ替えへ入れない (書式違反は録画と
            // 復号の経路と同じ扱いにする)
            match VideoReorderMetadata::from_properties(
                object.properties_bytes.as_deref(),
                delivery.track_video_config,
            ) {
                Ok(metadata) => metadata,
                Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
            }
        };
        object.cmaf_segments = cmaf_segments;
        // 並べ替えと配送を同じロックで直列化する。配送中に別の stream task が Object を
        // 追加しても、渡す順序が崩れない
        let mut state = self.state.lock().await;
        let bytes = object
            .payload
            .len()
            .saturating_add(object.properties_bytes.as_ref().map_or(0, Vec::len));
        let result = state.reorder.push(
            VideoObjectToReorder {
                group_id: object.group_id,
                object_id: object.object_id,
                is_key_frame: metadata.is_key_frame,
                prior_object_id_gap: metadata.prior_object_id_gap,
                bytes,
                received_at_us: object.received_at_us,
                value: object,
            },
            crate::wall_clock_us(),
        );
        self.release(&mut state, result, delivery, 0).await
    }

    /// 映像の FETCH 応答の Object を、ライブと同じ復号器で復号する
    ///
    /// FETCH 応答は Object ID 順に届く (draft-ietf-moq-transport-23 §2.3 / §11.4)。FETCH で
    /// 渡した位置をライブの起点として記録し
    /// ([`VideoObjectReorderBuffer::observe_fill`])、ライブの delta が FETCH の続きから
    /// 復号できるようにする。FETCH より先に届いたライブの delta は、FETCH で参照が揃った
    /// 時点で FETCH の Object の後に渡す。復号してよいかの最終判定は、ライブと同じく
    /// 復号順の判定 ([`VideoDecodeOrder`]) が行う。
    pub(super) async fn deliver_fetched_object(
        &self,
        group_id: u64,
        object_id: u64,
        properties_bytes: Option<&[u8]>,
        payload: &Bytes,
        delivery: &VideoObjectDelivery<'_>,
    ) -> VideoDelivery {
        let mut cmaf_segments = None;
        let metadata = if let Some(cmaf) = self.cmaf.as_ref() {
            let segments =
                parse_object_mode_cmaf_object(cmaf, group_id, object_id, payload, delivery);
            let is_key_frame = segments
                .as_ref()
                .and_then(|segments| segments.first())
                .and_then(|segment| segment.samples.first())
                .is_some_and(|sample| sample.keyframe);
            let prior_object_id_gap = match prior_object_id_gap_of(properties_bytes) {
                Ok(gap) => gap,
                Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
            };
            cmaf_segments = segments;
            VideoReorderMetadata {
                is_key_frame,
                prior_object_id_gap,
            }
        } else {
            match VideoReorderMetadata::from_properties(
                properties_bytes,
                delivery.track_video_config,
            ) {
                Ok(metadata) => metadata,
                Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
            }
        };
        let mut state = self.state.lock().await;
        let result = state.reorder.observe_fill(
            group_id,
            object_id,
            metadata.is_key_frame,
            metadata.prior_object_id_gap,
            crate::wall_clock_us(),
        );
        let frames = if let Some(cmaf) = self.cmaf.as_ref() {
            match cmaf_segments {
                Some(segments) => {
                    match deliver_cmaf_object_mode_samples(
                        cmaf,
                        Location {
                            group_id,
                            object_id,
                        },
                        properties_bytes,
                        segments,
                        state.decoder.as_mut(),
                        delivery,
                    )
                    .await
                    {
                        VideoDelivery::Delivered(frames) => frames,
                        other => return other,
                    }
                }
                None => 0,
            }
        } else {
            match deliver_video_object(
                group_id,
                object_id,
                properties_bytes,
                payload,
                state.decoder.as_mut(),
                delivery,
            )
            .await
            {
                VideoDelivery::Delivered(frames) => frames,
                other => return other,
            }
        };
        self.release(&mut state, result, delivery, frames).await
    }

    /// 並べ替えの結果を配送する
    ///
    /// 渡してよい Object は順に復号する。捨てた Object は復号も録画もしない。どちらも
    /// 移行後の再購読に使う位置は進める (捨てた Object を移行先から取り直しても、同じ理由で
    /// 捨てることになるため)。`frames` はそれまでに復号したフレーム数である。
    pub(super) async fn release(
        &self,
        state: &mut ObjectModeVideoState,
        result: VideoObjectReorderResult<ObjectModeVideoObject>,
        delivery: &VideoObjectDelivery<'_>,
        mut frames: u64,
    ) -> VideoDelivery {
        for object in &result.dropped {
            record_last_location(
                delivery.last_received_locations,
                TrackKind::Video,
                Location {
                    group_id: object.group_id,
                    object_id: object.object_id,
                },
            );
            // 到着順の入れ替わりや欠落では毎 Object で起きうるため debug に留める
            match object.reason {
                VideoObjectSkipReason::Stale => tracing::debug!(
                    "Dropping a stale or duplicated object mode video object (group={}, object={})",
                    object.group_id,
                    object.object_id,
                ),
                VideoObjectSkipReason::MissingReference => tracing::debug!(
                    "Dropping an object mode video object whose reference did not arrive in time (group={}, object={})",
                    object.group_id,
                    object.object_id,
                ),
            }
        }
        for object in result.ready {
            let group_id = object.group_id;
            let object_id = object.object_id;
            // 移行後の再購読に使う位置は、復号順の判定より前に記録する (購読の境界以下でも
            // 受信済みとして再開位置を進める。既存の group モードと同じ規則)
            record_last_location(
                delivery.last_received_locations,
                TrackKind::Video,
                Location {
                    group_id,
                    object_id,
                },
            );
            let mut value = object.value;
            let cmaf_segments = value.cmaf_segments.take();
            let result = if let Some(segments) = cmaf_segments {
                match self.cmaf.as_ref() {
                    Some(cmaf) => {
                        deliver_cmaf_object_mode_samples(
                            cmaf,
                            Location {
                                group_id,
                                object_id,
                            },
                            value.properties_bytes.as_deref(),
                            segments,
                            state.decoder.as_mut(),
                            delivery,
                        )
                        .await
                    }
                    // cmaf の segment を持つ Object は cmaf の状態があるときだけ作られる
                    None => VideoDelivery::Delivered(0),
                }
            } else {
                deliver_video_object(
                    group_id,
                    object_id,
                    value.properties_bytes.as_deref(),
                    &value.payload,
                    state.decoder.as_mut(),
                    delivery,
                )
                .await
            };
            match result {
                VideoDelivery::Delivered(delivered) => frames += delivered,
                other => return other,
            }
        }
        VideoDelivery::Delivered(frames)
    }
}

/// cmaf 音声の `streamMapping=object` で受信した Object の並べ替え状態
///
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): `object` モードでは 1 Group の各 Object が
/// Object ID と等しい Subgroup ID の独立した Subgroup で届く。音声 Object は互いに参照せず
/// 独立して復号できるため、映像のキーフレーム待ちではなく、短い期限の中で Object ID 順に
/// 並べ替え、届いた Object を順に配送する。Group の途中から購読して最初の Object が
/// Object 0 でない場合は、欠けた Object を一定時間だけ待ち、揃わなければ届いている Object を
/// Object ID 順に流して再生を止めない。購読 (音声 track) ごとに 1 つを持ち、複数の
/// Subgroup stream task で共有する。
pub(super) struct AudioObjectMode {
    /// 並べ替えの状態
    state: tokio::sync::Mutex<AudioObjectReorderBuffer>,
}

impl std::fmt::Debug for AudioObjectMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioObjectMode").finish_non_exhaustive()
    }
}

impl AudioObjectMode {
    /// 何も受信していない状態を作る
    pub(super) fn new() -> Self {
        Self {
            state: tokio::sync::Mutex::new(AudioObjectReorderBuffer::new()),
        }
    }

    /// session 移行の直前に並べ替えの状態を捨てる
    ///
    /// 旧 session の Object を新しい購読へ持ち越すと、新しい Group の Object を古いとして
    /// 捨ててしまう。保留中の Object は配送せずに捨て、最後に配送した位置はそのまま残す。
    pub(super) async fn reset(&self) {
        self.state.lock().await.reset();
    }

    /// 受信した音声 Object を並べ替え、配送してよい Object を順に流す
    ///
    /// 並べ替えと配送を同じロックで直列化する。複数の Subgroup stream task が同時に
    /// 到着しても、Object ID 順に 1 つの復号器へ流れる。戻り値は配送を継続してよいか
    /// (`false` は送出先が閉じたことを表す)。
    pub(super) async fn push_and_deliver(
        &self,
        object: AudioObjectModeObject,
        context: AudioObjectDelivery<'_>,
    ) -> bool {
        let mut state = self.state.lock().await;
        let result = state.push(object, crate::wall_clock_us());
        for dropped in result.dropped {
            record_last_location(
                context.last_received_locations,
                TrackKind::Audio,
                Location {
                    group_id: dropped.group_id,
                    object_id: dropped.object_id,
                },
            );
            tracing::debug!(
                "Dropping a stale or duplicated object mode audio object (group={}, object={})",
                dropped.group_id,
                dropped.object_id,
            );
        }
        if result.ready.is_empty() {
            return true;
        }
        let Some(track) = context.setup.init() else {
            return true;
        };
        // 復号器は購読で 1 つを共有する。並べ替えのロックを保持したまま取得し、配送の順序を
        // 保つ。確保の順序は常に並べ替え → 復号器であり、逆順の経路は無い。
        let mut decoder = match context.audio_decoder {
            Some(decoder) => Some(decoder.lock().await),
            None => None,
        };
        let prft = context
            .setup
            .prft()
            .map(|state| state.as_ref())
            .expect("the cmaf audio track carries the prft state");
        for object in result.ready {
            let location = Location {
                group_id: object.group_id,
                object_id: object.object_id,
            };
            record_last_location(context.last_received_locations, TrackKind::Audio, location);
            // cmaf の Object は互いに独立であり、Object ごとに demux できる
            // (draft-ietf-moq-cmsf-02 §3.3 (Object Packaging))。
            let mut receiver = CmafObjectReceiver::new(std::sync::Arc::clone(track));
            let delivered = deliver_cmaf_audio_object(
                location,
                &object.payload,
                CmafAudioReceiver {
                    receiver: &mut receiver,
                    unsupported: context.setup.unsupported.as_deref(),
                    prft,
                    decryption: context.setup.decryption(),
                },
                context.delivery,
                decoder.as_deref_mut(),
            )
            .await;
            if !delivered {
                return false;
            }
        }
        true
    }
}

/// object モードの音声 Object
pub(super) struct AudioObjectModeObject {
    /// Object の Group ID
    pub(super) group_id: u64,
    /// Group 内の Object ID
    pub(super) object_id: u64,
    /// cmaf の Object payload (moof + mdat の列)
    ///
    /// 受信バッファの範囲を共有する。並べ替えのバイト上限はスライス長の合計で数え、
    /// 元の割り当て全体は含まない。
    pub(super) payload: Bytes,
    /// Object を受信した時刻 (受信側の壁時計、Unix epoch マイクロ秒)
    pub(super) received_at_us: i64,
}

/// audio Object を配送するときに使う購読の状態
pub(super) struct AudioObjectDelivery<'a> {
    /// 購読した音声 track の packaging と CMAF Header の情報
    pub(super) setup: &'a MediaTrackSetup,
    /// 音声 Object の配送経路
    pub(super) delivery: &'a AudioDelivery<'a>,
    /// 購読で共有する音声デコーダ
    pub(super) audio_decoder: Option<&'a std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// track ごとに最後に受信した Object の位置
    pub(super) last_received_locations: &'a std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
}

/// 音声 Object の並べ替え結果
struct AudioObjectReorderResult {
    /// 配送してよい Object (配送順)
    ready: Vec<AudioObjectModeObject>,
    /// 配送せずに捨てた Object
    dropped: Vec<DroppedAudioObject>,
}

struct DroppedAudioObject {
    group_id: u64,
    object_id: u64,
}

/// 音声 Object の並べ替えバッファ
///
/// 映像の [`VideoObjectReorderBuffer`] と違い、音声 Object はすべて独立して復号できる。
/// そのため欠けた Object を待つ期限までに揃わなかった保留は、参照不明として捨てず、
/// 届いている Object を Object ID 順に流す。Group が切り替わったときも旧 Group の保留を
/// 捨てずに先に流し、そのあとで新しい Group を始める。
struct AudioObjectReorderBuffer {
    /// 現在の Group。まだ何も受信していなければ `None`
    group_id: Option<u64>,
    /// 現在の Group で最後に配送した Object ID。まだ配送していなければ `None`
    last_released_id: Option<u64>,
    /// 保留中の Object (現在の Group のもの、Object ID 順)
    pending: BTreeMap<u64, PendingAudioObject>,
    /// 保留中の Object の payload 長の和
    pending_bytes: usize,
    /// 保留の期限 (受信側の壁時計、Unix epoch マイクロ秒)
    deadline_us: Option<i64>,
}

struct PendingAudioObject {
    bytes: usize,
    value: AudioObjectModeObject,
}

/// 欠けた Object を待つ期限 (マイクロ秒)
const AUDIO_OBJECT_REORDER_MAX_WAIT_US: i64 = 20_000;
/// 保留する Object 数の上限
const AUDIO_OBJECT_REORDER_MAX_PENDING: usize = 32;
/// 保留する payload の上限 (bytes)
///
/// `payload.len()` の合計で数える。`Bytes` が共有する元の割り当ては含まない。
const AUDIO_OBJECT_REORDER_MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;

impl AudioObjectReorderBuffer {
    fn new() -> Self {
        Self {
            group_id: None,
            last_released_id: None,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            deadline_us: None,
        }
    }

    fn reset(&mut self) {
        self.group_id = None;
        self.last_released_id = None;
        self.pending.clear();
        self.pending_bytes = 0;
        self.deadline_us = None;
    }

    fn push(&mut self, object: AudioObjectModeObject, now_us: i64) -> AudioObjectReorderResult {
        let mut result = AudioObjectReorderResult {
            ready: Vec::new(),
            dropped: Vec::new(),
        };
        self.expire(now_us, &mut result);
        let group_id = object.group_id;
        let object_id = object.object_id;
        if let Some(current_group) = self.group_id {
            if group_id < current_group {
                result.dropped.push(DroppedAudioObject {
                    group_id,
                    object_id,
                });
                return result;
            }
            if group_id > current_group {
                // 旧 Group はもう増えないため、保留を Object ID 順に流してから切り替える
                self.flush_pending(&mut result);
                self.group_id = Some(group_id);
                self.last_released_id = None;
                self.deadline_us = None;
            }
        } else {
            self.group_id = Some(group_id);
        }
        if self.last_released_id.is_some_and(|last| object_id <= last)
            || self.pending.contains_key(&object_id)
        {
            result.dropped.push(DroppedAudioObject {
                group_id,
                object_id,
            });
            return result;
        }
        let ready_now = match self.last_released_id {
            Some(last) => object_id == last.saturating_add(1),
            // 購読開始直後は Object 0 だけを Group の先頭として待たずに流す。Object 0 が無い
            // 途中参加では、届いた Object を期限まで保留してから Object ID 順に流す
            None => object_id == 0,
        };
        if ready_now {
            self.last_released_id = Some(object_id);
            result.ready.push(object);
            self.drain_contiguous(&mut result);
            return result;
        }
        let bytes = object.payload.len();
        let deadline_us = object
            .received_at_us
            .saturating_add(AUDIO_OBJECT_REORDER_MAX_WAIT_US);
        self.pending.insert(
            object_id,
            PendingAudioObject {
                bytes,
                value: object,
            },
        );
        self.pending_bytes = self.pending_bytes.saturating_add(bytes);
        self.deadline_us = Some(
            self.deadline_us
                .map_or(deadline_us, |current| current.min(deadline_us)),
        );
        if self.pending.len() > AUDIO_OBJECT_REORDER_MAX_PENDING
            || self.pending_bytes > AUDIO_OBJECT_REORDER_MAX_PENDING_BYTES
        {
            // 上限を超えたら、届いている Object を Object ID 順に流して詰まりを解消する
            self.flush_pending(&mut result);
        }
        result
    }

    fn expire(&mut self, now_us: i64, result: &mut AudioObjectReorderResult) {
        if self
            .deadline_us
            .is_some_and(|deadline_us| now_us >= deadline_us)
        {
            self.flush_pending(result);
        }
    }

    fn flush_pending(&mut self, result: &mut AudioObjectReorderResult) {
        let pending = core::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        self.deadline_us = None;
        for (object_id, entry) in pending {
            self.last_released_id = Some(object_id);
            result.ready.push(entry.value);
        }
    }

    fn drain_contiguous(&mut self, result: &mut AudioObjectReorderResult) {
        while let Some(last) = self.last_released_id {
            let next = last.saturating_add(1);
            let Some(entry) = self.pending.remove(&next) else {
                break;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(entry.bytes);
            self.last_released_id = Some(next);
            result.ready.push(entry.value);
        }
        if self.pending.is_empty() {
            self.deadline_us = None;
        }
    }
}

/// object モードの 1 本の Subgroup ストリームから音声 Object を取り出して配送する
///
/// Subgroup ストリームの Object はすべて同じ Group に属する
/// (draft-ietf-moq-transport-23 §2.2 (Subgroups))。publisher は `object` モードで 1 Object を
/// 1 Subgroup に載せるが、この関数は 1 本に複数の Object が載る場合も受け付ける。
/// 並べ替えと配送の直列化は [`AudioObjectMode`] が担う。
pub(super) async fn decode_audio_object_mode_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
    audio_decoder: Option<&std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    context: &AudioSubgroupContext<'_>,
) -> u64 {
    let header = context.header;
    let Some(setup) = context
        .audio
        .as_ref()
        .filter(|setup| setup.is_audio_object_mode())
    else {
        return 0;
    };
    let Some(object_mode) = setup.audio_object_mode() else {
        return 0;
    };
    let mut objects: u64 = 0;
    loop {
        let (object, deliver) = match read_subgroup_object(
            stream,
            data_plane,
            stream_id,
            sg_decoder,
            context.delivery.termination_tx,
        )
        .await
        {
            SubgroupObjectRead::Object { object, deliver } => (object, deliver),
            SubgroupObjectRead::Ended => return objects,
            SubgroupObjectRead::DecodeFailed(e) => {
                tracing::warn!("Failed to decode audio object: {e}");
                return objects;
            }
            SubgroupObjectRead::RegisterFailed(e) => {
                tracing::warn!("Failed to register audio object: {e}");
                return objects;
            }
            SubgroupObjectRead::ReadFailed(e) => {
                log_failure(
                    format_args!("Failed to read audio object: {e}"),
                    is_transport_session_end(&e),
                );
                return objects;
            }
        };
        if object.payload_length == 0 {
            continue;
        }
        let payload = match read_subgroup_payload(stream, data_plane, stream_id, sg_decoder).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return objects,
            Err(e) => {
                log_failure(
                    format_args!("Failed to read audio payload: {e}"),
                    is_transport_session_end(&e),
                );
                return objects;
            }
        };
        if !deliver {
            continue;
        }
        let object = AudioObjectModeObject {
            group_id: header.group_id,
            object_id: object.object_id,
            payload,
            received_at_us: crate::wall_clock_us(),
        };
        if !object_mode
            .push_and_deliver(
                object,
                AudioObjectDelivery {
                    setup,
                    delivery: context.delivery,
                    audio_decoder,
                    last_received_locations: context.last_received_locations,
                },
            )
            .await
        {
            return objects;
        }
        objects += 1;
    }
}

/// object モードの 1 本の Subgroup ストリームから映像 Object を取り出して配送する
///
/// Subgroup ストリームの Object はすべて同じ Group に属する
/// (draft-ietf-moq-transport-23 §2.2 (Subgroups))。publisher は `object` モードで 1 Object を
/// 1 Subgroup に載せるが、この関数は 1 本に複数の Object が載る場合も受け付ける。
/// 並べ替えと復号器の共有は [`ObjectModeVideo`] が担う。
pub(super) async fn decode_object_mode_video_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    group_id: u64,
    sg_decoder: &mut SubgroupStreamDecoder,
    object_mode_video: &ObjectModeVideo,
    delivery: &VideoObjectDelivery<'_>,
) -> u64 {
    let mut frames: u64 = 0;
    loop {
        let Some((object, deliver)) = read_next_video_object(
            stream,
            data_plane,
            stream_id,
            sg_decoder,
            delivery.termination_tx,
        )
        .await
        else {
            return frames;
        };
        if object.payload_length == 0 {
            continue;
        }
        // 配送しない Object でも payload は wire 上に存在するため読み出して消費する
        let payload = match read_subgroup_payload(stream, data_plane, stream_id, sg_decoder).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return frames,
            Err(e) => {
                log_failure(
                    format_args!("Failed to read object payload: {e}"),
                    is_transport_session_end(&e),
                );
                return frames;
            }
        };
        if !deliver {
            continue;
        }
        let result = object_mode_video
            .deliver_object(
                ObjectModeVideoObject {
                    group_id,
                    object_id: object.object_id,
                    properties_bytes: object.properties_bytes.clone(),
                    payload,
                    received_at_us: crate::wall_clock_us(),
                    cmaf_segments: None,
                },
                delivery,
            )
            .await;
        match result {
            VideoDelivery::Delivered(delivered) => frames += delivered,
            VideoDelivery::MalformedTrack | VideoDelivery::Terminated => return frames,
        }
    }
}

/// 1 本の Subgroup ストリームから映像 Object を取り出して復号する
///
/// `group_id` は Subgroup ヘッダの Group ID である。Subgroup ストリームの Object はすべて
/// 同じ Group に属する (draft-ietf-moq-transport-23 §2.2 (Subgroups)) ため、Object ごとに
/// 読む必要はない。
/// `context` の `video_decode_order` は購読で共有する復号順の判定である。復号の直前に
/// 通し、復号してよい Object だけを decoder へ渡す。
/// `context` の `video_delivery_order` は購読で共有する購読境界の判定である。復号の後、
/// `frame_tx` への送出前に通す。
/// `context.group_switch` は購読で共有する Group の切り替え gate である。前の Group の
/// stream が開いている間は、この Object を payload ごと保持したまま待ち、解除後に同じ
/// decoder で復号する。保留中は「最後に受信した位置」を記録しない (移行で保留を捨てた
/// ときに、新しい購読の Location Filter がその位置から取り直せるようにするため)。
pub(super) async fn decode_video_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    group_id: u64,
    sg_decoder: &mut SubgroupStreamDecoder,
    mut video_decoder: Option<&mut decoder::VideoDecoder>,
    context: &VideoStreamContext<'_>,
) -> u64 {
    let delivery = &context.delivery;
    // LOCMAF の track では 1 本の Subgroup stream が 1 group を運ぶため、group の再構成状態を
    // stream task に 1 つだけ持つ (draft-einarsson-moq-locmaf-02 §3)
    let mut locmaf_receiver = context
        .locmaf
        .as_ref()
        .map(|state| LocmafGroupReceiver::new(std::sync::Arc::clone(state.track)));
    // cmaf の Object は moof + mdat そのものであり、Object 間の参照状態を持たない。
    // 初期化済みの demuxer だけを stream task に 1 つ持つ
    let mut cmaf_receiver = context
        .cmaf
        .as_ref()
        .map(|state| CmafObjectReceiver::new(std::sync::Arc::clone(state.track)));
    let mut frames: u64 = 0;
    loop {
        let Some((object, deliver)) = read_next_video_object(
            stream,
            data_plane,
            stream_id,
            sg_decoder,
            delivery.termination_tx,
        )
        .await
        else {
            return frames;
        };
        if object.payload_length == 0 {
            // payload を持たない Object は Object Status であり、delta の参照連鎖を
            // 途切れさせる。LOCMAF では次の full chunk または rawBoxes Object から再開する
            if let Some(receiver) = locmaf_receiver.as_mut() {
                receiver.reset();
            }
            continue;
        }
        // `FilteredOut` / `Discarded` の Object でも payload は wire 上に存在するため
        // 読み出して消費する。残すと次の `try_decode_object` が ProtocolViolation になる。
        let payload = match read_subgroup_payload(stream, data_plane, stream_id, sg_decoder).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return frames,
            Err(e) => {
                log_failure(
                    format_args!("Failed to read object payload: {e}"),
                    is_transport_session_end(&e),
                );
                return frames;
            }
        };
        // 配送しない Object (`FilteredOut` / `Discarded`) は Properties を解釈しない。
        // 書式違反の検出は配送する Object に限る (フィルタ済みの Object まで
        // セッションを閉じる理由にするのは本 example の用途に対して過剰なため)。
        if !deliver {
            // 配送しない Object も LOCMAF では delta の参照連鎖に含まれるため、状態を捨てて
            // 次の full chunk または rawBoxes Object から再開する (§3)
            if let Some(receiver) = locmaf_receiver.as_mut() {
                receiver.reset();
            }
            continue;
        }
        // 移行後の再購読で使う「最後に受信した位置」を記録する。配送しない Object や
        // payload を持たない Object は再開位置として意味が無いため記録しない。再生する
        // 場合は保留の解除を待ってから記録する (保留を捨てた移行で、新しい購読の
        // Location Filter がその位置から取り直せるようにするため)
        if video_decoder.is_some() {
            wait_until_video_deliverable(
                context.group_switch,
                group_id,
                object.object_id,
                delivery.last_received_locations,
            )
            .await;
        } else {
            record_last_location(
                delivery.last_received_locations,
                TrackKind::Video,
                Location {
                    group_id,
                    object_id: object.object_id,
                },
            );
        }
        // 配送は live の Subgroup stream と FETCH 応答 stream で同じ関数を通す。locmaf の
        // track は Object payload が LOCMAF の要素列、cmaf の track は Object payload が
        // moof + mdat であるため、どちらも sample 単位の配送経路へ流す
        let delivered = if let Some(receiver) = locmaf_receiver.as_mut() {
            let locmaf = context
                .locmaf
                .as_ref()
                .expect("the receiver is created from the LOCMAF state");
            deliver_locmaf_video_object(
                Location {
                    group_id,
                    object_id: object.object_id,
                },
                object.properties_bytes.as_deref(),
                &payload,
                LocmafVideoReceiver {
                    receiver,
                    unsupported: locmaf.unsupported,
                    decryption: locmaf.decryption,
                },
                video_decoder.as_deref_mut(),
                delivery,
            )
            .await
        } else if let Some(receiver) = cmaf_receiver.as_mut() {
            let cmaf = context
                .cmaf
                .as_ref()
                .expect("the receiver is created from the cmaf state");
            deliver_cmaf_video_object(
                Location {
                    group_id,
                    object_id: object.object_id,
                },
                object.properties_bytes.as_deref(),
                &payload,
                CmafVideoReceiver {
                    receiver,
                    unsupported: cmaf.unsupported,
                    prft: cmaf.prft,
                    decryption: cmaf.decryption,
                },
                video_decoder.as_deref_mut(),
                delivery,
            )
            .await
        } else {
            deliver_video_object(
                group_id,
                object.object_id,
                object.properties_bytes.as_deref(),
                &payload,
                video_decoder.as_deref_mut(),
                delivery,
            )
            .await
        };
        match delivered {
            VideoDelivery::Delivered(frames_delivered) => frames += frames_delivered,
            VideoDelivery::MalformedTrack | VideoDelivery::Terminated => return frames,
        }
    }
}

/// Group の切り替えの保留が解除されるのを待ち、解除されたら「最後に受信した位置」を記録する
///
/// 前の Group の stream が開いている間は、次の Group の Object を保留する。保留中は、その
/// Object を読んだ stream task が payload を持ったまま待ち、解除後に同じ decoder で復号する
/// (decoder は stream ごとに作られ、1 stream = 1 Group であるため、別の task の decoder で
/// 復号すると参照フレームが無い)。
///
/// 記録は解除の後に行う。保留したまま記録すると、session 移行で保留を捨てたときに、新しい
/// 購読の Location Filter がその位置から取り直せない。
pub(super) async fn wait_until_video_deliverable(
    group_switch: &GroupSwitchHandle,
    group_id: u64,
    object_id: u64,
    last_received_locations: &std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
) {
    group_switch.wait_until_deliver(group_id).await;
    record_last_location(
        last_received_locations,
        TrackKind::Video,
        Location {
            group_id,
            object_id,
        },
    );
}

/// 映像 Object 1 つを配送経路へ流した結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VideoDelivery {
    /// 配送した (復号して送出したフレーム数)。配送しなかった場合も 0 で表す
    Delivered(u64),
    /// LOC Properties が malformed Track を示した (セッション終了は依頼せず、読み取りを打ち切る)
    ///
    /// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1 (Malformed
    /// Tracks) 条件 9 はセッションを閉じず購読 / fetch の cancel を求める。このためセッション
    /// 終了は依頼しない。Session の data plane も同じ Object Properties を decode するが、
    /// FETCH 応答 stream でこの結果になるのは Session が受理した後に LOC の再 decode だけが
    /// malformed Track と判定した場合である。したがって「Session が既に cancel している」
    /// ことは当てにできず、読み取りを打ち切った stream を Session の会計から外す後始末は
    /// 呼び出し側が行う。
    MalformedTrack,
    /// LOC Properties の書式違反によりセッション終了を依頼した (読み取りを打ち切る)
    Terminated,
}

/// Properties の再 decode 失敗を [`VideoDelivery`] の扱いへ写す
///
/// 分類の根拠は [`skip_object_on_properties_error`] を参照。
pub(super) fn video_delivery_on_properties_error(
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
    error: &MessageError,
) -> VideoDelivery {
    if skip_object_on_properties_error(termination_tx, error) {
        VideoDelivery::MalformedTrack
    } else {
        VideoDelivery::Terminated
    }
}

/// 映像 Object 1 つを live と同じ配送経路 (録画 → 復号順の判定 → 復号 → 購読境界の判定 →
/// 送出) へ流す
///
/// live の Subgroup stream と FETCH 応答 stream が共有する。`group_id` は Object が属する
/// Group であり、Subgroup stream ではヘッダの Group ID、FETCH 応答 stream では entry の
/// Group ID を使う。
///
/// `delivery` は購読で共有する復号順・購読境界の判定と、録画・送出の経路をまとめたもので
/// ある。復号順の判定が `Skip` の Object (`Stale` / `MissingReference`) は復号しない
/// (キーフレームから復号を始める規則は [`VideoDecodeOrder`] が持つ)。録画は復号の可否に
/// 関わらず行う。復号順の判定は FETCH 応答でも live と共有するため、live で復号中の
/// Group より古い Group を FETCH で取得した場合、その Object は `Stale` として復号されない
/// (取得した範囲は、live の録画が始まる前に届いた分だけが録画に残る。録画は最初の
/// キーフレームを基準時刻にし、それより前の時刻の Object を破棄するためである)。
///
/// 購読境界の判定も `delivery` が共有する。境界以下の Object は復号はするが `frame_tx` へ
/// 送出しない ([`VideoDeliveryOrder`])。録画は境界の判定より前に行うため、境界以下の
/// Object も録画の対象になる。
pub(super) async fn deliver_video_object(
    group_id: u64,
    object_id: u64,
    properties_bytes: Option<&[u8]>,
    payload: &Bytes,
    video_decoder: Option<&mut decoder::VideoDecoder>,
    delivery: &VideoObjectDelivery<'_>,
) -> VideoDelivery {
    // 表示時刻を決めるために LOC の Timestamp も取り出す
    // (書式違反は配送の有無や処理済みフラグに関わらず毎 Object で検出する)
    let (timestamp_us, timestamp_kind) = match extract_timestamp_timescale(properties_bytes) {
        Ok((timestamp, timescale)) => (
            shiguredo_moqt::loc::timestamp_us(timestamp, timescale),
            shiguredo_moqt::loc::timestamp_kind(timestamp, timescale),
        ),
        Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
    };
    let video_config = match extract_video_config(properties_bytes) {
        // Object Property の Video Config を優先し、無ければ Track Property の値を使う。
        // Shaka Player の LOC パーサも同じ優先順位で両方を読む
        // (draft-ietf-moq-msf-02 §12.2 (Initialization Data))。
        Ok(config) => config.or_else(|| delivery.track_video_config.map(<[u8]>::to_vec)),
        Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
    };
    if let Some(recorder) = delivery.recorder
        && let Err(e) =
            record_video_object(recorder, properties_bytes, video_config.as_deref(), payload)
    {
        return video_delivery_on_properties_error(delivery.termination_tx, &e);
    }
    // 再生しない指定と、表示待ちの超過でデコードをスキップする場合は復号器が無い。
    // 録画だけを行って配送を終える
    let Some(video_decoder) = video_decoder else {
        return VideoDelivery::Delivered(0);
    };
    // キーフレーム判定は録画と同じ規則を使う。PROP_VIDEO_FRAME_MARKING が無い publisher の
    // 映像も復号できるように、PROP_VIDEO_CONFIG の有無で代用する。
    let is_key_frame = match is_video_keyframe(properties_bytes, video_config.as_deref()) {
        Ok(keyframe) => keyframe,
        Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
    };
    // Prior Object ID Gap は Object Properties から読む (Property が無ければ 0)
    let prior_object_id_gap = match prior_object_id_gap_of(properties_bytes) {
        Ok(gap) => gap,
        Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
    };
    // 復号してよい Object か判定する。Group ごとに別の stream で届くため、判定の状態は
    // 購読で共有する (draft-ietf-moq-transport-23 §2.2 (Subgroups))。ロックは判定の
    // 間だけ持ち、復号 (block_in_place) の間は持たない。
    let admission = {
        let mut decode_order = delivery.video_decode_order.lock().await;
        decode_order.admit(&VideoObjectPosition {
            group_id,
            object_id,
            is_key_frame,
            prior_object_id_gap,
        })
    };
    if let VideoObjectAdmission::Skip { reason } = admission {
        // 捨てるのは参照するフレームが無い Object であり、異常ではない。毎 Object で
        // warn を出すとログが埋まるため debug に留める
        tracing::debug!(
            "Skipping video object (group={group_id}, object={object_id}, reason={reason:?})",
        );
        return VideoDelivery::Delivered(0);
    }
    // 復号は購読の境界の判定より前に行う。境界以下の Object も、境界以降のフレームが参照する
    // 可能性があるため復号する (moqt-js の CatchUpGate と同じ扱い)
    let decoded = tokio::task::block_in_place(|| {
        decode_video_frames(payload, video_config.as_deref(), video_decoder)
    });
    // 表示待ちキューの滞留を時間軸の遅延学習へ混ぜないよう、復号の完了時刻を載せる。
    let decoded_us = crate::wall_clock_us();
    // 購読の境界の判定は復号の後、`frame_tx` への送出前に行う。境界以下は購読より前に
    // publish された Object であり、表示しない (録画は境界の判定より前に行うため残る)
    let (before_boundary, boundary) = {
        let mut order = delivery
            .video_delivery_order
            .lock()
            .expect("video delivery order lock is not poisoned");
        let boundary = order.boundary();
        (
            order.is_before_boundary(Location {
                group_id,
                object_id,
            }),
            boundary,
        )
    };
    if before_boundary {
        tracing::debug!(
            "Skipping video display before the subscription boundary (group={group_id}, object={object_id}, boundary={boundary:?})",
        );
        return VideoDelivery::Delivered(0);
    }
    let frames = send_decoded_frames(
        decoded,
        timestamp_us,
        timestamp_kind,
        decoded_us,
        delivery.sink,
    );
    VideoDelivery::Delivered(frames)
}

/// LOCMAF の映像 Object を sample 単位で配送するときの受信状態
pub(super) struct LocmafVideoReceiver<'a> {
    /// Group ごとに CMAF chunk を再構成する受信状態
    pub(super) receiver: &'a mut LocmafGroupReceiver,
    /// track が対応外になったことを共有する状態
    pub(super) unsupported: &'a crate::locmaf::LocmafUnsupportedTrack,
    /// 保護された sample を復号する状態 (鍵が無ければ `None`)
    pub(super) decryption: Option<&'a CencDecryption>,
}

/// cmaf の映像 Object を sample 単位で配送するときの受信状態
pub(super) struct CmafVideoReceiver<'a> {
    /// 初期化済みの demuxer と sample entry を持つ受信状態
    pub(super) receiver: &'a mut CmafObjectReceiver,
    /// track が対応外になったことを共有する状態
    pub(super) unsupported: &'a crate::locmaf::LocmafUnsupportedTrack,
    /// prft の対応を共有する状態
    pub(super) prft: &'a CmafPrftState,
    /// 保護された sample を復号する状態 (鍵が無ければ `None`)
    pub(super) decryption: Option<&'a CencDecryption>,
}

/// LOCMAF / cmaf の映像 sample を配送するときの track 情報
pub(super) struct CmafVideoTrack<'a> {
    /// sample を生成した track
    pub(super) track: &'a CmafTrack,
    /// 保護された sample を復号する状態 (鍵が無ければ `None`)
    pub(super) decryption: Option<&'a CencDecryption>,
}

/// cmaf の音声 Object を sample 単位で配送するときの受信状態
pub(super) struct CmafAudioReceiver<'a> {
    /// 初期化済みの demuxer と sample entry を持つ受信状態
    pub(super) receiver: &'a mut CmafObjectReceiver,
    /// track が対応外になったことを共有する状態
    pub(super) unsupported: Option<&'a crate::locmaf::LocmafUnsupportedTrack>,
    /// prft の対応を共有する状態
    pub(super) prft: &'a CmafPrftState,
    /// 保護された sample を復号する状態 (鍵が無ければ `None`)
    pub(super) decryption: Option<&'a CencDecryption>,
}

/// LOCMAF の映像 Object 1 つを sample 単位の配送経路へ流す
///
/// draft-einarsson-moq-locmaf-02 §7 / §9 / §15: Object を [`LocmafGroupReceiver`] で
/// CMAF chunk に戻して demux し、得た sample を 1 sample ずつ復号・送出・録画する。判定と
/// 時刻付けの規則は LOC 経路 ([`deliver_video_object`]) と同じである。
///
/// - composition time offset が 0 でない sample を検出したら、その track を対応外にして
///   [`RecorderSender::abandon_video`] で録画器へ伝える
pub(super) async fn deliver_locmaf_video_object(
    location: Location,
    properties_bytes: Option<&[u8]>,
    payload: &Bytes,
    receiver: LocmafVideoReceiver<'_>,
    video_decoder: Option<&mut decoder::VideoDecoder>,
    delivery: &VideoObjectDelivery<'_>,
) -> VideoDelivery {
    let LocmafVideoReceiver {
        receiver,
        unsupported,
        decryption,
    } = receiver;
    if unsupported.is_marked() {
        // 対応外になった track の Object は、読み捨てるだけで復号も録画もしない
        return VideoDelivery::Delivered(0);
    }
    let samples = match receiver.accept_object_bytes(location.object_id, payload.clone()) {
        LocmafObjectOutcome::Samples(samples) => samples,
        LocmafObjectOutcome::Dropped => return VideoDelivery::Delivered(0),
        LocmafObjectOutcome::UnsupportedCompositionOffset => {
            if unsupported.mark() {
                tracing::error!(
                    "The LOCMAF video track uses non-zero composition time offsets, which this subscriber does not support; discarding the track (group={}, object={})",
                    location.group_id,
                    location.object_id
                );
                if let Some(recorder) = delivery.recorder {
                    recorder.abandon_video();
                }
            }
            return VideoDelivery::Delivered(0);
        }
    };
    let track = receiver.track();
    deliver_video_samples(
        location,
        properties_bytes,
        &samples,
        &[],
        CmafVideoTrack { track, decryption },
        video_decoder,
        delivery,
    )
    .await
}

/// cmaf の映像 Object 1 つを sample 単位の配送経路へ流す
///
/// draft-ietf-moq-cmsf-02 §3.3: cmaf の Object payload は CMAF chunk (moof + mdat) の列で
/// ある。分割と検証は `parse_cmaf_object_bytes` が行い、得た sample の配送は LOCMAF と同じ
/// [`deliver_video_samples`] に任せる。
///
/// Object が運んだ Event Message は、Object の配送が確定した後に info ログへ出す。
///
/// composition time offset が 0 でない sample を検出したら、その track を対応外にして
/// [`RecorderSender::abandon_video`] で録画器へ伝える (session は閉じない)。
pub(super) async fn deliver_cmaf_video_object(
    location: Location,
    properties_bytes: Option<&[u8]>,
    payload: &Bytes,
    receiver: CmafVideoReceiver<'_>,
    video_decoder: Option<&mut decoder::VideoDecoder>,
    delivery: &VideoObjectDelivery<'_>,
) -> VideoDelivery {
    let CmafVideoReceiver {
        receiver,
        unsupported,
        prft,
        decryption,
    } = receiver;
    if unsupported.is_marked() {
        // 対応外になった track の Object は、読み捨てるだけで復号も録画もしない
        return VideoDelivery::Delivered(0);
    }
    let mut segments = match receiver.accept_object_bytes(location.object_id, payload) {
        CmafObjectOutcome::Segments(segments) => segments,
        CmafObjectOutcome::Dropped => return VideoDelivery::Delivered(0),
        CmafObjectOutcome::UnsupportedCompositionOffset => {
            if unsupported.mark() {
                tracing::error!(
                    "The cmaf video track uses non-zero composition time offsets, which this subscriber does not support; discarding the track (group={}, object={})",
                    location.group_id,
                    location.object_id
                );
                if let Some(recorder) = delivery.recorder {
                    recorder.abandon_video();
                }
            }
            return VideoDelivery::Delivered(0);
        }
    };
    let track = receiver.track();
    // 組の順に prft の対応を適用する。同じ Object の中でも組ごとに壁時計の時刻とメディア
    // 時刻が分かれ得るため、換算した時刻は sample ごとに持たせる
    prft.apply(&mut segments, track.timescale());
    let mut event_messages = Vec::new();
    let mut samples = Vec::new();
    for segment in segments {
        event_messages.extend(segment.event_messages);
        samples.extend(segment.samples);
    }
    deliver_video_samples(
        location,
        properties_bytes,
        &samples,
        &event_messages,
        CmafVideoTrack { track, decryption },
        video_decoder,
        delivery,
    )
    .await
}

/// 映像の Event Message を、購読境界以下でなければログに出す
///
/// [`deliver_video_samples`] は復号器が無い経路と復号失敗の経路で境界判定を省略するため、
/// それらの経路でも境界以下の Object でイベントを出さないよう、累計を進めずに境界だけを
/// 読んで判定する。イベントが無い LOCMAF の経路ではロックを取らない。
fn log_cmaf_video_event_messages(
    location: Location,
    event_messages: &[EventMessage],
    delivery: &VideoObjectDelivery<'_>,
) {
    if event_messages.is_empty() {
        return;
    }
    let before_boundary = {
        let order = delivery
            .video_delivery_order
            .lock()
            .expect("video delivery order lock is not poisoned");
        order
            .boundary()
            .is_some_and(|boundary| location <= boundary)
    };
    if !before_boundary {
        log_cmaf_event_messages("video", location, event_messages);
    }
}

/// 1 Object 分の sample 列を映像の配送経路へ流す
///
/// LOCMAF と cmaf が共有する後段である。Object 単位の判定 (録画、キーフレーム、復号順、
/// 購読境界) を行い、復号と時刻付けは sample 単位に行う。
///
/// - 録画は復号の可否に関わらず行う
/// - キーフレームの判定は demux した sample の `keyframe` を使う (§16)
/// - 表示時刻は、prft で換算した壁時計の時刻を持つ sample はその時刻を、持たない sample は
///   DTS を CMAF Header の timescale でマイクロ秒に換算したメディア時刻を使う (§16)
/// - 復号順の判定には既存の [`VideoDecodeOrder`] を使い、Prior Object ID Gap は Object
///   Properties から読む (§10.9 (Prior Object ID Gap)。無ければ 0)
/// - 保護された sample は復号してからデコーダへ渡す ([`CencDecryption`] を参照)。
///   録画には暗号化された sample をそのまま渡す
/// - `event_messages` は Object が配送対象として確定した後に info ログへ出す。復号順の
///   判定で skip した Object と購読境界以下の Object では出さない
pub(super) async fn deliver_video_samples(
    location: Location,
    properties_bytes: Option<&[u8]>,
    samples: &[LocmafSample],
    event_messages: &[EventMessage],
    track: CmafVideoTrack<'_>,
    video_decoder: Option<&mut decoder::VideoDecoder>,
    delivery: &VideoObjectDelivery<'_>,
) -> VideoDelivery {
    let CmafVideoTrack { track, decryption } = track;
    let group_id = location.group_id;
    let object_id = location.object_id;
    if samples.is_empty() {
        log_cmaf_video_event_messages(location, event_messages, delivery);
        return VideoDelivery::Delivered(0);
    }

    let timescale = track.track_defaults().timescale;
    // 録画は復号の可否に関わらず行う (LOC 経路と同じ)
    if let Some(recorder) = delivery.recorder {
        record_cmaf_video_samples(recorder, samples, timescale);
    }
    // 復号に失敗した track は以後の sample を復号しない (録画だけを続ける)
    if decryption.is_some_and(CencDecryption::is_failed) {
        log_cmaf_video_event_messages(location, event_messages, delivery);
        return VideoDelivery::Delivered(0);
    }
    // 再生しない指定と、表示待ちの超過でデコードをスキップする場合は復号器が無い
    let Some(video_decoder) = video_decoder else {
        log_cmaf_video_event_messages(location, event_messages, delivery);
        return VideoDelivery::Delivered(0);
    };

    // Prior Object ID Gap は Object Properties から読む (Property が無ければ 0)
    let prior_object_id_gap = match prior_object_id_gap_of(properties_bytes) {
        Ok(gap) => gap,
        Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
    };
    // chunk の先頭 sample がキーフレームかどうかで Object の種別を決める。LOCMAF は 1 Object
    // が 1 CMAF chunk であり、full chunk の先頭がキーフレームである (§3 / §7.1)。cmaf は
    // Group の先頭 Object の先頭 sample がキーフレームであり (CMSF-02 §3.4)、分割と検証の
    // 段で確かめている
    let is_key_frame = samples.first().is_some_and(|sample| sample.keyframe);
    let admission = {
        let mut decode_order = delivery.video_decode_order.lock().await;
        decode_order.admit(&VideoObjectPosition {
            group_id,
            object_id,
            is_key_frame,
            prior_object_id_gap,
        })
    };
    if let VideoObjectAdmission::Skip { reason } = admission {
        tracing::debug!(
            "Skipping a cmaf video object (group={group_id}, object={object_id}, reason={reason:?})",
        );
        return VideoDelivery::Delivered(0);
    }

    // 購読の境界以下でも復号は行う。境界以降のフレームが境界以下のフレームを参照しうる
    // ためである (LOC 経路と同じ)。判定は復号の後、`frame_tx` への送出前に行う
    let video_config = track.video_config();
    let Some(decoded_samples) =
        decode_video_samples(samples, timescale, video_config, video_decoder, decryption)
    else {
        log_cmaf_video_event_messages(location, event_messages, delivery);
        return VideoDelivery::Delivered(0);
    };
    let (before_boundary, boundary) = {
        let mut order = delivery
            .video_delivery_order
            .lock()
            .expect("video delivery order lock is not poisoned");
        let boundary = order.boundary();
        (
            order.is_before_boundary(Location {
                group_id,
                object_id,
            }),
            boundary,
        )
    };
    if before_boundary {
        tracing::debug!(
            "Skipping cmaf video display before the subscription boundary (group={group_id}, object={object_id}, boundary={boundary:?})",
        );
        return VideoDelivery::Delivered(0);
    }
    // ここまでで配送対象として確定したので、Object が運んだ Event Message をログに出す
    log_cmaf_event_messages("video", location, event_messages);
    let mut frames = 0;
    for sample in decoded_samples {
        frames += send_decoded_frames(
            sample.frames,
            Some(sample.timestamp_us),
            sample.timestamp_kind,
            sample.decoded_us,
            delivery.sink,
        );
    }
    VideoDelivery::Delivered(frames)
}

/// 復号してデコードした映像 sample 1 つ
pub(super) struct DecodedVideoSample {
    /// デコードしたフレーム (キーフレームでは複数になり得る)
    pub(super) frames: Vec<DecodedVideoFrame>,
    /// 表示時刻 (prft で換算した壁時計、または DTS 由来のメディア時刻)
    pub(super) timestamp_us: i64,
    /// 表示時刻の種類
    pub(super) timestamp_kind: TimestampKind,
    /// 復号の出力が揃った時刻 (受信側の壁時計)
    pub(super) decoded_us: i64,
}

/// sample 列を復号してデコードする
///
/// 保護された sample は復号してからデコーダへ渡す。復号に失敗した track は以後の sample を
/// 復号しないため、その時点で打ち切って `None` を返す (呼び出し側は録画だけを続ける)。
/// prft の対応で換算した時刻は sample ごとに壁時計かメディア時刻かが分かれ得る。
pub(super) fn decode_video_samples(
    samples: &[LocmafSample],
    timescale: u32,
    video_config: Option<&[u8]>,
    video_decoder: &mut decoder::VideoDecoder,
    decryption: Option<&CencDecryption>,
) -> Option<Vec<DecodedVideoSample>> {
    let mut decoded_samples = Vec::new();
    for sample in samples {
        let decrypted = match decrypt_sample_for_decoder(decryption, sample) {
            Ok(decrypted) => decrypted,
            Err(e) => {
                log_decryption_failure(decryption, "video", &e);
                return None;
            }
        };
        let payload = decrypted.as_deref().unwrap_or(&sample.data);
        let frames = tokio::task::block_in_place(|| {
            decode_video_frames(payload, video_config, video_decoder)
        });
        let (timestamp_us, timestamp_kind) = match sample.wall_clock_us {
            Some(wall_clock_us) => (wall_clock_us, TimestampKind::WallClock),
            None => (
                decode_time_us(sample.decode_time, timescale),
                TimestampKind::MediaTime,
            ),
        };
        decoded_samples.push(DecodedVideoSample {
            frames,
            timestamp_us,
            timestamp_kind,
            decoded_us: crate::wall_clock_us(),
        });
    }
    Some(decoded_samples)
}

/// cmaf の音声 Object 1 つをサンプル単位の配送経路へ流す
///
/// draft-ietf-moq-cmsf-02 §3.3: cmaf の音声 Object も moof + mdat の列である。分割と検証は
/// `parse_cmaf_object_bytes` が行い、重複と購読境界の判定 (Object 単位)、復号・送出・録画
/// (sample 単位) は LOCMAF と同じ [`AudioDelivery::deliver_locmaf_object_with_events`] に
/// 任せる。Object が運んだ Event Message は、重複・購読境界以下・陳腐化として落とさなかった
/// Object についてだけ info ログへ出す。
///
/// 戻り値は呼び出し側が処理を継続してよいかどうかである (`false` は送出先が閉じたことを
/// 表す)。
pub(super) async fn deliver_cmaf_audio_object(
    location: Location,
    payload: &Bytes,
    receiver: CmafAudioReceiver<'_>,
    delivery: &AudioDelivery<'_>,
    decoder: Option<&mut AudioDecoder>,
) -> bool {
    let CmafAudioReceiver {
        receiver,
        unsupported,
        prft,
        decryption,
    } = receiver;
    if let Some(unsupported) = unsupported
        && unsupported.is_marked()
    {
        // 対応外になった track の Object は読み捨てる
        return true;
    }
    let mut segments = match receiver.accept_object_bytes(location.object_id, payload) {
        CmafObjectOutcome::Segments(segments) => segments,
        CmafObjectOutcome::Dropped => return true,
        CmafObjectOutcome::UnsupportedCompositionOffset => {
            if let Some(unsupported) = unsupported
                && unsupported.mark()
            {
                // 音声は録画器へ映像放棄を通知せず、対応外の記録だけを行う
                tracing::error!(
                    "The cmaf audio track uses non-zero composition time offsets, which this subscriber does not support; discarding the track (location={location:?})"
                );
            }
            return true;
        }
    };
    let track = receiver.track();
    // 組の順に prft の対応を適用する。prft のない組は、その時点で保持している対応で換算する
    prft.apply(&mut segments, track.timescale());
    let timescale = track.track_defaults().timescale;
    let mut event_messages = Vec::new();
    let mut samples = Vec::new();
    for segment in segments {
        event_messages.extend(segment.event_messages);
        samples.extend(segment.samples);
    }
    delivery
        .deliver_locmaf_object_with_events(
            location,
            &samples,
            &event_messages,
            timescale,
            decoder,
            decryption,
        )
        .await
}

/// cmaf の映像 sample を 1 sample ずつ録画器へ送る
///
/// 録画器のトラックタイムスケールはマイクロ秒 (1,000,000) 固定であるため、DTS を
/// マイクロ秒へ換算した値をタイムスタンプとして渡す。composition time offset は書かない
/// (cmaf の映像は届いた順 (復号順) に表示される)。
///
/// 録画する track に保護されたものが含まれる場合は fragmented MP4 で書くため、sample を
/// chunk 単位の [`FragmentedSample`] として渡す。このとき timestamp / duration はソースの
/// CMAF chunk の値をそのまま使い、マイクロ秒へ換算しない。
pub(super) fn record_cmaf_video_samples(
    recorder: &RecorderSender,
    samples: &[LocmafSample],
    timescale: u32,
) {
    if recorder.is_fragmented() {
        recorder.fragmented_chunk(TrackId::Video, timescale, fragmented_samples(samples));
        return;
    }
    for sample in samples {
        let timestamp_us = decode_time_us(sample.decode_time, timescale);
        recorder.video(VideoSample {
            timestamp: Some(u64::try_from(timestamp_us).unwrap_or(u64::MAX)),
            timescale: Some(1_000_000),
            keyframe: sample.keyframe,
            // CMAF Header の sample entry を録画器が持つため、sample ごとの Video Config は不要
            config: None,
            data: sample.data.clone(),
        });
    }
}

/// cmaf の音声 sample を録画器へ送る
///
/// 非 fragmented の経路では 1 sample ずつマイクロ秒へ換算して渡す。fragmented の経路では
/// chunk 単位の [`FragmentedSample`] として渡し、timestamp / duration はソースの CMAF
/// chunk の値をそのまま使う。
pub(super) fn record_cmaf_audio_samples(
    recorder: &RecorderSender,
    samples: &[LocmafSample],
    timescale: u32,
) {
    if recorder.is_fragmented() {
        recorder.fragmented_chunk(TrackId::Audio, timescale, fragmented_samples(samples));
        return;
    }
    for sample in samples {
        recorder.audio(cmaf_audio_sample(sample, timescale));
    }
}

/// CMAF / LOCMAF の sample から録画する音声 sample を作る
fn cmaf_audio_sample(sample: &LocmafSample, timescale: u32) -> AudioSample {
    let timestamp_us = decode_time_us(sample.decode_time, timescale);
    AudioSample {
        timestamp: Some(u64::try_from(timestamp_us).unwrap_or(u64::MAX)),
        timescale: Some(1_000_000),
        // CMAF Header の sample entry を録画器が持つため、sample ごとの設定は不要
        config: AudioConfigState::None,
        // sample は受信した Bytes の割り当てを共有する
        data: AudioSampleData::Bytes(sample.data.clone()),
    }
}

/// cmaf の sample 列を fragmented MP4 用の sample 列へ写す
///
/// CENC の per-sample 情報は demux した `Sample::encryption_info` をそのまま写す。保護された
/// track では全 sample が `Some` であり、`cbcs` の full-sample 暗号化 + constant IV では
/// 全フィールドが空の `Some` になる (draft-einarsson-moq-locmaf-02 §15.8)。
pub(super) fn fragmented_samples(samples: &[LocmafSample]) -> Vec<FragmentedSample> {
    samples
        .iter()
        .map(|sample| FragmentedSample {
            timestamp: sample.decode_time,
            duration: sample.duration,
            keyframe: sample.keyframe,
            data: sample.data.clone(),
            encryption_info: sample.encryption_info.clone(),
        })
        .collect()
}

/// 映像 Object 1 つを復号する
///
/// 復号エラーは warn を残して空のフレーム列を返す (1 Object の復号失敗で stream 全体の
/// 読み取りを打ち切らない)。
pub(super) fn decode_video_frames(
    payload: &[u8],
    video_config: Option<&[u8]>,
    decoder: &mut decoder::VideoDecoder,
) -> Vec<DecodedVideoFrame> {
    match decoder.decode(payload, video_config) {
        Ok(frames) => frames,
        Err(e) => {
            tracing::warn!("Video decode error: {e}, payload_len={}", payload.len());
            Vec::new()
        }
    }
}

/// 復号済みの映像フレームに媒体時刻と復号の完了時刻を載せて `frame_tx` へ送出する
///
/// 送出したフレーム数を返す。送り先が閉じた場合はその時点で打ち切る。
pub(super) fn send_decoded_frames(
    decoded: Vec<DecodedVideoFrame>,
    timestamp_us: Option<i64>,
    timestamp_kind: TimestampKind,
    decoded_us: i64,
    sink: &FrameSink<'_>,
) -> u64 {
    let mut frames: u64 = 0;
    for mut frame in decoded {
        // 表示時刻を決めるのは時間軸であり、TIMESTAMP と種類は Object からここで載せる
        frame.timestamp_us = timestamp_us;
        frame.timestamp_kind = timestamp_kind;
        frame.decoded_us = decoded_us;
        frames += 1;
        if sink.frame_tx.send(frame).is_err() {
            return frames;
        }
        sink.display_backlog.fetch_add(1, Ordering::Relaxed);
    }
    frames
}

/// LOC Properties の抽出結果
///
/// example の `Result` は `crate::error::Result` (エラー型固定) であるため、
/// 抽出関数は `MessageError` を返す `std::result::Result` を使う。
///
/// IMMUTABLE_PROPERTIES (0x0B) の内側だけにある LOC 固有の値域・長さ違反 (Audio Level の
/// 8 bit 超過や Video Frame Marking の長さ違反など) は、`LocProperties` の getter が `None`
/// に写すため、抽出関数は `Ok(None)` を返す。最上位リストの構造破損は
/// `LocProperties::decode` が `Err` にし、内側の構造破損は `LocProperties::decode` では
/// 検出せず getter が `None` に写す (Session 経路では `ObjectProperties::decode` が先に
/// 拒否する)。内側だけの LOC 固有検証 (Audio Level の値域や Video Frame Marking の長さ) で
/// `MalformedKeyValue` を返すのは別課題である (docs/missing-features.md §4.1)。
/// CODEC_STRING (0x11) の不正 UTF-8 は `LocProperties::decode` が解析できる範囲で
/// `MalformedKeyValue` として返すが、このファイルの抽出関数は CODEC_STRING を扱わない。
pub(super) type ExtractResult<T> = std::result::Result<T, MessageError>;

/// object の properties バイト列から PROP_VIDEO_CONFIG を取り出す
///
/// `Ok(None)` は「Properties が無い、または PROP_VIDEO_CONFIG を持たない」を意味する。
/// `LocProperties::decode` の失敗は `Err` で返し、
/// 失敗の分類 (セッション終了を依頼するか、malformed Track として Object を捨てるか) は
/// [`skip_object_on_properties_error`] が行う。書式違反を「プロパティ無し」に潰さない。
/// 未知 ID の複数インスタンスは draft-ietf-moq-transport-23 §8.4 (Track and Object
/// Properties) の "MUST allow multiple instances of the Property" により正当であり、
/// `LocProperties::decode` は受理する。単一に限られる既知 ID の重複は §12.1 (Malformed
/// Tracks) 条件 9 の malformed Track である。
///
/// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) に従い IMMUTABLE_PROPERTIES (0x0B)
/// の内側だけに Video Config を持つ Object もあるため、`LocProperties::video_config`
/// (最上位と内側を探索する) で構成情報を取得する。この節番号は draft 由来であり、将来の
/// draft 改版で変わる可能性がある。
pub(super) fn extract_video_config(
    properties_bytes: Option<&[u8]>,
) -> ExtractResult<Option<Vec<u8>>> {
    let Some(bytes) = properties_bytes else {
        return Ok(None);
    };
    let (props, _) = LocProperties::decode(bytes)?;
    Ok(props.video_config().map(<[u8]>::to_vec))
}

/// object の properties バイト列から PROP_TIMESTAMP / PROP_TIMESCALE を取り出す
///
/// `Ok((None, None))` は「Properties が無い、または Timestamp / Timescale を持たない」を
/// 意味する。`LocProperties::decode` の失敗は `Err` で返し、
/// 失敗の分類 (セッション終了を依頼するか、malformed Track として Object を捨てるか) は
/// [`skip_object_on_properties_error`] が行う。書式違反を「プロパティ無し」に潰さない。
/// 未知 ID の複数インスタンスは draft-ietf-moq-transport-23 §8.4 (Track and Object
/// Properties) の "MUST allow multiple instances of the Property" により正当であり、
/// `LocProperties::decode` は受理する。単一に限られる既知 ID の重複は §12.1 (Malformed
/// Tracks) 条件 9 の malformed Track である。
///
/// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) に従い IMMUTABLE_PROPERTIES (0x0B)
/// の内側だけに Timestamp / Timescale を持つ Object もあるため、`LocProperties::timestamp` /
/// `LocProperties::timescale` (最上位と内側を探索する) で表示時刻を取得する。この節番号は
/// draft 由来であり、将来の draft 改版で変わる可能性がある。
pub(super) fn extract_timestamp_timescale(
    properties_bytes: Option<&[u8]>,
) -> ExtractResult<(Option<u64>, Option<u64>)> {
    let Some(bytes) = properties_bytes else {
        return Ok((None, None));
    };
    let (props, _) = LocProperties::decode(bytes)?;
    Ok((props.timestamp(), props.timescale()))
}

/// object の properties バイト列から PROP_VIDEO_FRAME_MARKING の I ビットを取り出す
///
/// `Ok(None)` は「Properties が無い、または PROP_VIDEO_FRAME_MARKING を持たない」を意味する。
/// RFC 9626 §3.2 (Short Extension for Non-Scalable Streams) の 1 octet 形式は
/// `|S|E|I|D|0 0 0 0|` であり、I ビット (0x20) が独立フレーム (キーフレーム) を表す。
/// この節番号・ビット割当は RFC 由来であり将来変更される可能性がある。
///
/// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) に従い IMMUTABLE_PROPERTIES (0x0B)
/// の内側だけに Video Frame Marking を持つ Object もあるため、
/// `LocProperties::video_frame_marking` (最上位と内側を探索する) で I ビットを判定する。
/// この節番号は draft 由来であり、将来の draft 改版で変わる可能性がある。
pub(super) fn extract_video_keyframe(
    properties_bytes: Option<&[u8]>,
) -> ExtractResult<Option<bool>> {
    let Some(bytes) = properties_bytes else {
        return Ok(None);
    };
    let (props, _) = LocProperties::decode(bytes)?;
    Ok(props.video_frame_marking_is_keyframe())
}

/// video object がキーフレームかどうかを判定する
///
/// キーフレーム判定は PROP_VIDEO_FRAME_MARKING (I ビット) を使い、プロパティが無い場合は
/// PROP_VIDEO_CONFIG の有無で代用する (Group の先頭がキーフレームである publisher の映像も
/// 復号できるようにするため)。同じ規則を録画と復号順の判定で共有する。
/// 書式違反は `Err` で返し、分類は [`skip_object_on_properties_error`] が行う。
pub(super) fn is_video_keyframe(
    properties_bytes: Option<&[u8]>,
    video_config: Option<&[u8]>,
) -> ExtractResult<bool> {
    Ok(match extract_video_keyframe(properties_bytes)? {
        Some(keyframe) => keyframe,
        None => video_config.is_some(),
    })
}

/// video object を録画用に writer へ送る
///
/// キーフレーム判定は [`is_video_keyframe`] に従う。Timestamp / Timescale の書式違反は
/// `Err` で返し、分類は [`skip_object_on_properties_error`] が行う。
pub(super) fn record_video_object(
    recorder: &RecorderSender,
    properties_bytes: Option<&[u8]>,
    video_config: Option<&[u8]>,
    payload: &Bytes,
) -> ExtractResult<()> {
    let keyframe = is_video_keyframe(properties_bytes, video_config)?;
    let (timestamp, timescale) = extract_timestamp_timescale(properties_bytes)?;
    recorder.video(VideoSample {
        timestamp,
        timescale,
        keyframe,
        config: video_config.map(<[u8]>::to_vec),
        data: payload.clone(),
    });
    Ok(())
}

/// audio object を録画用に writer へ送る
///
/// Audio Config の中身はコーデック依存 (draft-ietf-moq-loc-05 §2.3.3.1 (Audio Config)) の
/// ため、codec 種別に応じて OpusHead / AudioSpecificConfig として解釈する。解析できない
/// 設定は [`AudioConfigState::Invalid`] として渡し、録画器が「未観測」と取り違えないようにする。
pub(super) fn record_audio_object(
    recorder: &RecorderSender,
    timestamp: Option<u64>,
    timescale: Option<u64>,
    audio_config: Option<&[u8]>,
    codec: AudioCodecKind,
    payload: &[u8],
) {
    recorder.audio(loc_audio_sample(
        timestamp,
        timescale,
        audio_config,
        codec,
        payload,
    ));
}

/// LOC 音声の Object から録画する音声 sample を作る
///
/// 単一 Object の音声なので `to_vec` で独立した `Vec` へ写す。
fn loc_audio_sample(
    timestamp: Option<u64>,
    timescale: Option<u64>,
    audio_config: Option<&[u8]>,
    codec: AudioCodecKind,
    payload: &[u8],
) -> AudioSample {
    AudioSample {
        timestamp,
        timescale,
        config: parse_audio_config(codec, audio_config),
        data: AudioSampleData::Vec(payload.to_vec()),
    }
}

/// 端末間遅延 (publisher の壁時計 TIMESTAMP から受信まで) の定期ログ
///
/// ストリーム経路と datagram 経路の両方から呼ばれるため、最後に出力した時刻を
/// プロセス全体で共有して 5 秒に 1 回に制限する。単調時計ではなく壁時計で比較するが、
/// 診断用の間隔判定であり、NTP のずれで間隔が多少伸び縮みしても害はない。
///
/// 出力レベルは debug である。relay が peer 窓のぶんだけ送信バッファへデータを
/// 溜めているとこの値が伸びるため、受信側が広告する窓の大きさの影響を見る診断である。
/// 通常の運用では出さない (`RUST_LOG=debug` を指定したときだけ出る)。
///
/// `arrival_us` は観測の基準に使う壁時計 (ログの間隔判定にも使う)。
/// `lag_us` は Object の到着時刻 − TIMESTAMP である。
pub(super) fn log_audio_end_to_end_lag(arrival_us: i64, lag_us: i64) {
    static LAST_LOGGED_AT_MS: std::sync::atomic::AtomicI64 =
        std::sync::atomic::AtomicI64::new(i64::MIN);
    const LOG_INTERVAL_MS: i64 = 5_000;

    let now_ms = arrival_us / 1_000;
    let last_ms = LAST_LOGGED_AT_MS.load(std::sync::atomic::Ordering::Relaxed);
    // 未出力の初期値 (i64::MIN) との減算を飽和させる。壁時計の経過が負になったとき
    // (時計の巻き戻り) も出力を抑える方向に倒れる
    if now_ms.saturating_sub(last_ms) < LOG_INTERVAL_MS {
        return;
    }
    // 複数の経路が同時に通っても 1 回だけ出るようにする。負けた経路は次の機会に出す
    if LAST_LOGGED_AT_MS
        .compare_exchange(
            last_ms,
            now_ms,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    tracing::debug!(
        "Audio end-to-end lag: {}ms (object timestamp to arrival)",
        lag_us / 1_000
    );
}

/// 受信の入口で測った入力の遅れ (マイクロ秒) を求める
///
/// Object の到着の壁時計 − sample の壁時計の時刻である。受信側の追いつき
/// ([`shiguredo_moqt::playout::catch_up`]) が、復号の出力の遅れからこの値を引いた
/// 「復号が足している遅れ」で復号器を作り直すかどうかを決める。経路が遅いだけの状態では
/// この値も同じだけ上がるため作り直さず、受信側が溜めたまま戻らない状態 (この値は健全で
/// 出力の遅れだけが大きい) で作り直す。
///
/// `wall_clock_us` は sample の壁時計の時刻 (Unix epoch マイクロ秒) であり、壁時計の時刻を
/// 持たない sample では `None` になる。`None` のときは測れないため `None` を返し、判定は
/// 出力の遅れをそのまま使う (入力の遅れを導入する前と同じ挙動)。LOC 経路の壁時計の判定は
/// [`loc_wall_clock_us`] が行う。
pub(super) fn receive_input_lag_us(wall_clock_us: Option<i64>, arrival_us: i64) -> Option<i64> {
    Some(arrival_us.saturating_sub(wall_clock_us?))
}

/// LOC の Timestamp / Timescale から壁時計の時刻 (マイクロ秒) を求める
///
/// Timescale が無いか 0 のときだけ、Timestamp が Unix epoch からのマイクロ秒であるとして
/// `pts_us` を返す。TIMESTAMP が無い音は表示の時刻を決められず、Timescale がある音は
/// メディア時刻であり壁時計と対応しないため、どちらも `None` を返す。判定の規則は
/// [`shiguredo_moqt::loc::timestamp_us`] と同じである。
pub(super) fn loc_wall_clock_us(
    timestamp: Option<u64>,
    timescale: Option<u64>,
    pts_us: i64,
) -> Option<i64> {
    // TIMESTAMP が無い音では測れない
    timestamp?;
    if matches!(timescale, Some(timescale) if timescale > 0) {
        // Timescale がある音はメディア時刻であり、壁時計の到着と対応しない
        return None;
    }
    Some(pts_us)
}

/// object の properties バイト列から PROP_AUDIO_CONFIG のバイト列を取り出す
///
/// `Ok(None)` は「Properties が無い、または PROP_AUDIO_CONFIG を持たない」を意味する。
/// `LocProperties::decode` の失敗は `Err` で返し、
/// 失敗の分類 (セッション終了を依頼するか、malformed Track として Object を捨てるか) は
/// [`skip_object_on_properties_error`] が行う。書式違反を「プロパティ無し」に潰さない。
/// 未知 ID の複数インスタンスは draft-ietf-moq-transport-23 §8.4 (Track and Object
/// Properties) の "MUST allow multiple instances of the Property" により正当であり、
/// `LocProperties::decode` は受理する。単一に限られる既知 ID の重複は §12.1 (Malformed
/// Tracks) 条件 9 の malformed Track である。
///
/// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) に従い IMMUTABLE_PROPERTIES (0x0B)
/// の内側だけに Audio Config を持つ Object もあるため、`LocProperties::audio_config`
/// (最上位と内側を探索する) で構成情報を取得する。この節番号は draft 由来であり、将来の
/// draft 改版で変わる可能性がある。
pub(super) fn extract_audio_config(
    properties_bytes: Option<&[u8]>,
) -> ExtractResult<Option<Vec<u8>>> {
    let Some(bytes) = properties_bytes else {
        return Ok(None);
    };
    let (props, _) = LocProperties::decode(bytes)?;
    Ok(props.audio_config().map(<[u8]>::to_vec))
}

/// OpusHead と catalog の整合を検証し、不一致の警告メッセージを返す (デコードは停止しない)
///
/// 戻り値の各要素は呼び出し側で警告ログとして出力される。
/// - Input Sample Rate の不一致: RFC 7845 §5.1 により情報提供目的であり再生に影響しない
///   ("This field is _not_ the sample rate to use for playback of the encoded data.")。
///   値 0 (unspecified) は不一致としない。警告文に「再生には影響しない」旨を含める
/// - Channel Count の不一致: libopus が自動でチャンネル変換して再生を継続するため
///   エラーにはならないが、原因不明の音質変化になるため警告で知らせる
pub(super) fn validate_audio_config(
    head: &shiguredo_moqt::loc::audio_config::OpusHead,
    catalog_sample_rate: u32,
    catalog_channels: u8,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if head.input_sample_rate != 0 && head.input_sample_rate != catalog_sample_rate {
        warnings.push(format!(
            "Audio Config (OpusHead) input sample rate {} does not match catalog sample rate {} (does not affect playback)",
            head.input_sample_rate,
            catalog_sample_rate,
        ));
    }
    if head.channel_count != catalog_channels {
        warnings.push(format!(
            "Audio Config (OpusHead) channel count {} does not match catalog channelConfig {} (libopus will convert channels; this does not fail playback)",
            head.channel_count,
            catalog_channels,
        ));
    }
    warnings
}

/// datagram の受信バッチが空のときに、受信ループを休めるかを返す
///
/// `recv_datagrams` は QUIC と QMux では 1 件以上届くまで待つため、バッチがあるときの
/// sleep はそのまま受信から再生までの遅延になる。WebTransport の
/// `take_buffered_datagrams` はバッファが空でも即座に返りうるため、空のバッチのときだけ
/// sleep して空回りを防ぐ。sleep の有無を直接テストするのは難しいため、判定を純粋関数に
/// 切り出して固定する。
pub(super) fn should_sleep_after_datagram_batch(batch_len: usize) -> bool {
    batch_len == 0
}

/// 受信した OBJECT_DATAGRAM をメディアとしてどう扱うか
pub(super) enum DatagramAction<'a> {
    /// 音声トラックの Object。音声の配送経路へ流す
    DeliverAudio {
        /// decode 済みの OBJECT_DATAGRAM ヘッダ (Object Properties を含む)
        datagram: ObjectDatagram,
        /// 圧縮された音声 payload (datagram 全体のうち header より後ろ)
        payload: &'a [u8],
    },
    /// 本 example がメディアとして扱わないトラックの Object (映像 / カタログ)
    Unsupported {
        /// 対象トラックの alias (警告を 1 回に絞るために使う)
        track_alias: u64,
    },
    /// LOCMAF の track の Object
    ///
    /// LOCMAF は Datagram Delivery Mode を使わないため
    /// (draft-einarsson-moq-locmaf-02 §3 の MUST NOT)、受け取った Object は破棄する。
    Locmaf {
        /// 対象トラックの alias (警告を 1 回に絞るために使う)
        track_alias: u64,
    },
    /// cmaf packaging の音声 track の Object
    ///
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) はこの版で cmaf Object の MOQT
    /// datagram 配送を定義しない。本実装は互換のため、音声の datagram を subgroup stream
    /// と同じ音声の配送経路へ流す。映像の datagram はこの example が映像 datagram の
    /// 配送経路を持たないため、[`Self::Unsupported`] として扱う。
    CmafAudio {
        /// decode 済みの OBJECT_DATAGRAM ヘッダ (Object Properties を含む)
        datagram: ObjectDatagram,
        /// 圧縮された音声 payload (datagram 全体のうち header より後ろ)
        payload: &'a [u8],
    },
    /// cmaf packaging の音声 track が `streamMapping=object` のときの Object
    ///
    /// `object` モードの音声は Subgroup stream を Object ID 順に並べ替えて配送するため、
    /// datagram は同じ並べ替えに混ぜずに無視する。CMSF-02 §3.5 (Stream mapping) もこの版で
    /// cmaf Object の datagram 配送を定義していない。
    CmafAudioObjectMode {
        /// 対象トラックの alias (警告を 1 回に絞るために使う)
        track_alias: u64,
    },
    /// 引き継ぎ待ちの新しい PUBLISH の Object
    ///
    /// 旧 PUBLISH の drain が完了して handoff が activate されるまで保持する。
    Defer {
        /// 対象トラックの alias
        track_alias: u64,
    },
    /// メディアとして扱わない Object (Object Status のみ、未知の alias、wire の書式違反)
    Ignore,
}

/// 受信した datagram をメディアとしてどう扱うかを決める
///
/// `raw` は Session が OBJECT_DATAGRAM として受け入れた datagram 全体である。payload は
/// `ObjectDatagram::decode` が返す header の消費バイト数以降であり、`raw` の一部を指す
/// (datagram は 1 メッセージ = 1 データグラムであるため、残りはすべて payload である)。
///
/// 音声以外をメディアとして扱わないのは、LOC の映像が 1 group = 1 unidirectional stream で
/// 配送されるためである (draft-ietf-moq-loc-05 §4.2)。カタログも stream で届く。
///
/// `video_packaging` / `audio_packaging` は、購読している映像 / 音声の track の packaging
/// (未購読なら `None`) である。LOCMAF は Datagram Delivery Mode を使わない MUST NOT がある
/// ため (draft-einarsson-moq-locmaf-02 §3)、LOCMAF の track の datagram はメディアとして
/// 扱わない。cmaf の datagram 配送は CMSF-02 で定義されていないが、本実装は互換のため
/// 音声を cmaf の前段へ流す。
pub(super) fn plan_datagram<'a>(
    raw: &'a [u8],
    track_map: &HashMap<u64, TrackSubscription>,
    video_packaging: Option<MsfPackaging>,
    audio_packaging: Option<MsfPackaging>,
    audio_object_mode: bool,
) -> DatagramAction<'a> {
    // Session が同じバイト列を検証済みであるため、ここでの decode 失敗は実装の不整合を表す。
    // メディアを黙って落とさないよう警告する
    let Ok((datagram, header_len)) = ObjectDatagram::decode(raw) else {
        tracing::warn!("Failed to decode an object datagram the session already accepted");
        return DatagramAction::Ignore;
    };
    // Object Status のみの Object は payload を持たない (draft-ietf-moq-transport-23 §11.2.1)
    if datagram.status.is_some() {
        return DatagramAction::Ignore;
    }
    // 新しい PUBLISH の引き継ぎ待ちの datagram は、旧 PUBLISH の drain 完了前に
    // 配送しない。受信タスクの待機バッファへ移し、activate 後に配送する
    if track_map
        .get(&datagram.track_alias)
        .is_some_and(|subscription| subscription.handoff.is_some())
    {
        return DatagramAction::Defer {
            track_alias: datagram.track_alias,
        };
    }
    match track_map
        .get(&datagram.track_alias)
        .map(|subscription| subscription.kind)
    {
        Some(TrackKind::Audio) if matches!(audio_packaging, Some(MsfPackaging::Locmaf)) => {
            DatagramAction::Locmaf {
                track_alias: datagram.track_alias,
            }
        }
        Some(TrackKind::Audio) if matches!(audio_packaging, Some(MsfPackaging::Cmaf)) => {
            if audio_object_mode {
                DatagramAction::CmafAudioObjectMode {
                    track_alias: datagram.track_alias,
                }
            } else {
                DatagramAction::CmafAudio {
                    datagram,
                    payload: &raw[header_len..],
                }
            }
        }
        Some(TrackKind::Video) if matches!(video_packaging, Some(MsfPackaging::Locmaf)) => {
            DatagramAction::Locmaf {
                track_alias: datagram.track_alias,
            }
        }
        Some(TrackKind::Audio) => DatagramAction::DeliverAudio {
            datagram,
            payload: &raw[header_len..],
        },
        Some(TrackKind::Video | TrackKind::Catalog) => DatagramAction::Unsupported {
            track_alias: datagram.track_alias,
        },
        // SAP Type timeline の Object は Subgroup stream で届くものとして扱い、
        // datagram は使わない
        Some(TrackKind::SapTimeline) => DatagramAction::Ignore,
        // 再生・録画に使わない購読は datagram を無視する
        Some(TrackKind::Discard) => DatagramAction::Ignore,
        // 未知の alias は Session が Accepted にしないため到達しない
        None => DatagramAction::Ignore,
    }
}

/// 音声の Subgroup stream を処理するときに使う購読の状態
///
/// `header` は Group ID と Track Alias を持つ Subgroup ヘッダである。音声の配送は
/// [`AudioDelivery`] が担い、track ごとに最後に受信した位置は stream task 間で共有する。
pub(super) struct AudioSubgroupContext<'a> {
    /// この stream の Subgroup ヘッダ
    pub(super) header: &'a SubgroupHeader,
    /// 音声 Object の配送経路
    pub(super) delivery: &'a AudioDelivery<'a>,
    /// track ごとに最後に受信した Object の位置
    pub(super) last_received_locations: &'a std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// 購読した音声 track の packaging と CMAF Header の情報 (loc packaging の track は `None`)
    pub(super) audio: Option<MediaTrackSetup>,
}

/// 1 本の audio subgroup ストリームから音声パケットを順次デコードする
///
/// LOC draft-ietf-moq-loc-05 §4.1 (Application with one audio track) では「1 audio chunk = 1
/// Object = 1 Group」と例示されているが、防御的に subgroup 内の object をすべて処理する。
///
/// 配送 (録画、Audio Config の検証、デコード、フレーム送出) は [`AudioDelivery::deliver`] が
/// 行う。datagram で届く音声も同じ関数を通る。
pub(super) async fn decode_audio_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
    mut audio_decoder: Option<&mut AudioDecoder>,
    context: &AudioSubgroupContext<'_>,
) -> u64 {
    let delivery = context.delivery;
    // LOCMAF の音声は 1 本の subgroup stream が 1 group を運ぶため、group の再構成状態を
    // stream task に 1 つだけ持つ (draft-einarsson-moq-locmaf-02 §3)
    let mut locmaf_receiver = context
        .audio
        .as_ref()
        .filter(|setup| setup.is_locmaf())
        .and_then(|setup| setup.init())
        .map(|track| LocmafGroupReceiver::new(std::sync::Arc::clone(track)));
    // cmaf の音声は Object が moof + mdat そのものであり、Object 間の参照状態を持たない。
    // 初期化済み demuxer だけを stream task に 1 つ持つ
    let mut cmaf_receiver = context
        .audio
        .as_ref()
        .filter(|setup| setup.is_cmaf())
        .and_then(|setup| setup.init())
        .map(|track| CmafObjectReceiver::new(std::sync::Arc::clone(track)));
    let mut chunks: u64 = 0;
    loop {
        // 帰属判定の結果。`FilteredOut` / `Discarded` の Object は Application へ渡さない。
        let (object, deliver) = match read_subgroup_object(
            stream,
            data_plane,
            stream_id,
            sg_decoder,
            delivery.termination_tx,
        )
        .await
        {
            SubgroupObjectRead::Object { object, deliver } => (object, deliver),
            SubgroupObjectRead::Ended => return chunks,
            SubgroupObjectRead::DecodeFailed(e) => {
                tracing::warn!("Failed to decode audio object: {e}");
                return chunks;
            }
            SubgroupObjectRead::RegisterFailed(e) => {
                tracing::warn!("Failed to register audio object: {e}");
                return chunks;
            }
            SubgroupObjectRead::ReadFailed(e) => {
                log_failure(
                    format_args!("Failed to read audio object: {e}"),
                    is_transport_session_end(&e),
                );
                return chunks;
            }
        };
        // payload_length == 0 のオブジェクト (Object Status のみ) は実データが無く、
        // Audio Config を付与する意味がない (現行 publisher は実 payload 付きオブジェクトに
        // 付与する) ため、検証の前にスキップする
        if object.payload_length == 0 {
            // payload を持たない Object は Object Status であり、delta の参照連鎖を
            // 途切れさせる。LOCMAF では次の full chunk または rawBoxes Object から再開する
            if let Some(receiver) = locmaf_receiver.as_mut() {
                receiver.reset();
            }
            continue;
        }
        // `FilteredOut` / `Discarded` の Object でも payload は wire 上に存在するため
        // 読み出して消費する。残すと次の `try_decode_object` が ProtocolViolation になる。
        let payload = match read_subgroup_payload(stream, data_plane, stream_id, sg_decoder).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return chunks,
            Err(e) => {
                log_failure(
                    format_args!("Failed to read audio payload: {e}"),
                    is_transport_session_end(&e),
                );
                return chunks;
            }
        };
        // 配送しない Object (`FilteredOut` / `Discarded`) と payload を持たない Object は
        // Properties を解釈しないため、書式違反の検出対象外である (映像経路と同じ)。
        if !deliver {
            // 配送しない Object も delta の参照連鎖に含まれるため、LOCMAF では状態を捨てる
            if let Some(receiver) = locmaf_receiver.as_mut() {
                receiver.reset();
            }
            continue;
        }
        // 移行後の再購読で使う「最後に受信した位置」を記録する
        let location = subgroup_object_location(context.header, &object);
        record_last_location(context.last_received_locations, TrackKind::Audio, location);
        if let Some(receiver) = locmaf_receiver.as_mut() {
            // receiver は LOCMAF の track から作るため、ここで setup を 1 回だけ取る
            let setup = context
                .audio
                .as_ref()
                .filter(|setup| setup.is_locmaf())
                .expect("the receiver is created from the LOCMAF track");
            let unsupported = setup.unsupported.as_deref();
            if let Some(unsupported) = unsupported
                && unsupported.is_marked()
            {
                // 対応外になった track の Object は読み捨てる
                continue;
            }
            let track = setup
                .init()
                .expect("the receiver is created from the LOCMAF track");
            let decryption = setup.decryption();
            let timescale = track.track_defaults().timescale;
            match receiver.accept_object_bytes(object.object_id, payload) {
                LocmafObjectOutcome::Samples(samples) => {
                    if !delivery
                        .deliver_locmaf_object(
                            location,
                            &samples,
                            timescale,
                            audio_decoder.as_deref_mut(),
                            decryption,
                        )
                        .await
                    {
                        return chunks;
                    }
                }
                LocmafObjectOutcome::Dropped => {}
                LocmafObjectOutcome::UnsupportedCompositionOffset => {
                    if let Some(unsupported) = unsupported
                        && unsupported.mark()
                    {
                        tracing::error!(
                            "The LOCMAF audio track uses non-zero composition time offsets, which this subscriber does not support; discarding the track (location={location:?})"
                        );
                    }
                }
            }
            chunks += 1;
            continue;
        }
        if let Some(receiver) = cmaf_receiver.as_mut() {
            let setup = context
                .audio
                .as_ref()
                .expect("the receiver is created from the cmaf audio track");
            let unsupported = setup.unsupported.as_deref();
            let prft = setup
                .prft()
                .map(|state| state.as_ref())
                .expect("the cmaf audio track carries the prft state");
            if !deliver_cmaf_audio_object(
                location,
                &payload,
                CmafAudioReceiver {
                    receiver,
                    unsupported,
                    prft,
                    decryption: setup.decryption(),
                },
                delivery,
                audio_decoder.as_deref_mut(),
            )
            .await
            {
                return chunks;
            }
            chunks += 1;
            continue;
        }
        if !delivery
            .deliver_bytes(
                Some(location),
                object.properties_bytes.as_deref(),
                &payload,
                audio_decoder.as_deref_mut(),
            )
            .await
        {
            return chunks;
        }
        chunks += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(group_id: u64, object_id: u64, received_at_us: i64) -> AudioObjectModeObject {
        AudioObjectModeObject {
            group_id,
            object_id,
            payload: vec![0].into(),
            received_at_us,
        }
    }

    fn ready_ids(result: AudioObjectReorderResult) -> Vec<(u64, u64)> {
        result
            .ready
            .into_iter()
            .map(|object| (object.group_id, object.object_id))
            .collect()
    }

    /// 途中参加して最初の Object が Object 0 でない場合、期限までは保留し、期限後に
    /// 届いている Object を Object ID 順に流すこと
    #[test]
    fn audio_object_reorder_flushes_mid_group_pending_after_deadline() {
        let mut buffer = AudioObjectReorderBuffer::new();
        assert!(
            ready_ids(buffer.push(object(1, 2, 1_000), 1_000)).is_empty(),
            "Object 0 が無い間は保留すること"
        );
        assert!(
            ready_ids(buffer.push(object(1, 3, 2_000), 2_000)).is_empty(),
            "期限前の Object も保留すること"
        );
        let ready = ready_ids(buffer.push(object(1, 4, 30_000), 30_000));
        assert_eq!(
            ready,
            vec![(1, 2), (1, 3), (1, 4)],
            "期限を過ぎたら保留を含めて Object ID 順に流すこと"
        );
    }

    /// Object 1 の後に Object 0 が届いたら Object 0 → Object 1 の順に流すこと
    #[test]
    fn audio_object_reorder_orders_out_of_order_objects() {
        let mut buffer = AudioObjectReorderBuffer::new();
        assert!(ready_ids(buffer.push(object(1, 1, 0), 0)).is_empty());
        assert_eq!(
            ready_ids(buffer.push(object(1, 0, 1_000), 1_000)),
            vec![(1, 0), (1, 1)],
            "Object 0 が揃ったら保留中の Object 1 も続けて流すこと"
        );
    }

    /// Group が切り替わったら旧 Group の保留を先に流し、その後で新しい Group を始めること
    #[test]
    fn audio_object_reorder_flushes_old_group_before_new_group() {
        let mut buffer = AudioObjectReorderBuffer::new();
        assert!(ready_ids(buffer.push(object(1, 1, 0), 0)).is_empty());
        assert_eq!(
            ready_ids(buffer.push(object(2, 0, 1_000), 1_000)),
            vec![(1, 1), (2, 0)],
            "旧 Group の保留を配送してから新しい Group の Object 0 を流すこと"
        );
    }

    /// 同じ位置の Object を重複して受信したら 1 回だけ配送すること
    #[test]
    fn audio_object_reorder_drops_duplicates() {
        let mut buffer = AudioObjectReorderBuffer::new();
        assert_eq!(ready_ids(buffer.push(object(1, 0, 0), 0)), vec![(1, 0)]);
        let result = buffer.push(object(1, 0, 1_000), 1_000);
        assert!(result.ready.is_empty(), "重複を配送しないこと");
        assert_eq!(
            result
                .dropped
                .iter()
                .map(|object| object.object_id)
                .collect::<Vec<_>>(),
            vec![0],
            "重複を捨てたと記録すること"
        );
    }

    /// LOC 音声の録画 sample が独立した `Vec` を持つこと
    #[test]
    fn loc_audio_sample_uses_vec() {
        let sample = loc_audio_sample(Some(1), Some(48_000), None, AudioCodecKind::Opus, b"audio");
        assert!(
            matches!(sample.data, AudioSampleData::Vec(_)),
            "LOC 音声は送信した Bytes を共有せず Vec へ写すこと"
        );
    }

    /// CMAF / LOCMAF 音声の録画 sample が受信した `Bytes` を共有すること
    #[test]
    fn cmaf_audio_sample_shares_bytes() {
        let data = Bytes::from_static(b"audio");
        let ptr = data.as_ptr();
        let sample = LocmafSample {
            data: data.clone(),
            decode_time: 0,
            duration: 960,
            keyframe: true,
            composition_time_offset: None,
            encryption_info: None,
            wall_clock_us: None,
        };
        let recorded = cmaf_audio_sample(&sample, 48_000);
        match &recorded.data {
            AudioSampleData::Bytes(bytes) => {
                assert_eq!(
                    bytes.as_ptr(),
                    ptr,
                    "受信した Bytes の割り当てを共有すること"
                );
            }
            AudioSampleData::Vec(_) => panic!("CMAF / LOCMAF 音声は Bytes を共有すること"),
        }
    }

    /// moq-pub の builder が IMMUTABLE_PROPERTIES に置いた LOC プロパティを受信側が読めること
    ///
    /// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) は relay から見える不変の LOC
    /// Properties を IMMUTABLE_PROPERTIES (0x0B) の内側に置くことを SHOULD とする。
    /// moq-sub の受信・録画経路は `LocProperties` の accessor で最上位と内側の両方を探索する
    /// (draft-ietf-moq-transport-23 §10.7 (Immutable Properties) の "MUST search both")。
    #[test]
    fn builder_immutable_properties_are_read_by_the_receiver() {
        let video_config = vec![0x01u8, 0x02];
        let props = shiguredo_moqt::loc::LocProperties::video_object(
            1_700_000_000_000_000,
            Some(1_000_000),
            true,
            Some(&video_config),
        );
        let encoded = props
            .encode()
            .expect("映像 Object の LOC プロパティを encode できること");
        let (timestamp, timescale) = extract_timestamp_timescale(Some(&encoded))
            .expect("受信した LOC プロパティを decode できること");
        assert_eq!(timestamp, Some(1_700_000_000_000_000));
        assert_eq!(timescale, Some(1_000_000));
        assert_eq!(
            extract_video_config(Some(&encoded)).expect("Video Config を取得できること"),
            Some(video_config.clone()),
            "IMMUTABLE_PROPERTIES の内側の Video Config を取得できること"
        );
        assert_eq!(
            extract_video_keyframe(Some(&encoded)).expect("キーフレーム判定ができること"),
            Some(true),
            "IMMUTABLE_PROPERTIES の内側の Video Frame Marking からキーフレームを判定できること"
        );

        let opus_head = shiguredo_moqt::loc::audio_config::OpusHead::new(48_000, 1).encode();
        let props =
            shiguredo_moqt::loc::LocProperties::audio_object(960, Some(48_000), Some(&opus_head));
        let encoded = props
            .encode()
            .expect("音声 Object の LOC プロパティを encode できること");
        let (timestamp, timescale) = extract_timestamp_timescale(Some(&encoded))
            .expect("受信した LOC プロパティを decode できること");
        assert_eq!(timestamp, Some(960));
        assert_eq!(timescale, Some(48_000));
        assert_eq!(
            extract_audio_config(Some(&encoded)).expect("Audio Config を取得できること"),
            Some(opus_head),
            "IMMUTABLE_PROPERTIES の内側の Audio Config を取得できること"
        );
    }
}
