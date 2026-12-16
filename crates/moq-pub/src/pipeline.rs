//! publisher の全体パイプライン
//!
//! カメラ/マイクキャプチャ → 映像/音声エンコード → MOQT 送信の流れを、
//! sans-I/O な `shiguredo_moqt::session::core::Session` を駆動する
//! [`tokio_moq::moqt_client::MoqtClient`] と結線する。

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use shiguredo_audio_device::AudioFrameOwned;
use shiguredo_moqt::fetch_cache::{FetchPlan, FetchResponseEntry, MediaCache};
use shiguredo_moqt::moqt_uri::{ServerUrl, same_session_url};
use shiguredo_moqt::{
    audio_clock::{AudioTimestampClock, AudioTimestampOffsetStats},
    error::{
        REQUEST_DOES_NOT_EXIST, REQUEST_INVALID_FILTER, REQUEST_INVALID_RANGE,
        REQUEST_NOT_SUPPORTED,
    },
    loc::LocProperties,
    locmaf::{
        LocmafCenc, LocmafChunk, LocmafError, LocmafGroupState, LocmafObject, LocmafTencDefaults,
        LocmafTrackDefaults, LocmafTrexDefaults,
    },
    media_clock::WallClockMapper,
    message::ControlMessage,
    message::Fetch,
    message::common::Location,
    message::common::TrackNamespace,
    message_parameter::{LocationFilter, LocationFilterContext, MessageParameters},
    msf::CmsfContentProtection,
    msf::MSF_CATALOG_TRACK_NAME,
    msf::MsfPackaging,
    msf::StreamMapping,
    msf::serialize_catalog_namespace,
    name::serialize_namespace,
    session::types::DataStreamId,
    session::types::SessionEvent,
    stream::encoder::FetchObjectInput,
    stream::subgroup::SubgroupIdMode,
    track_properties::{
        PROP_DYNAMIC_GROUPS, PROP_MAX_CACHE_DURATION, TrackProperties, TrackProperty,
        TrackPropertyValue,
    },
};
// テストのフィクスチャ (URL のパース) だけで使う
use moq_cenc::cenc::{self, SampleEncryption, TrackEncryption};
use moq_cenc::key::ClearKey;
use moq_cenc::nal::{self, NalCodec};
#[cfg(test)]
use shiguredo_moqt::moqt_uri::parse_url;
use shiguredo_moqt::msf::catalog_builder::{
    AudioTrackParams, CATALOG_PUBLISHER_PRIORITY, CatalogSyncParams, VideoTrackParams,
    build_catalog_json,
};
use shiguredo_moqt::msf::group::{
    GopTracker, accepts_new_group_request, catalog_max_duration_ms, keyframe_interval_frames,
};
use shiguredo_mp4::boxes::{PsshBox, SampleEntry, Subsample};
use shiguredo_video_device::VideoFrameOwned;
use tokio::sync::{mpsc, oneshot, watch};

use crate::audio_capture;
use crate::capture;
use crate::catalog;
use crate::cli::{Config, DrmSystem, Packaging, VideoCodec};
use crate::cmaf::{CmafAudioReader, CmafVideoReader, LocmafInput};
use crate::cmaf_packaging::{self, CMAF_TRACK_ID, ChunkWriter};
use crate::datagram_writer::DatagramWriter;
use crate::drm::{self, DrmOptions};
use crate::locmaf_packaging::{self, LocmafWriter};
use shiguredo_moqt::playout::publish_catch_up::{
    AudioPublishCatchUp, AudioPublishCatchUpChunk, AudioPublishCatchUpFrame,
    AudioPublishCatchUpSendComplete, AudioPublishCatchUpSendStart, AudioPublishCatchUpStats,
};
use shiguredo_moqt::playout::splice_fade::{AudioSpliceEdge, fade_splice_edge_i16};

use crate::encoder::audio::AudioEncoder;
use crate::encoder::{self, EncodedFrame};
use crate::error::{Error, Result};
use crate::fake_audio_capture;
use crate::fake_capture;
use crate::group_id;
use crate::mp4;
use crate::stream_writer::SubgroupWriter;
use tokio_moq::error::TransportError;
use tokio_moq::error::session_error_code;
use tokio_moq::moqt_client::{
    ClientEvent, DataPlaneHandle, FetchResponseWriter, IncomingRequest, MoqtClient,
    ObjectFilterOutcome,
};
use tokio_moq::transport::{self, StreamHandle};
use tokio_moq::webtransport::WtSessionState;
use tokio_moq::{
    ConnectParams, MigrationDeadline, MigrationLimiter, MigrationScope, RetryPolicy, Transport,
    connect_with_retry,
};

/// 映像キャプチャの寿命管理
///
/// フィールドは読み出さないが、この値が drop されるまでキャプチャを保持する。
#[expect(dead_code, reason = "キャプチャを drop まで保持するため")]
enum VideoCaptureGuard {
    Real(shiguredo_video_device::VideoCapture),
    Fake(fake_capture::FakeCapture),
}

/// パイプラインへ渡す映像入力
///
/// カメラ / 疑似キャプチャは生フレームを渡し、MP4 パススルーはエンコード済みサンプルを、
/// MP4 再エンコードは入力のメディア時刻付きの生フレームを渡す。
pub(crate) enum VideoInput {
    /// キャプチャした生フレーム (エンコード前)
    Raw(VideoFrameOwned),
    /// エンコード済みサンプル (MP4 パススルー)
    Encoded(EncodedFrame),
    /// デコード済みの生フレーム (MP4 再エンコード)
    Reencode {
        /// 生フレーム
        frame: VideoFrameOwned,
        /// 入力トラックの timescale 単位のタイムスタンプ (PTS)
        timestamp: u64,
    },
    /// CMAF chunk (LOCMAF packaging)
    ///
    /// 入力の fMP4 を LOCMAF の Object として送る。エンコーダは通さない。
    Locmaf(LocmafInput),
}

/// パイプラインへ渡す音声入力
///
/// カメラ / 疑似キャプチャは生フレームを渡し、MP4 再エンコードは入力のメディア時刻付きの
/// PCM フレームを渡す。
pub(crate) enum AudioInput {
    /// キャプチャした音声フレーム
    Raw(AudioFrameOwned),
    /// デコード済みの PCM フレーム (MP4 再エンコード)
    Reencode {
        /// PCM フレーム
        frame: AudioFrameOwned,
        /// 入力トラックの timescale 単位のタイムスタンプ
        timestamp: u64,
    },
    /// CMAF chunk (LOCMAF packaging)
    ///
    /// 入力の fMP4 を LOCMAF の Object として送る。音声エンコーダを通さず、LOC property も
    /// 載せない。
    Locmaf(LocmafInput),
}

/// カタログトラックの Track Alias
const CATALOG_TRACK_ALIAS: u64 = 0;
/// 映像トラックの Track Alias
const VIDEO_TRACK_ALIAS: u64 = 1;
/// 音声トラックの Track Alias
const AUDIO_TRACK_ALIAS: u64 = 2;
/// デフォルトの Publisher Priority
const DEFAULT_PUBLISHER_PRIORITY: u8 = 128;
/// PUBLISH_DONE の Status Code: GOING_AWAY (draft-ietf-moq-transport-23 §16.12.3 (PUBLISH_DONE Codes))
/// シャットダウン時は GOAWAY 送出に先立ち各 subscription を GOING_AWAY で終了する。
const PUBLISH_DONE_GOING_AWAY: u64 = 0x4;
/// 音声サンプリングレート (Hz)
const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 音声チャンネル数 (mono)
const AUDIO_CHANNELS: u8 = 1;
/// MSF channelConfig (mono)
///
/// draft-ietf-moq-msf-02 §5.2.30 (Channel configuration) では string 表現。一次資料の例では "2" を使用。
const AUDIO_CHANNEL_CONFIG: &str = "1";
/// 音声トラック名
pub(crate) const AUDIO_TRACK_NAME: &str = "audio";
/// カタログのレンダーグループ
///
/// 音声と映像を同時に再生させるため、両トラックに同じ値を載せる
/// (draft-ietf-moq-msf-02 §5.2.12 (Render group))。
const CATALOG_RENDER_GROUP: u64 = 1;

/// カタログを送り直す間隔
///
/// draft-ietf-moq-msf-02 §5 (Catalog) は、配信網の cache から落ちうる時間が過ぎたときに
/// カタログを publish し直すことを SHOULD とする。後から購読を始めた相手は relay の cache に
/// 残っているカタログを FETCH で取得するため、cache から落ちる前に新しい Group で送り直す。
/// relay の cache が既定で保持する時間 (10 分程度) より十分短く、かつ送り直しの負荷が
/// 問題にならない 30 秒にする。
const CATALOG_REPUBLISH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// 音声の配信の遅れの内訳をログへ出す間隔 (ミリ秒)
const AUDIO_STATS_INTERVAL_MS: u64 = 10_000;

/// 制御メッセージの応答を待つ上限 (ミリ秒)
///
/// draft-ietf-moq-transport-23 §9 (Control Messages): PUBLISH などの制御メッセージを送った
/// 後、peer の応答をこの時間待つ。応答を返さない peer に移行処理が引きずられないよう、
/// 移行先の session にも同じ値を設定する。
const CONTROL_MESSAGE_TIMEOUT_MS: u64 = 30_000;

/// data stream の進捗を待つ上限 (ミリ秒)
///
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の DATA_STREAM_TIMEOUT に
/// 対応する。subgroup stream の書き込みが止まったままにならないよう設定する。
const DATA_STREAM_TIMEOUT_MS: u64 = 30_000;

/// GOAWAY による移行を制限する時間窓
///
/// 移行先がまた GOAWAY を返す構成では、移行を無制限に繰り返すと再接続ストームになる。
/// この時間窓の中で [`MAX_MIGRATIONS_PER_WINDOW`] 回を超える移行を拒否する。
const MIGRATION_LIMIT_WINDOW: Duration = Duration::from_secs(600);

/// 時間窓内で許す移行回数
const MAX_MIGRATIONS_PER_WINDOW: usize = 5;

/// URL ごとの side session タスクから main ループへ送るイベントのチャネル容量
///
/// side session の session イベントは 1 本の session から順に届き、Object の送信経路のように
/// まとめて届くことはない。詰まった場合は side session の受信を止めて main ループの処理を
/// 待つため、小さな容量で十分である。
const REQUEST_MIGRATION_EVENT_CHANNEL_SIZE: usize = 32;

/// URL ごとに共有する side session へ送るコマンドのチャネル容量
///
/// 移行できる track は映像 / 音声 / カタログの 3 本だけであり、同時に溜まるコマンドも
/// その本数に収まる。session の確立中に 2 本目以降のコマンドが届いても捨てないよう、
/// 全 track 分を格納できる容量にする。
const REQUEST_MIGRATION_COMMAND_CHANNEL_SIZE: usize = 4;

/// 移行の PUBLISH 失敗後に接続からやり直すときの初回待ち時間
const MIGRATION_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(100);

/// 移行の PUBLISH 失敗後に接続からやり直すときの待ち時間の上限
const MIGRATION_RETRY_MAX_DELAY: Duration = Duration::from_secs(1);

/// 停滞の切り分け用の診断ログを出すかどうか。
///
/// `MOQT_PUBLISH_DIAG=1` を設定したときだけ有効にする。100ms ごとに
/// publish ループの進み具合を出すため、常時有効にすると計測そのものが結果を歪める。
fn publish_diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MOQT_PUBLISH_DIAG").is_ok_and(|v| v == "1"))
}

/// Session が指示した reset の対象が、この example が開いたままの subgroup stream かを返す
///
/// Session は delivery timeout による reset で stream 追跡を残し、I/O 層からの
/// `send_data_stream_closed` を待つ。一方で app 発の reset (`reset_outgoing_data_stream_*`)
/// や fill fetch stream の reset、malformed 検出では追跡を除去済みであり、通知すると
/// 未知 stream id でセッションを閉じてしまう。追跡が残る経路と除去済みの経路は
/// イベントから区別できないため、「自分が開いたままの subgroup stream に一致するか」で
/// 通知の要否を決める。
fn reset_targets_open_subgroup(
    current_video_writer: Option<&SubgroupWriter>,
    current_audio_writer: Option<&SubgroupWriter>,
    stream_id: DataStreamId,
) -> bool {
    current_video_writer.is_some_and(|writer| writer.stream_id() == stream_id)
        || current_audio_writer.is_some_and(|writer| writer.stream_id() == stream_id)
}

/// Session が指示した data stream の reset を I/O 層として実施する
///
/// この example が保持する subgroup stream のうち `stream_id` に一致するものを
/// RESET_STREAM で閉じ、Session へ終端を通知する。一致しない場合 (既に閉じた stream や
/// fill fetch stream) は何もしない。Session 側で追跡を除去済みの reset 経路では
/// `send_data_stream_closed` が未知 stream id でセッションを閉じるため、
/// 自分が開いたままの stream にだけ通知する。
///
/// 戻り値は「publish ループを抜けるか」。transport の終了 (`ConnectionClosed`) は
/// セッション終了として扱い、それ以外のエラーは呼び出し元へ伝播させる。
async fn reset_open_subgroup_stream(
    current_video_writer: &mut Option<SubgroupWriter>,
    current_audio_writer: &mut Option<SubgroupWriter>,
    stream_id: DataStreamId,
    error_code: u64,
    reliable_size: Option<u64>,
    tracking: shiguredo_moqt::session::types::ResetTracking,
) -> Result<bool> {
    // Session 側で追跡を除去済みの reset 経路 (app 発の reset / fill fetch stream /
    // malformed 検出) では send_data_stream_closed が未知 stream id でセッションを閉じる。
    // 自分が開いたままの stream にだけ通知する
    let applies = reset_targets_open_subgroup(
        current_video_writer.as_ref(),
        current_audio_writer.as_ref(),
        stream_id,
    );
    if !applies {
        tracing::debug!(
            "ResetDataStream is not for an open subgroup stream of this example: stream_id={}",
            stream_id.0
        );
        return Ok(false);
    }
    let writer = if current_video_writer
        .as_ref()
        .is_some_and(|writer| writer.stream_id() == stream_id)
    {
        current_video_writer.take()
    } else {
        current_audio_writer.take()
    }
    .expect("applies is true only when an open subgroup stream matches");
    match writer
        .reset_by_session(error_code, reliable_size, tracking)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "Reset subgroup stream on session request: stream_id={}, error_code={:#x}",
                stream_id.0,
                error_code
            );
            Ok(false)
        }
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            Ok(true)
        }
        Err(e) if is_peer_stream_reset(&e) => {
            // peer が既に当該ストリームを cancel している。該当ストリームは終端済みであり
            // セッションは継続するため、後始末を続ける
            tracing::info!("Subgroup stream was already reset by peer");
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// `MAX_CACHE_DURATION` を告知する Track Properties を作る
///
/// draft-ietf-moq-transport-23 §10.3 (MAX CACHE DURATION): 保持した Object を配れる時間を
/// ミリ秒で示す。この example は `--cache-duration` の時間窓だけ保持するため、同じ値を
/// 告知する。告知しないと購読者と relay が「いつまで FETCH で配れるか」を知れない。
fn cache_duration_properties(cache_duration_ms: u64) -> TrackProperties {
    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: PROP_MAX_CACHE_DURATION,
        value: TrackPropertyValue::VarInt(cache_duration_ms),
    });
    properties
}

/// 映像トラックに載せる Track Properties
///
/// draft-ietf-moq-transport-23 §10.6 (DYNAMIC_GROUPS) の `DYNAMIC_GROUPS=1` を告知し、
/// 購読者からの `NEW_GROUP_REQUEST` (§9.19.19) に応じて Group を動的に開始できることを
/// 示す。購読者は `DYNAMIC_GROUPS=1` を知らないと REQUEST_UPDATE で `NEW_GROUP_REQUEST` を
/// 送れないため、PUBLISH と SUBSCRIBE_OK の両方で告知する (§3.5.1)。音声とカタログの
/// トラックには載せない。
///
/// `MAX_CACHE_DURATION` は映像 / 音声のどちらにも載せる (保持するのはメディアだけである)。
fn video_track_properties(cache_duration_ms: u64) -> TrackProperties {
    let mut properties = cache_duration_properties(cache_duration_ms);
    properties.push(TrackProperty {
        prop_type: PROP_DYNAMIC_GROUPS,
        value: TrackPropertyValue::VarInt(1),
    });
    properties
}

/// 映像トラックの PUBLISH に載せる Track Properties を入力モードから決める
///
/// MP4 / CMAF のパススルーはエンコーダを使わずキーフレームを要求できないため、
/// 購読者からの `NEW_GROUP_REQUEST` に応じて Group を開始できない。できないことを告知
/// しないよう、`DYNAMIC_GROUPS` は映像をエンコードするときだけ載せる。
/// `MAX_CACHE_DURATION` はパススルーでも保持するため載せる。
fn video_publish_properties(video_passthrough: bool, cache_duration_ms: u64) -> TrackProperties {
    if video_passthrough {
        cache_duration_properties(cache_duration_ms)
    } else {
        video_track_properties(cache_duration_ms)
    }
}

/// 映像をエンコーダなしで入力からそのまま配信するか
///
/// MP4 パススルー (`--input-mp4`) と CMAF 入力 (`--input-cmaf`) はキーフレームを
/// 要求できないため、`DYNAMIC_GROUPS` を告知せず `NEW_GROUP_REQUEST` も受け付けない。
fn video_passthrough(config: &Config) -> bool {
    config.input_mp4.is_some() || config.input_cmaf.is_some()
}

/// SUBSCRIBE_OK に載せる Track Properties
///
/// 映像トラックには PUBLISH と同じ `DYNAMIC_GROUPS=1` を載せる。購読者はこの値で publisher が
/// 動的 Group に対応しているかを知り (draft-ietf-moq-transport-23 §3.5.1)、REQUEST_UPDATE で
/// `NEW_GROUP_REQUEST` を送れるようになる (§9.19.19 の MUST NOT)。音声トラックには
/// `MAX_CACHE_DURATION` だけを載せ、カタログには何も載せない。
fn subscribe_ok_properties(
    track: PublishedTrack,
    video_passthrough: bool,
    cache_duration_ms: u64,
) -> TrackProperties {
    match track {
        PublishedTrack::Video => video_publish_properties(video_passthrough, cache_duration_ms),
        PublishedTrack::Audio => cache_duration_properties(cache_duration_ms),
        PublishedTrack::Catalog => TrackProperties::new(),
    }
}

/// 受信したパラメータから、映像のキーフレーム要求として受け付ける `NEW_GROUP_REQUEST` を取り出す
///
/// `can_force_keyframe` は要求を映像のキーフレーム要求として扱えるかどうかである。映像
/// トラック宛てであっても、キーフレームを強制できない経路 (MP4 / CMAF パススルー) では扱わない。
/// 値が 0 (購読者が Group の情報を持たない) か、現在の Group より大きいときだけ受け付ける
/// (draft-ietf-moq-transport-23 §9.19.19)。受け付けない要求は debug ログに残す。
/// 呼び出し側は購読が成立した後に [`GopTracker::request_new_group`] を呼ぶ。
fn accepted_new_group_request(
    can_force_keyframe: bool,
    parameters: &MessageParameters,
    started_video_group_id: Option<u64>,
) -> Option<u64> {
    let next_group_id = parameters.new_group_request()?;
    if !can_force_keyframe {
        tracing::debug!(
            "Ignoring NEW_GROUP_REQUEST that cannot force a video keyframe: \
             next_group_id={next_group_id}"
        );
        return None;
    }
    if accepts_new_group_request(next_group_id, started_video_group_id) {
        return Some(next_group_id);
    }
    tracing::debug!(
        "Ignoring NEW_GROUP_REQUEST that does not ask for a future group: \
         next_group_id={next_group_id}, current={started_video_group_id:?}"
    );
    None
}

/// カタログ JSON を組み立てるための入力
///
/// 起動時と GOAWAY 移行後の双方で同じ入力から MSF カタログを組み立てる。移行先の `cat` が
/// 変わったときは authInfo を載せ替える必要があるため
/// (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))、エンコーダ / MP4 リーダーへの参照では
/// なく、組み立てに必要な値だけを所有して保持する。
/// packaging と CMAF Header は [`CatalogVideoTrack`] / [`CatalogAudioTrack`] が保持し、
/// [`CatalogContext::track_params`] が [`VideoTrackParams`] / [`AudioTrackParams`] へ渡す。
struct CatalogContext {
    /// Track Namespace の draft-ietf-moq-msf-02 §5.2.2 (Track namespace) の `/` 区切り表現
    namespace_text: String,
    /// 映像トラック名
    track_name: String,
    /// 音声・映像で共通の同期用メタデータ
    sync: CatalogSyncParams,
    /// カタログに載せる映像トラック (映像を配信しない場合は `None`)
    video: Option<CatalogVideoTrack>,
    /// カタログに載せる音声トラック (音声を配信しない場合は `None`)
    audio: Option<CatalogAudioTrack>,
    /// カタログ root に載せる Content Protection
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections): 保護された track を持つ配信は、
    /// root の配列に DRM システムごとの entry を載せる。平文の配信では空。
    content_protections: Vec<CmsfContentProtection>,
}

/// カタログに載せる映像トラックの値
struct CatalogVideoTrack {
    /// このトラックの packaging
    packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) の生 bytes
    ///
    /// `locmaf` のときだけ `Some` になり、カタログの inline の initDataList entry に載る。
    init_segment: Option<Vec<u8>>,
    /// RFC 6381 形式の codec 文字列 (例: `av01.0.08M.08`)
    codec: String,
    /// 映像幅 (px)
    width: u32,
    /// 映像高さ (px)
    height: u32,
    /// フレームレート
    ///
    /// `locmaf` ではカタログに載せないため `None` になる。
    fps: Option<u32>,
    /// 単位は kbps。
    bitrate: u32,
    /// 映像トラックの最大 Group 長 (ms)
    ///
    /// `maxGopDuration` / `maxGroupDuration` に同じ値を載せる。Group 長を宣言しない経路
    /// (MP4 パススルー) では `None`。
    max_group_duration_ms: Option<u64>,
    /// LOC packaging の Object を MOQT Stream へ割り当てるモード
    stream_mapping: StreamMapping,
    /// キーフレームの Object に Video Config を載せるか (catalog の initRef の判定に使う)
    video_config_in_objects: bool,
    /// この track が参照する Content Protection エントリの `refID`
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.2 (Content Protection Reference IDs): 保護された track だけが
    /// root の entry を参照する。平文の track は `None`。
    content_protection_ref_ids: Option<Vec<String>>,
}

/// カタログに載せる音声トラックの値
struct CatalogAudioTrack {
    /// このトラックの packaging
    packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) の生 bytes
    ///
    /// `locmaf` のときだけ `Some` になる。`--input-cmaf-audio` の音声トラック、または
    /// `--input-cmaf` と併用した音声トラックで設定する。
    init_segment: Option<Vec<u8>>,
    /// RFC 6381 形式の codec 文字列 (例: `opus`)
    codec: String,
    /// サンプリングレート (Hz)
    samplerate: u32,
    /// MSF の channelConfig (mono = "1")
    channel_config: String,
    /// 単位は kbps。
    bitrate: u32,
    /// Object に Audio Config を載せるか (catalog の initRef の判定に使う)
    audio_config_in_objects: bool,
    /// この track が参照する Content Protection エントリの `refID`
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.2 (Content Protection Reference IDs): 保護された track だけが
    /// root の entry を参照する。平文の track は `None`。
    content_protection_ref_ids: Option<Vec<String>>,
}

impl CatalogContext {
    /// カタログの track パラメータを組み立てる
    ///
    /// 戻り値は [`VideoTrackParams`] と [`AudioTrackParams`] であり、
    /// どちらも `self` の文字列を借用する。
    fn track_params(&self) -> (Option<VideoTrackParams<'_>>, Option<AudioTrackParams<'_>>) {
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
    /// 送信は行わない (送信は [`catalog::send_catalog`] / [`republish_catalog_at_group`])。
    fn json(&self, cat_tokens: &[Vec<u8>]) -> Result<Vec<u8>> {
        let (video, audio) = self.track_params();
        build_catalog_json(
            video.as_ref(),
            audio.as_ref(),
            self.sync,
            cat_tokens,
            &self.content_protections,
        )
        .map_err(Error::from)
    }
}

/// 送信できる状態のカタログ
struct PublishedCatalog {
    /// 最後に送ったカタログ Object の Group ID
    group_id: u64,
    /// 送ったカタログ JSON
    json: Vec<u8>,
}

/// カタログ Object を送出した結果
///
/// 購読フィルタの結果とワイヤ送信のエラーを分けて持つ。filter が Pass でも送信に失敗した
/// 場合、購読者の Largest Object の記録条件には影響するため、結果を捨てられない。
struct CatalogPublishResult {
    /// PUBLISH 購読のフィルタ結果 (判定まで進まなかった場合は `None`)
    publish_filter: Option<ObjectFilterOutcome>,
    /// PUBLISH 側のワイヤ送信エラー
    publish_error: Option<Error>,
    /// 受信 SUBSCRIBE の購読のどれかでフィルタを通過したか
    peer_filter_passed: bool,
    /// 受信 SUBSCRIBE の購読のどれかに正常に送出したか
    peer_delivered: bool,
}

impl CatalogPublishResult {
    /// 何も送出しなかった結果
    fn empty() -> Self {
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
    fn publish_delivered(&self) -> bool {
        self.publish_filter == Some(ObjectFilterOutcome::Pass) && self.publish_error.is_none()
    }

    /// 完全カタログを PUBLISH または受信 SUBSCRIBE の購読に正常に送出したか
    fn delivered(&self) -> bool {
        self.publish_delivered() || self.peer_delivered
    }

    /// PUBLISH または受信 SUBSCRIBE の購読のどれかでフィルタを通過したか
    fn filter_passed(&self) -> bool {
        self.publish_filter == Some(ObjectFilterOutcome::Pass) || self.peer_filter_passed
    }
}

/// カタログの公開状態 (I/O を持たない)
///
/// cmaf ではカタログを配信開始時に確定せず、最初の sample が揃ってから確定する。
/// そのため「送信できるカタログ (`published`)」「最後に公開した Location」「完全カタログの
/// 初回送出が完了したか」を分けて持つ。loc も同じ型を使い、起動時の送信結果から
/// 公開済みの状態で始める。
struct CatalogPublication {
    /// 送信できるカタログ (未確定の場合は `None`)
    published: Option<PublishedCatalog>,
    /// 最後に公開したカタログ Object の Location (未公開の場合は `None`)
    location: Option<Location>,
    /// 完全カタログの初回送出が完了したか
    initially_delivered: bool,
}

impl CatalogPublication {
    /// カタログ未確定の状態を作る (cmaf)
    fn deferred() -> Self {
        Self {
            published: None,
            location: None,
            initially_delivered: false,
        }
    }

    /// 起動時にカタログを送信済みの状態を作る (loc)
    fn initial(group_id: u64, json: Vec<u8>, location: Location) -> Self {
        Self {
            published: Some(PublishedCatalog { group_id, json }),
            location: Some(location),
            initially_delivered: true,
        }
    }

    /// カタログを確定する (Group ID の払い出しまでは済んでいる前提)
    fn confirm(&mut self, group_id: u64, json: Vec<u8>) {
        self.published = Some(PublishedCatalog { group_id, json });
        self.location = None;
        self.initially_delivered = false;
    }

    /// カタログを送信してよいか (送り直しと `cat_tokens_changed` の作り直しの判定)
    fn can_republish(&self) -> bool {
        self.published.is_some()
    }

    /// メディアの Object を公開できるか
    ///
    /// 完全カタログの初回送出が完了するまでは公開しない。`location` は filter 通過後に
    /// 送信が失敗しても更新され得るため、location の有無ではなく初回送出の完了で判定する。
    fn can_publish_media(&self) -> bool {
        self.published.is_some() && self.initially_delivered
    }

    /// 送信できるカタログ JSON
    fn json(&self) -> Option<&[u8]> {
        self.published
            .as_ref()
            .map(|catalog| catalog.json.as_slice())
    }

    /// 次に送るカタログの Group ID の元になる、最後に送った Group ID
    fn group_id(&self) -> Option<u64> {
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
    fn record_publish_result(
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
struct CatalogState {
    /// カタログの組み立てに使う入力
    context: CatalogContext,
    /// 公開状態
    publication: CatalogPublication,
}

impl CatalogState {
    /// cmaf / locmaf のカタログ状態を作る (カタログは確定まで未公開になる)
    fn deferred(context: CatalogContext) -> Self {
        Self {
            context,
            publication: CatalogPublication::deferred(),
        }
    }

    /// 送信できるカタログ JSON
    fn json(&self) -> Option<&[u8]> {
        self.publication.json()
    }
}

/// カタログをカタログ確定まで遅延する packaging か
///
/// cmaf と locmaf は、最初の sample から init segment を作るため、起動時にはカタログを
/// 確定できない。
fn is_deferred_packaging(packaging: Packaging) -> bool {
    matches!(packaging, Packaging::Cmaf | Packaging::Locmaf)
}

/// カタログの track が使う packaging を返す
///
/// moq-pub は 1 つの配信で映像 / 音声に同じ packaging を使うため、先頭の track から決める。
/// track が 1 つも無い場合はカタログを組み立てられないため、loc として扱う (呼び出し前に
/// カタログの構築が成功していることが前提である)。
fn catalog_packaging(context: &CatalogContext) -> Packaging {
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

/// cmaf / locmaf のカタログ確定までの保持量の上限 (sample 数)
///
/// 映像の最初のキーフレームと音声の最初の sample が揃わないまま入力を読み続けないための
/// 期限である。設定値から一意に導けないため定数にする。目安は 30 fps で 20 秒分である。
const CMAF_MAX_BUFFERED_SAMPLES: usize = 600;

/// cmaf / locmaf のカタログ確定までの保持量の上限 (エンコード済み payload の合計バイト数)
///
/// metadata (Timestamp / sample entry / 組み立て後の moof + mdat) は含めない。
const CMAF_MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;

/// cmaf / locmaf のカタログ確定の契機と保持量の上限を判定する状態 (I/O を持たない)
///
/// 疑似キャプチャの入力とイベントの到着順は `run_publisher_loop` の `select!` で決まらず、
/// モックも使えないため、判断だけを型に切り出して単体テストで固定する。
struct CmafCatalogGate {
    /// 映像 track を配信するか (最初のキーフレームを待つ)
    video_required: bool,
    /// 音声 track を配信するか (最初の sample を待つ)
    audio_required: bool,
    /// 映像の最初のキーフレームを保持したか
    video_sample_recorded: bool,
    /// 音声の最初の sample を保持したか
    audio_sample_recorded: bool,
    /// 保持している sample 数 (全 track の合計)
    buffered_samples: usize,
    /// 保持しているエンコード済み payload の合計バイト数
    buffered_bytes: usize,
}

impl CmafCatalogGate {
    /// 配信する track からゲートを作る
    fn new(video_required: bool, audio_required: bool) -> Self {
        Self {
            video_required,
            audio_required,
            video_sample_recorded: false,
            audio_sample_recorded: false,
            buffered_samples: 0,
            buffered_bytes: 0,
        }
    }

    /// 映像 sample を保持するかを決め、保持する場合は保持量へ加算する
    ///
    /// 最初のキーフレームより前の sample は捨て、契機にも保持量にも数えない。戻り値が
    /// `false` の sample は buffer へ積まない。
    fn record_video_sample(&mut self, keyframe: bool, size: usize) -> Result<bool> {
        if !self.video_sample_recorded {
            if !keyframe {
                // 先頭の映像 sample がキーフレームでない場合は捨てる。キーフレームが届かない
                // まま入力が尽きた場合は確定できないため、呼び出し側がエラーにする
                return Ok(false);
            }
            self.video_sample_recorded = true;
        }
        self.add_sample(size)?;
        Ok(true)
    }

    /// 音声 sample を保持量へ加算する
    fn record_audio_sample(&mut self, size: usize) -> Result<()> {
        self.audio_sample_recorded = true;
        self.add_sample(size)
    }

    /// 保持量を加算し、上限を超えていれば英語のエラーを返す
    fn add_sample(&mut self, size: usize) -> Result<()> {
        self.buffered_samples = self
            .buffered_samples
            .checked_add(1)
            .ok_or_else(|| Error::Other("the CMAF sample buffer count overflowed".to_string()))?;
        self.buffered_bytes = self
            .buffered_bytes
            .checked_add(size)
            .ok_or_else(|| Error::Other("the CMAF sample buffer size overflowed".to_string()))?;
        if self.buffered_samples > CMAF_MAX_BUFFERED_SAMPLES {
            return Err(Error::Other(format!(
                "cannot finalize the CMAF catalog: more than {CMAF_MAX_BUFFERED_SAMPLES} samples were buffered before the required initialization samples arrived"
            )));
        }
        if self.buffered_bytes > CMAF_MAX_BUFFERED_BYTES {
            return Err(Error::Other(format!(
                "cannot finalize the CMAF catalog: more than {CMAF_MAX_BUFFERED_BYTES} bytes of samples were buffered before the required initialization samples arrived"
            )));
        }
        Ok(())
    }

    /// 有効な track の最初の保持 sample が揃ったか
    fn is_ready(&self) -> bool {
        (!self.video_required || self.video_sample_recorded)
            && (!self.audio_required || self.audio_sample_recorded)
    }

    /// 保持量を 0 に戻す (カタログ公開後に buffer を送り終えたとき)
    fn clear_buffered(&mut self) {
        self.buffered_samples = 0;
        self.buffered_bytes = 0;
    }
}

/// cmaf のカタログ確定まで保持する 1 sample
struct BufferedCmafSample {
    /// エンコード済み payload
    data: Vec<u8>,
    /// キーフレームの Video Config (音声と非キーフレームでは `None`)
    ///
    /// カタログ公開後に保持 sample を送るとき、映像のキーフレームごとに sample entry を
    /// 組み直して配信中の変化を検出する。保持した時点の Video Config を捨てると、
    /// 組み直しが「Video Config が無い」エラーになり、AV1 / H.264 / H.265 の保持 sample を
    /// 送出できなくなるため、値をそのまま保持する。
    video_config: Option<Vec<u8>>,
    /// LOC 経路で Timestamp として送る値 (tfdt の元になる)
    timestamp: u64,
    /// キーフレームかどうか
    keyframe: bool,
    /// 音声の 1 sample 分の尺 (マイクロ秒)。映像では 0
    ///
    /// カタログ公開後に音声の送出統計 (`AudioPublishCatchUp`) を記録するために使う。
    duration_us: u64,
}

/// cmaf でカタログ確定まで保持する sample
#[derive(Default)]
struct CmafMediaBuffer {
    /// 映像の保持 sample (元の順序)
    video: VecDeque<BufferedCmafSample>,
    /// 音声の保持 sample (元の順序)
    audio: VecDeque<BufferedCmafSample>,
}

impl CmafMediaBuffer {
    /// 保持している sample が 1 つも無いか
    fn is_empty(&self) -> bool {
        self.video.is_empty() && self.audio.is_empty()
    }
}

/// cmaf / locmaf の chunk 組み立て
enum DeferredTrackWriter {
    /// cmaf の moof + mdat
    Cmaf(ChunkWriter),
    /// locmaf の locmafHeader + mdat
    Locmaf(LocmafWriter),
}

/// ライブ LOCMAF の暗号化に使う値
struct LiveEncryption {
    /// ClearKey の KID と鍵
    key: ClearKey,
    /// tenc に写す値
    track: TrackEncryption,
    /// LOCMAF の track 既定値に写す tenc
    tenc: LocmafTencDefaults,
    /// init segment とカタログに載せる pssh
    pssh: PsshBox,
}

/// ライブ LOCMAF の per-sample IV の長さ (bytes)
///
/// `tenc.default_Per_Sample_IV_Size` と、実際に暗号化で使う IV の長さを揃える。
const LIVE_LOCMAF_PER_SAMPLE_IV_SIZE: u8 = 8;

/// ライブ LOCMAF の `schm.scheme_type`
///
/// ライブ LOCMAF の暗号化は `cenc` だけを使う。
const LIVE_LOCMAF_SCHEME_TYPE: [u8; 4] = *b"cenc";

/// `TrackEncryption` から LOCMAF の track 既定値を導出する
///
/// `tenc` と重複する値は、暗号化の設定と食い違わないよう [`TrackEncryption`] から導く。
/// `default_is_protected` が真なのは、暗号化する track の sample entry を必ず保護するためで
/// ある。`scheme_type` は対応する保護方式が `cenc` だけであるため
/// [`LIVE_LOCMAF_SCHEME_TYPE`] で固定する。
fn locmaf_tenc_defaults(track: &TrackEncryption) -> LocmafTencDefaults {
    LocmafTencDefaults {
        default_is_protected: true,
        default_per_sample_iv_size: track.per_sample_iv_size,
        default_constant_iv: Vec::new(),
        default_kid: track.kid,
        scheme_type: LIVE_LOCMAF_SCHEME_TYPE,
        default_crypt_byte_block: 0,
        default_skip_byte_block: 0,
    }
}

/// cmaf / locmaf の映像 track の組み立て状態
struct CmafVideoTrack {
    /// エンコーダの出力から sample entry を組み立てるか
    ///
    /// `--input-mp4` のパススルーは元の MP4 の sample entry を使うため `false` になる。
    from_encoder: bool,
    /// 使用する sample entry
    ///
    /// エンコーダ経路では最初のキーフレームが届くまで `None` である。暗号化する場合は
    /// `encv` に置き換えた entry を保持する。
    sample_entry: Option<SampleEntry>,
    /// エンコーダ経路の codec
    codec: VideoCodec,
    /// tfdt / duration の timescale
    timescale: u32,
    /// trun に書く 1 sample 分の名目 duration
    duration: u32,
    /// chunk の組み立てと sequence_number / tfdt の追跡
    writer: DeferredTrackWriter,
    /// 暗号化する映像の subsample の組み立て状態
    ///
    /// エンコーダ経路では最初のキーフレームが届くまで `None` である
    /// ([`record_cmaf_video_sample_entry`] が sample entry を確定させた時点で入る)。
    /// subsample 暗号化に対応しない sample entry (VP8 など) でも `None` になるが、起動時の
    /// gate ([`validate_clear_key_config`]) が暗号化するコーデックを限定しているため、
    /// 暗号化の経路で `None` になることはない。
    subsample: Option<VideoSubsampleState>,
}

/// 映像コーデックごとの subsample 組み立て状態
///
/// AV1 と VP9 は参照フレームの状態をサンプルをまたいで保持する必要があるため、track ごとに
/// 1 つ持つ。H.264 / H.265 は状態を持たない。
enum VideoSubsampleState {
    /// H.264 / H.265。長さプレフィックスのサイズと NAL の種類を持つ
    Nal {
        /// `avcC` / `hvcC` の `lengthSizeMinusOne + 1`
        length_size: u8,
        /// NAL の種類
        codec: NalCodec,
    },
    /// AV1
    ///
    /// `Av1SubsampleContext` は参照フレームの状態と Sequence Header を抱えて大きいため、
    /// enum 全体が大きくなって `clippy::large_enum_variant` に触れないよう `Box` に包む。
    /// VP9 の状態は小さいので包まない。
    Av1(Box<moq_cenc::av1::Av1SubsampleContext>),
    /// VP9
    Vp9(moq_cenc::vp9::Vp9SubsampleContext),
}

impl VideoSubsampleState {
    /// 1 サンプル分の subsample map を組み立てる
    ///
    /// AV1 と VP9 は参照フレームの状態を更新するため `&mut self` を取る。
    fn subsamples(&mut self, data: &[u8]) -> Result<Vec<shiguredo_mp4::boxes::Subsample>> {
        match self {
            Self::Nal { length_size, codec } => nal::subsamples(data, *length_size, *codec)
                .map_err(|e| Error::Other(format!("failed to build the NAL subsamples: {e}"))),
            Self::Av1(context) => context
                .subsamples(data)
                .map_err(|e| Error::Other(format!("failed to build the AV1 subsamples: {e}"))),
            Self::Vp9(context) => context
                .subsamples(data)
                .map_err(|e| Error::Other(format!("failed to build the VP9 subsamples: {e}"))),
        }
    }
}

/// cmaf / locmaf の音声 track の組み立て状態
struct CmafAudioTrack {
    /// 使用する sample entry (エンコーダの設定から起動時に決まる)
    ///
    /// 暗号化する場合は `enca` に置き換えた entry を保持する。
    sample_entry: SampleEntry,
    /// tfdt / duration の timescale
    timescale: u32,
    /// trun に書く 1 sample 分の名目 duration
    duration: u32,
    /// chunk の組み立てと sequence_number / tfdt の追跡
    writer: DeferredTrackWriter,
    /// 直前に組み立てた LOCMAF の chunk の BMDT と尺 (live の音声だけが使う)
    ///
    /// live capture の TIMESTAMP は capture の時計の補正で数百マイクロ秒揺れる。
    /// draft-einarsson-moq-locmaf-02 §12.2 は delta header の BMDT を直前の chunk の尺から
    /// 導出し、CMAF は decode timeline の連続性を要求するため、揺れを吸収して直前の chunk の
    /// 終端に揃える。`--input-cmaf-audio` の BMDT は入力の moof から取るため使わない。
    decode_timeline: Option<AudioDecodeTimeline>,
}

/// cmaf / locmaf の配信状態 (LOC では `None`)
struct CmafPublishState {
    /// 配信する packaging
    packaging: Packaging,
    /// カタログ確定の契機と保持量の上限
    gate: CmafCatalogGate,
    /// カタログ確定まで保持する sample
    buffer: CmafMediaBuffer,
    /// 映像 track (映像を配信しない場合は `None`)
    video: Option<CmafVideoTrack>,
    /// 音声 track (音声を配信しない場合は `None`)
    audio: Option<CmafAudioTrack>,
    /// ClearKey の暗号化設定 (平文の配信では `None`)
    encryption: Option<LiveEncryption>,
}

/// ClearKey の暗号化設定を組み立てる
///
/// `--clear-key` で暗号化するのはライブ入力から組み立てる LOCMAF だけである。packaging が
/// LOCMAF でなければ `None` を返す。この判定は、カタログの Content Protection の付与と
/// sample entry の保護の両方が同じ条件になるようにするためのものである。
fn live_encryption(config: &Config) -> Result<Option<LiveEncryption>> {
    if config.packaging != Packaging::Locmaf {
        return Ok(None);
    }
    let Some(key) = config.clear_key.as_ref() else {
        return Ok(None);
    };
    let kid = key.kid();
    let track = TrackEncryption::cenc(kid, LIVE_LOCMAF_PER_SAMPLE_IV_SIZE)
        .map_err(|e| Error::Other(format!("failed to configure CENC: {e}")))?;
    let tenc = locmaf_tenc_defaults(&track);
    Ok(Some(LiveEncryption {
        key: key.clone(),
        track,
        tenc,
        pssh: moq_cenc::mp4::clear_key_pssh(kid),
    }))
}

/// 平文の sample entry を CENC の保護された sample entry に置き換える
fn protect_entry(entry: &SampleEntry, encryption: &LiveEncryption) -> Result<SampleEntry> {
    moq_cenc::mp4::protect_sample_entry(entry, &encryption.track)
        .map_err(|e| Error::Other(format!("failed to protect the sample entry: {e}")))
}

/// 平文の映像 sample entry から subsample の組み立て状態を作る
///
/// subsample 暗号化に対応しない sample entry (VP8 など) では `None` を返す。VP8 は VP9
/// binding が clear 範囲を定めておらず、参照実装も full-sample 暗号化のままであるため、
/// 映像の subsample 暗号化を行わない。
///
/// 暗号化する track が対応した sample entry になることは、起動時の gate
/// ([`validate_clear_key_config`]) と MP4 の読み込み (`mp4` モジュールが AV1 / H.264 / H.265
/// だけを受け付ける) が保証する。
fn video_subsample_state(entry: &SampleEntry) -> Option<VideoSubsampleState> {
    if let Some((length_size, codec)) = nal_track_info(entry) {
        return Some(VideoSubsampleState::Nal { length_size, codec });
    }
    match entry {
        SampleEntry::Av01(_) => Some(VideoSubsampleState::Av1(Box::new(
            moq_cenc::av1::Av1SubsampleContext::new(),
        ))),
        SampleEntry::Vp09(_) => Some(VideoSubsampleState::Vp9(
            moq_cenc::vp9::Vp9SubsampleContext::new(),
        )),
        _ => None,
    }
}

/// NAL の長さプレフィックスのサイズと種類を返す
fn nal_track_info(entry: &SampleEntry) -> Option<(u8, NalCodec)> {
    match entry {
        SampleEntry::Avc1(entry) => Some((
            entry.avcc_box.length_size_minus_one.get() + 1,
            NalCodec::H264,
        )),
        SampleEntry::Hvc1(entry) => Some((
            entry.hvcc_box.length_size_minus_one.get() + 1,
            NalCodec::H265,
        )),
        SampleEntry::Hev1(entry) => Some((
            entry.hvcc_box.length_size_minus_one.get() + 1,
            NalCodec::H265,
        )),
        _ => None,
    }
}

impl CmafPublishState {
    /// cmaf / locmaf の配信状態を組み立てる (packaging が loc の場合は `None`)
    ///
    /// sample entry と timescale は、入力 MP4 のパススルーでは元の MP4 から、それ以外は
    /// エンコーダの設定から決める。映像のエンコーダ経路の sample entry は最初のキーフレームが
    /// 届くまで決まらないため、`None` のまま保持する。
    fn new(
        config: &Config,
        inputs: &PreparedInputs,
        video: &PreparedVideoEncoder,
        audio: &PreparedAudioEncoder,
    ) -> Result<Option<Self>> {
        if !is_deferred_packaging(config.packaging) {
            return Ok(None);
        }
        let encryption = live_encryption(config)?;
        let video_track = if config.video_enabled {
            Some(new_cmaf_video_track(
                config,
                inputs,
                video,
                encryption.as_ref(),
            )?)
        } else {
            None
        };
        let audio_track = if config.audio_enabled {
            Some(new_cmaf_audio_track(config, audio, encryption.as_ref())?)
        } else {
            None
        };
        Ok(Some(Self {
            packaging: config.packaging,
            gate: CmafCatalogGate::new(config.video_enabled, config.audio_enabled),
            buffer: CmafMediaBuffer::default(),
            video: video_track,
            audio: audio_track,
            encryption,
        }))
    }
}

/// cmaf の映像 track の組み立て状態を作る
fn new_cmaf_video_track(
    config: &Config,
    inputs: &PreparedInputs,
    video: &PreparedVideoEncoder,
    encryption: Option<&LiveEncryption>,
) -> Result<CmafVideoTrack> {
    if let Some(reader) = inputs.mp4_reader.as_ref() {
        // `--input-mp4` のパススルーは元の MP4 の sample entry をそのまま使う
        let info = reader.info();
        let timescale = u32::try_from(info.timescale).map_err(|_| {
            Error::Other(format!(
                "the MP4 video timescale does not fit in the CMAF mdhd: {}",
                info.timescale
            ))
        })?;
        let clear_entry = reader.sample_entry().clone();
        let subsample = video_subsample_state(&clear_entry);
        let sample_entry = match encryption {
            Some(encryption) => protect_entry(&clear_entry, encryption)?,
            None => clear_entry,
        };
        return Ok(CmafVideoTrack {
            from_encoder: false,
            sample_entry: Some(sample_entry),
            codec: config.video_codec,
            timescale,
            duration: cmaf_packaging::video_sample_duration(timescale, info.fps),
            writer: match config.packaging {
                Packaging::Locmaf => DeferredTrackWriter::Locmaf(LocmafWriter::new()),
                // 入力 MP4 のメディア時刻は壁時計ではないため prft を付けない
                _ => DeferredTrackWriter::Cmaf(ChunkWriter::new(CMAF_TRACK_ID, false)),
            },
            subsample,
        });
    }
    if video.encoder.is_none() {
        return Err(Error::Other(
            "CMAF packaging requires a video encoder or an MP4 passthrough input".to_string(),
        ));
    }
    // live capture は Unix epoch マイクロ秒を送るため timescale を 1,000,000 にする。
    // 再エンコードは入力映像トラックの timescale を使う
    let timescale = match video.reencode_timescale {
        Some(timescale) => u32::try_from(timescale).map_err(|_| {
            Error::Other(format!(
                "the re-encode video timescale does not fit in the CMAF mdhd: {timescale}"
            ))
        })?,
        None => 1_000_000,
    };
    Ok(CmafVideoTrack {
        from_encoder: true,
        sample_entry: None,
        codec: config.video_codec,
        timescale,
        duration: cmaf_packaging::video_sample_duration(timescale, video.encode_fps),
        writer: match config.packaging {
            Packaging::Locmaf => DeferredTrackWriter::Locmaf(LocmafWriter::new()),
            // live capture の tfdt だけが Unix epoch マイクロ秒であり、prft で壁時計を伝える。
            // 再エンコードの入力トラックの時刻は壁時計ではないため prft を付けない
            _ => DeferredTrackWriter::Cmaf(ChunkWriter::new(
                CMAF_TRACK_ID,
                video.timescale.is_none(),
            )),
        },
        // エンコーダ経路の sample entry は最初のキーフレームが届くまで決まらない
        // ([`record_cmaf_video_sample_entry`] が設定する)
        subsample: None,
    })
}

/// cmaf の音声 track の組み立て状態を作る
fn new_cmaf_audio_track(
    config: &Config,
    audio: &PreparedAudioEncoder,
    encryption: Option<&LiveEncryption>,
) -> Result<CmafAudioTrack> {
    let samples_per_frame = audio.samples_per_frame.ok_or_else(|| {
        Error::Other(
            "CMAF packaging requires an audio encoder with a known samples-per-frame value"
                .to_string(),
        )
    })?;
    let audio_config = audio.config_bytes.as_deref().ok_or_else(|| {
        Error::Other(
            "the audio encoder did not provide its configuration for the CMAF sample entry"
                .to_string(),
        )
    })?;
    let sample_entry = cmaf_packaging::audio_sample_entry(
        config.audio_codec,
        audio_config,
        AUDIO_SAMPLE_RATE,
        AUDIO_CHANNELS,
        config.audio_bitrate,
    )?;
    let sample_entry = match encryption {
        Some(encryption) => protect_entry(&sample_entry, encryption)?,
        None => sample_entry,
    };
    // live capture は 1,000,000、再エンコードは入力音声トラックの timescale を使う
    let timescale = match audio.timescale {
        Some(timescale) => u32::try_from(timescale).map_err(|_| {
            Error::Other(format!(
                "the audio timescale does not fit in the CMAF mdhd: {timescale}"
            ))
        })?,
        None => 1_000_000,
    };
    Ok(CmafAudioTrack {
        sample_entry,
        timescale,
        duration: cmaf_packaging::audio_sample_duration(
            timescale,
            AUDIO_SAMPLE_RATE,
            samples_per_frame,
        ),
        writer: match config.packaging {
            Packaging::Locmaf => DeferredTrackWriter::Locmaf(LocmafWriter::new()),
            // live capture の tfdt だけが Unix epoch マイクロ秒であり、prft で壁時計を伝える。
            // 再エンコードの入力トラックの時刻は壁時計ではないため prft を付けない
            _ => DeferredTrackWriter::Cmaf(ChunkWriter::new(
                CMAF_TRACK_ID,
                audio.timescale.is_none(),
            )),
        },
        decode_timeline: None,
    })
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
fn catalog_video_track(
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
/// 起動時の初回送信で使う。JSON の組み立てと送信は [`catalog::send_catalog`] が担う。
fn catalog_params<'a>(
    context: &'a CatalogContext,
    handle: &'a StreamHandle,
    data_plane: &'a DataPlaneHandle,
    catalog_request_id: u64,
    group_id: u64,
    start_location: Option<Location>,
    cat_tokens: &'a [Vec<u8>],
) -> catalog::CatalogParams<'a> {
    let (video, audio) = context.track_params();
    catalog::CatalogParams {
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
fn cat_tokens_changed(previous: &[Vec<u8>], next: &[Vec<u8>]) -> bool {
    previous != next
}

/// 確立済みの publisher session
///
/// SETUP の交換と映像 / 音声 / カタログの PUBLISH まで終えた状態である。初回接続と GOAWAY 後の
/// 移行の双方がこの値を作り、main ループが 1 箇所で参照先を差し替える。
struct PublisherSession {
    /// MOQT クライアント
    client: MoqtClient,
    /// data plane 通知用ハンドル
    data_plane: DataPlaneHandle,
    /// 映像 PUBLISH の request id (映像を配信しない場合は `None`)
    video_request_id: Option<u64>,
    /// 音声 PUBLISH の request id (音声を配信しない場合は `None`)
    audio_request_id: Option<u64>,
    /// カタログ PUBLISH の request id
    catalog_request_id: u64,
}

/// 接続に使う設定を組み立てる
///
/// 初回接続と GOAWAY 後の移行で同じ値を使う。publisher は datagram を受信しない。
fn publisher_connect_params<'a>(config: &'a Config, url: &'a ServerUrl) -> ConnectParams<'a> {
    ConnectParams {
        url,
        transport: config.transport,
        cert: config.cert.as_deref(),
        insecure: config.insecure,
        impl_name: "moq-pub",
        // publisher は datagram を受信しない
        receive_datagrams: false,
        // QMux 経路で音声の OBJECT_DATAGRAM がピアの上限に収まるかを確立時に確認する。
        // datagram を送らない設定では確認しない (`--datagram-max-size` が使われないため)
        datagram_max_size: (config.audio_enabled && config.audio_datagram)
            .then_some(config.datagram_max_size),
        multipath: config.multipath.clone(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    }
}

/// 確立直後の client に publisher 用のタイムアウトを設定する
///
/// 接続経路によらず同じ値を使う。応答待ちの内部ループは `tick_now` で期限を進めるため、
/// 応答を返さない peer でもここで設定した期限で失敗する。
fn configure_publisher_session(client: &mut MoqtClient) {
    client.set_control_message_timeout_ms(Some(CONTROL_MESSAGE_TIMEOUT_MS));
    client.set_data_stream_timeout_ms(Some(DATA_STREAM_TIMEOUT_MS));
}

/// 映像トラックの PUBLISH を発行し、request id を返す
///
/// MP4 / CMAF のパススルーはキーフレームを要求できないため `DYNAMIC_GROUPS` を告知しない
/// ([`video_publish_properties`])。
async fn publish_video_track(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<u64> {
    Ok(client
        .publish_track(
            namespace.clone(),
            config.track_name.as_bytes().to_vec(),
            VIDEO_TRACK_ALIAS,
            video_publish_properties(video_passthrough(config), config.cache_duration_ms),
        )
        .await?)
}

/// 音声トラックの PUBLISH を発行し、request id を返す
///
/// 音声も同じ時間窓だけ保持するため、映像と同じ `MAX_CACHE_DURATION` を告知する。
async fn publish_audio_track(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<u64> {
    Ok(client
        .publish_track(
            namespace.clone(),
            AUDIO_TRACK_NAME.as_bytes().to_vec(),
            AUDIO_TRACK_ALIAS,
            cache_duration_properties(config.cache_duration_ms),
        )
        .await?)
}

/// カタログトラックの PUBLISH を発行し、request id を返す
async fn publish_catalog_track(client: &mut MoqtClient, namespace: &TrackNamespace) -> Result<u64> {
    Ok(client
        .publish_track(
            namespace.clone(),
            MSF_CATALOG_TRACK_NAME.to_vec(),
            CATALOG_TRACK_ALIAS,
            TrackProperties::new(),
        )
        .await?)
}

/// 映像 / 音声 / カタログの PUBLISH を発行する
///
/// 途中で失敗した場合に session を閉じられるよう、client は呼び出し側が所有したままにする。
/// 戻り値は (映像 request id, 音声 request id, カタログ request id)。
async fn publish_all_tracks(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<(Option<u64>, Option<u64>, u64)> {
    let video_request_id = if config.video_enabled {
        Some(publish_video_track(client, config, namespace).await?)
    } else {
        None
    };
    let audio_request_id = if config.audio_enabled {
        Some(publish_audio_track(client, config, namespace).await?)
    } else {
        None
    };
    let catalog_request_id = publish_catalog_track(client, namespace).await?;
    Ok((video_request_id, audio_request_id, catalog_request_id))
}

/// 接続を確立し、映像 / 音声 / catalog の PUBLISH を張る
///
/// 初回接続に使う。SETUP まで終えた `MoqtClient` と、その接続に紐づく `DataPlaneHandle` と
/// 各 track の Request ID を返す。
async fn establish_publisher_session(
    config: &Config,
    url: &ServerUrl,
    namespace: &TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<PublisherSession> {
    let (mut client, _acceptor) =
        tokio_moq::connect(&publisher_connect_params(config, url), task_monitor).await?;
    configure_publisher_session(&mut client);

    let data_plane = client.data_plane();
    // PUBLISH の途中で失敗した場合、確立済みの session を放置すると peer が timeout まで
    // 資源を保持するため、閉じてからエラーを返す
    match publish_all_tracks(&mut client, config, namespace).await {
        Ok((video_request_id, audio_request_id, catalog_request_id)) => Ok(PublisherSession {
            client,
            data_plane,
            video_request_id,
            audio_request_id,
            catalog_request_id,
        }),
        Err(e) => {
            close_session_after_failed_publish(&mut client).await;
            Err(e)
        }
    }
}

/// PUBLISH に失敗した session を閉じる (失敗はログのみ)
///
/// 確立済みの session を放置すると peer が timeout まで資源を保持するため、失敗を返す前に
/// 閉じる。close 自体の失敗は、このあと session を捨てるため致命ではない。
async fn close_session_after_failed_publish(client: &mut MoqtClient) {
    if let Err(close_error) = client.close(0, "").await {
        tracing::debug!("Failed to close the session after a failed publish: {close_error}");
    }
}

/// 移行の PUBLISH 失敗を新しい接続で再試行するか
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の移行では、新しい session の PUBLISH が一時的な
/// 理由 (relay の切替直後、接続断、REQUEST_ERROR による拒否) で失敗しうる。新しい session を
/// 作り直せば解消しうるため再試行する。プロトコル違反とメッセージの encode / decode 失敗は
/// 同じコードで繰り返しても再発するため再試行しない。draft 由来の規則であり将来の draft
/// 改版で変わる可能性がある。
fn migration_publish_failure_is_retryable(error: &Error) -> bool {
    !matches!(error, Error::Moqt(_))
}

/// 移行の PUBLISH 失敗後に接続からやり直すまでの待ち時間
///
/// 指数バックオフ (初回 [`MIGRATION_RETRY_INITIAL_DELAY`]、上限
/// [`MIGRATION_RETRY_MAX_DELAY`]) を残り時間で cap する。残り時間が無い場合は再試行しない
/// (`None`)。移行は 1 クライアントの 1 本の session のための処理であり、同時に移行する複数
/// クライアントの再試行をずらす必要はないため jitter は入れない
/// ([`connect_with_retry`] のバックオフとは役割が異なる)。
fn migration_retry_delay(attempt: u32, remaining: Duration) -> Option<Duration> {
    if remaining.is_zero() {
        return None;
    }
    let factor = 1u32 << attempt.min(16);
    let delay = MIGRATION_RETRY_INITIAL_DELAY
        .saturating_mul(factor)
        .min(MIGRATION_RETRY_MAX_DELAY);
    Some(delay.min(remaining))
}

/// 移行期限付きで接続し、映像 / 音声 / catalog の PUBLISH を張る
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY):
/// GOAWAY の Timeout を移行期限として扱う。接続は [`connect_with_retry`] が期限まで再試行し、
/// PUBLISH が失敗した場合は確立済みの session を閉じて接続からやり直す (期限が残っている間
/// のみ。待ち時間は [`migration_retry_delay`])。PUBLISH の応答待ちにも残り時間を上限として
/// 使い、期限を過ぎた移行を打ち切る。接続や PUBLISH で時間を使った分は期限 (絶対時刻) から
/// 自然に差し引かれる。期限切れの場合は最後の失敗を返す。
/// draft 由来の規則であり将来の draft 改版で変わる可能性がある。
async fn establish_publisher_session_with_retry(
    config: &Config,
    url: &ServerUrl,
    namespace: &TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
    deadline: MigrationDeadline,
) -> Result<PublisherSession> {
    let mut attempt = 0u32;
    // 期限切れでループを抜けたときの最後の失敗。ループ本体は成功か接続失敗で return するか、
    // 失敗を記録してから break するため、ループを抜けた時点で必ず設定されている
    let mut last_error: Option<Error>;
    loop {
        // 接続の失敗は connect_with_retry が期限まで再試行し尽くしている。同じ条件で
        // ここからやり直しても成功しえないため、その失敗はそのまま返す
        let (mut client, _acceptor) = connect_with_retry(
            &publisher_connect_params(config, url),
            deadline,
            RetryPolicy::default(),
            task_monitor,
        )
        .await?;
        configure_publisher_session(&mut client);

        let data_plane = client.data_plane();
        let published = tokio::time::timeout(
            deadline.remaining(),
            publish_all_tracks(&mut client, config, namespace),
        )
        .await;
        match published {
            Ok(Ok((video_request_id, audio_request_id, catalog_request_id))) => {
                return Ok(PublisherSession {
                    client,
                    data_plane,
                    video_request_id,
                    audio_request_id,
                    catalog_request_id,
                });
            }
            Ok(Err(e)) => {
                // 確立済みの session を閉じてから、期限が残っていれば接続からやり直す
                close_session_after_failed_publish(&mut client).await;
                if !migration_publish_failure_is_retryable(&e) {
                    return Err(e);
                }
                tracing::warn!("Publishing tracks on the new session failed: {e}");
                last_error = Some(e);
            }
            Err(_) => {
                // 期限切れ。途中まで確立した session を閉じてから、残り時間があればやり直す
                close_session_after_failed_publish(&mut client).await;
                tracing::warn!("The migration deadline expired while publishing tracks");
                last_error = Some(Error::Other(
                    "the migration deadline expired while publishing tracks".to_string(),
                ));
            }
        }
        // 期限が残っている間だけ、指数バックオフを挟んで接続からやり直す
        let Some(delay) = migration_retry_delay(attempt, deadline.remaining()) else {
            break;
        };
        tracing::info!(
            "Retrying the migration from a new connection in {delay:?} (retry={})",
            attempt.saturating_add(1)
        );
        tokio::time::sleep(delay).await;
        attempt = attempt.saturating_add(1);
    }
    // 期限切れ。最後の失敗を返す
    match last_error {
        Some(error) => Err(error),
        None => Err(Error::Other(
            "the migration deadline expired before the session was established".to_string(),
        )),
    }
}

/// パイプラインを実行する
///
/// `config` は接続先・トランスポート・送信するトラック・入力の指定を持つ。
/// `task_monitor` は生成されるタスクのメトリクスを収集する。
/// `shutdown_monitor` は graceful shutdown の契機を受信する。
///
/// Windows で実マイクから音声を配信する場合、呼び出し側のスレッドで
/// `shiguredo_audio_device::initialize_thread` を呼び、返り値をパイプラインの終了まで
/// 保持しておく必要がある (macOS / Linux では不要)。この関数自体はスレッドの初期化を行わない。
/// パイプライン終了処理に渡す状態
struct PublishFinishContext<'a> {
    /// 進行中の session 移行タスク
    migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    /// 旧 session を閉じるタスク
    old_session_closers: &'a mut Vec<tokio::task::JoinHandle<()>>,
    /// MP4 入力のリーダー
    mp4_source: &'a mut Option<mp4::ReaderGuard>,
    /// 再エンコード入力のリーダー
    reencode_source: &'a mut Option<mp4::ReaderGuard>,
    /// CMAF 映像入力のリーダー
    cmaf_source: &'a mut Option<mp4::ReaderGuard>,
    /// CMAF 音声入力のリーダー
    cmaf_audio_source: &'a mut Option<mp4::ReaderGuard>,
    /// 開いている映像の Subgroup writer
    current_video_writer: &'a mut Option<SubgroupWriter>,
    /// 開いている音声の Subgroup writer
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// 映像 PUBLISH の request id
    video_request_id: Option<u64>,
    /// 現在の session を駆動するクライアント
    client: &'a mut MoqtClient,
    /// 映像の PUBLISH 先 (side session へ移した場合のみ)
    video_publish_target: &'a Option<PublishTarget>,
    /// session が終了したか
    session_ended: bool,
    /// 音声 PUBLISH の request id
    audio_request_id: Option<u64>,
    /// 音声の PUBLISH 先
    audio_publish_target: &'a Option<PublishTarget>,
    /// catalog の PUBLISH 先
    catalog_publish_target: &'a Option<PublishTarget>,
    /// catalog PUBLISH の request id
    catalog_request_id: u64,
    /// peer から受けた購読
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    /// request 単位移行の side session のタスク
    request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
}
/// パイプラインの終了処理を行う
///
/// 移行タスクと旧 session を止め、MP4 入力・映像 stream・購読の writer を閉じ、
/// PUBLISH_DONE と GOAWAY / close を送ってから結果を返す。
/// 受信 SUBSCRIBE で確立した購読の writer を閉じ、PUBLISH_DONE を送る
async fn finish_peer_subscriptions(
    peer_subscriptions: &mut [PeerSubscription],
    client: &mut MoqtClient,
    session_ended: bool,
) {
    for peer in peer_subscriptions.iter_mut() {
        if peer.ended {
            continue;
        }
        peer.ended = true;
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(client.subscription_filter_start(peer.request_id))
                .await
        {
            // 終端に伴う失敗と接続クローズだけを info に落とす (`cleanup_finish_is_expected`
            // と `Error::ConnectionClosed` の判定)
            log_failure(
                format_args!(
                    "Failed to finish peer subscription stream (request_id={}): {e}",
                    peer.request_id
                ),
                session_ended || cleanup_finish_is_expected(session_ended, &e),
            );
        }
        if let Err(e) = client
            .send_publish_done(peer.request_id, PUBLISH_DONE_GOING_AWAY, "")
            .await
        {
            log_failure(
                format_args!(
                    "Failed to send PUBLISH_DONE for peer subscribe (request_id={}): {e}",
                    peer.request_id
                ),
                session_ended || is_connection_closed(&e),
            );
        }
    }
}

struct FinishStreamsContext<'a> {
    client: &'a mut MoqtClient,
    video_request_id: Option<u64>,
    video_publish_target: &'a Option<PublishTarget>,
    audio_request_id: Option<u64>,
    audio_publish_target: &'a Option<PublishTarget>,
    catalog_publish_target: &'a Option<PublishTarget>,
    catalog_request_id: u64,
    session_ended: bool,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
}
/// 映像 writer を閉じ、各 track の PUBLISH_DONE を送る
async fn finish_publish_streams(context: FinishStreamsContext<'_>) {
    let FinishStreamsContext {
        client,
        video_request_id,
        video_publish_target,
        audio_request_id,
        audio_publish_target,
        catalog_publish_target,
        catalog_request_id,
        session_ended,
        current_video_writer,
        current_audio_writer,
    } = context;
    if let Some(writer) = current_video_writer.take() {
        // 終了時点で購読が消えていれば `None` (Location Filter 無し) と同じ扱いになり、
        // 省略があれば RESET 側に倒れる (安全側)。
        // 失敗は `?` で `run` まで通さない。セッション終了、接続クローズ、peer の cancel に
        // 伴う失敗を致命エラーにすると、正常な終了経路でも `Fatal:` と exit(1) になって後始末が
        // 途中で切れる (期待する失敗の範囲をループ内の分類と同じにする。ループ内は想定外の
        // エラーを致命にするが、後始末は warn に落として続ける点が異なる)。
        // なお `finish` が失敗した経路では [`DataPlaneHandle::send_data_stream_closed`] が
        // 呼ばれないため Session の outgoing stream 追跡が残り、直後の映像の PUBLISH_DONE は
        // publish_done requires all outgoing streams closed で拒否される
        // (draft-ietf-moq-transport-23 §9.9 の MUST NOT)。セッション終了を観測していない経路
        // (peer の cancel 後に Ctrl+C / 入力終了でループを抜けた場合) では warn になる。
        // 追跡の終端は cancel の観測と終端通知の到着順に依存するため、本 example では扱わない
        if let Err(e) =
            writer
                .finish(video_request_id.and_then(|rid| {
                    publish_start_location(client, video_publish_target.as_ref(), rid)
                }))
                .await
        {
            log_failure(
                format_args!("Failed to finish video subgroup stream: {e}"),
                cleanup_finish_is_expected(session_ended, &e),
            );
        }
    }
    if let Some(writer) = current_audio_writer.take() {
        // LOCMAF の音声は group 単位で subgroup stream を開いたままにする。open 中の
        // stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、映像と同じく閉じる
        if let Err(e) =
            writer
                .finish(audio_request_id.and_then(|rid| {
                    publish_start_location(client, audio_publish_target.as_ref(), rid)
                }))
                .await
        {
            log_failure(
                format_args!("Failed to finish audio subgroup stream: {e}"),
                cleanup_finish_is_expected(session_ended, &e),
            );
        }
    }

    // PUBLISH_DONE を各 request に送信してストリームを閉じる。request 単位移行で side
    // session へ PUBLISH を移した track は、旧 session の PUBLISH を移行時に終端済みであり、
    // main ループが持つ request id は side session のものになっている。旧 session の
    // `client` にその id で送ると別の request を終端しうるため、移行済みの track には送らない
    if video_publish_target.is_none()
        && let Some(rid) = video_request_id
        && let Err(e) = client
            .send_publish_done(rid, PUBLISH_DONE_GOING_AWAY, "")
            .await
    {
        log_failure(
            format_args!("Failed to send PUBLISH_DONE for video: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }
    if audio_publish_target.is_none()
        && let Some(rid) = audio_request_id
        && let Err(e) = client
            .send_publish_done(rid, PUBLISH_DONE_GOING_AWAY, "")
            .await
    {
        log_failure(
            format_args!("Failed to send PUBLISH_DONE for audio: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }
    if catalog_publish_target.is_none()
        && let Err(e) = client
            .send_publish_done(catalog_request_id, PUBLISH_DONE_GOING_AWAY, "")
            .await
    {
        log_failure(
            format_args!("Failed to send PUBLISH_DONE for catalog: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }
}

async fn finish_publisher(context: PublishFinishContext<'_>) -> Result<()> {
    let PublishFinishContext {
        migration_task,
        old_session_closers,
        mp4_source,
        reencode_source,
        cmaf_source,
        cmaf_audio_source,
        current_video_writer,
        current_audio_writer,
        video_request_id,
        client,
        video_publish_target,
        session_ended,
        audio_request_id,
        audio_publish_target,
        catalog_publish_target,
        catalog_request_id,
        peer_subscriptions,
        request_migration_tasks,
        request_migration_sessions,
    } = context;
    // 進行中の移行タスクを打ち切って回収する。確立済みの移行先 session は `MoqtClient` の
    // drop で transport が閉じる。run 自体の終了が先に決まった場合であり異常ではない
    if let Some(handle) = migration_task.take() {
        handle.abort();
        let _ = handle.await;
        tracing::debug!("Aborted the in-flight migration task");
    }
    // 旧 session の終了タスクは best-effort である。run の終了を待たせないよう打ち切って
    // 回収する (旧 session の transport は `MoqtClient` の drop で閉じる)
    for handle in old_session_closers.drain(..) {
        handle.abort();
        let _ = handle.await;
        tracing::debug!("Aborted the old session close task");
    }

    // 入力リーダーのスレッドを停止して実行時エラーを拾う
    // (open 時に全サンプルを検証しているため通常は到達しないが、異常終了を正常終了と
    // 混同しないようにする)
    let mp4_reader_result = match mp4_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };
    let reencode_result = match reencode_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };
    let cmaf_result = match cmaf_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };
    let cmaf_audio_result = match cmaf_audio_source.take() {
        Some(source) => source.stop(),
        None => Ok(()),
    };

    finish_publish_streams(FinishStreamsContext {
        client: &mut *client,
        video_request_id,
        video_publish_target,
        audio_request_id,
        audio_publish_target,
        catalog_publish_target,
        catalog_request_id,
        session_ended,
        current_video_writer: &mut *current_video_writer,
        current_audio_writer: &mut *current_audio_writer,
    })
    .await;

    finish_peer_subscriptions(peer_subscriptions, client, session_ended).await;

    if let Err(e) = client.send_goaway(Vec::new(), 5000).await {
        log_failure(
            format_args!("Failed to send GOAWAY: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }

    if let Err(e) = client.close(0, "").await {
        log_failure(
            format_args!("Failed to close session gracefully: {e}"),
            session_ended || is_connection_closed(&e),
        );
    }

    // request 単位移行の side session を打ち切る。side session の `MoqtClient` はタスクの
    // 終了で drop され、transport が閉じる。移行した PUBLISH の PUBLISH_DONE は旧 session の
    // 終端時に送信済みであり、side session はこの example の終了とともに閉じてよい
    for task in request_migration_tasks.drain(..) {
        task.abort();
        let _ = task.await;
        tracing::debug!("Aborted the request migration task");
    }
    // URL ごとの side session の slot も破棄する。main ループはこれ以降 side session へ
    // PUBLISH の再発行を依頼しない
    request_migration_sessions.clear();

    tracing::info!("Pipeline stopped");
    mp4_reader_result
        .and(reencode_result)
        .and(cmaf_result)
        .and(cmaf_audio_result)
}

/// セットアップ済みの入力ソース
struct PreparedInputs {
    /// MP4 パススルー配信のリーダー (`--input-mp4` の指定が無い場合は `None`)
    mp4_reader: Option<mp4::Mp4VideoReader>,
    /// MP4 再エンコード配信のリーダー (`--input-mp4-reencode` の指定が無い場合は `None`)
    reencode_reader: Option<mp4::reencode::Mp4ReencodeReader>,
    /// CMAF 映像入力のリーダー (`--input-cmaf` の指定が無い場合は `None`)
    cmaf_reader: Option<CmafVideoReader>,
    /// CMAF 音声入力のリーダー (`--input-cmaf-audio` の指定が無い場合は `None`)
    cmaf_audio_reader: Option<CmafAudioReader>,
}

/// 入力ソース (MP4 / 再エンコード / CMAF / CMAF 音声) を開いて検証する
///
/// 読み込みと検証はここで完了させ、後段はリーダーからサンプルを取り出すだけにする。
fn prepare_inputs(config: &mut Config) -> Result<PreparedInputs> {
    let mp4_reader: Option<mp4::Mp4VideoReader> = match config.input_mp4.as_deref() {
        // cmaf では sample entry を 1 つだけ載せられるため、2 種類以上ある MP4 は開いた
        // 時点で拒否する
        Some(path) if is_deferred_packaging(config.packaging) => {
            Some(mp4::Mp4VideoReader::open_for_cmaf(path)?)
        }
        Some(path) => Some(mp4::Mp4VideoReader::open(path)?),
        None => None,
    };
    // CMAF 入力も接続前にファイルを読み込んで走査する。DRM のオプションは保護された
    // 映像 / 音声 track の Content Protection entry に使い、GOAWAY 移行後のカタログ再構築
    // でも同じ値を使えるよう CatalogContext へ渡す。
    // --drm-cert-url は FairPlay の entry を作る。FairPlay の signaling は映像 track にだけ
    // 載せるため、音声の走査には渡さない (音声の certURL は扱わない)
    let video_drm = DrmOptions {
        system: config.drm_system,
        la_url: config.drm_la_url.as_deref(),
        cert_url: config.drm_cert_url.as_deref(),
    };
    let audio_drm = DrmOptions {
        cert_url: None,
        ..video_drm
    };
    let cmaf_reader: Option<CmafVideoReader> = match config.input_cmaf.as_deref() {
        Some(path) => Some(CmafVideoReader::open(path, video_drm)?),
        None => None,
    };
    // CMAF 音声入力も接続前にファイルを読み込んで走査する
    let cmaf_audio_reader: Option<CmafAudioReader> = match config.input_cmaf_audio.as_deref() {
        Some(path) => Some(CmafAudioReader::open(path, audio_drm)?),
        None => None,
    };
    // MP4 再エンコードも接続前にファイルを読み込んで検証する
    let reencode_reader: Option<mp4::reencode::Mp4ReencodeReader> =
        match config.input_mp4_reencode.as_deref() {
            Some(path) => Some(mp4::reencode::Mp4ReencodeReader::open(
                path,
                config.video_enabled,
                config.audio_enabled,
            )?),
            None => None,
        };
    // CMAF 入力は映像トラックだけを配信する。CLI でも同じ値を設定するが、手組みの
    // Config から音声を有効にされても audio_input が無い状態でループが止まらないよう、
    // ここでも無効にする。音声は `--input-cmaf-audio` の入力だけを配信する。
    if config.input_cmaf.is_some() {
        // 音声を有効にされても audio_input が無い状態でループが止まらないよう、手組みの
        // Config でも無効にする。音声は `--input-cmaf-audio` の入力だけを配信する
        if config.input_cmaf_audio.is_none() {
            config.audio_enabled = false;
        }
        // 映像を無効にするとカタログだけ映像 track を広告して Object を配信しない状態に
        // なるため拒否する (CLI の --no-video と同じ扱い)
        if !config.video_enabled {
            return Err(Error::Other(
                "--input-cmaf requires video to be enabled (the CMAF video track is the publishing source)"
                    .to_string(),
            ));
        }
        // LOCMAF は streamMapping を定義しないため、手組みの Config でも group 固定にする
        config.stream_mapping = shiguredo_moqt::msf::StreamMapping::Group;
    }
    if config.input_cmaf_audio.is_some() {
        // CMAF 音声を配信するときは、カタログの音声 track を広告するために音声を有効にする。
        // datagram 配送は使わず、group 単位の subgroup で送る
        config.audio_enabled = true;
        config.audio_datagram = false;
        // LOCMAF は streamMapping を定義しないため、手組みの Config でも group 固定にする
        config.stream_mapping = shiguredo_moqt::msf::StreamMapping::Group;
        // 音声だけを配信するときは映像キャプチャと映像エンコーダを開かない。`--input-cmaf`
        // を併用したときは映像トラックを配信するため有効のままにする
        if config.input_cmaf.is_none() {
            config.video_enabled = false;
        }
    }
    // DRM オプションは保護された track にだけ意味を持つ。映像と音声の両方を開いた後に
    // 1 回だけ警告する (track ごとに警告すると、保護された映像 + 平文の音声という構成で
    // 実際には使われているオプションを「無視した」と誤って伝える)。どちらかの track が
    // 保護されていれば、オプションはその track に使われているため警告しない
    let drm_ignored = cmaf_reader
        .as_ref()
        .is_some_and(|reader| reader.drm_options_were_ignored())
        || cmaf_audio_reader
            .as_ref()
            .is_some_and(|reader| reader.drm_options_were_ignored());
    let any_protected = cmaf_reader
        .as_ref()
        .is_some_and(|reader| !reader.content_protections().is_empty())
        || cmaf_audio_reader
            .as_ref()
            .is_some_and(|reader| !reader.content_protections().is_empty());
    if drm_ignored && !any_protected {
        tracing::warn!(
            "Ignoring the DRM options (--drm-system, --drm-la-url, --drm-cert-url) because the input tracks are not protected"
        );
    } else if config.drm_cert_url.is_some()
        && cmaf_reader
            .as_ref()
            .is_some_and(|reader| reader.drm_options_were_ignored())
    {
        // --drm-cert-url は映像 track にだけ適用する。映像が保護されていない場合は、
        // 音声 track が保護されていても証明書 URL を使う先が無い
        tracing::warn!(
            "Ignoring --drm-cert-url because the video track is not protected; the certificate URL applies only to a protected video track"
        );
    }
    // 映像と音声で DRM システムが異なる入力に `--drm-la-url` を指定した場合は、接続前に
    // ここで検出する (入力だけで決まる不正を relay の接続可否に依存せず報告するため)。
    // カタログの組み立てでも同じ関数を通すが、値は同じなので二重の検査にはならない
    drm::concatenate_content_protections(
        cmaf_reader
            .as_ref()
            .map(|reader| reader.content_protections())
            .unwrap_or_default(),
        cmaf_audio_reader
            .as_ref()
            .map(|reader| reader.content_protections())
            .unwrap_or_default(),
        video_drm,
    )?;

    // 再エンコードで映像を配信しない場合、配信できるトラックが無ければエラーにする
    if config.input_mp4_reencode.is_some()
        && let Some(reader) = reencode_reader.as_ref()
        && reader.audio_info().is_none()
    {
        if !config.video_enabled {
            return Err(Error::Other(
                "MP4 file has no publishable track (video is disabled and no supported audio track)"
                    .to_string(),
            ));
        }
        // Opus 以外の音声トラックは警告済みのため、catalog に audio を載せない
        config.audio_enabled = false;
    }
    // 映像と音声を別ファイルで受け取るときは、2 つの時間原点が揃っていることを前提にする。
    // 先頭 tfdt の差が 1 秒以上ある入力は A/V 同期を保証できないため、1 回だけ警告する
    if let (Some(video), Some(audio)) = (cmaf_reader.as_ref(), cmaf_audio_reader.as_ref()) {
        warn_on_cmaf_audio_video_origin_mismatch(video, audio);
    }
    Ok(PreparedInputs {
        mp4_reader,
        reencode_reader,
        cmaf_reader,
        cmaf_audio_reader,
    })
}

/// 映像と音声の fMP4 の先頭 tfdt の差が 1 秒以上なら警告する
///
/// `--input-cmaf` と `--input-cmaf-audio` は別ファイルであり、同じ時間原点 (先頭 tfdt) と
/// 同じ timescale を持ち、同じ周回長で先頭へ戻ることを前提にする。満たさない入力の A/V
/// 同期は保証しないため、入力の責任で揃えることを促す警告を 1 回出す。
fn warn_on_cmaf_audio_video_origin_mismatch(video: &CmafVideoReader, audio: &CmafAudioReader) {
    let video_us = cmaf_media_time_to_micros(video.first_timestamp(), video.timescale());
    let audio_us = cmaf_media_time_to_micros(audio.first_timestamp(), audio.timescale());
    let difference_us = video_us.abs_diff(audio_us);
    if difference_us >= 1_000_000 {
        tracing::warn!(
            "The first tfdt of --input-cmaf and --input-cmaf-audio differ by {}ms; A/V sync is not guaranteed unless both files share the same time origin, timescale, and loop length",
            difference_us / 1_000
        );
    }
}

/// CMAF の track の timescale 単位の時刻をマイクロ秒へ換算する
fn cmaf_media_time_to_micros(timestamp: u64, timescale: u32) -> u64 {
    if timescale == 0 {
        return 0;
    }
    u64::try_from(u128::from(timestamp) * 1_000_000 / u128::from(timescale)).unwrap_or(u64::MAX)
}

/// moq-pub のデータループが使う状態
struct PublisherPipelineState<'a> {
    task_monitor: &'a mut tokio_metrics::TaskMonitor,
    shutdown_monitor: &'a mut tokio_utils::ShutdownMonitor,
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    video_encoder: &'a mut Option<encoder::VideoEncoder>,
    video_timescale: &'a mut Option<u64>,
    reencode_video_timescale: &'a mut Option<u64>,
    audio_encoder: &'a mut Option<AudioEncoder>,
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    audio_catch_up_logged_dropped_frames: &'a mut u64,
    audio_samples_per_frame: &'a mut Option<usize>,
    audio_timescale: &'a mut Option<u64>,
    audio_config: &'a mut Option<Vec<u8>>,
    handle: &'a mut StreamHandle,
    /// カタログの公開状態と組み立て入力
    catalog: &'a mut CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    cmaf: &'a mut Option<CmafPublishState>,
    video_input_rx: &'a mut tokio::sync::mpsc::Receiver<VideoInput>,
    audio_input_rx: &'a mut tokio::sync::mpsc::Receiver<AudioInput>,
    start: &'a mut Instant,
    video_group_id: &'a mut u64,
    started_video_group_id: &'a mut Option<u64>,
    audio_group_id: &'a mut u64,
    audio_frame_count: &'a mut u64,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    locmaf_group_state: &'a mut Option<LocmafGroupState>,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
    video_object_id: &'a mut u64,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    next_peer_alias: &'a mut u64,
    gop_tracker: &'a mut GopTracker,
    session_ended: &'a mut bool,
    audio_pcm_buf: &'a mut Vec<i16>,
    audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    audio_fade_next_head: &'a mut bool,
    video_clock: &'a mut WallClockMapper,
    audio_clock: &'a mut AudioTimestampClock,
    capture_residuals: &'a mut CaptureClockResiduals,
    audio_timeline: &'a mut AudioCaptureTimeline,
    pending_video_timestamps: &'a mut VecDeque<u64>,
    audio_stats_logged_ms: &'a mut u64,
    media_cache: &'a mut MediaCache,
    tick_interval: &'a mut tokio::time::Interval,
    catalog_republish_interval: &'a mut tokio::time::Interval,
    migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    request_migration_tx: &'a mut tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    request_migration_rx: &'a mut tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    migrating_tracks: &'a mut Vec<PublishTrack>,
    video_publish_target: &'a mut Option<PublishTarget>,
    audio_publish_target: &'a mut Option<PublishTarget>,
    catalog_publish_target: &'a mut Option<PublishTarget>,
    old_session_closers: &'a mut Vec<tokio::task::JoinHandle<()>>,
    migration_limiter: &'a mut MigrationLimiter,
    wt_session_state_rx: &'a mut Option<tokio::sync::watch::Receiver<WtSessionState>>,
    catalog_request_id: &'a mut u64,
    audio_request_id: &'a mut Option<u64>,
    video_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    audio_config_sent: &'a mut bool,
}

/// moq-pub のデータループを回す
/// select! の腕からループの継続・終了を返す
enum LoopFlow {
    /// ループを続ける
    Continue,
    /// main ループを抜ける
    Break,
}

struct WtSessionContext<'a> {
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    task_monitor: &'a mut tokio_metrics::TaskMonitor,
    migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    migration_limiter: &'a mut MigrationLimiter,
    session_ended: &'a mut bool,
    wt_session_state_rx: &'a mut Option<tokio::sync::watch::Receiver<WtSessionState>>,
}
/// WebTransport のセッション状態の変化を処理する
async fn handle_wt_session_state(
    state: &mut PublisherPipelineState<'_>,
    wt_state: Option<WtSessionState>,
) -> LoopFlow {
    let context = WtSessionContext {
        config: &mut *state.config,
        namespace: &mut *state.namespace,
        task_monitor: &mut *state.task_monitor,
        migration_task: &mut *state.migration_task,
        migration_rx: &mut *state.migration_rx,
        migration_limiter: &mut *state.migration_limiter,
        session_ended: &mut *state.session_ended,
        wt_session_state_rx: &mut *state.wt_session_state_rx,
    };
    let WtSessionContext {
        config,
        namespace,
        task_monitor,
        migration_task,
        migration_rx,
        migration_limiter,
        session_ended,
        wt_session_state_rx,
    } = context;
    match wt_state {
        // 通常の利用状態。次の変化を待つ
        Some(WtSessionState::Active) => {}
        Some(WtSessionState::Draining) => {
            // draft-ietf-webtrans-http3-16 §4.7 / draft-ietf-webtrans-http2-16 §6.13:
            // drain は「できるだけ早く終了する」合図である。MOQT の GOAWAY を待たずに
            // 現在の URL を移行先として移行を開始する。GOAWAY の Timeout が無いため
            // 期限はローカル既定値 (Timeout 0 と同じ扱い) を使う
            if migration_rx.is_some() {
                tracing::info!(
                    "Observed a WebTransport drain while a session migration is in progress"
                );
            } else if !migration_limiter.check_and_record(Instant::now()) {
                // 移行の連鎖を制限する。拒否したら既存の終了経路へ進む
                tracing::warn!(
                    "Refusing to migrate on a WebTransport drain: too many session migrations in the configured window"
                );
                *session_ended = true;
                return LoopFlow::Break;
            } else {
                let target_url = config.url.clone();
                let deadline = MigrationDeadline::after_goaway(Instant::now(), 0);
                tracing::info!(
                    "Starting a background session migration on a WebTransport drain to {}",
                    target_url.authority
                );
                let (task, receiver) = spawn_migration_task(
                    config.clone(),
                    namespace.clone(),
                    target_url,
                    deadline,
                    task_monitor.clone(),
                );
                *migration_task = Some(task);
                *migration_rx = Some(receiver);
            }
        }
        Some(
            WtSessionState::ClosedByPeer
            | WtSessionState::ClosedLocally
            | WtSessionState::ConnectionFailed,
        ) => {
            // セッションの終了は data plane の送信失敗や `next_event` のセッション
            // 終了として通常の終了経路で処理する
            tracing::debug!("Observed a terminal WebTransport session state: {wt_state:?}");
        }
        None => {
            // 送信側が消えた (transport の終了)。通常の終了経路に任せる。
            // `changed()` は送信側の消滅後は即座に失敗するため、分岐を無効化して
            // select が空回りしないようにする
            *wt_session_state_rx = None;
        }
    }
    LoopFlow::Continue
}

struct TickContext<'a> {
    client: &'a mut MoqtClient,
    config: &'a mut Config,
    audio_stats_logged_ms: &'a mut u64,
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    video_group_id: &'a mut u64,
    audio_frame_count: &'a mut u64,
}
/// 100 ms tick の定期処理
fn handle_tick(state: &mut PublisherPipelineState<'_>) {
    // 保持の期限判定に使う時計を進める。保持の追加と FETCH 応答の判断は、その間に
    // 届く入力と同じループで行うため、tick の時刻で十分な粒度になる
    let now_ms = Instant::now().duration_since(*state.start).as_millis() as u64;
    state.media_cache.tick(now_ms);
    let context = TickContext {
        client: &mut *state.client,
        config: &mut *state.config,
        audio_stats_logged_ms: &mut *state.audio_stats_logged_ms,
        audio_publish_catch_up: &mut *state.audio_publish_catch_up,
        video_group_id: &mut *state.video_group_id,
        audio_frame_count: &mut *state.audio_frame_count,
    };
    let TickContext {
        client,
        config,
        audio_stats_logged_ms,
        audio_publish_catch_up,
        video_group_id,
        audio_frame_count,
    } = context;
    client.tick_now();
    // 音声の遅れがどの段で溜まっているかを定期的に 1 行で出す。遅れが伸びている
    // 途中でも読めるようにするため、チャンクを捨てたときのログとは別に出す
    if config.audio_enabled
        && now_ms.saturating_sub(*audio_stats_logged_ms) >= AUDIO_STATS_INTERVAL_MS
    {
        *audio_stats_logged_ms = now_ms;
        tracing::info!(
            "{}",
            format_audio_publish_stats(&audio_publish_catch_up.snapshot())
        );
    }
    // 停滞の切り分け用の任意診断。MOQT_PUBLISH_DIAG=1 のときだけ出す。
    // publish ループがフレームを処理し続けているかを追う
    if publish_diag_enabled() {
        tracing::info!(
            "PUBDIAG t={}ms video_groups={} audio_objects={}",
            now_ms,
            video_group_id,
            audio_frame_count,
        );
    }
}

struct CatalogRepublishContext<'a> {
    client: &'a mut MoqtClient,
    catalog_publish_target: &'a mut Option<PublishTarget>,
    handle: &'a mut StreamHandle,
    data_plane: &'a mut DataPlaneHandle,
    catalog_request_id: &'a mut u64,
    catalog: &'a mut CatalogState,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    session_ended: &'a mut bool,
}
/// カタログを次の Group の先頭へ送り直す
async fn handle_catalog_republish(state: &mut PublisherPipelineState<'_>) -> Result<LoopFlow> {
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
    // cmaf ではカタログが確定するまで送り直さない
    if !catalog.publication.can_republish() {
        return Ok(LoopFlow::Continue);
    }
    // 独立したカタログを新しい Group の先頭に置き直す
    // (draft-ietf-moq-msf-02 §5 (Catalog) / §6.1 (Group numbering))。
    // relay の cache から落ちる前に送り直すことで、配信開始後に購読を始めた相手も
    // cache のカタログを FETCH で取得できる。
    let mut result = republish_catalog_at_next_group(
        client,
        catalog_sink(
            client,
            catalog_publish_target.as_ref(),
            handle,
            data_plane,
            *catalog_request_id,
        ),
        handle,
        data_plane,
        *catalog_request_id,
        catalog,
        peer_subscriptions,
    )
    .await;
    handle_catalog_publish_error(client, session_ended, result.publish_error.take()).await
}

/// カタログ送出のエラーの扱い
///
/// カタログの送出は、カタログの初回送出の確定 ([`finalize_cmaf_catalog`]) と、次の Group への
/// 送り直し ([`handle_catalog_republish`]) の 2 か所から呼ばれる。どちらも同じ分類で扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogSendErrorKind {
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
fn classify_catalog_send_error(publish_error: Option<&Error>) -> CatalogSendErrorKind {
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
async fn handle_catalog_publish_error(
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

struct VideoInputContext<'a> {
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    /// カタログの公開状態 (cmaf のカタログ確定前はメディアを保持する)
    catalog: &'a mut CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    cmaf: &'a mut Option<CmafPublishState>,
    video_encoder: &'a mut Option<encoder::VideoEncoder>,
    video_timescale: &'a mut Option<u64>,
    reencode_video_timescale: &'a mut Option<u64>,
    handle: &'a mut StreamHandle,
    video_group_id: &'a mut u64,
    started_video_group_id: &'a mut Option<u64>,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    locmaf_group_state: &'a mut Option<LocmafGroupState>,
    video_object_id: &'a mut u64,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    gop_tracker: &'a mut GopTracker,
    session_ended: &'a mut bool,
    video_clock: &'a mut WallClockMapper,
    capture_residuals: &'a mut CaptureClockResiduals,
    pending_video_timestamps: &'a mut VecDeque<u64>,
    media_cache: &'a mut MediaCache,
    video_publish_target: &'a mut Option<PublishTarget>,
    video_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
}

/// 映像入力 1 件をエンコードして送信する
/// 映像入力の変換・エンコード・送信の本体
/// 入力フレームをエンコード済みフレーム列へ変換する
async fn encode_video_input_frames(
    context: &mut VideoInputContext<'_>,
    video_input: VideoInput,
) -> Result<(Vec<EncodedFrame>, std::vec::IntoIter<Option<u64>>)> {
    let (mut encoded_frames, input_timestamp, output_timescale) = match video_input {
        // LOCMAF の入力は `run_video_input_body` がエンコーダを通さずに処理する
        VideoInput::Locmaf(_) => {
            return Err(Error::Other(
                "LOCMAF input must be handled before video encoding".to_string(),
            ));
        }
        VideoInput::Raw(frame) => {
            let encoder = context
                .video_encoder
                .as_mut()
                .expect("video encoder enabled");
            // live capture の Timestamp は capture のメディア時刻を epoch
            // マイクロ秒へ換算する。起源はカメラとマイクで異なるため、
            // 換算は映像と音声で別々の時計が持つ
            let timestamp_us = map_capture_timestamp_us(
                context.video_clock,
                context.capture_residuals,
                frame.timestamp_us,
                wall_clock_now_us()?,
            )?;
            (
                encode_video_input(encoder, context.gop_tracker, &frame, timestamp_us)?,
                None,
                None,
            )
        }
        VideoInput::Encoded(frame) => (vec![frame], None, None),
        VideoInput::Reencode { frame, timestamp } => {
            let encoder = context
                .video_encoder
                .as_mut()
                .expect("video encoder enabled");
            // 入力サンプルの PTS (入力トラックの timescale 単位) をマイクロ秒へ
            // 換算して encoder へ渡す。encoder が載せた値は下の
            // `assign_input_timestamps` が入力の PTS で上書きするため、
            // 出力の Timestamp は入力トラックの timescale のままになる
            let timescale = context
                .reencode_video_timescale
                .expect("re-encode video input has a timescale");
            let media_us = media_time_to_micros(timestamp, timescale);
            (
                encode_video_input(encoder, context.gop_tracker, &frame, media_us)?,
                Some(timestamp),
                Some(timescale),
            )
        }
    };
    // 再エンコードでは出力フレームのタイムスタンプに入力サンプルの PTS を
    // 使う。0 フレームを返した入力の PTS は次に出力されたフレームへ引き継ぐ
    assign_input_timestamps(
        context.pending_video_timestamps,
        input_timestamp,
        output_timescale,
        &mut encoded_frames,
    );
    // 出力フレーム列から Group の開始を観測し、次のキーフレーム要求の基準を
    // 進める。戻り値はキーフレームごとの直前 Group 長であり、下のループで
    // debug ログに使う
    let observed_group_durations_us = observe_encoded_frames(
        context.gop_tracker,
        &encoded_frames,
        *context.video_timescale,
    )
    .into_iter();
    Ok((encoded_frames, observed_group_durations_us))
}

/// エンコード済みフレームを Group / Object として送信する
/// キーフレームで新しい Group を開始し、旧 writer を閉じる
/// Group 境界で peer 向けの映像 writer を閉じる
/// 旧映像 writer を終端する
async fn close_video_writer(
    client: &MoqtClient,
    video_publish_target: &Option<PublishTarget>,
    video_request_id: u64,
    writer: SubgroupWriter,
) -> Result<()> {
    writer
        .finish(publish_start_location(
            client,
            video_publish_target.as_ref(),
            video_request_id,
        ))
        .await
}

/// Group 開始位置と次の Group ID を記録する
fn mark_video_group_started(
    context: &mut VideoInputContext<'_>,
    observed_group_durations_us: &mut std::vec::IntoIter<Option<u64>>,
) -> Result<()> {
    *context.started_video_group_id = Some(*context.video_group_id);
    // 直前の Group の長さを出し、カタログへ宣言した
    // maxGopDuration / maxGroupDuration と実機で突き合わせられるようにする
    // (観測したキーフレームごとに 1 件ずつ取り出す)
    if let Some(previous_duration_us) = observed_group_durations_us.next().flatten() {
        tracing::debug!(
            "Previous video group lasted {} ms",
            previous_duration_us / 1_000
        );
    }
    tracing::debug!("Started new video group {}", context.video_group_id);
    *context.video_group_id = group_id::next_group_id(*context.video_group_id)?;
    Ok(())
}

async fn begin_video_group(
    context: &mut VideoInputContext<'_>,
    observed_group_durations_us: &mut std::vec::IntoIter<Option<u64>>,
) -> Result<()> {
    // writer の作成と終端で同じ値を使うため、ここで request_id を
    // 確定させる (`.expect()` の重複も避ける)
    let video_request_id = context.video_request_id.expect("video request_id enabled");
    // request 単位移行で side session へ移した track は、その session
    // の context.handle / data plane で Object を送る ([`publish_sink`])
    let (video_handle, video_data_plane) = publish_sink(
        context.video_publish_target.as_ref(),
        context.handle,
        context.data_plane,
    );
    // cmaf の Object は Properties を載せないため、SUBGROUP_HEADER の PROPERTIES ビットを
    // 立てない (draft-ietf-moq-cmsf-01 §3.3 / draft-ietf-moq-transport-23 §11.3.1)
    let has_properties = !is_deferred_packaging(context.config.packaging);
    // 映像は 1 group = 1 unidirectional stream で送る
    // (draft-ietf-moq-loc-05 §4.2)。datagram 配送は音声トラックだけに
    // 指定でき、キーフレーム (IDR) が 1 QUIC datagram に収まらない
    // 映像では使わない。
    if let Some(writer) = context.current_video_writer.take() {
        close_video_writer(
            context.client,
            context.video_publish_target,
            video_request_id,
            writer,
        )
        .await?;
    }
    // 受信 SUBSCRIBE の購読 (video) の writer も同じ Group 境界で
    // 閉じて開き直す (受信 SUBSCRIBE は次の Group のキーフレームの
    // 先頭から配信するため。Group の途中で受理した購読は次の Group
    // から届く)。PUBLISH 済みの購読と同じ Object を送る
    // (draft-ietf-moq-transport-23 §3.1 の MUST)
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await
        {
            tracing::debug!(
                "Failed to finish a peer video stream: request_id={}, {e}",
                peer.request_id
            );
        }
        if !peer.ended && context.config.stream_mapping == StreamMapping::Group {
            let writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                *context.video_group_id,
                SubgroupIdMode::Zero,
                0,
                DEFAULT_PUBLISHER_PRIORITY,
                has_properties,
                context.client.subscription_filter_start(peer.request_id),
            )
            .await?;
            peer.writer = Some(writer);
        }
    }
    // object モードは Object ごとに Subgroup を開くため、Group の
    // 開始時点では開かない。Object ID は Group の先頭から数え直す
    if context.config.stream_mapping == StreamMapping::Object {
        *context.video_object_id = 0;
    }
    // has_properties は SUBGROUP_HEADER の PROPERTIES ビットに対応し、
    // ヘッダと全オブジェクトで一致が必須 (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header))
    // LOC の映像ストリームには毎フレーム LOC プロパティを付与するため true を渡す。
    // cmaf は Properties を載せないため false になる
    if context.config.stream_mapping == StreamMapping::Group {
        *context.current_video_writer = Some(
            SubgroupWriter::new(
                video_handle,
                video_data_plane,
                video_request_id,
                VIDEO_TRACK_ALIAS,
                *context.video_group_id,
                SubgroupIdMode::Zero,
                0,
                DEFAULT_PUBLISHER_PRIORITY,
                has_properties,
                publish_start_location(
                    context.client,
                    context.video_publish_target.as_ref(),
                    video_request_id,
                ),
            )
            .await?,
        );
    }
    // 「現在の Group ID」は Session へ登録できた Group を記録する。
    // writer の作成前に記録すると、直前の Group の終端 (peer の
    // STOP_SENDING など) や writer の作成が失敗した場合に、送られて
    // いない Group を現在の Group として NEW_GROUP_REQUEST を
    // 誤って無視し得る
    mark_video_group_started(context, observed_group_durations_us)?;
    Ok(())
}

/// 受信 SUBSCRIBE の peer へ同じ Object を送る
async fn send_video_to_peer_subscriptions(
    context: &mut VideoInputContext<'_>,
    ef: &EncodedFrame,
    object_id: u64,
) -> Result<()> {
    let properties = build_video_loc_properties(ef, *context.video_timescale);
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        if context.config.stream_mapping == StreamMapping::Object
            && let Some(group_id) = context.started_video_group_id
        {
            // object モードの購読にも、この Object だけを載せる Subgroup を
            // 開く。PUBLISH 済みの購読と同じ Object ID と Subgroup ID に
            // なる (draft-ietf-moq-transport-23 §3.1 の MUST)
            let mut writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                *group_id,
                SubgroupIdMode::FirstObjectId,
                object_id,
                DEFAULT_PUBLISHER_PRIORITY,
                true,
                context.client.subscription_filter_start(peer.request_id),
            )
            .await?;
            let write_result = writer.write_object(&ef.data, &properties).await;
            let finish_result = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await;
            if let Err(e) = write_result.and(finish_result) {
                if is_peer_stream_reset(&e) {
                    // writer の `write_object` / `finish` は、peer の
                    // STOP_SENDING に起因する失敗を返す前に Session へ
                    // 終端 (`send_data_stream_closed(Reset)`) を通知済み
                    // である。ここで writer を捨てても Session の追跡は
                    // 終端され、保留 PUBLISH_DONE の flush 条件を満たす
                    tracing::info!(
                        "Peer video stream was reset by peer; dropping the subscription: request_id={}",
                        peer.request_id
                    );
                    peer.ended = true;
                } else {
                    return Err(e);
                }
            }
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(&ef.data, &properties).await {
            if is_peer_stream_reset(&e) {
                // `write_object` は STOP_SENDING に起因する失敗を返す前に
                // Session へ終端を通知済みである。writer を捨てても Session
                // の追跡は終端され、後着の STOP_SENDING 観測が再オープン
                // 禁止を記録する
                tracing::info!(
                    "Peer video stream was reset by peer; dropping the subscription: request_id={}",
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

async fn send_encoded_video_frames(
    context: &mut VideoInputContext<'_>,
    encoded_frames: Vec<EncodedFrame>,
    mut observed_group_durations_us: std::vec::IntoIter<Option<u64>>,
) -> Result<()> {
    if is_deferred_packaging(context.config.packaging) {
        for ef in encoded_frames {
            send_cmaf_video_frame(context, ef).await?;
        }
        return Ok(());
    }
    for ef in encoded_frames {
        if ef.is_keyframe {
            begin_video_group(context, &mut observed_group_durations_us).await?;
        }
        let properties = build_video_loc_properties(&ef, *context.video_timescale);
        // object モードでこの Object に割り当てる Group 内の Object ID。
        // 書き込みの成否に関わらず 1 つ消費する (同じ Object ID を別の Object に
        // 使わないため)
        let object_id = *context.video_object_id;
        if context.config.stream_mapping == StreamMapping::Object
            && let Some(group_id) = context.started_video_group_id
        {
            // 1 Object を 1 Subgroup に載せる。Subgroup ID を最初の Object ID
            // から決めるモード (FirstObjectId) は Object ごとに一意になり、
            // Group 内で衝突しない。FIRST_OBJECT はこの Subgroup の最初の
            // Object が publisher によりその Subgroup に最初に公開された
            // Object であることを示すため true になる
            // (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header))
            let video_request_id = context.video_request_id.expect("video request_id enabled");
            let (video_handle, video_data_plane) = publish_sink(
                context.video_publish_target.as_ref(),
                context.handle,
                context.data_plane,
            );
            *context.current_video_writer = Some(
                SubgroupWriter::new(
                    video_handle,
                    video_data_plane,
                    video_request_id,
                    VIDEO_TRACK_ALIAS,
                    *group_id,
                    SubgroupIdMode::FirstObjectId,
                    object_id,
                    DEFAULT_PUBLISHER_PRIORITY,
                    true,
                    publish_start_location(
                        context.client,
                        context.video_publish_target.as_ref(),
                        video_request_id,
                    ),
                )
                .await?,
            );
            *context.video_object_id += 1;
        }
        if let Some(writer) = context.current_video_writer.as_mut() {
            // 保持する Location と SUBGROUP_OBJECT に載る Object ID を一致させる
            // ため、書き込む前に writer が使う Location を取る
            let object_location = writer.next_object_location();
            let outcome = writer.write_object(&ef.data, &properties).await?;
            if outcome == ObjectFilterOutcome::Pass {
                // フィルタを通過して実際に送った Object だけを保持する。送って
                // いない Object を FETCH で配ると購読のフィルタを迂回する
                context.media_cache.insert(
                    context.namespace,
                    context.config.track_name.as_bytes(),
                    object_location,
                    &properties,
                    &ef.data,
                )?;
            }
        }
        if context.config.stream_mapping == StreamMapping::Object
            && let Some(writer) = context.current_video_writer.take()
        {
            // object モードでは 1 Object を書いたら Subgroup を閉じる。
            // 次の Object は新しい Subgroup に載せる
            let video_request_id = context.video_request_id.expect("video request_id enabled");
            writer
                .finish(publish_start_location(
                    context.client,
                    context.video_publish_target.as_ref(),
                    video_request_id,
                ))
                .await?;
        }
        // 受信 SUBSCRIBE の購読にも同じ Object を送る
        // (draft-ietf-moq-transport-23 §3.1 の "the publisher MUST send the
        // Object once for each matching subscription")。フィルタと PAUSED は
        // Session が subscription ごとに評価するため、Pass の成否は送信側の
        // 状態に使わない (context.media_cache / 送信統計は PUBLISH 購読の writer の
        // Pass を基準にする)。購読が reset された stream だけを捨てる
        send_video_to_peer_subscriptions(context, &ef, object_id).await?;
    }
    Ok(())
}

/// cmaf の 1 sample 分の chunk を組み立て、PUBLISH / 購読者 / FETCH 用の保持へ配る
///
/// chunk のバイト列は 1 sample につき 1 回だけ組み立て、同じ Object を送るすべての経路で
/// 同じものを使う。経路は PUBLISH の writer、受信 SUBSCRIBE の購読者、`media_cache` である。
/// cmaf の Object は Properties を載せないため、`SubgroupWriter` には
/// `has_properties: false` を渡して作られた writer を使う。
async fn send_cmaf_video_frame(
    context: &mut VideoInputContext<'_>,
    ef: EncodedFrame,
) -> Result<()> {
    if context.config.packaging == Packaging::Locmaf {
        return send_live_locmaf_video_frame(context, ef).await;
    }
    if context.config.stream_mapping != StreamMapping::Group {
        return Err(Error::Other(
            "cmaf packaging requires the group stream mapping".to_string(),
        ));
    }
    {
        let cmaf = context
            .cmaf
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
        record_cmaf_video_sample_entry(cmaf, &ef)?;
    }
    if ef.is_keyframe {
        // Group の境界は CMAF Fragment の境界と一致させる。キーフレームで新しい Group を
        // 開始し、先行ピクチャを持たない SAP type 1 の Object で始める
        // (draft-ietf-moq-cmsf-01 §3.4)
        let mut no_group_durations = Vec::<Option<u64>>::new().into_iter();
        begin_video_group(context, &mut no_group_durations).await?;
    }
    let cmaf = context
        .cmaf
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
    let track = cmaf
        .video
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF video track is not configured".to_string()))?;
    let duration = track.duration;
    let (payload, _) = match &mut track.writer {
        DeferredTrackWriter::Cmaf(writer) => {
            writer.write(&ef.data, duration, ef.is_keyframe, ef.timestamp)?
        }
        DeferredTrackWriter::Locmaf(_) => {
            return Err(Error::Other(
                "CMAF packaging is not initialized for the video track".to_string(),
            ));
        }
    };
    let properties = LocProperties::new();
    // PUBLISH の writer へ書き、フィルタを通過した Object だけを FETCH 用に保持する
    if let Some(writer) = context.current_video_writer.as_mut() {
        let location = writer.next_object_location();
        let outcome = writer.write_object(&payload, &properties).await?;
        if outcome == ObjectFilterOutcome::Pass {
            context.media_cache.insert_without_properties(
                context.namespace,
                context.config.track_name.as_bytes(),
                location,
                &payload,
            );
        }
    } else {
        // peer の reset や session 移行で writer を閉じた後、同じ Group の残りを
        // 中途半端に送らない。次のキーフレーム (Group の先頭) から再開する
        tracing::debug!("Skipping a CMAF video sample without an open subgroup stream");
        return Ok(());
    }
    // 受信 SUBSCRIBE の購読者にも同じ bytes を送る
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(&payload, &properties).await {
            if is_peer_stream_reset(&e) {
                tracing::info!(
                    "Peer video stream was reset by peer; dropping the subscription: request_id={}",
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

async fn run_video_input_body(
    context: &mut VideoInputContext<'_>,
    video_input: VideoInput,
) -> Result<()> {
    // CMAF 入力はエンコード済み sample の列ではなく CMAF chunk を運ぶため、
    // エンコーダと LOC property の経路を通さず LOCMAF の Object を組み立てて送る
    let video_input = match video_input {
        VideoInput::Locmaf(input) => return send_locmaf_input(context, input).await,
        other => other,
    };
    // カメラ / 疑似キャプチャは生フレームをエンコードし、MP4 パススルーは
    // エンコード済みサンプルをそのまま送り、MP4 再エンコードはデコード済みの
    // 生フレームをエンコードする
    // `output_timescale` は、encoder が付けた Timestamp がマイクロ秒である
    // ことを示す。入力より出力が多いときに、その値を入力の単位へ戻すために使う
    let (encoded_frames, observed_group_durations_us) =
        encode_video_input_frames(context, video_input).await?;
    // cmaf のカタログが確定して完全カタログの初回送出が完了するまでは、エンコードだけを
    // 行って sample を保持する。映像は最初のキーフレームから保持し、Group の先頭を
    // キーフレームにする
    if is_deferred_packaging(context.config.packaging)
        && !context.catalog.publication.can_publish_media()
    {
        return buffer_cmaf_video_frames(context, encoded_frames);
    }
    send_encoded_video_frames(context, encoded_frames, observed_group_durations_us).await
}

/// cmaf の映像 sample をカタログ確定まで保持する
///
/// 最初のキーフレームより前の sample は捨てる。エンコーダ経路ではキーフレームごとに
/// sample entry を組み直し、最初の sample entry から変わっていたらエラーにする。
fn buffer_cmaf_video_frames(
    context: &mut VideoInputContext<'_>,
    encoded_frames: Vec<EncodedFrame>,
) -> Result<()> {
    let cmaf = context
        .cmaf
        .as_mut()
        .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
    for ef in encoded_frames {
        record_cmaf_video_sample_entry(cmaf, &ef)?;
        // キーフレームでない先頭 sample は `record_video_sample` が捨てる
        if !cmaf
            .gate
            .record_video_sample(ef.is_keyframe, ef.data.len())?
        {
            continue;
        }
        cmaf.buffer.video.push_back(BufferedCmafSample {
            data: ef.data,
            video_config: ef.video_config,
            timestamp: ef.timestamp,
            keyframe: ef.is_keyframe,
            duration_us: 0,
        });
    }
    Ok(())
}

/// cmaf の映像 sample entry をキーフレームから組み直し、変化を検出する
///
/// `--input-mp4` のパススルーは元の MP4 の sample entry をそのまま使うため、組み直さない
/// (組み直した entry は元の entry と一致しない)。配信中に entry が変わると init segment の
/// 差し替えと購読側の再初期化が必要になり、本実装の範囲を超えるためエラーにする。
fn record_cmaf_video_sample_entry(cmaf: &mut CmafPublishState, ef: &EncodedFrame) -> Result<()> {
    let Some(track) = cmaf.video.as_mut() else {
        return Ok(());
    };
    if !track.from_encoder || !ef.is_keyframe {
        return Ok(());
    }
    let clear_entry =
        cmaf_packaging::video_sample_entry(track.codec, ef.video_config.as_deref(), &ef.data)?;
    let subsample = video_subsample_state(&clear_entry);
    let entry = match cmaf.encryption.as_ref() {
        Some(encryption) => {
            // 対応しない sample entry を暗号化すると、カタログと init segment だけが保護を
            // 宣言してサンプルは平文のまま送ることになる。起動時の gate
            // ([`validate_clear_key_config`]) がエンコーダ経路のコーデックを限定しているため
            // 公開された入口からは到達しないが、sample entry が対応外ならここで失敗させる
            if subsample.is_none() {
                return Err(Error::Other(
                    "CENC video encryption supports avc1, hvc1, hev1, av01, and vp09 sample entries"
                        .to_string(),
                ));
            }
            protect_entry(&clear_entry, encryption)?
        }
        None => clear_entry,
    };
    match track.sample_entry.as_ref() {
        Some(initial) => ensure_cmaf_sample_entry_unchanged(initial, &entry),
        None => {
            track.sample_entry = Some(entry);
            track.subsample = subsample;
            Ok(())
        }
    }
}

/// ライブ LOCMAF の映像 1 フレームを暗号化して送る
async fn send_live_locmaf_video_frame(
    context: &mut VideoInputContext<'_>,
    ef: EncodedFrame,
) -> Result<()> {
    let chunk = {
        let cmaf = context.cmaf.as_mut().ok_or_else(|| {
            Error::Other("LOCMAF publishing state is not initialized".to_string())
        })?;
        record_cmaf_video_sample_entry(cmaf, &ef)?;
        let encryption = cmaf.encryption.as_ref();
        let track = cmaf
            .video
            .as_mut()
            .ok_or_else(|| Error::Other("LOCMAF video track is not configured".to_string()))?;
        let (payload, cenc) = match encryption {
            Some(encryption) => {
                // 暗号化する track の sample entry は最初のキーフレームで確定している。対応しない
                // sample entry は `record_cmaf_video_sample_entry` が拒否するため、ここで
                // `None` になるのは実装の不整合である
                let subsamples = track
                    .subsample
                    .as_mut()
                    .ok_or_else(|| {
                        Error::Other(
                            "the video subsample state is not initialized; CENC subsample encryption needs a supported sample entry"
                                .to_string(),
                        )
                    })?
                    .subsamples(&ef.data)?;
                let (payload, cenc) = encrypt_locmaf_sample(encryption, &ef.data, subsamples)?;
                (Some(payload), Some(cenc))
            }
            None => (None, None),
        };
        let duration = track.duration;
        match &mut track.writer {
            // 平文の配信ではサンプルをそのまま渡し、chunk の組み立てで 1 回だけ複製する
            DeferredTrackWriter::Locmaf(writer) => Box::new(writer.write(
                payload.as_deref().unwrap_or(ef.data.as_slice()),
                duration,
                ef.is_keyframe,
                ef.timestamp,
                cenc,
            )?),
            DeferredTrackWriter::Cmaf(_) => {
                return Err(Error::Other(
                    "LOCMAF packaging is not initialized for the video track".to_string(),
                ));
            }
        }
    };
    send_locmaf_input(
        context,
        LocmafInput::Chunk {
            chunk,
            starts_group: ef.is_keyframe,
        },
    )
    .await
}

/// 1 サンプル分を暗号化して LOCMAF の cenc を組み立てる
///
/// `subsamples` が空なら full-sample 暗号化、空でなければ subsample 暗号化になる。映像は
/// [`VideoSubsampleState::subsamples`] が組み立てた並びを渡し、音声は空を渡す。
fn encrypt_locmaf_sample(
    encryption: &LiveEncryption,
    data: &[u8],
    subsamples: Vec<Subsample>,
) -> Result<(Vec<u8>, LocmafCenc)> {
    let iv = cenc::random_iv(usize::from(LIVE_LOCMAF_PER_SAMPLE_IV_SIZE))
        .map_err(|e| Error::Other(format!("failed to generate an IV: {e}")))?;
    // cenc を先に組み立てておくと、IV と subsample を clone せずに
    // `SampleEncryption` へ move できる
    let cenc = locmaf_packaging::build_cenc(&iv, &subsamples)
        .map_err(|e| Error::Other(format!("failed to build the LOCMAF cenc: {e}")))?;
    let sample = SampleEncryption { iv, subsamples };
    let encrypted = cenc::encrypt_sample(&encryption.key, &encryption.track, &sample, data)
        .map_err(|e| Error::Other(format!("failed to encrypt the LOCMAF sample: {e}")))?;
    Ok((encrypted, cenc))
}

/// 配信中の sample entry が最初のものから変わっていないことを確かめる
///
/// `SampleEntry` は `PartialEq` を実装しているため、組み直した entry をそのまま比べられる。
/// 変化を検出したら英語のエラーログを出してエラーを返す。
fn ensure_cmaf_sample_entry_unchanged(initial: &SampleEntry, current: &SampleEntry) -> Result<()> {
    if initial == current {
        return Ok(());
    }
    tracing::error!(
        "The CMAF sample entry changed while publishing; replacing the init segment is out of scope"
    );
    Err(Error::Other(
        "the CMAF sample entry changed while publishing".to_string(),
    ))
}

/// CMAF segment の先頭で LOCMAF の group を開始する
///
/// 1 group = 1 CMAF segment であり、group の全 Object を単一の subgroup に載せる
/// (draft-einarsson-moq-locmaf-02 §3)。LOCMAF の Object は Properties を載せないため、
/// `SubgroupWriter` には `has_properties: false` を渡す。
async fn begin_locmaf_group(context: &mut VideoInputContext<'_>) -> Result<()> {
    let video_request_id = context.video_request_id.expect("video request_id enabled");
    let (video_handle, video_data_plane) = publish_sink(
        context.video_publish_target.as_ref(),
        context.handle,
        context.data_plane,
    );
    if let Some(writer) = context.current_video_writer.take() {
        close_video_writer(
            context.client,
            context.video_publish_target,
            video_request_id,
            writer,
        )
        .await?;
    }
    // 受信 SUBSCRIBE の購読も同じ group 境界で writer を閉じて開き直す。
    // Group の途中で受理した購読は次の Group から届く
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(context.client.subscription_filter_start(peer.request_id))
                .await
        {
            tracing::debug!(
                "Failed to finish a peer video stream: request_id={}, {e}",
                peer.request_id
            );
        }
        if !peer.ended {
            let writer = SubgroupWriter::new(
                context.handle,
                context.data_plane,
                peer.request_id,
                peer.alias,
                *context.video_group_id,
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
    *context.current_video_writer = Some(
        SubgroupWriter::new(
            video_handle,
            video_data_plane,
            video_request_id,
            VIDEO_TRACK_ALIAS,
            *context.video_group_id,
            SubgroupIdMode::Zero,
            0,
            DEFAULT_PUBLISHER_PRIORITY,
            false,
            publish_start_location(
                context.client,
                context.video_publish_target.as_ref(),
                video_request_id,
            ),
        )
        .await?,
    );
    // 送信した group を記録してから次の group id へ進める
    *context.started_video_group_id = Some(*context.video_group_id);
    tracing::debug!("Started new CMAF group {}", context.video_group_id);
    *context.video_group_id = group_id::next_group_id(*context.video_group_id)?;
    // group の先頭では参照状態を捨て、最初の moof を持つ Object を full header にする
    if let Some(state) = context.locmaf_group_state.as_mut() {
        state.reset();
    }
    Ok(())
}

/// 1 つの LOCMAF Object を組み立てて PUBLISH / 購読者 / FETCH 用の保持へ配る
///
/// 組み立てた bytes は PUBLISH、受信 SUBSCRIBE の購読者、`media_cache` で同じものを使う。
/// 経路ごとに組み立てると同じ Location の payload が変わり、MOQT の Malformed 条件に触れる。
async fn send_locmaf_object(context: &mut VideoInputContext<'_>, payload: &[u8]) -> Result<()> {
    let properties = LocProperties::new();
    let writer = context
        .current_video_writer
        .as_mut()
        .expect("LOCMAF subgroup writer is open");
    let location = writer.next_object_location();
    let outcome = writer.write_object(payload, &properties).await?;
    if outcome == ObjectFilterOutcome::Pass {
        // フィルタを通過して実際に送った Object だけを保持する
        context.media_cache.insert_without_properties(
            context.namespace,
            context.config.track_name.as_bytes(),
            location,
            payload,
        );
    }
    // 受信 SUBSCRIBE の購読者にも同じ bytes を送る
    for peer in context.peer_subscriptions.iter_mut() {
        if peer.track != PublishedTrack::Video || peer.ended {
            continue;
        }
        let Some(writer) = peer.writer.as_mut() else {
            continue;
        };
        if let Err(e) = writer.write_object(payload, &properties).await {
            if is_peer_stream_reset(&e) {
                tracing::info!(
                    "Peer video stream was reset by peer; dropping the subscription: request_id={}",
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

/// CMAF chunk 1 件を LOCMAF の Object として送る
///
/// group の最初の chunk は full header、以降は delta header で組み立てる。次の場合は
/// full header に切り替える (draft-einarsson-moq-locmaf-02 §7.1 / §12.2 / §8.4)。
///
/// - `encode_delta` が [`LocmafError::ChunkMismatch`] を返したとき (BMDT の導出と合わない)
/// - rawBoxes Object を出した直後 (参照状態を捨てるため、次の moof は full header になる)
async fn send_locmaf_input(context: &mut VideoInputContext<'_>, input: LocmafInput) -> Result<()> {
    if input.starts_group() {
        begin_locmaf_group(context).await?;
    } else if context.current_video_writer.is_none() {
        // 購読者の reset や session 移行で書き込み先を閉じた後、同じ segment の残りを
        // 中途半端な group として送らない。次の segment (group) の先頭から再開する
        tracing::debug!("Skipping a LOCMAF chunk without an open subgroup stream");
        return Ok(());
    }

    let payload = match input {
        LocmafInput::Chunk { chunk, .. } => {
            let state = context
                .locmaf_group_state
                .as_mut()
                .expect("LOCMAF group state is initialized");
            let object = encode_locmaf_object(state, &chunk).map_err(locmaf_encode_error)?;
            object.encode().map_err(locmaf_encode_error)?
        }
        LocmafInput::RawBoxes { boxes, .. } => {
            let object = LocmafObject::new_raw_boxes(boxes).map_err(locmaf_encode_error)?;
            let payload = object.encode().map_err(locmaf_encode_error)?;
            // rawBoxes Object は in-group の参照状態を捨てる (§9.3)。次の moof を持つ
            // Object は full header になる
            if let Some(state) = context.locmaf_group_state.as_mut() {
                state.reset();
            }
            payload
        }
    };
    send_locmaf_object(context, &payload).await
}

/// LOCMAF の codec エラーを publisher のエラーへ写す
fn locmaf_encode_error(error: LocmafError) -> Error {
    Error::Other(format!("failed to encode a LOCMAF object: {error}"))
}

/// effective 値の chunk から LOCMAF Object を組み立てる
///
/// 参照状態が無いとき (group の先頭、rawBoxes の直後、新しい segment の先頭) は full header
/// で出す (draft-einarsson-moq-locmaf-02 §7.1 / §9.3)。参照状態があるときは delta header を
/// 試し、BMDT が前の chunk の尺の合計から導出した値と合わない (`ChunkMismatch`) 場合は
/// full header に切り替える (§12.2 は、ずれた chunk を full header で出す MUST を課す)。
fn encode_locmaf_object(
    state: &mut LocmafGroupState,
    chunk: &LocmafChunk,
) -> std::result::Result<LocmafObject, LocmafError> {
    if !state.has_reference() {
        return state.encode_full(chunk);
    }
    match state.encode_delta(chunk) {
        Ok(object) => Ok(object),
        Err(LocmafError::ChunkMismatch) => {
            tracing::debug!(
                "LOCMAF chunk does not continue the previous timeline; sending a full header"
            );
            state.encode_full(chunk)
        }
        Err(e) => Err(e),
    }
}

/// 映像入力の処理結果をループの流れへ写す
async fn handle_video_input_outcome(
    context: &mut VideoInputContext<'_>,
    outcome: Result<()>,
) -> Result<LoopFlow> {
    match outcome {
        Ok(()) => {}
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        Err(e) if is_peer_stream_reset(&e) => {
            // peer が subgroup stream を cancel した (§11.3.2)。該当ストリームの
            // writer を捨て、次の group id へ進める。STOP_SENDING を受けた
            // Subgroup の再オープンは購読を再開する REQUEST_UPDATE (PAUSED 1→0) の受理まで
            // 禁止されるため、同じ group id (この example は subgroup id 0 固定) を
            // 使うと `send_subgroup_header` が拒否される。
            // writer の `write_object` / `finish` は、失敗を返す前に Session へ終端
            // (`send_data_stream_closed(Reset)`) を通知済みである。writer を捨てても
            // Session の追跡は終端され、保留 PUBLISH_DONE の flush 条件を満たす
            *context.current_video_writer = None;
            if let Some(state) = context.locmaf_group_state.as_mut() {
                state.reset();
            }
            if context.config.stream_mapping == StreamMapping::Group {
                *context.video_group_id = group_id::next_group_id(*context.video_group_id)?;
                tracing::info!(
                    "Subgroup stream was reset by peer; dropping the current video group"
                );
            } else {
                // object モードでは Subgroup は 1 Object ごとに閉じる。peer が reset
                // したのはその Object だけであり、Group の残りは別の Subgroup で
                // 送り続けられる
                tracing::info!(
                    "Subgroup stream was reset by peer; dropping the current video object"
                );
            }
        }
        Err(e) => {
            // MOQT メッセージの encode / decode 失敗は終了コード付きで閉じる
            close_on_message_error(context.client, &e).await;
            return Err(e);
        }
    }
    Ok(LoopFlow::Continue)
}

async fn handle_video_input(
    state: &mut PublisherPipelineState<'_>,
    video_input: Option<VideoInput>,
) -> Result<LoopFlow> {
    let mut context = VideoInputContext {
        config: &mut *state.config,
        namespace: &mut *state.namespace,
        catalog: &mut *state.catalog,
        cmaf: &mut *state.cmaf,
        video_encoder: &mut *state.video_encoder,
        video_timescale: &mut *state.video_timescale,
        reencode_video_timescale: &mut *state.reencode_video_timescale,
        handle: &mut *state.handle,
        video_group_id: &mut *state.video_group_id,
        started_video_group_id: &mut *state.started_video_group_id,
        current_video_writer: &mut *state.current_video_writer,
        locmaf_group_state: &mut *state.locmaf_group_state,
        video_object_id: &mut *state.video_object_id,
        peer_subscriptions: &mut *state.peer_subscriptions,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        video_clock: &mut *state.video_clock,
        capture_residuals: &mut *state.capture_residuals,
        pending_video_timestamps: &mut *state.pending_video_timestamps,
        media_cache: &mut *state.media_cache,
        video_publish_target: &mut *state.video_publish_target,
        video_request_id: &mut *state.video_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
    };
    let Some(video_input) = video_input else {
        tracing::info!("Video input channel closed");
        // cmaf でカタログを確定できていないまま入力が尽きた場合、初期化に必要な sample を
        // 揃えられないためメディアを公開せずに英語のエラーを返す
        if is_deferred_packaging(state.config.packaging)
            && !state.catalog.publication.can_republish()
        {
            return Err(Error::Other(
                "video input ended before the CMAF catalog could be finalized".to_string(),
            ));
        }
        return Ok(LoopFlow::Break);
    };
    let outcome = run_video_input_body(&mut context, video_input).await;
    handle_video_input_outcome(&mut context, outcome).await
}

struct AudioInputContext<'a> {
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    /// カタログの公開状態 (cmaf のカタログ確定前はメディアを保持する)
    catalog: &'a mut CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    cmaf: &'a mut Option<CmafPublishState>,
    audio_encoder: &'a mut Option<AudioEncoder>,
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    audio_catch_up_logged_dropped_frames: &'a mut u64,
    audio_samples_per_frame: &'a mut Option<usize>,
    audio_timescale: &'a mut Option<u64>,
    audio_config: &'a mut Option<Vec<u8>>,
    handle: &'a mut StreamHandle,
    audio_group_id: &'a mut u64,
    audio_frame_count: &'a mut u64,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    session_ended: &'a mut bool,
    audio_pcm_buf: &'a mut Vec<i16>,
    audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    audio_fade_next_head: &'a mut bool,
    audio_clock: &'a mut AudioTimestampClock,
    capture_residuals: &'a mut CaptureClockResiduals,
    audio_timeline: &'a mut AudioCaptureTimeline,
    media_cache: &'a mut MediaCache,
    audio_publish_target: &'a mut Option<PublishTarget>,
    audio_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    audio_config_sent: &'a mut bool,
    /// 開いている音声の Subgroup writer (LOCMAF の音声だけが使う)
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// LOCMAF の音声 track の in-group 参照状態
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    /// 直前に開始した映像 Group の ID (音声 Group をキーフレーム境界に揃えるために使う)
    started_video_group_id: &'a mut Option<u64>,
    /// LOCMAF の音声 Group の境界を決める状態
    locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
}

impl AudioInputContext<'_> {
    /// LOCMAF の音声 Object を送るための context を組み立てる
    fn locmaf_audio(&mut self) -> LocmafAudioContext<'_> {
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
struct AudioFadeContext<'a> {
    config: &'a mut Config,
    /// カタログの公開状態 (未公開のメディアを送出しないために使う)
    catalog: &'a mut CatalogState,
    /// cmaf の配信状態
    cmaf: &'a mut Option<CmafPublishState>,
    audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    audio_encoder: &'a mut Option<AudioEncoder>,
    audio_config_sent: &'a mut bool,
    audio_timescale: &'a mut Option<u64>,
    audio_publish_target: &'a mut Option<PublishTarget>,
    handle: &'a mut StreamHandle,
    data_plane: &'a mut DataPlaneHandle,
    audio_request_id: &'a mut Option<u64>,
    audio_group_id: &'a mut u64,
    namespace: &'a mut TrackNamespace,
    media_cache: &'a mut MediaCache,
    audio_config: &'a mut Option<Vec<u8>>,
    client: &'a mut MoqtClient,
}

/// フェード用に保持している最後の音声チャンクを cmaf / loc として送る
///
/// LOCMAF の音声は [`flush_locmaf_audio_fade`] が送る。
async fn flush_audio_fade(context: AudioFadeContext<'_>) -> Result<()> {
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
        let cmaf = cmaf
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
        let track = cmaf
            .audio
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF audio track is not configured".to_string()))?;
        let duration = track.duration;
        let (payload, _) = match &mut track.writer {
            DeferredTrackWriter::Cmaf(writer) => {
                writer.write(&encoded, duration, true, timestamp)?
            }
            // LOCMAF の音声は 1 sample = 1 Object であり、この経路を通らない
            DeferredTrackWriter::Locmaf(_) => {
                return Err(Error::Other(
                    "the LOCMAF audio track must be flushed through the LOCMAF path".to_string(),
                ));
            }
        };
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
                &payload,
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
                    &payload,
                )?;
            } else {
                media_cache.insert_without_properties(
                    namespace,
                    AUDIO_TRACK_NAME.as_bytes(),
                    object_location,
                    &payload,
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
async fn flush_locmaf_audio_fade(context: &mut AudioInputContext<'_>) -> Result<()> {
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
    let chunk = build_locmaf_audio_chunk(&mut *context.cmaf, &encoded, timestamp)?;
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
async fn finish_audio_input(context: &mut AudioInputContext<'_>) -> Result<()> {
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
struct AudioProcessContext<'a> {
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    /// カタログの公開状態 (cmaf のカタログ確定前はメディアを保持する)
    catalog: &'a mut CatalogState,
    /// cmaf の配信状態
    cmaf: &'a mut Option<CmafPublishState>,
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    audio_catch_up_logged_dropped_frames: &'a mut u64,
    audio_timescale: &'a mut Option<u64>,
    audio_config: &'a mut Option<Vec<u8>>,
    handle: &'a mut StreamHandle,
    audio_group_id: &'a mut u64,
    audio_frame_count: &'a mut u64,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    audio_pcm_buf: &'a mut Vec<i16>,
    audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    audio_fade_next_head: &'a mut bool,
    audio_timeline: &'a mut AudioCaptureTimeline,
    media_cache: &'a mut MediaCache,
    audio_publish_target: &'a mut Option<PublishTarget>,
    audio_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    audio_encoder: &'a mut Option<AudioEncoder>,
    audio_config_sent: &'a mut bool,
    /// 開いている音声の Subgroup writer (LOCMAF の音声だけが使う)
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// LOCMAF の音声 track の in-group 参照状態
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    /// 直前に開始した映像 Group の ID (音声 Group をキーフレーム境界に揃えるために使う)
    started_video_group_id: &'a mut Option<u64>,
    /// LOCMAF の音声 Group の境界を決める状態
    locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
    /// session が終了したかどうか
    session_ended: &'a mut bool,
}

/// 音声 PCM をチャンクごとにエンコードして送信する
struct AudioPeerContext<'a> {
    config: &'a mut Config,
    audio_timescale: &'a mut Option<u64>,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    handle: &'a mut StreamHandle,
    audio_group_id: &'a mut u64,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
}

/// 受信 SUBSCRIBE の peer へ音声 Object を送る
/// peer へ音声 Object を datagram で送る
async fn send_audio_to_peer_datagram(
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
struct AudioPeerStreamContext<'a> {
    /// session の stream handle
    handle: &'a mut StreamHandle,
    /// data plane の handle
    data_plane: &'a mut DataPlaneHandle,
    /// 音声の Group ID
    audio_group_id: &'a mut u64,
    /// 購読フィルタの開始位置を引くための client
    client: &'a mut MoqtClient,
    /// 送信先の購読
    peer: &'a mut PeerSubscription,
    /// 送る Object の Properties (cmaf では空)
    properties: &'a LocProperties,
    /// Subgroup に Properties を載せるか (cmaf では偽)
    has_properties: bool,
}

async fn send_audio_to_peer_stream(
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

async fn send_audio_to_peer_subscriptions(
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

struct AudioSendContext<'a> {
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    audio_config_sent: &'a mut bool,
    media_cache: &'a mut MediaCache,
    audio_publish_target: &'a mut Option<PublishTarget>,
    audio_request_id: &'a mut Option<u64>,
    audio_group_id: &'a mut u64,
    handle: &'a mut StreamHandle,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
}

/// 音声 Object を datagram または stream で送信する
/// 音声 Object を datagram で送信する
async fn send_audio_datagram(
    context: AudioDatagramContext<'_>,
    encoded: &[u8],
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
            encoded,
        )?;
    }
    Ok(AudioObjectSent {
        outcome,
        queued_wall_clock_ms,
        completed_wall_clock_ms,
    })
}

/// 音声 Object を stream で送信する
async fn send_audio_stream(
    context: AudioStreamContext<'_>,
    encoded: &[u8],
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
                encoded,
            )?;
        } else {
            media_cache.insert_without_properties(
                namespace,
                AUDIO_TRACK_NAME.as_bytes(),
                object_location,
                encoded,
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

struct AudioDatagramContext<'a> {
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    audio_config_sent: &'a mut bool,
    media_cache: &'a mut MediaCache,
    audio_publish_target: &'a mut Option<PublishTarget>,
    audio_request_id: &'a mut Option<u64>,
    audio_group_id: &'a mut u64,
    handle: &'a mut StreamHandle,
    data_plane: &'a mut DataPlaneHandle,
}

struct AudioStreamContext<'a> {
    namespace: &'a mut TrackNamespace,
    audio_config_sent: &'a mut bool,
    media_cache: &'a mut MediaCache,
    audio_publish_target: &'a mut Option<PublishTarget>,
    audio_request_id: &'a mut Option<u64>,
    audio_group_id: &'a mut u64,
    handle: &'a mut StreamHandle,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
}

async fn send_audio_object(
    context: AudioSendContext<'_>,
    encoded: &[u8],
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
    // 使わず subgroup で送り、Properties を載せない (draft-ietf-moq-cmsf-01 §3.3)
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

struct AudioEncodeContext<'a> {
    audio_pcm_buf: &'a mut Vec<i16>,
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    audio_catch_up_logged_dropped_frames: &'a mut u64,
    audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    audio_fade_next_head: &'a mut bool,
}

/// バッファから 1 チャンクを取り出してエンコードする
async fn encode_audio_chunk(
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

struct AudioDeliverContext<'a> {
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    /// cmaf の配信状態 (chunk の組み立てに使う)
    cmaf: &'a mut Option<CmafPublishState>,
    audio_config_sent: &'a mut bool,
    media_cache: &'a mut MediaCache,
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    audio_publish_target: &'a mut Option<PublishTarget>,
    audio_request_id: &'a mut Option<u64>,
    audio_group_id: &'a mut u64,
    audio_frame_count: &'a mut u64,
    handle: &'a mut StreamHandle,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    audio_timescale: &'a mut Option<u64>,
    audio_config: &'a mut Option<Vec<u8>>,
    /// 開いている音声の Subgroup writer (LOCMAF の音声だけが使う)
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// LOCMAF の音声 track の in-group 参照状態
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    /// 直前に開始した映像 Group の ID (音声 Group をキーフレーム境界に揃えるために使う)
    started_video_group_id: &'a mut Option<u64>,
    /// LOCMAF の音声 Group の境界を決める状態
    locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
    /// session が終了したかどうか
    session_ended: &'a mut bool,
}

/// live LOCMAF の音声 chunk の decode timeline の直前の状態
///
/// draft-einarsson-moq-locmaf-02 §12.2 は delta header の BMDT を直前の chunk の effective な
/// sample duration の合計から導出する。導出が成り立つのは decode timeline が連続している
/// 場合だけであり、CMAF もその連続性を要求する。
#[derive(Debug, Clone, Copy)]
struct AudioDecodeTimeline {
    /// 直前の chunk の BMDT
    base_media_decode_time: u64,
    /// 直前の chunk の尺 (音声 track の timescale)
    duration: u32,
}

impl AudioDecodeTimeline {
    /// 次の chunk の BMDT を決め、状態をその値へ進める
    ///
    /// capture の TIMESTAMP が直前の chunk の終端から半チャンク以内なら、capture の時計の
    /// 揺れとみなして終端に揃える。離れている場合は chunk の取りこぼしや入力の splice に
    /// よる不連続とみなし、TIMESTAMP をそのまま使う。不連続とみなした chunk は導出値と
    /// 一致しないため、呼び出し側は full header で送る (§12.2)。
    fn advance(&mut self, timestamp: u64, duration: u32) -> u64 {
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

/// LOCMAF の音声 1 サンプルを、暗号化して chunk に組み立てる
///
/// 音声は full-sample 暗号化なので subsample を渡さない。ライブ入力の通常の音声と、
/// 入力が尽きたときに送る [`flush_locmaf_audio_fade`] の最後のチャンクが同じ組み立てを通る。
///
/// # Errors
///
/// LOCMAF の配信状態か音声 track が無い、または track の writer が LOCMAF 用でない場合に
/// エラーになる。
fn build_locmaf_audio_chunk(
    cmaf: &mut Option<CmafPublishState>,
    encoded: &[u8],
    timestamp: u64,
) -> Result<LocmafChunk> {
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
            let (payload, cenc) = encrypt_locmaf_sample(encryption, encoded, Vec::new())?;
            (Some(payload), Some(cenc))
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
    match &mut track.writer {
        // 平文の配信ではサンプルをそのまま渡し、chunk の組み立てで 1 回だけ複製する
        DeferredTrackWriter::Locmaf(writer) => Ok(writer.write(
            payload.as_deref().unwrap_or(encoded),
            duration,
            true,
            timestamp,
            cenc,
        )?),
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
fn locmaf_audio_timescale(cmaf: &Option<CmafPublishState>) -> Result<u32> {
    cmaf.as_ref()
        .and_then(|cmaf| cmaf.audio.as_ref())
        .map(|track| track.timescale)
        .ok_or_else(|| Error::Other("LOCMAF audio track is not configured".to_string()))
}

/// 音声 Group の境界を決める入力
struct LocmafAudioGroupBoundary {
    /// 映像を配信するか
    video_enabled: bool,
    /// 直前に開始した映像 Group の ID
    ///
    /// 映像の Group が始まるたびに進むため、音声側はこの値の変化でキーフレーム境界を
    /// 観測する。`None` はまだ映像の Group が始まっていないことを表す。
    started_video_group_id: Option<u64>,
    /// 音声の Subgroup writer が開いているか
    ///
    /// 開いていない場合 (最初の Object、peer の reset の直後) は、その Object から
    /// Group を始める必要がある。
    writer_open: bool,
    /// 送ろうとしている Object の TIMESTAMP (音声 track の timescale)
    timestamp: u64,
    /// 音声 track の timescale
    timescale: u32,
    /// 時間窓で区切るときの長さ (ms)
    gop_duration_ms: u32,
}

/// 音声 Group の境界の基準
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocmafAudioGroupAnchor {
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
struct LocmafAudioGrouping {
    /// 直近に開始した音声 Group の境界の基準
    anchor: Option<LocmafAudioGroupAnchor>,
}

impl LocmafAudioGrouping {
    /// 音声 Group をまだ開始していない状態を作る
    fn new() -> Self {
        Self { anchor: None }
    }

    /// この音声 Object で新しい Group を始めるかを返す
    ///
    /// 始める場合は境界の基準を更新する。境界を跨いだ呼び出しは、その Object を
    /// full LOCMAF chunk として送る (draft-einarsson-moq-locmaf-02 §3 / §7.1)。
    fn starts_group(&mut self, boundary: LocmafAudioGroupBoundary) -> bool {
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
    fn within_window(&self, boundary: &LocmafAudioGroupBoundary) -> bool {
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
async fn deliver_audio_chunk(
    context: AudioDeliverContext<'_>,
    encoded: &[u8],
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
        let cmaf = cmaf
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
        let track = cmaf
            .audio
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF audio track is not configured".to_string()))?;
        let duration = track.duration;
        let (payload, _) = match &mut track.writer {
            DeferredTrackWriter::Cmaf(writer) => {
                writer.write(encoded, duration, true, timestamp)?
            }
            DeferredTrackWriter::Locmaf(_) => {
                return Err(Error::Other(
                    "CMAF packaging is not initialized for the audio track".to_string(),
                ));
            }
        };
        (Cow::Owned(payload), LocProperties::new())
    } else {
        let audio_config = if *audio_config_sent {
            None
        } else {
            audio_config.as_deref()
        };
        (
            Cow::Borrowed(encoded),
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
    // 受信 SUBSCRIBE の購読 (音声) にも同じ Object を送る
    // (draft-ietf-moq-transport-23 §3.1 の MUST)。フィルタと PAUSED は
    // Session が subscription ごとに評価する。Audio Config は購読ごとの
    // 最初の Object に付与する (`audio_config_sent` を購読ごとに持つ)。
    // datagram モードの購読は Object ごとに writer を作り、subgroup
    // モードの購読は 1 object = 1 stream で PUBLISH 側と同じ形で送る。
    // 送信統計 (`record_audio_object_sent`) は PUBLISH 購読の Pass を基準に
    // するためここでは行わない
    let is_cmaf = config.packaging == Packaging::Cmaf;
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
    let peer_audio_config = if is_cmaf || *audio_config_sent {
        None
    } else {
        audio_config.as_deref()
    };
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

struct AudioTimingContext<'a> {
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    audio_timeline: &'a mut AudioCaptureTimeline,
}

/// チャンクのタイムスタンプと追いつき判定を行う
///
/// `reencode_timeline` は再エンコードのときだけ渡す。渡したときはその時刻を使い、
/// 渡さないとき (live capture) は `audio_timeline` の時刻を使う。どちらも、
/// 時刻を返すと同時に次のチャンクの時刻へ進める。
fn prepare_audio_chunk_timing(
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

async fn process_audio_chunks(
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
                data: encoded,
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
            &encoded,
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
struct LocmafAudioContext<'a> {
    namespace: &'a mut TrackNamespace,
    audio_publish_target: &'a mut Option<PublishTarget>,
    audio_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    handle: &'a mut StreamHandle,
    client: &'a mut MoqtClient,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    audio_group_id: &'a mut u64,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    media_cache: &'a mut MediaCache,
    session_ended: &'a mut bool,
}

/// LOCMAF の音声 Group を開始する
///
/// Group の全 Object を単一の subgroup に載せる (draft-einarsson-moq-locmaf-02 §3) ため、
/// Group の先頭で writer を開き直し、前の Group の writer を閉じる。`--input-cmaf-audio` は
/// CMAF segment の先頭で、ライブ入力は映像のキーフレーム境界 (映像を配信しないときは
/// `--gop-duration` の時間窓) でこの関数を呼ぶ。LOCMAF の Object は Properties を載せない
/// ため、`SubgroupWriter` には `has_properties: false` を渡す。音声の datagram 経路は使わない。
async fn begin_locmaf_audio_group(context: &mut LocmafAudioContext<'_>) -> Result<()> {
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
async fn send_locmaf_audio_object(
    context: &mut LocmafAudioContext<'_>,
    payload: &[u8],
) -> Result<AudioObjectSent> {
    let properties = LocProperties::new();
    // 送信の遅れを測るため、送信 API を呼ぶ直前の壁時計を控える
    let queued_wall_clock_ms = wall_clock_now_us()? / 1_000;
    let writer = context
        .current_audio_writer
        .as_mut()
        .expect("LOCMAF audio subgroup writer is open");
    let location = writer.next_object_location();
    let outcome = writer.write_object(payload, &properties).await?;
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
            payload,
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
        if let Err(e) = writer.write_object(payload, &properties).await {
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
async fn send_locmaf_audio_input(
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
    send_locmaf_audio_object(context, &payload).await.map(Some)
}

async fn run_audio_input_body(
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

async fn handle_audio_input(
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

struct NextEventContext<'a> {
    task_monitor: &'a mut tokio_metrics::TaskMonitor,
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    handle: &'a mut StreamHandle,
    catalog: &'a mut CatalogState,
    started_video_group_id: &'a mut Option<u64>,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    next_peer_alias: &'a mut u64,
    gop_tracker: &'a mut GopTracker,
    session_ended: &'a mut bool,
    media_cache: &'a mut MediaCache,
    migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    request_migration_tx: &'a mut tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    migrating_tracks: &'a mut Vec<PublishTrack>,
    video_publish_target: &'a mut Option<PublishTarget>,
    audio_publish_target: &'a mut Option<PublishTarget>,
    catalog_publish_target: &'a mut Option<PublishTarget>,
    migration_limiter: &'a mut MigrationLimiter,
    catalog_request_id: &'a mut u64,
    audio_request_id: &'a mut Option<u64>,
    video_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    audio_config_sent: &'a mut bool,
}

/// session のイベント 1 件を処理する
/// control stream の GOAWAY を処理する
/// 同じ session で request を再発行する GOAWAY を処理する
/// GOAWAY の request から再発行対象の track を解決する
fn resolve_goaway_republish_kind(
    context: &NextEventContext<'_>,
    request_id: u64,
) -> Option<PublishTrack> {
    let kind = publish_track_for_main_goaway(
        request_id,
        *context.video_request_id,
        *context.audio_request_id,
        *context.catalog_request_id,
        context
            .video_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .audio_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .catalog_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
    );
    if track_migrated(
        kind,
        context.video_publish_target.is_some(),
        context.audio_publish_target.is_some(),
        context.catalog_publish_target.is_some(),
    ) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that was migrated to another session: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    // 移行の確立中は旧 session で当該 PUBLISH を
    // 再発行しない (同じ track を 2 か所で PUBLISH しない)
    if context.migrating_tracks.contains(&kind) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that is being migrated to another session: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    Some(kind)
}

/// 同じ session で再発行した request の後処理を行う
async fn apply_republished_request(
    context: &mut NextEventContext<'_>,
    request_id: u64,
    kind: PublishTrack,
) {
    match republish_request_on_current_session(
        context.client,
        context.config,
        context.namespace,
        request_id,
        kind,
        context.video_request_id,
        context.audio_request_id,
        context.catalog_request_id,
        context.current_video_writer,
        context.current_audio_writer,
        context.locmaf_audio_group_state,
        context.gop_tracker,
    )
    .await
    {
        Ok(PublishTrack::Catalog) => {
            // カタログは購読を新しく張り直すため、Object を
            // 次の Group で送り直す
            // (draft-ietf-moq-msf-02 §5 (Catalog) /
            // §6.1 (Group numbering))
            // カタログ未確定 (cmaf の確定前) は送出を飛ばし、PUBLISH の張り直しだけを行う
            if context.catalog.publication.can_republish() {
                let sink = catalog_sink(
                    context.client,
                    context.catalog_publish_target.as_ref(),
                    context.handle,
                    context.data_plane,
                    *context.catalog_request_id,
                );
                let result = republish_catalog_at_next_group(
                    context.client,
                    sink,
                    context.handle,
                    context.data_plane,
                    *context.catalog_request_id,
                    context.catalog,
                    context.peer_subscriptions,
                )
                .await;
                if let Some(e) = result.publish_error {
                    tracing::warn!(
                        "Failed to republish the catalog after re-issuing its PUBLISH: {e}"
                    );
                }
            }
        }
        Ok(PublishTrack::Audio) => {
            // 新しい購読の最初の音声 Object に Audio Config を
            // 載せ直す
            *context.audio_config_sent = false;
        }
        Ok(PublishTrack::Video) => {}
        Ok(PublishTrack::Unknown) => {}
        Err(e) => {
            tracing::warn!("Failed to re-issue the request after a request-scoped GOAWAY: {e}");
        }
    }
}

async fn republish_request_on_goaway(
    context: &mut NextEventContext<'_>,
    request_id: u64,
) -> Result<bool> {
    // draft-ietf-moq-transport-23 §9.2 (GOAWAY): 空の
    // New Session URI は「現在の session で当該 request を
    // 再発行する」ことを意味する。session は維持する
    //
    // session 全体の移行が進行中なら、当該 request は移行先の
    // session で張り直される。drain 中の session に新しい
    // request を作らないよう、ここでは再発行しない
    // (§9.2: control stream の GOAWAY を受けた側は新しい
    // request を開始しないことが SHOULD)
    if context.migration_rx.is_some() {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY while a session migration is in progress: request_id={request_id}"
        );
        return Ok(false);
    }
    // request 単位移行で side session へ PUBLISH を移した
    // track は、main ループが持つ request id が side
    // session のものになっている。旧 session の GOAWAY
    // は移行前の request id で届くため、移行済みの
    // track は `PublishTarget` が保持する旧 id で照合する
    let Some(kind) = resolve_goaway_republish_kind(context, request_id) else {
        return Ok(false);
    };
    apply_republished_request(context, request_id, kind).await;
    Ok(false)
}

/// request 単位移行の side session へ PUBLISH を移す GOAWAY を処理する
/// GOAWAY の request から移行対象の track を解決する
fn resolve_goaway_migration_kind(
    context: &NextEventContext<'_>,
    request_id: u64,
) -> Option<PublishTrack> {
    let kind = publish_track_for_main_goaway(
        request_id,
        *context.video_request_id,
        *context.audio_request_id,
        *context.catalog_request_id,
        context
            .video_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .audio_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
        context
            .catalog_publish_target
            .as_ref()
            .map(|target| target.old_request_id),
    );
    if kind == PublishTrack::Unknown {
        tracing::warn!(
            "Ignoring a request-scoped GOAWAY with a new session URI for a request that is not a publisher request: request_id={request_id}"
        );
        return None;
    }
    if track_migrated(
        kind,
        context.video_publish_target.is_some(),
        context.audio_publish_target.is_some(),
        context.catalog_publish_target.is_some(),
    ) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that was already migrated to another session: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    if context.migrating_tracks.contains(&kind) {
        // 移行の確立中に 2 回目の GOAWAY が来ても二重に
        // 開始しない
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a track that is already being migrated: request_id={request_id}, kind={kind:?}"
        );
        return None;
    }
    Some(kind)
}

/// request 単位移行を side session へ委ねる
async fn dispatch_track_migration(
    context: &mut NextEventContext<'_>,
    kind: PublishTrack,
    request_id: u64,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    // 移行先 URI の msf fragment の connection が
    // 現在の接続経路と矛盾する場合は移行しない
    // (draft-ietf-moq-msf-02 §11.1.1)
    if let Err(e) = tokio_moq::resolve_transport(Some(context.config.transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        return Ok(false);
    }
    // 期限は GOAWAY の Timeout (0 はローカル既定値)。
    // 接続は期限まで再試行されるが、PUBLISH の再発行は
    // 1 回だけ試す
    let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
    let command = SideSessionCommand::Publish {
        kind,
        old_request_id: request_id,
        deadline,
    };
    // 同じ移行先 URL の side session が既にあれば、その
    // session で PUBLISH を再発行する。1 本の side session
    // を同じ URL を指す複数の track で共有する
    let key = side_session_key(&target.url);
    let existing = context
        .request_migration_sessions
        .get(&key)
        .map(|slot| slot.commands.clone());
    if let Some(commands) = existing {
        // 受信側のタスクが既に終了している場合は送信に
        // 失敗する。Ended の到着を待たずに終了経路へ進む
        if commands.send(command).await.is_err() {
            tracing::warn!(
                "Failed to send a PUBLISH migration command to the existing side session: url={}, kind={kind:?}",
                side_session_url_display(&target.url)
            );
            context.request_migration_sessions.remove(&key);
            return Ok(true);
        }
        tracing::info!(
            "Requested the {kind:?} PUBLISH migration on the existing side session: url={}, request_id={request_id}",
            side_session_url_display(&target.url)
        );
    } else {
        tracing::info!(
            "Starting a background request migration to {}: kind={kind:?}, request_id={request_id}, timeout={timeout}ms, local_default={}",
            side_session_url_display(&target.url),
            deadline.uses_local_default(),
        );
        let (task, commands) = spawn_request_migration(
            context.task_monitor,
            RequestMigrationRequest {
                url: target.url,
                config: context.config.clone(),
                namespace: context.namespace.clone(),
            },
            command,
            context.request_migration_tx.clone(),
        );
        context.request_migration_tasks.push(task);
        context
            .request_migration_sessions
            .insert(key, SideSessionSlot { commands });
    }
    context.migrating_tracks.push(kind);
    // 新 session の PUBLISH が成立するまで旧 session の
    // 配信を止めない (§7.7.1)
    Ok(false)
}

async fn migrate_request_on_goaway(
    context: &mut NextEventContext<'_>,
    request_id: u64,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    // draft-ietf-moq-transport-23 §9.2 (GOAWAY): request
    // stream の GOAWAY の New Session URI が別の URL を
    // 指す場合、当該 request だけをその session で再発行
    // する。この example の main ループは 1 つの
    // `MoqtClient` しか所有できないため、専用タスクが
    // side session を確立して PUBLISH を張り、main ループ
    // がその session へ Object を送る (§9.2)。同じ移行先
    // URL を指す複数の PUBLISH は 1 本の side session を
    // 共有する
    if context.migration_rx.is_some() {
        // session 全体の移行が進行中なら、その移行先で
        // 全 track を張り直す。drain 中の session で
        // side session を作らない
        tracing::info!(
            "Ignoring a request-scoped GOAWAY with a new session URI while a session migration is in progress: request_id={request_id}"
        );
        return Ok(false);
    }
    let Some(kind) = resolve_goaway_migration_kind(context, request_id) else {
        return Ok(false);
    };
    dispatch_track_migration(context, kind, request_id, target, timeout).await
}

/// session 全体の移行を開始する GOAWAY を処理する
async fn migrate_session_on_goaway(
    context: &mut NextEventContext<'_>,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    if context.migration_rx.is_some() {
        // 移行の最中に 2 回目の GOAWAY が来ても二重移行しない
        tracing::info!("Ignoring a GOAWAY while a session migration is in progress");
        return Ok(false);
    }
    // 移行の連鎖を制限する。拒否したら既存の終了経路へ進む
    if !context.migration_limiter.check_and_record(Instant::now()) {
        tracing::warn!("Refusing to migrate: too many session migrations in the configured window");
        return Ok(true);
    }
    // 移行先 URI の msf fragment の connection が現在の接続経路と
    // 矛盾しないかを確認する (draft-ietf-moq-msf-02 §11.1.1)。
    // 矛盾する場合は移行せず、従来どおり終了する
    if let Err(e) = tokio_moq::resolve_transport(Some(context.config.transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        return Ok(true);
    }
    // draft-ietf-moq-transport-23 §6.6.1 (Graceful Session
    // Migration) / §9.2 (GOAWAY) / §7.7.1 (Graceful Publisher
    // Relay Switchover): 新しい session の確立と PUBLISH の
    // 再発行はバックグラウンドのタスクで行い、その間も旧 session
    // で Object を送り続ける。結果は oneshot で受け取る。
    // 期限は GOAWAY の Timeout (0 はローカル既定値)。
    // draft 由来の規則であり将来の draft 改版で変わる可能性がある
    let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
    tracing::info!(
        "Starting a background session migration to {} (timeout={timeout}ms)",
        target.url.authority
    );
    let (task, receiver) = spawn_migration_task(
        context.config.clone(),
        context.namespace.clone(),
        target.url,
        deadline,
        context.task_monitor.clone(),
    );
    *context.migration_task = Some(task);
    *context.migration_rx = Some(receiver);
    // 新 session の PUBLISH が成立するまで旧 session の配信を
    // 止めない (§7.7.1)
    Ok(false)
}

async fn handle_goaway_event(
    context: &mut NextEventContext<'_>,
    new_session_uri: Vec<u8>,
    timeout: u64,
    on_request_stream: Option<u64>,
) -> Result<bool> {
    tracing::info!("Received GOAWAY (timeout={timeout}, on_request_stream={on_request_stream:?})");
    match tokio_moq::migration_target(&new_session_uri, on_request_stream, &context.config.url) {
        // request stream 単位の GOAWAY で URI が不正な場合は session を
        // 維持し、当該 request の終端は peer の reset に任せる
        Ok(None) => Ok(false),
        Ok(Some(target)) => {
            match goaway_action(
                target.scope,
                same_session_url(&target.url, &context.config.url),
            ) {
                GoawayAction::RepublishRequest(request_id) => {
                    republish_request_on_goaway(context, request_id).await
                }
                GoawayAction::MigrateRequest(request_id) => {
                    migrate_request_on_goaway(context, request_id, target, timeout).await
                }
                GoawayAction::MigrateSession => {
                    migrate_session_on_goaway(context, target, timeout).await
                }
            }
        }
        Err(e) => {
            tracing::warn!(
                "GOAWAY carried an unusable New Session URI; terminating without migration: {e}"
            );
            Ok(true)
        }
    }
}

/// peer からの REQUEST を処理する
async fn handle_publisher_request_event(
    context: &mut NextEventContext<'_>,
    request: IncomingRequest,
) -> Result<bool> {
    let accepted = serve_peer_request(
        context.client,
        request,
        context.config,
        context.catalog,
        context.gop_tracker,
        *context.started_video_group_id,
        context.media_cache,
        context.next_peer_alias,
    )
    .await?;
    if let Some(accepted) = accepted {
        context.peer_subscriptions.push(PeerSubscription {
            request_id: accepted.request_id,
            track: accepted.track,
            alias: accepted.alias,
            writer: None,
            audio_config_sent: false,
            ended: false,
        });
        // カタログの購読は、受理した時点で現在のカタログ Object を
        // 新しい Group で送り直す (draft-ietf-moq-msf-02 §5: 独立した
        // カタログは新しい Group の先頭に置く MUST)。次の定周期の
        // republish を待つと購読直後の相手にカタログが届かない
        if accepted.track == PublishedTrack::Catalog && context.catalog.publication.can_republish()
        {
            let result = republish_catalog_at_next_group(
                context.client,
                catalog_sink(
                    context.client,
                    context.catalog_publish_target.as_ref(),
                    context.handle,
                    context.data_plane,
                    *context.catalog_request_id,
                ),
                context.handle,
                context.data_plane,
                *context.catalog_request_id,
                context.catalog,
                context.peer_subscriptions,
            )
            .await;
            if let Some(e) = result.publish_error {
                tracing::warn!(
                    "Failed to send the catalog to a newly accepted peer subscription: {e}"
                );
            }
        }
    }
    Ok(false)
}

/// peer からの REQUEST_UPDATE を処理する
async fn handle_publisher_update_event(
    context: &mut NextEventContext<'_>,
    update: tokio_moq::moqt_client::IncomingRequestUpdate,
) -> Result<bool> {
    // draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE):
    // 受信側は必ず 1 通の REQUEST_OK / REQUEST_ERROR で応答する MUST。
    // PAUSED / LOCATION_FILTER / Range Filters の検証と購読状態への
    // 反映は session 層が受信時に済ませているため、ここでは受理する。
    tracing::info!("Received REQUEST_UPDATE: request_id={}", update.request_id);
    // NEW_GROUP_REQUEST (§9.19.19) は新しい Group の開始
    // (ランダムアクセス点) を要求する。映像の購読に限るのは、他の
    // トラックの要求で映像のキーフレームを強制しないためである
    // (`parameters` は購読の累積パラメータであり、複数の更新が合体すると
    // 以前の要求が再び現れ得る。値 0 は常に受け付けのため、その場合も
    // 要求として扱う)
    // 対象の購読が映像トラックかどうかは Track 名で解決する。購読は
    // 自側の PUBLISH と peer の SUBSCRIBE の両方で確立し得るため、
    // Request ID の空間では判定できない
    let is_video_subscription = context
        .client
        .subscription_track_name(update.request_id)
        .is_some_and(|track_name| track_name.as_slice() == context.config.track_name.as_bytes());
    let new_group_request = accepted_new_group_request(
        is_video_subscription && !video_passthrough(context.config),
        &update.parameters,
        *context.started_video_group_id,
    );
    match context.client.send_request_ok(update.request_id).await {
        Ok(()) => {
            // 購読が成立している要求だけを受け付ける
            if let Some(next_group_id) = new_group_request {
                context.gop_tracker.request_new_group();
                tracing::info!("Received NEW_GROUP_REQUEST: next_group_id={next_group_id}");
            }
        }
        Err(e) => {
            tracing::warn!(
                "Failed to send REQUEST_OK for request {}: {e}",
                update.request_id
            );
        }
    }
    Ok(false)
}

/// PUBLISH_DONE / RESET_STREAM / FILL_FETCH のセッションイベントを処理する
async fn handle_publisher_session_event(
    context: &mut NextEventContext<'_>,
    event: SessionEvent,
) -> Result<bool> {
    match event {
        SessionEvent::PublishDoneReceived { request_id, .. } => {
            tracing::info!("Peer sent PUBLISH_DONE for request {request_id}");
            Ok(false)
        }
        SessionEvent::ResetDataStream {
            stream_id,
            error_code,
            reliable_size,
            tracking,
        } => {
            // I/O 層 (この example) が当該 uni data stream を RESET_STREAM で閉じ、
            // その後に Session へ終端を通知する。通知が保留 PUBLISH_DONE の
            // flush 条件 (全 outgoing stream の終端) を満たす
            // (draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability))。
            reset_open_subgroup_stream(
                context.current_video_writer,
                context.current_audio_writer,
                stream_id,
                error_code,
                reliable_size,
                tracking,
            )
            .await
        }
        SessionEvent::OpenFillFetchStream {
            request_id,
            subscription_request_id,
            start,
            end,
        } => {
            serve_fill_fetch_stream(
                context.client,
                context.config,
                context.catalog,
                context.media_cache,
                request_id,
                subscription_request_id,
                start,
                end,
            )
            .await?;
            Ok(false)
        }
        _ => Ok(false),
    }
}

async fn handle_notable_event(
    state: &mut PublisherPipelineState<'_>,
    notable: std::result::Result<Option<ClientEvent>, TransportError>,
) -> Result<LoopFlow> {
    let mut context = NextEventContext {
        task_monitor: &mut *state.task_monitor,
        config: &mut *state.config,
        namespace: &mut *state.namespace,
        handle: &mut *state.handle,
        catalog: &mut *state.catalog,
        started_video_group_id: &mut *state.started_video_group_id,
        current_video_writer: &mut *state.current_video_writer,
        current_audio_writer: &mut *state.current_audio_writer,
        locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
        peer_subscriptions: &mut *state.peer_subscriptions,
        next_peer_alias: &mut *state.next_peer_alias,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        media_cache: &mut *state.media_cache,
        migration_task: &mut *state.migration_task,
        request_migration_tx: &mut *state.request_migration_tx,
        request_migration_tasks: &mut *state.request_migration_tasks,
        request_migration_sessions: &mut *state.request_migration_sessions,
        migrating_tracks: &mut *state.migrating_tracks,
        video_publish_target: &mut *state.video_publish_target,
        audio_publish_target: &mut *state.audio_publish_target,
        catalog_publish_target: &mut *state.catalog_publish_target,
        migration_limiter: &mut *state.migration_limiter,
        catalog_request_id: &mut *state.catalog_request_id,
        audio_request_id: &mut *state.audio_request_id,
        video_request_id: &mut *state.video_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
        migration_rx: &mut *state.migration_rx,
        audio_config_sent: &mut *state.audio_config_sent,
    };
    let context = &mut context;
    // 分岐本体を async ブロックに閉じ込め、`?` が `run` を抜けないようにする。
    // `context.client.next_event()` の結果とピア要求への応答 (`serve_peer_request`) は
    // どちらも transport I/O を行い、セッション終了後は
    // `TransportError::ConnectionClosed` を返す。
    // `break 'main` はブロックの外に出す (ブロックの中では外側のループを
    // 抜けられない) ため、ブロックは「ループを抜けるか」を返す。
    let outcome: Result<bool> = async {
        match notable? {
            Some(ClientEvent::Session(SessionEvent::GoawayReceived {
                new_session_uri,
                timeout,
                on_request_stream,
            })) => handle_goaway_event(context, new_session_uri, timeout, on_request_stream).await,
            Some(ClientEvent::Session(SessionEvent::CloseSession(err))) => {
                tracing::warn!("Session closed: {:#x} {}", err.code, err.reason);
                Ok(true)
            }
            Some(ClientEvent::Session(SessionEvent::PeerClosed(err))) => {
                // peer 起点の終了。peer の transport は既に閉じているため
                // 終了コードを送り返さず、終了理由を記録して後始末へ進む
                tracing::warn!("Session closed by peer: {:#x} {}", err.code, err.reason);
                Ok(true)
            }
            Some(ClientEvent::Request(request)) => {
                handle_publisher_request_event(context, request).await
            }
            Some(ClientEvent::Session(event)) => {
                handle_publisher_session_event(context, event).await
            }
            Some(ClientEvent::RequestUpdate(update)) => {
                handle_publisher_update_event(context, update).await
            }
            _ => Ok(false),
        }
    }
    .await;
    match outcome {
        // セッションが終了した (peer 起点の終了通知 / 自側で検出した違反の双方)。
        // 終了時の後始末へ進む
        Ok(true) => {
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        Ok(false) => {}
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        Err(e) if is_peer_stream_reset(&e) => {
            // peer が bidi request stream を cancel した (§6.4.2.3)。該当 request
            // だけが終端するため、パイプラインは継続する
            tracing::info!("Request stream was reset by peer; continuing");
        }
        Err(e) => {
            // MOQT メッセージの encode / decode 失敗は終了コード付きで閉じる
            close_on_message_error(context.client, &e).await;
            return Err(e);
        }
    }
    Ok(LoopFlow::Continue)
}

struct MigrationResultContext<'a> {
    task_monitor: &'a mut tokio_metrics::TaskMonitor,
    config: &'a mut Config,
    handle: &'a mut StreamHandle,
    catalog: &'a mut CatalogState,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    gop_tracker: &'a mut GopTracker,
    session_ended: &'a mut bool,
    migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    request_migration_rx: &'a mut tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    migrating_tracks: &'a mut Vec<PublishTrack>,
    video_publish_target: &'a mut Option<PublishTarget>,
    audio_publish_target: &'a mut Option<PublishTarget>,
    catalog_publish_target: &'a mut Option<PublishTarget>,
    old_session_closers: &'a mut Vec<tokio::task::JoinHandle<()>>,
    wt_session_state_rx: &'a mut Option<tokio::sync::watch::Receiver<WtSessionState>>,
    catalog_request_id: &'a mut u64,
    audio_request_id: &'a mut Option<u64>,
    video_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    audio_config_sent: &'a mut bool,
}

/// バックグラウンドの session 移行の結果を処理する
async fn handle_migration_outcome(
    state: &mut PublisherPipelineState<'_>,
    migration_outcome: Option<MigrationTaskResult>,
) -> Result<LoopFlow> {
    let mut context = MigrationResultContext {
        task_monitor: &mut *state.task_monitor,
        config: &mut *state.config,
        handle: &mut *state.handle,
        catalog: &mut *state.catalog,
        current_video_writer: &mut *state.current_video_writer,
        current_audio_writer: &mut *state.current_audio_writer,
        locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
        peer_subscriptions: &mut *state.peer_subscriptions,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        migration_task: &mut *state.migration_task,
        request_migration_rx: &mut *state.request_migration_rx,
        request_migration_tasks: &mut *state.request_migration_tasks,
        request_migration_sessions: &mut *state.request_migration_sessions,
        migrating_tracks: &mut *state.migrating_tracks,
        video_publish_target: &mut *state.video_publish_target,
        audio_publish_target: &mut *state.audio_publish_target,
        catalog_publish_target: &mut *state.catalog_publish_target,
        old_session_closers: &mut *state.old_session_closers,
        wt_session_state_rx: &mut *state.wt_session_state_rx,
        catalog_request_id: &mut *state.catalog_request_id,
        audio_request_id: &mut *state.audio_request_id,
        video_request_id: &mut *state.video_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
        migration_rx: &mut *state.migration_rx,
        audio_config_sent: &mut *state.audio_config_sent,
    };
    match migration_outcome {
        Some(Ok(migrated)) => {
            // 移行完了: 旧 session から新 session へ参照先をここでまとめて差し替える。
            // draft-ietf-moq-transport-23 §7.7.1 (Graceful Publisher Relay Switchover):
            // 新 session で PUBLISH が成立するまで旧 session の配信を止めない。
            // ここに来た時点で PUBLISH は成立している
            let migrated_tracks = finish_old_session_before_migration(&mut context).await;
            let old_session =
                replace_with_migrated_session(&mut context, migrated, migrated_tracks);
            finish_old_session_after_replacement(&mut context, old_session).await;
            republish_catalog_on_migrated_session(&mut context).await;
            // 結果を受け取ったタスクは完了している。JoinHandle を手放してよい
            *context.migration_task = None;
            *context.migration_rx = None;
        }
        Some(Err(reason)) => {
            tracing::warn!("Session migration failed: {reason}");
            *context.migration_task = None;
            // 移行を諦め、既存の終了経路 (後始末) へ進む
            *context.session_ended = true;
            return Ok(LoopFlow::Break);
        }
        None => {}
    }
    Ok(LoopFlow::Continue)
}

/// 移行時に既に request 単位移行で旧 session の PUBLISH を終端した track
struct MigratedTracks {
    /// 映像 track の PUBLISH を先に終端したか
    video: bool,
    /// 音声 track の PUBLISH を先に終端したか
    audio: bool,
    /// catalog track の PUBLISH を先に終端したか
    catalog: bool,
}

/// 移行前の旧 session の送信を終端し、request 単位移行の残骸を片付ける
///
/// 移行先の session では PUBLISH が成立しているため、旧 session の映像 writer と request
/// 単位移行の side session を止める。旧 session の PUBLISH を既に終端した track の判定結果を
/// 返す (旧 session の終了処理で PUBLISH_DONE を二重に送らないために使う)。
async fn finish_old_session_before_migration(
    context: &mut MigrationResultContext<'_>,
) -> MigratedTracks {
    // 旧 session の映像 writer を終端する (§11.3.2)。終端しないと open 中の outgoing stream
    // が残り、旧 session の PUBLISH_DONE が拒否される (§9.9)。filter start は差し替え前の
    // client から取る (request 単位移行で side session へ移した track は、main ループから
    // 購読状態を観測できないため `None` になる)
    if let Some(writer) = context.current_video_writer.take() {
        let start_location = context.video_request_id.and_then(|request_id| {
            publish_start_location(
                context.client,
                context.video_publish_target.as_ref(),
                request_id,
            )
        });
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing video subgroup stream during migration: {e}"
            );
        }
    }
    // 音声も同じく open 中の subgroup stream を終端する。LOCMAF の音声は group の全
    // Object を単一の Subgroup に載せるため、移行先の session では次の group の先頭から
    // 開き直す
    if let Some(writer) = context.current_audio_writer.take() {
        let start_location = context.audio_request_id.and_then(|request_id| {
            publish_start_location(
                context.client,
                context.audio_publish_target.as_ref(),
                request_id,
            )
        });
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing audio subgroup stream during migration: {e}"
            );
        }
        if let Some(state) = context.locmaf_audio_group_state.as_mut() {
            state.reset();
        }
    }
    // request 単位移行の side session が残っていれば止める。session 全体の移行はすべての
    // track を新しい session で張り直すため、同じ track が 2 つの session から送られない
    // ようにする
    for task in context.request_migration_tasks.drain(..) {
        task.abort();
        let _ = task.await;
        tracing::debug!("Aborted the request migration task after a full session migration");
    }
    // 打ち切ったタスクが送信済みのイベントを捨てる。移行先の session の request id を古い
    // side session のものへ差し替えないためである
    while context.request_migration_rx.try_recv().is_ok() {}
    // URL ごとの side session の slot も破棄する。全 track を新しい session で張り直すため、
    // side session はもう使わない
    context.request_migration_sessions.clear();
    // request 単位移行で旧 session の PUBLISH を既に終端した track は、旧 session の終了処理
    // でも PUBLISH_DONE を送らない。main ループが持つ request id は side session のものに
    // なっており、旧 session の別の request を終端しうるためである
    let migrated_tracks = MigratedTracks {
        video: context.video_publish_target.is_some(),
        audio: context.audio_publish_target.is_some(),
        catalog: context.catalog_publish_target.is_some(),
    };
    // request 単位移行の送出先を戻す。以降は新しい session の handle / data plane を使う
    *context.video_publish_target = None;
    *context.audio_publish_target = None;
    *context.catalog_publish_target = None;
    context.migrating_tracks.clear();
    migrated_tracks
}

/// 移行前の旧 session の後始末に使う値
struct OldSession {
    /// 旧 session の client
    client: MoqtClient,
    /// 旧 session の映像 PUBLISH の request id
    video_request_id: Option<u64>,
    /// 旧 session の音声 PUBLISH の request id
    audio_request_id: Option<u64>,
    /// 旧 session の catalog PUBLISH の request id
    catalog_request_id: u64,
    /// request 単位移行で旧 session の PUBLISH を既に終端した track
    migrated_tracks: MigratedTracks,
}

/// 移行先の session を現在の session として差し替える
///
/// 旧 session の client と request id は後始末のために返す。`config.url` を新しい URL へ
/// 更新する前に cat の変更を比較し、認可トークンが変わった場合はカタログを組み直す。
fn replace_with_migrated_session(
    context: &mut MigrationResultContext<'_>,
    migrated: MigratedSession,
    migrated_tracks: MigratedTracks,
) -> OldSession {
    let MigratedSession { url, session } = migrated;
    let PublisherSession {
        client: new_client,
        data_plane: new_data_plane,
        video_request_id: new_video_request_id,
        audio_request_id: new_audio_request_id,
        catalog_request_id: new_catalog_request_id,
    } = session;
    // 旧 session の終了 (PUBLISH_DONE と NO_ERROR の close) は main ループを止めないよう
    // 別タスクに任せる。GOAWAY の Timeout 分は待たない
    let old_client = std::mem::replace(context.client, new_client);
    let old_video_request_id = std::mem::replace(context.video_request_id, new_video_request_id);
    let old_audio_request_id = std::mem::replace(context.audio_request_id, new_audio_request_id);
    let old_catalog_request_id =
        std::mem::replace(context.catalog_request_id, new_catalog_request_id);
    // 移行先の cat が変わると catalog の track の authInfo を載せ替える必要がある
    // (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))。`config.url` を新しい URL に
    // 更新する前に比較する
    // カタログ未確定 (cmaf の確定前) は作り直さない。確定時の手順が、その時点の
    // `cat_tokens` で組み立てる
    if context.catalog.publication.can_republish()
        && cat_tokens_changed(&context.config.url.cat_tokens, &url.cat_tokens)
    {
        match context.catalog.context.json(&url.cat_tokens) {
            Ok(rebuilt) => {
                if let Some(published) = context.catalog.publication.published.as_mut() {
                    published.json = rebuilt;
                }
                tracing::info!(
                    "Rebuilt the MSF catalog for the migrated session's C4M authorization tokens"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to rebuild the MSF catalog for the migrated session's C4M authorization tokens: {e}"
                );
            }
        }
    }
    // 以降の送信は新しい session の handle / data plane を使う
    *context.data_plane = new_data_plane;
    *context.handle = context.client.handle();
    context.config.url = url;
    *context.wt_session_state_rx = context.client.wt_session_state();
    // 新しい session の最初の音声 Object に Audio Config を載せ直す
    // (Audio Config は最初にフィルタを通過した Object にだけ載せるため)
    *context.audio_config_sent = false;
    // 新しい session では旧 Group を継続できないため、次のキーフレームで新しい Group を
    // 開始する。エンコーダ経路は次のフレームでキーフレームを要求し、切替の空白を短くする
    context.gop_tracker.request_new_group();
    OldSession {
        client: old_client,
        video_request_id: old_video_request_id,
        audio_request_id: old_audio_request_id,
        catalog_request_id: old_catalog_request_id,
        migrated_tracks,
    }
}

/// 旧 session の受信 SUBSCRIBE の writer を閉じ、旧 session の終了を別タスクへ任せる
async fn finish_old_session_after_replacement(
    context: &mut MigrationResultContext<'_>,
    old_session: OldSession,
) {
    // 旧 session の受信 SUBSCRIBE 購読の writer を閉じる (open 中の outgoing stream が
    // 残っていると旧 session の PUBLISH_DONE が拒否される。§9.9)。Session は入れ替わるため
    // 受信 SUBSCRIBE の購読も旧 session で終端される
    for peer in context.peer_subscriptions.iter_mut() {
        peer.ended = true;
        if let Some(writer) = peer.writer.take()
            && let Err(e) = writer
                .finish(
                    old_session
                        .client
                        .subscription_filter_start(peer.request_id),
                )
                .await
        {
            tracing::debug!(
                "Failed to finish a peer subscription stream during migration: request_id={}, {e}",
                peer.request_id
            );
        }
    }
    let peer_request_ids: Vec<u64> = context
        .peer_subscriptions
        .iter()
        .map(|peer| peer.request_id)
        .collect();
    // 旧 session の終了は main ループを止めないよう別タスクに任せる。
    // JoinHandle は run の終了時に打ち切るため保持する
    let closer = spawn_old_session_close(
        context.task_monitor,
        old_session.client,
        if old_session.migrated_tracks.video {
            None
        } else {
            old_session.video_request_id
        },
        if old_session.migrated_tracks.audio {
            None
        } else {
            old_session.audio_request_id
        },
        if old_session.migrated_tracks.catalog {
            None
        } else {
            Some(old_session.catalog_request_id)
        },
        peer_request_ids,
    );
    context.old_session_closers.push(closer);
    // 受信 SUBSCRIBE の購読は旧 session の PUBLISH_DONE で終端したため、新 session では送出
    // しない (移行後に再確立しない。購読者が必要なら再度 SUBSCRIBE する)
    context.peer_subscriptions.clear();
    tracing::info!(
        "Migrated the publisher session to {}",
        context.config.url.authority
    );
}

/// 新しい session でカタログを次の Group で送り直す
///
/// draft-ietf-moq-msf-02 §5 (Catalog) / §6.1 (Group numbering)
async fn republish_catalog_on_migrated_session(context: &mut MigrationResultContext<'_>) {
    // カタログ未確定 (cmaf の確定前) はセッション移行後も未確定のまま続け、確定した時点で
    // カタログを送る
    if !context.catalog.publication.can_republish() {
        return;
    }
    let result = republish_catalog_at_next_group(
        context.client,
        catalog_sink(
            context.client,
            context.catalog_publish_target.as_ref(),
            context.handle,
            context.data_plane,
            *context.catalog_request_id,
        ),
        context.handle,
        context.data_plane,
        *context.catalog_request_id,
        context.catalog,
        context.peer_subscriptions,
    )
    .await;
    if let Some(e) = result.publish_error {
        tracing::warn!("Failed to republish the catalog on the new session: {e}");
    }
}

struct RequestMigrationContext<'a> {
    handle: &'a mut StreamHandle,
    catalog: &'a mut CatalogState,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    gop_tracker: &'a mut GopTracker,
    session_ended: &'a mut bool,
    request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    migrating_tracks: &'a mut Vec<PublishTrack>,
    video_publish_target: &'a mut Option<PublishTarget>,
    audio_publish_target: &'a mut Option<PublishTarget>,
    catalog_publish_target: &'a mut Option<PublishTarget>,
    catalog_request_id: &'a mut u64,
    audio_request_id: &'a mut Option<u64>,
    video_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    audio_config_sent: &'a mut bool,
}

/// request 単位移行の side session から届いたイベントを処理する
async fn handle_request_migration_event(
    state: &mut PublisherPipelineState<'_>,
    event: RequestMigrationEvent,
) -> Result<LoopFlow> {
    let mut context = RequestMigrationContext {
        handle: &mut *state.handle,
        catalog: &mut *state.catalog,
        current_video_writer: &mut *state.current_video_writer,
        current_audio_writer: &mut *state.current_audio_writer,
        locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
        peer_subscriptions: &mut *state.peer_subscriptions,
        gop_tracker: &mut *state.gop_tracker,
        session_ended: &mut *state.session_ended,
        request_migration_sessions: &mut *state.request_migration_sessions,
        migrating_tracks: &mut *state.migrating_tracks,
        video_publish_target: &mut *state.video_publish_target,
        audio_publish_target: &mut *state.audio_publish_target,
        catalog_publish_target: &mut *state.catalog_publish_target,
        catalog_request_id: &mut *state.catalog_request_id,
        audio_request_id: &mut *state.audio_request_id,
        video_request_id: &mut *state.video_request_id,
        data_plane: &mut *state.data_plane,
        client: &mut *state.client,
        audio_config_sent: &mut *state.audio_config_sent,
    };
    match event {
        RequestMigrationEvent::Migrated {
            url,
            kind,
            old_request_id,
            new_request_id,
            new_track_alias,
            data_plane,
            handle,
        } => {
            handle_migrated_request(
                &mut context,
                MigratedRequest {
                    url,
                    kind,
                    old_request_id,
                    new_request_id,
                    new_track_alias,
                    data_plane,
                    handle,
                },
            )
            .await;
        }
        RequestMigrationEvent::Ended { url } => {
            return Ok(handle_side_session_ended(&mut context, &url));
        }
        RequestMigrationEvent::Failed {
            url,
            kind,
            old_request_id,
            reason,
        } => {
            return Ok(handle_migrated_request_failed(
                &mut context,
                &url,
                kind,
                old_request_id,
                &reason,
            ));
        }
        RequestMigrationEvent::SessionEvent { url, event } => {
            log_side_session_event(&url, event);
        }
    }
    Ok(LoopFlow::Continue)
}

/// side session への移行に成功した request
struct MigratedRequest {
    /// 移行先の URL (side session を共有する単位)
    url: ServerUrl,
    /// 移行した track 種別
    kind: PublishTrack,
    /// 旧 session の request id
    old_request_id: u64,
    /// side session で再発行した PUBLISH の request id
    new_request_id: u64,
    /// 再発行に使った Track Alias
    new_track_alias: u64,
    /// side session の Object 送信用ハンドル
    data_plane: DataPlaneHandle,
    /// side session のストリーム開設用ハンドル
    handle: StreamHandle,
}

/// side session で PUBLISH を再発行できた request を処理する
///
/// side session の確立と PUBLISH の再発行に成功したため、旧 session の当該 PUBLISH を終端し、
/// 以降の Object は side session へ送る。draft-ietf-moq-transport-23 §9.2 (GOAWAY) の
/// "close the old request stream using the appropriate mechanism"
async fn handle_migrated_request(
    context: &mut RequestMigrationContext<'_>,
    request: MigratedRequest,
) {
    let MigratedRequest {
        url,
        kind,
        old_request_id,
        new_request_id,
        new_track_alias,
        data_plane,
        handle,
    } = request;
    match kind {
        PublishTrack::Video => {
            handle_migrated_video(context, old_request_id, new_request_id, handle, data_plane)
                .await;
        }
        PublishTrack::Audio => {
            handle_migrated_audio(context, old_request_id, new_request_id, handle, data_plane)
                .await;
        }
        PublishTrack::Catalog => {
            handle_migrated_catalog(context, old_request_id, new_request_id, handle, data_plane)
                .await;
        }
        PublishTrack::Unknown => {}
    }
    context.migrating_tracks.retain(|track| *track != kind);
    tracing::info!(
        "Migrated the {kind:?} PUBLISH to another session: url={}, old_request_id={old_request_id}, new_request_id={new_request_id}, track_alias={new_track_alias}",
        side_session_url_display(&url)
    );
}

/// 映像 track の PUBLISH を side session へ移す
async fn handle_migrated_video(
    context: &mut RequestMigrationContext<'_>,
    old_request_id: u64,
    new_request_id: u64,
    migrated_handle: StreamHandle,
    migrated_data_plane: DataPlaneHandle,
) {
    // open 中の subgroup stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、
    // 先に writer を終端する
    if let Some(writer) = context.current_video_writer.take() {
        let start_location = context
            .video_request_id
            .and_then(|request_id| context.client.subscription_filter_start(request_id));
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing video subgroup stream after a request migration: {e}"
            );
        }
    }
    send_publish_done_best_effort(context.client, old_request_id, "video").await;
    *context.video_request_id = Some(new_request_id);
    // 新しい session では旧 Group を継続できないため、次のキーフレームで新しい Group を
    // 開始する。映像の writer は Group の先頭 (キーフレーム) でだけ作るため、ここでは作らず、
    // 次のキーフレームで side session の handle / data plane から作り直す
    context.gop_tracker.request_new_group();
    *context.video_publish_target = Some(PublishTarget {
        old_request_id,
        handle: migrated_handle,
        data_plane: migrated_data_plane,
    });
}

/// 音声 track の PUBLISH を side session へ移す
async fn handle_migrated_audio(
    context: &mut RequestMigrationContext<'_>,
    old_request_id: u64,
    new_request_id: u64,
    migrated_handle: StreamHandle,
    migrated_data_plane: DataPlaneHandle,
) {
    // open 中の audio subgroup stream が残っていると PUBLISH_DONE が拒否されるため (§9.9)、
    // 先に writer を終端する。LOCMAF の音声は group の全 Object を単一の Subgroup に載せる
    // ため、新しい session では次の group の先頭から開き直す
    if let Some(writer) = context.current_audio_writer.take() {
        let start_location = context
            .audio_request_id
            .and_then(|request_id| context.client.subscription_filter_start(request_id));
        if let Err(e) = writer.finish(start_location).await {
            tracing::debug!(
                "Failed to finish the outgoing audio subgroup stream after a request migration: {e}"
            );
        }
        if let Some(state) = context.locmaf_audio_group_state.as_mut() {
            state.reset();
        }
    }
    send_publish_done_best_effort(context.client, old_request_id, "audio").await;
    *context.audio_request_id = Some(new_request_id);
    // 新しい session の最初の音声 Object に Audio Config を載せ直す
    *context.audio_config_sent = false;
    *context.audio_publish_target = Some(PublishTarget {
        old_request_id,
        handle: migrated_handle,
        data_plane: migrated_data_plane,
    });
}

/// catalog track の PUBLISH を side session へ移し、カタログを送り直す
async fn handle_migrated_catalog(
    context: &mut RequestMigrationContext<'_>,
    old_request_id: u64,
    new_request_id: u64,
    migrated_handle: StreamHandle,
    migrated_data_plane: DataPlaneHandle,
) {
    send_publish_done_best_effort(context.client, old_request_id, "catalog").await;
    *context.catalog_request_id = new_request_id;
    *context.catalog_publish_target = Some(PublishTarget {
        old_request_id,
        handle: migrated_handle,
        data_plane: migrated_data_plane,
    });
    // 新しい session でカタログを次の Group で送り直す
    // (draft-ietf-moq-msf-02 §5 (Catalog) / §6.1 (Group numbering))
    let sink = catalog_sink(
        context.client,
        context.catalog_publish_target.as_ref(),
        context.handle,
        context.data_plane,
        *context.catalog_request_id,
    );
    // カタログ未確定 (cmaf の確定前) は side session でも未確定のまま続け、確定した時点で
    // その時点の送り先へ送る
    if context.catalog.publication.can_republish() {
        let result = republish_catalog_at_next_group(
            context.client,
            sink,
            context.handle,
            context.data_plane,
            *context.catalog_request_id,
            context.catalog,
            context.peer_subscriptions,
        )
        .await;
        if let Some(e) = result.publish_error {
            tracing::warn!(
                "Failed to republish the catalog on the request migration side session: {e}"
            );
        }
    }
}

/// side session が終了したときの処理
///
/// side session を共有するすべての track が送れなくなる。対象 URL の slot を削除し、
/// パイプラインを終了する。`*_publish_target` を `None` にすると「未移行」の意味になり、
/// main session の別 request の id で送信してしまうため、control GOAWAY の移行失敗と同じく
/// パイプラインを終了する扱いにする
fn handle_side_session_ended(
    context: &mut RequestMigrationContext<'_>,
    url: &ServerUrl,
) -> LoopFlow {
    context
        .request_migration_sessions
        .remove(&side_session_key(url));
    tracing::warn!(
        "The request migration side session ended: url={}; ending the pipeline",
        side_session_url_display(url)
    );
    *context.session_ended = true;
    LoopFlow::Break
}

/// request 単位移行の PUBLISH 再発行に失敗したときの処理
///
/// 1 本の PUBLISH の再発行失敗である。control GOAWAY の移行失敗と同じく警告を出し、
/// 旧 session の終了経路へ進む。
///
/// テスト (peer_integration_tests の移行期限切れ) はこの文言の "Failed to migrate the" を
/// 待って期限切れを観測する。文言を変えるときはテストの needle も更新する
fn handle_migrated_request_failed(
    context: &mut RequestMigrationContext<'_>,
    url: &ServerUrl,
    kind: PublishTrack,
    old_request_id: u64,
    reason: &str,
) -> LoopFlow {
    tracing::warn!(
        "Failed to migrate the {kind:?} PUBLISH to another session: url={}, request_id={old_request_id}: {reason}",
        side_session_url_display(url)
    );
    *context.session_ended = true;
    LoopFlow::Break
}

/// side session で観測した session イベントをログに残す
///
/// 移行済みの PUBLISH について side session で観測したイベントをログに残す。side session の
/// 後始末は main ループが所有する `MoqtClient` では行えないため、記録だけに留める
fn log_side_session_event(url: &ServerUrl, event: SessionEvent) {
    match event {
        SessionEvent::PublishDoneReceived {
            request_id,
            status_code,
            stream_count,
            reason,
        } => {
            tracing::info!(
                "Received PUBLISH_DONE on the request migration side session: authority={}, request_id={request_id}, status_code={status_code}, stream_count={stream_count}, reason={}",
                url.authority,
                reason.as_str(),
            );
        }
        SessionEvent::RequestErrorReceived {
            request_id,
            error_code,
            retry_interval,
            reason,
            ..
        } => {
            tracing::warn!(
                "Received REQUEST_ERROR on the request migration side session: authority={}, request_id={request_id}, error_code={error_code:#x}, retry_interval={retry_interval}, reason={}",
                url.authority,
                reason.as_str(),
            );
        }
        SessionEvent::GoawayReceived {
            new_session_uri,
            timeout,
            on_request_stream,
        } => {
            // side session の GOAWAY はさらに移行しない。移行対象の購読は relay が管理する
            // ため、ログだけ残す
            tracing::warn!(
                "Received GOAWAY on the request migration side session: authority={}, timeout={timeout}, on_request_stream={on_request_stream:?}, new_session_uri_len={}",
                url.authority,
                new_session_uri.len(),
            );
        }
        SessionEvent::CloseSession(err) => {
            tracing::warn!(
                "The request migration side session closed: authority={}, {:#x} {}",
                url.authority,
                err.code,
                err.reason,
            );
        }
        SessionEvent::PeerClosed(err) => {
            tracing::warn!(
                "The request migration side session was closed by peer: authority={}, {:#x} {}",
                url.authority,
                err.code,
                err.reason,
            );
        }
        other => {
            tracing::debug!(
                "Ignoring a session event on the request migration side session: authority={}, event={other:?}",
                url.authority,
            );
        }
    }
}

/// cmaf で新しいメディア入力を読み出してよいか
///
/// カタログの確定前は、確定に必要な最初の sample を揃えるために読み出す。確定後は完全
/// カタログの初回送出が完了するまで読み出さず、完了したら保持した sample を送ってから
/// 再開する。`--input-mp4-reencode` は 1 つのリーダーが映像と音声を供給するため、両方の
/// 分岐が同じ条件で止まる。
fn cmaf_accepts_media_input(state: &PublisherPipelineState<'_>) -> bool {
    state.cmaf.is_none()
        || !state.catalog.publication.can_republish()
        || state.catalog.publication.can_publish_media()
}

/// cmaf のカタログ確定と、保持した sample の送出を進める
///
/// ループの先頭で呼ぶ。カタログを確定できる sample が揃っていれば確定して送信し、初回送出が
/// 完了していれば保持した sample を track ごとに元の順序で送る。
async fn process_cmaf_pipeline(state: &mut PublisherPipelineState<'_>) -> Result<LoopFlow> {
    if state.cmaf.is_none() {
        return Ok(LoopFlow::Continue);
    }
    if !state.catalog.publication.can_republish()
        && state.cmaf.as_ref().is_some_and(|cmaf| cmaf.gate.is_ready())
        && let LoopFlow::Break = finalize_cmaf_catalog(state).await?
    {
        return Ok(LoopFlow::Break);
    }
    if state.catalog.publication.can_publish_media()
        && state
            .cmaf
            .as_ref()
            .is_some_and(|cmaf| !cmaf.buffer.is_empty())
    {
        return flush_cmaf_samples(state).await;
    }
    Ok(LoopFlow::Continue)
}

/// LOCMAF の track 既定値を組み立てる
fn locmaf_track_defaults(
    timescale: u32,
    handler_type: [u8; 4],
    tenc: Option<LocmafTencDefaults>,
) -> LocmafTrackDefaults {
    LocmafTrackDefaults {
        track_id: CMAF_TRACK_ID,
        timescale,
        handler_type,
        has_edit_list: false,
        trex: LocmafTrexDefaults {
            default_sample_description_index: 1,
            default_sample_duration: 0,
            default_sample_size: 0,
            default_sample_flags: 0,
        },
        tenc,
    }
}

/// init segment の `moov` に載せる pssh を返す
///
/// `encryption` はライブ LOCMAF を暗号化するときだけ `Some` になる ([`live_encryption`])。
/// 暗号化しない cmaf / 平文の LOCMAF は pssh を載せない。
fn locmaf_pssh_boxes(encryption: Option<&LiveEncryption>) -> Vec<PsshBox> {
    encryption
        .map(|encryption| vec![encryption.pssh.clone()])
        .unwrap_or_default()
}

/// LOCMAF の track の in-group 参照状態を作る
///
/// 暗号化する track は `tenc` を再構成の既定値に載せる。delta header の復号に必要な
/// 情報を Object へ載せないため、track の既定値として受け渡す。
fn new_locmaf_group_state(
    encryption: Option<&LiveEncryption>,
    timescale: u32,
    handler_type: [u8; 4],
) -> LocmafGroupState {
    let tenc = encryption.map(|encryption| encryption.tenc.clone());
    LocmafGroupState::new(locmaf_track_defaults(timescale, handler_type, tenc))
}

/// cmaf のカタログを確定して送信する
///
/// 手順は次のとおりである。
/// 1. 最初の sample entry と timescale から track ごとの init segment を作り、
///    [`CatalogContext`] の track へ設定する
/// 2. [`CatalogContext::json`] でカタログ JSON を組み立てる
/// 3. 起動時と同じく Group ID を払い出す
/// 4. 現在の送り先 (`catalog_publish_target` / `catalog_request_id`) へカタログを送る
///
/// 1〜3 の失敗はカタログを組めないまま続けても購読者が起動できないため、英語のエラーで
/// 終了する。4 の送出エラーは [`handle_catalog_publish_error`] と同じ 3 分類で扱う。
async fn finalize_cmaf_catalog(state: &mut PublisherPipelineState<'_>) -> Result<LoopFlow> {
    // 1. init segment を作り、カタログの track へ設定する
    {
        let cmaf = state.cmaf.as_ref().ok_or_else(|| {
            Error::Other("deferred publishing state is not initialized".to_string())
        })?;
        let packaging = cmaf.packaging;
        if let Some(track) = cmaf.video.as_ref() {
            // 映像は最初のキーフレームを保持した時点で sample entry が決まっている
            let entry = track.sample_entry.as_ref().ok_or_else(|| {
                Error::Other(
                    "the video sample entry is not available; the first keyframe is missing"
                        .to_string(),
                )
            })?;
            let init_segment = cmaf_packaging::init_segment_with_pssh(
                entry,
                track.timescale,
                locmaf_pssh_boxes(cmaf.encryption.as_ref()),
            )?;
            let video = state
                .catalog
                .context
                .video
                .as_mut()
                .ok_or_else(|| Error::Other("the catalog has no video track".to_string()))?;
            video.init_segment = Some(init_segment);
            if packaging == Packaging::Locmaf {
                *state.locmaf_group_state = Some(new_locmaf_group_state(
                    cmaf.encryption.as_ref(),
                    track.timescale,
                    *b"vide",
                ));
            }
        }
        if let Some(track) = cmaf.audio.as_ref() {
            let init_segment = cmaf_packaging::init_segment_with_pssh(
                &track.sample_entry,
                track.timescale,
                locmaf_pssh_boxes(cmaf.encryption.as_ref()),
            )?;
            let audio = state
                .catalog
                .context
                .audio
                .as_mut()
                .ok_or_else(|| Error::Other("the catalog has no audio track".to_string()))?;
            audio.init_segment = Some(init_segment);
            if packaging == Packaging::Locmaf {
                *state.locmaf_audio_group_state = Some(new_locmaf_group_state(
                    cmaf.encryption.as_ref(),
                    track.timescale,
                    *b"soun",
                ));
            }
        }
    }
    // 2. その時点の cat_tokens でカタログ JSON を組み立てる
    let catalog_json = state.catalog.context.json(&state.config.url.cat_tokens)?;
    // 3. 起動時と同じ規則で最初の Group ID を払い出す
    let catalog_group_id = group_id::allocate_initial_group_id()?;
    state
        .catalog
        .publication
        .confirm(catalog_group_id, catalog_json);
    tracing::info!(
        "Finalized the deferred catalog at group {catalog_group_id} (video_init={}, audio_init={})",
        state
            .catalog
            .context
            .video
            .as_ref()
            .is_some_and(|video| video.init_segment.is_some()),
        state
            .catalog
            .context
            .audio
            .as_ref()
            .is_some_and(|audio| audio.init_segment.is_some()),
    );
    // 4. その時点の送り先へ送る。確定前に request 単位移行で side session へ移っていても、
    // `catalog_sink` が現在の送り先を選ぶ
    let catalog_json = state
        .catalog
        .json()
        .ok_or_else(|| Error::Other("the CMAF catalog is not confirmed".to_string()))?;
    let result = republish_catalog_at_group(
        state.client,
        catalog_sink(
            state.client,
            state.catalog_publish_target.as_ref(),
            state.handle,
            state.data_plane,
            *state.catalog_request_id,
        ),
        state.handle,
        state.data_plane,
        *state.catalog_request_id,
        catalog_group_id,
        catalog_json,
        state.peer_subscriptions,
    )
    .await;
    let packaging = state
        .cmaf
        .as_ref()
        .map(|cmaf| cmaf.packaging)
        .unwrap_or(Packaging::Cmaf);
    state
        .catalog
        .publication
        .record_publish_result(packaging, catalog_group_id, &result);
    if result.delivered() {
        tracing::info!("The initial CMAF catalog was delivered");
    } else {
        // 全購読で Skip した場合は location を更新しない。Skip はエラーにせず、定期再送や
        // catalog の SUBSCRIBE 受理時の送り直しで初回送出の完了を待つ
        tracing::debug!(
            "The initial CMAF catalog was not delivered; waiting for a republish or a catalog subscription"
        );
    }
    handle_catalog_publish_error(state.client, state.session_ended, result.publish_error).await
}

/// カタログ公開後に、保持した cmaf の sample を track ごとに元の順序で送る
///
/// 映像は最初の sample がキーフレームなので、最初に公開する Group もキーフレームから始まる。
async fn flush_cmaf_samples(state: &mut PublisherPipelineState<'_>) -> Result<LoopFlow> {
    let (video_samples, audio_samples) = {
        let cmaf = state
            .cmaf
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
        (
            std::mem::take(&mut cmaf.buffer.video),
            std::mem::take(&mut cmaf.buffer.audio),
        )
    };

    if !video_samples.is_empty() {
        let frames: Vec<EncodedFrame> = video_samples
            .into_iter()
            .map(|sample| EncodedFrame {
                data: sample.data,
                is_keyframe: sample.keyframe,
                timestamp: sample.timestamp,
                video_config: sample.video_config,
            })
            .collect();
        let mut context = VideoInputContext {
            config: &mut *state.config,
            namespace: &mut *state.namespace,
            catalog: &mut *state.catalog,
            cmaf: &mut *state.cmaf,
            video_encoder: &mut *state.video_encoder,
            video_timescale: &mut *state.video_timescale,
            reencode_video_timescale: &mut *state.reencode_video_timescale,
            handle: &mut *state.handle,
            video_group_id: &mut *state.video_group_id,
            started_video_group_id: &mut *state.started_video_group_id,
            current_video_writer: &mut *state.current_video_writer,
            locmaf_group_state: &mut *state.locmaf_group_state,
            video_object_id: &mut *state.video_object_id,
            peer_subscriptions: &mut *state.peer_subscriptions,
            gop_tracker: &mut *state.gop_tracker,
            session_ended: &mut *state.session_ended,
            video_clock: &mut *state.video_clock,
            capture_residuals: &mut *state.capture_residuals,
            pending_video_timestamps: &mut *state.pending_video_timestamps,
            media_cache: &mut *state.media_cache,
            video_publish_target: &mut *state.video_publish_target,
            video_request_id: &mut *state.video_request_id,
            data_plane: &mut *state.data_plane,
            client: &mut *state.client,
        };
        let outcome = send_encoded_video_frames(&mut context, frames, Vec::new().into_iter()).await;
        if let LoopFlow::Break = handle_video_input_outcome(&mut context, outcome).await? {
            return Ok(LoopFlow::Break);
        }
    }

    for sample in audio_samples {
        let context = AudioDeliverContext {
            config: &mut *state.config,
            namespace: &mut *state.namespace,
            cmaf: &mut *state.cmaf,
            audio_config_sent: &mut *state.audio_config_sent,
            media_cache: &mut *state.media_cache,
            audio_publish_catch_up: &mut *state.audio_publish_catch_up,
            audio_publish_target: &mut *state.audio_publish_target,
            audio_request_id: &mut *state.audio_request_id,
            audio_group_id: &mut *state.audio_group_id,
            audio_frame_count: &mut *state.audio_frame_count,
            handle: &mut *state.handle,
            data_plane: &mut *state.data_plane,
            client: &mut *state.client,
            peer_subscriptions: &mut *state.peer_subscriptions,
            audio_timescale: &mut *state.audio_timescale,
            audio_config: &mut *state.audio_config,
            current_audio_writer: &mut *state.current_audio_writer,
            locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
            started_video_group_id: &mut *state.started_video_group_id,
            locmaf_audio_grouping: &mut *state.locmaf_audio_grouping,
            session_ended: &mut *state.session_ended,
        };
        let send_timestamp_us = i64::try_from(sample.timestamp).unwrap_or(i64::MAX);
        let send_duration_us = i64::try_from(sample.duration_us).unwrap_or(i64::MAX);
        let outcome = deliver_audio_chunk(
            context,
            &sample.data,
            sample.timestamp,
            send_timestamp_us,
            send_duration_us,
            false,
        )
        .await;
        match outcome {
            Ok(()) => {}
            Err(e) if is_transport_session_end(&e) => {
                tracing::info!("Session closed by transport");
                *state.session_ended = true;
                return Ok(LoopFlow::Break);
            }
            Err(e) if is_peer_stream_reset(&e) => {
                // 該当の音声 stream だけを捨て、次の Group から再開する。保持していた残りの
                // sample は同じ Group の途中になるため送らない
                *state.audio_group_id = group_id::next_group_id(*state.audio_group_id)?;
                *state.current_audio_writer = None;
                tracing::info!(
                    "Audio subgroup stream was reset by peer while flushing buffered CMAF samples; dropping the rest of the buffer"
                );
                break;
            }
            Err(e) => {
                close_on_message_error(state.client, &e).await;
                return Err(e);
            }
        }
    }

    if let Some(cmaf) = state.cmaf.as_mut() {
        cmaf.gate.clear_buffered();
    }
    tracing::info!("Flushed the buffered CMAF samples");
    Ok(LoopFlow::Continue)
}

async fn run_publisher_loop(mut state: PublisherPipelineState<'_>) -> Result<()> {
    'main: loop {
        // cmaf のカタログ確定と、公開後に保持 sample を送る処理を先に進める。初回送出が
        // 完了していない間はメディア入力の分岐を止めているため、ここで送り終えてから
        // 新しい入力を読む
        if let LoopFlow::Break = process_cmaf_pipeline(&mut state).await? {
            break 'main;
        }
        tokio::select! {
            video_input = state.video_input_rx.recv(), if state.config.video_enabled && cmaf_accepts_media_input(&state) => {
                match handle_video_input(&mut state, video_input).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            audio_input = state.audio_input_rx.recv(), if state.config.audio_enabled && cmaf_accepts_media_input(&state) => {
                match handle_audio_input(&mut state, audio_input).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            notable = state.client.next_event() => {
                match handle_notable_event(&mut state, notable).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            migration_outcome = wait_migration_result(&mut *state.migration_rx) => {
                match handle_migration_outcome(&mut state, migration_outcome).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            Some(event) = state.request_migration_rx.recv() => {
                match handle_request_migration_event(&mut state, event).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            wt_state = wait_wt_session_change(&mut *state.wt_session_state_rx) => {
                if let LoopFlow::Break = handle_wt_session_state(&mut state, wt_state).await {
                    break 'main;
                }
            }
            _ = state.tick_interval.tick() => {
                handle_tick(&mut state);
            }
            _ = state.catalog_republish_interval.tick() => {
                match handle_catalog_republish(&mut state).await {
                    Ok(LoopFlow::Continue) => {}
                    Ok(LoopFlow::Break) => break 'main,
                    Err(e) => return Err(e),
                }
            }
            _ = state.shutdown_monitor.recv() => {
                tracing::info!("Shutdown signal received");
                // フェードのために保持している最後の音声チャンクを送ってから抜ける。
                // `ShutdownController::shutdown()` はこのループが終わるまで待つだけで、
                // セッションや data plane を先に閉じないため、ここから送信できる
                if state.config.audio_enabled
                    && let Err(e) = handle_audio_input(&mut state, None).await
                {
                    tracing::warn!("Failed to flush the held audio chunk on shutdown: {e}");
                }
                break;
            }
        }
    }
    Ok(())
}

/// セットアップ済みの映像エンコーダと、カタログ・送信に使う映像情報
struct PreparedVideoEncoder {
    /// 映像エンコーダ (MP4 パススルー配信または映像無効時は `None`)
    encoder: Option<encoder::VideoEncoder>,
    /// PROP_TIMESCALE に載せるタイムスケール (live capture は `None`)
    timescale: Option<u64>,
    /// 再エンコード入力の映像トラックのタイムスケール (再エンコード以外は `None`)
    reencode_timescale: Option<u64>,
    /// エンコーダとカタログに使う映像幅
    encode_width: u32,
    /// エンコーダとカタログに使う映像高さ
    encode_height: u32,
    /// エンコーダとカタログに使うフレームレート
    encode_fps: u32,
}

/// 映像エンコーダとカタログ用の映像情報を準備する
///
/// `--input-mp4` の場合はエンコーダを使わず、MP4 の映像トラック情報を catalog に使う。
/// `--input-mp4-reencode` の場合は解像度とフレームレートを MP4 から自動検出する。
/// `--input-cmaf` の場合は CMAF Header から映像トラック情報を取るため、エンコーダを作らない。
fn prepare_video_encoder(config: &Config, inputs: &PreparedInputs) -> Result<PreparedVideoEncoder> {
    // CMAF 入力はエンコーダを使わない。解像度は CMAF Header の sample entry から取るが、
    // カタログの組み立ては `prepare_catalog_tracks` がリーダーの情報を直接使うため、
    // ここではエンコーダを作らないことだけを決める
    if let Some(reader) = inputs.cmaf_reader.as_ref() {
        let info = reader.info();
        return Ok(PreparedVideoEncoder {
            encoder: None,
            timescale: None,
            reencode_timescale: None,
            encode_width: info.width,
            encode_height: info.height,
            encode_fps: 0,
        });
    }
    let reencode_video_info = inputs.reencode_reader.as_ref().and_then(|r| r.video_info());
    let (encode_width, encode_height, encode_fps) = match &reencode_video_info {
        Some(info) => (info.width, info.height, info.fps),
        None => (config.width, config.height, config.fps),
    };
    let encoder = if config.video_enabled && inputs.mp4_reader.is_none() {
        // エンコーダへ渡すキーフレーム間隔は、時間ベースの要求が効かない場合の安全弁として
        // `--gop-duration` から逆算する
        let keyframe_interval_frames = keyframe_interval_frames(encode_fps, config.gop_duration_ms);
        let enc = match config.video_codec {
            VideoCodec::Av1 => encoder::VideoEncoder::Av1(Box::new(encoder::av1::Av1Encoder::new(
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?)),
            #[cfg(target_os = "macos")]
            VideoCodec::H264 => encoder::VideoEncoder::H264(encoder::h264::H264Encoder::new(
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
            #[cfg(target_os = "macos")]
            VideoCodec::H265 => encoder::VideoEncoder::H265(encoder::h265::H265Encoder::new(
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
            #[cfg(not(target_os = "macos"))]
            VideoCodec::H264 => {
                return Err(unsupported_macos_encoder("H.264"));
            }
            #[cfg(not(target_os = "macos"))]
            VideoCodec::H265 => {
                return Err(unsupported_macos_encoder("H.265"));
            }
            VideoCodec::Vp8 => encoder::VideoEncoder::Vp8(encoder::vpx::VpxEncoder::new(
                encoder::vpx::VpxCodec::Vp8,
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
            VideoCodec::Vp9 => encoder::VideoEncoder::Vp9(encoder::vpx::VpxEncoder::new(
                encoder::vpx::VpxCodec::Vp9,
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
        };
        Some(enc)
    } else {
        None
    };
    // PROP_TIMESCALE を載せる場合の値。MP4 パススルーでは MP4 のタイムスケールを、
    // 再エンコードでは入力映像トラックのタイムスケールを使う。live capture は
    // Unix epoch マイクロ秒 (LOC の既定) を送るため載せない (`None`)。
    let timescale = match (&inputs.mp4_reader, &reencode_video_info) {
        (Some(reader), _) => Some(reader.info().timescale),
        (None, Some(info)) => Some(info.timescale),
        (None, None) => None,
    };
    // 再エンコードの入力映像トラックのタイムスケール。デコード済みフレームの PTS を
    // マイクロ秒へ換算するために使う。
    let reencode_timescale = reencode_video_info.as_ref().map(|info| info.timescale);

    Ok(PreparedVideoEncoder {
        encoder,
        timescale,
        reencode_timescale,
        encode_width,
        encode_height,
        encode_fps,
    })
}

/// セットアップ済みの音声エンコーダと、カタログ・送信に使う音声情報
struct PreparedAudioEncoder {
    /// 音声エンコーダ (音声無効時は `None`)
    encoder: Option<AudioEncoder>,
    /// 1 フレームあたりのサンプル数
    samples_per_frame: Option<usize>,
    /// PROP_TIMESCALE に載せるタイムスケール (live capture は `None`)
    timescale: Option<u64>,
    /// codec 固有の configuration bytes
    config_bytes: Option<Vec<u8>>,
}

/// 音声エンコーダとカタログ・送信に使う音声情報を準備する
///
/// `--input-cmaf-audio` の入力は LOCMAF の Object としてそのまま送るため、音声エンコーダを
/// 作らない。カタログに載せる値は CMAF Header の sample entry から取る
/// ([`prepare_catalog_tracks`])。
fn prepare_audio_encoder(config: &Config, inputs: &PreparedInputs) -> Result<PreparedAudioEncoder> {
    if inputs.cmaf_audio_reader.is_some() {
        return Ok(PreparedAudioEncoder {
            encoder: None,
            samples_per_frame: None,
            timescale: None,
            config_bytes: None,
        });
    }
    let encoder: Option<AudioEncoder> = if config.audio_enabled {
        Some(AudioEncoder::new(
            config.audio_codec,
            AUDIO_SAMPLE_RATE,
            AUDIO_CHANNELS,
            config.audio_bitrate,
        )?)
    } else {
        None
    };
    let samples_per_frame = encoder.as_ref().map(|e| e.samples_per_frame());
    // PROP_TIMESCALE は再エンコードでは入力音声トラックのタイムスケールを使う。
    // live capture は Unix epoch マイクロ秒 (LOC の既定) を送るため載せない (`None`)。
    let timescale = if config.audio_enabled {
        inputs
            .reencode_reader
            .as_ref()
            .and_then(|r| r.audio_info())
            .map(|info| info.timescale)
    } else {
        None
    };
    // codec 固有の configuration bytes (Opus は OpusHead、AAC-LC は AudioSpecificConfig) を
    // 事前に構築する。Audio Config プロパティとして最初の audio object にだけ付与する
    let config_bytes = encoder
        .as_ref()
        .map(|e| e.audio_config(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS))
        .transpose()?;

    Ok(PreparedAudioEncoder {
        encoder,
        samples_per_frame,
        timescale,
        config_bytes,
    })
}

/// 接続済みの publisher session と、接続に使った namespace
struct ConnectedPublisher {
    /// CLI で §8.8 表現としてパース済みの namespace
    namespace: TrackNamespace,
    /// カタログ用の namespace の MSF (`/` 区切り) 表現
    namespace_text: String,
    /// SETUP まで終えた session と各 track の PUBLISH
    session: PublisherSession,
}

/// 接続を確立し、namespace を準備して映像 / 音声 / catalog の PUBLISH を張る
async fn connect_and_publish(
    config: &Config,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<ConnectedPublisher> {
    // QMux 経路も experimental である。DATAGRAM は経路での損失を下位の TCP が再送するため
    // 起きないが、TCP の再送で遅延が伸びる。QMux は速やかに配送できない DATAGRAM の破棄を
    // 許すため (draft-ietf-quic-qmux-02 Section 6)、受信側のバッファが溢れると欠落しうる
    // (`dropped_datagrams` を警告ログに出して追えるようにしている)。
    // `RESET_STREAM_AT` を実装しないため `reliable_size` は常に `None` になる。
    if config.transport == Transport::Qmux {
        tracing::warn!(
            "QMux transport is experimental: DATAGRAM and stream resets are carried over TCP, so latency can grow when the connection is congested"
        );
    } else if config.transport == Transport::Auto {
        // auto は connection の指定が無いとき QMux を候補に含め得る。どの経路が選ばれるかは
        // 接続時まで分からないため、選ばれた場合の注意を先に出す
        tracing::warn!(
            "QMux may be selected by --transport auto when the URL has no 'connection' parameter: QMux is experimental and carries DATAGRAM and stream resets over TCP, so latency can grow when the connection is congested"
        );
    }

    // CLI で §8.8 表現としてパース済みの namespace をそのまま使う
    let namespace = config.namespace.clone();
    // カタログの namespace は draft-ietf-moq-msf-02 §5.2.2 の `/` 区切りで書く。
    // Track Namespace Field が UTF-8 でない、NUL を含む、`/` を含む場合はカタログで
    // 表現できないため、ここで publisher の設定エラーとして拒否する。
    let namespace_text = serialize_catalog_namespace(&namespace).map_err(|e| {
        Error::Other(format!(
            "catalog namespace cannot be represented in MSF: {e}"
        ))
    })?;

    // 1. 接続確立と SETUP ハンドシェイク、2. タイムアウト設定、
    // 3. PUBLISH (video / audio / catalog)
    //
    // 名前解決、解決したアドレスのフォールバック、transport ごとの分岐は
    // tokio_moq の共通の接続経路が担う (GOAWAY 後の移行でも同じ経路を使う)。
    let session =
        establish_publisher_session(config, &config.url, &namespace, task_monitor).await?;
    tracing::info!(
        "Session timeouts: control={:?}ms, data={:?}ms",
        session.client.control_message_timeout_ms(),
        session.client.data_stream_timeout_ms(),
    );

    Ok(ConnectedPublisher {
        namespace,
        namespace_text,
        session,
    })
}

/// カタログに載せる映像 / 音声トラック
struct CatalogTracks {
    /// カタログに載せる映像トラック (映像を配信しない場合は `None`)
    video: Option<CatalogVideoTrack>,
    /// カタログに載せる音声トラック (音声を配信しない場合は `None`)
    audio: Option<CatalogAudioTrack>,
    /// カタログ root に載せる Content Protection
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections): CENC で保護された CMAF 入力を
    /// 配信するときだけ、CMAF Header の pssh から組み立てた entry を持つ。
    content_protections: Vec<CmsfContentProtection>,
}

/// ライブ LOCMAF の 1 track 分の ClearKey の Content Protection を組み立てる
///
/// `ref_id_prefix` は映像が `cp-`、音声が `cp-audio-` である。1 つのカタログに両方を並べても
/// `refID` が衝突しないよう、track ごとに変える (draft-ietf-moq-cmsf-01 §4.1.2)。
fn build_live_encryption_content_protections(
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
/// (draft-ietf-moq-cmsf-01 §4.1.1)。保護された track が 1 つも無ければ空になる。
///
/// # Errors
///
/// - 映像と音声で DRM システムが異なる入力に `--drm-system` 未指定の `--drm-la-url` を
///   指定した ([`drm::concatenate_content_protections`] を参照)
fn prepare_catalog_tracks(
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
                // LOCMAF は framerate を要求しない (cmaf と同じく optional)。CMAF Header から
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
                // Content Protection の entry を参照する (draft-ietf-moq-cmsf-01 §4.1.2)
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
                // Content Protection の entry を参照する (draft-ietf-moq-cmsf-01 §4.1.2)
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
    // object-property の initRef も載せない (draft-ietf-moq-cmsf-01 §3.1 / §3.3)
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
    // ライブ LOCMAF の ClearKey は、暗号化する track の Content Protection を起動時に
    // 組み立てられる。pssh と tenc は sample entry に依存しない。暗号化の設定は packaging が
    // LOCMAF のときだけ組み立てられる ([`live_encryption`])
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
fn prepare_catalog_context(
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
async fn prepare_catalog(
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
    let catalog_json = catalog::send_catalog(catalog_params(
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
    })
}

/// 起動済みの入力タスク
struct StartedInputTasks {
    /// 映像キャプチャの寿命管理 (読み出さないが drop されるまで保持する)
    _video_capture: Option<VideoCaptureGuard>,
    /// 疑似音声キャプチャの寿命管理 (読み出さないが drop されるまで保持する)
    _fake_audio_capture: Option<fake_audio_capture::FakeAudioCapture>,
    /// 映像入力の受信側
    video_input_rx: mpsc::Receiver<VideoInput>,
    /// 音声入力の受信側
    audio_input_rx: mpsc::Receiver<AudioInput>,
    /// MP4 パススルー入力のリーダー
    mp4_source: Option<mp4::ReaderGuard>,
    /// MP4 再エンコード入力のリーダー
    reencode_source: Option<mp4::ReaderGuard>,
    /// CMAF 映像入力のリーダー
    cmaf_source: Option<mp4::ReaderGuard>,
    /// CMAF 音声入力のリーダー
    cmaf_audio_source: Option<mp4::ReaderGuard>,
}

/// 映像 / 音声の入力タスクを起動する
///
/// 入力リーダーの停止は Drop で行う。Drop は宣言と逆順に実行されるため、受信側
/// (`video_input_rx` / `audio_input_rx`) を先に閉じてから join できるよう、リーダーの
/// 生存管理を先に宣言する。
///
/// 実マイクのキャプチャは、実行中のセッションを表すガードが
/// [`shiguredo_audio_device::AudioCapture`] を借用する。`AudioCapture` は `audio_capture`
/// に、そのガードは戻り値に分けて返し、`run` が宣言順に保持することで guard の drop が
/// `AudioCapture` の drop より先に起きるようにする。
fn start_input_tasks<'a>(
    config: &Config,
    inputs: PreparedInputs,
    audio_capture: &'a mut Option<shiguredo_audio_device::AudioCapture>,
) -> Result<(
    StartedInputTasks,
    Option<shiguredo_audio_device::AudioCaptureSession<'a>>,
)> {
    let PreparedInputs {
        mp4_reader,
        reencode_reader,
        cmaf_reader,
        cmaf_audio_reader,
    } = inputs;
    let mut mp4_source: Option<mp4::ReaderGuard> = None;
    let mut reencode_source: Option<mp4::ReaderGuard> = None;
    let mut cmaf_source: Option<mp4::ReaderGuard> = None;
    let mut cmaf_audio_source: Option<mp4::ReaderGuard> = None;
    let (video_input_tx, video_input_rx) = mpsc::channel::<VideoInput>(4);
    let (audio_input_tx, audio_input_rx) = mpsc::channel::<AudioInput>(8);
    let mut audio_capture_session = None;
    // CMAF 入力は track ごとに別ファイルであり、映像と音声のリーダーを独立に起動する。
    // 片方だけを指定したときは、もう片方の送信側を drop して受信側を閉じる (select の
    // 分岐は cfg gate でスキップされる)
    if cmaf_reader.is_some() || cmaf_audio_reader.is_some() {
        match cmaf_reader {
            Some(reader) => cmaf_source = Some(reader.start(video_input_tx)?),
            None => drop(video_input_tx),
        }
        match cmaf_audio_reader {
            Some(reader) => cmaf_audio_source = Some(reader.start(audio_input_tx)?),
            None => drop(audio_input_tx),
        }
        return Ok((
            StartedInputTasks {
                _video_capture: None,
                _fake_audio_capture: None,
                video_input_rx,
                audio_input_rx,
                mp4_source,
                reencode_source,
                cmaf_source,
                cmaf_audio_source,
            },
            audio_capture_session,
        ));
    }
    if let Some(reader) = reencode_reader {
        // MP4 再エンコード: リーダーが映像と音声の両方を供給する
        let video_input_tx = config.video_enabled.then_some(video_input_tx);
        let audio_input_tx = config.audio_enabled.then_some(audio_input_tx);
        reencode_source = Some(reader.start(video_input_tx, audio_input_tx)?);
        return Ok((
            StartedInputTasks {
                _video_capture: None,
                _fake_audio_capture: None,
                video_input_rx,
                audio_input_rx,
                mp4_source,
                reencode_source,
                cmaf_source,
                cmaf_audio_source,
            },
            audio_capture_session,
        ));
    }

    let video_capture = if config.video_enabled {
        match mp4_reader {
            Some(reader) => {
                mp4_source = Some(reader.start(video_input_tx)?);
                None
            }
            None => Some(if config.fake_capture_device {
                VideoCaptureGuard::Fake(fake_capture::start_capture(config, video_input_tx)?)
            } else {
                VideoCaptureGuard::Real(capture::start_capture(config, video_input_tx)?)
            }),
        }
    } else {
        // 送信側を drop して受信側を閉じておく (select の分岐は cfg gate でスキップ)
        drop(video_input_tx);
        None
    };

    let fake_audio_capture = if config.audio_enabled {
        if config.fake_capture_device {
            Some(fake_audio_capture::start_capture(audio_input_tx)?)
        } else {
            *audio_capture = Some(audio_capture::new_capture(config, audio_input_tx)?);
            let capture = audio_capture
                .as_mut()
                .expect("audio capture is set just above");
            audio_capture_session = Some(capture.start()?);
            tracing::info!("Audio capture started (48000 Hz, 1ch)");
            None
        }
    } else {
        drop(audio_input_tx);
        None
    };

    Ok((
        StartedInputTasks {
            _video_capture: video_capture,
            _fake_audio_capture: fake_audio_capture,
            video_input_rx,
            audio_input_rx,
            mp4_source,
            reencode_source,
            cmaf_source,
            cmaf_audio_source,
        },
        audio_capture_session,
    ))
}

/// セットアップ済みのエンコーダ一式
struct PreparedEncoders {
    /// 映像エンコーダと映像情報
    video: PreparedVideoEncoder,
    /// 音声エンコーダと音声情報
    audio: PreparedAudioEncoder,
}

/// データループが書き換える状態
///
/// `run` はこの値を [`PublisherSetup`] に保持し、ループと終了処理へ引き回す。
struct PublisherLoopState {
    /// 現在の session のストリーム開設用ハンドル
    ///
    /// cmaf ではカタログの確定前からメディアの送信に使うため、カタログではなくループが
    /// 保持する。session を移行したときに差し替える
    handle: StreamHandle,
    /// データループを開始した時刻
    start: Instant,
    /// 映像トラックの Group ID
    ///
    /// draft-ietf-moq-msf-02 §6.1 (Group numbering): Group ID を 0 に固定してはならない。
    /// 再起動時に以前の Group ID を下回らないよう、カタログと同じ規則で払い出す。
    video_group_id: u64,
    /// 直前に開始した映像 Group の ID
    ///
    /// NEW_GROUP_REQUEST (§9.19.19) の値が未来の Group を指しているかの判定に使う。
    started_video_group_id: Option<u64>,
    /// 音声トラックの Group ID ([`PublisherLoopState::video_group_id`] と同じ規則で払い出す)
    audio_group_id: u64,
    /// 送信した音声フレームの数
    audio_frame_count: u64,
    /// 開いている映像の Subgroup writer
    current_video_writer: Option<SubgroupWriter>,
    /// LOCMAF の in-group 参照状態 (CMAF 入力を配信しない場合は `None`)
    ///
    /// 1 group = 1 CMAF segment であり、segment の先頭で作り直す。full / delta の選択と
    /// `ChunkMismatch` のときの full への切り替えはループ側が行う
    /// (draft-einarsson-moq-locmaf-02 §7.1 / §12.2)。
    locmaf_group_state: Option<LocmafGroupState>,
    /// 開いている音声の Subgroup writer
    ///
    /// LOCMAF の音声は 1 group の全 Object を単一の Subgroup に載せる MUST があるため
    /// (draft-einarsson-moq-locmaf-02 §3)、group の境界で開き直す。LOC packaging の音声は
    /// Object ごとに開いて閉じるため、この値を使わない。
    current_audio_writer: Option<SubgroupWriter>,
    /// LOCMAF の音声 track の in-group 参照状態 (`--input-cmaf-audio` を使わない場合は `None`)
    locmaf_audio_group_state: Option<LocmafGroupState>,
    /// LOCMAF の音声 Group の境界を決める状態
    ///
    /// ライブ入力の音声は映像のキーフレーム境界 (映像を配信しないときは `--gop-duration`
    /// の時間窓) で Group を区切る。`--input-cmaf-audio` の音声は CMAF segment で区切る
    /// ため、この状態を使わない。
    locmaf_audio_grouping: LocmafAudioGrouping,
    /// object モードで次に送る Object の Group 内の Object ID
    ///
    /// draft-ietf-moq-msf-02 §6.2 (Object Numbering): Group 内で 0 から 1 ずつ増やす。
    video_object_id: u64,
    /// 受信 SUBSCRIBE で確立した購読の送出状態 (draft-ietf-moq-transport-23 §3.1)
    ///
    /// Track Alias は PUBLISH の固定値 (0 / 1 / 2) の次から採番する。
    peer_subscriptions: Vec<PeerSubscription>,
    /// 受信 SUBSCRIBE の Track Alias の次の値
    next_peer_alias: u64,
    /// 映像 Group の開始時刻を追跡するトラッカー
    ///
    /// キーフレームの要求はエンコーダを使う経路 (live capture / MP4 再エンコード) でだけ
    /// 行い、MP4 パススルーでは Group 長の観測 (debug ログ) にだけ使う。
    gop_tracker: GopTracker,
    /// セッション終了を観測してループを抜けたかどうか
    ///
    /// 後始末の失敗をセッション終了に伴う失敗として扱うために使う。セッション終了後の
    /// `close` は CONNECT stream の送信失敗として `Error::WebTransport` に畳まれる経路が
    /// あり、エラーの variant だけでは判別できない。
    session_ended: bool,
    /// 符号化前の音声 PCM のバッファ
    audio_pcm_buf: Vec<i16>,
    /// フェードで繋ぐために保持しているチャンク (PCM と TIMESTAMP)
    ///
    /// 棄却で飛んだ境目をフェードで繋ぐために保持している。捨てるかどうかは次のチャンクの
    /// 判定を見るまで分からないため、符号化へ渡すチャンクを 1 つ保持する (先読みの分だけ
    /// 符号化が 1 フレーム遅れる)。
    audio_fade_pending: Option<(Vec<i16>, u64)>,
    /// 直前にチャンクを捨てたかどうか (捨てた直後のチャンクの先頭を落とす)
    audio_fade_next_head: bool,
    /// live capture の映像時刻を epoch マイクロ秒へ換算する
    ///
    /// capture の時刻の起源は音声と映像 (さらにデバイスと OS) で異なるため、音声とは別に
    /// 持つ。映像は対応を小さくする向きにだけ動かす [`WallClockMapper`] を使う。
    video_clock: WallClockMapper,
    /// live capture の音声時刻を epoch マイクロ秒へ換算する
    ///
    /// 音声はドリフトへ窓を滑らせて追従し、段差では取り直す [`AudioTimestampClock`] を使う。
    audio_clock: AudioTimestampClock,
    /// 換算の残差 (受信時刻 − 換算した TIMESTAMP) をトラックごとに溜めたもの
    capture_residuals: CaptureClockResiduals,
    /// live capture の音声バッファ先頭の時刻
    ///
    /// 1 つの capture フレームから複数の Opus フレームを切り出すため、切り出し位置の時刻を
    /// サンプル数から進める。
    audio_timeline: AudioCaptureTimeline,
    /// 再エンコードで入力サンプルの PTS を出力フレームへ対応付ける待ち行列
    pending_video_timestamps: VecDeque<u64>,
    /// Audio Config を送信済みかどうか
    ///
    /// Opus は全フレームが独立してデコード可能なため、最初の audio object だけでよい。
    audio_config_sent: bool,
    /// 直近に音声の配信の遅れの内訳を出した時刻 (開始からのミリ秒)
    audio_stats_logged_ms: u64,
    /// 音声の追いつきの判定 (配信ごとに 1 つ)
    ///
    /// 符号化が実時間に追いつかなくなるとキューが溜まり、遅れが受信側の基準を押し上げる
    /// ため、遅れたチャンクは符号化へ渡さずに捨てる。
    audio_publish_catch_up: AudioPublishCatchUp,
    /// 直近にログへ出した、捨てたチャンクの数 (状態が変わったときだけログに出す)
    audio_catch_up_logged_dropped_frames: u64,
    /// publish したメディアの保持
    ///
    /// subscriber の FETCH に配る Object と End of Unknown Range を決めるために使う
    /// (draft-ietf-moq-transport-23 §3.2 (Fetch))。GOAWAY で session を移行しても保持は
    /// 続ける (移行先の購読者も直近の Object を FETCH で取得できる)。
    media_cache: MediaCache,
    /// ループの tick
    tick_interval: tokio::time::Interval,
    /// カタログの送り直しの tick
    catalog_republish_interval: tokio::time::Interval,
    /// バックグラウンド移行の受信口
    ///
    /// 移行していないときは `None` であり、select の分岐は [`wait_migration_result`] が
    /// 永久 pending にして実質無効にする。
    migration_rx: Option<oneshot::Receiver<MigrationTaskResult>>,
    /// 進行中の移行タスク (run の終了時に打ち切る)
    migration_task: Option<tokio::task::JoinHandle<()>>,
    /// request 単位移行のイベント送信側
    request_migration_tx: mpsc::Sender<RequestMigrationEvent>,
    /// request 単位移行のイベント受信側
    request_migration_rx: mpsc::Receiver<RequestMigrationEvent>,
    /// 進行中の request 単位移行の side session のタスク (run の終了時に打ち切る)
    request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// 移行先 URL ごとの side session
    ///
    /// 同じ移行先 URL を指す複数の PUBLISH は 1 本の side session を共有し、2 本目以降は
    /// slot が持つチャネルへ PUBLISH の再発行を依頼する。
    request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 確立処理中の track (同じ track の移行を二重に開始しないために持つ)
    migrating_tracks: Vec<PublishTrack>,
    /// request 単位移行で side session へ PUBLISH を移した映像 track の送出先
    ///
    /// 移行していない track は `None` であり、main ループが持つ現在の session の handle /
    /// data plane を使う。
    video_publish_target: Option<PublishTarget>,
    /// request 単位移行で side session へ PUBLISH を移した音声 track の送出先
    audio_publish_target: Option<PublishTarget>,
    /// request 単位移行で side session へ PUBLISH を移した catalog track の送出先
    catalog_publish_target: Option<PublishTarget>,
    /// 移行後に旧 session を終了するタスク (run の終了時に打ち切る)
    old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// 短期間に連続する GOAWAY 移行を制限する
    ///
    /// 移行先がまた GOAWAY を返す構成での再接続ストームを防ぐ。
    migration_limiter: MigrationLimiter,
    /// WebTransport セッションの drain 状態の購読 (QUIC 直接接続と QMux では `None`)
    wt_session_state_rx: Option<watch::Receiver<WtSessionState>>,
}

/// 100 ms 周期のループ tick を作る
fn new_tick_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// カタログの送り直しの interval を作る
///
/// 開始直後の 1 回は送信済みなので、1 間隔ぶん待ってから始める。
fn new_catalog_republish_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + CATALOG_REPUBLISH_INTERVAL,
        CATALOG_REPUBLISH_INTERVAL,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

impl PublisherLoopState {
    /// データループが書き換える状態を初期化する
    ///
    /// `locmaf_track_defaults` / `locmaf_audio_track_defaults` は CMAF 入力を配信するときの
    /// 再構成既定値である。`--input-cmaf` / `--input-cmaf-audio` を使わない場合は `None` に
    /// なり、それぞれの LOCMAF の状態を持たない。
    fn new(
        client: &MoqtClient,
        gop_duration_ms: u32,
        cache_duration_ms: u64,
        locmaf_track_defaults: Option<LocmafTrackDefaults>,
        locmaf_audio_track_defaults: Option<LocmafTrackDefaults>,
    ) -> Result<Self> {
        // request stream の GOAWAY で別 URL の session へ PUBLISH を移す side session から
        // イベントを受け取るチャネル。送信側 (`request_migration_tx`) は main ループが保持し
        // 続けるため、受信は常に待てる
        let (request_migration_tx, request_migration_rx) =
            mpsc::channel::<RequestMigrationEvent>(REQUEST_MIGRATION_EVENT_CHANNEL_SIZE);

        Ok(Self {
            handle: client.handle(),
            start: Instant::now(),
            video_group_id: group_id::allocate_initial_group_id()?,
            started_video_group_id: None,
            audio_group_id: group_id::allocate_initial_group_id()?,
            audio_frame_count: 0,
            current_video_writer: None,
            locmaf_group_state: locmaf_track_defaults.map(LocmafGroupState::new),
            current_audio_writer: None,
            locmaf_audio_group_state: locmaf_audio_track_defaults.map(LocmafGroupState::new),
            locmaf_audio_grouping: LocmafAudioGrouping::new(),
            video_object_id: 0,
            peer_subscriptions: Vec::new(),
            next_peer_alias: AUDIO_TRACK_ALIAS + 1,
            gop_tracker: GopTracker::new(gop_duration_ms),
            session_ended: false,
            audio_pcm_buf: Vec::new(),
            audio_fade_pending: None,
            audio_fade_next_head: false,
            video_clock: WallClockMapper::new(),
            audio_clock: AudioTimestampClock::new(),
            capture_residuals: CaptureClockResiduals::new(),
            audio_timeline: AudioCaptureTimeline::new(),
            pending_video_timestamps: VecDeque::new(),
            audio_config_sent: false,
            audio_stats_logged_ms: 0,
            audio_publish_catch_up: AudioPublishCatchUp::new(),
            audio_catch_up_logged_dropped_frames: 0,
            media_cache: MediaCache::new(cache_duration_ms),
            tick_interval: new_tick_interval(),
            catalog_republish_interval: new_catalog_republish_interval(),
            migration_rx: None,
            migration_task: None,
            request_migration_tx,
            request_migration_rx,
            request_migration_tasks: Vec::new(),
            request_migration_sessions: HashMap::new(),
            migrating_tracks: Vec::new(),
            video_publish_target: None,
            audio_publish_target: None,
            catalog_publish_target: None,
            old_session_closers: Vec::new(),
            migration_limiter: MigrationLimiter::new(
                MIGRATION_LIMIT_WINDOW,
                MAX_MIGRATIONS_PER_WINDOW,
            ),
            wt_session_state_rx: client.wt_session_state(),
        })
    }
}

/// `run` がセットアップ結果を保持し、データループと終了処理へ引き回す状態
///
/// 各セットアップ関数が返した値をまとめて所有する。参照だけを要求する
/// [`PublisherPipelineState`] は [`PublisherSetup::pipeline_state`] が組み立てる。
struct PublisherSetup {
    /// データループが書き換える状態
    loop_state: PublisherLoopState,
    /// 起動済みの入力タスク
    input_tasks: StartedInputTasks,
    /// カタログの公開状態と組み立て入力
    catalog: CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    cmaf: Option<CmafPublishState>,
    /// 準備済みのエンコーダ
    encoders: PreparedEncoders,
    /// 接続済みの session と namespace
    connected: ConnectedPublisher,
    /// 実行設定
    config: Config,
    /// タスクメトリクスの監視
    task_monitor: tokio_metrics::TaskMonitor,
    /// シャットダウンの監視
    shutdown_monitor: tokio_utils::ShutdownMonitor,
}

impl PublisherSetup {
    /// セットアップ結果をまとめ、データループの初期状態を用意する
    #[expect(
        clippy::too_many_arguments,
        reason = "起動時に準備した入力・エンコーダ・カタログ・接続を 1 箇所へ引き渡すため"
    )]
    fn new(
        config: Config,
        task_monitor: tokio_metrics::TaskMonitor,
        shutdown_monitor: tokio_utils::ShutdownMonitor,
        connected: ConnectedPublisher,
        encoders: PreparedEncoders,
        catalog: CatalogState,
        cmaf: Option<CmafPublishState>,
        input_tasks: StartedInputTasks,
        locmaf_track_defaults: Option<LocmafTrackDefaults>,
        locmaf_audio_track_defaults: Option<LocmafTrackDefaults>,
    ) -> Result<Self> {
        let loop_state = PublisherLoopState::new(
            &connected.session.client,
            config.gop_duration_ms,
            config.cache_duration_ms,
            locmaf_track_defaults,
            locmaf_audio_track_defaults,
        )?;
        // フィールドの宣言順は drop 順でもある。元のローカル変数と同じく、データループの
        // 状態、入力タスク、session の順に後始末される並びにしている
        let setup = Self {
            loop_state,
            input_tasks,
            catalog,
            cmaf,
            encoders,
            connected,
            config,
            task_monitor,
            shutdown_monitor,
        };
        tracing::info!(
            "Starting publish loop (video={}, audio={}, video_delivery=subgroup, audio_delivery={}, cache_duration={}ms)",
            setup.config.video_enabled,
            setup.config.audio_enabled,
            if setup.config.audio_datagram {
                "datagram"
            } else {
                "subgroup"
            },
            setup.loop_state.media_cache.duration_ms(),
        );
        Ok(setup)
    }

    /// データループへ渡す参照だけの状態を組み立てる
    fn pipeline_state(&mut self) -> PublisherPipelineState<'_> {
        PublisherPipelineState {
            task_monitor: &mut self.task_monitor,
            shutdown_monitor: &mut self.shutdown_monitor,
            config: &mut self.config,
            namespace: &mut self.connected.namespace,
            video_encoder: &mut self.encoders.video.encoder,
            video_timescale: &mut self.encoders.video.timescale,
            reencode_video_timescale: &mut self.encoders.video.reencode_timescale,
            audio_encoder: &mut self.encoders.audio.encoder,
            audio_publish_catch_up: &mut self.loop_state.audio_publish_catch_up,
            audio_catch_up_logged_dropped_frames: &mut self
                .loop_state
                .audio_catch_up_logged_dropped_frames,
            audio_samples_per_frame: &mut self.encoders.audio.samples_per_frame,
            audio_timescale: &mut self.encoders.audio.timescale,
            audio_config: &mut self.encoders.audio.config_bytes,
            handle: &mut self.loop_state.handle,
            catalog: &mut self.catalog,
            cmaf: &mut self.cmaf,
            video_input_rx: &mut self.input_tasks.video_input_rx,
            audio_input_rx: &mut self.input_tasks.audio_input_rx,
            start: &mut self.loop_state.start,
            video_group_id: &mut self.loop_state.video_group_id,
            started_video_group_id: &mut self.loop_state.started_video_group_id,
            audio_group_id: &mut self.loop_state.audio_group_id,
            audio_frame_count: &mut self.loop_state.audio_frame_count,
            current_video_writer: &mut self.loop_state.current_video_writer,
            locmaf_group_state: &mut self.loop_state.locmaf_group_state,
            current_audio_writer: &mut self.loop_state.current_audio_writer,
            locmaf_audio_group_state: &mut self.loop_state.locmaf_audio_group_state,
            locmaf_audio_grouping: &mut self.loop_state.locmaf_audio_grouping,
            video_object_id: &mut self.loop_state.video_object_id,
            peer_subscriptions: &mut self.loop_state.peer_subscriptions,
            next_peer_alias: &mut self.loop_state.next_peer_alias,
            gop_tracker: &mut self.loop_state.gop_tracker,
            session_ended: &mut self.loop_state.session_ended,
            audio_pcm_buf: &mut self.loop_state.audio_pcm_buf,
            audio_fade_pending: &mut self.loop_state.audio_fade_pending,
            audio_fade_next_head: &mut self.loop_state.audio_fade_next_head,
            video_clock: &mut self.loop_state.video_clock,
            audio_clock: &mut self.loop_state.audio_clock,
            capture_residuals: &mut self.loop_state.capture_residuals,
            audio_timeline: &mut self.loop_state.audio_timeline,
            pending_video_timestamps: &mut self.loop_state.pending_video_timestamps,
            audio_config_sent: &mut self.loop_state.audio_config_sent,
            audio_stats_logged_ms: &mut self.loop_state.audio_stats_logged_ms,
            media_cache: &mut self.loop_state.media_cache,
            tick_interval: &mut self.loop_state.tick_interval,
            catalog_republish_interval: &mut self.loop_state.catalog_republish_interval,
            migration_rx: &mut self.loop_state.migration_rx,
            migration_task: &mut self.loop_state.migration_task,
            request_migration_tx: &mut self.loop_state.request_migration_tx,
            request_migration_rx: &mut self.loop_state.request_migration_rx,
            request_migration_tasks: &mut self.loop_state.request_migration_tasks,
            request_migration_sessions: &mut self.loop_state.request_migration_sessions,
            migrating_tracks: &mut self.loop_state.migrating_tracks,
            video_publish_target: &mut self.loop_state.video_publish_target,
            audio_publish_target: &mut self.loop_state.audio_publish_target,
            catalog_publish_target: &mut self.loop_state.catalog_publish_target,
            old_session_closers: &mut self.loop_state.old_session_closers,
            migration_limiter: &mut self.loop_state.migration_limiter,
            wt_session_state_rx: &mut self.loop_state.wt_session_state_rx,
            client: &mut self.connected.session.client,
            data_plane: &mut self.connected.session.data_plane,
            video_request_id: &mut self.connected.session.video_request_id,
            audio_request_id: &mut self.connected.session.audio_request_id,
            catalog_request_id: &mut self.connected.session.catalog_request_id,
        }
    }

    /// 終了処理へ渡す参照だけの状態を組み立てる
    fn finish_context(&mut self) -> PublishFinishContext<'_> {
        PublishFinishContext {
            migration_task: &mut self.loop_state.migration_task,
            old_session_closers: &mut self.loop_state.old_session_closers,
            mp4_source: &mut self.input_tasks.mp4_source,
            reencode_source: &mut self.input_tasks.reencode_source,
            cmaf_source: &mut self.input_tasks.cmaf_source,
            cmaf_audio_source: &mut self.input_tasks.cmaf_audio_source,
            current_video_writer: &mut self.loop_state.current_video_writer,
            current_audio_writer: &mut self.loop_state.current_audio_writer,
            video_request_id: self.connected.session.video_request_id,
            client: &mut self.connected.session.client,
            video_publish_target: &self.loop_state.video_publish_target,
            session_ended: self.loop_state.session_ended,
            audio_request_id: self.connected.session.audio_request_id,
            audio_publish_target: &self.loop_state.audio_publish_target,
            catalog_publish_target: &self.loop_state.catalog_publish_target,
            catalog_request_id: self.connected.session.catalog_request_id,
            peer_subscriptions: &mut self.loop_state.peer_subscriptions,
            request_migration_tasks: &mut self.loop_state.request_migration_tasks,
            request_migration_sessions: &mut self.loop_state.request_migration_sessions,
        }
    }
}

/// `--clear-key` と他の設定の整合を検査する
///
/// `--clear-key` はライブ入力から組み立てる LOCMAF だけを暗号化する。CLI でも同じ検査を
/// するが、[`Config`] を直接組み立てる利用者もいるため、パイプラインでも検査する。
///
/// 映像の subsample 暗号化に対応するコーデックの gate はここに集約する。
/// `--input-mp4` のパススルーは入力ファイルの sample entry でコーデックが決まるが、MP4 の
/// 読み込みが AV1 / H.264 / H.265 以外を拒否するため、ここでは扱わない。
///
/// # Errors
///
/// packaging が LOCMAF でない、またはエンコーダ経路で映像の subsample 暗号化に対応しない
/// コーデックを選んだ場合にエラーになる。
fn validate_clear_key_config(config: &Config) -> Result<()> {
    if config.clear_key.is_none() {
        return Ok(());
    }
    if config.packaging != Packaging::Locmaf {
        // `--input-cmaf` / `--input-cmaf-audio` は入力の暗号化をそのまま配信するため、
        // `--packaging locmaf` を足しても `--clear-key` とは併用できない。追加の指定で
        // 解決できると誤解させないよう、メッセージで示す
        return Err(Error::Other(
            "--clear-key encrypts the live LOCMAF output and requires locmaf packaging; it cannot be used with --input-cmaf or --input-cmaf-audio, which pass the input encryption through"
                .to_string(),
        ));
    }
    // 映像の subsample 暗号化に対応しないコーデックで暗号化を始めると、sample entry と
    // カタログだけが保護を宣言してサンプルは平文のままになる。エンコーダ経路のコーデックは
    // 起動時に決まるため、ここで拒否する
    if config.video_enabled
        && config.input_mp4.is_none()
        && matches!(config.video_codec, VideoCodec::Vp8)
    {
        return Err(Error::Other(
            "--clear-key does not support VP8 video; specify --video-codec av1, h264, h265, or vp9, or use --no-video"
                .to_string(),
        ));
    }
    Ok(())
}

pub async fn run(
    mut config: Config,
    task_monitor: tokio_metrics::TaskMonitor,
    shutdown_monitor: tokio_utils::ShutdownMonitor,
) -> Result<()> {
    // `--clear-key` と packaging / コーデックの整合は、ファイルを開く前に確かめる
    validate_clear_key_config(&config)?;
    // MP4 / CMAF パススルーは接続前にファイルを読み込んで検証する
    // (不正な入力を relay の接続可否に依存せず報告するため)
    let inputs = prepare_inputs(&mut config)?;
    // CMAF 入力の再構成既定値は、入力タスクへ渡す前に控える。データループは
    // ここから track ごとの `LocmafGroupState` を組み立てる
    let locmaf_track_defaults = inputs
        .cmaf_reader
        .as_ref()
        .map(|reader| reader.track_defaults().clone());
    let locmaf_audio_track_defaults = inputs
        .cmaf_audio_reader
        .as_ref()
        .map(|reader| reader.track_defaults().clone());
    // 1. 接続を確立し、namespace を準備して PUBLISH を張る
    let mut connected = connect_and_publish(&config, &task_monitor).await?;

    // 4. エンコーダを準備する。catalog の codec 文字列を encoder から取得する
    let video = prepare_video_encoder(&config, &inputs)?;

    let audio = prepare_audio_encoder(&config, &inputs)?;

    // 5. MSF カタログを準備する。cmaf は最初の sample が届くまで確定できないため、
    // 組み立て入力だけを用意してループへ渡し、確定はループの中で行う
    let catalog_tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)?;
    let catalog_context = prepare_catalog_context(&config, &mut connected, catalog_tracks);
    let catalog = if is_deferred_packaging(config.packaging) {
        CatalogState::deferred(catalog_context)
    } else {
        prepare_catalog(&config, &mut connected, catalog_context).await?
    };
    let cmaf = CmafPublishState::new(&config, &inputs, &video, &audio)?;

    // 6. 映像 / 音声入力を起動する
    //
    // 実マイクのキャプチャは、実行中のセッションを表すガードが AudioCapture を借用するため、
    // AudioCapture とガードを別々のローカル変数として保持する。宣言と逆順に drop されるので、
    // キャプチャを止めるガードの drop が AudioCapture の drop より先に起きる。
    let mut audio_capture = None;
    let (input_tasks, _audio_capture_session) =
        start_input_tasks(&config, inputs, &mut audio_capture)?;

    // 7. データループと終了処理へ引き回す状態をまとめる
    let mut setup = PublisherSetup::new(
        config,
        task_monitor,
        shutdown_monitor,
        connected,
        PreparedEncoders { video, audio },
        catalog,
        cmaf,
        input_tasks,
        locmaf_track_defaults,
        locmaf_audio_track_defaults,
    )?;
    run_publisher_loop(setup.pipeline_state()).await?;
    finish_publisher(setup.finish_context()).await
}

/// GOAWAY ごとに publisher が取る動作
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY) の
/// 適用範囲と New Session URI から決まる。draft 由来の規則であり将来の draft 改版で
/// 変わる可能性がある。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoawayAction {
    /// control stream の GOAWAY。session 全体をバックグラウンドで移行する
    MigrateSession,
    /// request stream の GOAWAY だが、New Session URI が現在の URL と同じである
    ///
    /// 当該 PUBLISH を現在の session で再発行する。
    RepublishRequest(u64),
    /// request stream の GOAWAY で、New Session URI が別の URL を指している
    ///
    /// 当該 PUBLISH だけを専用タスクが確立した side session で再発行する。同じ移行先 URL を
    /// 指す複数の PUBLISH は 1 本の side session を共有する。
    MigrateRequest(u64),
}

/// GOAWAY の適用範囲と New Session URI から publisher の動作を決める
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): "Upon receiving a GOAWAY on a request stream,
/// the endpoint SHOULD re-issue that specific request on a session at the specified URI (or
/// the current session if no URI is provided), and close the old request stream using the
/// appropriate mechanism"。New Session URI が空か現在の URL と同じなら現在の session で
/// 再発行し、別の URL なら side session を確立して移行する。draft 由来の規則であり将来の
/// draft 改版で変わる可能性がある。
fn goaway_action(scope: MigrationScope, same_session: bool) -> GoawayAction {
    match scope {
        MigrationScope::Session => GoawayAction::MigrateSession,
        MigrationScope::Request(request_id) => {
            if same_session {
                GoawayAction::RepublishRequest(request_id)
            } else {
                GoawayAction::MigrateRequest(request_id)
            }
        }
    }
}

/// publisher が PUBLISH している track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishTrack {
    /// 映像トラック
    Video,
    /// 音声トラック
    Audio,
    /// MSF カタログトラック
    Catalog,
    /// この publisher の PUBLISH ではない (配信していない track など)
    Unknown,
}

/// request id がどの PUBLISH に対応するかを返す
///
/// GOAWAY は送信済みの PUBLISH の request id で通知されるため、再発行する track をこの
/// 対応で決める。request id は session 内で一意であり、映像 / 音声 / カタログの PUBLISH が
/// 同じ id を持つことはない。
///
/// 渡す request id は **main session のもの**でなければならない。request 単位移行で
/// side session へ PUBLISH を移した track は main ループが持つ `*_request_id` が side
/// session のものに差し替わっているため、GOAWAY の照合には
/// [`publish_track_for_main_goaway`] を使う。
fn publish_track_for_request(
    request_id: u64,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    catalog_request_id: u64,
) -> PublishTrack {
    if video_request_id == Some(request_id) {
        PublishTrack::Video
    } else if audio_request_id == Some(request_id) {
        PublishTrack::Audio
    } else if catalog_request_id == request_id {
        PublishTrack::Catalog
    } else {
        PublishTrack::Unknown
    }
}

/// main session の GOAWAY の request id から track を引く
///
/// request 単位移行で side session へ PUBLISH を移した track は、main ループが持つ
/// `*_request_id` が side session の id に差し替わっている。main session の GOAWAY は
/// 移行前の request id で届くため、移行済みの track は [`PublishTarget::old_request_id`]
/// で照合し、移行していない track は `*_request_id` (そのまま main session の id) で
/// 照合する。side session の request id は session ごとに 0 から採番されるため、未移行の
/// track の request id と数値が一致しうる。この区別をしないと、未移行の track の GOAWAY
/// を移行済みの別 track のものと取り違える。
fn publish_track_for_main_goaway(
    request_id: u64,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    catalog_request_id: u64,
    video_old_request_id: Option<u64>,
    audio_old_request_id: Option<u64>,
    catalog_old_request_id: Option<u64>,
) -> PublishTrack {
    publish_track_for_request(
        request_id,
        video_old_request_id.or(video_request_id),
        audio_old_request_id.or(audio_request_id),
        catalog_old_request_id.unwrap_or(catalog_request_id),
    )
}

/// track の固定 Track Alias を返す
///
/// 同じ track は session を移しても同じ Track Alias を使い続ける (§3.1.3 (Track Alias))。
/// `PublishTrack::Unknown` は PUBLISH を持たないため alias も無い。
fn track_alias(kind: PublishTrack) -> Option<u64> {
    match kind {
        PublishTrack::Video => Some(VIDEO_TRACK_ALIAS),
        PublishTrack::Audio => Some(AUDIO_TRACK_ALIAS),
        PublishTrack::Catalog => Some(CATALOG_TRACK_ALIAS),
        PublishTrack::Unknown => None,
    }
}

/// track が request 単位移行で side session へ PUBLISH を移しているか
///
/// 移行した track は main ループが持つ request id が side session のものになっており、
/// 旧 session の request id とは対応しない。main session の GOAWAY を照合するときは
/// [`publish_track_for_main_goaway`] が [`PublishTarget::old_request_id`] で旧 id を引く
/// ため、この判定で移行済みの track を対象から外す。
fn track_migrated(
    kind: PublishTrack,
    video_migrated: bool,
    audio_migrated: bool,
    catalog_migrated: bool,
) -> bool {
    match kind {
        PublishTrack::Video => video_migrated,
        PublishTrack::Audio => audio_migrated,
        PublishTrack::Catalog => catalog_migrated,
        PublishTrack::Unknown => false,
    }
}

/// 同じ side session を共有する移行先 URL のキーを作る
///
/// 1 本の side session を共有できるのは、接続先が同じ URL の PUBLISH だけである。
/// [`shiguredo_moqt::moqt_uri::same_session_url`] と同じく authority、path、fragment で識別する。
/// fragment まで含めるのは、MSF fragment が track の namespace と認可トークン (cat) を
/// 変えうるためである。path は空か `/` で始まるため、authority との境界は曖昧にならない。
///
/// この文字列はログに出さない。fragment には認可トークンが含まれうるためである。
fn side_session_key(url: &ServerUrl) -> String {
    use std::hash::{Hash, Hasher};

    fn hash(value: &str) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    // userinfo は同一性に使わない (認可情報であり、接続先の識別には authority の host / port で足りる)
    let authority = url.authority.rsplit('@').next().unwrap_or(&url.authority);
    let (path, query) = match url.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url.path.as_str(), None),
    };
    let (fragment_type, fragment_value) = match &url.fragment {
        Some(fragment) => (fragment.fragment_type.as_str(), fragment.value.as_str()),
        None => ("", ""),
    };
    let query_state = if query.is_some() { "q1" } else { "q0" };
    format!(
        "{}{}#{query_state}{:016x}#{}:{}",
        authority,
        path,
        hash(query.unwrap_or("")),
        hash(fragment_type),
        hash(fragment_value),
    )
}

/// side session の URL をログ表示用に整形する
///
/// query と fragment は実値ではなくハッシュを出し、authority の userinfo を除く。
/// 認可トークンを含み得る実値をログへ出さないための表示用関数であり、
/// 同一性のキーには [`side_session_key`] を使う。
fn side_session_url_display(url: &ServerUrl) -> String {
    use std::hash::{Hash, Hasher};

    fn hash(value: &str) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    let authority = url.authority.rsplit('@').next().unwrap_or(&url.authority);
    let (path, query) = match url.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url.path.as_str(), None),
    };
    let (fragment_type, fragment_value) = match &url.fragment {
        Some(fragment) => (fragment.fragment_type.as_str(), fragment.value.as_str()),
        None => ("", ""),
    };
    let fragment = format!("{}:{}", hash(fragment_type), hash(fragment_value));
    match query {
        Some(query) => format!(
            "moqt://{authority}{path}?query={:016x}#{fragment}",
            hash(query)
        ),
        None => format!("moqt://{authority}{path}#{fragment}"),
    }
}

/// PUBLISH した track の Object を送る session のハンドル一式
///
/// request stream の GOAWAY で別 URL の session へ PUBLISH を移した track は、main ループが
/// 持つ session ではなく side session の handle / data plane で Object を送る。移行していない
/// track は `None` であり、main ループが持つ handle / data plane を使う。
struct PublishTarget {
    /// 移行前の main session の request id
    ///
    /// main ループが持つ `*_request_id` は移行後に side session の id へ差し替わる。
    /// main session の GOAWAY を照合するときはこの id を使う
    /// ([`publish_track_for_main_goaway`])。
    old_request_id: u64,
    /// side session でストリームを開くハンドル
    handle: StreamHandle,
    /// side session の Session を駆動するハンドル
    data_plane: DataPlaneHandle,
}

/// track の Object を送る handle と data plane を選ぶ
///
/// side session へ移行した track (`Some`) はその session のものを、移行していない track は
/// main ループが持つ現在の session のものを返す。
fn publish_sink<'a>(
    migrated: Option<&'a PublishTarget>,
    handle: &'a StreamHandle,
    data_plane: &'a DataPlaneHandle,
) -> (&'a StreamHandle, &'a DataPlaneHandle) {
    match migrated {
        Some(target) => (&target.handle, &target.data_plane),
        None => (handle, data_plane),
    }
}

/// track の Object を送るときの購読の Start Location を返す
///
/// request 単位移行で side session へ移した track は、side session の購読状態を main ループ
/// から観測できない。移行直後の PUBLISH はフィルタ無しで確立しており、side session の
/// `MoqtClient` を所有するタスクだけが REQUEST_UPDATE を処理するため、ここでは `None`
/// (Location Filter 無し) を返す。`None` は省略した Object を配送対象とみなすため、writer の
/// 終端は RESET 側に倒れる (安全側)。
fn publish_start_location(
    client: &MoqtClient,
    migrated: Option<&PublishTarget>,
    request_id: u64,
) -> Option<Location> {
    if migrated.is_some() {
        None
    } else {
        client.subscription_filter_start(request_id)
    }
}

/// カタログの Object を送る session と、送信時点の購読の Start Location
///
/// カタログは受信 SUBSCRIBE の購読にも同じ Object を送るため、PUBLISH の送出先と受信
/// SUBSCRIBE の送出先が異なりうる (前者だけが side session へ移行しうる)。
struct CatalogSink<'a> {
    /// ストリームを開くハンドル
    handle: &'a StreamHandle,
    /// Session を駆動するハンドル
    data_plane: &'a DataPlaneHandle,
    /// 送信時点の購読の Start Location (`None` は Location Filter 無し)
    start_location: Option<Location>,
}

/// カタログの Object を送る session を選ぶ
///
/// `migrated` が `Some` なら side session の handle / data plane を使う
/// ([`publish_sink`] と同じ規則)。Start Location は [`publish_start_location`] で決める。
fn catalog_sink<'a>(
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

/// 移行タスクが確立した新しい session
struct MigratedSession {
    /// 移行先として使った URL (切替時に `config.url` へ反映する)
    url: ServerUrl,
    /// 確立済みの publisher session
    session: PublisherSession,
}

/// バックグラウンド移行タスクの結果
///
/// 失敗の理由は main ループがログに出すだけであるため、`Error` を task 境界へ持ち出さず
/// 表示文字列で運ぶ (oneshot で送る型を `Send` に保つ)。
type MigrationTaskResult = std::result::Result<MigratedSession, String>;

/// バックグラウンドで publisher session を移行する
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §7.7.1 (Graceful
/// Publisher Relay Switchover): 新しい session の確立と PUBLISH の再発行はバックグラウンドで
/// 行い、その間も呼び出し側は旧 session で Object を送り続ける。期限 (GOAWAY の Timeout) を
/// 過ぎたら移行を打ち切る。draft 由来の規則であり将来の draft 改版で変わる可能性がある。
async fn migrate_publisher_session(
    config: Config,
    namespace: TrackNamespace,
    target_url: ServerUrl,
    deadline: MigrationDeadline,
    task_monitor: tokio_metrics::TaskMonitor,
) -> MigrationTaskResult {
    match establish_publisher_session_with_retry(
        &config,
        &target_url,
        &namespace,
        &task_monitor,
        deadline,
    )
    .await
    {
        Ok(session) => {
            tracing::info!(
                "Established the new session for migration: authority={}",
                target_url.authority
            );
            Ok(MigratedSession {
                url: target_url,
                session,
            })
        }
        Err(e) => {
            tracing::warn!("Failed to establish the new session for migration: {e}");
            Err(e.to_string())
        }
    }
}

/// 移行タスクを起動し、JoinHandle と結果を受け取る oneshot を返す
///
/// 移行タスクは新しい session を確立して PUBLISH を張り、結果を oneshot で main ループへ返す。
/// main ループは結果を受け取るまで旧 session で配信を続ける (§7.7.1)。
/// JoinHandle は run の終了時に打ち切るために呼び出し側が保持する
/// ([`std::mem::drop`] すると detach され、移行先 session が close されないまま残る)。
fn spawn_migration_task(
    config: Config,
    namespace: TrackNamespace,
    target_url: ServerUrl,
    deadline: MigrationDeadline,
    task_monitor: tokio_metrics::TaskMonitor,
) -> (
    tokio::task::JoinHandle<()>,
    oneshot::Receiver<MigrationTaskResult>,
) {
    let (tx, rx) = oneshot::channel();
    // 移行タスクのメトリクスも同じモニタで集計する
    let monitor = task_monitor.clone();
    let handle = tokio::spawn(monitor.instrument(async move {
        let result =
            migrate_publisher_session(config, namespace, target_url, deadline, task_monitor).await;
        // main ループが既に終了している場合 (移行結果はもう誰も読まない) だけ失敗する
        if tx.send(result).is_err() {
            tracing::debug!("Dropping the migration result");
        }
    }));
    (handle, rx)
}

/// 移行後の旧 session を終了するタスクを起動する
///
/// 旧 session の PUBLISH に PUBLISH_DONE を送り、NO_ERROR で閉じる
/// (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.9 (PUBLISH_DONE))。
/// GOAWAY の Timeout は待たない。待つと main ループを塞ぐためである。戻り値の JoinHandle は
/// run の終了時に打ち切るために呼び出し側が保持する (detach すると run 終了後も旧 session の
/// close が残る)。
fn spawn_old_session_close(
    task_monitor: &tokio_metrics::TaskMonitor,
    old_client: MoqtClient,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    catalog_request_id: Option<u64>,
    peer_request_ids: Vec<u64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(task_monitor.clone().instrument(async move {
        shutdown_old_session(
            old_client,
            video_request_id,
            audio_request_id,
            catalog_request_id,
            peer_request_ids,
        )
        .await;
    }))
}

/// 移行後の旧 session を終了する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) / §6.6.1 (Graceful Session Migration):
/// 旧 session の PUBLISH に PUBLISH_DONE を送り、open 中の outgoing stream が無い状態で
/// NO_ERROR で閉じる。呼び出し側はこの関数を呼ぶ前に映像の subgroup stream を終端している。
/// GOAWAY の Timeout 分は待たない (移行に要した時間は GOAWAY の期限 (絶対時刻) から既に
/// 差し引かれている)。close は main ループを止めないよう別タスクで行う。
async fn shutdown_old_session(
    mut client: MoqtClient,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    catalog_request_id: Option<u64>,
    peer_request_ids: Vec<u64>,
) {
    // PUBLISH した track を PUBLISH_DONE で終端する。映像の subgroup stream は呼び出し側が
    // 終端済みであり、全 outgoing stream が閉じているため PUBLISH_DONE を送れる (§9.9)。
    // 受信 SUBSCRIBE で確立した購読にも PUBLISH_DONE を送る
    // (draft-ietf-moq-transport-23 §6.4.2.2 の MUST)
    let mut pairs: Vec<(&str, Option<u64>)> = vec![
        ("video", video_request_id),
        ("audio", audio_request_id),
        ("catalog", catalog_request_id),
    ];
    for request_id in peer_request_ids {
        pairs.push(("peer subscribe", Some(request_id)));
    }
    for (track, request_id) in pairs {
        let Some(request_id) = request_id else {
            continue;
        };
        if let Err(e) = client
            .send_publish_done(request_id, PUBLISH_DONE_GOING_AWAY, "")
            .await
        {
            tracing::debug!(
                "Failed to send PUBLISH_DONE for the {track} track on the old session: {e}"
            );
        }
    }
    // draft-ietf-moq-transport-23 §6.6.1: 新しい session へ移行したため旧 session は
    // NO_ERROR で閉じる。GOAWAY を送った peer もこの close で drain を終えられる
    if let Err(e) = client.close(0, "").await {
        tracing::debug!("Failed to close the old session after migration: {e}");
    }
}

/// バックグラウンド移行タスクの完了を待つ
///
/// 移行していないとき (`None`) は永久に pending にして select の分岐を実質無効にする。
async fn wait_migration_result(
    receiver: &mut Option<oneshot::Receiver<MigrationTaskResult>>,
) -> Option<MigrationTaskResult> {
    let Some(receiver) = receiver.as_mut() else {
        std::future::pending::<()>().await;
        return None;
    };
    // 送信側が結果を送らずに終了した (移行タスクのパニックなど) 場合も失敗として扱う
    Some(match receiver.await {
        Ok(result) => result,
        Err(e) => Err(e.to_string()),
    })
}

/// WebTransport セッション状態の変化を待つ
///
/// `None` (QUIC 直接接続 / QMux) は drain の通知が無いため永久に pending にして分岐を
/// 実質無効にする。送信側が消えた場合も `None` を返し、呼び出し側は通常の終了経路に任せる。
async fn wait_wt_session_change(
    receiver: &mut Option<watch::Receiver<WtSessionState>>,
) -> Option<WtSessionState> {
    let Some(receiver) = receiver.as_mut() else {
        std::future::pending::<()>().await;
        return None;
    };
    match receiver.changed().await {
        Ok(()) => Some(*receiver.borrow_and_update()),
        Err(_) => None,
    }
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
async fn republish_catalog_at_group(
    client: &MoqtClient,
    sink: CatalogSink<'_>,
    peer_handle: &StreamHandle,
    peer_data_plane: &DataPlaneHandle,
    catalog_request_id: u64,
    catalog_group: u64,
    catalog_json: &[u8],
    peer_subscriptions: &[PeerSubscription],
) -> CatalogPublishResult {
    let publish = catalog::publish_catalog_object(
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
        let peer_result = catalog::publish_catalog_object(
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
async fn republish_catalog_at_next_group(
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

/// 旧 request を PUBLISH_DONE で終端する (失敗はログのみ)
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream の GOAWAY を受けたら当該 request を
/// 再発行し、旧 request stream を "FIN, stream reset, or PUBLISH_DONE" のいずれかで閉じる。
/// GOAWAY を送った peer は timeout 後に当該 stream を reset するため、ここでの失敗は致命では
/// ない。draft 由来の規則であり将来の draft 改版で変わる可能性がある。
async fn send_publish_done_best_effort(
    client: &mut MoqtClient,
    request_id: u64,
    track: &'static str,
) {
    if let Err(e) = client
        .send_publish_done(request_id, PUBLISH_DONE_GOING_AWAY, "")
        .await
    {
        tracing::debug!(
            "Failed to send PUBLISH_DONE for the {track} request {request_id} on a request-scoped GOAWAY: {e}"
        );
    }
}

/// request stream の GOAWAY で当該 PUBLISH を現在の session で再発行する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream の GOAWAY は、指定 URI (空なら
/// 現在の session) で当該 request を再発行することを求める。ここでは New Session URI が現在の
/// URL と同じ場合を扱い、request id を新しい PUBLISH のものへ差し替える。Track Alias は
/// track ごとに固定であり、同じ track の再 PUBLISH では同じ alias を使い続ける
/// (§3.1.3 (Track Alias))。旧 request は PUBLISH_DONE で終端する。draft 由来の規則であり
/// 将来の draft 改版で変わる可能性がある。
///
/// `kind` は呼び出し側が [`publish_track_for_request`] で解決した track である。request 単位
/// 移行で side session へ移した track は、main ループが持つ request id が side session の
/// ものになっているため、呼び出し側が対象から外してから呼ぶ。
///
/// 戻り値は再発行した track である。カタログは再発行後に Object を送り直す必要があり、
/// 映像は新しい Group を開始する必要があるため、呼び出し側が戻り値を見て続きを行う。
#[expect(
    clippy::too_many_arguments,
    reason = "main ループが持つ PUBLISH ごとの状態をまとめて更新するため"
)]
async fn republish_request_on_current_session(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
    request_id: u64,
    kind: PublishTrack,
    video_request_id: &mut Option<u64>,
    audio_request_id: &mut Option<u64>,
    catalog_request_id: &mut u64,
    current_video_writer: &mut Option<SubgroupWriter>,
    current_audio_writer: &mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &mut Option<LocmafGroupState>,
    gop_tracker: &mut GopTracker,
) -> Result<PublishTrack> {
    match kind {
        PublishTrack::Video => {
            // 新しい PUBLISH の確立を待ってから旧 request を終端する。その間も旧 request の
            // 購読には届き続ける (§7.7.1 の publisher switchover)
            let new_request_id = publish_video_track(client, config, namespace).await?;
            // 旧 request の subgroup stream を先に閉じる。open 中の stream が残っていると
            // PUBLISH_DONE が拒否される (§9.9)
            if let Some(writer) = current_video_writer.take() {
                let start_location =
                    (*video_request_id).and_then(|rid| client.subscription_filter_start(rid));
                if let Err(e) = writer.finish(start_location).await {
                    tracing::debug!(
                        "Failed to finish the outgoing video subgroup stream after a request-scoped GOAWAY: {e}"
                    );
                }
            }
            let previous_request_id = video_request_id.replace(new_request_id);
            // 新しい request では次のキーフレームから新しい Group を開始する。エンコーダ経路は
            // 次のフレームでキーフレームを要求し、切替の空白を 1 GOP より短くする
            gop_tracker.request_new_group();
            if let Some(previous_request_id) = previous_request_id {
                send_publish_done_best_effort(client, previous_request_id, "video").await;
            }
        }
        PublishTrack::Audio => {
            let new_request_id = publish_audio_track(client, config, namespace).await?;
            // 旧 request の subgroup stream を先に閉じる。open 中の stream が残っていると
            // PUBLISH_DONE が拒否される (§9.9)。LOCMAF の音声は次の group の先頭から
            // 開き直すため、参照状態も捨てる
            if let Some(writer) = current_audio_writer.take() {
                let start_location =
                    (*audio_request_id).and_then(|rid| client.subscription_filter_start(rid));
                if let Err(e) = writer.finish(start_location).await {
                    tracing::debug!(
                        "Failed to finish the outgoing audio subgroup stream after a request-scoped GOAWAY: {e}"
                    );
                }
                if let Some(state) = locmaf_audio_group_state.as_mut() {
                    state.reset();
                }
            }
            let previous_request_id = audio_request_id.replace(new_request_id);
            if let Some(previous_request_id) = previous_request_id {
                send_publish_done_best_effort(client, previous_request_id, "audio").await;
            }
        }
        PublishTrack::Catalog => {
            let new_request_id = publish_catalog_track(client, namespace).await?;
            let previous_request_id = std::mem::replace(catalog_request_id, new_request_id);
            send_publish_done_best_effort(client, previous_request_id, "catalog").await;
        }
        PublishTrack::Unknown => {
            tracing::warn!(
                "Received a request-scoped GOAWAY for a request that is not a publisher request: request_id={request_id}"
            );
        }
    }
    Ok(kind)
}

/// URL ごとに共有する side session へ送るコマンド
///
/// main ループは移行先 URL ごとに 1 本の side session を確立し、同じ URL を指す複数の
/// PUBLISH の移行要求をこのコマンドでまとめて送る。[`SideSessionCommand::Publish`] を
/// 受けたタスクは、確立済みの side session で PUBLISH を再発行する。
#[derive(Debug, Clone, Copy)]
enum SideSessionCommand {
    /// 移行対象の PUBLISH を side session で再発行する
    Publish {
        /// 移行する track 種別
        kind: PublishTrack,
        /// 旧 session の request id (PUBLISH_DONE による終端は main ループが行う)
        old_request_id: u64,
        /// この PUBLISH の移行期限 (GOAWAY の Timeout から作る)
        deadline: MigrationDeadline,
    },
}

/// 移行先 URL ごとの side session
///
/// 同じ URL を指す複数の PUBLISH は、ここが持つコマンド送信チャネルで 1 本の side
/// session を共有する。main ループは送信に失敗したときと side session の終了を観測した
/// ときに slot を削除する。
struct SideSessionSlot {
    /// side session へ PUBLISH の再発行を依頼するチャネル
    commands: mpsc::Sender<SideSessionCommand>,
}

/// URL ごとに共有する request 移行 side session から main ループへ送るイベント
///
/// side session の確立と PUBLISH の再発行の結果と、side session で観測した session
/// イベントを main ループへ渡す。main ループは `MoqtClient` を 1 つだけ所有するため、
/// 移行対象の PUBLISH は専用タスクが確立した side session で扱う
/// (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "re-issue that specific request on a
/// session at the specified URI"。draft 由来の仕様であり将来変更されうる)。
///
/// 同じ移行先 URL の PUBLISH は 1 本の side session を共有するため、どの side session の
/// イベントかを `url` で識別する。
enum RequestMigrationEvent {
    /// side session の確立と PUBLISH の再発行に成功した
    Migrated {
        /// 移行先の URL (side session を共有する単位)
        url: ServerUrl,
        /// 移行した track 種別
        kind: PublishTrack,
        /// 旧 session の request id (main ループが PUBLISH_DONE で終端する)
        old_request_id: u64,
        /// side session で再発行した PUBLISH の request id
        new_request_id: u64,
        /// 再発行に使った Track Alias (track ごとに固定)
        new_track_alias: u64,
        /// side session の Object 送信用ハンドル
        data_plane: DataPlaneHandle,
        /// side session のストリーム開設用ハンドル
        handle: StreamHandle,
    },
    /// 1 本の PUBLISH の再発行失敗 (期限切れ・接続失敗・再発行の失敗)
    ///
    /// session 全体の終了 ([`Self::Ended`]) と区別する。
    Failed {
        /// 移行先の URL (side session を共有する単位)
        url: ServerUrl,
        /// 移行できなかった track 種別
        kind: PublishTrack,
        /// 移行できなかった旧 session の request id
        old_request_id: u64,
        /// ログに出す失敗の説明
        reason: String,
    },
    /// side session で観測した session イベント (PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close)
    ///
    /// 1 本の side session は複数の track を扱う。PUBLISH_DONE / REQUEST_ERROR は request id を
    /// 持つためどの track のものか分かるが、session 全体のイベント (GOAWAY / close) は track に
    /// 紐づかない。そのためここでは track 種別を持たない。
    SessionEvent {
        /// イベントの発生元の side session の URL
        url: ServerUrl,
        /// side session で観測したイベント
        event: SessionEvent,
    },
    /// side session が終了した。その session を共有する移行済みの track はもう送れない
    Ended {
        /// 終了した side session の URL
        url: ServerUrl,
    },
}

/// URL ごとに共有する request 移行 side session を確立するための要求
struct RequestMigrationRequest {
    /// 移行先の URL (GOAWAY の New Session URI)
    url: ServerUrl,
    /// 接続と PUBLISH に使う設定 (main ループの設定を複製する)
    config: Config,
    /// 送信する namespace
    namespace: TrackNamespace,
}

/// side session タスクの `tokio::select!` が返す「何が起きたか」
///
/// `MoqtClient` はタスクが 1 つだけ所有するため、`select!` の腕では `client` を借用する
/// future だけを待ち、結果を受けて `client` を使う処理は `select!` の外で行う。その
/// 受け渡しに使う。腕ごとに完了した事実だけを持ち、判定は select の後で行う。
enum SideSessionStep {
    /// `MoqtClient::next_event` の結果
    Event(std::result::Result<Option<ClientEvent>, TransportError>),
    /// side session が data stream を受理した結果
    Accepted(std::result::Result<Option<transport::RecvStream>, TransportError>),
    /// main ループからの PUBLISH 再発行要求 (チャネルが閉じたら `None`)
    Command(Option<SideSessionCommand>),
    /// 100 ms 周期の tick
    Tick,
}

/// URL ごとに共有する request 移行 side session を起動する
///
/// タスクは移行に成功した後も side session の受信を続け、同じ URL を指す 2 本目以降の
/// PUBLISH をコマンドで受け取って同じ session で再発行する。main ループは JoinHandle を
/// 保持し、run の終了時と session 全体の移行成功時に abort する (session 全体の移行が
/// 成功したときは、移行先の session が全 track を張り直すため abort する)。イベントは
/// 複数のタスクで共有するチャネルへ送る。
///
/// 戻り値のコマンド送信チャネルは main ループが URL ごとの [`SideSessionSlot`] に保持する。
fn spawn_request_migration(
    task_monitor: &tokio_metrics::TaskMonitor,
    request: RequestMigrationRequest,
    initial: SideSessionCommand,
    events: mpsc::Sender<RequestMigrationEvent>,
) -> (
    tokio::task::JoinHandle<()>,
    mpsc::Sender<SideSessionCommand>,
) {
    let (commands_tx, commands_rx) =
        mpsc::channel::<SideSessionCommand>(REQUEST_MIGRATION_COMMAND_CHANNEL_SIZE);
    let connect_monitor = task_monitor.clone();
    let instrument_monitor = task_monitor.clone();
    let handle = tokio::spawn(instrument_monitor.instrument(async move {
        run_request_migration(request, initial, commands_rx, connect_monitor, events).await;
    }));
    (handle, commands_tx)
}

/// 1 本の PUBLISH の再発行失敗を main ループへ通知する
///
/// main ループが既に終了している場合 (移行結果を読む者がいない) は通知できないが、
/// side session はこのタスクの終了で閉じるため、失敗を捨ててよい。
async fn send_request_migration_failure(
    events: &mpsc::Sender<RequestMigrationEvent>,
    url: &ServerUrl,
    kind: PublishTrack,
    old_request_id: u64,
    reason: String,
) {
    let _ = events
        .send(RequestMigrationEvent::Failed {
            url: url.clone(),
            kind,
            old_request_id,
            reason,
        })
        .await;
}

/// side session で 1 本の PUBLISH を再発行し、成功を main ループへ通知する
///
/// 期限が残っていなければ PUBLISH の応答を待たずに失敗として扱う。期限の途中で応答待ちを
/// 打ち切る場合も、session を放置すると peer が timeout まで資源を保持するため NO_ERROR で
/// 閉じる。1 本の PUBLISH の失敗は session 全体の終了ではないため
/// [`RequestMigrationEvent::Failed`] で報告し、戻り値 `false` で呼び出し側に side session を
/// 終えさせる (失敗した track の PUBLISH はもう送れない)。
async fn reissue_publish_on_side_session(
    client: &mut MoqtClient,
    request: &RequestMigrationRequest,
    events: &mpsc::Sender<RequestMigrationEvent>,
    command: SideSessionCommand,
) -> bool {
    let SideSessionCommand::Publish {
        kind,
        old_request_id,
        deadline,
    } = command;

    let remaining = deadline.remaining();
    if remaining.is_zero() {
        close_session_after_failed_publish(client).await;
        send_request_migration_failure(
            events,
            &request.url,
            kind,
            old_request_id,
            "the migration deadline expired before re-issuing the PUBLISH".to_string(),
        )
        .await;
        return false;
    }
    let published = tokio::time::timeout(remaining, async {
        match kind {
            PublishTrack::Video => {
                publish_video_track(client, &request.config, &request.namespace).await
            }
            PublishTrack::Audio => {
                publish_audio_track(client, &request.config, &request.namespace).await
            }
            PublishTrack::Catalog => publish_catalog_track(client, &request.namespace).await,
            // 移行の対象は PUBLISH した track だけである。main ループは Unknown を
            // 移行に回さないため到達しない
            PublishTrack::Unknown => Err(Error::Other(
                "a request-scoped GOAWAY migration requires a published track".to_string(),
            )),
        }
    })
    .await;
    let new_request_id = match published {
        Ok(Ok(new_request_id)) => new_request_id,
        Ok(Err(e)) => {
            close_session_after_failed_publish(client).await;
            send_request_migration_failure(
                events,
                &request.url,
                kind,
                old_request_id,
                format!("failed to re-issue the PUBLISH on the new session: {e}"),
            )
            .await;
            return false;
        }
        Err(_) => {
            close_session_after_failed_publish(client).await;
            send_request_migration_failure(
                events,
                &request.url,
                kind,
                old_request_id,
                "the PUBLISH re-issue did not complete within the migration deadline".to_string(),
            )
            .await;
            return false;
        }
    };
    let Some(new_track_alias) = track_alias(kind) else {
        // Unknown は上の PUBLISH で Failed になるため到達しない
        close_session_after_failed_publish(client).await;
        send_request_migration_failure(
            events,
            &request.url,
            kind,
            old_request_id,
            "the migrated PUBLISH has no track alias".to_string(),
        )
        .await;
        return false;
    };
    let data_plane = client.data_plane();
    let handle = client.handle();
    tracing::info!(
        "Re-issued the PUBLISH on the request migration side session: authority={}, kind={kind:?}, old_request_id={old_request_id}, new_request_id={new_request_id}, track_alias={new_track_alias}",
        request.url.authority
    );
    events
        .send(RequestMigrationEvent::Migrated {
            url: request.url.clone(),
            kind,
            old_request_id,
            new_request_id,
            new_track_alias,
            data_plane,
            handle,
        })
        .await
        .is_ok()
}

/// URL ごとに共有する request 移行 side session タスクの本体
///
/// 次の順に進む。
///
/// 1. 移行先の session を [`connect_with_retry`] で確立する。接続の設定・期限・指数的な
///    再試行は control GOAWAY の移行 ([`establish_publisher_session_with_retry`]) と同じで
///    ある。期限は最初の PUBLISH の移行期限 (GOAWAY の Timeout) を使う。
/// 2. main ループと同じタイムアウトを設定する。
/// 3. 最初の PUBLISH を再発行する。期限が残っていなければ接続を閉じて失敗にする。
/// 4. 成功を `Migrated` として main ループへ通知し、side session の受信ループを回す。
/// 5. 受信ループでは同じ URL を指す追加の PUBLISH をコマンドで受け取り、同じ session で
///    再発行する。session イベントの転送と 100 ms 周期の tick も行い、peer request は
///    REQUEST_NOT_SUPPORTED で拒否する。この example は side session で peer の要求を
///    処理しない (移行した PUBLISH の購読は relay が管理する)。
///
/// 1 本の PUBLISH の再発行失敗 (`Failed`) と session 全体の終了 (`Ended`) を区別して
/// main ループへ通知する。session が終了した場合は、その session を共有する移行済みの
/// track がすべて送れなくなるため `Ended` を送る。期限 ([`MigrationDeadline`]) は GOAWAY の
/// Timeout から作る。期限内に接続と再発行を終えられなければ `Failed` を送って終了し、
/// main ループは control GOAWAY の移行失敗と同じ終了経路へ進む。移行に成功した後の期限は
/// 旧 session を peer が閉じる時刻であり、side session の寿命ではないため `Failed` にしない。
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は draft 由来の仕様であり、将来変更されうる。
async fn run_request_migration(
    request: RequestMigrationRequest,
    initial: SideSessionCommand,
    mut commands: mpsc::Receiver<SideSessionCommand>,
    task_monitor: tokio_metrics::TaskMonitor,
    events: mpsc::Sender<RequestMigrationEvent>,
) {
    // 1. 移行先の session を確立する
    //
    // 接続の失敗は connect_with_retry が期限内で再試行済みであるため、ここでは再試行しない
    // (同じ設定で失敗し続けるだけになる)。認可トークンの引き継ぎは migration_target が
    // 済ませている (同一 origin のときだけ引き継ぐ)。
    //
    // 期限は最初の PUBLISH のものを使う。同じ URL の 2 本目以降の GOAWAY は、確立済みの
    // session にコマンドとして届くため、ここでの接続期限には影響しない。
    let SideSessionCommand::Publish { deadline, .. } = initial;
    let params = publisher_connect_params(&request.config, &request.url);
    let connected =
        tokio_moq::connect_with_retry(&params, deadline, RetryPolicy::default(), &task_monitor)
            .await;
    let (mut client, mut recv_acceptor) = match connected {
        Ok(connected) => connected,
        Err(e) => {
            // 接続できなかった。この session で移行する最初の PUBLISH を Failed として
            // 報告する。待ち行列に残ったコマンドの track も移行できないが、main ループは
            // Failed を受けてパイプラインを終了するため、個別には報告しない
            let SideSessionCommand::Publish {
                kind,
                old_request_id,
                ..
            } = initial;
            send_request_migration_failure(
                &events,
                &request.url,
                kind,
                old_request_id,
                format!("failed to connect to the migration target: {e}"),
            )
            .await;
            return;
        }
    };
    tracing::info!(
        "Established the request migration side session: authority={}",
        request.url.authority
    );

    // 2. main ループと同じタイムアウトを設定する
    configure_publisher_session(&mut client);

    // 3. 最初の PUBLISH を再発行する
    //
    // 失敗は Failed として報告済みである。session を確立できていても移行先として使え
    // ないため、Ended は送らずにこのタスクを終える
    if !reissue_publish_on_side_session(&mut client, &request, &events, initial).await {
        return;
    }

    // 4. side session の受信ループ
    //
    // tick の周期は main ループと同じ 100 ms にする。`MoqtClient` の tick は session の
    // タイマー (control message timeout / data stream timeout / GOAWAY deadline) を進める
    // ため、ここが止まると side session の進行も止まる。
    let mut tick_interval = tokio::time::interval(Duration::from_millis(100));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    'receive: loop {
        let step = tokio::select! {
            event = client.next_event() => SideSessionStep::Event(event),
            accepted = recv_acceptor.accept_recv_stream() => {
                SideSessionStep::Accepted(accepted)
            }
            command = commands.recv() => SideSessionStep::Command(command),
            _ = tick_interval.tick() => SideSessionStep::Tick,
        };
        match step {
            SideSessionStep::Event(Ok(Some(ClientEvent::Session(event)))) => {
                // PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close は main ループへ渡す。
                // main ループが先に終了した場合は移行結果を読む者がいないため、side
                // session の受信を終える
                if events
                    .send(RequestMigrationEvent::SessionEvent {
                        url: request.url.clone(),
                        event,
                    })
                    .await
                    .is_err()
                {
                    break 'receive;
                }
            }
            SideSessionStep::Event(Ok(Some(ClientEvent::Request(peer_request)))) => {
                // side session では main ループと同じく peer request を処理しない。応答を
                // 返さないと peer の control message timeout を招くため拒否する
                tracing::warn!(
                    "Rejecting an unexpected peer request on the request migration side session: authority={}, request_id={}",
                    request.url.authority,
                    peer_request.request_id
                );
                if let Err(e) = client
                    .send_request_error(
                        peer_request.request_id,
                        REQUEST_NOT_SUPPORTED,
                        "publisher does not serve requests on the request migration side session",
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to reject a peer request on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                    break 'receive;
                }
            }
            SideSessionStep::Event(Ok(Some(ClientEvent::RequestUpdate(update)))) => {
                // draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 受信側は必ず 1 通の
                // REQUEST_OK / REQUEST_ERROR で応答する MUST
                tracing::info!(
                    "Received REQUEST_UPDATE on the request migration side session: authority={}, request_id={}",
                    request.url.authority,
                    update.request_id
                );
                if let Err(e) = client.send_request_ok(update.request_id).await {
                    tracing::warn!(
                        "Failed to send REQUEST_OK on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                    break 'receive;
                }
            }
            SideSessionStep::Event(Ok(None)) => {
                tracing::info!(
                    "The request migration side session ended: authority={}",
                    request.url.authority
                );
                break 'receive;
            }
            SideSessionStep::Event(Err(e)) => {
                tracing::warn!(
                    "Request migration side session event error: authority={}, {e}",
                    request.url.authority
                );
                break 'receive;
            }
            SideSessionStep::Accepted(Ok(Some(mut stream))) => {
                // この example は side session で data stream を処理しない。受け取ったまま
                // 放置すると peer が flow control で待ち続けるため、未対応を表すコードで
                // 拒否する
                tracing::warn!(
                    "Rejecting an unexpected data stream on the request migration side session: authority={}, stream_id={}",
                    request.url.authority,
                    stream.stream_id()
                );
                // data stream の reset code は §12.5 の CANCELLED を使う
                // (REQUEST_NOT_SUPPORTED は §12.3 の REQUEST_ERROR コードであり、
                // §12.5 の 0x3 は SESSION_CLOSED を意味する)
                if let Err(e) = stream.stop_sending(0x1).await {
                    tracing::debug!(
                        "Failed to stop an unexpected data stream on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                }
            }
            SideSessionStep::Accepted(Ok(None)) => {
                tracing::info!(
                    "No more data streams on the request migration side session: authority={}",
                    request.url.authority
                );
                break 'receive;
            }
            SideSessionStep::Accepted(Err(e)) => {
                // セッション終了と接続クローズは期待される終了であるため info に揃える
                if is_connection_closed(&e) {
                    tracing::info!(
                        "Request migration side session closed by transport: authority={}, {e}",
                        request.url.authority
                    );
                } else {
                    tracing::warn!(
                        "Failed to accept a data stream on the request migration side session: authority={}, {e}",
                        request.url.authority
                    );
                }
                break 'receive;
            }
            SideSessionStep::Tick => {
                // main ループと同じく、session のタイマーを進める
                client.tick_now();
            }
            SideSessionStep::Command(Some(command)) => {
                // 同じ移行先 URL を指す 2 本目以降の PUBLISH は、確立済みの session で
                // 再発行する。1 本の再発行の失敗は Failed として報告済みであり、session
                // 全体の終了ではないため Ended は送らない。main ループは Failed を受けて
                // パイプラインを終了するため、このタスクもここで終える
                if !reissue_publish_on_side_session(&mut client, &request, &events, command).await {
                    return;
                }
            }
            SideSessionStep::Command(None) => {
                // main ループが slot を破棄した (run の終了)。新しい PUBLISH の依頼は
                // 来ないため side session を終える
                tracing::debug!(
                    "The request migration command channel closed: authority={}",
                    request.url.authority
                );
                break 'receive;
            }
        }
    }
    // side session を失ったことを main ループへ伝える。この session を共有する移行済みの
    // track はすべて送れなくなるためである
    let _ = events
        .send(RequestMigrationEvent::Ended {
            url: request.url.clone(),
        })
        .await;
}

/// macOS 以外で H.264 / H.265 のエンコーダを指定したときのエラーを作る
#[cfg(not(target_os = "macos"))]
fn unsupported_macos_encoder(codec: &str) -> Error {
    Error::Other(format!(
        "{codec} encoder is only available on macOS; rebuild on macOS or specify --video-codec av1"
    ))
}

/// transport がセッション終了 (WebTransport の CONNECT stream の close / WT_CLOSE_SESSION) や
/// 接続クローズを検知したことを表すエラーか
///
/// セッション終了は異常ではなく期待される終了である。data plane の送信経路
/// (`SubgroupWriter::new` / `SubgroupWriter::write_object` / `DatagramWriter::write_object`
/// など) はセッション終了後に `TransportError::ConnectionClosed` を返すため、`?` で `run` まで
/// 通すと `Fatal: session closed` で異常終了し、終了時の後始末 (`PUBLISH_DONE` /
/// `close(0, "")`) に到達しない。WebTransport で §6 が求めるのは `close(0, "")` が送る
/// CONNECT stream の FIN であり、終了検知後の GOAWAY は失敗しうる (warn ログになる)。
///
/// `From<TransportError> for Error` が `TransportError::ConnectionClosed` を
/// `Error::ConnectionClosed` に振り分けるため、variant だけで判定できる (表示文字列には
/// 依存しない)。
fn is_transport_session_end(error: &Error) -> bool {
    matches!(error, Error::ConnectionClosed)
}

/// transport エラーが peer によるストリーム終端 (送信方向への STOP_SENDING) を表すかどうか
///
/// peer の STOP_SENDING を受信したストリームの送信 API は失敗し、I/O 層はそれを
/// [`Error::StreamReset`] に写す (QUIC 直接接続は `tobi-quic` の `StreamError::Stopped`、
/// QMux は `Error::Stopped`)。これは該当ストリームだけの終端でありセッションは継続するため
/// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))、
/// pipeline は致命エラーにしない。
///
/// WebTransport over HTTP/2 も driver が受領した `WT_STOP_SENDING` のエラーコードを
/// `StreamReset` として返すため本判定の対象になる (draft-ietf-webtrans-http2-16 §6.3)。
/// WebTransport over HTTP/3 の送信 API も同じ `StreamReset` を返す (コードは HTTP/3 の
/// code space のままで、MOQT のコードへ写すのは観測経路だけである)。
/// 本判定は variant のみを見るため、コードの空間に依存しない。
fn is_peer_stream_reset(error: &Error) -> bool {
    matches!(error, Error::StreamReset { .. })
}

/// 後始末での `finish` の失敗を `info!` で出すべきかどうか
///
/// 期待する失敗の範囲をループ内の分類と同じにする。セッション終了を観測していれば
/// (`session_ended`) どの失敗も期待される。観測していなくても transport によるセッション終了
/// (`Error::ConnectionClosed`) と peer による該当ストリームの cancel (`Error::StreamReset`) は
/// 期待される失敗である。cancel は peer の STOP_SENDING を観測した場合に限られるため
/// `StreamReset` だけが対象になる (draft-ietf-moq-transport-23 §6.4.2.3)。
/// ループ内は想定外のエラーを致命エラーにして `run` を終わらせるが、後始末はそれらを warn に
/// 落として続ける点が異なる。
///
/// peer の cancel でも、driver が台帳に peer のコードを持たないままストリームを閉じている
/// 場合の拒否は `TransportError::StreamClosed` になる。これは [`Error`] に variant が無く
/// `Error::WebTransport` に文字列として畳まれるため、`session_ended` が偽のときは本判定では
/// 拾えず warn のままになる (peer の cancel ではないので期待される失敗に数えない)。
fn cleanup_finish_is_expected(session_ended: bool, error: &Error) -> bool {
    session_ended || is_transport_session_end(error) || is_peer_stream_reset(error)
}

/// transport エラーがセッション終了 (接続クローズ) を表すかどうか
///
/// MoqtClient の後始末 API は `Error` ではなく `TransportError` を返す。
/// セッション終了の判別は `Error::ConnectionClosed` と同じ variant で行う。
fn is_connection_closed(error: &TransportError) -> bool {
    matches!(error, TransportError::ConnectionClosed)
}

/// セッション終了に伴う失敗を `info!`、それ以外を `warn!` で出す
///
/// WebTransport のセッション終了 (draft-ietf-webtrans-http3-16 §6) は異常ではないため、
/// 終了に伴う失敗を warn として出すとログから実際の異常を区別できない。
///
/// `expected` はセッション終了に伴う失敗かどうか。セッション終了後の後始末では `close` の
/// 送信失敗がセッション終了以外のエラーに畳まれる経路もあるため、呼び出し側が「セッション終了を
/// 観測して後始末に入った」ことも含めて渡す。
fn log_failure(message: std::fmt::Arguments<'_>, expected: bool) {
    if expected {
        tracing::info!("{message}");
    } else {
        tracing::warn!("{message}");
    }
}

/// MOQT メッセージの encode / decode 失敗なら終了コード付きで閉じる
///
/// draft-ietf-moq-transport-23 §9 (Control Messages) と §9.19.1 (Parameter Scope) は
/// 不正なメッセージの受信を終了コード付きで閉じることを MUST で要求する。
/// decode 失敗は codec 層で完結するため Session はこの違反を観測できず、I/O 層である
/// main ループが終了コードを決める。encode 失敗はローカル要因だが、いずれにせよ致命的な
/// 経路のため同じ写像で閉じる。`Error::Moqt` 以外は何もしない (呼び出し側が `run` の
/// 戻り値として扱う)。
async fn close_on_message_error(client: &mut MoqtClient, error: &Error) {
    let Error::Moqt(e) = error else {
        return;
    };
    let code = session_error_code(e);
    tracing::warn!("Closing session on MOQT message error: {code:#x} {e}");
    if let Err(close_err) = client.close(code, e.reason()).await {
        tracing::warn!("Failed to close session: {close_err}");
    }
}

/// fill fetch stream を開いて FETCH_HEADER の直後で reset する
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams): fill fetch
/// stream には REQUEST_ERROR が無く、publisher は fill の失敗を reset で伝える。無応答にすると
/// peer が fill を待ち続けるため、応答できない場合も stream を開いて reset する。
async fn reject_fill_fetch(client: &mut MoqtClient, request_id: u64) {
    if let Err(e) = client.reject_fill_fetch(request_id).await {
        tracing::warn!("Failed to reject fill fetch (request_id={request_id}): {e}");
    }
}

/// この example が配信している track の種別
///
/// 受信した SUBSCRIBE / FETCH の Full Track Name を [`published_track`] で照合した結果である。
/// 受理した受信 SUBSCRIBE の情報
///
/// draft-ietf-moq-transport-23 §3.1: 受信 SUBSCRIBE の購読は、自側が送った PUBLISH 購読と
/// 並行して Object を送る (追加の subgroup stream / datagram / PUBLISH_DONE)。Track Alias
/// は購読ごとに採番する (§3.1 の "A publisher MAY assign the same or different Track
/// Aliases to these subscriptions.")。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AcceptedPeerSubscribe {
    /// 受信 SUBSCRIBE の Request ID
    request_id: u64,
    /// 配信する track
    track: PublishedTrack,
    /// SUBSCRIBE_OK に載せた Track Alias (購読ごとに一意)
    alias: u64,
}

/// 受信 SUBSCRIBE で確立した購読の送出状態
///
/// `writer` は subgroup 送出の購読 (映像 / 音声 subgroup / catalog) が持つ。音声 datagram
/// は Object ごとに `DatagramWriter` を作るため保持しない。`ended` は購読が終端した
/// (peer の STOP_SENDING / RESET_STREAM、Session の回収) ことを表し、送出を止める。
struct PeerSubscription {
    request_id: u64,
    track: PublishedTrack,
    alias: u64,
    writer: Option<SubgroupWriter>,
    audio_config_sent: bool,
    ended: bool,
}

/// この example が配信している track の種別
///
/// 受信した SUBSCRIBE / FETCH の Full Track Name を [`published_track`] で照合した結果である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishedTrack {
    /// 映像 track (`--track-name`)
    Video,
    /// 音声 track ([`AUDIO_TRACK_NAME`])
    Audio,
    /// MSF カタログ track ([`MSF_CATALOG_TRACK_NAME`])
    Catalog,
}

/// 受信した Full Track Name がこの example の配信している track かを判定する
///
/// draft-ietf-moq-transport-23 §2.4.1 (Track Naming): Track は Track Namespace と Track Name から
/// なる Full Track Name で識別され、各フィールドはバイト単位で比較する。namespace が
/// `config.namespace` と完全一致しない要求は、track 名が同じでも別の track であるため `None` を
/// 返す。配信していない映像 / 音声も `None` になる。catalog は映像・音声の有無に関係なく常に
/// PUBLISH するため、namespace が一致すれば `Some(Catalog)` を返す。
///
/// `--track-name` は catalog / audio (音声を配信する場合) と重ならないことを CLI が保証するため、
/// 判定の順序で結果は変わらない。この節番号はドラフト由来であり将来変更される可能性がある。
fn published_track(
    config: &Config,
    namespace: &TrackNamespace,
    name: &[u8],
) -> Option<PublishedTrack> {
    if *namespace != config.namespace {
        return None;
    }
    if config.video_enabled && name == config.track_name.as_bytes() {
        Some(PublishedTrack::Video)
    } else if config.audio_enabled && name == AUDIO_TRACK_NAME.as_bytes() {
        Some(PublishedTrack::Audio)
    } else if name == MSF_CATALOG_TRACK_NAME {
        Some(PublishedTrack::Catalog)
    } else {
        None
    }
}

/// MOQT relay が転送してきた要求 (SUBSCRIBE / FETCH) に応答する
///
/// relay は subscriber の SUBSCRIBE / FETCH を publisher 側 session の新しい
/// request stream として転送する (draft-ietf-moq-transport-23 §6.3 (Session initialization))。
/// 本 publisher は video / audio / catalog の SUBSCRIBE に SUBSCRIBE_OK を返し
/// (以後の Object は継続して送信中の subgroup stream で届く)、catalog とメディア (映像 /
/// 音声) の FETCH には要求された range を判定したうえで FETCH_OK と FETCH 応答ストリームを返す。
/// 未知の track と未対応の要求種別は REQUEST_ERROR で拒否する
/// (draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR))。
///
/// `gop_tracker` と `started_video_group_id` は、SUBSCRIBE に載った `NEW_GROUP_REQUEST`
/// (draft-ietf-moq-transport-23 §9.19.19) を映像のキーフレーム要求へ配線するために使う。
/// `media_cache` は publish 済みメディアの保持であり、メディアの FETCH に配る Object と
/// End of Unknown Range を決めるために使う。
#[expect(
    clippy::too_many_arguments,
    reason = "main ループが持つ peer 受付の状態をまとめて渡すため"
)]
async fn serve_peer_request(
    client: &mut MoqtClient,
    request: IncomingRequest,
    config: &Config,
    catalog: &CatalogState,
    gop_tracker: &mut GopTracker,
    started_video_group_id: Option<u64>,
    media_cache: &mut MediaCache,
    next_peer_alias: &mut u64,
) -> Result<Option<AcceptedPeerSubscribe>> {
    let request_id = request.request_id;
    match request.message {
        ControlMessage::Subscribe(subscribe) => {
            let track_name: &[u8] = &subscribe.track_name;
            // Track Name だけでなく Track Namespace も照合する。別 namespace の SUBSCRIBE を
            // 受理すると、別の track の購読として自分のコンテンツを配ってしまう
            let published = published_track(config, &subscribe.track_namespace, track_name);
            match published {
                Some(track) => {
                    // 受信 SUBSCRIBE ごとに一意な Track Alias を採番する
                    // (draft-ietf-moq-transport-23 §3.1: "A publisher MAY assign the same or
                    // different Track Aliases to these subscriptions.")。購読ごとの stream は
                    // `SubgroupTracker::open` が同一 (track_alias, group_id, subgroup_id) の
                    // 並行 stream を PROTOCOL_VIOLATION で拒否するため (§11.3 の SHOULD NOT)、
                    // alias を分けて header field values を分ける
                    let peer_alias = *next_peer_alias;
                    *next_peer_alias = next_peer_alias
                        .checked_add(1)
                        .expect("peer track alias counter overflowed");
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
                    return Ok(Some(AcceptedPeerSubscribe {
                        request_id,
                        track,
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
            let Some(published) =
                published_track(config, &fetch.track_namespace, &fetch.track_name)
            else {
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
            if published == PublishedTrack::Catalog {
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
                match catalog::catalog_fetch_response(filter.as_ref(), Some(catalog_location)) {
                    catalog::CatalogFetchResponse::Object { end_location } => {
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
                    catalog::CatalogFetchResponse::Empty { end_location } => {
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
                    catalog::CatalogFetchResponse::InvalidRange => {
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
        other => {
            tracing::warn!("Rejecting unsupported peer request: {other:?}");
            client
                .send_request_error(request_id, REQUEST_NOT_SUPPORTED, "unsupported request")
                .await?;
        }
    }
    Ok(None)
}

/// FETCH の初回成功応答に載せるパラメータを組み立てる
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): FETCH_OK が運べるのは EXPIRES と
/// LARGEST_OBJECT である。Largest Object が要求範囲内なら応答はそこへ切り詰められ、
/// LARGEST_OBJECT を載せなければならない (§3.2 (Fetch))。この example は Session を経由せず
/// に Object を書くため Session は Track の Largest Object を観測できない。自前のキャッシュが
/// 把握している値をここで渡す。
fn fetch_ok_parameters(largest_in_range: Option<Location>) -> MessageParameters {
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
fn fetch_request_range(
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
fn fetch_plan_kind(plan: &FetchPlan<'_>) -> &'static str {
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
async fn serve_media_fetch(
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
#[expect(
    clippy::too_many_arguments,
    reason = "fill fetch stream の応答に必要な要求と配信状態をまとめて渡すため"
)]
async fn serve_fill_fetch_stream(
    client: &mut MoqtClient,
    config: &Config,
    catalog: &CatalogState,
    media_cache: &mut MediaCache,
    request_id: u64,
    subscription_request_id: u64,
    start: Location,
    end: Location,
) -> Result<()> {
    match client.subscription_track_name(subscription_request_id) {
        Some(track) if track == MSF_CATALOG_TRACK_NAME => {
            // 送るのは現在のカタログ Object 1 つだけである。これが fill range に
            // 入らない場合 (過去 Group だけを指す range など) は応答できないため
            // reset で失敗を伝える
            let Some(location) = catalog.publication.location else {
                // カタログ未確定 (cmaf の確定前) は Largest Object が無い
                tracing::info!(
                    "Rejecting catalog fill fetch before the catalog is published: request_id={request_id}"
                );
                reject_fill_fetch(client, request_id).await;
                return Ok(());
            };
            let Some(catalog_json) = catalog.json() else {
                tracing::info!(
                    "Rejecting catalog fill fetch without a catalog JSON: request_id={request_id}"
                );
                reject_fill_fetch(client, request_id).await;
                return Ok(());
            };
            if location < start || location > end {
                tracing::info!(
                    "Rejecting catalog fill fetch outside the requested range: request_id={request_id}, location={:?}",
                    location,
                );
                reject_fill_fetch(client, request_id).await;
            } else if let Err(e) = client
                .send_fill_fetch_response(
                    request_id,
                    location.group_id,
                    location.object_id,
                    catalog_json,
                    CATALOG_PUBLISHER_PRIORITY,
                )
                .await
            {
                // 失敗しても publisher は停止しない。Terminated / 回収済みの
                // subscription は通常の失敗条件である (§3.4.1)
                tracing::warn!("Failed to serve catalog fill fetch (request_id={request_id}): {e}");
            } else {
                tracing::info!(
                    "Served catalog fill fetch (request_id={request_id}, group={})",
                    location.group_id,
                );
            }
        }
        Some(track) => {
            // SUBSCRIBE は配信中の track だけを受理しているが、namespace の一致も含めて
            // published_track で改めて照合する。映像 / 音声以外は MediaCache に
            // 対応する保持が無いため reset する (§3.4.1)
            match published_track(config, &config.namespace, &track) {
                Some(PublishedTrack::Video | PublishedTrack::Audio) => {
                    serve_media_fill_fetch(
                        client,
                        config,
                        media_cache,
                        request_id,
                        subscription_request_id,
                        &track,
                        start,
                        end,
                    )
                    .await?;
                }
                _ => {
                    tracing::warn!(
                        "Rejecting fill fetch for an unsupported track: track={}",
                        String::from_utf8_lossy(&track),
                    );
                    reject_fill_fetch(client, request_id).await;
                }
            }
        }
        None => {
            // subscription を引けない経路 (回収済みなど) も reset で伝える
            tracing::warn!(
                "Rejecting fill fetch for an unresolved subscription: request_id={request_id}",
            );
            reject_fill_fetch(client, request_id).await;
        }
    }
    Ok(())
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
#[expect(
    clippy::too_many_arguments,
    reason = "media の fill fetch 応答に必要な要求と保持状態をまとめて渡すため"
)]
async fn serve_media_fill_fetch(
    client: &mut MoqtClient,
    config: &Config,
    media_cache: &mut MediaCache,
    request_id: u64,
    subscription_request_id: u64,
    track_name: &[u8],
    start: Location,
    end: Location,
) -> Result<()> {
    let group_order = client.subscription_group_order(subscription_request_id);
    let plan = media_cache.plan(&config.namespace, track_name, group_order, start, end);
    tracing::debug!(
        "Media fill fetch plan selected: request_id={request_id}, track={}, start={start:?}, \
         end={end:?}, plan={}",
        String::from_utf8_lossy(track_name),
        fetch_plan_kind(&plan),
    );
    match &plan {
        FetchPlan::NoPublishedObjects => {
            tracing::warn!(
                "Rejecting fill fetch for a track without published objects: request_id={request_id}, track={}",
                String::from_utf8_lossy(track_name),
            );
            reject_fill_fetch(client, request_id).await;
        }
        FetchPlan::UnsupportedGroupOrder => {
            tracing::warn!(
                "Rejecting fill fetch with an unsupported group order (request_id={request_id}, track={})",
                String::from_utf8_lossy(track_name),
            );
            reject_fill_fetch(client, request_id).await;
        }
        FetchPlan::EmptyRange => {
            // FETCH は FETCH_OK と FETCH_HEADER だけの stream を返す。fill fetch stream は
            // FETCH_OK を送らないため、FETCH_HEADER だけを書いて FIN で閉じる
            let result = async {
                let writer = client.open_fill_fetch_response(request_id).await?;
                writer.finish().await
            }
            .await
            .map_err(Error::from);
            log_media_fill_fetch_result(result, request_id, track_name, None, start, end);
        }
        FetchPlan::AllUnknown { .. } | FetchPlan::Serve { .. } => {
            let entries = plan.entries();
            let result = async {
                let mut writer = client.open_fill_fetch_response(request_id).await?;
                write_fetch_response_entries(&mut writer, &entries).await?;
                writer.finish().await
            }
            .await
            .map_err(Error::from);
            log_media_fill_fetch_result(
                result,
                request_id,
                track_name,
                Some(entries.len()),
                start,
                end,
            );
        }
    }
    Ok(())
}

/// 映像 / 音声の fill fetch stream 応答結果をログに残す
///
/// 送信失敗で publisher を停止しない。peer による fill fetch stream の cancel /
/// Terminated / 回収済みの subscription は通常の失敗条件である (§3.4.1)。
fn log_media_fill_fetch_result(
    result: Result<()>,
    request_id: u64,
    track_name: &[u8],
    entry_count: Option<usize>,
    start: Location,
    end: Location,
) {
    match result {
        Ok(()) => match entry_count {
            Some(entries) => {
                tracing::info!(
                    "Served media fill fetch (request_id={request_id}, track={}, entries={entries}, \
                     start={start:?}, end={end:?})",
                    String::from_utf8_lossy(track_name),
                );
            }
            None => {
                tracing::info!(
                    "Served media fill fetch with an empty range (request_id={request_id}, track={}, \
                     start={start:?}, end={end:?})",
                    String::from_utf8_lossy(track_name),
                );
            }
        },
        Err(e) => {
            tracing::warn!(
                "Failed to serve media fill fetch (request_id={request_id}, track={}): {e}",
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
async fn serve_fetch_entries(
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
async fn write_fetch_response_entries(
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

/// 出力フレームに入力サンプルの PTS を割り当てる
///
/// 再エンコードでは出力フレームのタイムスタンプに入力サンプルの PTS を使う。
/// 0 フレームを返した入力の PTS は次に出力されたフレームへ引き継ぐ。
///
/// 入力より出力が多い場合、余ったフレームには encoder が付けたマイクロ秒の値が残る。
/// そのまま送ると入力トラックの timescale 単位の値と混ざり、購読側が別の時刻として解釈する。
/// `output_timescale` が `Some` のときは、余ったフレームの値を入力の単位へ戻す。
/// `None` のとき (live capture と、エンコード済みサンプルをそのまま送る経路) は、encoder か
/// 入力ファイルが付けた値がそのまま送る単位であるため、変換しない。
fn assign_input_timestamps(
    pending: &mut VecDeque<u64>,
    input_timestamp: Option<u64>,
    output_timescale: Option<u64>,
    frames: &mut [EncodedFrame],
) {
    if let Some(timestamp) = input_timestamp {
        pending.push_back(timestamp);
    }
    for frame in frames {
        match pending.pop_front() {
            Some(timestamp) => frame.timestamp = timestamp,
            None => {
                if let Some(timescale) = output_timescale {
                    frame.timestamp = media_time_from_micros(frame.timestamp, timescale);
                }
            }
        }
    }
}

/// 出力フレームの Timestamp をマイクロ秒へ換算する
///
/// live capture はエンコーダが載せた値がそのまま Unix epoch マイクロ秒であり、MP4 の
/// 経路は入力トラックのタイムスケール単位である (`PROP_TIMESCALE` に載せる値と同じ)。
/// 時間ベースのキーフレーム要求は入力フレームのマイクロ秒と比較するため、単位を揃える。
fn frame_timestamp_us(timestamp: u64, timescale: Option<u64>) -> u64 {
    match timescale {
        Some(timescale) => media_time_to_micros(timestamp, timescale),
        None => timestamp,
    }
}

/// 出力フレーム列から Group の開始を観測する
///
/// キーフレームを出力したフレームで [`GopTracker::observe_keyframe`] を呼び、次の
/// キーフレーム要求の基準を進める。戻り値は観測したキーフレームごとの直前 Group 長
/// (マイクロ秒) であり、最初のキーフレームは `None` になる。`run` はこの戻り値を
/// キーフレームごとの debug ログに使う。
///
/// エンコーダが時間ベースの要求ではなくフレーム数の上限でキーフレームを出した場合も、
/// ここで基準が進む。進めないと、その直後に時間ベースの要求が重なって 1 フレームの
/// Group ができる (実カデンスが公称 fps より速いと上限の方が先に発火する)。
///
/// `frame.timestamp` は live capture では Unix epoch マイクロ秒、MP4 の経路では入力
/// トラックの timescale 単位である。時間ベースの判定は入力フレームのマイクロ秒と比較する
/// ため、[`frame_timestamp_us`] で単位を揃えてから観測する。
fn observe_encoded_frames(
    tracker: &mut GopTracker,
    frames: &[EncodedFrame],
    timescale: Option<u64>,
) -> Vec<Option<u64>> {
    let mut group_durations_us = Vec::new();
    for frame in frames {
        if !frame.is_keyframe {
            continue;
        }
        group_durations_us
            .push(tracker.observe_keyframe(frame_timestamp_us(frame.timestamp, timescale)));
    }
    group_durations_us
}

/// 1 つの入力フレームをエンコードする
///
/// 映像 Group の長さを時間ベースで決めるため、[`GopTracker::request_keyframe_if_due`]
/// の判定とエンコーダへのキーフレーム強制の受け渡しをここにまとめる。live capture と
/// MP4 再エンコードの両経路が本関数を通るため、どちらか一方だけ配線が外れた場合も
/// テストで検出できる。
///
/// `timestamp_us` は入力フレームのメディア時刻 (マイクロ秒)。エンコーダは先頭の出力
/// フレームへこの値を載せる。
fn encode_video_input(
    encoder: &mut encoder::VideoEncoder,
    tracker: &mut GopTracker,
    frame: &VideoFrameOwned,
    timestamp_us: u64,
) -> Result<Vec<EncodedFrame>> {
    // 目標の Group 長を時間で決めるため、直前のキーフレームから `--gop-duration` が
    // 経過した入力フレームでキーフレームを強制する
    let force_keyframe = tracker.request_keyframe_if_due(timestamp_us);
    encoder.encode(frame, timestamp_us, force_keyframe)
}

/// 音声の配信の遅れの内訳を 1 行にまとめる
///
/// 読み出し・符号化のキュー・送信のキューのどこで遅れが溜まっているかを、1 行で読める
/// ようにする。
fn format_audio_publish_stats(stats: &AudioPublishCatchUpStats) -> String {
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

/// フレームを読んだ時刻を Unix epoch マイクロ秒で返す
///
/// メディア時刻を壁時計へ換算する対応を取るために使う。システムの時計が Unix epoch
/// より前を指している場合だけエラーになる。
fn wall_clock_now_us() -> Result<i64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Error::Other(format!("system clock is before the Unix epoch: {e}")))?;
    i64::try_from(elapsed.as_micros())
        .map_err(|_| Error::Other("system clock is out of the supported range".to_string()))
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
fn record_audio_send(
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
enum AudioSendTiming {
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
struct AudioObjectSent {
    /// PUBLISH 購読のフィルタの評価結果
    outcome: ObjectFilterOutcome,
    /// 送信 API を呼ぶ直前の壁時計 (ms)
    queued_wall_clock_ms: i64,
    /// PUBLISH 購読への送出が終わった壁時計 (ms)
    completed_wall_clock_ms: i64,
}

/// 音声 Object を 1 件送ったことを統計へ記録する
///
/// 音声の送信経路は datagram / Subgroup / LOCMAF に分かれる。フレーム数の加算と送信の
/// 遅れの記録を経路ごとに書くと加算漏れが起きるため、すべての経路がこの関数を通す。
/// フレーム数はフィルタで Skip された Object も数え、送信の遅れはフィルタを通過して実際に
/// ワイヤへ送った Object だけを記録する (`record_audio_send` を参照)。
fn record_audio_object_sent(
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

/// 残差の要約を出す間隔 (マイクロ秒)
const CAPTURE_RESIDUAL_REPORT_US: i64 = 5_000_000;

/// 要約に使う残差の件数 (直近のこの件数だけを見る)
const CAPTURE_RESIDUAL_SAMPLES: usize = 1_024;

/// 残差を溜めるトラック
#[derive(Debug, Clone, Copy)]
enum CaptureTrack {
    /// 映像トラック
    Video,
    /// 音声トラック
    Audio,
}

impl CaptureTrack {
    /// トラックごとの標本の添字
    fn index(self) -> usize {
        match self {
            CaptureTrack::Video => 0,
            CaptureTrack::Audio => 1,
        }
    }

    /// ログに出すトラック名
    fn name(self) -> &'static str {
        match self {
            CaptureTrack::Video => "video",
            CaptureTrack::Audio => "audio",
        }
    }
}

/// capture のメディア時刻と壁時計の差 (残差) を溜めて、定期的に要約を出す
///
/// 残差は「撮影から読むまでの遅れ」であり、[`WallClockMapper`] はその最小値を対応に使う
/// ため 0 にはならない。音声と映像の残差の中央値の差は毎フレームの debug ログでは
/// 確認できないため、トラックごとに溜めて定期的に info で出す。
struct CaptureClockResiduals {
    /// トラックごとの直近の残差 (マイクロ秒)。添字は [`CaptureTrack::index`] が決める
    samples_us: [Vec<i64>; 2],
    /// 直近に要約を出した時刻 (マイクロ秒)
    last_report_us: i64,
    /// 直近の音声の補正の統計。音声トラックの換算のたびに更新する
    audio_stats: Option<AudioTimestampOffsetStats>,
}

/// 残差の要約 (最小値と中央値と件数)
struct ResidualSummary {
    min_us: i64,
    median_us: i64,
    samples: usize,
}

impl CaptureClockResiduals {
    /// まだ 1 件も記録していない状態で作る
    fn new() -> Self {
        Self {
            samples_us: [Vec::new(), Vec::new()],
            last_report_us: 0,
            audio_stats: None,
        }
    }

    /// 音声の補正の統計を記録する (次の要約と合わせて出す)
    fn observe_audio_stats(&mut self, stats: Option<AudioTimestampOffsetStats>) {
        self.audio_stats = stats;
    }

    /// 残差を記録し、要約を出す間隔が空いていればトラックごとの要約を返す
    ///
    /// `now_us` は換算に使った壁時計である。両方のトラックに 1 件以上あるときだけ要約を
    /// 返す。
    fn record(
        &mut self,
        track: CaptureTrack,
        difference_us: i64,
        now_us: i64,
    ) -> Option<[ResidualSummary; 2]> {
        let samples = &mut self.samples_us[track.index()];
        if samples.len() >= CAPTURE_RESIDUAL_SAMPLES {
            samples.remove(0);
        }
        samples.push(difference_us);
        if now_us.saturating_sub(self.last_report_us) < CAPTURE_RESIDUAL_REPORT_US {
            return None;
        }
        self.last_report_us = now_us;
        Some([self.summary(0)?, self.summary(1)?])
    }

    /// 1 つのトラックの要約。まだ 1 件も無ければ `None`
    fn summary(&self, index: usize) -> Option<ResidualSummary> {
        let samples = self.samples_us.get(index)?;
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.clone();
        sorted.sort_unstable();
        Some(ResidualSummary {
            min_us: sorted[0],
            median_us: sorted[sorted.len() / 2],
            samples: sorted.len(),
        })
    }
}

/// 残差の要約と音声の補正の統計をログに出す
///
/// 残差の要約は 5 秒間隔で出す。音声の補正の統計も同じ間隔に合わせて出し、既存のログに
/// 合わせてミリ秒へ換算する。
fn log_capture_clock_summary(
    residuals: &CaptureClockResiduals,
    video: ResidualSummary,
    audio: ResidualSummary,
) {
    tracing::info!(
        "Capture clock residuals: video min={}us median={}us samples={}, audio min={}us median={}us samples={}, median_difference_us={}, audio_offset {}",
        video.min_us,
        video.median_us,
        video.samples,
        audio.min_us,
        audio.median_us,
        audio.samples,
        video.median_us.saturating_sub(audio.median_us),
        format_audio_offset_stats(residuals.audio_stats),
    );
}

/// 音声の補正の統計をログ用の文字列にする (ミリ秒へ換算する)
///
/// [`AudioTimestampOffsetStats`] はマイクロ秒で返るため、残差の要約に合わせて小数第 1 位
/// までのミリ秒で出す。まだ観測が無ければ `none`。
fn format_audio_offset_stats(stats: Option<AudioTimestampOffsetStats>) -> String {
    let Some(stats) = stats else {
        return "none".to_string();
    };
    format!(
        "current={:.1}ms min={:.1}ms max={:.1}ms applied={} slope_10s={} slope_60s={} samples={}",
        millis(stats.current_us),
        millis(stats.min_us),
        millis(stats.max_us),
        stats.applied_us.map_or_else(
            || "none".to_string(),
            |applied_us| format!("{:.1}ms", millis(applied_us))
        ),
        slope_millis_per_second(stats.slope_10s_us_per_second),
        slope_millis_per_second(stats.slope_60s_us_per_second),
        stats.samples,
    )
}

/// マイクロ秒をミリ秒へ換算する (ログ用)
fn millis(value_us: i64) -> f64 {
    value_us as f64 / 1_000.0
}

/// 傾き (マイクロ秒 / 秒) をログ用の文字列にする (ミリ秒 / 秒)
///
/// 傾きを出せるだけの幅が無ければ `none`。
fn slope_millis_per_second(slope_us_per_second: Option<i64>) -> String {
    match slope_us_per_second {
        Some(slope_us_per_second) => format!("{:.1}", millis(slope_us_per_second)),
        None => "none".to_string(),
    }
}

/// capture の映像のメディア時刻を Unix epoch マイクロ秒へ換算する
///
/// `capture_timestamp_us` は capture フレームのメディア時刻、`wall_clock_us` はその
/// フレームを読んだ壁時計 (epoch マイクロ秒)。対応は mapper が持つため、呼び出し側は
/// トラックごとに 1 つの [`WallClockMapper`] を保持する。
///
/// 換算結果と読んだ壁時計の差を debug ログに出す。LOC は Timescale を載せないとき
/// Timestamp を Unix epoch マイクロ秒として扱うため (draft-ietf-moq-loc-05 §2.3.1.1)、
/// 実機でこの差が許容範囲に収まっていることを確認できるようにする。
fn map_capture_timestamp_us(
    mapper: &mut WallClockMapper,
    residuals: &mut CaptureClockResiduals,
    capture_timestamp_us: i64,
    wall_clock_us: i64,
) -> Result<u64> {
    // 読んだフレームを記録してから換算する。対応は遅れが最も小さいフレームで決まる
    mapper.observe(capture_timestamp_us, wall_clock_us);
    let converted_us = mapper
        .to_wall_clock_us(capture_timestamp_us, Some(wall_clock_us))
        .ok_or_else(|| {
            Error::Other("failed to convert the capture timestamp to a wall clock".to_string())
        })?;
    let difference_us = converted_us.saturating_sub(wall_clock_us);
    tracing::debug!(
        "Capture timestamp mapped to wall clock: track={}, capture_us={}, wall_clock_us={}, difference_us={}",
        CaptureTrack::Video.name(),
        capture_timestamp_us,
        wall_clock_us,
        difference_us,
    );
    // 音声と映像の残差の中央値の差は、毎フレームの debug ログでは確認できないため、
    // 定期的に要約を出す
    if let Some([video, audio]) =
        residuals.record(CaptureTrack::Video, difference_us, wall_clock_us)
    {
        log_capture_clock_summary(residuals, video, audio);
    }
    // `WallClockMapper::to_wall_clock_us` は Unix epoch より前を 0 に丸めるため、
    // 負の値は返らない
    Ok(u64::try_from(converted_us).expect("converted timestamp is not negative"))
}

/// capture の音声のメディア時刻を Unix epoch マイクロ秒へ換算する
///
/// 音声のメディア時刻は壁時計と同じ時計ではない。映像の [`WallClockMapper`] は対応を
/// 小さくする向きにだけ動かすのに対し、音声は [`AudioTimestampClock`] がドリフトへ窓を
/// 滑らせて追従し、音声の時計そのものが飛ぶ段差では直近の窓から取り直す。追従の規則が
/// 違うため、換算は [`map_capture_timestamp_us`] と分ける。
///
/// 換算結果と読んだ壁時計の差を debug ログに出す。音声の補正の統計は残差の要約と合わせて
/// 出す。
fn map_audio_capture_timestamp_us(
    clock: &mut AudioTimestampClock,
    residuals: &mut CaptureClockResiduals,
    capture_timestamp_us: i64,
    wall_clock_us: i64,
) -> Result<u64> {
    // 読んだフレームを記録してから換算する。補正は「読んだ壁時計 - メディア時刻」の窓の
    // 最小値であり、音声の時計が飛んだ段差では直近の窓から取り直す
    clock.record(wall_clock_us, capture_timestamp_us);
    let converted_us = clock.apply(capture_timestamp_us).ok_or_else(|| {
        Error::Other("failed to convert the audio timestamp to a wall clock".to_string())
    })?;
    let difference_us = converted_us.saturating_sub(wall_clock_us);
    tracing::debug!(
        "Capture timestamp mapped to wall clock: track={}, capture_us={}, wall_clock_us={}, difference_us={}",
        CaptureTrack::Audio.name(),
        capture_timestamp_us,
        wall_clock_us,
        difference_us,
    );
    // 音声の補正の統計 (現在値・最小・最大・傾き・適用中の補正・サンプル数) を残差の
    // 要約と合わせて出す
    residuals.observe_audio_stats(clock.snapshot());
    if let Some([video, audio]) =
        residuals.record(CaptureTrack::Audio, difference_us, wall_clock_us)
    {
        log_capture_clock_summary(residuals, video, audio);
    }
    // `AudioTimestampClock::apply` は Unix epoch より前を 0 に丸めるため、負の値は返らない
    Ok(u64::try_from(converted_us).expect("converted timestamp is not negative"))
}

/// サンプル数をマイクロ秒へ換算する
///
/// 音声は 1 つの capture フレームから複数の Opus フレームを切り出すため、切り出し位置の
/// 時刻をサンプル数から求める。`sample_rate` は 0 にはならない (呼び出し元は 48 kHz 固定)。
fn samples_to_micros(samples: u64, sample_rate: u32) -> u64 {
    samples.saturating_mul(1_000_000) / u64::from(sample_rate)
}

/// 直前にチャンクを捨てていれば、その直後のチャンクの先頭を落とす
///
/// 捨てた境目の波形が飛ぶとクリックとして聞こえるため、繋ぎ目を滑らかにする。落としたら
/// 印を消す (落とすのは 1 チャンクだけである)。
fn fade_chunk_head_if_dropped(mut chunk: Vec<i16>, next_head: &mut bool) -> Vec<i16> {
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

/// マイクロ秒を timescale 単位のメディア時刻へ戻す
///
/// 再エンコードで入力より出力が多かったとき、encoder が付けたマイクロ秒の値を入力トラック
/// の単位へ戻すために使う。`media_time_to_micros` の逆の換算であり、`timescale` は 0 には
/// ならない (MP4 の timescale は NonZeroU32 由来)。`u64` に収まらない値は飽和させる。
fn media_time_from_micros(micros: u64, timescale: u64) -> u64 {
    let media_time = u128::from(micros) * u128::from(timescale) / 1_000_000;
    u64::try_from(media_time).unwrap_or(u64::MAX)
}

/// timescale 単位のメディア時刻をマイクロ秒へ換算する
///
/// 再エンコードでは入力サンプルの PTS が入力トラックの timescale 単位で来るため、
/// encoder へ渡すメディア時刻 (マイクロ秒) に換算する。`timescale` は 0 にはならない
/// (MP4 の timescale は NonZeroU32 由来)。
fn media_time_to_micros(timestamp: u64, timescale: u64) -> u64 {
    let micros = u128::from(timestamp) * 1_000_000 / u128::from(timescale);
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// live capture の音声へ載せる Timestamp を組み立てる状態
///
/// 音声は 1 つの capture フレームと 1 つの Object が 1:1 ではない。バッファに残った
/// サンプルと次のフレームのサンプルを繋いで 20 ms ずつ切り出すため、切り出し位置の
/// 時刻を「バッファ先頭の時刻 + 切り出し済みサンプル数」で求める。同じ capture
/// フレームから複数の Object を切り出しても同じ Timestamp にはならない。
struct AudioCaptureTimeline {
    /// バッファ先頭のサンプルの時刻 (Unix epoch マイクロ秒)
    head_epoch_us: u64,
    /// バッファ先頭から切り出し済みのサンプル数
    consumed_samples: u64,
}

impl AudioCaptureTimeline {
    /// まだフレームを受け取っていない状態で作る
    fn new() -> Self {
        Self {
            head_epoch_us: 0,
            consumed_samples: 0,
        }
    }

    /// capture フレームをバッファへ追加する時点で基準を取り直す
    ///
    /// `buffered_samples` はこのフレームを追加する前のバッファ長 (サンプル数)。
    /// バッファに残っているサンプルはこのフレームより前のサンプルであるため、
    /// バッファ先頭の時刻はこのフレームの時刻からそのサンプル数ぶん戻った位置になる。
    /// capture フレームを取りこぼしてもその差をここで吸収でき、蓄積したずれが残らない。
    fn observe_frame(&mut self, frame_epoch_us: u64, buffered_samples: u64, sample_rate: u32) {
        self.head_epoch_us =
            frame_epoch_us.saturating_sub(samples_to_micros(buffered_samples, sample_rate));
        self.consumed_samples = 0;
    }

    /// バッファから `samples` サンプルを切り出したチャンクの Timestamp を返す
    ///
    /// 切り出したぶんだけ次のチャンクの時刻が進む。
    fn next_chunk_timestamp_us(&mut self, samples: u64, sample_rate: u32) -> u64 {
        let timestamp_us = self
            .head_epoch_us
            .saturating_add(samples_to_micros(self.consumed_samples, sample_rate));
        self.consumed_samples = self.consumed_samples.saturating_add(samples);
        timestamp_us
    }
}

/// 再エンコードの音声へ載せる Timestamp を組み立てる状態
///
/// 再エンコードでは、復号した入力 1 つの PCM から複数のチャンクを切り出すことがある
/// (入力の 1 sample とエンコーダのフレーム長が一致しないため)。入力の時刻
/// (入力音声トラックの timescale の単位) を起点に、切り出したチャンクごとに
/// 1 チャンク分ずつ進める。同じ入力から複数の Object を切り出しても同じ Timestamp
/// にはならない。時刻を返すメソッドが同時に進めるので、呼び出し側が進め忘れることはない。
struct ReencodeChunkTimeline {
    /// 次に切り出すチャンクの時刻 (入力音声トラックの timescale の単位)
    next_timestamp: u64,
    /// 入力音声トラックの timescale
    timescale: u64,
}

impl ReencodeChunkTimeline {
    /// 入力の時刻を起点にして作る
    fn new(input_timestamp: u64, timescale: u64) -> Self {
        Self {
            next_timestamp: input_timestamp,
            timescale,
        }
    }

    /// `samples` サンプル (`sample_rate` Hz) を切り出したチャンクの Timestamp を返す
    ///
    /// 切り出したぶんだけ、入力の timescale で次のチャンクの時刻が進む。
    fn next_chunk_timestamp(&mut self, samples: u64, sample_rate: u32) -> u64 {
        let timestamp = self.next_timestamp;
        let step = samples.saturating_mul(self.timescale) / u64::from(sample_rate);
        self.next_timestamp = timestamp.saturating_add(step);
        timestamp
    }
}

/// 映像 LOC プロパティを構築する
///
/// `timescale` は入力ファイル由来のメディア時刻を送るときだけ渡す。live capture は
/// Unix epoch マイクロ秒を送るため `None` にし、`PROP_TIMESCALE` を付けない
/// (draft-ietf-moq-loc-05 §2.3.1.1 の既定)。
///
/// `timescale` を渡すときはキーフレームに限らず全 Object に `PROP_TIMESCALE` を付ける。
/// Timescale の無い Timestamp は Unix epoch マイクロ秒として解釈されるため
/// (draft-ietf-moq-loc-05 §2.3.1.1 / §2.3.1.2)、一部の Object にだけ付けると購読側が同じ
/// Track の中でメディア時刻と壁時計を取り違える。TIMESCALE の Scope は "Track, Object" であり
/// (§6.1 Table 1)、Object ごとに付与できる。この節番号はドラフト由来であり将来変更される
/// 可能性がある。
fn build_video_loc_properties(frame: &EncodedFrame, timescale: Option<u64>) -> LocProperties {
    LocProperties::video_object(
        frame.timestamp,
        timescale,
        frame.is_keyframe,
        frame.video_config.as_deref(),
    )
}

/// 音声 LOC プロパティを構築する
///
/// 組み立ての規則は [`LocProperties::audio_object`] が持つ。この関数は example の
/// `AudioFrameOwned` 由来の値を受けて呼ぶだけである。
fn build_audio_loc_properties(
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
fn extract_pcm_i16(frame: &AudioFrameOwned) -> Result<Vec<i16>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    use shiguredo_moqt::fetch_cache::CachedObject;
    use shiguredo_moqt::loc::{LocProperty, LocPropertyValue, PROP_TIMESTAMP};

    // `--cache-duration` の既定値は告知値の期待に使う
    use crate::cli::DEFAULT_CACHE_DURATION_MS;

    /// テスト用の設定を、接続先 URL を指定して組み立てる
    ///
    /// `--url` と `--namespace` の 2 つは既存のテストと統合テストで共通に使う。統合テストは
    /// `TestPeerServer` のアドレスを渡し、ピアを必要としない単体テストは既定の
    /// `127.0.0.1:4443` を指す URL を渡す。
    fn config_for_url(url: &str, extra: &[&str]) -> Config {
        let mut args = vec!["--url", url, "--namespace", "moq-example"];
        args.extend_from_slice(extra);
        crate::cli::parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること")
    }

    /// `--namespace moq-example` を含むテスト用の設定を組み立てる
    fn config_with(extra: &[&str]) -> Config {
        config_for_url("moqt://127.0.0.1:4443", extra)
    }

    /// フィールド列から Track Namespace を作る
    ///
    /// `--namespace moq-example` は §8.8 の表現として `["moq", "example"]` の 2 フィールドになる。
    fn namespace(fields: &[&str]) -> TrackNamespace {
        TrackNamespace::new(
            fields
                .iter()
                .map(|field| field.as_bytes().to_vec())
                .collect(),
        )
        .expect("テスト用の namespace を作れること")
    }

    /// cmaf の chunk に prft を付けるのは live capture だけであること
    ///
    /// live capture の cmaf の tfdt だけが Unix epoch マイクロ秒であり、prft で壁時計を
    /// 伝える。再エンコードの cmaf は入力 track のメディア時刻を tfdt に使うため、
    /// Object の payload は moof から始まる (prft を付けない)。
    #[test]
    fn cmaf_chunks_carry_prft_only_for_live_capture() {
        let config = config_with(&["--packaging", "cmaf", "--no-video"]);
        assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
        let inputs = PreparedInputs {
            mp4_reader: None,
            reencode_reader: None,
            cmaf_reader: None,
            cmaf_audio_reader: None,
        };

        let mut live = new_cmaf_audio_track(
            &config,
            &PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: Some(960),
                // live capture の音声は PROP_TIMESCALE を載せず、tfdt が epoch マイクロ秒になる
                timescale: None,
                config_bytes: Some(Vec::new()),
            },
            None,
        )
        .expect("live capture の音声 track を組み立てられること");
        let (payload, tfdt) = match &mut live.writer {
            DeferredTrackWriter::Cmaf(writer) => writer
                .write(&[0x01], live.duration, true, 1_700_000_000_000_000)
                .expect("live capture の chunk を組み立てられること"),
            DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
        };
        assert_eq!(
            payload.get(4..8),
            Some(b"prft".as_slice()),
            "live capture の Object は prft から始まること"
        );
        let (prft, _) = moq_codec::prft::ProducerReferenceTime::decode(&payload)
            .expect("prft を解析できること");
        assert_eq!(
            prft.media_time, tfdt,
            "prft の media_time が tfdt と一致すること"
        );
        assert!(
            moq_codec::prft::is_live_capture_flags(prft.flags),
            "prft の flags が live capture の値であること"
        );

        let mut reencode = new_cmaf_audio_track(
            &config,
            &PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: Some(960),
                // 再エンコードの音声は入力 track の timescale を持ち、tfdt が壁時計ではない
                timescale: Some(48_000),
                config_bytes: Some(Vec::new()),
            },
            None,
        )
        .expect("再エンコードの音声 track を組み立てられること");
        let (payload, _) = match &mut reencode.writer {
            DeferredTrackWriter::Cmaf(writer) => writer
                .write(&[0x01], reencode.duration, true, 48_000)
                .expect("再エンコードの chunk を組み立てられること"),
            DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
        };
        assert_eq!(
            payload.get(4..8),
            Some(b"moof".as_slice()),
            "再エンコードの Object は moof から始まること"
        );

        // 映像も同じ規則である。live capture は prft を付け、再エンコードは付けない
        let video_config = config_with(&["--packaging", "cmaf", "--no-audio"]);
        let mut live_video = new_cmaf_video_track(
            &video_config,
            &inputs,
            &PreparedVideoEncoder {
                encoder: Some(encoder::VideoEncoder::Vp8(
                    encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
                        .expect("VP8 エンコーダを生成できること"),
                )),
                // live capture の映像は PROP_TIMESCALE を載せず、tfdt が epoch マイクロ秒になる
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 30,
            },
            None,
        )
        .expect("live capture の映像 track を組み立てられること");
        let (payload, _) = match &mut live_video.writer {
            DeferredTrackWriter::Cmaf(writer) => writer
                .write(&[0x01], live_video.duration, true, 1_700_000_000_000_000)
                .expect("live capture の映像 chunk を組み立てられること"),
            DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
        };
        assert_eq!(
            payload.get(4..8),
            Some(b"prft".as_slice()),
            "live capture の映像 Object は prft から始まること"
        );

        let mut reencode_video = new_cmaf_video_track(
            &video_config,
            &inputs,
            &PreparedVideoEncoder {
                encoder: Some(encoder::VideoEncoder::Vp8(
                    encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
                        .expect("VP8 エンコーダを生成できること"),
                )),
                // 再エンコードの映像は入力 track の timescale を持ち、tfdt が壁時計ではない
                timescale: Some(90_000),
                reencode_timescale: Some(90_000),
                encode_width: 64,
                encode_height: 64,
                encode_fps: 30,
            },
            None,
        )
        .expect("再エンコードの映像 track を組み立てられること");
        let (payload, _) = match &mut reencode_video.writer {
            DeferredTrackWriter::Cmaf(writer) => writer
                .write(&[0x01], reencode_video.duration, true, 90_000)
                .expect("再エンコードの映像 chunk を組み立てられること"),
            DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
        };
        assert_eq!(
            payload.get(4..8),
            Some(b"moof".as_slice()),
            "再エンコードの映像 Object は moof から始まること"
        );
    }

    /// ライブ LOCMAF の映像暗号化が復号で元に戻ること
    ///
    /// H.264 の SPS と IDR を含むサンプルを CENC で暗号化し、clear の範囲が変わらず、
    /// 復号すると元のサンプルに戻ることを確かめる。
    #[test]
    fn live_locmaf_video_encryption_round_trips() {
        use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};

        const SPS: &[u8] = &[
            0x67, 0x64, 0x00, 0x1e, 0xac, 0xd9, 0x40, 0xa0, 0x3d, 0xb0, 0x11, 0x00, 0x00, 0x03,
            0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0f, 0x16, 0x2d, 0x96,
        ];
        const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

        let entry = SampleEntry::Avc1(
            build_avc1_box(
                &[SPS.to_vec()],
                &[PPS.to_vec()],
                &H264SampleEntryConfig {
                    length_size: LengthSize::from_length_size_minus_one(3)
                        .expect("4 バイトの長さプレフィックスであること"),
                },
            )
            .expect("H.264 の sample entry を作れること"),
        );

        // SPS (非 VCL) と IDR (VCL) を 4 バイト長で連結する
        let mut sample = Vec::new();
        for nalu in [SPS, PPS, &[0x65u8; 50]] {
            sample.extend_from_slice(
                &u32::try_from(nalu.len())
                    .expect("NAL の長さが u32 に収まること")
                    .to_be_bytes(),
            );
            sample.extend_from_slice(nalu);
        }

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        assert_video_encryption_round_trips(&mut track, &encryption, &sample, "H.264 の IDR");
    }

    /// 映像サンプルの暗号化と復号が往復することを確かめる補助
    ///
    /// `track` の subsample 状態を使い、暗号化で clear の範囲が変わらないことと、復号で
    /// 元のサンプルに戻ることを確かめる。`case` はテスト対象の名前で、失敗時のメッセージに
    /// だけ使う。
    fn assert_video_encryption_round_trips(
        track: &mut CmafVideoTrack,
        encryption: &LiveEncryption,
        sample: &[u8],
        case: &str,
    ) {
        let (payload, cenc) = test_encrypt_video_sample(track, encryption, sample)
            .unwrap_or_else(|e| panic!("{case} の映像サンプルを暗号化できること: {e}"));

        let map = cenc
            .subsample_map
            .as_ref()
            .unwrap_or_else(|| panic!("{case}: subsample map を持つこと"));
        assert_eq!(
            map.counts.len(),
            1,
            "{case}: LOCMAF の cenc は 1 サンプル 1 エントリであること"
        );
        // AV1 / VP9 は 16 バイト単位で保護する。H.264 / H.265 は VCL NAL のスライス
        // ヘッダを clear にした残りを保護するため、protected が 16 の倍数になるとは限らない
        let block_aligned = !matches!(track.subsample, Some(VideoSubsampleState::Nal { .. }));

        // clear の範囲が暗号化で変わらないことを確かめつつ、subsample を復元する
        let mut data_offset = 0usize;
        let mut subsamples = Vec::new();
        for subsample_index in 0..usize::from(map.counts[0]) {
            let clear = map.bytes_of_clear_data[subsample_index];
            let protected = map.bytes_of_protected_data[subsample_index];
            let clear_end = data_offset + usize::from(clear);
            assert_eq!(
                &payload[data_offset..clear_end],
                &sample[data_offset..clear_end],
                "{case}: clear の範囲が暗号化で変わらないこと"
            );
            if block_aligned {
                assert_eq!(
                    usize::try_from(protected).unwrap_or(usize::MAX) % 16,
                    0,
                    "{case}: protected の長さが 16 の倍数であること"
                );
            }
            subsamples.push(Subsample {
                bytes_of_clear_data: clear,
                bytes_of_protected_data: protected,
            });
            data_offset = clear_end + usize::try_from(protected).unwrap_or(usize::MAX);
        }
        assert_eq!(
            data_offset,
            sample.len(),
            "{case}: subsample の合計がサンプル長と一致すること"
        );
        // 保護区間が無いサンプル (16 バイト未満のタイル / フレームや、VCL NAL を含まない
        // サンプル) は全体が clear になり、暗号化してもバイト列は変わらない
        let protected_total: usize = subsamples
            .iter()
            .map(|subsample| {
                usize::try_from(subsample.bytes_of_protected_data).unwrap_or(usize::MAX)
            })
            .sum();
        if protected_total == 0 {
            assert_eq!(
                payload, sample,
                "{case}: 保護区間が無ければ暗号文は平文と同じであること"
            );
        } else {
            assert_ne!(payload, sample, "{case}: 暗号文が平文と異なること");
        }

        let sample_encryption = SampleEncryption {
            iv: cenc.initialization_vectors.clone(),
            subsamples,
        };
        let decrypted = cenc::decrypt_sample(
            &encryption.key,
            &encryption.track,
            &sample_encryption,
            &payload,
        )
        .unwrap_or_else(|e| panic!("{case}: 復号できること: {e}"));
        assert_eq!(
            decrypted, sample,
            "{case}: 復号すると元のサンプルに戻ること"
        );
    }

    /// テスト用の ClearKey 暗号化設定を作る
    fn test_live_encryption() -> LiveEncryption {
        const KID: [u8; 16] = [0x42; 16];
        const KEY: [u8; 16] = [0x24; 16];
        let track = TrackEncryption::cenc(KID, LIVE_LOCMAF_PER_SAMPLE_IV_SIZE)
            .expect("8 バイト IV の cenc を作れること");
        LiveEncryption {
            key: ClearKey::new(KID, KEY),
            tenc: locmaf_tenc_defaults(&track),
            track,
            pssh: moq_cenc::mp4::clear_key_pssh(KID),
        }
    }

    /// テスト用の映像 track を作る
    ///
    /// track の `codec` は暗号化の経路では使わないが、sample entry と食い違わないよう
    /// entry から決める。
    fn test_video_track(entry: SampleEntry, encryption: &LiveEncryption) -> CmafVideoTrack {
        let codec = match &entry {
            SampleEntry::Avc1(_) => VideoCodec::H264,
            SampleEntry::Hvc1(_) | SampleEntry::Hev1(_) => VideoCodec::H265,
            SampleEntry::Av01(_) => VideoCodec::Av1,
            SampleEntry::Vp09(_) => VideoCodec::Vp9,
            _ => panic!("暗号化に対応した映像の sample entry であること"),
        };
        let subsample = video_subsample_state(&entry);
        let protected = protect_entry(&entry, encryption).expect("sample entry を保護できること");
        CmafVideoTrack {
            from_encoder: true,
            sample_entry: Some(protected),
            codec,
            timescale: 90_000,
            duration: 3_000,
            writer: DeferredTrackWriter::Locmaf(LocmafWriter::new()),
            subsample,
        }
    }

    /// テスト用に 1 サンプル分の映像を暗号化する
    ///
    /// `track` の subsample 状態を更新しながら 1 サンプルを暗号化する。
    fn test_encrypt_video_sample(
        track: &mut CmafVideoTrack,
        encryption: &LiveEncryption,
        sample: &[u8],
    ) -> Result<(Vec<u8>, LocmafCenc)> {
        let subsamples = track
            .subsample
            .as_mut()
            .expect("テスト用 track は subsample 状態を持つこと")
            .subsamples(sample)?;
        encrypt_locmaf_sample(encryption, sample, subsamples)
    }

    /// テスト用に AV1 の sample entry を組み立てる
    ///
    /// `config_obus` は AV1 の Sequence Header OBU を含む config OBUs である。
    fn test_av1_sample_entry(config_obus: &[u8]) -> SampleEntry {
        use shiguredo_mp4::bitstream::av1::{
            Av1SampleEntryConfig, build_av01_box_from_config_obus,
        };

        SampleEntry::Av01(
            build_av01_box_from_config_obus(
                config_obus,
                &Av1SampleEntryConfig {
                    initial_presentation_delay_minus_one: None,
                },
            )
            .expect("AV1 の sample entry を作れること"),
        )
    }

    /// テスト用に VP9 の sample entry を組み立てる
    ///
    /// `header` は解像度を含むキーフレームの VP9 frame header である。
    fn test_vp9_sample_entry(
        header: &shiguredo_mp4::bitstream::vp9::Vp9FrameHeader,
    ) -> SampleEntry {
        use shiguredo_mp4::bitstream::vp9::{Vp9FrameSize, Vp9SampleEntryConfig, build_vp09_box};

        let Vp9FrameSize::Resolved { width, height } = header.frame_size else {
            panic!("キーフレームの frame size が header に載っていること");
        };
        SampleEntry::Vp09(
            build_vp09_box(
                header,
                &Vp9SampleEntryConfig {
                    level: Vp9SampleEntryConfig::LEVEL_UNDEFINED,
                    colour_primaries: Vp9SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
                    transfer_characteristics:
                        Vp9SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
                    matrix_coefficients: Vp9SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
                    width: u16::try_from(width).expect("VP9 の幅が u16 に収まること"),
                    height: u16::try_from(height).expect("VP9 の高さが u16 に収まること"),
                },
            )
            .expect("VP9 の sample entry を作れること"),
        )
    }

    /// 実エンコーダの AV1 出力で暗号化と復号が往復すること
    ///
    /// libaom で 2 フレームをエンコードし、1 フレーム目 (キーフレーム、Sequence Header を
    /// 含む) と 2 フレーム目 (inter frame) のそれぞれについて、subsample の合計がサンプル
    /// 長と一致し、復号で元に戻ることを確かめる。参照フレームの状態をサンプルをまたいで
    /// 保持できることもここで確かめる。
    #[test]
    fn av1_live_locmaf_encryption_round_trips() {
        let mut encoder = crate::encoder::av1::Av1Encoder::new(64, 48, 30, 500, 30)
            .expect("AV1 エンコーダを作成できること");
        let frames = encoder
            .encode(&crate::encoder::test_frame(64, 48), 0, true)
            .expect("キーフレームをエンコードできること");
        let keyframe = frames.first().expect("キーフレームが出力されること");
        let config = keyframe
            .video_config
            .as_ref()
            .expect("キーフレームが Sequence Header を持つこと");
        let entry = test_av1_sample_entry(config);

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        assert_video_encryption_round_trips(
            &mut track,
            &encryption,
            &keyframe.data,
            "AV1 のキーフレーム",
        );

        let frames = encoder
            .encode(&crate::encoder::test_frame(64, 48), 33_333, false)
            .expect("inter frame をエンコードできること");
        let inter = frames.first().expect("inter frame が出力されること");
        assert_video_encryption_round_trips(
            &mut track,
            &encryption,
            &inter.data,
            "AV1 の inter frame",
        );
    }

    /// 実エンコーダの大きな AV1 フレームで protected が発生すること
    ///
    /// 64x48 の単色に近いフレームはタイルが 16 バイト未満になり、仕様どおり全体が clear
    /// になる。640x360 の細かいパターンならタイルが 16 バイトを超えるため、subsample の
    /// 保護区間が実際に生じることを確かめられる。
    #[test]
    fn av1_live_locmaf_encryption_protects_a_large_frame() {
        let mut encoder = crate::encoder::av1::Av1Encoder::new(640, 360, 30, 2_000, 30)
            .expect("AV1 エンコーダを作成できること");
        let frames = encoder
            .encode(&crate::encoder::test_frame(640, 360), 0, true)
            .expect("キーフレームをエンコードできること");
        let keyframe = frames.first().expect("キーフレームが出力されること");
        let config = keyframe
            .video_config
            .as_ref()
            .expect("キーフレームが Sequence Header を持つこと");
        let entry = test_av1_sample_entry(config);

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
            .expect("映像サンプルを暗号化できること");
        let map = cenc
            .subsample_map
            .as_ref()
            .expect("AV1 の subsample map を持つこと");
        let protected_total: usize = map
            .bytes_of_protected_data
            .iter()
            .map(|value| usize::try_from(*value).expect("u32 が usize に収まること"))
            .sum();
        assert!(
            protected_total >= 16,
            "640x360 のキーフレームは 16 バイト以上の保護区間を持つこと: {protected_total}"
        );
        assert_ne!(
            payload, keyframe.data,
            "保護区間があれば暗号文が平文と異なること"
        );
    }

    /// 実エンコーダの VP9 出力で暗号化と復号が往復すること
    ///
    /// libvpx の VP9 でキーフレームと inter frame をエンコードし、それぞれについて
    /// subsample の合計がサンプル長と一致し、復号で元に戻ることを確かめる。
    #[test]
    fn vp9_live_locmaf_encryption_round_trips() {
        use shiguredo_mp4::bitstream::vp9::parse_frame_header;

        let mut encoder = crate::encoder::vpx::VpxEncoder::new(
            crate::encoder::vpx::VpxCodec::Vp9,
            64,
            48,
            30,
            500,
            30,
        )
        .expect("VP9 エンコーダを作成できること");
        let frames = encoder
            .encode(&crate::encoder::test_frame(64, 48), 0, true)
            .expect("キーフレームをエンコードできること");
        let keyframe = frames.first().expect("キーフレームが出力されること");
        let header =
            parse_frame_header(&keyframe.data).expect("VP9 の frame header を解析できること");
        let entry = test_vp9_sample_entry(&header);

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        assert_video_encryption_round_trips(
            &mut track,
            &encryption,
            &keyframe.data,
            "VP9 のキーフレーム",
        );

        let frames = encoder
            .encode(&crate::encoder::test_frame(64, 48), 33_333, false)
            .expect("inter frame をエンコードできること");
        let inter = frames.first().expect("inter frame が出力されること");
        assert_video_encryption_round_trips(
            &mut track,
            &encryption,
            &inter.data,
            "VP9 の inter frame",
        );
    }

    /// 復号した AV1 サンプルがデコーダで再生できること
    ///
    /// 暗号化したキーフレームを復号し、そのまま AV1 デコーダへ渡して 1 フレーム以上
    /// デコードできることを確かめる。subsample の clear 範囲が仕様どおりであれば、復号した
    /// バイト列は元のビットストリームと一致するため、デコーダも初期化できる。
    #[test]
    fn av1_decrypted_sample_decodes() {
        let mut encoder = crate::encoder::av1::Av1Encoder::new(320, 180, 30, 500, 30)
            .expect("AV1 エンコーダを作成できること");
        let frames = encoder
            .encode(&crate::encoder::test_frame(320, 180), 0, true)
            .expect("キーフレームをエンコードできること");
        let keyframe = frames.first().expect("キーフレームが出力されること");
        let config = keyframe
            .video_config
            .as_ref()
            .expect("キーフレームが Sequence Header を持つこと");
        let entry = test_av1_sample_entry(config);

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
            .expect("映像サンプルを暗号化できること");
        let map = cenc
            .subsample_map
            .as_ref()
            .expect("subsample map を持つこと");
        let mut subsamples = Vec::new();
        for index in 0..usize::from(map.counts[0]) {
            subsamples.push(Subsample {
                bytes_of_clear_data: map.bytes_of_clear_data[index],
                bytes_of_protected_data: map.bytes_of_protected_data[index],
            });
        }
        let decrypted = cenc::decrypt_sample(
            &encryption.key,
            &encryption.track,
            &SampleEncryption {
                iv: cenc.initialization_vectors.clone(),
                subsamples,
            },
            &payload,
        )
        .expect("復号できること");
        assert_eq!(
            decrypted, keyframe.data,
            "復号すると元の AV1 サンプルに戻ること"
        );

        let mut decoder = moq_codec::av1::Av1Decoder::new().expect("AV1 デコーダを作成できること");
        let decoded = decoder
            .decode(&decrypted, None)
            .expect("復号したサンプルをデコードできること");
        let frame = decoded
            .first()
            .expect("デコード結果が 1 フレーム以上あること");
        assert_eq!(frame.width, 320, "デコードした幅が一致すること");
        assert_eq!(frame.height, 180, "デコードした高さが一致すること");
    }

    /// 復号した VP9 サンプルがデコーダで再生できること
    ///
    /// 暗号化した VP9 のキーフレームを復号し、libvpx のデコーダへ渡して 1 フレーム以上
    /// デコードできることを確かめる。uncompressed header が clear であれば、復号した
    /// バイト列は元のビットストリームと一致するため、デコーダも初期化できる。
    #[test]
    fn vp9_decrypted_sample_decodes() {
        use shiguredo_libvpx::{Decoder, DecoderCodec, DecoderConfig};
        use shiguredo_mp4::bitstream::vp9::parse_frame_header;

        let mut encoder = crate::encoder::vpx::VpxEncoder::new(
            crate::encoder::vpx::VpxCodec::Vp9,
            320,
            180,
            30,
            500,
            30,
        )
        .expect("VP9 エンコーダを作成できること");
        let frames = encoder
            .encode(&crate::encoder::test_frame(320, 180), 0, true)
            .expect("キーフレームをエンコードできること");
        let keyframe = frames.first().expect("キーフレームが出力されること");
        let header =
            parse_frame_header(&keyframe.data).expect("VP9 の frame header を解析できること");
        let entry = test_vp9_sample_entry(&header);

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
            .expect("映像サンプルを暗号化できること");
        let map = cenc
            .subsample_map
            .as_ref()
            .expect("subsample map を持つこと");
        let mut subsamples = Vec::new();
        for index in 0..usize::from(map.counts[0]) {
            subsamples.push(Subsample {
                bytes_of_clear_data: map.bytes_of_clear_data[index],
                bytes_of_protected_data: map.bytes_of_protected_data[index],
            });
        }
        let decrypted = cenc::decrypt_sample(
            &encryption.key,
            &encryption.track,
            &SampleEncryption {
                iv: cenc.initialization_vectors.clone(),
                subsamples,
            },
            &payload,
        )
        .expect("復号できること");
        assert_eq!(
            decrypted, keyframe.data,
            "復号すると元の VP9 サンプルに戻ること"
        );

        let mut decoder = Decoder::new(DecoderConfig::new(DecoderCodec::Vp9))
            .expect("VP9 デコーダを作成できること");
        decoder
            .decode(&decrypted)
            .expect("復号したサンプルをデコードできること");
        let frame = decoder
            .next_frame()
            .expect("デコード結果を取り出せること")
            .expect("デコード結果が 1 フレーム以上あること");
        assert_eq!(frame.width(), 320, "デコードした幅が一致すること");
        assert_eq!(frame.height(), 180, "デコードした高さが一致すること");
    }

    /// 実エンコーダの AV1 マルチタイルフレームでタイル境界を求められること
    ///
    /// libaom にタイル列を 2、行を 2 に分けさせると、`tile_group_obu` に
    /// `tile_size_minus_1` が現れる。1 タイルのフレームではこの経路を通らないため、
    /// マルチタイルで subsample の合計がサンプル長と一致し、復号で元に戻ることを確かめる。
    #[test]
    fn av1_live_locmaf_encryption_handles_multiple_tiles() {
        use shiguredo_aom::{
            AomRational, Encoder, EncoderConfig, ImageData, ImageFormat, RateControlMode, Usage,
        };

        let mut config = EncoderConfig::new(640, 360, ImageFormat::Nv12);
        config.g_usage = Usage::Realtime;
        config.rc_end_usage = RateControlMode::Cbr;
        config.rc_target_bitrate = 2_000;
        config.g_timebase = AomRational { num: 1, den: 30 };
        config.g_threads = Some(4);
        config.cpu_used = Some(8);
        config.kf_max_dist = Some(30);
        config.kf_min_dist = Some(0);
        // 2x2 のタイルに分ける (どちらも log2 の値)
        config.tile_columns = Some(1);
        config.tile_rows = Some(1);
        let mut encoder = Encoder::new(config).expect("AV1 エンコーダを作成できること");

        let frame = crate::encoder::test_frame(640, 360);
        let image = ImageData::Nv12 {
            y: &frame.data,
            uv: frame.uv_data.as_deref().unwrap_or(&[]),
        };
        encoder
            .encode(
                &image,
                &shiguredo_aom::EncodeOptions {
                    force_keyframe: true,
                },
            )
            .expect("キーフレームをエンコードできること");
        let encoded = encoder.next_frame().expect("キーフレームが出力されること");
        let data = encoded
            .data()
            .expect("エンコード結果を取り出せること")
            .to_vec();
        assert!(
            encoded.is_keyframe(),
            "先頭フレームがキーフレームであること"
        );
        let sequence_header = crate::encoder::av1::extract_av1_sequence_header(&data)
            .expect("キーフレームが Sequence Header を持つこと");
        let entry = test_av1_sample_entry(&sequence_header);

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        assert_video_encryption_round_trips(&mut track, &encryption, &data, "AV1 のマルチタイル");
        let map = {
            let (_, cenc) = test_encrypt_video_sample(&mut track, &encryption, &data)
                .expect("映像サンプルを暗号化できること");
            cenc.subsample_map.expect("subsample map を持つこと")
        };
        let protected_regions = map
            .bytes_of_protected_data
            .iter()
            .filter(|value| **value > 0)
            .count();
        assert!(
            protected_regions >= 4,
            "2x2 のタイルそれぞれに保護区間ができること: {protected_regions}"
        );
        // 2 番目以降のタイルは `tile_size_minus_1` を先頭に持つ。その分が clear として
        // 各 subsample の `BytesOfClearData` に現れる
        assert!(
            map.bytes_of_clear_data
                .iter()
                .skip(1)
                .any(|value| *value > 0),
            "2 番目以降のタイルの tile_size_minus_1 が clear に含まれること: {:?}",
            map.bytes_of_clear_data
        );
    }

    /// 実エンコーダの大きな VP9 フレームで protected が発生すること
    ///
    /// 小さなフレームは uncompressed header が大半を占め、仕様どおり全体が clear になる。
    /// 640x360 の細かいパターンならタイルデータが 16 バイトを超えるため、保護区間が実際に
    /// 生じることを確かめられる。
    #[test]
    fn vp9_live_locmaf_encryption_protects_a_large_frame() {
        use shiguredo_mp4::bitstream::vp9::parse_frame_header;

        let mut encoder = crate::encoder::vpx::VpxEncoder::new(
            crate::encoder::vpx::VpxCodec::Vp9,
            640,
            360,
            30,
            2_000,
            30,
        )
        .expect("VP9 エンコーダを作成できること");
        let frames = encoder
            .encode(&crate::encoder::test_frame(640, 360), 0, true)
            .expect("キーフレームをエンコードできること");
        let keyframe = frames.first().expect("キーフレームが出力されること");
        let header =
            parse_frame_header(&keyframe.data).expect("VP9 の frame header を解析できること");
        let entry = test_vp9_sample_entry(&header);

        let encryption = test_live_encryption();
        let mut track = test_video_track(entry, &encryption);
        let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
            .expect("映像サンプルを暗号化できること");
        let map = cenc
            .subsample_map
            .as_ref()
            .expect("VP9 の subsample map を持つこと");
        let protected_total: usize = map
            .bytes_of_protected_data
            .iter()
            .map(|value| usize::try_from(*value).expect("u32 が usize に収まること"))
            .sum();
        assert!(
            protected_total >= 16,
            "640x360 のキーフレームは 16 バイト以上の保護区間を持つこと: {protected_total}"
        );
        assert_ne!(
            payload, keyframe.data,
            "保護区間があれば暗号文が平文と異なること"
        );
    }

    /// ライブ LOCMAF の音声暗号化が復号で元に戻ること
    ///
    /// Opus の sample entry を `enca` に置き換え、full-sample で暗号化したサンプルが
    /// 復号で元に戻ることを確かめる。
    #[test]
    fn live_locmaf_audio_encryption_round_trips() {
        use crate::cli::AudioCodec;

        const CLEAR_KEY: &str =
            "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
        let config = config_with(&[
            "--packaging",
            "locmaf",
            "--no-video",
            "--clear-key",
            CLEAR_KEY,
        ]);
        let encryption = live_encryption(&config)
            .expect("ClearKey の暗号化設定を組み立てられること")
            .expect("ClearKey が設定されること");
        let encoder = AudioEncoder::new(AudioCodec::Opus, 48_000, 1, 64)
            .expect("Opus エンコーダを作れること");
        let audio_config = encoder
            .audio_config(48_000, 1)
            .expect("Opus の設定を組み立てられること");
        let audio = PreparedAudioEncoder {
            encoder: Some(encoder),
            samples_per_frame: Some(960),
            timescale: None,
            config_bytes: Some(audio_config),
        };
        let track = new_cmaf_audio_track(&config, &audio, Some(&encryption))
            .expect("LOCMAF の音声 track を組み立てられること");
        assert!(
            matches!(track.sample_entry, SampleEntry::Enca(_)),
            "音声の sample entry が enca に置き換わること"
        );

        let data = [0x01, 0x02, 0x03, 0x04, 0x05];
        let (payload, cenc) = encrypt_locmaf_sample(&encryption, &data, Vec::new())
            .expect("音声サンプルを暗号化できること");
        assert_ne!(payload, data, "暗号文が平文と異なること");
        let sample_encryption = SampleEncryption {
            iv: cenc.initialization_vectors,
            subsamples: Vec::new(),
        };
        let decrypted = cenc::decrypt_sample(
            &encryption.key,
            &encryption.track,
            &sample_encryption,
            &payload,
        )
        .expect("復号できること");
        assert_eq!(decrypted, data, "復号すると元のサンプルに戻ること");
    }

    /// テスト用に、LOCMAF の音声 track だけを持つ配信状態を作る
    fn test_locmaf_audio_publish_state(encryption: Option<LiveEncryption>) -> CmafPublishState {
        use crate::cli::AudioCodec;

        let config = config_with(&["--packaging", "locmaf", "--no-video"]);
        let encoder = AudioEncoder::new(AudioCodec::Opus, 48_000, 1, 64)
            .expect("Opus エンコーダを作れること");
        let audio_config = encoder
            .audio_config(48_000, 1)
            .expect("Opus の設定を組み立てられること");
        let audio = PreparedAudioEncoder {
            encoder: Some(encoder),
            samples_per_frame: Some(960),
            timescale: None,
            config_bytes: Some(audio_config),
        };
        let track = new_cmaf_audio_track(&config, &audio, encryption.as_ref())
            .expect("LOCMAF の音声 track を組み立てられること");
        CmafPublishState {
            packaging: Packaging::Locmaf,
            gate: CmafCatalogGate::new(false, true),
            buffer: CmafMediaBuffer::default(),
            video: None,
            audio: Some(track),
            encryption,
        }
    }

    /// 入力が尽きたときに送る最後の音声チャンクが LOCMAF の Object として組み立てられること
    ///
    /// ライブ LOCMAF の音声も音声エンコーダを通り、フェードのために 1 チャンクを保持している。
    /// 入力が尽きたら [`flush_locmaf_audio_fade`] がそのチャンクを [`build_locmaf_audio_chunk`]
    /// で Object に組み立てて送る。ここで組み立てられないと最後の 1 フレームが無言で失われる。
    #[test]
    fn the_final_audio_chunk_becomes_a_locmaf_object() {
        use shiguredo_moqt::locmaf::LocmafHeaderKind;

        /// 音声サンプル 1 件分のエンコード済み bytes
        const SAMPLE: [u8; 5] = [0x01, 0x02, 0x03, 0x04, 0x05];

        // 平文の配信ではサンプルをそのまま 1 sample の chunk にする
        let mut cmaf = Some(test_locmaf_audio_publish_state(None));
        let first = build_locmaf_audio_chunk(&mut cmaf, &SAMPLE, 960)
            .expect("最後の音声チャンクを LOCMAF の chunk に組み立てられること");
        assert_eq!(first.mdat_payload, SAMPLE, "サンプルがそのまま入ること");
        assert_eq!(
            first.base_media_decode_time, 960,
            "BMDT が保持していた TIMESTAMP であること"
        );
        assert_eq!(first.sequence_number, 1, "最初の chunk であること");
        assert_eq!(
            first.sample_flags,
            vec![cmaf_packaging::sample_flags(true).get()],
            "音声の sample が同期 sample として印を付けられること"
        );
        assert!(first.cenc.is_none(), "平文の配信では cenc を持たないこと");

        // 保持していた chunk は開いている Group の続きであり、Object を組み立てて送る。
        // 参照状態が無いとき (Group の先頭、rawBoxes の直後) は full header で出すため、
        // 何も送っていないこの状態では最初の Object が full header になる
        // (draft-einarsson-moq-locmaf-02 §7.1 / §9.3)
        let mut state = LocmafGroupState::new(locmaf_track_defaults(48_000, *b"soun", None));
        let object = encode_locmaf_object(&mut state, &first)
            .expect("最後の chunk から Object を組み立てられること");
        assert_eq!(
            object.header_kind(),
            Some(LocmafHeaderKind::Full),
            "group の最初の Object は full header であること"
        );
        assert!(
            !object
                .encode()
                .expect("Object を bytes にできること")
                .is_empty(),
            "送る payload が空でないこと"
        );
        let second = build_locmaf_audio_chunk(&mut cmaf, &SAMPLE, 1_920)
            .expect("続く音声チャンクを LOCMAF の chunk に組み立てられること");
        assert_eq!(
            second.sequence_number, 2,
            "chunk の sequence_number が進むこと"
        );

        // 暗号化する配信では full-sample 暗号化になり、mdat の payload が変わる
        let mut cmaf = Some(test_locmaf_audio_publish_state(
            Some(test_live_encryption()),
        ));
        let encrypted = build_locmaf_audio_chunk(&mut cmaf, &SAMPLE, 960)
            .expect("暗号化する track でも最後の音声チャンクを組み立てられること");
        let cenc = encrypted
            .cenc
            .as_ref()
            .expect("暗号化する track は cenc を持つこと");
        assert_eq!(
            cenc.per_sample_iv_size, LIVE_LOCMAF_PER_SAMPLE_IV_SIZE,
            "per-sample IV が live LOCMAF の 8 バイトであること"
        );
        assert!(
            cenc.subsample_map.is_none(),
            "音声は full-sample 暗号化であること"
        );
        assert_ne!(
            encrypted.mdat_payload, SAMPLE,
            "暗号化した payload が平文と異なること"
        );
        assert_eq!(
            cenc.initialization_vectors.len(),
            usize::from(LIVE_LOCMAF_PER_SAMPLE_IV_SIZE),
            "IV が cenc に載ること"
        );
    }

    /// live LOCMAF の音声の decode timeline が capture の揺れを吸収すること
    ///
    /// live capture の TIMESTAMP は数百マイクロ秒揺れる。そのまま BMDT にすると、delta
    /// header は直前の chunk の尺から BMDT を導出するため (draft-einarsson-moq-locmaf-02
    /// §12.2) 毎回 full header に落ちる。半チャンク以内のずれは直前の終端に揃え、chunk を
    /// 取りこぼしたときは TIMESTAMP をそのまま使って full header で再開する。
    #[test]
    fn live_locmaf_audio_timeline_absorbs_capture_jitter() {
        use shiguredo_moqt::locmaf::LocmafHeaderKind;

        /// 音声サンプル 1 件分のエンコード済み bytes
        const SAMPLE: [u8; 5] = [0x01, 0x02, 0x03, 0x04, 0x05];
        /// live capture の音声 track の timescale (Unix epoch マイクロ秒)
        const TIMESCALE: u32 = 1_000_000;

        let mut cmaf = Some(test_locmaf_audio_publish_state(None));
        let mut state = LocmafGroupState::new(locmaf_track_defaults(TIMESCALE, *b"soun", None));
        // 1 件目は TIMESTAMP をそのまま使う
        let first = build_locmaf_audio_chunk(&mut cmaf, &SAMPLE, 1_000_000)
            .expect("1 件目の chunk を組み立てられること");
        assert_eq!(
            first.base_media_decode_time, 1_000_000,
            "1 件目は TIMESTAMP をそのまま BMDT にすること"
        );
        let object =
            encode_locmaf_object(&mut state, &first).expect("1 件目の Object を組み立てられること");
        assert_eq!(
            object.header_kind(),
            Some(LocmafHeaderKind::Full),
            "Group の先頭は full header であること"
        );
        // 2 件目は capture の時計で +230 us 揺れている。直前の終端へ揃える
        let second = build_locmaf_audio_chunk(&mut cmaf, &SAMPLE, 1_020_230)
            .expect("2 件目の chunk を組み立てられること");
        assert_eq!(
            second.base_media_decode_time, 1_020_000,
            "半チャンク以内の揺れは直前の終端へ揃えること"
        );
        let object = encode_locmaf_object(&mut state, &second)
            .expect("2 件目の Object を組み立てられること");
        assert_eq!(
            object.header_kind(),
            Some(LocmafHeaderKind::Delta),
            "揃えた chunk は delta header で送れること"
        );
        // 1 chunk 分を取りこぼした場合は不連続として TIMESTAMP をそのまま使う
        let skipped = build_locmaf_audio_chunk(&mut cmaf, &SAMPLE, 1_060_180)
            .expect("取りこぼし後の chunk を組み立てられること");
        assert_eq!(
            skipped.base_media_decode_time, 1_060_180,
            "1 chunk を超えるずれは TIMESTAMP をそのまま使うこと"
        );
        let object = encode_locmaf_object(&mut state, &skipped)
            .expect("取りこぼし後の Object を組み立てられること");
        assert_eq!(
            object.header_kind(),
            Some(LocmafHeaderKind::Full),
            "不連続の chunk は full header で再開すること"
        );
        // 不連続の後も、直前の chunk の終端から揺れを吸収する
        let resumed = build_locmaf_audio_chunk(&mut cmaf, &SAMPLE, 1_080_300)
            .expect("不連続の次の chunk を組み立てられること");
        assert_eq!(
            resumed.base_media_decode_time, 1_080_180,
            "不連続の次の chunk は直前の chunk の終端から揃えること"
        );
    }

    /// LOCMAF の音声 Group が映像のキーフレーム境界に揃うこと
    ///
    /// draft-einarsson-moq-locmaf-02 §3: 「Audio MOQT groups typically have the same
    /// duration as the video MOQT groups with which they will be muxed, to enable joint
    /// tune-in.」ライブ LOCMAF の音声は 1 sample ごとに Group を進めず、映像の Group が
    /// 進んだときだけ新しい Group を始める。
    #[test]
    fn locmaf_audio_groups_follow_video_keyframes() {
        let mut grouping = LocmafAudioGrouping::new();
        let boundary = |started_video_group_id, writer_open, timestamp| LocmafAudioGroupBoundary {
            video_enabled: true,
            started_video_group_id,
            writer_open,
            timestamp,
            timescale: 1_000_000,
            gop_duration_ms: 2_000,
        };

        // 最初の Object は開いている Subgroup writer が無いため Group を始める
        assert!(
            grouping.starts_group(boundary(None, false, 0)),
            "最初の Object で Group を始めること"
        );
        // 同じ映像 Group の間は、時間が窓を超えても Group を進めない (1 Object = 1 Group ではない)
        assert!(
            !grouping.starts_group(boundary(None, true, 3_000_000)),
            "映像の境界が来るまで同じ Group に載せること"
        );
        // 映像のキーフレームで Group が始まったら、次の音声 Object から新しい Group にする
        assert!(
            grouping.starts_group(boundary(Some(10), true, 3_020_000)),
            "映像のキーフレーム境界で Group を始めること"
        );
        // 同じ映像 Group に続く Object は同じ Group に載る
        assert!(
            !grouping.starts_group(boundary(Some(10), true, 3_040_000)),
            "同じ映像 Group の Object は同じ Group に載せること"
        );
        assert!(
            !grouping.starts_group(boundary(Some(10), true, 3_060_000)),
            "同じ映像 Group の Object は同じ Group に載せること"
        );
        // 次のキーフレーム境界でも Group を始める
        assert!(
            grouping.starts_group(boundary(Some(11), true, 5_020_000)),
            "次のキーフレーム境界で Group を始めること"
        );
    }

    /// 映像を配信しないときは時間窓 (`--gop-duration`) で音声 Group を区切ること
    #[test]
    fn locmaf_audio_groups_fall_back_to_the_time_window() {
        let mut grouping = LocmafAudioGrouping::new();
        let boundary = |writer_open, timestamp, timescale| LocmafAudioGroupBoundary {
            video_enabled: false,
            started_video_group_id: None,
            writer_open,
            timestamp,
            timescale,
            gop_duration_ms: 2_000,
        };

        // マイクロ秒の TIMESTAMP では 2 秒の窓が 2,000,000 になる
        assert!(
            grouping.starts_group(boundary(false, 1_000_000, 1_000_000)),
            "先頭の Object で Group を始めること"
        );
        assert!(
            !grouping.starts_group(boundary(true, 2_980_000, 1_000_000)),
            "窓の中の Object は同じ Group に載せること"
        );
        assert!(
            grouping.starts_group(boundary(true, 3_000_000, 1_000_000)),
            "窓 (2 秒) を過ぎた最初の Object で Group を始めること"
        );
        assert!(
            !grouping.starts_group(boundary(true, 4_980_000, 1_000_000)),
            "新しい Group の起点から数え直すこと"
        );
        assert!(
            grouping.starts_group(boundary(true, 5_000_000, 1_000_000)),
            "新しい Group の起点から 2 秒で区切ること"
        );

        // 窓の長さは track の timescale へ換算する。48 kHz では 2 秒が 96,000 になる
        let mut audio_timescale = LocmafAudioGrouping::new();
        assert!(
            audio_timescale.starts_group(boundary(false, 0, 48_000)),
            "先頭の Object で Group を始めること"
        );
        assert!(
            !audio_timescale.starts_group(boundary(true, 95_999, 48_000)),
            "timescale がマイクロ秒でなくても窓を換算すること"
        );
        assert!(
            audio_timescale.starts_group(boundary(true, 96_000, 48_000)),
            "換算した窓の境界で Group を始めること"
        );
        // TIMESTAMP が戻ったら (入力の周回など) 連続した時間軸として扱わず境界にする
        assert!(
            audio_timescale.starts_group(boundary(true, 10_000, 48_000)),
            "TIMESTAMP が戻ったら Group を始めること"
        );
    }

    /// 時間窓で区切ったときに音声 Group の数が期待どおりになること
    #[test]
    fn the_time_window_produces_the_expected_number_of_audio_groups() {
        let mut grouping = LocmafAudioGrouping::new();
        let mut groups = 0u64;
        // 20 ms ごとの Object を 6 秒ぶん送る。2 秒の窓なので 3 Group になる
        for index in 0..300u64 {
            let starts = grouping.starts_group(LocmafAudioGroupBoundary {
                video_enabled: false,
                started_video_group_id: None,
                writer_open: index > 0,
                timestamp: index * 20_000,
                timescale: 1_000_000,
                gop_duration_ms: 2_000,
            });
            if starts {
                groups += 1;
            }
        }
        assert_eq!(groups, 3, "2 秒の窓で 6 秒ぶん送ると 3 Group になること");
    }

    /// Subgroup writer が無いときは必ず新しい音声 Group を始めること
    ///
    /// peer が Subgroup を reset した後や session を移行した後は writer を捨てるため、
    /// 次の Object で Group を開き直さないと Object を送れない。
    #[test]
    fn locmaf_audio_group_starts_when_no_subgroup_stream_is_open() {
        let mut grouping = LocmafAudioGrouping::new();
        let boundary = |writer_open, timestamp| LocmafAudioGroupBoundary {
            video_enabled: false,
            started_video_group_id: None,
            writer_open,
            timestamp,
            timescale: 1_000_000,
            gop_duration_ms: 2_000,
        };
        assert!(
            grouping.starts_group(boundary(false, 0)),
            "writer が無い最初の Object で Group を始めること"
        );
        assert!(
            !grouping.starts_group(boundary(true, 20_000)),
            "writer がある間は同じ Group に載せること"
        );
        assert!(
            grouping.starts_group(boundary(false, 40_000)),
            "writer を捨てた後は Group を開き直すこと"
        );
        assert!(
            !grouping.starts_group(boundary(true, 60_000)),
            "開き直した Group に次の Object を載せること"
        );
    }

    /// 送った音声 Object がフレーム数と送信の遅れの統計に記録されること
    ///
    /// LOCMAF の音声は datagram / Subgroup の送信経路を通らないため、統計の更新を経路ごとに
    /// 書くと加算漏れが起きる。共通の [`record_audio_object_sent`] がフレーム数を加算し、
    /// フィルタを通過した Object だけ送信の遅れを記録することを固定する。
    #[test]
    fn record_audio_object_sent_counts_passed_objects() {
        let mut catch_up = AudioPublishCatchUp::new();
        let mut audio_frame_count = 0;
        record_audio_object_sent(
            &mut catch_up,
            &mut audio_frame_count,
            AudioSendTiming::WallClock {
                timestamp_us: 1_700_000_000_000_000,
                duration_us: 20_000,
            },
            AudioObjectSent {
                outcome: ObjectFilterOutcome::Pass,
                queued_wall_clock_ms: 1_700_000_000_000,
                completed_wall_clock_ms: 1_700_000_000_010,
            },
        );
        assert_eq!(audio_frame_count, 1, "送った Object を数えること");
        let stats = catch_up.snapshot();
        assert_eq!(stats.send_queue_frames, 0, "送信の記録が完了していること");
        assert_eq!(
            stats.send_lag_ms,
            Some(10),
            "読んでから送り終えるまでの遅れを観測すること"
        );

        // フィルタで Skip された Object もフレーム数には数える
        record_audio_object_sent(
            &mut catch_up,
            &mut audio_frame_count,
            AudioSendTiming::WallClock {
                timestamp_us: 1_700_000_000_020_000,
                duration_us: 20_000,
            },
            AudioObjectSent {
                outcome: ObjectFilterOutcome::Skip,
                queued_wall_clock_ms: 1_700_000_000_000,
                completed_wall_clock_ms: 1_700_000_000_020,
            },
        );
        assert_eq!(audio_frame_count, 2, "Skip した Object も数えること");
        assert_eq!(
            catch_up.snapshot().send_queue_frames,
            0,
            "Skip した Object は送信のキューへ入れないこと"
        );
    }

    /// TIMESTAMP がメディア時刻の音声 Object はフレーム数だけを数えること
    ///
    /// 再エンコードと CMAF 入力の TIMESTAMP は入力のメディア時刻であり、読んだ壁時計との差が
    /// 遅れにならないため、送信の遅れは記録しない。
    #[test]
    fn record_audio_object_sent_skips_media_timestamps() {
        let mut catch_up = AudioPublishCatchUp::new();
        let mut audio_frame_count = 0;
        record_audio_object_sent(
            &mut catch_up,
            &mut audio_frame_count,
            AudioSendTiming::Media,
            AudioObjectSent {
                outcome: ObjectFilterOutcome::Pass,
                queued_wall_clock_ms: 1_000,
                completed_wall_clock_ms: 1_010,
            },
        );
        assert_eq!(audio_frame_count, 1, "Object を数えること");
        let stats = catch_up.snapshot();
        assert!(
            stats.send_lag_ms.is_none(),
            "メディア時刻では送信の遅れを記録しないこと"
        );
        assert_eq!(stats.send_queue_frames, 0, "送信のキューへ入れないこと");
    }

    /// `Config` を直接組み立てても `--clear-key` と packaging の整合を検査すること
    ///
    /// CLI は `--clear-key` に `--packaging locmaf` を要求するが、[`Config`] は公開 API でも
    /// あるため、pipeline でも同じ条件を検査する。
    #[test]
    fn validate_clear_key_config_rejects_non_locmaf_packaging() {
        const CLEAR_KEY: &str =
            "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
        let mut config = config_with(&[
            "--packaging",
            "locmaf",
            "--no-video",
            "--clear-key",
            CLEAR_KEY,
        ]);
        assert!(
            validate_clear_key_config(&config).is_ok(),
            "locmaf のときは通ること"
        );
        for packaging in [Packaging::Loc, Packaging::Cmaf] {
            config.packaging = packaging;
            let error = validate_clear_key_config(&config)
                .expect_err("locmaf 以外の packaging では拒否されること");
            assert!(
                format!("{error}").contains("locmaf"),
                "packaging の誤りが分かるエラーであること: {error}"
            );
        }

        // エンコーダ経路の VP8 も、暗号化を有効にした時点で拒否する
        let mut config = config_with(&["--packaging", "locmaf", "--clear-key", CLEAR_KEY]);
        config.video_codec = VideoCodec::Vp8;
        let error = validate_clear_key_config(&config)
            .expect_err("VP8 の映像を暗号化しようとしたら拒否されること");
        assert!(
            format!("{error}").contains("VP8"),
            "コーデックの誤りが分かるエラーであること: {error}"
        );
    }

    /// LOCMAF 以外の packaging では ClearKey の暗号化設定を組み立てないこと
    ///
    /// 暗号化の設定を組み立ててしまうと、カタログだけが Content Protection を宣言し、
    /// サンプルは平文のまま配信される。カタログの組み立てはこの結果を使うため、ここで
    /// `None` になることを確かめる。
    #[test]
    fn live_encryption_is_disabled_outside_locmaf_packaging() {
        const CLEAR_KEY: &str =
            "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
        let mut config = config_with(&[
            "--packaging",
            "locmaf",
            "--no-video",
            "--clear-key",
            CLEAR_KEY,
        ]);
        assert!(
            live_encryption(&config)
                .expect("暗号化の設定を組み立てられること")
                .is_some(),
            "locmaf では暗号化の設定を組み立てること"
        );
        config.packaging = Packaging::Cmaf;
        assert!(
            live_encryption(&config)
                .expect("暗号化の設定を組み立てられること")
                .is_none(),
            "cmaf では暗号化の設定を組み立てないこと"
        );
    }

    /// 暗号化するエンコーダ経路で、subsample 暗号化に対応しない sample entry を拒否すること
    ///
    /// 起動時の gate ([`validate_clear_key_config`]) がエンコーダ経路の VP8 を弾くため、
    /// 公開された入口からは到達しない。対応外の sample entry のまま暗号化すると、カタログと
    /// init segment だけが保護を宣言してサンプルは平文で送ることになるため、最初のキーフレームを
    /// 受け取った時点で失敗することを固定する。
    #[test]
    fn record_cmaf_video_sample_entry_rejects_an_unsupported_entry() {
        let config = config_with(&[
            "--packaging",
            "locmaf",
            "--no-audio",
            "--video-codec",
            "vp8",
        ]);
        let inputs = PreparedInputs {
            mp4_reader: None,
            reencode_reader: None,
            cmaf_reader: None,
            cmaf_audio_reader: None,
        };
        // 対応外の sample entry (vp08) は VP8 のキーフレームからしか組み立てられないため、
        // 実際に 1 フレームをエンコードして入力にする
        let keyframe = encoder::test_frame(64, 64);
        let frame = encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
            .expect("VP8 エンコーダを生成できること")
            .encode(&keyframe, 0, true)
            .expect("VP8 のキーフレームをエンコードできること")
            .into_iter()
            .find(|frame| frame.is_keyframe)
            .expect("キーフレームが得られること");
        let track = new_cmaf_video_track(
            &config,
            &inputs,
            &PreparedVideoEncoder {
                encoder: Some(encoder::VideoEncoder::Vp8(
                    encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
                        .expect("VP8 エンコーダを生成できること"),
                )),
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 30,
            },
            None,
        )
        .expect("VP8 の映像 track を組み立てられること");
        let mut cmaf = CmafPublishState {
            packaging: Packaging::Locmaf,
            gate: CmafCatalogGate::new(true, false),
            buffer: CmafMediaBuffer::default(),
            video: Some(track),
            audio: None,
            encryption: Some(test_live_encryption()),
        };
        let error = record_cmaf_video_sample_entry(&mut cmaf, &frame)
            .expect_err("対応しない sample entry の暗号化は拒否されること");
        assert!(
            format!("{error}").contains("avc1"),
            "対応している sample entry が分かるエラーであること: {error}"
        );
        assert!(
            cmaf.video
                .as_ref()
                .is_some_and(|track| track.sample_entry.is_none()),
            "拒否した sample entry を track に残さないこと"
        );
    }

    /// ライブ LOCMAF の ClearKey がカタログの Content Protection に載ること
    #[test]
    fn prepare_catalog_tracks_adds_clearkey_content_protection() {
        use shiguredo_moqt::msf::CmsfScheme;

        use crate::cli::AudioCodec;

        const CLEAR_KEY: &str =
            "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
        let config = config_with(&[
            "--packaging",
            "locmaf",
            "--no-video",
            "--clear-key",
            CLEAR_KEY,
        ]);
        let inputs = PreparedInputs {
            mp4_reader: None,
            reencode_reader: None,
            cmaf_reader: None,
            cmaf_audio_reader: None,
        };
        let video = PreparedVideoEncoder {
            encoder: None,
            timescale: None,
            reencode_timescale: None,
            encode_width: 0,
            encode_height: 0,
            encode_fps: 0,
        };
        let encoder = AudioEncoder::new(AudioCodec::Opus, 48_000, 1, 64)
            .expect("Opus エンコーダを作れること");
        let audio = PreparedAudioEncoder {
            encoder: Some(encoder),
            samples_per_frame: Some(960),
            timescale: None,
            config_bytes: Some(Vec::new()),
        };

        let tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
            .expect("カタログのトラックを組み立てられること");
        assert_eq!(
            tracks.content_protections.len(),
            1,
            "音声 track の ClearKey entry を 1 つ持つこと"
        );
        let entry = &tracks.content_protections[0];
        assert_eq!(entry.ref_id, "cp-audio-0", "音声 track の refID であること");
        assert_eq!(
            entry.default_kids,
            vec!["01234567-89ab-cdef-0123-456789abcdef".to_string()],
            "KID が defaultKID に載ること"
        );
        assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
        assert_eq!(
            entry.drm_system.system_id, "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b",
            "systemID が ClearKey であること"
        );
        assert!(
            entry.drm_system.pssh.is_some(),
            "ClearKey の pssh が載ること"
        );
        let catalog_audio = tracks.audio.as_ref().expect("音声トラックを載せること");
        assert_eq!(
            catalog_audio.packaging,
            MsfPackaging::Locmaf,
            "LOCMAF packaging であること"
        );
        assert_eq!(
            catalog_audio.content_protection_ref_ids,
            Some(vec!["cp-audio-0".to_string()]),
            "音声 track が ClearKey entry を参照すること"
        );
        assert!(
            catalog_audio.init_segment.is_none(),
            "init segment はカタログ確定時に設定すること"
        );
    }

    /// 受信した SUBSCRIBE / FETCH の Full Track Name の照合を固定する
    ///
    /// draft-ietf-moq-transport-23 §2.4.1 (Track Naming): Track は Track Namespace と Track Name
    /// の組で識別される。track 名だけで判定すると、別 namespace の要求に自分の namespace の
    /// コンテンツを返してしまう。
    mod published_track_tests {
        use super::*;

        /// 自分の namespace の配信中の track は種別を返すこと
        #[test]
        fn own_namespace_returns_the_published_track() {
            let config = config_with(&[]);
            let own = namespace(&["moq", "example"]);
            assert_eq!(
                published_track(&config, &own, b"video"),
                Some(PublishedTrack::Video),
                "既定の映像 track 名は Video であること"
            );
            assert_eq!(
                published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
                Some(PublishedTrack::Audio),
                "音声 track は Audio であること"
            );
            assert_eq!(
                published_track(&config, &own, MSF_CATALOG_TRACK_NAME),
                Some(PublishedTrack::Catalog),
                "カタログ track は Catalog であること"
            );
            assert_eq!(
                published_track(&config, &own, b"unknown"),
                None,
                "配信していない track 名は None であること"
            );
        }

        /// 別 namespace の要求は track 名が同じでも None を返すこと
        #[test]
        fn other_namespace_returns_none() {
            let config = config_with(&[]);
            // 別の namespace、区切りの異なる namespace、自分の namespace の前方一致や延長はどれも別物である
            let others = [
                namespace(&["other", "example"]),
                namespace(&["moq-example"]),
                namespace(&["moq", "example", "sub"]),
                namespace(&["moq"]),
            ];
            for other in &others {
                for name in [
                    b"video".as_slice(),
                    AUDIO_TRACK_NAME.as_bytes(),
                    MSF_CATALOG_TRACK_NAME,
                ] {
                    assert_eq!(
                        published_track(&config, other, name),
                        None,
                        "別 namespace の {} は None であること: {other:?}",
                        String::from_utf8_lossy(name)
                    );
                }
            }
        }

        /// 配信していない映像 / 音声は None を返し、カタログは常に返すこと
        #[test]
        fn disabled_media_returns_none_but_catalog_remains() {
            let own = namespace(&["moq", "example"]);

            let config = config_with(&["--no-video"]);
            assert_eq!(
                published_track(&config, &own, b"video"),
                None,
                "映像を配信しない場合は映像 track が None であること"
            );
            assert_eq!(
                published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
                Some(PublishedTrack::Audio),
                "音声は配信を続けること"
            );
            assert_eq!(
                published_track(&config, &own, MSF_CATALOG_TRACK_NAME),
                Some(PublishedTrack::Catalog),
                "映像が無くてもカタログは返すこと"
            );

            let config = config_with(&["--no-audio"]);
            assert_eq!(
                published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
                None,
                "音声を配信しない場合は音声 track が None であること"
            );
            assert_eq!(
                published_track(&config, &own, b"video"),
                Some(PublishedTrack::Video),
                "映像は配信を続けること"
            );

            // 音声を配信しない場合は映像 track 名に audio を使える。判定の順序によらず Video になる
            let config = config_with(&["--no-audio", "--track-name", "audio"]);
            assert_eq!(
                published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
                Some(PublishedTrack::Video),
                "--track-name audio の映像 track は Video であること"
            );
            assert_eq!(
                published_track(&config, &own, MSF_CATALOG_TRACK_NAME),
                Some(PublishedTrack::Catalog),
                "音声が無くてもカタログは返すこと"
            );
        }

        /// 映像 track 名は `--track-name` に従うこと
        #[test]
        fn custom_video_track_name_is_matched() {
            let config = config_with(&["--track-name", "camera"]);
            let own = namespace(&["moq", "example"]);
            assert_eq!(
                published_track(&config, &own, b"camera"),
                Some(PublishedTrack::Video),
                "--track-name の名前が Video であること"
            );
            assert_eq!(
                published_track(&config, &own, b"video"),
                None,
                "既定名はもう配信していないため None であること"
            );
        }
    }

    /// GOAWAY の適用範囲と New Session URI から publisher の動作を決める判断を固定する
    ///
    /// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY)。
    mod goaway_action_tests {
        use super::*;

        /// control stream の GOAWAY は session 全体の移行になること
        ///
        /// New Session URI の有無にかかわらず、control stream の GOAWAY は session 全体を
        /// 移行する (§6.6.1)。
        #[test]
        fn control_stream_goaway_migrates_the_session() {
            assert_eq!(
                goaway_action(MigrationScope::Session, true),
                GoawayAction::MigrateSession,
                "空の New Session URI でも session 全体を移行すること"
            );
            assert_eq!(
                goaway_action(MigrationScope::Session, false),
                GoawayAction::MigrateSession,
                "New Session URI 付きでも session 全体を移行すること"
            );
        }

        /// request stream の GOAWAY が現在の session を指すなら再発行すること
        ///
        /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、URI が無い場合は「現在の session」で
        /// 当該 request を再発行することを求める。URI が現在の URL と同じ場合も session は
        /// 変わらないため、同じく再発行する。
        #[test]
        fn request_stream_goaway_for_the_current_session_republishes_the_request() {
            assert_eq!(
                goaway_action(MigrationScope::Request(7), true),
                GoawayAction::RepublishRequest(7),
                "空 URI は現在の session での再発行になること"
            );
        }

        /// request stream の GOAWAY が別の session を指すなら当該 request を移行すること
        ///
        /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、New Session URI が指定された場合は
        /// その session で当該 request を再発行することを SHOULD とする。main ループは
        /// 専用タスクが確立した side session で当該 PUBLISH だけを再発行する。同じ移行先
        /// URL を指す複数の PUBLISH は 1 本の side session を共有する。
        #[test]
        fn request_stream_goaway_for_another_session_migrates_the_request() {
            assert_eq!(
                goaway_action(MigrationScope::Request(7), false),
                GoawayAction::MigrateRequest(7),
                "移行先 URI 付きの request 単位移行は side session へ移行すること"
            );
        }
    }

    /// request id から再発行する track を引く判断を固定する
    mod publish_track_tests {
        use super::*;

        /// main session の GOAWAY を移行前の request id で解決すること
        ///
        /// 移行済みの track は main ループの request id が side session のものに
        /// 差し替わっているため、旧 session の GOAWAY は移行前の id で照合する。
        /// 未移行の track は現在の main session の id で照合する。
        #[test]
        fn main_goaway_resolves_tracks_from_the_old_request_ids() {
            // 映像だけ移行済み (旧 id 2、side session の id は 0)
            assert_eq!(
                publish_track_for_main_goaway(2, Some(0), Some(1), 3, Some(2), None, None),
                PublishTrack::Video,
                "移行済みの映像は移行前の request id で解決すること"
            );
            // 未移行の音声は main session の現在の id で解決する
            assert_eq!(
                publish_track_for_main_goaway(1, Some(0), Some(1), 3, Some(2), None, None),
                PublishTrack::Audio,
                "未移行の音声は現在の request id で解決すること"
            );
            // 全 track 移行済みでも旧 id で解決する
            assert_eq!(
                publish_track_for_main_goaway(3, Some(0), Some(1), 2, Some(4), Some(5), Some(3)),
                PublishTrack::Catalog,
                "移行済みのカタログは移行前の request id で解決すること"
            );
            // 旧 id と現在の id が数値で衝突しても、移行済みの track を優先する
            assert_eq!(
                publish_track_for_main_goaway(2, Some(2), Some(1), 3, Some(2), None, None),
                PublishTrack::Video,
                "旧 id と現在の id が衝突しても移行前の id を優先すること"
            );
        }

        /// 映像 / 音声 / カタログの request id をそれぞれの track として引くこと
        #[test]
        fn publish_track_for_request_maps_each_request_id() {
            assert_eq!(
                publish_track_for_request(10, Some(10), Some(11), 12),
                PublishTrack::Video,
                "映像の request id は映像として引くこと"
            );
            assert_eq!(
                publish_track_for_request(11, Some(10), Some(11), 12),
                PublishTrack::Audio,
                "音声の request id は音声として引くこと"
            );
            assert_eq!(
                publish_track_for_request(12, Some(10), Some(11), 12),
                PublishTrack::Catalog,
                "カタログの request id はカタログとして引くこと"
            );
        }

        /// 配信していない track の request id は Unknown になること
        ///
        /// 音声を配信しない場合 (`audio_request_id` が `None`) や、publisher が送っていない
        /// request の id は再発行の対象にしない。
        #[test]
        fn publish_track_for_request_reports_unknown_for_other_requests() {
            assert_eq!(
                publish_track_for_request(9, Some(10), None, 12),
                PublishTrack::Unknown,
                "どの PUBLISH の id でもない request は Unknown にすること"
            );
            assert_eq!(
                publish_track_for_request(11, Some(10), None, 12),
                PublishTrack::Unknown,
                "音声を配信しないときは音声の id と一致しないこと"
            );
        }

        /// track ごとに固定の Track Alias を返すこと
        ///
        /// 同じ track は session を移しても同じ Track Alias を使い続ける
        /// (§3.1.3 (Track Alias))。Unknown は PUBLISH を持たないため alias も無い。
        #[test]
        fn track_alias_is_fixed_per_track() {
            assert_eq!(
                track_alias(PublishTrack::Video),
                Some(VIDEO_TRACK_ALIAS),
                "映像は映像用の alias であること"
            );
            assert_eq!(
                track_alias(PublishTrack::Audio),
                Some(AUDIO_TRACK_ALIAS),
                "音声は音声用の alias であること"
            );
            assert_eq!(
                track_alias(PublishTrack::Catalog),
                Some(CATALOG_TRACK_ALIAS),
                "カタログはカタログ用の alias であること"
            );
            assert_eq!(
                track_alias(PublishTrack::Unknown),
                None,
                "PUBLISH を持たない track は alias を返さないこと"
            );
        }

        /// 移行済みの track だけを移行済みと判定すること
        ///
        /// 移行済みの track は main ループが持つ request id が side session のものになって
        /// いるため、旧 session の GOAWAY の照合から外す。
        #[test]
        fn track_migrated_only_reports_the_migrated_track() {
            assert!(
                track_migrated(PublishTrack::Video, true, false, false),
                "映像が移行済みなら映像を移行済みと判定すること"
            );
            assert!(
                track_migrated(PublishTrack::Audio, false, true, false),
                "音声が移行済みなら音声を移行済みと判定すること"
            );
            assert!(
                track_migrated(PublishTrack::Catalog, false, false, true),
                "カタログが移行済みならカタログを移行済みと判定すること"
            );
            assert!(
                !track_migrated(PublishTrack::Video, false, true, true),
                "映像が移行していなければ他の track の移行に影響されないこと"
            );
            assert!(
                !track_migrated(PublishTrack::Unknown, true, true, true),
                "Unknown は移行済みと判定しないこと"
            );
        }
    }

    /// 同じ side session を共有する移行先 URL のキーを固定する
    ///
    /// 同じ URL を指す PUBLISH は 1 本の side session を共有し、URL が違えば別の session を
    /// 使う。キーは接続先を決める authority / path と、認可トークン (cat) を含みうる
    /// fragment から作る。
    mod side_session_key_tests {
        use super::*;

        /// テスト用の URL をパースする
        fn url(text: &str) -> ServerUrl {
            parse_url(text).expect("テスト用の URL をパースできること")
        }

        /// authority、path、fragment が同じ URL は同じキーになること
        #[test]
        fn same_target_url_shares_the_key() {
            assert_eq!(
                side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
                side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
                "同じ移行先 URL は同じ side session を共有すること"
            );
        }

        /// fragment が違う URL は別のキーになること
        ///
        /// MSF fragment は track の namespace と認可トークン (cat) を変えうるため、
        /// authority と path が同じでも fragment が違えば別の side session にする。
        #[test]
        fn different_fragment_uses_another_key() {
            assert_ne!(
                side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
                side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--audio")),
                "fragment が違う URL は別の side session にすること"
            );
            assert_ne!(
                side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
                side_session_key(&url("moqt://relay.example:443/live")),
                "fragment の有無でも別の side session にすること"
            );
        }

        /// authority または path が違う URL は別のキーになること
        #[test]
        fn different_authority_or_path_uses_another_key() {
            assert_ne!(
                side_session_key(&url("moqt://relay.example:443/live")),
                side_session_key(&url("moqt://other.example:443/live")),
                "authority が違う URL は別の side session にすること"
            );
            assert_ne!(
                side_session_key(&url("moqt://relay.example:443/live")),
                side_session_key(&url("moqt://relay.example:443/other")),
                "path が違う URL は別の side session にすること"
            );
        }

        /// query だけが違う URL は別のキーになり、実値はキーと表示に残らないこと
        #[test]
        fn query_differences_use_another_key_without_leaking_tokens() {
            let first = url("moqt://relay.example:443/live?token=FIRSTSECRET");
            let second = url("moqt://relay.example:443/live?token=SECONDSECRET");
            assert_ne!(side_session_key(&first), side_session_key(&second));
            let key = side_session_key(&first);
            let display = side_session_url_display(&first);
            for secret in ["FIRSTSECRET", "token"] {
                assert!(!key.contains(secret), "キーに実値を含めないこと: {secret}");
                assert!(
                    !display.contains(secret),
                    "表示に実値を含めないこと: {secret}"
                );
            }
            // query の有無と空 query は区別する
            assert_ne!(
                side_session_key(&url("moqt://relay.example:443/live")),
                side_session_key(&url("moqt://relay.example:443/live?"))
            );
        }

        /// fragment と userinfo の実値がキーと表示に残らないこと
        #[test]
        fn fragment_and_userinfo_are_redacted() {
            let target =
                url("moqt://alice:s3cr3t@relay.example:443/live#msf:moq-example--video&cat=QUJD");
            let key = side_session_key(&target);
            let display = side_session_url_display(&target);
            for secret in ["alice", "s3cr3t", "QUJD", "cat"] {
                assert!(!key.contains(secret), "キーに実値を含めないこと: {secret}");
                assert!(
                    !display.contains(secret),
                    "表示に実値を含めないこと: {secret}"
                );
            }
            assert!(
                display.contains("relay.example:443"),
                "host と port は表示すること: {display}"
            );
        }
    }

    /// 移行先の C4M トークンに合わせてカタログ JSON を組み立て直す判断を固定する
    ///
    /// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info): 移行先 URL の `cat` が変わると
    /// catalog の track に載せる authInfo も変わる。
    mod catalog_rebuild_tests {
        use shiguredo_moqt::msf::{CmsfDrmSystem, CmsfScheme, MsfCatalogDocument, MsfCompression};

        use super::*;

        /// テスト用の CatalogContext (音声トラック 1 本だけを持つ)
        fn audio_only_context() -> CatalogContext {
            CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: 200,
                },
                video: None,
                audio: Some(CatalogAudioTrack {
                    packaging: MsfPackaging::Loc,
                    init_segment: None,
                    codec: "opus".to_string(),
                    samplerate: AUDIO_SAMPLE_RATE,
                    channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                    audio_config_in_objects: true,
                    content_protection_ref_ids: None,
                    bitrate: 64,
                }),
                content_protections: Vec::new(),
            }
        }

        /// C4M トークンの有無で authInfo が変わること
        ///
        /// 移行先の cat が変わったとき、同じ入力から authInfo を載せ替えた JSON を
        /// 組み立てられることを固定する。
        #[test]
        fn catalog_context_json_reflects_cat_tokens() {
            let context = audio_only_context();

            let without_tokens = context.json(&[]).expect("cat 無しでも組み立てられること");
            let text = String::from_utf8(without_tokens).expect("UTF-8 の JSON であること");
            assert!(
                !text.contains("authInfo"),
                "cat が無いときは authInfo を載せないこと: {text}"
            );

            let with_tokens = context
                .json(&[b"publisher-token".to_vec()])
                .expect("cat 有りでも組み立てられること");
            let text = String::from_utf8(with_tokens).expect("UTF-8 の JSON であること");
            assert!(
                text.contains(r#""authInfo":{"cat":"%cat%"}"#),
                "cat があるときは authInfo を載せること: {text}"
            );
            assert!(
                !text.contains("publisher-token"),
                "配信者のトークンそのものはカタログに載せないこと: {text}"
            );
        }

        /// context の映像 / 音声の値がカタログのパラメータへそのまま渡ること
        ///
        /// 起動時のカタログ送信を context 経由に整理しても、初回の送信内容 (track 名 /
        /// namespace / codec / 解像度 / bitrate など) が変わらないことを固定する。
        #[test]
        fn catalog_context_track_params_carry_the_values() {
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: 200,
                },
                video: Some(CatalogVideoTrack {
                    packaging: MsfPackaging::Loc,
                    init_segment: None,
                    codec: "av01.0.08M.08".to_string(),
                    width: 1920,
                    height: 1080,
                    fps: Some(30),
                    bitrate: 5_000,
                    max_group_duration_ms: Some(2_000),
                    stream_mapping: StreamMapping::Group,
                    video_config_in_objects: true,
                    content_protection_ref_ids: None,
                }),
                audio: Some(CatalogAudioTrack {
                    packaging: MsfPackaging::Loc,
                    init_segment: None,
                    codec: "opus".to_string(),
                    samplerate: AUDIO_SAMPLE_RATE,
                    channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                    audio_config_in_objects: true,
                    content_protection_ref_ids: None,
                    bitrate: 64,
                }),
                content_protections: Vec::new(),
            };

            let (video, audio) = context.track_params();
            let video = video.expect("映像トラックのパラメータがあること");
            assert_eq!(video.track_name, "video", "映像の track 名が渡ること");
            assert_eq!(
                video.namespace, "moq-example",
                "映像の namespace が渡ること"
            );
            assert_eq!(
                video.codec, "av01.0.08M.08",
                "映像の codec 文字列が渡ること"
            );
            assert_eq!(video.width, 1920, "映像の幅が渡ること");
            assert_eq!(video.height, 1080, "映像の高さが渡ること");
            assert_eq!(video.fps, Some(30), "映像のフレームレートが渡ること");
            assert_eq!(video.bitrate, 5_000, "映像の bitrate が渡ること");
            assert_eq!(
                video.max_group_duration_ms,
                Some(2_000),
                "映像の最大 Group 長が渡ること"
            );

            let audio = audio.expect("音声トラックのパラメータがあること");
            assert_eq!(
                audio.track_name, AUDIO_TRACK_NAME,
                "音声の track 名が渡ること"
            );
            assert_eq!(
                audio.namespace, "moq-example",
                "音声の namespace が渡ること"
            );
            assert_eq!(audio.codec, "opus", "音声の codec 文字列が渡ること");
            assert_eq!(
                audio.samplerate, AUDIO_SAMPLE_RATE,
                "音声のサンプリングレートが渡ること"
            );
            assert_eq!(
                audio.channel_config, AUDIO_CHANNEL_CONFIG,
                "音声の channelConfig が渡ること"
            );
            assert_eq!(audio.bitrate, 64, "音声の bitrate が渡ること");
        }

        /// CatalogContext が保持した packaging と CMAF Header をカタログへ渡すこと
        ///
        /// LOCMAF packaging の track は packagingMetadata に version を持ち、
        /// CMAF Header (ftyp + moov) を inline の initDataList entry として initRef から指す
        /// (draft-einarsson-moq-locmaf-02 §5 / §6)。GOAWAY 移行後の再構築でも同じ値を使えるよう、
        /// CatalogContext から build_catalog_json へ渡ることを固定する。
        #[test]
        fn catalog_context_passes_locmaf_packaging_and_init_segment() {
            let init_segment = b"ftypcmfcmoov".to_vec();
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: 200,
                },
                video: Some(CatalogVideoTrack {
                    packaging: MsfPackaging::Locmaf,
                    init_segment: Some(init_segment),
                    codec: "av01.0.08M.08".to_string(),
                    width: 1920,
                    height: 1080,
                    fps: None,
                    bitrate: 5_000,
                    max_group_duration_ms: None,
                    stream_mapping: StreamMapping::Group,
                    video_config_in_objects: false,
                    content_protection_ref_ids: None,
                }),
                audio: None,
                content_protections: Vec::new(),
            };
            let json = context
                .json(&[])
                .expect("locmaf のカタログを組み立てられること");
            let text = String::from_utf8(json).expect("カタログは UTF-8 の JSON であること");
            assert!(
                text.contains(r#""packaging":"locmaf""#),
                "packaging が locmaf であること: {text}"
            );
            assert!(
                text.contains(r#""packagingMetadata":"version=0.4""#),
                "packagingMetadata が version=0.4 であること: {text}"
            );
            assert!(
                text.contains(r#""type":"inline""#),
                "CMAF Header を inline の entry で運ぶこと: {text}"
            );
            assert!(
                !text.contains("streamMapping"),
                "LOCMAF は streamMapping を定義しないこと: {text}"
            );
        }

        /// LOCMAF の音声トラックのカタログが inline の initRef と音声の値を持つこと
        ///
        /// draft-einarsson-moq-locmaf-02 §5 / §6: locmaf の track は packagingMetadata に
        /// version キーを MUST で持ち、initRef が CMAF Header を指す。音声の codec 設定は
        /// CMAF Header の sample entry に含まれるため、Audio Config を Object property で
        /// 送らず、object-property の initDataList entry を持たない。
        /// draft-ietf-moq-msf-02 §5: 音声 track は codec / samplerate / channelConfig /
        /// bitrate を持ち、framerate / maxGopDuration / maxGroupDuration は音声では使わない。
        #[test]
        fn locmaf_audio_catalog_uses_an_inline_init_ref_and_audio_fields() {
            use base64ct::{Base64, Encoding};
            use shiguredo_moqt::msf::MsfInitDataKind;

            let init_segment = b"ftypcmfsmoovaudio".to_vec();
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: 200,
                },
                video: None,
                audio: Some(CatalogAudioTrack {
                    packaging: MsfPackaging::Locmaf,
                    init_segment: Some(init_segment.clone()),
                    codec: "opus".to_string(),
                    samplerate: 48_000,
                    channel_config: "1".to_string(),
                    bitrate: 64,
                    audio_config_in_objects: false,
                    content_protection_ref_ids: None,
                }),
                content_protections: Vec::new(),
            };
            let json = context
                .json(&[])
                .expect("locmaf の音声カタログを組み立てられること");

            // MsfCatalog の decode / encode で往復できること
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成した音声カタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(catalog.tracks.len(), 1, "音声 track を 1 本だけ持つこと");
            let track = &catalog.tracks[0];
            assert_eq!(
                track.packaging,
                MsfPackaging::Locmaf,
                "packaging が locmaf であること"
            );
            assert_eq!(
                track.packaging_metadata.as_deref(),
                Some("version=0.4"),
                "packagingMetadata が version=0.4 であること"
            );
            assert_eq!(
                track.init_ref.as_deref(),
                Some("audio-init"),
                "CMAF Header を指す initRef を持つこと"
            );
            assert_eq!(track.codec.as_deref(), Some("opus"), "codec が載ること");
            assert_eq!(
                track.samplerate,
                Some(48_000),
                "音声のサンプリングレートが載ること"
            );
            assert_eq!(
                track.channel_config.as_deref(),
                Some("1"),
                "音声の channelConfig が載ること"
            );
            assert_eq!(
                track.bitrate,
                Some(64_000),
                "kbps の bitrate が bps で載ること"
            );
            assert_eq!(
                track.role.as_deref(),
                Some("audio"),
                "role が audio であること"
            );
            assert!(
                track.framerate.is_none(),
                "音声では framerate を載せないこと"
            );
            assert!(
                track.max_gop_duration.is_none() && track.max_group_duration.is_none(),
                "音声では maxGopDuration / maxGroupDuration を載せないこと"
            );

            assert_eq!(catalog.init_data_list.len(), 1, "initDataList は 1 entry");
            let entry = &catalog.init_data_list[0];
            assert_eq!(entry.id, "audio-init", "entry の id が映像と重複しないこと");
            assert_eq!(
                entry.kind,
                MsfInitDataKind::Inline,
                "CMAF Header を inline で運ぶこと"
            );
            assert_eq!(
                Base64::decode_vec(&entry.data).expect("inline の data を Base64 で戻せること"),
                init_segment,
                "inline の data が init segment そのものであること"
            );

            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成した音声カタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成した音声カタログが往復すること"
            );

            // streamMapping と object-property entry を持たないこと
            let text = String::from_utf8(json).expect("カタログは UTF-8 の JSON であること");
            assert!(
                !text.contains("streamMapping"),
                "LOCMAF は streamMapping を定義しないこと: {text}"
            );
            assert!(
                !text.contains("object-property"),
                "Audio Config の object-property entry を持たないこと: {text}"
            );
        }

        /// LOC packaging の音声トラックのカタログが変わらないこと
        ///
        /// draft-ietf-moq-msf-02 §12.2 (Initialization properties): Audio Config を Object
        /// property で送る track は object-property の initDataList entry を指す initRef を
        /// 持つ。LOCMAF の音声を追加しても、LOC の音声の組み立ては変えない。
        #[test]
        fn loc_audio_catalog_still_uses_the_object_property_init_ref() {
            use shiguredo_moqt::msf::MsfInitDataKind;

            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: 200,
                },
                video: None,
                audio: Some(CatalogAudioTrack {
                    packaging: MsfPackaging::Loc,
                    init_segment: None,
                    codec: "opus".to_string(),
                    samplerate: 48_000,
                    channel_config: "1".to_string(),
                    bitrate: 64,
                    audio_config_in_objects: true,
                    content_protection_ref_ids: None,
                }),
                content_protections: Vec::new(),
            };
            let json = context
                .json(&[])
                .expect("loc の音声カタログを組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成した音声カタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            let track = &catalog.tracks[0];
            assert_eq!(
                track.packaging,
                MsfPackaging::Loc,
                "LOC の packaging が変わらないこと"
            );
            assert!(
                track.packaging_metadata.is_none(),
                "LOC では packagingMetadata を載せないこと"
            );
            assert_eq!(
                track.init_ref.as_deref(),
                Some("audio-config"),
                "Audio Config の initRef が変わらないこと"
            );
            assert_eq!(catalog.init_data_list.len(), 1, "initDataList は 1 entry");
            assert_eq!(
                catalog.init_data_list[0].kind,
                MsfInitDataKind::ObjectProperty,
                "LOC の音声は object-property entry を指すこと"
            );
            assert!(
                !catalog.init_data_list[0].data.contains("moov"),
                "LOC の音声は init segment を運ばないこと: {}",
                catalog.init_data_list[0].data
            );
        }

        /// CatalogContext が保持した Content Protection をカタログへ渡すこと
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections) / §4.1.2 (Content Protection
        /// Reference IDs): 保護の情報は root にだけ置き、track は refID で参照する。
        /// GOAWAY 移行後の再構築でも同じ値を渡せるよう、CatalogContext から
        /// `build_catalog_json` へ渡ることを固定する。
        #[test]
        fn catalog_context_passes_content_protections() {
            let content_protections = vec![CmsfContentProtection {
                ref_id: "cp-0".to_string(),
                default_kids: vec!["11111111-1111-1111-1111-111111111111".to_string()],
                scheme: CmsfScheme::Cenc,
                drm_system: CmsfDrmSystem {
                    system_id: "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed".to_string(),
                    la_url: None,
                    cert_url: None,
                    pssh: Some("AAAAEHBzc2g=".to_string()),
                },
            }];
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: 200,
                },
                video: Some(CatalogVideoTrack {
                    packaging: MsfPackaging::Locmaf,
                    init_segment: Some(b"ftypcmfcmoov".to_vec()),
                    codec: "av01.0.08M.08".to_string(),
                    width: 1920,
                    height: 1080,
                    fps: None,
                    bitrate: 5_000,
                    max_group_duration_ms: None,
                    stream_mapping: StreamMapping::Group,
                    video_config_in_objects: false,
                    content_protection_ref_ids: Some(vec!["cp-0".to_string()]),
                }),
                audio: None,
                content_protections,
            };
            let json = context
                .json(&[])
                .expect("保護された track のカタログを組み立てられること");
            let decoded = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("組み立てたカタログを decode できること");
            let MsfCatalogDocument::Full(full) = decoded else {
                panic!("publisher は Full カタログを組み立てること");
            };
            assert_eq!(
                full.content_protections.len(),
                1,
                "root に Content Protection が載ること"
            );
            assert_eq!(
                full.content_protections[0].drm_system.system_id,
                "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
                "systemID が載ること"
            );
            assert_eq!(
                full.tracks[0].content_protection_ref_ids.as_deref(),
                Some(&["cp-0".to_string()][..]),
                "track が refID を参照すること"
            );
        }

        /// C4M トークンの並びが同じときだけ再構築しないこと
        #[test]
        fn cat_tokens_changed_compares_the_token_list() {
            assert!(
                !cat_tokens_changed(&[b"abc".to_vec()], &[b"abc".to_vec()]),
                "同じ並びなら再構築しないこと"
            );
            assert!(!cat_tokens_changed(&[], &[]), "両方空なら再構築しないこと");
            assert!(
                cat_tokens_changed(&[], &[b"abc".to_vec()]),
                "トークンが増えたら再構築すること"
            );
            assert!(
                cat_tokens_changed(&[b"abc".to_vec()], &[]),
                "トークンが消えたら再構築すること"
            );
            assert!(
                cat_tokens_changed(&[b"abc".to_vec()], &[b"abd".to_vec()]),
                "トークンの値が変わったら再構築すること"
            );
        }

        /// cmaf のカタログが track ごとの inline の initDataList entry と 1 対 1 の initRef を
        /// 持ち、packagingMetadata と object-property の entry を載せないこと
        ///
        /// draft-ietf-moq-cmsf-01 §3.1 (Initialization headers): cmaf の track は initRef を
        /// 必須とし、参照先の entry の type は inline でなければならない。§3.5.1 は
        /// packagingMetadata を定めない。cmaf の Object は LOC property を載せず、Video Config /
        /// Audio Config を Object property で送らないため、draft-ietf-moq-msf-02 §12.2 の
        /// object-property の entry も持たない。
        ///
        /// `cat_tokens` が変わったときのカタログ再構築でも init segment を載せ直せるよう、
        /// `CatalogContext` から `build_catalog_json` へ値が渡ることを固定する。
        #[test]
        fn cmaf_catalog_carries_one_inline_init_data_per_track() {
            use base64ct::{Base64, Encoding};
            use shiguredo_moqt::msf::MsfInitDataKind;

            let video_init_segment = b"ftypcmfcmoov-video".to_vec();
            let audio_init_segment = b"ftypcmfsmoov-audio".to_vec();
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: 200,
                },
                video: Some(CatalogVideoTrack {
                    packaging: MsfPackaging::Cmaf,
                    init_segment: Some(video_init_segment.clone()),
                    codec: "av01.0.08M.08".to_string(),
                    width: 64,
                    height: 64,
                    fps: Some(30),
                    bitrate: 200,
                    max_group_duration_ms: Some(2_000),
                    stream_mapping: StreamMapping::Group,
                    // cmaf は Object に Video Config を載せないため、真でも entry を作らない
                    video_config_in_objects: true,
                    content_protection_ref_ids: None,
                }),
                audio: Some(CatalogAudioTrack {
                    packaging: MsfPackaging::Cmaf,
                    init_segment: Some(audio_init_segment.clone()),
                    codec: "opus".to_string(),
                    samplerate: AUDIO_SAMPLE_RATE,
                    channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                    bitrate: 64,
                    // cmaf は Object に Audio Config を載せないため、真でも entry を作らない
                    audio_config_in_objects: true,
                    content_protection_ref_ids: None,
                }),
                content_protections: Vec::new(),
            };

            // cat トークンの有無で再構築しても、init segment の inline entry が消えないこと
            for cat_tokens in [Vec::new(), vec![b"publisher-token".to_vec()]] {
                let json = context
                    .json(&cat_tokens)
                    .expect("cmaf のカタログを組み立てられること");
                let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                    .expect("生成した cmaf のカタログを decode できること");
                let MsfCatalogDocument::Full(catalog) = &document else {
                    panic!("完全カタログであること");
                };
                assert_eq!(catalog.tracks.len(), 2, "映像と音声の 2 track を持つこと");
                for track in &catalog.tracks {
                    assert_eq!(
                        track.packaging,
                        MsfPackaging::Cmaf,
                        "track '{}' の packaging が cmaf であること",
                        track.name
                    );
                    assert!(
                        track.packaging_metadata.is_none(),
                        "cmaf は packagingMetadata を載せないこと: {}",
                        track.name
                    );
                    assert!(
                        track.content_protection_ref_ids.is_none(),
                        "保護されていない cmaf の track は contentProtectionRefIDs を持たないこと: {}",
                        track.name
                    );
                }
                // track の initRef と entry が 1 対 1 に対応すること
                let track_init_refs: Vec<&str> = catalog
                    .tracks
                    .iter()
                    .map(|track| {
                        track
                            .init_ref
                            .as_deref()
                            .expect("cmaf の track は initRef を必須とすること")
                    })
                    .collect();
                assert_eq!(
                    track_init_refs,
                    vec!["video-init", "audio-init"],
                    "映像と音声がそれぞれ自分の entry を指すこと"
                );
                assert_eq!(
                    catalog.init_data_list.len(),
                    2,
                    "track ごとに 1 つの inline entry を持つこと"
                );
                for entry in &catalog.init_data_list {
                    assert_eq!(
                        entry.kind,
                        MsfInitDataKind::Inline,
                        "cmaf の initDataList entry は inline であること"
                    );
                }
                for (entry_id, expected) in [
                    ("video-init", &video_init_segment),
                    ("audio-init", &audio_init_segment),
                ] {
                    let entry = catalog
                        .init_data_list
                        .iter()
                        .find(|entry| entry.id == entry_id)
                        .expect("track の initRef が指す entry があること");
                    assert_eq!(
                        &Base64::decode_vec(&entry.data)
                            .expect("inline の data を Base64 で戻せること"),
                        expected,
                        "inline の data が track の init segment そのものであること"
                    );
                }
                // cmaf は object-property の entry を持たないこと
                let text = String::from_utf8(json).expect("カタログは UTF-8 の JSON であること");
                assert!(
                    !text.contains("object-property"),
                    "cmaf は object-property の entry を載せないこと: {text}"
                );
                assert!(
                    !text.contains("packagingMetadata"),
                    "cmaf は packagingMetadata を載せないこと: {text}"
                );
            }
        }
    }

    /// cmaf のカタログ公開状態の遷移を固定する
    ///
    /// `location` の更新規則、完全カタログの初回送出の完了、メディアを公開できるかの判断は
    /// `run_publisher_loop` の中でだけ動く。入力と制御イベントの到着順は `select!` で決まらず、
    /// モックも使えないため、I/O を持たない型の単体テストで状態遷移を固定する。
    mod cmaf_publication_tests {
        use super::*;

        /// カタログ Object の送出結果を組み立てる
        fn publish_result(
            publish_filter: Option<ObjectFilterOutcome>,
            publish_error: Option<Error>,
            peer_filter_passed: bool,
            peer_delivered: bool,
        ) -> CatalogPublishResult {
            CatalogPublishResult {
                publish_filter,
                publish_error,
                peer_filter_passed,
                peer_delivered,
            }
        }

        /// カタログ Object の Location を組み立てる
        fn catalog_location(group_id: u64) -> Location {
            Location {
                group_id,
                object_id: 0,
            }
        }

        /// 確定前はカタログを送れず、確定だけではメディアを公開できないこと
        ///
        /// cmaf は最初の sample が揃うまでカタログを確定できず、確定しただけでは購読者へ
        /// 届いていない。`json` と `location` と初回送出の完了を別々に扱うことを固定する。
        #[test]
        fn a_confirmed_catalog_cannot_publish_media_until_it_is_delivered() {
            let mut publication = CatalogPublication::deferred();
            assert!(!publication.can_republish(), "確定前は再送できないこと");
            assert!(
                !publication.can_publish_media(),
                "確定前はメディアを公開できないこと"
            );
            assert!(publication.json().is_none(), "確定前は JSON が無いこと");
            assert!(
                publication.group_id().is_none(),
                "確定前は Group ID が無いこと"
            );
            assert!(
                publication.location.is_none(),
                "確定前は Location が無いこと"
            );

            publication.confirm(10, b"catalog".to_vec());
            assert!(publication.can_republish(), "確定後は再送できること");
            assert_eq!(publication.json(), Some(b"catalog".as_slice()));
            assert_eq!(publication.group_id(), Some(10));
            assert!(
                !publication.can_publish_media(),
                "確定だけではメディアを公開できないこと"
            );
            assert!(
                publication.location.is_none(),
                "送出するまでは Location を持たないこと"
            );
        }

        /// cmaf は購読フィルタが 1 つでも Pass すれば、書き込みに失敗しても Location を
        /// 更新すること
        ///
        /// session 層は Object が購読の filter を通った時点で Largest Object を記録するため、
        /// moq-pub 側の Location も filter の Pass だけで進める。書き込みの失敗は Location の
        /// 更新条件にしない。
        #[test]
        fn cmaf_updates_the_location_when_any_filter_passes() {
            let mut publication = CatalogPublication::deferred();
            publication.confirm(10, b"catalog".to_vec());

            // 全購読で Skip した場合は Location を更新しない
            publication.record_publish_result(
                Packaging::Cmaf,
                10,
                &publish_result(Some(ObjectFilterOutcome::Skip), None, false, false),
            );
            assert!(
                publication.location.is_none(),
                "全購読で Skip したら Location を更新しないこと"
            );

            // PUBLISH の filter が Pass で、書き込みに失敗しても Location は更新する
            publication.record_publish_result(
                Packaging::Cmaf,
                11,
                &publish_result(
                    Some(ObjectFilterOutcome::Pass),
                    Some(Error::ConnectionClosed),
                    false,
                    false,
                ),
            );
            assert_eq!(
                publication.location,
                Some(catalog_location(11)),
                "filter の Pass だけで Location を進めること"
            );
            assert!(
                !publication.can_publish_media(),
                "filter の Pass だけではメディアを公開しないこと"
            );
        }

        /// cmaf は完全カタログを正常に送出するまでメディアを公開せず、一度公開したら
        /// 再送の失敗で未公開に戻らないこと
        ///
        /// 受信 SUBSCRIBE の購読で filter を通っても書き込みに失敗した場合は、購読者は
        /// カタログを受け取っていないためメディアを公開しない。初回の送出または再送で
        /// 一度でも正常に送出したら公開を維持する。
        #[test]
        fn cmaf_publishes_media_after_the_first_successful_delivery() {
            let mut publication = CatalogPublication::deferred();
            publication.confirm(10, b"catalog".to_vec());

            // 受信 SUBSCRIBE の購読で filter は通ったが、送出に失敗した
            publication.record_publish_result(
                Packaging::Cmaf,
                11,
                &publish_result(None, None, true, false),
            );
            assert_eq!(
                publication.location,
                Some(catalog_location(11)),
                "購読の filter が Pass したら Location を進めること"
            );
            assert!(
                !publication.can_publish_media(),
                "正常な送出が無ければメディアを公開しないこと"
            );

            // 再送で受信 SUBSCRIBE の購読に正常に送出した
            publication.record_publish_result(
                Packaging::Cmaf,
                12,
                &publish_result(None, None, true, true),
            );
            assert!(
                publication.can_publish_media(),
                "再送で初めて正常に送出してもメディアを公開できること"
            );

            // 公開後の再送が全購読で Skip しても公開を維持し、Location も戻さない
            publication.record_publish_result(
                Packaging::Cmaf,
                13,
                &publish_result(Some(ObjectFilterOutcome::Skip), None, false, false),
            );
            assert!(
                publication.can_publish_media(),
                "再送の失敗で未公開に戻らないこと"
            );
            assert_eq!(
                publication.location,
                Some(catalog_location(12)),
                "Skip した再送の Group ID で Location を進めないこと"
            );
        }

        /// loc は PUBLISH の filter が Pass で送出エラーが無いときだけ Location を
        /// 更新すること (従来どおり)
        #[test]
        fn loc_updates_the_location_only_after_a_successful_publish() {
            let mut publication =
                CatalogPublication::initial(5, b"catalog".to_vec(), catalog_location(5));
            assert!(
                publication.can_publish_media(),
                "起動時に送出済みの loc はメディアを公開できること"
            );

            publication.record_publish_result(
                Packaging::Loc,
                6,
                &publish_result(
                    Some(ObjectFilterOutcome::Pass),
                    Some(Error::ConnectionClosed),
                    false,
                    false,
                ),
            );
            assert_eq!(
                publication.location,
                Some(catalog_location(5)),
                "filter が Pass でも送出エラーがあれば Location を更新しないこと"
            );

            publication.record_publish_result(
                Packaging::Loc,
                7,
                &publish_result(Some(ObjectFilterOutcome::Skip), None, false, false),
            );
            assert_eq!(
                publication.location,
                Some(catalog_location(5)),
                "Skip では Location を更新しないこと"
            );

            publication.record_publish_result(
                Packaging::Loc,
                8,
                &publish_result(Some(ObjectFilterOutcome::Pass), None, false, false),
            );
            assert_eq!(
                publication.location,
                Some(catalog_location(8)),
                "正常に送出したら Location を更新すること"
            );
        }

        /// カタログの track から packaging を決めること
        ///
        /// 1 つの配信では映像 / 音声に同じ packaging を使う。`location` の更新規則を選ぶのに
        /// 使うため、track の値から cmaf / loc を決められることを固定する。
        #[test]
        fn catalog_packaging_follows_the_track_packaging() {
            let sync = CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            };
            let video = |packaging| CatalogVideoTrack {
                packaging,
                init_segment: None,
                codec: "av01.0.08M.08".to_string(),
                width: 64,
                height: 64,
                fps: Some(30),
                bitrate: 200,
                max_group_duration_ms: None,
                stream_mapping: StreamMapping::Group,
                video_config_in_objects: false,
                content_protection_ref_ids: None,
            };
            for (packaging, expected) in [
                (MsfPackaging::Loc, Packaging::Loc),
                (MsfPackaging::Cmaf, Packaging::Cmaf),
                (MsfPackaging::Locmaf, Packaging::Locmaf),
            ] {
                let context = CatalogContext {
                    namespace_text: "moq-example".to_string(),
                    track_name: "video".to_string(),
                    sync,
                    video: Some(video(packaging)),
                    audio: None,
                    content_protections: Vec::new(),
                };
                assert_eq!(
                    catalog_packaging(&context),
                    expected,
                    "packaging {packaging:?} の扱いが一致すること"
                );
            }
        }
    }

    /// cmaf のカタログ確定の契機と保持量の上限を固定する
    ///
    /// 擬似キャプチャの入力と制御イベントの到着順は `run_publisher_loop` の `select!` で
    /// 決まらず、モックも使えないため、判断だけを持つ型の単体テストで固定する。
    mod cmaf_catalog_gate_tests {
        use super::*;

        /// 最初のキーフレームより前の映像 sample は捨て、契機にも保持量にも数えないこと
        ///
        /// 映像の先頭がキーフレームでない場合、その sample で確定してしまうと init segment を
        /// 作れない。キーフレームが届くまで待つことを固定する。
        #[test]
        fn a_non_keyframe_before_the_first_keyframe_is_discarded() {
            let mut gate = CmafCatalogGate::new(true, false);
            assert!(
                !gate
                    .record_video_sample(false, 10)
                    .expect("破棄する sample の判定は失敗しないこと"),
                "先頭の非キーフレームは保持しないこと"
            );
            assert!(!gate.is_ready(), "破棄した sample では確定しないこと");
            assert_eq!(
                gate.buffered_samples, 0,
                "破棄した sample を保持量に数えないこと"
            );
            assert_eq!(
                gate.buffered_bytes, 0,
                "破棄した sample をバイト数に数えないこと"
            );

            assert!(
                gate.record_video_sample(true, 4)
                    .expect("最初のキーフレームの判定は失敗しないこと"),
                "最初のキーフレームは保持すること"
            );
            assert!(gate.is_ready(), "キーフレームが届いたら確定できること");
            assert_eq!(gate.buffered_samples, 1);
            assert_eq!(gate.buffered_bytes, 4);
        }

        /// 配信する全 track の最初の保持 sample が揃うまで確定しないこと
        #[test]
        fn every_required_track_must_arrive_before_the_catalog_is_ready() {
            let mut gate = CmafCatalogGate::new(true, true);
            gate.record_video_sample(true, 4)
                .expect("映像のキーフレームを保持できること");
            assert!(
                !gate.is_ready(),
                "音声の最初の sample が届くまで確定しないこと"
            );
            gate.record_audio_sample(3)
                .expect("音声の sample を保持できること");
            assert!(gate.is_ready(), "映像と音声が揃ったら確定できること");
            assert_eq!(gate.buffered_samples, 2);
            assert_eq!(gate.buffered_bytes, 7);
        }

        /// 配信しない track は確定の契機に数えないこと
        ///
        /// `--no-audio` や `--input-mp4` のように音声を配信しない配信では、音声の sample を
        /// 待たずに映像だけで確定する。
        #[test]
        fn tracks_that_are_not_published_are_not_awaited() {
            let mut video_only = CmafCatalogGate::new(true, false);
            video_only
                .record_video_sample(true, 4)
                .expect("映像だけの配信で確定できること");
            assert!(video_only.is_ready(), "映像だけで確定できること");

            let mut audio_only = CmafCatalogGate::new(false, true);
            audio_only
                .record_audio_sample(3)
                .expect("音声だけの配信で確定できること");
            assert!(audio_only.is_ready(), "音声だけで確定できること");
        }

        /// 保持する sample 数とバイト数がそれぞれの上限を超えたらエラーになること
        ///
        /// 上限は必要な sample (映像はキーフレーム) が揃わないまま入力を読み続けないための
        /// 期限である。上限ちょうどまでは保持でき、1 件でも超えたらメディアを公開せずに
        /// エラーにすることを固定する。
        #[test]
        fn buffered_samples_and_bytes_are_limited_independently() {
            // sample 数の上限ちょうどまでは保持できる
            let mut sample_limit = CmafCatalogGate::new(true, false);
            for index in 0..CMAF_MAX_BUFFERED_SAMPLES {
                sample_limit
                    .record_video_sample(index == 0, 0)
                    .expect("上限内の sample を保持できること");
            }
            assert_eq!(sample_limit.buffered_samples, CMAF_MAX_BUFFERED_SAMPLES);
            let error = sample_limit
                .record_video_sample(false, 0)
                .expect_err("上限を超えた sample 数はエラーになること");
            assert!(
                format!("{error}").contains("samples were buffered"),
                "sample 数の上限超過であることが分かること: {error}"
            );

            // バイト数の上限ちょうどまでは保持できる
            let mut byte_limit = CmafCatalogGate::new(true, false);
            byte_limit
                .record_video_sample(true, CMAF_MAX_BUFFERED_BYTES)
                .expect("上限内のバイト数を保持できること");
            assert_eq!(byte_limit.buffered_bytes, CMAF_MAX_BUFFERED_BYTES);
            let error = byte_limit
                .record_video_sample(false, 1)
                .expect_err("上限を超えたバイト数はエラーになること");
            assert!(
                format!("{error}").contains("bytes of samples were buffered"),
                "バイト数の上限超過であることが分かること: {error}"
            );

            // 保持量を 0 に戻したら、再び上限まで保持できる
            sample_limit.clear_buffered();
            assert_eq!(sample_limit.buffered_samples, 0);
            assert_eq!(sample_limit.buffered_bytes, 0);
            for _ in 0..CMAF_MAX_BUFFERED_SAMPLES {
                sample_limit
                    .record_video_sample(false, 0)
                    .expect("保持量を戻したら再び上限まで保持できること");
            }
        }
    }

    /// 配信中の sample entry の変化の検出を固定する
    ///
    /// cmaf は init segment を配信の途中で差し替えない。エンコーダ経路ではキーフレームごとに
    /// sample entry を組み直し、最初の entry と比べる。I/O を持たない比較関数の単体テストで、
    /// 同じ設定では変化なし、解像度が変わった keyframe では変化ありになることを固定する。
    mod cmaf_sample_entry_tests {
        use super::*;

        use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};

        /// 幅と高さだけを変えた VP8 の sample entry を組み立てる
        fn vp8_sample_entry(width: u16, height: u16) -> SampleEntry {
            SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
                video_full_range_flag: false,
                colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
                transfer_characteristics:
                    Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
                matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
                width,
                height,
            }))
        }

        /// 同じ設定の sample entry は変化として扱わないこと
        #[test]
        fn an_unchanged_sample_entry_is_accepted() {
            let initial = vp8_sample_entry(320, 240);
            let current = vp8_sample_entry(320, 240);
            assert!(
                ensure_cmaf_sample_entry_unchanged(&initial, &current).is_ok(),
                "同じ設定の sample entry はエラーにしないこと"
            );
        }

        /// 解像度が変わった keyframe の sample entry を検出すること
        #[test]
        fn a_changed_resolution_is_detected() {
            let initial = vp8_sample_entry(320, 240);
            let changed = vp8_sample_entry(640, 480);
            let error = ensure_cmaf_sample_entry_unchanged(&initial, &changed)
                .expect_err("解像度が変わった sample entry はエラーになること");
            assert!(
                format!("{error}").contains("sample entry changed"),
                "変化を検出したことが分かること: {error}"
            );
        }
    }

    /// 映像 Group の結線 (キーフレーム要求、Group 開始の観測、カタログ宣言) を固定する
    ///
    /// `pipeline::run` の映像入力分岐は実 relay や capture が無いと駆動できないため、
    /// `run` から抽出した関数を直接呼ぶ。出力フレームは `build_video_loc_properties` の
    /// テストと同じく [`EncodedFrame`] を直接組み立て、エンコーダは実物 (AV1) を使う。
    ///
    /// `run` から抽出した関数を呼ぶだけの配線は、呼び出し自体を削除してもこのテストでは
    /// 検出できない。変異試験の対象は関数内の判定・換算・観測・宣言に置き、`run` からの
    /// 呼び出しはレビューで確認する。
    mod gop_wiring_tests {
        use super::*;

        /// テスト用の映像出力フレームを構築する
        ///
        /// Timestamp とキーフレームかどうかだけを変えたフレーム列を作る。実際の
        /// [`EncodedFrame`] を直接組み立て、モックやスタブは使わない。
        fn encoded_frame(timestamp: u64, is_keyframe: bool) -> EncodedFrame {
            EncodedFrame {
                data: vec![0x00],
                is_keyframe,
                timestamp,
                video_config: None,
            }
        }

        /// キーフレーム要求が出た入力が、実エンコーダでキーフレームとして出力されること
        ///
        /// `encode_video_input` が encoder へ渡す強制引数を常に `false` にすると、
        /// 時間ベースの要求がエンコーダへ届かず、このテストが落ちる。先頭フレームの
        /// キーフレームで Group を開始させ、`--gop-duration` が経過した 2 フレーム目で
        /// 要求を出す。安全弁のキーフレーム間隔 (600 フレーム) は 2 フレーム目では発火
        /// しないため、2 フレーム目がキーフレームになるのは強制が届いた場合だけである。
        #[test]
        fn encode_video_input_sends_the_forced_keyframe_to_the_encoder() {
            let mut encoder = encoder::VideoEncoder::Av1(Box::new(
                encoder::av1::Av1Encoder::new(64, 48, 30, 500, 600)
                    .expect("AV1 エンコーダを作成できること"),
            ));
            let mut tracker = GopTracker::new(2_000);

            // 先頭フレームで Group を開始する (エンコーダは先頭フレームを必ずキーフレームにする)
            let first =
                encode_video_input(&mut encoder, &mut tracker, &encoder::test_frame(64, 48), 0)
                    .expect("先頭フレームの AV1 エンコードに成功すること");
            assert!(
                first.iter().any(|frame| frame.is_keyframe),
                "先頭フレームはキーフレームとして出力されること"
            );
            // run と同じ順序で、出力されたキーフレームを観測して次の要求の基準にする
            observe_encoded_frames(&mut tracker, &first, None);

            // 直前のキーフレームから 2 秒 (gop_duration) 経過した入力で要求が出る
            let forced = encode_video_input(
                &mut encoder,
                &mut tracker,
                &encoder::test_frame(64, 48),
                2_000_000,
            )
            .expect("2 フレーム目の AV1 エンコードに成功すること");
            assert!(
                forced.iter().any(|frame| frame.is_keyframe),
                "要求したフレームがキーフレームとして出力されること: {:?}",
                forced
                    .iter()
                    .map(|frame| frame.is_keyframe)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                forced.first().map(|frame| frame.timestamp),
                Some(2_000_000),
                "出力フレームには入力の Timestamp が載ること"
            );
        }

        /// 出力フレームの Timestamp を timescale からマイクロ秒へ換算して観測すること
        ///
        /// `observe_encoded_frames` が `frame_timestamp_us` を通さず
        /// [`EncodedFrame::timestamp`] をそのまま使うと、90000 タイムスケールの
        /// PTS 180000 が 180000 マイクロ秒の Group 長として返り、このテストが落ちる。
        /// 戻り値だけでなく、換算した時刻が次のキーフレーム要求の基準になっていることも
        /// 確かめる。
        #[test]
        fn observe_encoded_frames_converts_timestamps_to_microseconds() {
            // 90000 タイムスケールの PTS。180000 は 2 秒であり、gop_duration と等しい
            let frames = [
                encoded_frame(0, true),
                encoded_frame(90_000, false),
                encoded_frame(180_000, true),
            ];
            let mut tracker = GopTracker::new(2_000);
            let durations = observe_encoded_frames(&mut tracker, &frames, Some(90_000));
            assert_eq!(
                durations,
                vec![None, Some(2_000_000)],
                "キーフレームごとの直前 Group 長がマイクロ秒で返ること"
            );
            // 換算した 2 秒を基準にすると、3 秒ではまだ gop_duration に達しない
            assert!(
                !tracker.request_keyframe_if_due(3_000_000),
                "換算した 2 秒を基準に、gop_duration が経過するまでは要求しないこと"
            );
            assert!(
                tracker.request_keyframe_if_due(4_000_000),
                "換算した 2 秒から gop_duration が経過したら要求すること"
            );
        }

        /// 観測したキーフレームが次のキーフレーム要求の基準になること
        ///
        /// `observe_encoded_frames` から `observe_keyframe` の呼び出しを削除すると、
        /// トラッカーは Group を開始した時刻を知らないままになり、時間ベースの
        /// キーフレーム要求が一度も出なくなる。そのため、観測後の要求の有無で
        /// 呼び出しの欠落を検出する。
        #[test]
        fn observe_encoded_frames_moves_the_keyframe_request_reference() {
            // live capture と同じく timescale を載せないフレーム列
            let frames = [
                encoded_frame(1_000_000, true),
                encoded_frame(2_000_000, false),
                encoded_frame(3_000_000, true),
            ];
            let mut tracker = GopTracker::new(2_000);
            let durations = observe_encoded_frames(&mut tracker, &frames, None);
            assert_eq!(
                durations,
                vec![None, Some(2_000_000)],
                "最後に観測したキーフレームの直前 Group 長が返ること"
            );
            assert!(
                !tracker.request_keyframe_if_due(4_999_999),
                "観測したキーフレームから gop_duration の 1 マイクロ秒手前では要求しないこと"
            );
            assert!(
                tracker.request_keyframe_if_due(5_000_000),
                "観測したキーフレームから gop_duration が経過したら要求すること"
            );
        }

        /// エンコーダ経路のカタログが最大 Group 長を宣言すること
        ///
        /// `catalog_video_track` の `max_group_duration_ms` を `None` に固定すると、
        /// カタログに `maxGopDuration` / `maxGroupDuration` が載らず、このテストが落ちる。
        /// 宣言値が `gop_duration` に境界の 1 フレーム分を足した値であることと、
        /// 組み立ての引数がそのまま載ることを確かめる。
        #[test]
        fn catalog_video_track_declares_the_max_group_duration() {
            let track = catalog_video_track(
                "av01.0.08M.08".to_string(),
                640,
                360,
                30,
                1_500,
                2_000,
                StreamMapping::Group,
                true,
            );
            assert_eq!(
                track.max_group_duration_ms,
                Some(catalog_max_duration_ms(30, 2_000)),
                "最大 Group 長を宣言すること"
            );
            assert_eq!(
                track.max_group_duration_ms,
                Some(2_034),
                "30 fps の 2 秒は 1 フレーム (34 ms の切り上げ) を足した 2034 ms になること"
            );
            assert_eq!(track.codec, "av01.0.08M.08", "codec 文字列が載ること");
            assert_eq!(track.width, 640, "幅が載ること");
            assert_eq!(track.height, 360, "高さが載ること");
            assert_eq!(track.fps, Some(30), "fps が載ること");
            assert_eq!(track.bitrate, 1_500, "bitrate が載ること");
            assert_eq!(
                track.stream_mapping,
                StreamMapping::Group,
                "streamMapping が載ること"
            );
        }
    }

    /// 移行の PUBLISH 失敗時に接続からやり直す判断と待ち時間を固定する
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の移行は期限 (Timeout) までに完了させる
    /// 必要がある。待ち時間は期限で cap し、期限が無ければ再試行しない。
    mod migration_retry_tests {
        use super::*;

        /// 指数バックオフで待ち時間が伸び、上限で頭打ちになること
        #[test]
        fn migration_retry_delay_grows_and_is_capped() {
            let remaining = std::time::Duration::from_secs(10);
            assert_eq!(
                migration_retry_delay(0, remaining),
                Some(MIGRATION_RETRY_INITIAL_DELAY),
                "初回は初期待ち時間であること"
            );
            assert_eq!(
                migration_retry_delay(1, remaining),
                Some(MIGRATION_RETRY_INITIAL_DELAY * 2),
                "2 回目は初期待ち時間の 2 倍になること"
            );
            assert_eq!(
                migration_retry_delay(10, remaining),
                Some(MIGRATION_RETRY_MAX_DELAY),
                "上限を超えないこと"
            );
            assert_eq!(
                migration_retry_delay(0, std::time::Duration::from_millis(50)),
                Some(std::time::Duration::from_millis(50)),
                "残り時間が短ければ残り時間で cap すること"
            );
            assert_eq!(
                migration_retry_delay(0, std::time::Duration::ZERO),
                None,
                "残り時間が無ければ再試行しないこと"
            );
        }

        /// プロトコル違反だけは新しい接続でも再試行しないこと
        ///
        /// プロトコル違反とメッセージの encode / decode 失敗は、新しい session でも同じコードで
        /// 再発するため再試行しない。セッション終了や REQUEST_ERROR による拒否は新しい接続で
        /// 解消しうるため再試行する。
        #[test]
        fn migration_publish_failure_retryability() {
            assert!(
                migration_publish_failure_is_retryable(&Error::ConnectionClosed),
                "セッション終了は新しい接続で再試行すること"
            );
            assert!(
                migration_publish_failure_is_retryable(&Error::Other(
                    "request rejected: code=0x4".to_string()
                )),
                "REQUEST_ERROR による拒否は新しい接続で再試行すること"
            );
            assert!(
                !migration_publish_failure_is_retryable(&Error::Moqt(
                    shiguredo_moqt::error::MessageError::ProtocolViolation("invalid catalog")
                )),
                "プロトコル違反は同じコードで再発するため再試行しないこと"
            );
        }
    }
    // `NEW_GROUP_REQUEST` の判定はテストでのみ直接組み立てる
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_NEW_GROUP_REQUEST,
    };
    // セッション終了の判定は `Error` の variant で行うため、`TransportError` はテストでのみ使う
    use tokio_moq::error::TransportError;

    /// 音声の配信の遅れの内訳が、段ごとの値をすべて出すこと
    ///
    /// 遅れがどの段 (読み出し / 符号化のキュー / 送信のキュー) で溜まっているかを CI の
    /// ログから読めるようにするため、どの値も欠かさず出す。
    #[test]
    fn audio_publish_stats_reports_every_stage() {
        let stats = AudioPublishCatchUpStats {
            policy: shiguredo_moqt::playout::publish_catch_up::AudioPublishCatchUpPolicy::Drop,
            dropped_frames: 3,
            dropped_ms: 60,
            lag_ms: Some(120),
            floor_ms: Some(20),
            max_lag_ms: Some(200),
            pending_ms: 100,
            read_lag_ms: 20,
            limit_ms: 60,
            pending_frames: 5,
            catching_up: true,
            catch_up_starts: 2,
            send_queue_ms: 40,
            send_queue_frames: 2,
            send_lag_ms: Some(30),
            max_send_lag_ms: Some(50),
        };
        let line = format_audio_publish_stats(&stats);
        for expected in [
            "read_lag=20ms",
            "pending=100ms/5",
            "lag=Some(120)ms",
            "limit=60ms",
            "floor=Some(20)ms",
            "dropped=3(60ms)",
            "catching_up=true",
            "starts=2",
            "send_queue=40ms/2",
            "send_lag=Some(30)",
            "max_send_lag=Some(50)",
        ] {
            assert!(
                line.contains(expected),
                "内訳に {expected} が含まれること: {line}"
            );
        }
    }

    /// 音声 Object の送信の遅れが、読んでから送り終えるまでとして記録されること
    ///
    /// 受信側の到着の遅れを「配信側が足した分」と「経路」に分けるために要る値である。
    /// 捕捉の時刻は TIMESTAMP (LOC TIMESTAMP、Unix epoch マイクロ秒) から取り、完了は送出の
    /// 直後の壁時計から取る。
    #[test]
    fn audio_send_records_the_delay_from_capture_to_completion() {
        let mut catch_up = AudioPublishCatchUp::new();
        // 捕捉は 1_700_000_000_000 ms、送出の完了はその 10 ms 後である
        record_audio_send(
            &mut catch_up,
            1_700_000_000_000_000,
            20_000,
            1_700_000_000_000,
            1_700_000_000_010,
        );
        let stats = catch_up.snapshot();
        assert_eq!(
            stats.send_lag_ms,
            Some(10),
            "読んでから送り終えるまでを測ること"
        );
        assert_eq!(stats.max_send_lag_ms, Some(10), "最大も同じ値になること");
        assert_eq!(stats.send_queue_frames, 0, "完了した分は待ちに残らないこと");
        assert_eq!(stats.send_queue_ms, 0, "待ちの長さも残らないこと");
    }

    /// 送信の遅れが、観測した最大を保つこと
    ///
    /// 到着の裾を分解するときは、直近の値ではなく最大を見る。ばらつきの原因を追うためである。
    #[test]
    fn audio_send_keeps_the_max_delay() {
        let mut catch_up = AudioPublishCatchUp::new();
        record_audio_send(
            &mut catch_up,
            1_700_000_000_000_000,
            20_000,
            1_700_000_000_000,
            1_700_000_000_010,
        );
        record_audio_send(
            &mut catch_up,
            1_700_000_000_020_000,
            20_000,
            1_700_000_000_020,
            1_700_000_000_060,
        );
        let stats = catch_up.snapshot();
        assert_eq!(stats.send_lag_ms, Some(40), "直近の値を返すこと");
        assert_eq!(stats.max_send_lag_ms, Some(40), "観測した最大を保つこと");
        assert_eq!(stats.send_queue_frames, 0, "完了した分は待ちに残らないこと");
    }

    /// 送出が終わっていない音は、送信の待ちとして見えること
    ///
    /// datagram では書き込みの戻りを完了とみなすため待ちは残らないが、ストリームでは
    /// 書き込みの待ち (backpressure) の間だけ待ちに数える。
    #[test]
    fn audio_send_shows_the_queue_until_completion() {
        let mut catch_up = AudioPublishCatchUp::new();
        catch_up.record_send_start(AudioPublishCatchUpSendStart {
            now_ms: 1_700_000_000_000,
            timestamp_us: 1_700_000_000_000_000,
            captured_wall_clock_ms: 1_700_000_000_000,
            duration_ms: 20,
        });
        let stats = catch_up.snapshot();
        assert_eq!(stats.send_queue_frames, 1, "完了前は待ちに数えること");
        assert_eq!(stats.send_queue_ms, 20, "完了前は長さも待ちに数えること");
        assert_eq!(stats.send_lag_ms, None, "完了前は遅れを出さないこと");
    }

    /// Session の reset 指示が open 中の subgroup stream に一致するかを判定できること
    ///
    /// `SubgroupWriter` は I/O ハンドルを必要とするためテストから構築できないが、
    /// 判定は `Option<&SubgroupWriter>` の `None` 側で固定できる。
    /// 一致する場合の判定は実機確認 (delivery timeout の発火) で確認する。
    #[test]
    fn reset_targets_open_subgroup_without_open_stream() {
        let stream_id = DataStreamId(7);
        assert!(
            !reset_targets_open_subgroup(None, None, stream_id),
            "open 中の stream が無ければ通知しないこと"
        );
    }

    /// MP4 パススルーでは DYNAMIC_GROUPS を告知しないこと
    ///
    /// パススルーはエンコーダを使わずキーフレームを要求できないため、購読者に
    /// `NEW_GROUP_REQUEST` を送れると告知しない (draft-ietf-moq-transport-23 §10.6)。
    /// `MAX_CACHE_DURATION` は保持するため、パススルーでも告知する。
    #[test]
    fn video_publish_properties_skip_dynamic_groups_for_mp4_passthrough() {
        assert!(
            video_publish_properties(true, DEFAULT_CACHE_DURATION_MS)
                .dynamic_groups()
                .is_none(),
            "パススルーでは告知しないこと"
        );
        assert_eq!(
            video_publish_properties(false, DEFAULT_CACHE_DURATION_MS).dynamic_groups(),
            Some(1),
            "エンコードする場合は告知すること"
        );
        for mp4_passthrough in [true, false] {
            assert_eq!(
                video_publish_properties(mp4_passthrough, DEFAULT_CACHE_DURATION_MS)
                    .find_varint(PROP_MAX_CACHE_DURATION),
                Some(DEFAULT_CACHE_DURATION_MS),
                "パススルーでも MAX_CACHE_DURATION は告知すること: {mp4_passthrough}"
            );
        }
    }

    /// 告知する `MAX_CACHE_DURATION` が `--cache-duration` と同じ値であること
    ///
    /// draft-ietf-moq-transport-23 §10.3 (MAX CACHE DURATION): 保持した Object を配れる時間を
    /// ミリ秒で示す。告知値と実際の保持が食い違うと、購読者と relay が配れる期間を誤解する。
    /// 映像 / 音声の PUBLISH と SUBSCRIBE_OK のどの経路でも同じ値を載せる。
    #[test]
    fn max_cache_duration_follows_the_cache_duration() {
        for cache_duration_ms in [0, 1, 5_000, 60_000] {
            assert_eq!(
                video_publish_properties(false, cache_duration_ms)
                    .find_varint(PROP_MAX_CACHE_DURATION),
                Some(cache_duration_ms),
                "映像の PUBLISH に同じ値を載せること: {cache_duration_ms}"
            );
            assert_eq!(
                cache_duration_properties(cache_duration_ms).find_varint(PROP_MAX_CACHE_DURATION),
                Some(cache_duration_ms),
                "音声の PUBLISH に同じ値を載せること: {cache_duration_ms}"
            );
            assert_eq!(
                subscribe_ok_properties(PublishedTrack::Video, false, cache_duration_ms)
                    .find_varint(PROP_MAX_CACHE_DURATION),
                Some(cache_duration_ms),
                "映像の SUBSCRIBE_OK に同じ値を載せること: {cache_duration_ms}"
            );
            assert_eq!(
                subscribe_ok_properties(PublishedTrack::Audio, false, cache_duration_ms)
                    .find_varint(PROP_MAX_CACHE_DURATION),
                Some(cache_duration_ms),
                "音声の SUBSCRIBE_OK に同じ値を載せること: {cache_duration_ms}"
            );
            assert_eq!(
                subscribe_ok_properties(PublishedTrack::Catalog, false, cache_duration_ms)
                    .find_varint(PROP_MAX_CACHE_DURATION),
                None,
                "カタログの SUBSCRIBE_OK には載せないこと: {cache_duration_ms}"
            );
        }
    }

    /// FETCH の要求 range が Location Filter と Largest Object から決まること
    ///
    /// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.3.1 (Location Filters) / §9.19.9
    /// (LOCATION FILTER Parameter): 省略時は Start = `{0, 0}` / End = Largest Object である。
    /// 要求が Largest Object より先を指しても配れるのは Largest Object までなので、End は
    /// Largest Object でクランプする。
    #[test]
    fn fetch_request_range_follows_the_location_filter_and_the_largest_object() {
        let largest = Location {
            group_id: 10,
            object_id: 5,
        };

        // フィルタ省略 (unfiltered)
        assert_eq!(
            fetch_request_range(None, Some(largest)),
            (
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                largest
            ),
            "省略時は track の先頭から Largest Object までであること"
        );

        // Absolute Start: End 省略時は Largest Object (Fetch の既定)
        let filter = LocationFilter::AbsoluteStart {
            start: Location {
                group_id: 3,
                object_id: 2,
            },
        };
        assert_eq!(
            fetch_request_range(Some(&filter), Some(largest)),
            (
                Location {
                    group_id: 3,
                    object_id: 2
                },
                largest
            ),
            "Start だけの指定は Largest Object までであること"
        );

        // Absolute Range: End Object まで
        let filter = LocationFilter::AbsoluteRangeWithEnd {
            start: Location {
                group_id: 3,
                object_id: 2,
            },
            end_group_delta: 1,
            end_object: 4,
        };
        assert_eq!(
            fetch_request_range(Some(&filter), Some(largest)),
            (
                Location {
                    group_id: 3,
                    object_id: 2
                },
                Location {
                    group_id: 4,
                    object_id: 4
                }
            ),
            "指定された End までであること"
        );

        // Largest Object より先を指す End はクランプする
        let filter = LocationFilter::AbsoluteRangeWithEnd {
            start: Location {
                group_id: 3,
                object_id: 2,
            },
            end_group_delta: 99,
            end_object: 4,
        };
        assert_eq!(
            fetch_request_range(Some(&filter), Some(largest)),
            (
                Location {
                    group_id: 3,
                    object_id: 2
                },
                largest
            ),
            "End は Largest Object でクランプすること"
        );

        // Relative Start: Largest Group から遡る
        let filter = LocationFilter::RelativeGroup { start_group: 1 };
        assert_eq!(
            fetch_request_range(Some(&filter), Some(largest)),
            (
                Location {
                    group_id: 10,
                    object_id: 0
                },
                largest
            ),
            "相対 Start は Largest Object の Group から解決すること"
        );

        // Largest Object が無い track は先頭側に解決する (配れる Object は無い)
        assert_eq!(
            fetch_request_range(None, None),
            (
                Location {
                    group_id: 0,
                    object_id: 0
                },
                Location {
                    group_id: 0,
                    object_id: 0
                }
            ),
            "Largest Object が無ければ先頭に解決すること"
        );
        let filter = LocationFilter::AbsoluteStart {
            start: Location {
                group_id: 3,
                object_id: 2,
            },
        };
        assert_eq!(
            fetch_request_range(Some(&filter), None),
            (
                Location {
                    group_id: 3,
                    object_id: 2
                },
                Location {
                    group_id: 3,
                    object_id: 2
                }
            ),
            "Largest Object が無ければ End も Start に解決すること"
        );
    }

    /// SUBSCRIBE_OK の Track Properties が映像トラックだけ DYNAMIC_GROUPS を告知すること
    ///
    /// 購読者は SUBSCRIBE_OK の値で publisher の対応を知る
    /// (draft-ietf-moq-transport-23 §3.5.1)。音声とカタログには載せない。
    #[test]
    fn subscribe_ok_properties_announce_dynamic_groups_for_the_video_track() {
        assert_eq!(
            subscribe_ok_properties(PublishedTrack::Video, false, DEFAULT_CACHE_DURATION_MS)
                .dynamic_groups(),
            Some(1),
            "映像トラックには告知すること"
        );
        assert!(
            subscribe_ok_properties(PublishedTrack::Video, true, DEFAULT_CACHE_DURATION_MS)
                .dynamic_groups()
                .is_none(),
            "MP4 パススルーでは告知しないこと"
        );
        for track in [PublishedTrack::Audio, PublishedTrack::Catalog] {
            assert!(
                subscribe_ok_properties(track, false, DEFAULT_CACHE_DURATION_MS)
                    .dynamic_groups()
                    .is_none(),
                "音声とカタログには DYNAMIC_GROUPS を載せないこと: {track:?}"
            );
        }
        assert_eq!(
            subscribe_ok_properties(PublishedTrack::Catalog, false, DEFAULT_CACHE_DURATION_MS)
                .len(),
            0,
            "カタログには何も載せないこと"
        );
    }

    /// キーフレームを強制できる要求だけを受け付けること
    ///
    /// 値が 0 か現在の Group より大きいときだけ受け付ける
    /// (draft-ietf-moq-transport-23 §9.19.19)。音声やカタログのトラック宛ての要求、および
    /// キーフレームを強制できない経路 (MP4 パススルー) の要求では映像のキーフレームを
    /// 強制しない。
    #[test]
    fn accepted_new_group_request_checks_the_track_and_the_value() {
        let parameters = |next_group_id: u64| {
            let mut parameters = MessageParameters::new();
            parameters.push(MessageParameter {
                param_type: PARAM_NEW_GROUP_REQUEST,
                value: MessageParameterValue::VarInt(next_group_id),
            });
            parameters
        };
        let current = Some(100);

        assert_eq!(
            accepted_new_group_request(true, &parameters(0), current),
            Some(0),
            "値 0 は受け付けること"
        );
        assert_eq!(
            accepted_new_group_request(true, &parameters(101), current),
            Some(101),
            "現在の Group より大きい値は受け付けること"
        );
        assert_eq!(
            accepted_new_group_request(true, &parameters(100), current),
            None,
            "現在の Group と同じ値は受け付けないこと"
        );
        assert_eq!(
            accepted_new_group_request(true, &parameters(99), current),
            None,
            "過去の Group への要求は受け付けないこと"
        );
        assert_eq!(
            accepted_new_group_request(false, &parameters(0), current),
            None,
            "キーフレームを強制できない要求は受け付けないこと"
        );
        assert_eq!(
            accepted_new_group_request(true, &MessageParameters::new(), current),
            None,
            "要求が無い場合は受け付けないこと"
        );
    }

    /// 映像トラックの PUBLISH に DYNAMIC_GROUPS=1 を載せること
    ///
    /// 購読者は DYNAMIC_GROUPS=1 を知らないと REQUEST_UPDATE で NEW_GROUP_REQUEST を
    /// 送れない (draft-ietf-moq-transport-23 §9.19.19)。音声とカタログのトラックには
    /// 載せないため、空の Track Properties では告知されないことも確かめる。
    #[test]
    fn video_track_properties_announce_dynamic_groups() {
        let properties = video_track_properties(DEFAULT_CACHE_DURATION_MS);
        assert_eq!(
            properties.dynamic_groups(),
            Some(1),
            "映像トラックの PUBLISH に DYNAMIC_GROUPS=1 を載せること"
        );
        assert_eq!(
            properties.len(),
            2,
            "映像トラックは DYNAMIC_GROUPS と MAX_CACHE_DURATION を載せること"
        );
        assert!(
            TrackProperties::new().dynamic_groups().is_none(),
            "空の Track Properties では告知しないこと"
        );
    }

    /// 出力フレームの Timestamp がタイムスケール単位からマイクロ秒へ換算されること
    ///
    /// live capture はマイクロ秒をそのまま載せるため換算しない。MP4 の経路では
    /// 入力トラックのタイムスケール単位であり、時間ベースの判定にはマイクロ秒が要る。
    #[test]
    fn frame_timestamp_is_converted_to_microseconds() {
        assert_eq!(
            frame_timestamp_us(1_700_000_000_000_000, None),
            1_700_000_000_000_000,
            "live capture はマイクロ秒をそのまま使うこと"
        );
        assert_eq!(
            frame_timestamp_us(9_000, Some(90_000)),
            100_000,
            "90000 タイムスケールの 9000 が 100000 マイクロ秒になること"
        );
    }

    /// keyframe の映像 LOC プロパティ: Video Frame Marking / Timestamp / Timescale / Video Config が付与され encode できること
    ///
    /// MP4 の経路では入力ファイルのメディア時刻を入力トラックの timescale で送るため、
    /// Timescale を載せる。
    #[test]
    fn build_video_loc_properties_keyframe() {
        let frame = EncodedFrame {
            data: vec![0xAA, 0xBB],
            is_keyframe: true,
            timestamp: 3000,
            video_config: Some(vec![0x01, 0x02]),
        };
        let props = build_video_loc_properties(&frame, Some(90_000));
        // RFC 9626 §3.2: キーフレーム → S=1, E=1, I=1 → 0xE0
        assert_eq!(
            props.video_frame_marking(),
            Some([0xE0u8].as_slice()),
            "keyframe の Video Frame Marking は [0xE0] であること"
        );
        assert_eq!(props.timestamp(), Some(3000), "Timestamp が付与されること");
        assert_eq!(
            props.timescale(),
            Some(90_000),
            "MP4 の経路では keyframe に Timescale が付与されること"
        );
        assert_eq!(
            props.video_config(),
            Some([0x01u8, 0x02].as_slice()),
            "keyframe では Video Config が付与されること"
        );
        props.encode().expect("LOC プロパティは encode できること");
    }

    /// live capture の映像 LOC プロパティ: keyframe でも Timescale が付与されないこと
    ///
    /// LOC は Timescale が無ければ Timestamp を Unix epoch マイクロ秒として扱う
    /// (draft-ietf-moq-loc-05 §2.3.1.1)。delta frame を単体で見ても同じ解釈になる。
    #[test]
    fn build_video_loc_properties_live_capture_has_no_timescale() {
        let frame = EncodedFrame {
            data: vec![0xAA, 0xBB],
            is_keyframe: true,
            timestamp: 1_700_000_000_000_000,
            video_config: Some(vec![0x01, 0x02]),
        };
        let props = build_video_loc_properties(&frame, None);
        assert_eq!(
            props.timestamp(),
            Some(1_700_000_000_000_000),
            "Timestamp が付与されること"
        );
        assert_eq!(
            props.timescale(),
            None,
            "live capture では keyframe でも Timescale を付与しないこと"
        );
        props.encode().expect("LOC プロパティは encode できること");
    }

    /// 非 keyframe の映像 LOC プロパティ: Video Frame Marking / Timestamp / Timescale が付与され、
    /// Video Config は付与されずに encode できること
    ///
    /// MP4 の経路では非 keyframe にも Timescale を付ける。付けないと購読側が Timestamp を
    /// Unix epoch マイクロ秒として解釈する (draft-ietf-moq-loc-05 §2.3.1.1)。
    #[test]
    fn build_video_loc_properties_non_keyframe() {
        let frame = EncodedFrame {
            data: vec![0xCC],
            is_keyframe: false,
            timestamp: 3033,
            video_config: None,
        };
        let props = build_video_loc_properties(&frame, Some(90_000));
        // RFC 9626 §3.2: 非 keyframe → S=1, E=1, I=0 → 0xC0
        assert_eq!(
            props.video_frame_marking(),
            Some([0xC0u8].as_slice()),
            "非 keyframe の Video Frame Marking は [0xC0] であること"
        );
        assert_eq!(props.timestamp(), Some(3033), "Timestamp が付与されること");
        assert_eq!(
            props.timescale(),
            Some(90_000),
            "MP4 の経路では非 keyframe にも Timescale が付与されること"
        );
        assert_eq!(
            props.video_config(),
            None,
            "非 keyframe では Video Config は付与されないこと"
        );
        props.encode().expect("LOC プロパティは encode できること");
    }

    /// Audio Config 付きの音声 LOC プロパティ: Timestamp / Timescale / Audio Config が付与され encode できること
    ///
    /// MP4 の経路では入力ファイルのメディア時刻を入力トラックの timescale で送る。
    #[test]
    fn build_audio_loc_properties_with_audio_config() {
        let opus_head = shiguredo_moqt::loc::audio_config::OpusHead::new(48_000, 1).encode();
        let props = build_audio_loc_properties(960, Some(48_000), Some(&opus_head));
        assert_eq!(props.timestamp(), Some(960), "Timestamp が付与されること");
        assert_eq!(
            props.timescale(),
            Some(48_000),
            "MP4 の経路では Timescale が付与されること"
        );
        // Audio Config が OpusHead バイト列であること
        assert_eq!(
            props.audio_config(),
            Some(opus_head.as_slice()),
            "Audio Config に OpusHead が付与されること"
        );
        props.encode().expect("LOC プロパティは encode できること");
    }

    /// Audio Config なしの音声 LOC プロパティ: Timestamp / Timescale のみが付与され encode できること
    #[test]
    fn build_audio_loc_properties_without_audio_config() {
        let props = build_audio_loc_properties(1920, Some(48_000), None);
        assert_eq!(props.timestamp(), Some(1920), "Timestamp が付与されること");
        assert_eq!(
            props.timescale(),
            Some(48_000),
            "Timescale が付与されること"
        );
        assert_eq!(
            props.audio_config(),
            None,
            "Audio Config は付与されないこと"
        );
        props.encode().expect("LOC プロパティは encode できること");
    }

    /// live capture の音声 LOC プロパティ: Timestamp のみで Timescale が付与されないこと
    ///
    /// LOC は Timescale が無ければ Timestamp を Unix epoch マイクロ秒として扱う
    /// (draft-ietf-moq-loc-05 §2.3.1.1)。
    #[test]
    fn build_audio_loc_properties_live_capture_has_no_timescale() {
        let props = build_audio_loc_properties(1_700_000_000_000_000, None, None);
        assert_eq!(
            props.timestamp(),
            Some(1_700_000_000_000_000),
            "Timestamp が付与されること"
        );
        assert_eq!(
            props.timescale(),
            None,
            "live capture では Timescale を付与しないこと"
        );
        props.encode().expect("LOC プロパティは encode できること");
    }

    /// 残差の要約が、トラックごとの最小値と中央値を返すこと
    #[test]
    fn capture_clock_residuals_summarize_both_tracks() {
        let mut residuals = CaptureClockResiduals::new();
        // 要約を出す間隔の中では返さない
        assert!(
            residuals
                .record(CaptureTrack::Video, 30_000, 1_000_000)
                .is_none()
        );
        assert!(
            residuals
                .record(CaptureTrack::Audio, 10_000, 2_000_000)
                .is_none()
        );
        assert!(
            residuals
                .record(CaptureTrack::Video, 20_000, 3_000_000)
                .is_none()
        );
        assert!(
            residuals
                .record(CaptureTrack::Video, 40_000, 4_000_000)
                .is_none()
        );
        // 5 秒ぶん経過すると、映像は 4 件の中央値、音声は 1 件の値になる
        let [video, audio] = residuals
            .record(CaptureTrack::Video, 50_000, 6_000_000)
            .expect("間隔が空けば要約を返すこと");
        assert_eq!(video.min_us, 20_000, "映像の最小値");
        assert_eq!(video.median_us, 40_000, "映像の中央値");
        assert_eq!(video.samples, 4, "映像の件数");
        assert_eq!(audio.min_us, 10_000, "音声の最小値");
        assert_eq!(audio.median_us, 10_000, "音声の中央値");
        assert_eq!(audio.samples, 1, "音声の件数");
    }

    /// 片方のトラックしか観測していなければ要約を出さないこと
    #[test]
    fn capture_clock_residuals_need_both_tracks() {
        let mut residuals = CaptureClockResiduals::new();
        assert!(
            residuals
                .record(CaptureTrack::Video, 30_000, 10_000_000)
                .is_none(),
            "音声が無ければ要約を出さないこと"
        );
        assert!(
            residuals
                .record(CaptureTrack::Audio, 10_000, 16_000_000)
                .is_some(),
            "両方そろえば要約を出すこと"
        );
    }

    /// 音声の補正の統計をミリ秒へ換算してログに出せること
    #[test]
    fn format_audio_offset_stats_converts_to_millis() {
        let stats = AudioTimestampOffsetStats {
            current_us: 310_000,
            min_us: 305_000,
            max_us: 810_000,
            slope_10s_us_per_second: Some(50_000),
            slope_60s_us_per_second: None,
            applied_us: Some(805_000),
            samples: 42,
        };
        let text = format_audio_offset_stats(Some(stats));
        assert!(
            text.contains("current=310.0ms"),
            "現在値がミリ秒で出ること: {text}"
        );
        assert!(
            text.contains("min=305.0ms"),
            "最小値がミリ秒で出ること: {text}"
        );
        assert!(
            text.contains("max=810.0ms"),
            "最大値がミリ秒で出ること: {text}"
        );
        assert!(
            text.contains("applied=805.0ms"),
            "適用中の補正がミリ秒で出ること: {text}"
        );
        assert!(
            text.contains("slope_10s=50.0"),
            "傾きがミリ秒 / 秒で出ること: {text}"
        );
        assert!(
            text.contains("slope_60s=none"),
            "傾きが求まらなければ none と出ること: {text}"
        );
        assert!(text.contains("samples=42"), "サンプル数が出ること: {text}");
    }

    /// 音声の補正の統計が無いときは none と出すこと
    #[test]
    fn format_audio_offset_stats_without_observation() {
        assert_eq!(
            format_audio_offset_stats(None),
            "none",
            "観測が無ければ none と出すこと"
        );
    }

    /// capture のメディア時刻を epoch マイクロ秒へ換算できること
    ///
    /// fake capture のメディア時刻は 0 起点であり、読んだ壁時計を基準にした対応で写る。
    #[test]
    fn map_capture_timestamp_converts_zero_based_media_time() {
        let mut mapper = WallClockMapper::new();
        let wall_clock_us = 1_700_000_000_000_000;
        let mut residuals = CaptureClockResiduals::new();
        let timestamp_us = map_capture_timestamp_us(&mut mapper, &mut residuals, 0, wall_clock_us)
            .expect("換算できること");
        assert_eq!(
            timestamp_us, wall_clock_us as u64,
            "0 起点のメディア時刻が読んだ壁時計へ写ること"
        );

        // 同じ間隔で進む次のフレームも壁時計に追随すること
        let timestamp_us =
            map_capture_timestamp_us(&mut mapper, &mut residuals, 33_333, wall_clock_us + 33_333)
                .expect("換算できること");
        assert_eq!(
            timestamp_us,
            (wall_clock_us + 33_333) as u64,
            "次のフレームも読んだ壁時計へ写ること"
        );
    }

    /// 起源の違う音声と映像の Timestamp が同じ epoch マイクロ秒軸に載ること
    ///
    /// capture のメディア時刻の起源は経路ごとに違う (mach 絶対時刻 / monotonic / 0 起点)。
    /// トラックごとに別の時計を持ち、それぞれフレームを読んだ壁時計へ写すため、
    /// 起源が違っても同じ epoch マイクロ秒軸に載る。
    #[test]
    fn video_and_audio_timestamps_share_the_epoch_axis() {
        let base_us: i64 = 1_700_000_000_000_000;
        let mut video_clock = WallClockMapper::new();
        let mut audio_clock = AudioTimestampClock::new();
        let mut residuals = CaptureClockResiduals::new();

        // 映像は 0 起点のメディア時刻、音声は起動から 5 秒進んだ monotonic なメディア時刻
        let mut video_timestamps = Vec::new();
        let mut audio_timestamps = Vec::new();
        for index in 0..30i64 {
            let video_media_us = index * 33_333;
            video_timestamps.push(
                map_capture_timestamp_us(
                    &mut video_clock,
                    &mut residuals,
                    video_media_us,
                    base_us + video_media_us,
                )
                .expect("換算できること"),
            );
            let audio_media_us = 5_000_000 + index * 20_000;
            audio_timestamps.push(
                map_audio_capture_timestamp_us(
                    &mut audio_clock,
                    &mut residuals,
                    audio_media_us,
                    base_us + index * 20_000,
                )
                .expect("換算できること"),
            );
        }

        assert!(
            video_timestamps.windows(2).all(|pair| pair[0] < pair[1]),
            "映像の Timestamp が単調に増加すること"
        );
        assert!(
            audio_timestamps.windows(2).all(|pair| pair[0] < pair[1]),
            "音声の Timestamp が単調に増加すること"
        );
        // 同じ時点のフレームが同じ epoch マイクロ秒になること
        assert_eq!(
            (video_timestamps[0], audio_timestamps[0]),
            (base_us as u64, base_us as u64),
            "起源の違う 2 トラックが同じ時点から始まること"
        );
        for (index, timestamp_us) in video_timestamps.iter().enumerate() {
            assert_eq!(
                *timestamp_us,
                (base_us + index as i64 * 33_333) as u64,
                "映像の Timestamp が読んだ壁時計に一致すること: index={index}"
            );
        }
        for (index, timestamp_us) in audio_timestamps.iter().enumerate() {
            assert_eq!(
                *timestamp_us,
                (base_us + index as i64 * 20_000) as u64,
                "音声の Timestamp が読んだ壁時計に一致すること: index={index}"
            );
        }
    }

    /// 読み取りの遅れが小さいフレームに合わせて対応が収束すること
    ///
    /// 1 フレーム目を大きく遅れて読んでも、遅れの小さいフレームが届くにつれて換算した
    /// Timestamp が読んだ壁時計へ一致していく。収束の途中でも前のフレームより戻らない。
    #[test]
    fn map_capture_timestamp_converges_to_wall_clock() {
        let mut mapper = WallClockMapper::new();
        let base = 1_700_000_000_000_000;
        let frame_interval_us: u64 = 33_333;
        // 1 フレーム目は 100 ms 遅れて読んだものとする
        let mut residuals = CaptureClockResiduals::new();
        let mut previous = map_capture_timestamp_us(&mut mapper, &mut residuals, 0, base + 100_000)
            .expect("換算できること");
        assert_eq!(
            previous,
            (base + 100_000) as u64,
            "最初は記録した対応をそのまま使うこと"
        );

        // 以降は 10 ms 遅れで読み続ける (対応の目標が 10 ms 遅れへ小さくなる)
        for index in 1..=10u64 {
            let media_us = i64::try_from(index * frame_interval_us).expect("範囲内であること");
            let wall_clock_us = base + 10_000 + media_us;
            let timestamp_us =
                map_capture_timestamp_us(&mut mapper, &mut residuals, media_us, wall_clock_us)
                    .expect("換算できること");
            assert!(
                timestamp_us > previous,
                "収束の途中でも換算した時刻が戻らないこと: index={index}"
            );
            previous = timestamp_us;
            if index == 10 {
                assert_eq!(
                    timestamp_us, wall_clock_us as u64,
                    "対応が収束して読んだ壁時計と一致すること"
                );
            }
        }
        assert_eq!(
            mapper.offset_us(),
            Some(base + 10_000),
            "対応が遅れの最も小さいフレームへ収束すること"
        );
    }

    /// 桁あふれせず、Unix epoch より前を返さないこと
    #[test]
    fn map_audio_capture_timestamp_is_never_negative() {
        let mut clock = AudioTimestampClock::new();
        let mut residuals = CaptureClockResiduals::new();
        let timestamp_us =
            map_audio_capture_timestamp_us(&mut clock, &mut residuals, -10_000, -5_000)
                .expect("換算できること");
        assert_eq!(timestamp_us, 0, "Unix epoch より前は 0 にすること");
    }

    /// サンプル数をマイクロ秒へ換算できること
    #[test]
    fn samples_to_micros_converts_sample_counts() {
        assert_eq!(samples_to_micros(960, 48_000), 20_000, "20 ms になること");
        assert_eq!(samples_to_micros(0, 48_000), 0, "0 サンプルは 0 であること");
        assert_eq!(
            samples_to_micros(1, 48_000),
            20,
            "端数は切り捨てること (48 kHz の 1 サンプルは 20.8 us)"
        );
    }

    /// timescale 単位のメディア時刻をマイクロ秒へ換算できること
    #[test]
    fn media_time_to_micros_converts_media_time() {
        assert_eq!(
            media_time_to_micros(90_000, 90_000),
            1_000_000,
            "1 秒になること"
        );
        assert_eq!(media_time_to_micros(0, 48_000), 0, "0 は 0 であること");
        assert_eq!(
            media_time_to_micros(u64::MAX, 1),
            u64::MAX,
            "桁あふれは飽和させること"
        );
    }

    /// 1 つの capture フレームから複数の Object を切り出すと Timestamp が進むこと
    ///
    /// バッファ先頭の時刻から切り出し済みサンプル数ぶん進めるため、同じ capture
    /// フレーム由来の複数 Object が同じ Timestamp にならない。
    #[test]
    fn audio_timeline_advances_timestamps_within_a_capture_frame() {
        let mut timeline = AudioCaptureTimeline::new();
        let head_epoch_us = 1_700_000_000_000_000;
        timeline.observe_frame(head_epoch_us, 0, 48_000);

        let timestamps: Vec<u64> = (0..3)
            .map(|_| timeline.next_chunk_timestamp_us(960, 48_000))
            .collect();
        assert_eq!(
            timestamps,
            vec![
                head_epoch_us,
                head_epoch_us + 20_000,
                head_epoch_us + 40_000
            ],
            "20 ms ずつ進むこと"
        );
        assert!(
            timestamps.windows(2).all(|pair| pair[0] < pair[1]),
            "Timestamp が単調に増加すること"
        );
    }

    /// 再エンコードで 1 つの入力から複数の Object を切り出すと Timestamp が進むこと
    ///
    /// 0339 の分割で、次のチャンクの時刻を呼び出し側が捨てていたため、同じ入力から
    /// 切り出した Object がすべて入力の時刻になっていた。時刻は入力の timescale で
    /// 1 チャンク分ずつ進む。
    #[test]
    fn reencode_timeline_advances_timestamps_within_an_input() {
        // 入力音声トラックの timescale が 48 kHz の場合、20 ms は 960 進む
        let mut timeline = ReencodeChunkTimeline::new(96_000, 48_000);
        let timestamps: Vec<u64> = (0..3)
            .map(|_| timeline.next_chunk_timestamp(960, 48_000))
            .collect();
        assert_eq!(
            timestamps,
            vec![96_000, 96_960, 97_920],
            "入力の timescale で 20 ms (960) ずつ進むこと"
        );
    }

    /// 入力の timescale がエンコーダのサンプルレートと異なっても、入力の単位で進むこと
    ///
    /// Timestamp は入力の timescale のまま送るため、進む量も入力の単位で求める。
    #[test]
    fn reencode_timeline_advances_in_the_input_timescale() {
        // 入力の timescale が 44.1 kHz の場合、20 ms は 882 進む
        let mut timeline = ReencodeChunkTimeline::new(0, 44_100);
        assert_eq!(
            timeline.next_chunk_timestamp(960, 48_000),
            0,
            "最初のチャンクは入力の時刻であること"
        );
        assert_eq!(
            timeline.next_chunk_timestamp(960, 48_000),
            882,
            "2 つ目のチャンクは入力の timescale で 20 ms (882) 進むこと"
        );
    }

    /// バッファに残ったサンプルの先頭時刻を capture フレームの時刻から逆算すること
    #[test]
    fn audio_timeline_derives_head_from_buffered_samples() {
        let mut timeline = AudioCaptureTimeline::new();
        // 前のフレームのサンプルが 480 (10 ms) 残っている状態で次のフレームが届く
        let frame_epoch_us = 1_700_000_000_020_000;
        timeline.observe_frame(frame_epoch_us, 480, 48_000);
        assert_eq!(
            timeline.next_chunk_timestamp_us(960, 48_000),
            frame_epoch_us - 10_000,
            "バッファ先頭はフレームの時刻から残りサンプル数ぶん前になること"
        );
        assert_eq!(
            timeline.next_chunk_timestamp_us(960, 48_000),
            frame_epoch_us + 10_000,
            "切り出したぶんだけ次のチャンクが進むこと"
        );
    }

    /// capture フレームを取りこぼしてもバッファ先頭の時刻が壁時計に追随すること
    ///
    /// 蓄積サンプル数だけで進めると取りこぼしたぶんがずれ続けるため、フレームを
    /// 受け取るたびに基準を取り直す。
    #[test]
    fn audio_timeline_follows_wall_clock_across_dropped_frames() {
        let mut timeline = AudioCaptureTimeline::new();
        let first_epoch_us = 1_700_000_000_000_000;
        timeline.observe_frame(first_epoch_us, 0, 48_000);
        assert_eq!(
            timeline.next_chunk_timestamp_us(960, 48_000),
            first_epoch_us,
            "最初のフレームはその時刻で切り出すこと"
        );

        // 200 ms ぶんのフレームを取りこぼして次のフレームが届く
        let second_epoch_us = first_epoch_us + 200_000;
        timeline.observe_frame(second_epoch_us, 0, 48_000);
        assert_eq!(
            timeline.next_chunk_timestamp_us(960, 48_000),
            second_epoch_us,
            "取りこぼしたぶんを蓄積せず、届いたフレームの時刻で切り出すこと"
        );
    }

    /// `TransportError` の接続クローズだけをセッション終了として扱う
    ///
    /// MoqtClient の後始末 API は `Error` ではなく `TransportError` を返すため、`Error` 側の
    /// 判定 (`is_transport_session_end`) とは別に variant を固定する。接続クローズ以外は
    /// 異常として warn で出す。
    #[test]
    fn is_connection_closed_only_matches_connection_closed() {
        assert!(
            is_connection_closed(&TransportError::ConnectionClosed),
            "接続クローズはセッション終了として扱うこと"
        );

        for error in [
            TransportError::StreamClosed,
            TransportError::Quic("connection failed".to_string()),
            TransportError::ConnectFailed { status: Some(404) },
            TransportError::ProtocolNegotiationFailed {
                error_code: shiguredo_http3::webtransport::ErrorCode::AlpnError as u64,
            },
            TransportError::InvalidState("invalid state".to_string()),
            TransportError::Internal("internal".to_string()),
        ] {
            assert!(
                !is_connection_closed(&error),
                "接続クローズ以外はセッション終了として扱わないこと: {error}"
            );
        }
    }

    /// 接続クローズだけをセッション終了として扱い、他のエラーは異常として扱う
    ///
    /// セッション終了として扱わないエラーは `?` で `run` を抜ける (終了コード 1)。
    /// 判定は `Error` の variant で行うため、`WebTransport` に畳まれる他の transport エラーが
    /// 混ざらないことを固定する。
    #[test]
    fn is_transport_session_end_only_matches_connection_closed() {
        assert!(
            is_transport_session_end(&Error::from(TransportError::ConnectionClosed)),
            "接続クローズはセッション終了として扱うこと"
        );
        assert!(
            is_transport_session_end(&Error::from(TransportError::PeerSessionClosed {
                error_code: shiguredo_moqt::error::SESSION_CONTROL_MESSAGE_TIMEOUT,
            })),
            "peer 起点のセッション終了もセッション終了として扱うこと"
        );

        for error in [
            TransportError::StreamClosed,
            TransportError::Quic("connection failed".to_string()),
            TransportError::ConnectFailed { status: Some(404) },
            // プロトコル交渉の失敗は通信の前提が揃わなかった異常終了であり、セッション終了ではない
            TransportError::ProtocolNegotiationFailed {
                error_code: shiguredo_http3::webtransport::ErrorCode::AlpnError as u64,
            },
            TransportError::InvalidState("invalid state".to_string()),
            TransportError::Internal("internal".to_string()),
        ] {
            let error = Error::from(error);
            assert!(
                !is_transport_session_end(&error),
                "transport の他のエラーはセッション終了として扱わないこと: {error}"
            );
        }

        for error in [
            // `WebTransport` に畳まれるエラーはセッション終了ではない
            Error::WebTransport("stream closed".to_string()),
            Error::Other("other".to_string()),
            Error::Io(std::io::Error::other("io failed")),
            Error::Moqt(shiguredo_moqt::error::MessageError::UnexpectedEof),
        ] {
            assert!(
                !is_transport_session_end(&error),
                "transport 以外のエラーはセッション終了として扱わないこと: {error}"
            );
        }
    }

    /// カタログ送出のエラーを 3 分類へ写すこと
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): peer の
    /// STOP_SENDING は該当ストリームだけの終端であり、セッションは継続する。
    #[test]
    fn classify_catalog_send_error_maps_each_kind() {
        assert_eq!(
            classify_catalog_send_error(None),
            CatalogSendErrorKind::None,
            "エラーが無ければ None を返すこと"
        );
        assert_eq!(
            classify_catalog_send_error(Some(&Error::from(TransportError::ConnectionClosed))),
            CatalogSendErrorKind::SessionEnded,
            "接続クローズはセッション終了として扱うこと"
        );
        assert_eq!(
            classify_catalog_send_error(Some(&Error::StreamReset { error_code: 0 })),
            CatalogSendErrorKind::PeerStreamReset,
            "STOP_SENDING は peer のストリーム終端として扱うこと"
        );
        assert_eq!(
            classify_catalog_send_error(Some(&Error::Other("encode failed".to_string()))),
            CatalogSendErrorKind::MessageError,
            "それ以外は MOQT メッセージのエラーとして扱うこと"
        );
    }

    /// peer のストリーム終端だけを `is_peer_stream_reset` が真とする
    ///
    /// 該当ストリームだけの終端でありセッションは継続するため、pipeline は致命エラーに
    /// しない。セッション終了 (`ConnectionClosed`) は別扱いのままであることも固定する。
    #[test]
    fn is_peer_stream_reset_only_matches_stream_reset() {
        assert!(
            is_peer_stream_reset(&Error::from(TransportError::StreamReset {
                error_code: 0x1
            })),
            "peer のストリーム終端は真とすること"
        );
        for error in [
            Error::from(TransportError::ConnectionClosed),
            Error::from(TransportError::Quic("connection failed".to_string())),
            Error::Other("other".to_string()),
        ] {
            assert!(
                !is_peer_stream_reset(&error),
                "ストリーム終端以外は偽とすること: {error}"
            );
        }
    }

    /// 後始末の `finish` の失敗を info にする条件 (真理値表)
    ///
    /// 期待される失敗はセッション終了・ transport によるセッション終了・ peer の cancel であり、
    /// それ以外は warn にする。FIN / RESET 送信済みのストリームが返す
    /// `TransportError::StreamClosed` は `Error` に variant が無いため warn のままになる。
    ///
    /// 呼び出し側 (`run` の後始末) は実 relay が必要なため本テストでは観測できず、レビューで
    /// 確認する (`session_ended` を渡していること、真 = `info!` の写像)。
    #[test]
    fn cleanup_finish_is_expected_matches_the_truth_table() {
        let stream_reset = Error::from(TransportError::StreamReset { error_code: 0x1 });
        let connection_closed = Error::from(TransportError::ConnectionClosed);
        let stream_closed = Error::from(TransportError::StreamClosed);
        let other = Error::Other("encode failed".to_string());

        // セッション終了を観測していれば、どの失敗も期待される
        for error in [&stream_reset, &connection_closed, &stream_closed, &other] {
            assert!(
                cleanup_finish_is_expected(true, error),
                "セッション終了後の失敗は期待されること: {error}"
            );
        }

        // セッション終了を観測していなくても、接続クローズと peer の cancel は期待される
        assert!(
            cleanup_finish_is_expected(false, &connection_closed),
            "接続クローズは期待されること"
        );
        assert!(
            cleanup_finish_is_expected(false, &stream_reset),
            "peer の cancel は期待されること"
        );

        // それ以外は warn のままにする
        assert!(
            !cleanup_finish_is_expected(false, &stream_closed),
            "FIN / RESET 送信済みのストリームへの送信は期待される失敗に数えないこと: {stream_closed}"
        );
        assert!(
            !cleanup_finish_is_expected(false, &other),
            "その他の失敗は期待される失敗に数えないこと: {other}"
        );
    }

    /// テスト用のエンコード済みフレームを構築する
    fn test_encoded_frame(timestamp: u64) -> EncodedFrame {
        EncodedFrame {
            data: vec![0x01],
            is_keyframe: false,
            timestamp,
            video_config: None,
        }
    }

    /// 再エンコードの入力 PTS が出力フレームへ引き継がれること
    ///
    /// 0 フレームを返した入力の PTS は次に出力されたフレームへ割り当てる。
    #[test]
    fn assign_input_timestamps_follows_input_pts() {
        let mut pending = VecDeque::new();
        assign_input_timestamps(&mut pending, Some(1_000), Some(48_000), &mut []);
        assert_eq!(pending.len(), 1, "0 フレームでも PTS が残ること");

        let mut frames = vec![test_encoded_frame(10), test_encoded_frame(20)];
        assign_input_timestamps(&mut pending, Some(2_000), Some(48_000), &mut frames);
        assert_eq!(frames[0].timestamp, 1_000, "引き継いだ PTS が使われること");
        assert_eq!(frames[1].timestamp, 2_000, "入力の PTS が使われること");
        assert!(pending.is_empty(), "割り当て後は空になること");

        // 入力タイムスタンプが無く、送る単位も encoder のものであれば、採番を保持する
        let mut frames = vec![test_encoded_frame(30)];
        assign_input_timestamps(&mut pending, None, None, &mut frames);
        assert_eq!(frames[0].timestamp, 30, "エンコーダの採番が残ること");
    }

    // 入力より出力が多いときは、余ったフレームを encoder のマイクロ秒から入力の単位へ戻す
    #[test]
    fn assign_input_timestamps_converts_extra_frames_to_the_input_timescale() {
        let mut pending = VecDeque::new();
        // 入力 1 つに対して 2 フレームが出た。encoder は先頭にマイクロ秒 (2_000)、
        // 次に 1 フレーム間隔ぶん (35_000 = 29_000 + 6_000) を付ける
        let mut frames = vec![test_encoded_frame(2_000), test_encoded_frame(35_000)];
        assign_input_timestamps(&mut pending, Some(200), Some(1_000_000), &mut frames);
        assert_eq!(frames[0].timestamp, 200, "入力の PTS が使われること");
        assert_eq!(
            frames[1].timestamp, 35_000,
            "timescale が 1_000_000 ならマイクロ秒と同じ値になること"
        );

        // 48 kHz なら 35_000 マイクロ秒は 1_680 サンプル
        let mut pending = VecDeque::new();
        let mut frames = vec![test_encoded_frame(2_000), test_encoded_frame(35_000)];
        assign_input_timestamps(&mut pending, Some(200), Some(48_000), &mut frames);
        assert_eq!(frames[0].timestamp, 200, "入力の PTS が使われること");
        assert_eq!(
            frames[1].timestamp, 1_680,
            "余ったフレームを入力の単位へ戻すこと"
        );
    }

    // live capture とエンコード済みサンプルの経路では単位を変えない
    #[test]
    fn assign_input_timestamps_keeps_the_unit_without_a_timescale() {
        let mut pending = VecDeque::new();
        let mut frames = vec![test_encoded_frame(1_700_000_000_000_000)];
        assign_input_timestamps(&mut pending, None, None, &mut frames);
        assert_eq!(
            frames[0].timestamp, 1_700_000_000_000_000,
            "epoch マイクロ秒のまま送ること"
        );
    }

    /// peer_harness を使った publisher パイプラインの統合テスト
    ///
    /// in-process の実 QUIC peer (`TestPeerServer` / `TestPeer`) と接続し、
    /// `serve_peer_request` / `serve_fetch_entries` / `run` の統合経路を実行で検証する。
    /// モックやスタブは使わない。すべての待ち合わせに上限を設け、`sleep` で時間を待たずに
    /// イベントで進める。`run` を駆動するテストは `ShutdownController` で終了させ、
    /// 終了結果まで確認する。
    ///
    /// 各テストは `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]` を使う。
    /// 統合テストは実 QUIC 接続と複数のタスク (run 本体、peer harness、タイマー) を動かす
    /// ため、テストごとに独立した runtime を作る。worker thread を 2 本に固定するのは、
    /// 並列実行時に runtime ごとの thread が CPU を過分割され、受信待ちがタイムアウトするのを
    /// 避けるためである。
    mod peer_integration_tests {
        use std::collections::HashMap;
        use std::fs::File;
        use std::future::Future;
        use std::io::{Seek, SeekFrom, Write};
        use std::num::NonZeroU32;
        use std::path::{Path, PathBuf};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        use shiguredo_moqt::error::STREAM_INTERNAL_ERROR;
        use shiguredo_moqt::locmaf::{LocmafHeaderKind, LocmafTrexDefaults};
        use shiguredo_moqt::message::{
            ControlMessage, Publish, RequestError, RequestOk, Subscribe, SubscribeOk,
        };
        use shiguredo_moqt::message_parameter::{
            LocationFilter, MessageParameter, MessageParameterValue, PARAM_FILL_PARAMETERS,
            PARAM_GROUP_ORDER, PARAM_LOCATION_FILTER, PARAM_NEW_GROUP_REQUEST, PARAM_PAUSED,
            PARAM_SUBGROUP_FILTER,
        };
        use shiguredo_moqt::msf::{CmsfDrmUrl, MsfCatalogDocument, MsfCompression};
        use shiguredo_moqt::session::types::RequestStreamEnd;
        use shiguredo_moqt::stream::decoder::{
            DecodedFetchEntry, DecodedSubgroupObject, FetchStreamDecoder, SubgroupStreamDecoder,
        };
        use shiguredo_mp4::bitstream::av1::{
            Av1SampleEntryConfig, build_av01_box_from_config_obus,
        };
        use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
        use shiguredo_mp4::boxes::{
            Brand, EncaBox, EncvBox, FrmaBox, PsshBox, SampleEncryptionInfo, SampleEntry, SchiBox,
            SchmBox, SinfBox, StypBox, TencBox, UnknownBox, VisualSampleEntryFields,
        };
        use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Mp4FileMuxer, Sample, SegmentMuxerOptions};
        use shiguredo_mp4::{Decode, Encode, TrackKind};
        use tokio_moq::peer_harness::{RequestStreamRead, TestPeer, TestPeerServer};
        use tokio_moq::transport::RecvChunk;

        use super::*;

        // `--gop-duration` の既定値はテスト用カタログの宣言値に使う
        use crate::cli::DEFAULT_GOP_DURATION_MS;

        /// 統合テスト全体の上限時間 (ハングを失敗として観測する)
        const TEST_TIMEOUT: Duration = Duration::from_secs(60);

        /// 1 つの待ち合わせの上限時間
        const STEP_TIMEOUT: Duration = Duration::from_secs(10);

        /// 統合テスト用の小さな映像設定
        ///
        /// 解像度と Group 長を小さくし、run を駆動するテストを短時間で決定的にする。
        const TEST_VIDEO_ARGS: &[&str] = &[
            "--fake-capture-device",
            "--width",
            "64",
            "--height",
            "64",
            "--fps",
            "30",
            "--bitrate",
            "200",
            "--gop-duration",
            "200",
        ];

        /// 統合テスト用の音声設定
        ///
        /// 音声は既定で datagram 配送だが、peer harness は Object を decode しないため、
        /// `--audio-subgroup` で subgroup 配送に切り替えて Properties を Subgroup の
        /// デコーダで確認する。
        const TEST_AUDIO_ARGS: &[&str] =
            &["--fake-capture-device", "--no-video", "--audio-subgroup"];

        /// テスト用の AV1 の Sequence Header OBU
        ///
        /// shiguredo_mp4 のテストデータ (`black-av1-config-obus.bin`) と同じバイト列である。
        const AV1_CONFIG_OBUS: &[u8] = &[
            0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
        ];

        /// テスト用 peer へ接続する設定を、接続先 URL を指定して組み立てる
        ///
        /// テスト用 peer は自己署名証明書を使うため、システムルートストアでは検証できない。
        /// `--insecure` を明示して証明書検証をスキップする。
        fn peer_config_for_url(url: &str, extra: &[&str]) -> Config {
            let mut args = vec!["--insecure"];
            args.extend_from_slice(extra);
            config_for_url(url, &args)
        }

        /// `--namespace moq-example` と `--insecure` を含むテスト用の設定を組み立てる
        fn peer_config(extra: &[&str]) -> Config {
            peer_config_for_url("moqt://127.0.0.1:4443", extra)
        }

        /// テスト本体を上限時間で実行する
        ///
        /// Windows の映像キャプチャは COM の初期化スレッドに縛られて `!Send` であり、
        /// `run` の future も `!Send` になる。テストでは `spawn_local` で `run` を起動する
        /// ため、テスト本体を `LocalSet` 上で実行する。本番の `run` は直接 `.await` するので
        /// `Send` を要求しない。
        async fn run_with_timeout(future: impl Future<Output = ()>) {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(tokio::time::timeout(TEST_TIMEOUT, future))
                .await
                .expect("統合テストが上限時間以内に完了すること");
        }

        /// 1 つの待ち合わせを上限時間で実行する
        async fn wait_for<T>(future: impl Future<Output = T>) -> T {
            tokio::time::timeout(STEP_TIMEOUT, future)
                .await
                .expect("待ち合わせが上限時間以内に完了すること")
        }

        /// テストから run の警告ログを待つための tracing layer
        ///
        /// run は非同期タスクとして動くため、thread-local の subscriber ではイベントを
        /// 取りこぼす。テストプロセスで 1 度だけグローバルに設定し、待ちたいテストだけが
        /// [`subscribe_run_logs`] で受信する。並列実行する他のテストのログで受信バッファが
        /// 溢れないよう、pipeline の WARN 以上だけを通す。
        struct RunLogLayer {
            /// 受信したログメッセージの配信
            tx: tokio::sync::broadcast::Sender<String>,
        }

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RunLogLayer {
            fn enabled(
                &self,
                metadata: &tracing::Metadata<'_>,
                _context: tracing_subscriber::layer::Context<'_, S>,
            ) -> bool {
                // run の警告だけでなく、CLI の解析時に出る警告も購読できるようにする
                (metadata.target().starts_with("moq_pub::pipeline")
                    || metadata.target().starts_with("moq_pub::cli"))
                    && matches!(
                        *metadata.level(),
                        tracing::Level::ERROR | tracing::Level::WARN
                    )
            }

            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _context: tracing_subscriber::layer::Context<'_, S>,
            ) {
                #[derive(Default)]
                struct MessageVisitor {
                    message: String,
                }

                impl tracing::field::Visit for MessageVisitor {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "message" {
                            self.message = format!("{value:?}");
                        }
                    }

                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        if field.name() == "message" {
                            self.message = value.to_string();
                        }
                    }
                }

                let mut visitor = MessageVisitor::default();
                event.record(&mut visitor);
                let _ = self.tx.send(visitor.message);
            }
        }

        /// DRM の警告を見るテストを直列化するためのロック
        ///
        /// ログはテストバイナリ全体で共有されるため、DRM の警告を見るテスト同士が並ぶと
        /// 他のテストの警告を拾う。ロックで 1 つずつ実行する。
        static DRM_LOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

        /// run / CLI の警告ログ購読を作る
        ///
        /// テストプロセスで 1 度だけ購読を設定する。全テストのログが流れるため、待つ側は
        /// 目的のメッセージだけを選ぶ。run を起動する前に呼ぶこと (購読開始より前のログは
        /// 届かない)。
        fn subscribe_run_logs() -> tokio::sync::broadcast::Receiver<String> {
            use std::sync::OnceLock;

            use tracing_subscriber::layer::SubscriberExt;

            static LOG_BUS: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
            let tx = LOG_BUS.get_or_init(|| {
                // WARN 以上に絞っているため、並列テストの分を保持できる容量で足りる
                let (tx, _) = tokio::sync::broadcast::channel(1_024);
                let subscriber =
                    tracing_subscriber::registry().with(RunLogLayer { tx: tx.clone() });
                tracing::subscriber::set_global_default(subscriber)
                    .expect("テスト用の tracing subscriber を設定できること");
                tx
            });
            tx.subscribe()
        }

        /// 指定した文字列を含む警告ログが届くまで待つ (上限付き)
        ///
        /// ログメッセージは run の内部状態の契約としてテストが待つ。文言を変えるときは
        /// 実装側のコメントとテストの needle を同時に更新すること。
        async fn wait_for_log(
            receiver: &mut tokio::sync::broadcast::Receiver<String>,
            needle: &str,
        ) {
            let wait = tokio::time::timeout(STEP_TIMEOUT, async {
                loop {
                    match receiver.recv().await {
                        Ok(message) if message.contains(needle) => return,
                        Ok(_) => continue,
                        // 容量超過で取りこぼした場合は次のメッセージを待つ。WARN 以上に
                        // 絞っているため通常は起きない
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            panic!("ログ購読が閉じないこと")
                        }
                    }
                }
            })
            .await;
            assert!(wait.is_ok(), "上限時間内にログ {needle:?} が届くこと");
        }

        /// 同期処理が現在のスレッドへ出すログを集める
        ///
        /// `prepare_inputs` は非同期タスクを起こさずに警告を出すため、スレッドローカルの
        /// subscriber で決定的に集められる。プロセス全体で共有する subscriber を使うと、
        /// 並列に走る他のテストの警告が混ざって警告の回数を数えられない。
        fn capture_sync_logs(f: impl FnOnce()) -> Vec<String> {
            use std::sync::{Arc, Mutex};

            use tracing_subscriber::layer::SubscriberExt;

            #[derive(Clone, Default)]
            struct SharedLogs(Arc<Mutex<Vec<String>>>);

            impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SharedLogs {
                fn on_event(
                    &self,
                    event: &tracing::Event<'_>,
                    _context: tracing_subscriber::layer::Context<'_, S>,
                ) {
                    #[derive(Default)]
                    struct MessageVisitor(String);

                    impl tracing::field::Visit for MessageVisitor {
                        fn record_debug(
                            &mut self,
                            field: &tracing::field::Field,
                            value: &dyn std::fmt::Debug,
                        ) {
                            if field.name() == "message" {
                                self.0 = format!("{value:?}");
                            }
                        }

                        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                            if field.name() == "message" {
                                self.0 = value.to_string();
                            }
                        }
                    }

                    let mut visitor = MessageVisitor::default();
                    event.record(&mut visitor);
                    self.0
                        .lock()
                        .expect("ログの記録を壊さないこと")
                        .push(visitor.0);
                }
            }

            let logs = SharedLogs::default();
            let subscriber = tracing_subscriber::registry().with(logs.clone());
            tracing::subscriber::with_default(subscriber, f);
            logs.0.lock().expect("ログの記録を壊さないこと").clone()
        }

        /// テスト用の QUIC peer サーバーを起動する
        async fn start_peer_server() -> TestPeerServer {
            wait_for(TestPeerServer::start())
                .await
                .expect("テスト用 peer サーバーを起動できること")
        }

        /// run が張った接続を受理し、SETUP を交換する
        async fn accept_publisher(server: &mut TestPeerServer) -> TestPeer {
            let mut peer = wait_for(server.accept())
                .await
                .expect("publisher の接続を受理できること");
            wait_for(peer.establish())
                .await
                .expect("SETUP を交換できること");
            peer
        }

        /// peer サーバーへ publisher として接続し、SETUP まで進める
        ///
        /// 接続先は `server` のアドレスを使う。`config.url` は要求の照合 (namespace / track 名)
        /// にだけ使い、接続先としては使わない。
        async fn connect_client(
            server: &mut TestPeerServer,
            config: &Config,
        ) -> (TestPeer, MoqtClient) {
            let task_monitor = tokio_metrics::TaskMonitor::new();
            let url = parse_url(&format!("moqt://{}", server.local_addr()))
                .expect("テスト用 peer サーバーの URL をパースできること");
            let params = publisher_connect_params(config, &url);
            let (connected, peer) = tokio::join!(
                wait_for(tokio_moq::connect(&params, &task_monitor)),
                accept_publisher(server),
            );
            let (client, _acceptor) = connected.expect("client を確立できること");
            (peer, client)
        }

        /// peer が受理した PUBLISH を読み、REQUEST_OK を返して (request_id, PUBLISH) を返す
        async fn accept_publish(peer: &mut TestPeer) -> (u64, Publish) {
            let message = wait_for(peer.recv_request_start())
                .await
                .expect("request stream を受理できること");
            let ControlMessage::Publish(publish) = message else {
                panic!("PUBLISH として受理されること: {message:?}");
            };
            let request_id = publish.request_id;
            wait_for(peer.send_request_ok(request_id))
                .await
                .expect("PUBLISH に REQUEST_OK を返せること");
            (request_id, publish)
        }

        /// 起動時に発行される PUBLISH のうち `expected_tracks` の本数だけを受理し、
        /// track 名から request id を引ける表を返す
        ///
        /// 読み終えた時点で `expected_tracks` の全 track が届いていることを assert する。
        async fn accept_initial_publishes(
            peer: &mut TestPeer,
            expected_tracks: &[&[u8]],
        ) -> HashMap<Vec<u8>, u64> {
            let mut request_ids = HashMap::new();
            for _ in 0..expected_tracks.len() {
                let (request_id, publish) = accept_publish(peer).await;
                request_ids.insert(publish.track_name, request_id);
            }
            for track in expected_tracks {
                assert!(
                    request_ids.contains_key(*track),
                    "PUBLISH が届くこと: track={}",
                    String::from_utf8_lossy(track)
                );
            }
            request_ids
        }

        /// peer から次に届いた request を取り出す
        async fn next_request(client: &mut MoqtClient) -> IncomingRequest {
            loop {
                match wait_for(client.next_event())
                    .await
                    .expect("イベントを取得できること")
                {
                    Some(ClientEvent::Request(request)) => return request,
                    Some(_) => continue,
                    None => panic!("request が届く前に session が終了しました"),
                }
            }
        }

        /// peer から request stream を開いてメッセージを送り、アプリが受け取った request を返す
        async fn start_peer_request(
            peer: &mut TestPeer,
            client: &mut MoqtClient,
            message: ControlMessage,
        ) -> IncomingRequest {
            wait_for(peer.send_request_start(message))
                .await
                .expect("request stream を開けること");
            next_request(client).await
        }

        /// 1 つのパラメータだけを持つ Message Parameters を組み立てる
        fn one_parameter(parameter: MessageParameter) -> MessageParameters {
            let mut parameters = MessageParameters::new();
            parameters.push(parameter);
            parameters
        }

        /// LOCATION_FILTER だけを持つ Message Parameters を組み立てる
        fn location_filter_parameters(filter: LocationFilter) -> MessageParameters {
            one_parameter(MessageParameter {
                param_type: PARAM_LOCATION_FILTER,
                value: MessageParameterValue::LocationFilter(filter),
            })
        }

        /// GROUP_ORDER だけを持つ Message Parameters を組み立てる
        fn group_order_parameters(order: u8) -> MessageParameters {
            one_parameter(MessageParameter {
                param_type: PARAM_GROUP_ORDER,
                value: MessageParameterValue::Uint8(order),
            })
        }

        /// FILL_PARAMETERS 1 件だけを持つ Message Parameters を組み立てる
        fn fill_parameters(inner: MessageParameters) -> MessageParameters {
            one_parameter(MessageParameter {
                param_type: PARAM_FILL_PARAMETERS,
                value: MessageParameterValue::FillParameters(inner),
            })
        }

        /// 内側に LOCATION_FILTER 1 件だけを持つ FILL_PARAMETERS を組み立てる
        fn fill_location_filter_parameters(filter: LocationFilter) -> MessageParameters {
            fill_parameters(location_filter_parameters(filter))
        }

        /// 外側パラメータに、指定の LOCATION_FILTER を内側に持つ FILL_PARAMETERS を追加する
        fn with_fill_location_filter(
            mut outer: MessageParameters,
            inner_filter: LocationFilter,
        ) -> MessageParameters {
            outer.merge_from(&fill_location_filter_parameters(inner_filter));
            outer
        }

        /// PAUSED だけを持つ Message Parameters を組み立てる
        fn paused_parameters(paused: u8) -> MessageParameters {
            one_parameter(MessageParameter {
                param_type: PARAM_PAUSED,
                value: MessageParameterValue::Uint8(paused),
            })
        }

        /// NEW_GROUP_REQUEST だけを持つ Message Parameters を組み立てる
        fn new_group_request_parameters(next_group_id: u64) -> MessageParameters {
            one_parameter(MessageParameter {
                param_type: PARAM_NEW_GROUP_REQUEST,
                value: MessageParameterValue::VarInt(next_group_id),
            })
        }

        /// SUBGROUP_FILTER だけを持つ Message Parameters を組み立てる
        ///
        /// 値は SetID (8 bits) 0 だけで Range を持たない (SetID は
        /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters) と
        /// §9.19.10 (SUBGROUP FILTER Parameter)、Range の符号化は §8.6 (Range Filter Structure))。
        /// peer harness の
        /// SETUP は MAX_FILTER_RANGES を広告しない (既定 0) ため、Range を 1 つでも持つ
        /// インスタンスは Session が INVALID_FILTER で拒否し、アプリへ届かない。Range 0 の
        /// インスタンスは受信側で受理され、アプリの `has_range_filters` 判定だけを検証できる。
        fn subgroup_filter_parameters() -> MessageParameters {
            one_parameter(MessageParameter {
                param_type: PARAM_SUBGROUP_FILTER,
                value: MessageParameterValue::LengthPrefixed(vec![0x00]),
            })
        }

        /// テスト用のカタログ組み立て入力を作る
        ///
        /// `ServeState` は `serve_peer_request` にカタログの公開状態を渡すだけであり、
        /// `CatalogContext` の中身は使わない。`test_catalog_json` と同じ track を持つ
        /// 最小の context を作る。
        fn test_catalog_context() -> CatalogContext {
            CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(crate::cli::DEFAULT_TARGET_LATENCY_MS),
                },
                video: Some(CatalogVideoTrack {
                    packaging: MsfPackaging::Loc,
                    init_segment: None,
                    codec: "av01.0.08M.08".to_string(),
                    width: 64,
                    height: 64,
                    fps: Some(30),
                    bitrate: 200,
                    max_group_duration_ms: Some(u64::from(DEFAULT_GOP_DURATION_MS)),
                    stream_mapping: StreamMapping::Group,
                    video_config_in_objects: true,
                    content_protection_ref_ids: None,
                }),
                audio: None,
                content_protections: Vec::new(),
            }
        }

        /// テスト用のカタログ JSON を組み立てる
        ///
        /// catalog の FETCH 応答は中身を解釈せずバイト列のまま返すため、実装が組み立てる
        /// MSF カタログと同じ経路 (`build_catalog_json`) で作る。
        fn test_catalog_json() -> Vec<u8> {
            build_catalog_json(
                Some(&VideoTrackParams {
                    track_name: "video",
                    namespace: "moq-example",
                    packaging: MsfPackaging::Loc,
                    init_segment: None,
                    codec: "av01.0.08M.08",
                    width: 64,
                    height: 64,
                    fps: Some(30),
                    bitrate: 200,
                    max_group_duration_ms: Some(u64::from(DEFAULT_GOP_DURATION_MS)),
                    stream_mapping: StreamMapping::Group,
                    video_config_in_objects: true,
                    content_protection_ref_ids: None,
                }),
                None,
                CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(crate::cli::DEFAULT_TARGET_LATENCY_MS),
                },
                &[],
                &[],
            )
            .expect("テスト用のカタログを組み立てられること")
        }

        /// `serve_peer_request` を呼ぶための publisher 側の状態
        ///
        /// main ループが持つ値 (カタログの JSON と Location、GOP 追跡、保持、次に使う
        /// Track Alias) と同じものをテストから組み立てる。
        struct ServeState {
            /// 現在 publish しているカタログの JSON
            catalog_json: Vec<u8>,
            /// カタログ Object の Location
            catalog_location: Location,
            /// 映像 Group の追跡
            gop_tracker: GopTracker,
            /// 直前に開始した映像 Group の ID
            started_video_group_id: Option<u64>,
            /// publish 済みメディアの保持
            media_cache: MediaCache,
            /// 受信 SUBSCRIBE に割り当てる次の Track Alias
            next_peer_alias: u64,
        }

        impl ServeState {
            /// 設定から空の状態を作る
            fn new(config: &Config) -> Self {
                Self {
                    catalog_json: test_catalog_json(),
                    catalog_location: Location {
                        group_id: 5,
                        object_id: 0,
                    },
                    gop_tracker: GopTracker::new(config.gop_duration_ms),
                    started_video_group_id: None,
                    media_cache: MediaCache::new(config.cache_duration_ms),
                    next_peer_alias: AUDIO_TRACK_ALIAS + 1,
                }
            }

            /// `serve_peer_request` を状態を引き継いで呼ぶ
            async fn serve(
                &mut self,
                client: &mut MoqtClient,
                config: &Config,
                request: IncomingRequest,
            ) -> Result<Option<AcceptedPeerSubscribe>> {
                let catalog = self.catalog_state();
                serve_peer_request(
                    client,
                    request,
                    config,
                    &catalog,
                    &mut self.gop_tracker,
                    self.started_video_group_id,
                    &mut self.media_cache,
                    &mut self.next_peer_alias,
                )
                .await
            }

            /// `serve` が `serve_peer_request` へ渡すのと同じカタログ状態を組み立てる
            fn catalog_state(&self) -> CatalogState {
                CatalogState {
                    context: test_catalog_context(),
                    publication: CatalogPublication::initial(
                        5,
                        self.catalog_json.clone(),
                        self.catalog_location,
                    ),
                }
            }
        }

        /// SUBSCRIBE を送り、`serve_peer_request` の結果と応答を返す
        async fn serve_subscribe(
            peer: &mut TestPeer,
            client: &mut MoqtClient,
            state: &mut ServeState,
            config: &Config,
            track_namespace: &TrackNamespace,
            track_name: &[u8],
            parameters: MessageParameters,
        ) -> (Option<AcceptedPeerSubscribe>, ControlMessage) {
            let request_id = peer
                .next_request_id()
                .expect("peer 側の Request ID を採番できること");
            let request = start_peer_request(
                peer,
                client,
                ControlMessage::Subscribe(Subscribe {
                    request_id,
                    track_namespace: track_namespace.clone(),
                    track_name: track_name.to_vec(),
                    parameters,
                }),
            )
            .await;
            assert_eq!(
                request.request_id, request_id,
                "アプリへ届いた Request ID が一致すること"
            );
            let accepted = state
                .serve(client, config, request)
                .await
                .expect("SUBSCRIBE に応答できること");
            let response = wait_for(peer.recv_response(request_id))
                .await
                .expect("SUBSCRIBE の応答を読めること");
            (accepted, response)
        }

        /// FETCH を送り、application 側の request id、`serve_peer_request` の結果、応答を返す
        async fn serve_fetch(
            peer: &mut TestPeer,
            client: &mut MoqtClient,
            state: &mut ServeState,
            config: &Config,
            track_namespace: &TrackNamespace,
            track_name: &[u8],
            parameters: MessageParameters,
        ) -> (u64, Option<AcceptedPeerSubscribe>, ControlMessage) {
            let request_id = peer
                .next_request_id()
                .expect("peer 側の Request ID を採番できること");
            let request = start_peer_request(
                peer,
                client,
                ControlMessage::Fetch(Fetch {
                    request_id,
                    track_namespace: track_namespace.clone(),
                    track_name: track_name.to_vec(),
                    parameters,
                }),
            )
            .await;
            let accepted = state
                .serve(client, config, request)
                .await
                .expect("FETCH に応答できること");
            let response = wait_for(peer.recv_response(request_id))
                .await
                .expect("FETCH の応答を読めること");
            (request_id, accepted, response)
        }

        /// SUBSCRIBE_OK として応答を読めたことを確認して中身を返す
        fn expect_subscribe_ok(response: ControlMessage) -> SubscribeOk {
            match response {
                ControlMessage::SubscribeOk(ok) => ok,
                other => panic!("SUBSCRIBE_OK が届くこと: {other:?}"),
            }
        }

        /// FETCH_OK として応答を読めたことを確認して中身を返す
        fn expect_request_ok(response: ControlMessage) -> RequestOk {
            match response {
                ControlMessage::RequestOk(ok) => ok,
                other => panic!("FETCH_OK が届くこと: {other:?}"),
            }
        }

        /// REQUEST_ERROR として応答を読めたことを確認して中身を返す
        fn expect_request_error(response: ControlMessage) -> RequestError {
            match response {
                ControlMessage::RequestError(error) => error,
                other => panic!("REQUEST_ERROR が届くこと: {other:?}"),
            }
        }

        /// 映像の Subgroup stream を開く
        async fn open_video_writer(
            client: &MoqtClient,
            accepted: &AcceptedPeerSubscribe,
            group_id: u64,
        ) -> SubgroupWriter {
            let handle = client.handle();
            let data_plane = client.data_plane();
            SubgroupWriter::new(
                &handle,
                &data_plane,
                accepted.request_id,
                accepted.alias,
                group_id,
                SubgroupIdMode::Zero,
                0,
                DEFAULT_PUBLISHER_PRIORITY,
                true,
                client.subscription_filter_start(accepted.request_id),
            )
            .await
            .expect("Subgroup stream を開けること")
        }

        /// peer が受け取った uni stream を 1 本読み、Subgroup の track alias / group id と
        /// Object の一覧を返す
        async fn recv_subgroup(peer: &mut TestPeer) -> (u64, u64, Vec<DecodedSubgroupObject>) {
            let bytes = wait_for(peer.recv_uni_data_stream())
                .await
                .expect("uni stream を終端まで読めること");
            let mut decoder = SubgroupStreamDecoder::new();
            decoder.push(&bytes);
            let header = decoder
                .try_decode_header()
                .expect("SUBGROUP_HEADER を decode できること")
                .expect("SUBGROUP_HEADER があること");
            let mut objects = Vec::new();
            while let Some(object) = decoder
                .try_decode_object()
                .expect("SUBGROUP_OBJECT を decode できること")
            {
                if object.payload_length > 0 {
                    let payload = decoder
                        .try_read_payload()
                        .expect("Object の payload を読めること");
                    assert_eq!(
                        payload.len() as u64,
                        object.payload_length,
                        "payload の長さが宣言と一致すること"
                    );
                }
                objects.push(object);
            }
            decoder
                .finish()
                .expect("FIN までに全 Object を読み切ること");
            (header.track_alias, header.group_id, objects)
        }

        /// peer が受け取った uni stream を 1 本読み、Subgroup の識別子と Object の payload を返す
        ///
        /// LOCMAF の検証のように payload のバイト列そのものを見るテストで使う。
        async fn recv_subgroup_with_payloads(
            peer: &mut TestPeer,
        ) -> (u64, u64, Option<u64>, Vec<(DecodedSubgroupObject, Vec<u8>)>) {
            let bytes = wait_for(peer.recv_uni_data_stream())
                .await
                .expect("uni stream を終端まで読めること");
            let mut decoder = SubgroupStreamDecoder::new();
            decoder.push(&bytes);
            let header = decoder
                .try_decode_header()
                .expect("SUBGROUP_HEADER を decode できること")
                .expect("SUBGROUP_HEADER があること");
            let subgroup_id = match header.subgroup_id {
                SubgroupIdMode::Zero => Some(0),
                SubgroupIdMode::Explicit(id) => Some(id),
                SubgroupIdMode::FirstObjectId => None,
            };
            let mut objects = Vec::new();
            while let Some(object) = decoder
                .try_decode_object()
                .expect("SUBGROUP_OBJECT を decode できること")
            {
                let payload = if object.payload_length > 0 {
                    decoder
                        .try_read_payload()
                        .expect("Object の payload を読めること")
                        .to_vec()
                } else {
                    Vec::new()
                };
                objects.push((object, payload));
            }
            decoder
                .finish()
                .expect("FIN までに全 Object を読み切ること");
            (header.track_alias, header.group_id, subgroup_id, objects)
        }

        /// 次の Subgroup stream を読み、ヘッダの識別子と Object の一覧を返す
        ///
        /// `subgroup_id` はデコードした Subgroup ID である (`FirstObjectId` は最初の
        /// Object ID で解決される)。object モードで Subgroup ごとに 1 Object が載り、
        /// Subgroup ID が衝突しないことを確かめるために使う。
        async fn recv_subgroup_with_subgroup_id(
            peer: &mut TestPeer,
        ) -> (u64, u64, Option<u64>, Vec<DecodedSubgroupObject>) {
            let bytes = wait_for(peer.recv_uni_data_stream())
                .await
                .expect("uni stream を終端まで読めること");
            let mut decoder = SubgroupStreamDecoder::new();
            decoder.push(&bytes);
            let header = decoder
                .try_decode_header()
                .expect("SUBGROUP_HEADER を decode できること")
                .expect("SUBGROUP_HEADER があること");
            let mut objects = Vec::new();
            while let Some(object) = decoder
                .try_decode_object()
                .expect("SUBGROUP_OBJECT を decode できること")
            {
                if object.payload_length > 0 {
                    let payload = decoder
                        .try_read_payload()
                        .expect("Object の payload を読めること");
                    assert_eq!(
                        payload.len() as u64,
                        object.payload_length,
                        "payload の長さが宣言と一致すること"
                    );
                }
                objects.push(object);
            }
            decoder
                .finish()
                .expect("FIN までに全 Object を読み切ること");
            let subgroup_id = match header.subgroup_id {
                SubgroupIdMode::Zero => Some(0),
                SubgroupIdMode::Explicit(id) => Some(id),
                SubgroupIdMode::FirstObjectId => objects.first().map(|object| object.object_id),
            };
            (header.track_alias, header.group_id, subgroup_id, objects)
        }

        /// 映像の Subgroup が届くまで uni stream を読み、その Object 一覧を返す
        async fn recv_video_subgroup(peer: &mut TestPeer) -> (u64, Vec<DecodedSubgroupObject>) {
            loop {
                let (track_alias, group_id, objects) = recv_subgroup(peer).await;
                if track_alias == VIDEO_TRACK_ALIAS {
                    return (group_id, objects);
                }
            }
        }

        /// 音声の Subgroup が届くまで uni stream を読み、その Object 一覧を返す
        ///
        /// catalog の Subgroup は読み捨てる。
        async fn recv_audio_subgroup(peer: &mut TestPeer) -> Vec<DecodedSubgroupObject> {
            loop {
                let (track_alias, _, objects) = recv_subgroup(peer).await;
                if track_alias == AUDIO_TRACK_ALIAS {
                    return objects;
                }
            }
        }

        /// FETCH 応答 stream を読み、FETCH_HEADER と entry の一覧を返す
        fn decode_fetch_stream(
            bytes: &[u8],
            expected_request_id: u64,
        ) -> Vec<(DecodedFetchEntry, Vec<u8>)> {
            let mut decoder = FetchStreamDecoder::new();
            decoder.push(bytes);
            let header = decoder
                .try_decode_header()
                .expect("FETCH_HEADER を decode できること")
                .expect("FETCH_HEADER があること");
            assert_eq!(
                header.request_id, expected_request_id,
                "FETCH_HEADER の Request ID が一致すること"
            );
            let mut entries = Vec::new();
            while let Some(entry) = decoder
                .try_decode_entry()
                .expect("FETCH entry を decode できること")
            {
                let payload = match &entry {
                    DecodedFetchEntry::Object(object) if object.payload_length > 0 => decoder
                        .try_read_payload()
                        .expect("Object の payload を読めること"),
                    _ => Vec::new(),
                };
                entries.push((entry, payload));
            }
            decoder.finish().expect("応答が FIN で終端すること");
            entries
        }

        /// FETCH 応答 stream を decode する
        ///
        /// 受信した uni stream が指定の Request ID の FETCH 応答でない場合は `None` を返す。
        /// 配信中の映像 stream が混ざる位置から読む用途に使う。
        fn match_fetch_stream(
            bytes: &[u8],
            expected_request_id: u64,
        ) -> Option<Vec<(DecodedFetchEntry, Vec<u8>)>> {
            let mut decoder = FetchStreamDecoder::new();
            decoder.push(bytes);
            let header = decoder.try_decode_header().ok()??;
            if header.request_id != expected_request_id {
                return None;
            }
            let mut entries = Vec::new();
            while let Some(entry) = decoder.try_decode_entry().ok()? {
                let payload = match &entry {
                    DecodedFetchEntry::Object(object) if object.payload_length > 0 => {
                        decoder.try_read_payload()?
                    }
                    _ => Vec::new(),
                };
                entries.push((entry, payload));
            }
            decoder.finish().ok()?;
            Some(entries)
        }

        /// テストで PUBLISH を発行し、peer に受理させて Request ID を返す
        async fn publish_track_for_test(
            peer: &mut TestPeer,
            client: &mut MoqtClient,
            config: &Config,
            track_name: &[u8],
            track_alias: u64,
        ) -> u64 {
            let (result, (request_id, publish)) = tokio::join!(
                client.publish_track(
                    config.namespace.clone(),
                    track_name.to_vec(),
                    track_alias,
                    TrackProperties::new(),
                ),
                accept_publish(peer),
            );
            let publish_request_id = result.expect("テスト用の PUBLISH を発行できること");
            assert_eq!(
                publish_request_id, request_id,
                "PUBLISH の Request ID が一致すること"
            );
            assert_eq!(
                publish.track_name, track_name,
                "PUBLISH の track 名が一致すること"
            );
            publish_request_id
        }

        /// PUBLISH 済み track に実 transport 上で Subgroup Object を書き、peer の stream を読み捨てる
        ///
        /// Session の `publisher_track_largest` を観測させるための経路であり、
        /// 検証対象の fill fetch stream と混ざらないよう peer 側で読み切る。
        async fn write_published_subgroup_for_test(
            peer: &mut TestPeer,
            client: &MoqtClient,
            publish_request_id: u64,
            track_alias: u64,
            group_id: u64,
            has_properties: bool,
            objects: &[(&[u8], &LocProperties)],
        ) {
            let handle = client.handle();
            let data_plane = client.data_plane();
            let mut writer = SubgroupWriter::new(
                &handle,
                &data_plane,
                publish_request_id,
                track_alias,
                group_id,
                SubgroupIdMode::Zero,
                0,
                DEFAULT_PUBLISHER_PRIORITY,
                has_properties,
                None,
            )
            .await
            .expect("テスト用の Subgroup stream を開けること");
            for (payload, properties) in objects {
                let outcome = wait_for(writer.write_object(payload, properties))
                    .await
                    .expect("テスト用の Subgroup Object を書けること");
                assert_eq!(
                    outcome,
                    ObjectFilterOutcome::Pass,
                    "フィルタの無い PUBLISH では全 Object を送ること"
                );
            }
            wait_for(writer.finish(None))
                .await
                .expect("テスト用の Subgroup stream を終端できること");
            let (_, stream_end) = wait_for(peer.recv_uni_data_stream_end())
                .await
                .expect("テストで publish した Subgroup stream を peer が読めること");
            assert_eq!(
                stream_end,
                RequestStreamEnd::Fin,
                "テストで publish した Subgroup stream が FIN で閉じること"
            );
        }

        /// 次の `OpenFillFetchStream` イベントの Request ID と fill range を返す
        async fn next_open_fill_fetch_stream(
            client: &mut MoqtClient,
        ) -> (u64, u64, Location, Location) {
            loop {
                match wait_for(client.next_event())
                    .await
                    .expect("Session のイベントを取得できること")
                {
                    Some(ClientEvent::Session(SessionEvent::OpenFillFetchStream {
                        request_id,
                        subscription_request_id,
                        start,
                        end,
                    })) => return (request_id, subscription_request_id, start, end),
                    Some(_) => continue,
                    None => panic!("OpenFillFetchStream が届く前に session が終了しました"),
                }
            }
        }

        /// FILL_PARAMETERS 付き SUBSCRIBE を受理させ、fill fetch stream の応答を読む
        ///
        /// 戻り値は (fill の Request ID, fill range の開始・終端, 応答 stream のバイト列,
        /// 応答 stream の終端種別) である。
        async fn subscribe_fill_and_receive(
            peer: &mut TestPeer,
            client: &mut MoqtClient,
            state: &mut ServeState,
            config: &Config,
            track_name: &[u8],
            parameters: MessageParameters,
        ) -> (u64, Location, Location, Vec<u8>, RequestStreamEnd) {
            let (accepted, response) = serve_subscribe(
                peer,
                client,
                state,
                config,
                &config.namespace,
                track_name,
                parameters,
            )
            .await;
            let accepted = accepted.expect("FILL_PARAMETERS 付き SUBSCRIBE は受理されること");
            expect_subscribe_ok(response);

            let (request_id, subscription_request_id, start, end) =
                next_open_fill_fetch_stream(client).await;
            assert_eq!(
                subscription_request_id, accepted.request_id,
                "fill 対象の subscription Request ID が一致すること"
            );
            assert_eq!(
                request_id, accepted.request_id,
                "SUBSCRIBE 起源の fill は購読の Request ID を FETCH_HEADER に載せること"
            );
            let catalog = state.catalog_state();
            wait_for(serve_fill_fetch_stream(
                client,
                config,
                &catalog,
                &mut state.media_cache,
                request_id,
                subscription_request_id,
                start,
                end,
            ))
            .await
            .expect("fill fetch stream に応答できること");
            let (bytes, stream_end) = wait_for(peer.recv_uni_data_stream_end())
                .await
                .expect("fill fetch stream を peer が読めること");
            (request_id, start, end, bytes, stream_end)
        }

        /// Object の LOC Properties を decode する
        fn decode_loc_properties(object: &DecodedSubgroupObject) -> LocProperties {
            let bytes = object
                .properties_bytes
                .as_deref()
                .expect("Object に Properties が付与されること");
            let (properties, consumed) =
                LocProperties::decode(bytes).expect("LOC Properties を decode できること");
            assert_eq!(
                consumed,
                bytes.len(),
                "Properties 全体を読み切って decode すること"
            );
            properties
        }

        /// Object の TIMESTAMP を返す
        fn object_timestamp(object: &DecodedSubgroupObject) -> u64 {
            decode_loc_properties(object)
                .timestamp()
                .expect("TIMESTAMP が付与されること")
        }

        /// 現在時刻を Unix epoch からのマイクロ秒で返す
        fn epoch_us_now() -> u64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("Unix epoch より後であること")
                .as_micros() as u64
        }

        /// 到達できない移行先に使う未使用の UDP ポートをテスト終了まで占有する guard
        ///
        /// bind した socket を保持し続けることで、選んだポートが他のテストに再利用されるのを
        /// 防ぐ (bind してから connect するまでの間に奪われる TOCTOU を避ける)。socket からは
        /// 受信を読まないため、このポートへの QUIC 接続は確立しない。
        struct ReservedUdpPort {
            /// ポートを占有する socket
            socket: std::net::UdpSocket,
        }

        impl ReservedUdpPort {
            /// 127.0.0.1 の空きポートを 1 つ占有する
            fn new() -> Self {
                Self {
                    socket: std::net::UdpSocket::bind("127.0.0.1:0")
                        .expect("空いている UDP ポートを bind できること"),
                }
            }

            /// 占有しているポート番号
            fn port(&self) -> u16 {
                self.socket
                    .local_addr()
                    .expect("ローカルアドレスを取得できること")
                    .port()
            }
        }

        /// 起動した publisher パイプラインの生存管理
        struct RunningPublisher {
            /// graceful shutdown を起動する
            shutdown: tokio_utils::ShutdownController,
            /// パイプラインのタスク
            task: tokio::task::JoinHandle<Result<()>>,
        }

        impl RunningPublisher {
            /// `run` をバックグラウンドで起動する
            fn start(config: Config) -> Self {
                let shutdown = tokio_utils::ShutdownController::new();
                let monitor = shutdown.subscribe();
                let task = tokio::task::spawn_local(run(
                    config,
                    tokio_metrics::TaskMonitor::new(),
                    monitor,
                ));
                Self { shutdown, task }
            }

            /// shutdown を送り、パイプラインの終了結果を返す
            ///
            /// `ShutdownController::shutdown` は monitor が drop されるまで待つため、
            /// `run` が終了しなければ上限時間に達してテストが失敗する。
            async fn stop(self) -> Result<()> {
                wait_for(self.shutdown.shutdown()).await;
                wait_for(self.task)
                    .await
                    .expect("run のタスクが panic しないこと")
            }
        }

        /// テスト用の一時 MP4 ファイル (drop で削除する)
        struct TempMp4 {
            /// ファイルのパス
            path: PathBuf,
        }

        impl TempMp4 {
            /// テストごとに一意なパスを確保する (既存の残骸は削除する)
            fn new(name: &str) -> Self {
                let path = std::env::temp_dir().join(format!(
                    "moq-pub-pipeline-{}-{name}.mp4",
                    std::process::id()
                ));
                std::fs::remove_file(&path).ok();
                Self { path }
            }

            /// ファイルのパス
            fn path(&self) -> &Path {
                &self.path
            }
        }

        impl Drop for TempMp4 {
            fn drop(&mut self) {
                std::fs::remove_file(&self.path).ok();
            }
        }

        /// テスト用の MP4 fixture を書き出す
        ///
        /// 映像トラック 1 本だけを持つファイルを作る。`samples` は
        /// (キーフレームかどうか, 尺, データ) であり、尺は入力トラックの timescale 単位である。
        fn write_mp4_fixture(path: &Path, timescale: u32, samples: &[(bool, u32, &[u8])]) {
            let entry = SampleEntry::Av01(
                build_av01_box_from_config_obus(
                    AV1_CONFIG_OBUS,
                    &Av1SampleEntryConfig {
                        initial_presentation_delay_minus_one: None,
                    },
                )
                .expect("AV1 サンプルエントリーを構築できること"),
            );
            let mut muxer = Mp4FileMuxer::new().expect("MP4 muxer を作成できること");
            let initial_bytes = muxer.initial_boxes_bytes().to_vec();
            let mut file = File::create(path).expect("MP4 ファイルを作成できること");
            file.write_all(&initial_bytes)
                .expect("初期ボックスを書き込めること");
            let mut position = initial_bytes.len() as u64;
            for (index, (keyframe, duration, data)) in samples.iter().enumerate() {
                file.write_all(data)
                    .expect("サンプルデータを書き込めること");
                muxer
                    .append_sample(&Sample {
                        track_kind: TrackKind::Video,
                        sample_entry: (index == 0).then(|| entry.clone()),
                        keyframe: *keyframe,
                        timescale: NonZeroU32::new(timescale)
                            .expect("timescale は非ゼロであること"),
                        duration: *duration,
                        composition_time_offset: None,
                        data_offset: position,
                        data_size: data.len(),
                        encryption_info: None,
                    })
                    .expect("サンプルを追加できること");
                position += data.len() as u64;
            }
            let finalized = muxer.finalize().expect("MP4 をファイナライズできること");
            for (offset, bytes) in finalized.offset_and_bytes_pairs() {
                file.seek(SeekFrom::Start(offset))
                    .expect("ファイナライズ後の位置へ移動できること");
                file.write_all(bytes)
                    .expect("ファイナライズ後のボックスを書き込めること");
            }
            file.flush().expect("MP4 ファイルを書き込めること");
        }

        /// テスト用の fMP4 (CMAF) fixture を書き出し、そのバイト列を返す
        ///
        /// CMAF segment を 2 つ持ち、各 segment は 2 つの chunk (1 chunk = 1 sample) からなる。
        /// segment の先頭 chunk の先頭 sample だけをキーフレームにする。
        fn write_cmaf_fixture(path: &Path) -> Vec<u8> {
            /// 各 chunk の sample データ (キーフレーム, 差分, キーフレーム, 差分)
            const SAMPLE_DATA: &[&[u8]] = &[b"key0", b"delta0", b"key1", b"delta1"];
            write_cmaf_fixture_with(path, SAMPLE_DATA, 2)
        }

        /// テスト用の fMP4 (CMAF) fixture を、sample データと 1 segment あたりの chunk 数を
        /// 指定して書き出す
        fn write_cmaf_fixture_with(
            path: &Path,
            sample_data: &[&[u8]],
            chunks_per_segment: usize,
        ) -> Vec<u8> {
            /// 入力のタイムスケール (90 kHz)
            const TIMESCALE: u32 = 90_000;
            /// 1 sample の尺 (30 fps)
            const SAMPLE_DURATION: u32 = 3_000;

            let entry = SampleEntry::Av01(
                build_av01_box_from_config_obus(
                    AV1_CONFIG_OBUS,
                    &Av1SampleEntryConfig {
                        initial_presentation_delay_minus_one: None,
                    },
                )
                .expect("AV1 サンプルエントリーを構築できること"),
            );
            let styp = StypBox {
                major_brand: Brand::new(*b"cmfs"),
                minor_version: 0,
                compatible_brands: vec![Brand::new(*b"cmfs")],
            }
            .encode_to_vec()
            .expect("styp をエンコードできること");
            let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
            let mut media = Vec::new();
            let mut first_sample = true;
            for chunk_data in sample_data.chunks(chunks_per_segment) {
                media.extend_from_slice(&styp);
                for (chunk, data) in chunk_data.iter().enumerate() {
                    let sample = Sample {
                        track_kind: TrackKind::Video,
                        sample_entry: first_sample.then(|| entry.clone()),
                        keyframe: chunk == 0,
                        timescale: NonZeroU32::new(TIMESCALE)
                            .expect("timescale は非ゼロであること"),
                        duration: SAMPLE_DURATION,
                        composition_time_offset: None,
                        data_offset: 0,
                        data_size: data.len(),
                        encryption_info: None,
                    };
                    let metadata = muxer
                        .create_media_segment_metadata(&[sample])
                        .expect("メディアセグメントを組み立てられること");
                    media.extend_from_slice(&metadata);
                    media.extend_from_slice(data);
                    first_sample = false;
                }
            }
            let init = muxer
                .init_segment_bytes()
                .expect("初期化セグメントを組み立てられること");
            let mut file_bytes = init;
            file_bytes.extend_from_slice(&media);
            std::fs::write(path, &file_bytes).expect("CMAF ファイルを書き込めること");
            file_bytes
        }

        /// テスト用の保護された fMP4 (CMAF) fixture を書き出す
        ///
        /// `tenc` と `schm` は sample entry の `sinf` から init segment に書かれ、
        /// moov の `pssh` は `SegmentMuxerOptions::pssh_boxes` から書かれる
        /// (ISO/IEC 23001-7:2023 6 / 8.1)。sample は per-sample IV (8 バイト) を持つ
        /// cenc の chunk 1 つである。
        fn write_protected_cmaf_fixture(path: &Path) -> Vec<u8> {
            write_protected_cmaf_fixture_with_system(path, WIDEVINE_SYSTEM_ID)
        }

        /// テストで使う Widevine の system ID
        ///
        /// draft-ietf-moq-cmsf-01 (Content Protection) §4.1.1.4.1 Table 4 の値である。
        const WIDEVINE_SYSTEM_ID: [u8; 16] = [
            0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d,
            0x21, 0xed,
        ];

        /// テストで使う FairPlay の system ID
        ///
        /// draft-ietf-moq-cmsf-01 (Content Protection) §4.1.1.4.1 Table 4 の値である。
        const FAIRPLAY_SYSTEM_ID: [u8; 16] = [
            0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96,
            0x8c, 0xa2,
        ];

        /// テスト用の保護された fMP4 (CMAF) fixture を、pssh の system ID を指定して
        /// 書き出す
        fn write_protected_cmaf_fixture_with_system(
            path: &Path,
            pssh_system_id: [u8; 16],
        ) -> Vec<u8> {
            write_protected_cmaf_fixture_with_pssh_boxes(
                path,
                vec![PsshBox {
                    version: 0,
                    system_id: pssh_system_id,
                    kids: Vec::new(),
                    // テストは再エンコード結果だけを見るため、data は system に依存しない
                    data: b"drm-init-data".to_vec(),
                }],
            )
        }

        /// テスト用の保護された fMP4 (CMAF) fixture を、pssh を持たずに書き出す
        ///
        /// FairPlay は pssh を Optional とするため、certURL だけで Content Protection を
        /// 宣言できることの入力になる (draft-ietf-moq-cmsf-01 §4.1.1.4.5)。
        fn write_protected_cmaf_fixture_without_pssh(path: &Path) -> Vec<u8> {
            write_protected_cmaf_fixture_with_pssh_boxes(path, Vec::new())
        }

        /// テスト用の保護された fMP4 (CMAF) fixture を、pssh の並びを指定して書き出す
        fn write_protected_cmaf_fixture_with_pssh_boxes(
            path: &Path,
            pssh_boxes: Vec<PsshBox>,
        ) -> Vec<u8> {
            /// 入力のタイムスケール (90 kHz)
            const TIMESCALE: u32 = 90_000;
            /// 1 sample の尺 (30 fps)
            const SAMPLE_DURATION: u32 = 3_000;
            /// テストで使う KID
            const KID: [u8; 16] = [0x11; 16];

            let av01_box = build_av01_box_from_config_obus(
                AV1_CONFIG_OBUS,
                &Av1SampleEntryConfig {
                    initial_presentation_delay_minus_one: None,
                },
            )
            .expect("AV1 サンプルエントリーを構築できること");
            // codec 文字列の検出は frma が指す codec の設定 box を Encv の未知の box から
            // 探すため (ISO/IEC 14496-12 8.12.1)、av1C をそのまま入れる
            let av1c_bytes = av01_box
                .av1c_box
                .encode_to_vec()
                .expect("av1C box をエンコードできること");
            let (av1c_box, _) = UnknownBox::decode(&av1c_bytes).expect("av1C box を読めること");
            let entry = SampleEntry::Encv(EncvBox {
                visual: VisualSampleEntryFields {
                    data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
                    width: 64,
                    height: 64,
                    horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
                    vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
                    frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
                    compressorname: [0; 32],
                    depth: VisualSampleEntryFields::DEFAULT_DEPTH,
                },
                sinf_box: SinfBox {
                    frma_box: FrmaBox {
                        data_format: *b"av01",
                    },
                    schm_box: Some(SchmBox {
                        scheme_type: *b"cenc",
                        scheme_version: 0x0001_0000,
                        scheme_uri: None,
                    }),
                    schi_box: Some(SchiBox {
                        tenc_box: Some(TencBox {
                            default_is_protected: 1,
                            default_per_sample_iv_size: 8,
                            default_kid: KID,
                            default_constant_iv: None,
                            default_crypt_byte_block: None,
                            default_skip_byte_block: None,
                        }),
                        unknown_boxes: Vec::new(),
                    }),
                    unknown_boxes: Vec::new(),
                },
                unknown_boxes: vec![av1c_box],
            });
            let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
                pssh_boxes,
                ..Default::default()
            })
            .expect("pssh 付きの fMP4 muxer を作成できること");
            let data = b"protected";
            let sample = Sample {
                track_kind: TrackKind::Video,
                sample_entry: Some(entry),
                keyframe: true,
                timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
                duration: SAMPLE_DURATION,
                composition_time_offset: None,
                data_offset: 0,
                data_size: data.len(),
                encryption_info: Some(SampleEncryptionInfo {
                    iv: vec![0; 8],
                    subsamples: Vec::new(),
                    kid: None,
                    constant_iv: None,
                }),
            };
            let metadata = muxer
                .create_media_segment_metadata(&[sample])
                .expect("保護されたメディアセグメントを組み立てられること");
            let mut file_bytes = muxer
                .init_segment_bytes()
                .expect("保護された初期化セグメントを組み立てられること");
            file_bytes.extend_from_slice(&metadata);
            file_bytes.extend_from_slice(data);
            std::fs::write(path, &file_bytes).expect("保護された CMAF ファイルを書き込めること");
            file_bytes
        }

        /// テスト用の保護された音声 fMP4 (CMAF) fixture を書き出す
        ///
        /// 実 Opus の sample entry を `Enca` で保護し、`sinf` / `schm` / `schi` / `tenc` と
        /// Widevine の pssh を持つ init segment を `Fmp4SegmentMuxer` で組み立てる。sample は
        /// per-sample IV (8 バイト) を持つ cenc の 2 chunk である。
        fn write_protected_cmaf_audio_fixture(path: &Path) {
            /// 入力のタイムスケール (48 kHz)
            const TIMESCALE: u32 = 48_000;
            /// 1 sample の尺 (Opus の 20 ms)
            const SAMPLE_DURATION: u32 = 960;
            /// テストで使う KID
            const KID: [u8; 16] = [0x22; 16];
            /// テストで使う Widevine の system ID
            ///
            /// draft-ietf-moq-cmsf-01 (Content Protection) §4.1.1.4.1 Table 4 の値である。
            const WIDEVINE_SYSTEM_ID: [u8; 16] = [
                0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d,
                0x21, 0xed,
            ];

            let opus_box = build_opus_box(&OpusSampleEntryConfig {
                channel_count: ChannelCount::Mono,
                pre_skip: 312,
                input_sample_rate: TIMESCALE,
                output_gain: 0,
            });
            // 保護された sample entry の内側のコーデックの設定 box は `unknown_boxes` に置く
            let dops_bytes = opus_box
                .dops_box
                .encode_to_vec()
                .expect("dOps box をエンコードできること");
            let (dops_box, _) = UnknownBox::decode(&dops_bytes).expect("dOps box を読めること");
            let entry = SampleEntry::Enca(EncaBox {
                audio: opus_box.audio,
                sinf_box: SinfBox {
                    frma_box: FrmaBox {
                        data_format: *b"Opus",
                    },
                    schm_box: Some(SchmBox {
                        scheme_type: *b"cenc",
                        scheme_version: 0x0001_0000,
                        scheme_uri: None,
                    }),
                    schi_box: Some(SchiBox {
                        tenc_box: Some(TencBox {
                            default_is_protected: 1,
                            default_per_sample_iv_size: 8,
                            default_kid: KID,
                            default_constant_iv: None,
                            default_crypt_byte_block: None,
                            default_skip_byte_block: None,
                        }),
                        unknown_boxes: Vec::new(),
                    }),
                    unknown_boxes: Vec::new(),
                },
                unknown_boxes: vec![dops_box],
            });
            let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
                pssh_boxes: vec![PsshBox {
                    version: 0,
                    system_id: WIDEVINE_SYSTEM_ID,
                    kids: Vec::new(),
                    data: b"widevine".to_vec(),
                }],
                ..Default::default()
            })
            .expect("pssh 付きの fMP4 muxer を作成できること");
            let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
            let mut media = Vec::new();
            for (index, (keyframe, data)) in
                [(true, b"opus0".as_slice()), (false, b"opus1".as_slice())]
                    .into_iter()
                    .enumerate()
            {
                let sample = Sample {
                    track_kind: TrackKind::Audio,
                    sample_entry: (index == 0).then(|| entry.clone()),
                    keyframe,
                    timescale,
                    duration: SAMPLE_DURATION,
                    composition_time_offset: None,
                    data_offset: 0,
                    data_size: data.len(),
                    encryption_info: Some(SampleEncryptionInfo {
                        iv: vec![index as u8 + 1; 8],
                        subsamples: Vec::new(),
                        kid: None,
                        constant_iv: None,
                    }),
                };
                let metadata = muxer
                    .create_media_segment_metadata(&[sample])
                    .expect("保護された音声のメディアセグメントを組み立てられること");
                media.extend_from_slice(&metadata);
                media.extend_from_slice(data);
            }
            let mut file_bytes = muxer
                .init_segment_bytes()
                .expect("保護された音声の初期化セグメントを組み立てられること");
            file_bytes.extend_from_slice(&media);
            std::fs::write(path, &file_bytes)
                .expect("保護された音声の CMAF ファイルを書き込めること");
        }

        /// 指定した番号の moof の直後に free box を挿入し、moof と mdat の間に box が
        /// ある入力を返す
        fn insert_between_box(file: &mut Vec<u8>, moof_index: usize) {
            /// moof の FourCC
            const MOOF: &[u8; 4] = b"moof";
            let position = file
                .windows(MOOF.len())
                .enumerate()
                .filter(|(_, window)| *window == MOOF)
                .nth(moof_index)
                .map(|(position, _)| position)
                .expect("fixture に moof があること");
            let start = position - 4;
            let size = u32::from_be_bytes(
                file[start..position]
                    .try_into()
                    .expect("moof のサイズフィールド"),
            ) as usize;
            let end = start + size;
            let payload = b"between";
            let box_size = u32::try_from(8 + payload.len()).expect("free box のサイズ");
            let mut free = Vec::new();
            free.extend_from_slice(&box_size.to_be_bytes());
            free.extend_from_slice(b"free");
            free.extend_from_slice(payload);
            file.splice(end..end, free);
        }

        /// video / audio / catalog の SUBSCRIBE が SUBSCRIBE_OK になり、
        /// 未知の track が REQUEST_ERROR (REQUEST_DOES_NOT_EXIST) になること
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn subscribe_serves_known_tracks_and_rejects_unknown_tracks() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);

                for (expected_alias, (track_name, expected_track)) in
                    (AUDIO_TRACK_ALIAS + 1..).zip([
                        (b"video".as_slice(), PublishedTrack::Video),
                        (AUDIO_TRACK_NAME.as_bytes(), PublishedTrack::Audio),
                        (MSF_CATALOG_TRACK_NAME, PublishedTrack::Catalog),
                    ])
                {
                    let (accepted, response) = serve_subscribe(
                        &mut peer,
                        &mut client,
                        &mut state,
                        &config,
                        &config.namespace,
                        track_name,
                        MessageParameters::new(),
                    )
                    .await;
                    let accepted = accepted.expect("配信中の track の SUBSCRIBE は受理されること");
                    assert_eq!(
                        accepted.track,
                        expected_track,
                        "track の種別が一致すること: track={}",
                        String::from_utf8_lossy(track_name)
                    );
                    assert_eq!(
                        accepted.alias, expected_alias,
                        "受信 SUBSCRIBE ごとに一意な Track Alias を採番すること"
                    );
                    assert_eq!(
                        expect_subscribe_ok(response).track_alias,
                        accepted.alias,
                        "SUBSCRIBE_OK の Track Alias が受理結果と一致すること"
                    );
                }

                // 配信していない track 名は REQUEST_ERROR (REQUEST_DOES_NOT_EXIST) で拒否する
                let (accepted, response) = serve_subscribe(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    b"unknown",
                    MessageParameters::new(),
                )
                .await;
                assert!(accepted.is_none(), "未知の track は受理しないこと");
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_DOES_NOT_EXIST,
                    "DOES_NOT_EXIST で拒否すること"
                );
            })
            .await;
        }

        /// 配信中の track と同じ track 名で別の Track Namespace を指す SUBSCRIBE / FETCH が
        /// REQUEST_ERROR (REQUEST_DOES_NOT_EXIST) になること
        ///
        /// draft-ietf-moq-transport-23 §2.4.1 (Track Naming): Track は Track Namespace と
        /// Track Name の組で識別する。track 名だけで判定すると、別 namespace の要求に
        /// 自分の namespace のコンテンツを返してしまう。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn requests_for_another_namespace_are_rejected() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);
                let other_namespace = namespace(&["other", "example"]);

                // FETCH を先に検証する。SUBSCRIBE を先に送ると、Session が受信 SUBSCRIBE を
                // publisher 役の購読として索引するため、同じ track への後続 FETCH が
                // 「publish 実績の無い track」として Session に INVALID_RANGE で拒否され、
                // アプリの照合経路へ届かない
                let (_, accepted, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &other_namespace,
                    b"video",
                    MessageParameters::new(),
                )
                .await;
                assert!(accepted.is_none(), "別 namespace の FETCH は受理しないこと");
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_DOES_NOT_EXIST,
                    "別 namespace の FETCH は DOES_NOT_EXIST で拒否すること"
                );

                let (accepted, response) = serve_subscribe(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &other_namespace,
                    b"video",
                    MessageParameters::new(),
                )
                .await;
                assert!(
                    accepted.is_none(),
                    "別 namespace の SUBSCRIBE は受理しないこと"
                );
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_DOES_NOT_EXIST,
                    "別 namespace の SUBSCRIBE は DOES_NOT_EXIST で拒否すること"
                );
            })
            .await;
        }

        /// NEW_GROUP_REQUEST がエンコーダ経路 (live capture) の映像で受理されること
        ///
        /// `serve_peer_request` は SUBSCRIBE の `NEW_GROUP_REQUEST`
        /// (draft-ietf-moq-transport-23 §9.19.19) を、キーフレームを強制できる経路の映像
        /// トラックで `GopTracker::request_new_group` へ配線する。受理されたかどうかは、
        /// 直前の Group が最小長に達した後の入力フレームでキーフレーム要求が出るかで観測する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn new_group_request_is_accepted_for_live_video() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);
                state.started_video_group_id = Some(1);
                let _ = state.gop_tracker.observe_keyframe(0);
                let (accepted, response) = serve_subscribe(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    new_group_request_parameters(0),
                )
                .await;
                assert_eq!(
                    accepted
                        .expect("エンコーダ経路の映像 SUBSCRIBE は受理されること")
                        .track,
                    PublishedTrack::Video,
                    "映像トラックとして受理されること"
                );
                assert_eq!(
                    expect_subscribe_ok(response)
                        .track_properties
                        .dynamic_groups(),
                    Some(1),
                    "エンコーダ経路の映像は DYNAMIC_GROUPS=1 を告知すること"
                );
                // 直前の Group が最小長 (300 ms) に達したフレームでキーフレームを要求する
                assert!(
                    state.gop_tracker.request_keyframe_if_due(300_000),
                    "NEW_GROUP_REQUEST がキーフレーム要求として受理されること"
                );
            })
            .await;
        }

        /// NEW_GROUP_REQUEST が MP4 パススルーの映像では受理されないこと
        ///
        /// MP4 / CMAF のパススルーはキーフレームを要求できないため、`NEW_GROUP_REQUEST` を
        /// `GopTracker` へ配線しない。このテストは `serve_peer_request` だけを呼ぶため、
        /// MP4 ファイルは開かない (パスは入力モードの判定にだけ使う)。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn new_group_request_is_not_accepted_for_mp4_passthrough() {
            run_with_timeout(async {
                let config = peer_config(&["--input-mp4", "input.mp4"]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);
                state.started_video_group_id = Some(1);
                let _ = state.gop_tracker.observe_keyframe(0);
                let (accepted, response) = serve_subscribe(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    new_group_request_parameters(0),
                )
                .await;
                assert_eq!(
                    accepted
                        .expect("MP4 パススルーの映像 SUBSCRIBE も受理されること")
                        .track,
                    PublishedTrack::Video
                );
                assert_eq!(
                    expect_subscribe_ok(response)
                        .track_properties
                        .dynamic_groups(),
                    None,
                    "MP4 パススルーは DYNAMIC_GROUPS を告知しないこと"
                );
                assert!(
                    !state.gop_tracker.request_keyframe_if_due(300_000),
                    "MP4 パススルーでは NEW_GROUP_REQUEST を受け付けないこと"
                );
            })
            .await;
        }

        /// フィルタ付き / PAUSED=1 の SUBSCRIBE が受理され、Object がフィルタされること
        ///
        /// draft-ietf-moq-transport-23 §3.3.3 (Combining Filters) は publisher に
        /// 「すべてのフィルタを通過した Object だけを送る」MUST を課す。受信 SUBSCRIBE は
        /// 明示的に拒否せず、`SubgroupWriter::write_object` の送信時評価で Object を
        /// スキップする設計である。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn filtered_and_paused_subscriptions_are_accepted_and_objects_are_filtered() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);

                // タイムスタンプ 1 つを持つ Object Properties
                let mut object_properties = LocProperties::new();
                object_properties.push(LocProperty {
                    prop_id: PROP_TIMESTAMP,
                    value: LocPropertyValue::VarInt(1),
                });

                // (1) Location Filter: Start = {100, 1}。Object 0 は送らず Object 1 は送る
                let (accepted, response) = serve_subscribe(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    location_filter_parameters(LocationFilter::AbsoluteStart {
                        start: Location {
                            group_id: 100,
                            object_id: 1,
                        },
                    }),
                )
                .await;
                let accepted = accepted.expect("フィルタ付き SUBSCRIBE は受理されること");
                expect_subscribe_ok(response);
                let mut writer = open_video_writer(&client, &accepted, 100).await;
                assert_eq!(
                    wait_for(writer.write_object(b"filtered-out", &object_properties))
                        .await
                        .expect("Object の送信判定ができること"),
                    ObjectFilterOutcome::Skip,
                    "Start Location より前の Object は送らないこと"
                );
                assert_eq!(
                    wait_for(writer.write_object(b"kept", &object_properties))
                        .await
                        .expect("Object の送信判定ができること"),
                    ObjectFilterOutcome::Pass,
                    "Start Location 以降の Object は送ること"
                );
                wait_for(writer.finish(client.subscription_filter_start(accepted.request_id)))
                    .await
                    .expect("Subgroup を終端できること");

                // peer が読む stream には Object 1 だけが載る (Object 0 はフィルタされた)
                let (track_alias, _, objects) = recv_subgroup(&mut peer).await;
                assert_eq!(
                    track_alias, accepted.alias,
                    "フィルタ付き購読の Track Alias で届くこと"
                );
                assert_eq!(objects.len(), 1, "フィルタを通過した Object だけが載ること");
                assert_eq!(
                    objects[0].object_id, 1,
                    "Start Location の Object ID が載ること"
                );

                // (2) PAUSED=1: 購読は受理されるが、どの Object も送らない
                let (accepted, response) = serve_subscribe(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    paused_parameters(1),
                )
                .await;
                let accepted = accepted.expect("PAUSED=1 の SUBSCRIBE は受理されること");
                expect_subscribe_ok(response);
                let mut writer = open_video_writer(&client, &accepted, 101).await;
                assert_eq!(
                    wait_for(writer.write_object(b"paused", &object_properties))
                        .await
                        .expect("Object の送信判定ができること"),
                    ObjectFilterOutcome::Skip,
                    "PAUSED=1 の購読には Object を送らないこと"
                );
                // 配送した Object が無いため、ストリームは RESET で閉じる (§11.3.2)。
                // writer の戻り値だけでなく、peer が受理した stream の終端種別を観測する
                wait_for(writer.finish(client.subscription_filter_start(accepted.request_id)))
                    .await
                    .expect("PAUSED 購読の Subgroup を終端できること");
                let mut paused_stream = wait_for(peer.accept_recv_stream())
                    .await
                    .expect("PAUSED 購読の uni stream を受理できること");
                match wait_for(paused_stream.receive_chunk())
                    .await
                    .expect("PAUSED 購読の uni stream を読めること")
                {
                    RecvChunk::End(RequestStreamEnd::Reset { .. }) => {}
                    RecvChunk::End(other) => {
                        panic!("PAUSED の購読は RESET で閉じること: {other:?}")
                    }
                    RecvChunk::Data(_) => {
                        panic!("PAUSED の購読では Object を送らないため data が届かないこと")
                    }
                }
            })
            .await;
        }

        /// catalog の FETCH が Object / Empty / InvalidRange の各応答になること
        ///
        /// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.2.1 (Fetch Object Delivery) /
        /// §3.3.1 (Location Filters) の応答を、実 QUIC 上の request stream と応答 stream で固定する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn catalog_fetch_serves_object_empty_and_invalid_range() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);
                let catalog_location = state.catalog_location;
                let catalog_json = state.catalog_json.clone();

                // Object: catalog の Location を含む range
                let (request_id, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    MSF_CATALOG_TRACK_NAME,
                    location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        end_group_delta: catalog_location.group_id,
                        end_object: catalog_location.object_id,
                    }),
                )
                .await;
                assert_eq!(
                    expect_request_ok(response).parameters.largest_object(),
                    Some((catalog_location.group_id, catalog_location.object_id)),
                    "範囲内の Largest Object を LARGEST_OBJECT に載せること"
                );
                let entries = decode_fetch_stream(
                    &wait_for(peer.recv_uni_data_stream())
                        .await
                        .expect("FETCH 応答 stream を読めること"),
                    request_id,
                );
                assert_eq!(entries.len(), 1, "catalog の Object 1 件が載ること");
                assert_eq!(
                    entries[0].1.as_slice(),
                    catalog_json.as_slice(),
                    "publish しているカタログ JSON がそのまま返ること"
                );

                // Empty: catalog より前の range。FETCH_OK と FETCH_HEADER だけを返す
                let (request_id, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    MSF_CATALOG_TRACK_NAME,
                    location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        end_group_delta: catalog_location.group_id - 1,
                        end_object: u64::MAX,
                    }),
                )
                .await;
                assert_eq!(
                    expect_request_ok(response).parameters.largest_object(),
                    None,
                    "範囲外の Largest Object は載せないこと"
                );
                let entries = decode_fetch_stream(
                    &wait_for(peer.recv_uni_data_stream())
                        .await
                        .expect("空の FETCH 応答 stream を読めること"),
                    request_id,
                );
                assert!(entries.is_empty(), "Object を 1 件も載せないこと");

                // InvalidRange: Start がカタログの Location より後
                let (_, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    MSF_CATALOG_TRACK_NAME,
                    location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: catalog_location.group_id + 1,
                            object_id: 0,
                        },
                        end_group_delta: 0,
                        end_object: 0,
                    }),
                )
                .await;
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_INVALID_RANGE,
                    "範囲外の catalog FETCH は INVALID_RANGE で拒否すること"
                );
            })
            .await;
        }

        /// media の FETCH が unknown track / 未 cache の配信中 track / empty range /
        /// descending group order / range filter の各応答になること
        ///
        /// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.2.1 (Fetch Object Delivery) /
        /// §3.3.2 (Range Filters) / §9.19.8 (GROUP ORDER Parameter) に基づく。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn media_fetch_serves_empty_range_and_rejects_unknown_and_unsupported_requests() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);

                // (1) 配信していない track 名: REQUEST_DOES_NOT_EXIST
                //
                // 配信中の track で 1 件も cache に入っていない場合を REQUEST_INVALID_RANGE に
                // する変更は別途対応の範囲であるため、ここでは未配信の track 名だけを検証する。
                // 未 cache の配信中 track のテストは、その変更の実装後に追加する。
                let (_, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    b"unknown",
                    MessageParameters::new(),
                )
                .await;
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_DOES_NOT_EXIST,
                    "配信していない track への FETCH は DOES_NOT_EXIST で拒否すること"
                );

                // (2) 配信中だが cache に Object を 1 件も入れていない track: INVALID_RANGE
                //
                // draft-ietf-moq-transport-23 §3.2 (Fetch) は、Object が publish されて
                // いない track への FETCH に INVALID_RANGE を返す MUST を課す。
                let (_, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    MessageParameters::new(),
                )
                .await;
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_INVALID_RANGE,
                    "cache に Object が無い配信中 track への FETCH は INVALID_RANGE で拒否すること"
                );

                // (3) 同じ状態で GROUP_ORDER = Descending でも、Object が無いことを優先する
                let (_, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    group_order_parameters(0x02),
                )
                .await;
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_INVALID_RANGE,
                    "Object が無い track では GROUP_ORDER より INVALID_RANGE を優先すること"
                );

                // 以降のケースで使う保持を 1 件だけ入れる。first_published は {10, 0} になる
                let mut cached_properties = LocProperties::new();
                cached_properties.push(LocProperty {
                    prop_id: PROP_TIMESTAMP,
                    value: LocPropertyValue::VarInt(1),
                });
                state
                    .media_cache
                    .insert(
                        &config.namespace,
                        config.track_name.as_bytes(),
                        Location {
                            group_id: 10,
                            object_id: 0,
                        },
                        &cached_properties,
                        b"cached",
                    )
                    .expect("Object を保持できること");

                // (4) 保持より前の range: FETCH_OK と FETCH_HEADER だけを返す
                let (request_id, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        end_group_delta: 9,
                        end_object: 10,
                    }),
                )
                .await;
                expect_request_ok(response);
                let entries = decode_fetch_stream(
                    &wait_for(peer.recv_uni_data_stream())
                        .await
                        .expect("空の FETCH 応答 stream を読めること"),
                    request_id,
                );
                assert!(entries.is_empty(), "empty range では Object を載せないこと");

                // (5) GROUP_ORDER = Descending: 昇順の保持範囲を返さず REQUEST_NOT_SUPPORTED
                let (_, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    group_order_parameters(0x02),
                )
                .await;
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_NOT_SUPPORTED,
                    "降順の GROUP_ORDER は NOT_SUPPORTED で拒否すること"
                );

                // (6) Range Filter 付き: フィルタ評価を持たないため REQUEST_NOT_SUPPORTED
                let (_, _, response) = serve_fetch(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    &config.namespace,
                    config.track_name.as_bytes(),
                    subgroup_filter_parameters(),
                )
                .await;
                assert_eq!(
                    expect_request_error(response).error_code,
                    REQUEST_NOT_SUPPORTED,
                    "range filter 付きの FETCH は NOT_SUPPORTED で拒否すること"
                );
            })
            .await;
        }

        /// `serve_fetch_entries` が End of Non-Existent Range / End of Unknown Range /
        /// Object を正しい順序で書き、FIN で閉じること
        ///
        /// End of Range は「直前に書いた entry の Location から自分の Location までの区間」を
        /// 表す位置依存の表記である (draft-ietf-moq-transport-23 §11.4.2 (End of Range)) ため、
        /// 並びを wire 上で固定する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn serve_fetch_entries_writes_end_of_range_in_order_and_closes_with_fin() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);

                let end_location = Location {
                    group_id: 2,
                    object_id: 0,
                };
                let request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                let request = start_peer_request(
                    &mut peer,
                    &mut client,
                    ControlMessage::Fetch(Fetch {
                        request_id,
                        track_namespace: config.namespace.clone(),
                        track_name: b"video".to_vec(),
                        parameters: location_filter_parameters(
                            LocationFilter::AbsoluteRangeWithEnd {
                                start: Location {
                                    group_id: 0,
                                    object_id: 0,
                                },
                                end_group_delta: end_location.group_id,
                                end_object: end_location.object_id,
                            },
                        ),
                    }),
                )
                .await;
                let request_id = request.request_id;

                let object = CachedObject {
                    location: end_location,
                    has_properties: true,
                    properties_data: vec![0x00],
                    payload: b"entry".to_vec(),
                };
                let entries = [
                    FetchResponseEntry::NonExistent(Location {
                        group_id: 0,
                        object_id: u64::MAX,
                    }),
                    FetchResponseEntry::Unknown(Location {
                        group_id: 1,
                        object_id: 0,
                    }),
                    FetchResponseEntry::Object(&object),
                ];
                wait_for(serve_fetch_entries(
                    &mut client,
                    request_id,
                    b"video",
                    end_location,
                    Some(end_location),
                    &entries,
                ))
                .await
                .expect("FETCH 応答を書けること");
                expect_request_ok(
                    wait_for(peer.recv_response(request_id))
                        .await
                        .expect("FETCH_OK を読めること"),
                );
                let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                    .await
                    .expect("FETCH 応答 stream を読めること");
                assert_eq!(
                    end,
                    RequestStreamEnd::Fin,
                    "FETCH 応答 stream が FIN で閉じること"
                );
                let entries = decode_fetch_stream(&bytes, request_id);
                assert_eq!(
                    entries.len(),
                    3,
                    "End of Non-Existent Range / End of Unknown Range / Object の 3 件"
                );
                match &entries[0].0 {
                    DecodedFetchEntry::EndOfNonExistentRange {
                        group_id,
                        object_id,
                    } => assert_eq!(
                        (*group_id, *object_id),
                        (0, u64::MAX),
                        "存在しない範囲の終端が先頭に載ること"
                    ),
                    other => panic!("1 件目が End of Non-Existent Range であること: {other:?}"),
                }
                match &entries[1].0 {
                    DecodedFetchEntry::EndOfUnknownRange {
                        group_id,
                        object_id,
                    } => assert_eq!(
                        (*group_id, *object_id),
                        (1, 0),
                        "不明な範囲の終端が 2 件目に載ること"
                    ),
                    other => panic!("2 件目が End of Unknown Range であること: {other:?}"),
                }
                match &entries[2] {
                    (DecodedFetchEntry::Object(object), payload) => {
                        assert_eq!(
                            (object.group_id, object.object_id),
                            (2, 0),
                            "保持している Object が最後に載ること"
                        );
                        assert_eq!(payload.as_slice(), b"entry", "payload が一致すること");
                    }
                    other => panic!("3 件目が Object であること: {other:?}"),
                }
            })
            .await;
        }

        /// Properties を持たない Object (LOCMAF) の FETCH 応答が Properties Length を載せないこと
        ///
        /// draft-einarsson-moq-locmaf-02 §7: LOCMAF の Object payload は genBox / locmafHeader /
        /// mdat だけで、Properties フィールドを運ばない。FETCH 応答でも保持した
        /// `has_properties` に従い、Properties の無い Object として書く。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn serve_fetch_entries_keeps_objects_without_properties() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);

                let location = Location {
                    group_id: 2,
                    object_id: 0,
                };
                let request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                let request = start_peer_request(
                    &mut peer,
                    &mut client,
                    ControlMessage::Fetch(Fetch {
                        request_id,
                        track_namespace: config.namespace.clone(),
                        track_name: b"video".to_vec(),
                        parameters: location_filter_parameters(
                            LocationFilter::AbsoluteRangeWithEnd {
                                start: Location {
                                    group_id: 0,
                                    object_id: 0,
                                },
                                end_group_delta: location.group_id,
                                end_object: location.object_id,
                            },
                        ),
                    }),
                )
                .await;
                let request_id = request.request_id;

                let object = CachedObject {
                    location,
                    has_properties: false,
                    properties_data: Vec::new(),
                    payload: b"locmaf-object".to_vec(),
                };
                wait_for(serve_fetch_entries(
                    &mut client,
                    request_id,
                    b"video",
                    location,
                    Some(location),
                    &[FetchResponseEntry::Object(&object)],
                ))
                .await
                .expect("FETCH 応答を書けること");
                expect_request_ok(
                    wait_for(peer.recv_response(request_id))
                        .await
                        .expect("FETCH_OK を読めること"),
                );
                let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                    .await
                    .expect("FETCH 応答 stream を読めること");
                assert_eq!(
                    end,
                    RequestStreamEnd::Fin,
                    "FETCH 応答 stream が FIN で閉じること"
                );
                let entries = decode_fetch_stream(&bytes, request_id);
                assert_eq!(entries.len(), 1, "Object 1 件が載ること");
                match &entries[0] {
                    (DecodedFetchEntry::Object(object), payload) => {
                        assert!(
                            object.properties_bytes.is_none(),
                            "Properties を持たない Object は Properties フィールドも載せないこと"
                        );
                        assert_eq!(
                            payload.as_slice(),
                            b"locmaf-object",
                            "payload が保持したバイト列と同じであること"
                        );
                    }
                    other => panic!("Object 以外の entry が載らないこと: {other:?}"),
                }
            })
            .await;
        }

        /// 映像 / 音声の fill fetch が現在 Group の Object を返して FIN で閉じること
        ///
        /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §3.4.1 / §9.19.15:
        /// SUBSCRIBE の外側 LOCATION_FILTER が Next Object でも、FILL_PARAMETERS 内側の
        /// LOCATION_FILTER が RelativeGroup StartGroup=1 なら現在 Group の先頭から Largest
        /// Object までが fill range になる。LOC の映像 Object は Properties 付き、LOCMAF の
        /// 音声 Object は Properties なし (保持した形のまま) で返る。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn media_fill_fetch_serves_video_and_audio_objects() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);

                // 映像と音声の PUBLISH を受理させる
                let video_request_id = publish_track_for_test(
                    &mut peer,
                    &mut client,
                    &config,
                    b"video",
                    VIDEO_TRACK_ALIAS,
                )
                .await;
                let audio_request_id = publish_track_for_test(
                    &mut peer,
                    &mut client,
                    &config,
                    AUDIO_TRACK_NAME.as_bytes(),
                    AUDIO_TRACK_ALIAS,
                )
                .await;

                // 映像: 古い Group 9 と現在 Group 10 の Object を LOC Properties 付きで publish する
                let mut video_properties = LocProperties::new();
                video_properties.push(LocProperty {
                    prop_id: PROP_TIMESTAMP,
                    value: LocPropertyValue::VarInt(1_000),
                });
                let video_properties_data = video_properties
                    .encode()
                    .expect("テスト用の LOC Properties を encode できること");
                let old_payload = b"old-group";
                let video0 = b"video-0";
                let video1 = b"video-1";
                write_published_subgroup_for_test(
                    &mut peer,
                    &client,
                    video_request_id,
                    VIDEO_TRACK_ALIAS,
                    9,
                    true,
                    &[(old_payload.as_slice(), &video_properties)],
                )
                .await;
                write_published_subgroup_for_test(
                    &mut peer,
                    &client,
                    video_request_id,
                    VIDEO_TRACK_ALIAS,
                    10,
                    true,
                    &[
                        (video0.as_slice(), &video_properties),
                        (video1.as_slice(), &video_properties),
                    ],
                )
                .await;
                for (location, payload) in [
                    (
                        Location {
                            group_id: 9,
                            object_id: 0,
                        },
                        old_payload.as_slice(),
                    ),
                    (
                        Location {
                            group_id: 10,
                            object_id: 0,
                        },
                        video0.as_slice(),
                    ),
                    (
                        Location {
                            group_id: 10,
                            object_id: 1,
                        },
                        video1.as_slice(),
                    ),
                ] {
                    state
                        .media_cache
                        .insert(
                            &config.namespace,
                            b"video",
                            location,
                            &video_properties,
                            payload,
                        )
                        .expect("映像 Object を保持できること");
                }

                // 音声: LOCMAF 相当 (Properties フィールドなし) の Object を Group 20 で publish する
                let audio_properties = LocProperties::new();
                let audio0 = b"audio-0";
                let audio1 = b"audio-1";
                write_published_subgroup_for_test(
                    &mut peer,
                    &client,
                    audio_request_id,
                    AUDIO_TRACK_ALIAS,
                    20,
                    false,
                    &[
                        (audio0.as_slice(), &audio_properties),
                        (audio1.as_slice(), &audio_properties),
                    ],
                )
                .await;
                for (location, payload) in [
                    (
                        Location {
                            group_id: 20,
                            object_id: 0,
                        },
                        audio0.as_slice(),
                    ),
                    (
                        Location {
                            group_id: 20,
                            object_id: 1,
                        },
                        audio1.as_slice(),
                    ),
                ] {
                    state.media_cache.insert_without_properties(
                        &config.namespace,
                        AUDIO_TRACK_NAME.as_bytes(),
                        location,
                        payload,
                    );
                }

                // 映像の fill: 外側は Next Object、内側は Relative Start Group=1 (現在 Group)
                let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    b"video",
                    with_fill_location_filter(
                        location_filter_parameters(LocationFilter::NextObject),
                        LocationFilter::RelativeGroup { start_group: 1 },
                    ),
                )
                .await;
                assert_eq!(
                    (start, end),
                    (
                        Location {
                            group_id: 10,
                            object_id: 0,
                        },
                        Location {
                            group_id: 10,
                            object_id: 1,
                        },
                    ),
                    "fill range が現在 Group の先頭から Largest Object までになること"
                );
                assert_eq!(
                    stream_end,
                    RequestStreamEnd::Fin,
                    "fill fetch stream が FIN で閉じること"
                );
                let entries = decode_fetch_stream(&bytes, request_id);
                assert_eq!(entries.len(), 2, "現在 Group の Object 2 件だけが載ること");
                for (index, (expected_payload, expected_object_id)) in
                    [(video0.as_slice(), 0u64), (video1.as_slice(), 1u64)]
                        .into_iter()
                        .enumerate()
                {
                    match &entries[index] {
                        (DecodedFetchEntry::Object(object), payload) => {
                            assert_eq!(
                                (object.group_id, object.object_id),
                                (10, expected_object_id),
                                "現在 Group の Object だけが載ること"
                            );
                            assert_eq!(
                                object.properties_bytes.as_deref(),
                                Some(video_properties_data.as_slice()),
                                "LOC の Object は Properties 付きで書くこと"
                            );
                            assert_eq!(
                                payload.as_slice(),
                                expected_payload,
                                "保持した payload と同じであること"
                            );
                        }
                        other => panic!("Object の entry であること: {other:?}"),
                    }
                }

                // 音声の fill: 同じく現在 Group の先頭から Largest Object まで
                let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    AUDIO_TRACK_NAME.as_bytes(),
                    with_fill_location_filter(
                        location_filter_parameters(LocationFilter::NextObject),
                        LocationFilter::RelativeGroup { start_group: 1 },
                    ),
                )
                .await;
                assert_eq!(
                    (start, end),
                    (
                        Location {
                            group_id: 20,
                            object_id: 0,
                        },
                        Location {
                            group_id: 20,
                            object_id: 1,
                        },
                    ),
                    "音声の fill range が現在 Group の先頭から Largest Object までになること"
                );
                assert_eq!(
                    stream_end,
                    RequestStreamEnd::Fin,
                    "音声の fill fetch stream が FIN で閉じること"
                );
                let entries = decode_fetch_stream(&bytes, request_id);
                assert_eq!(entries.len(), 2, "音声の Object 2 件が載ること");
                for (index, (expected_payload, expected_object_id)) in
                    [(audio0.as_slice(), 0u64), (audio1.as_slice(), 1u64)]
                        .into_iter()
                        .enumerate()
                {
                    match &entries[index] {
                        (DecodedFetchEntry::Object(object), payload) => {
                            assert_eq!(
                                (object.group_id, object.object_id),
                                (20, expected_object_id),
                                "音声の Object が載ること"
                            );
                            assert!(
                                object.properties_bytes.is_none(),
                                "Properties を持たない LOCMAF の Object は Properties フィールドも載せないこと"
                            );
                            assert_eq!(
                                payload.as_slice(),
                                expected_payload,
                                "音声の payload が一致すること"
                            );
                        }
                        other => panic!("Object の entry であること: {other:?}"),
                    }
                }
            })
            .await;
        }

        /// カタログの fill fetch が従来どおりカタログ Object を返し、範囲外は reset すること
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn catalog_fill_fetch_serves_catalog_and_rejects_out_of_range() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);
                let catalog_location = state.catalog_location;
                let catalog_json = state.catalog_json.clone();

                // カタログ track を publish し、現在のカタログ Object を Session に観測させる
                let catalog_request_id = publish_track_for_test(
                    &mut peer,
                    &mut client,
                    &config,
                    MSF_CATALOG_TRACK_NAME,
                    CATALOG_TRACK_ALIAS,
                )
                .await;
                let no_properties = LocProperties::new();
                write_published_subgroup_for_test(
                    &mut peer,
                    &client,
                    catalog_request_id,
                    CATALOG_TRACK_ALIAS,
                    catalog_location.group_id,
                    false,
                    &[(catalog_json.as_slice(), &no_properties)],
                )
                .await;

                // カタログの Location を含む fill: 従来どおりカタログ Object 1 件を返す
                let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    MSF_CATALOG_TRACK_NAME,
                    with_fill_location_filter(
                        location_filter_parameters(LocationFilter::NextObject),
                        LocationFilter::RelativeGroup { start_group: 1 },
                    ),
                )
                .await;
                assert_eq!(
                    (start, end),
                    (catalog_location, catalog_location),
                    "fill range がカタログの Location を含むこと"
                );
                assert_eq!(
                    stream_end,
                    RequestStreamEnd::Fin,
                    "カタログ fill が FIN で閉じること"
                );
                let entries = decode_fetch_stream(&bytes, request_id);
                assert_eq!(entries.len(), 1, "カタログ Object 1 件が載ること");
                match &entries[0] {
                    (DecodedFetchEntry::Object(object), payload) => {
                        assert_eq!(
                            (object.group_id, object.object_id),
                            (catalog_location.group_id, catalog_location.object_id),
                            "カタログの Location に載ること"
                        );
                        assert!(
                            object.properties_bytes.is_none(),
                            "カタログ Object は Properties なしで書くこと"
                        );
                        assert_eq!(
                            payload.as_slice(),
                            catalog_json.as_slice(),
                            "カタログ JSON がそのまま返ること"
                        );
                    }
                    other => panic!("Object の entry であること: {other:?}"),
                }

                // カタログの Location を含まない fill: 応答できないため reset する
                let (_, _, _, _, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    MSF_CATALOG_TRACK_NAME,
                    with_fill_location_filter(
                        location_filter_parameters(LocationFilter::NextObject),
                        LocationFilter::AbsoluteRangeWithEnd {
                            start: Location {
                                group_id: catalog_location.group_id - 1,
                                object_id: 0,
                            },
                            end_group_delta: 0,
                            end_object: 0,
                        },
                    ),
                )
                .await;
                assert!(
                    matches!(
                        stream_end,
                        RequestStreamEnd::Reset {
                            error_code: Some(STREAM_INTERNAL_ERROR),
                            ..
                        }
                    ),
                    "範囲外のカタログ fill は INTERNAL_ERROR で reset すること: {stream_end:?}"
                );
            })
            .await;
        }

        /// media の fill fetch が plan の各判定に従って reset / 空応答 / Unknown になること
        ///
        /// - NoPublishedObjects: cache に Object が無い -> reset (FETCH の INVALID_RANGE 相当)
        /// - UnsupportedGroupOrder: 降順 GROUP_ORDER -> reset (FETCH の NOT_SUPPORTED 相当)
        /// - EmptyRange: 保持より前の範囲 -> FETCH_HEADER だけを書いて FIN
        /// - AllUnknown: evict 済み範囲 -> End of Unknown Range を書いて FIN
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn media_fill_fetch_handles_rejected_empty_and_unknown_ranges() {
            run_with_timeout(async {
                let config = peer_config(&[]);
                let mut server = start_peer_server().await;
                let (mut peer, mut client) = connect_client(&mut server, &config).await;
                drop(server);
                let mut state = ServeState::new(&config);

                let video_request_id = publish_track_for_test(
                    &mut peer,
                    &mut client,
                    &config,
                    b"video",
                    VIDEO_TRACK_ALIAS,
                )
                .await;
                let mut video_properties = LocProperties::new();
                video_properties.push(LocProperty {
                    prop_id: PROP_TIMESTAMP,
                    value: LocPropertyValue::VarInt(1),
                });
                let payload = b"video-0";
                write_published_subgroup_for_test(
                    &mut peer,
                    &client,
                    video_request_id,
                    VIDEO_TRACK_ALIAS,
                    10,
                    true,
                    &[(payload.as_slice(), &video_properties)],
                )
                .await;

                // (1) NoPublishedObjects: Session は Largest Object を観測しているが cache は空
                let (_, _, _, _, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    b"video",
                    with_fill_location_filter(
                        location_filter_parameters(LocationFilter::NextObject),
                        LocationFilter::RelativeGroup { start_group: 1 },
                    ),
                )
                .await;
                assert!(
                    matches!(
                        stream_end,
                        RequestStreamEnd::Reset {
                            error_code: Some(STREAM_INTERNAL_ERROR),
                            ..
                        }
                    ),
                    "cache に Object が無い fill は reset すること: {stream_end:?}"
                );

                // 以降のケース用に Object を保持する
                state
                    .media_cache
                    .insert(
                        &config.namespace,
                        b"video",
                        Location {
                            group_id: 10,
                            object_id: 0,
                        },
                        &video_properties,
                        payload,
                    )
                    .expect("映像 Object を保持できること");

                // (2) UnsupportedGroupOrder: 購読の GROUP_ORDER が Descending
                let (_, _, _, _, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    b"video",
                    with_fill_location_filter(
                        group_order_parameters(0x02),
                        LocationFilter::RelativeGroup { start_group: 1 },
                    ),
                )
                .await;
                assert!(
                    matches!(
                        stream_end,
                        RequestStreamEnd::Reset {
                            error_code: Some(STREAM_INTERNAL_ERROR),
                            ..
                        }
                    ),
                    "降順 GROUP_ORDER の fill は reset すること: {stream_end:?}"
                );

                // (3) EmptyRange: 保持より前の範囲 -> FETCH_HEADER だけ書いて FIN
                let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    b"video",
                    with_fill_location_filter(
                        location_filter_parameters(LocationFilter::NextObject),
                        LocationFilter::AbsoluteRangeWithEnd {
                            start: Location {
                                group_id: 4,
                                object_id: 0,
                            },
                            end_group_delta: 1,
                            end_object: 0,
                        },
                    ),
                )
                .await;
                assert_eq!(
                    (start, end),
                    (
                        Location {
                            group_id: 4,
                            object_id: 0,
                        },
                        Location {
                            group_id: 5,
                            object_id: 0,
                        },
                    ),
                    "要求した range が fill range になること"
                );
                assert_eq!(
                    stream_end,
                    RequestStreamEnd::Fin,
                    "空 range の fill は FIN で閉じること"
                );
                let entries = decode_fetch_stream(&bytes, request_id);
                assert!(
                    entries.is_empty(),
                    "空 range では Object も End of Range も載せないこと"
                );

                // (4) AllUnknown: 期限切れで evict 後の範囲 -> End of Unknown Range を書いて FIN
                state.media_cache.tick(u64::MAX);
                let (request_id, _, _, bytes, stream_end) = subscribe_fill_and_receive(
                    &mut peer,
                    &mut client,
                    &mut state,
                    &config,
                    b"video",
                    with_fill_location_filter(
                        location_filter_parameters(LocationFilter::NextObject),
                        LocationFilter::RelativeGroup { start_group: 1 },
                    ),
                )
                .await;
                assert_eq!(
                    stream_end,
                    RequestStreamEnd::Fin,
                    "AllUnknown の fill は FIN で閉じること"
                );
                let entries = decode_fetch_stream(&bytes, request_id);
                assert_eq!(entries.len(), 1, "End of Unknown Range が 1 件載ること");
                match &entries[0].0 {
                    DecodedFetchEntry::EndOfUnknownRange {
                        group_id,
                        object_id,
                    } => {
                        assert_eq!(
                            (*group_id, *object_id),
                            (10, 0),
                            "要求 range の終端が End of Unknown Range になること"
                        );
                    }
                    other => panic!("End of Unknown Range であること: {other:?}"),
                }
            })
            .await;
        }

        /// `run` を `--input-mp4` で起動し、映像の全 Object に PROP_TIMESCALE が付き、
        /// PTS の間隔が入力トラックの timescale 単位のサンプル尺と一致すること
        ///
        /// MP4 パススルーは入力サンプルの PTS をそのまま TIMESTAMP に載せ、入力トラックの
        /// timescale を PROP_TIMESCALE に載せる。実際に配信された Subgroup stream の
        /// Properties のバイト列で固定する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_mp4_passthrough_publishes_timescale_and_pts_intervals() {
            run_with_timeout(async {
                /// 入力 MP4 の映像トラックのタイムスケール
                const MP4_TIMESCALE: u32 = 90_000;
                /// 入力 MP4 の 1 サンプル分の尺 (MP4_TIMESCALE 単位)
                const SAMPLE_DURATION: u32 = 3_000;
                /// 入力 MP4 の映像サンプル数
                const SAMPLE_COUNT: usize = 4;

                let fixture = TempMp4::new("timescale");
                let samples: Vec<(bool, u32, &[u8])> = vec![
                    (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
                    (false, SAMPLE_DURATION, &[0x32, 0x00]),
                    (false, SAMPLE_DURATION, &[0x32, 0x01]),
                    (false, SAMPLE_DURATION, &[0x32, 0x02]),
                ];
                write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 MP4 のパスが UTF-8 であること");
                let config = peer_config_for_url(&url, &["--input-mp4", fixture_path]);
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                let request_ids = accept_initial_publishes(
                    &mut peer,
                    &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                assert!(
                    !request_ids.contains_key(AUDIO_TRACK_NAME.as_bytes()),
                    "MP4 パススルーは音声を PUBLISH しないこと"
                );

                // 最初の映像 Group (1 キーフレーム間隔) を読む
                let (group_id, objects) = recv_video_subgroup(&mut peer).await;
                assert_eq!(
                    objects.len(),
                    SAMPLE_COUNT,
                    "1 つの Group に全サンプルが載ること: group={group_id}"
                );
                let mut timestamps = Vec::new();
                for object in &objects {
                    let properties = decode_loc_properties(object);
                    assert_eq!(
                        properties.timescale(),
                        Some(u64::from(MP4_TIMESCALE)),
                        "映像の全 Object に入力トラックの timescale を載せること: object={}",
                        object.object_id
                    );
                    timestamps.push(
                        properties
                            .timestamp()
                            .expect("映像の全 Object に TIMESTAMP が載ること"),
                    );
                }
                assert_eq!(
                    timestamps,
                    (0..SAMPLE_COUNT)
                        .map(|index| u64::from(SAMPLE_DURATION) * index as u64)
                        .collect::<Vec<_>>(),
                    "PTS が入力サンプルのタイムスタンプそのものであること"
                );
                for pair in timestamps.windows(2) {
                    assert_eq!(
                        pair[1] - pair[0],
                        u64::from(SAMPLE_DURATION),
                        "PTS の間隔が入力トラックの timescale 単位のサンプル尺と一致すること"
                    );
                }

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// `--stream-mapping object` で映像が Object ごとに独立した Subgroup に載ること
        ///
        /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping): object モードでは
        /// 各 Object をそれぞれの Subgroup に載せる。Subgroup ID は `FirstObjectId` で
        /// 最初の Object ID から決まるため、Group 内で衝突しない。MP4 パススルーの
        /// 経路 (`current_video_writer` を使う送信経路) で成立することを実 stream で固定する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_mp4_passthrough_with_object_stream_mapping_sends_one_object_per_subgroup() {
            run_with_timeout(async {
                /// 入力 MP4 の映像トラックのタイムスケール
                const MP4_TIMESCALE: u32 = 90_000;
                /// 入力 MP4 の 1 サンプル分の尺 (MP4_TIMESCALE 単位)
                const SAMPLE_DURATION: u32 = 3_000;
                /// 入力 MP4 の映像サンプル数 (最初の 1 つがキーフレーム)
                const SAMPLE_COUNT: usize = 4;

                let fixture = TempMp4::new("object-mapping");
                let samples: Vec<(bool, u32, &[u8])> = vec![
                    (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
                    (false, SAMPLE_DURATION, &[0x32, 0x00]),
                    (false, SAMPLE_DURATION, &[0x32, 0x01]),
                    (false, SAMPLE_DURATION, &[0x32, 0x02]),
                ];
                write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 MP4 のパスが UTF-8 であること");
                let config = peer_config_for_url(
                    &url,
                    &["--input-mp4", fixture_path, "--stream-mapping", "object"],
                );
                assert_eq!(
                    config.stream_mapping,
                    StreamMapping::Object,
                    "object モードが設定に反映されること"
                );

                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(
                    &mut peer,
                    &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;

                let mut received = Vec::new();
                while received.len() < SAMPLE_COUNT {
                    let (track_alias, group_id, subgroup_id, objects) =
                        recv_subgroup_with_subgroup_id(&mut peer).await;
                    if track_alias != VIDEO_TRACK_ALIAS {
                        // catalog の Subgroup は読み捨てる
                        continue;
                    }
                    assert_eq!(
                        objects.len(),
                        1,
                        "object モードでは 1 Subgroup に 1 Object だけが載ること: group={group_id}, objects={objects:?}"
                    );
                    let object_id = objects[0].object_id;
                    assert_eq!(
                        subgroup_id,
                        Some(object_id),
                        "Subgroup ID が最初の Object ID で解決され、Object ID ごとに一意であること: object_id={object_id}"
                    );
                    received.push((group_id, object_id));
                }

                let first_group_id = received[0].0;
                assert!(
                    received.iter().all(|(group_id, _)| *group_id == first_group_id),
                    "object モードでも Group 内の全 Object が同じ Group ID に載ること: received={received:?}"
                );
                assert_eq!(
                    received
                        .iter()
                        .map(|(_, object_id)| *object_id)
                        .collect::<Vec<_>>(),
                    (0..SAMPLE_COUNT as u64).collect::<Vec<_>>(),
                    "Object ID が Group 内で 0 から 1 ずつ増えること"
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// cmaf のカタログから inline の init segment を取り出す
        ///
        /// cmaf の track は initRef で inline の initDataList entry を指す
        /// (draft-ietf-moq-cmsf-01 §3.1)。カタログの JSON を decode して entry の Base64 を
        /// 戻し、demuxer に渡せる生の CMAF Header (ftyp + moov) にする。
        fn cmaf_init_segment_from_catalog(catalog_json: &[u8]) -> Vec<u8> {
            use base64ct::{Base64, Encoding};
            use shiguredo_moqt::msf::MsfInitDataKind;

            let document = MsfCatalogDocument::decode(catalog_json, MsfCompression::None)
                .expect("cmaf のカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = document else {
                panic!("publisher は完全カタログを送ること");
            };
            assert_eq!(catalog.tracks.len(), 1, "track を 1 本だけ持つこと");
            let entry_id = catalog.tracks[0]
                .init_ref
                .as_deref()
                .expect("cmaf の track は initRef を必須とすること");
            let entry = catalog
                .init_data_list
                .iter()
                .find(|entry| entry.id == entry_id)
                .expect("initRef が指す entry があること");
            assert_eq!(
                entry.kind,
                MsfInitDataKind::Inline,
                "cmaf の initDataList entry は inline であること"
            );
            Base64::decode_vec(&entry.data).expect("inline の data を Base64 で戻せること")
        }

        /// cmaf の Object 1 つを demux し、送信側が決めた値と一致することを確かめる
        ///
        /// trun に duration / size / flags / data_offset が書かれていることを、
        /// `Fmp4SegmentDemuxer` が返す sample の値で固定する。tfdt は送信側が決めた値
        /// (`expected_timestamp`) と一致しなければならない。
        fn assert_cmaf_chunk_matches(
            demuxer: &mut shiguredo_mp4::demux::Fmp4SegmentDemuxer,
            object: &DecodedSubgroupObject,
            payload: &[u8],
            expected_timestamp: u64,
            expected_duration: u32,
            expected_keyframe: bool,
            expected_data: &[u8],
        ) {
            assert!(
                object.properties_bytes.is_none(),
                "cmaf の Object は Properties Length を載せないこと: object={}",
                object.object_id
            );
            assert_eq!(
                payload.get(4..8),
                Some(b"moof".as_slice()),
                "Object の payload は moof から始まること: object={}",
                object.object_id
            );
            let samples = demuxer
                .handle_media_segment(payload)
                .expect("moof + mdat を demux できること");
            assert_eq!(
                samples.len(),
                1,
                "1 sample 分の chunk であること: object={}",
                object.object_id
            );
            let sample = &samples[0];
            assert_eq!(
                sample.timestamp, expected_timestamp,
                "demux した時刻が送信側の tfdt と一致すること: object={}",
                object.object_id
            );
            assert_eq!(
                sample.duration, expected_duration,
                "trun の duration が名目値であること: object={}",
                object.object_id
            );
            assert_eq!(
                sample.keyframe, expected_keyframe,
                "trun の flags から keyframe を判定できること: object={}",
                object.object_id
            );
            assert_eq!(
                sample.data_size,
                expected_data.len(),
                "trun の size が sample のサイズと一致すること: object={}",
                object.object_id
            );
            let start =
                usize::try_from(sample.data_offset).expect("data_offset が usize に収まること");
            assert_eq!(
                &payload[start..start + sample.data_size],
                expected_data,
                "mdat の payload が送信した sample と一致すること: object={}",
                object.object_id
            );
        }

        /// live capture の cmaf の Object payload から prft を取り出し、moof + mdat を返す
        ///
        /// ISO/IEC 14496-12:2022 §8.16.5.1: prft は次の moof の直前に置く。live capture の
        /// Object だけが prft を持ち、`--input-mp4` / `--input-mp4-reencode` の Object は
        /// moof から始まる。
        fn split_live_capture_prft(
            payload: &[u8],
        ) -> (&[u8], moq_codec::prft::ProducerReferenceTime) {
            assert_eq!(
                payload.get(4..8),
                Some(b"prft".as_slice()),
                "live capture の Object の payload は prft から始まること"
            );
            let (prft, size) = moq_codec::prft::ProducerReferenceTime::decode(payload)
                .expect("prft を解析できること");
            (&payload[size..], prft)
        }

        /// live capture の prft が tfdt と一致することを確かめる
        fn assert_prft_matches_tfdt(
            prft: &moq_codec::prft::ProducerReferenceTime,
            tfdt: u64,
            track_id: u32,
        ) {
            assert_eq!(
                prft.reference_track_id, track_id,
                "prft の reference_track_ID が track_ID と一致すること"
            );
            assert!(
                moq_codec::prft::is_live_capture_flags(prft.flags),
                "prft の flags が live capture の値であること"
            );
            assert_eq!(
                prft.media_time, tfdt,
                "prft の media_time が tfdt と一致すること"
            );
            assert_eq!(
                moq_codec::prft::ntp_timestamp_to_unix_us(prft.ntp_timestamp),
                i64::try_from(tfdt).expect("tfdt は i64 に収まること"),
                "prft の ntp_timestamp をマイクロ秒へ戻すと tfdt と一致すること"
            );
        }

        /// `--packaging cmaf` が、カタログに inline の init segment を載せ、1 sample の
        /// moof + mdat を Subgroup 0 で送り、tfdt と timescale を入力 MP4 の時間軸に
        /// 載せること
        ///
        /// draft-ietf-moq-cmsf-01 §3.1 (Initialization headers) / §3.3 (Media objects):
        /// cmaf の Object は 1 sample 分の CMAF chunk (moof + mdat) であり、CMAF Header は
        /// カタログの inline entry で運ぶ。tfdt は LOC 経路の Timestamp そのものを使う。
        /// `--input-mp4` のパススルーでは入力トラックの timescale とサンプルの PTS を
        /// そのまま使うため、送信側の期待値が固定できる。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_packaging_publishes_single_sample_chunks_in_input_timescale() {
            run_with_timeout(async {
                /// 入力 MP4 の映像トラックのタイムスケール
                const MP4_TIMESCALE: u32 = 90_000;
                /// 入力 MP4 の 1 サンプル分の尺 (MP4_TIMESCALE 単位)
                const SAMPLE_DURATION: u32 = 3_000;

                // キーフレームで Group を区切るため、5 sample で 2 Group になる。
                // 最初の sample は AV1 の Sequence Header OBU を含むキーフレームにする
                let samples: Vec<(bool, u32, &[u8])> = vec![
                    (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
                    (false, SAMPLE_DURATION, &[0x32, 0x00]),
                    (false, SAMPLE_DURATION, &[0x32, 0x01]),
                    (true, SAMPLE_DURATION, &[0x32, 0x02]),
                    (false, SAMPLE_DURATION, &[0x32, 0x03]),
                ];
                let fixture = TempMp4::new("cmaf-packaging");
                write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 MP4 のパスが UTF-8 であること");
                let config = peer_config_for_url(
                    &url,
                    &["--input-mp4", fixture_path, "--packaging", "cmaf"],
                );
                assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
                let namespace = config.namespace.clone();
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(
                    &mut peer,
                    &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;

                // カタログと最初の映像 Group を読む。カタログは最初の映像 Object より先に
                // 送られる (draft-ietf-moq-msf-02 §11.3) が、stream の到着順は保証しないため
                // 両方が揃うまで読む
                let mut catalog_json = None;
                let mut first_group = None;
                while catalog_json.is_none() || first_group.is_none() {
                    let (track_alias, group_id, subgroup_id, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    match track_alias {
                        CATALOG_TRACK_ALIAS => {
                            assert_eq!(
                                subgroup_id,
                                Some(0),
                                "カタログは Subgroup 0 に置かれること"
                            );
                            assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                            catalog_json = Some(objects[0].1.clone());
                        }
                        VIDEO_TRACK_ALIAS => {
                            assert!(
                                first_group.is_none(),
                                "最初の映像 Group を 2 度読まないこと"
                            );
                            first_group = Some((group_id, subgroup_id, objects));
                        }
                        other => panic!("配信していない track alias の stream が届いた: {other}"),
                    }
                }
                let catalog_json = catalog_json.expect("カタログの Object を受信できること");
                let (first_group_id, subgroup_id, objects) =
                    first_group.expect("最初の映像 Group を受信できること");

                // カタログの内容: packaging が cmaf で、inline の init segment を持ち、
                // packagingMetadata と object-property の entry を持たない
                let document = MsfCatalogDocument::decode(&catalog_json, MsfCompression::None)
                    .expect("cmaf のカタログを decode できること");
                let MsfCatalogDocument::Full(catalog) = &document else {
                    panic!("publisher は完全カタログを送ること");
                };
                let track = &catalog.tracks[0];
                assert_eq!(track.packaging, MsfPackaging::Cmaf);
                assert!(
                    track.packaging_metadata.is_none(),
                    "cmaf は packagingMetadata を載せないこと"
                );
                assert!(
                    track.content_protection_ref_ids.is_none(),
                    "保護されていない cmaf の track は contentProtectionRefIDs を持たないこと"
                );
                assert!(
                    catalog
                        .init_data_list
                        .iter()
                        .all(|entry| entry.kind == shiguredo_moqt::msf::MsfInitDataKind::Inline),
                    "initDataList は inline の entry だけを持つこと"
                );
                let init_segment = cmaf_init_segment_from_catalog(&catalog_json);

                // 最初の Group はキーフレームから次のキーフレームまでであり、
                // 1 Object = 1 sample の moof + mdat が Subgroup 0 に載る
                assert_eq!(
                    subgroup_id,
                    Some(0),
                    "cmaf の Object は Subgroup 0 に置かれること"
                );
                assert_eq!(
                    objects.len(),
                    3,
                    "最初の Group はキーフレームから次のキーフレームまでであること: group={first_group_id}"
                );

                let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
                demuxer
                    .handle_init_segment(&init_segment)
                    .expect("カタログの init segment を demux できること");
                let tracks = demuxer.tracks().expect("初期化した track 情報を取れること");
                assert_eq!(tracks.len(), 1, "init segment は 1 track を持つこと");
                assert_eq!(
                    tracks[0].timescale.get(),
                    MP4_TIMESCALE,
                    "timescale が入力トラックの timescale であること"
                );

                // 最初の Group の tfdt は入力サンプルの PTS そのものであり、
                // keyframe は Group の先頭だけになる
                let first_group_payloads: Vec<Vec<u8>> = objects
                    .iter()
                    .map(|(_, payload)| payload.clone())
                    .collect();
                for (index, ((object, payload), (timestamp, keyframe, data))) in objects
                    .iter()
                    .zip([
                        (0u64, true, AV1_CONFIG_OBUS.to_vec()),
                        (u64::from(SAMPLE_DURATION), false, vec![0x32, 0x00]),
                        (u64::from(SAMPLE_DURATION) * 2, false, vec![0x32, 0x01]),
                    ])
                    .enumerate()
                {
                    assert_eq!(
                        object.object_id, index as u64,
                        "Object ID が Group 内で 0 から 1 ずつ増えること"
                    );
                    assert_cmaf_chunk_matches(
                        &mut demuxer,
                        object,
                        payload,
                        timestamp,
                        SAMPLE_DURATION,
                        keyframe,
                        &data,
                    );
                }

                // 受信 SUBSCRIBE の購読者にも同じ Group を送ること。購読は次の Group から
                // 届くため、PUBLISH と購読の両方で同じ Group ID の payload を集める
                let subscribe_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                wait_for(peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                    request_id: subscribe_request_id,
                    track_namespace: namespace.clone(),
                    track_name: b"video".to_vec(),
                    parameters: MessageParameters::new(),
                })))
                .await
                .expect("SUBSCRIBE を送信できること");
                expect_subscribe_ok(
                    wait_for(peer.recv_response(subscribe_request_id))
                        .await
                        .expect("SUBSCRIBE_OK を読めること"),
                );

                let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut matched = None;
                while matched.is_none() {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    let payloads: Vec<Vec<u8>> = objects
                        .iter()
                        .map(|(_, payload)| payload.clone())
                        .collect();
                    match track_alias {
                        CATALOG_TRACK_ALIAS => continue,
                        VIDEO_TRACK_ALIAS => {
                            publish_groups.insert(group_id, payloads);
                        }
                        _ => {
                            peer_groups.insert(group_id, payloads);
                        }
                    }
                    matched = publish_groups.iter().find_map(|(group_id, publish_payloads)| {
                        peer_groups.get(group_id).map(|peer_payloads| {
                            (
                                *group_id,
                                publish_payloads.clone(),
                                peer_payloads.clone(),
                            )
                        })
                    });
                }
                let (matched_group_id, publish_payloads, peer_payloads) =
                    matched.expect("同じ Group ID の PUBLISH と購読の stream が揃うこと");
                assert_eq!(
                    publish_payloads, peer_payloads,
                    "PUBLISH と受信 SUBSCRIBE の購読で同じ bytes を送ること: group={matched_group_id}"
                );

                // FETCH (`media_cache`) でも同じ bytes を返すこと
                //
                // media_cache は PUBLISH の filter を通過した Object だけを保持し、
                // `serve_fetch_entries` は保持した Object の has_properties をそのまま使う。
                // cmaf の Object は Properties を載せないため、FETCH の entry にも
                // Properties Length が載らない。
                let fetch_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                let end_object = u64::try_from(first_group_payloads.len() - 1)
                    .expect("Group の Object 数が u64 に収まること");
                wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
                    request_id: fetch_request_id,
                    track_namespace: namespace.clone(),
                    track_name: b"video".to_vec(),
                    parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: first_group_id,
                            object_id: 0,
                        },
                        end_group_delta: 0,
                        end_object,
                    }),
                })))
                .await
                .expect("FETCH を送信できること");
                expect_request_ok(
                    wait_for(peer.recv_response(fetch_request_id))
                        .await
                        .expect("FETCH_OK を読めること"),
                );
                // 配信中の映像 stream が混ざり得るため、FETCH 応答の Request ID が一致する
                // stream を見つけるまで読み進める
                let mut fetched = None;
                for _ in 0..16 {
                    let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                        .await
                        .expect("FETCH 応答 stream を読めること");
                    if end != RequestStreamEnd::Fin {
                        continue;
                    }
                    if let Some(entries) = match_fetch_stream(&bytes, fetch_request_id) {
                        fetched = Some(entries);
                        break;
                    }
                }
                let entries = fetched.expect("FETCH 応答を受け取れること");
                let fetched_payloads: Vec<Vec<u8>> = entries
                    .iter()
                    .map(|(entry, payload)| match entry {
                        DecodedFetchEntry::Object(object) => {
                            assert!(
                                object.properties_bytes.is_none(),
                                "cmaf の Object は FETCH 応答でも Properties Length を載せないこと"
                            );
                            payload.clone()
                        }
                        other => panic!("FETCH 応答は Object だけであること: {other:?}"),
                    })
                    .collect();
                assert_eq!(
                    fetched_payloads, first_group_payloads,
                    "FETCH 応答が PUBLISH と同じ bytes を返すこと: group={first_group_id}"
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// `--packaging cmaf` の live capture の映像が、カタログ公開後に保持した最初の
        /// キーフレームから送出され、timescale が 1,000,000 で tfdt が Unix epoch マイクロ秒に
        /// なること
        ///
        /// エンコーダ経路の映像は、カタログ確定まで保持した sample を送出するときに
        /// キーフレームの sample entry を組み直す。保持した時点の Video Config を捨てると
        /// AV1 の sample entry を組み立てられず、最初の Group を送出できない。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_packaging_flushes_buffered_video_frames_from_live_capture() {
            run_with_timeout(async {
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let mut args = TEST_VIDEO_ARGS.to_vec();
                args.extend_from_slice(&["--no-audio", "--packaging", "cmaf"]);
                let config = peer_config_for_url(&url, &args);
                assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
                let expected_duration =
                    cmaf_packaging::video_sample_duration(1_000_000, config.fps);
                let namespace = config.namespace.clone();
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                    .await;

                // カタログと最初の映像 Group を読む
                let mut catalog_json = None;
                let mut first_group = None;
                while catalog_json.is_none() || first_group.is_none() {
                    let (track_alias, group_id, subgroup_id, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    match track_alias {
                        CATALOG_TRACK_ALIAS => {
                            assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                            catalog_json = Some(objects[0].1.clone());
                        }
                        VIDEO_TRACK_ALIAS => {
                            assert!(
                                first_group.is_none(),
                                "最初の映像 Group を 2 度読まないこと"
                            );
                            first_group = Some((group_id, subgroup_id, objects));
                        }
                        other => panic!("配信していない track alias の stream が届いた: {other}"),
                    }
                }
                let catalog_json = catalog_json.expect("カタログの Object を受信できること");
                let (group_id, subgroup_id, objects) =
                    first_group.expect("最初の映像 Group を受信できること");
                assert_eq!(
                    subgroup_id,
                    Some(0),
                    "cmaf の Object は Subgroup 0 に置かれること"
                );
                assert!(
                    !objects.is_empty(),
                    "カタログ公開後に保持したキーフレームから Group が始まること: group={group_id}"
                );

                let init_segment = cmaf_init_segment_from_catalog(&catalog_json);
                let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
                demuxer
                    .handle_init_segment(&init_segment)
                    .expect("カタログの init segment を demux できること");
                let tracks = demuxer.tracks().expect("初期化した track 情報を取れること");
                assert_eq!(
                    tracks[0].timescale.get(),
                    1_000_000,
                    "live capture の timescale は 1,000,000 であること"
                );

                let now_us = epoch_us_now();
                let mut previous_tfdt = None;
                for (index, (object, payload)) in objects.iter().enumerate() {
                    let (chunk_body, prft) = split_live_capture_prft(payload);
                    assert_eq!(
                        chunk_body.get(4..8),
                        Some(b"moof".as_slice()),
                        "prft の直後に moof が続くこと: object={}",
                        object.object_id
                    );
                    let samples = demuxer
                        .handle_media_segment(payload)
                        .expect("moof + mdat を demux できること");
                    assert_eq!(
                        samples.len(),
                        1,
                        "1 Object = 1 sample であること: object={}",
                        object.object_id
                    );
                    let sample = &samples[0];
                    assert_prft_matches_tfdt(
                        &prft,
                        sample.timestamp,
                        cmaf_packaging::CMAF_TRACK_ID,
                    );
                    assert_eq!(
                        sample.duration, expected_duration,
                        "trun の duration が fps から求めた名目値であること"
                    );
                    if index == 0 {
                        assert!(
                            sample.keyframe,
                            "Group の先頭の Object はキーフレームであること"
                        );
                        // live capture の tfdt は capture の Unix epoch マイクロ秒である
                        assert!(
                            sample.timestamp.abs_diff(now_us) < 10_000_000,
                            "tfdt が Unix epoch マイクロ秒であること: tfdt={}, now={now_us}",
                            sample.timestamp
                        );
                    } else {
                        assert!(
                            !sample.keyframe,
                            "Group の途中の Object はキーフレームでないこと: object={}",
                            object.object_id
                        );
                    }
                    if let Some(previous) = previous_tfdt {
                        assert!(
                            sample.timestamp > previous,
                            "tfdt が Group の並びで逆行しないこと: previous={previous}, tfdt={}",
                            sample.timestamp
                        );
                    }
                    previous_tfdt = Some(sample.timestamp);
                }

                // FETCH (media_cache) でも prft を含む同じ bytes を返すこと
                let first_group_payloads: Vec<Vec<u8>> = objects
                    .iter()
                    .map(|(_, payload)| payload.clone())
                    .collect();
                let fetch_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                let end_object = u64::try_from(first_group_payloads.len() - 1)
                    .expect("Group の Object 数が u64 に収まること");
                wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
                    request_id: fetch_request_id,
                    track_namespace: namespace.clone(),
                    track_name: b"video".to_vec(),
                    parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id,
                            object_id: 0,
                        },
                        end_group_delta: 0,
                        end_object,
                    }),
                })))
                .await
                .expect("FETCH を送信できること");
                expect_request_ok(
                    wait_for(peer.recv_response(fetch_request_id))
                        .await
                        .expect("FETCH_OK を読めること"),
                );
                let mut fetched = None;
                for _ in 0..16 {
                    let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                        .await
                        .expect("FETCH 応答 stream を読めること");
                    if end != RequestStreamEnd::Fin {
                        continue;
                    }
                    if let Some(entries) = match_fetch_stream(&bytes, fetch_request_id) {
                        fetched = Some(entries);
                        break;
                    }
                }
                let entries = fetched.expect("FETCH 応答を受け取れること");
                let fetched_payloads: Vec<Vec<u8>> = entries
                    .iter()
                    .map(|(entry, payload)| match entry {
                        DecodedFetchEntry::Object(object) => {
                            assert!(
                                object.properties_bytes.is_none(),
                                "cmaf の Object は FETCH 応答でも Properties Length を載せないこと"
                            );
                            payload.clone()
                        }
                        other => panic!("FETCH 応答は Object だけであること: {other:?}"),
                    })
                    .collect();
                assert_eq!(
                    fetched_payloads, first_group_payloads,
                    "FETCH 応答が prft を含む PUBLISH と同じ bytes を返すこと: group={group_id}"
                );

                // 受信 SUBSCRIBE の購読者にも同じ Group を同じ bytes で送ること。prft を
                // 含む payload が経路ごとに組み直されていないことを確かめる
                let subscribe_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                wait_for(peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                    request_id: subscribe_request_id,
                    track_namespace: namespace.clone(),
                    track_name: b"video".to_vec(),
                    parameters: MessageParameters::new(),
                })))
                .await
                .expect("SUBSCRIBE を送信できること");
                expect_subscribe_ok(
                    wait_for(peer.recv_response(subscribe_request_id))
                        .await
                        .expect("SUBSCRIBE_OK を読めること"),
                );
                let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut matched = None;
                while matched.is_none() {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    let payloads: Vec<Vec<u8>> = objects
                        .iter()
                        .map(|(_, payload)| payload.clone())
                        .collect();
                    match track_alias {
                        CATALOG_TRACK_ALIAS => continue,
                        VIDEO_TRACK_ALIAS => {
                            publish_groups.insert(group_id, payloads);
                        }
                        _ => {
                            peer_groups.insert(group_id, payloads);
                        }
                    }
                    matched = publish_groups.iter().find_map(|(group_id, publish_payloads)| {
                        peer_groups.get(group_id).map(|peer_payloads| {
                            (
                                *group_id,
                                publish_payloads.clone(),
                                peer_payloads.clone(),
                            )
                        })
                    });
                }
                let (matched_group_id, publish_payloads, peer_payloads) =
                    matched.expect("同じ Group ID の PUBLISH と購読の stream が揃うこと");
                assert_eq!(
                    publish_payloads, peer_payloads,
                    "PUBLISH と受信 SUBSCRIBE の購読で prft を含む同じ bytes を送ること: group={matched_group_id}"
                );
                for payload in &publish_payloads {
                    assert_eq!(
                        payload.get(4..8),
                        Some(b"prft".as_slice()),
                        "購読へ送る Object も prft から始まること"
                    );
                }

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// `--packaging cmaf` の音声が datagram ではなく Subgroup 0 で送られ、1 sample の
        /// moof + mdat と Unix epoch マイクロ秒の tfdt を持つこと
        ///
        /// draft-ietf-moq-msf-02 §6: packaging が定めない限り Object は Subgroup 0 に置く。
        /// cmaf の音声は `--audio-subgroup` を指定しなくても subgroup 配送になる。
        /// live capture の timescale は 1,000,000 であり、tfdt は capture の Unix epoch
        /// マイクロ秒になる。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_packaging_sends_audio_in_subgroups() {
            run_with_timeout(async {
                /// live capture の音声の timescale (Unix epoch マイクロ秒)
                const AUDIO_TIMESCALE: u32 = 1_000_000;
                /// Opus の 20 ms を timescale 単位にした値
                const SAMPLE_DURATION: u32 = 20_000;

                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let config = peer_config_for_url(
                    &url,
                    &["--no-video", "--fake-capture-device", "--packaging", "cmaf"],
                );
                assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
                assert!(
                    !config.audio_datagram,
                    "cmaf の音声は datagram を使わないこと"
                );
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(
                    &mut peer,
                    &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
                )
                .await;

                // カタログと音声の Subgroup を読む。音声は 1 フレーム = 1 Object = 1 Group
                let mut catalog_json = None;
                let mut audio_streams = Vec::new();
                while catalog_json.is_none() || audio_streams.len() < 3 {
                    let (track_alias, group_id, subgroup_id, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    match track_alias {
                        CATALOG_TRACK_ALIAS => {
                            assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                            catalog_json = Some(objects[0].1.clone());
                        }
                        AUDIO_TRACK_ALIAS => {
                            assert_eq!(
                                subgroup_id,
                                Some(0),
                                "cmaf の音声 Object は Subgroup 0 に置かれること"
                            );
                            assert_eq!(
                                objects.len(),
                                1,
                                "1 フレーム = 1 Object = 1 Group であること: group={group_id}"
                            );
                            assert_eq!(
                                objects[0].0.object_id, 0,
                                "音声の Group は Object ID 0 を持つこと"
                            );
                            assert!(
                                objects[0].0.properties_bytes.is_none(),
                                "cmaf の音声 Object は Properties Length を載せないこと"
                            );
                            audio_streams.push((group_id, objects[0].1.clone()));
                        }
                        other => panic!("配信していない track alias の stream が届いた: {other}"),
                    }
                }
                let catalog_json = catalog_json.expect("カタログの Object を受信できること");
                let init_segment = cmaf_init_segment_from_catalog(&catalog_json);

                let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
                demuxer
                    .handle_init_segment(&init_segment)
                    .expect("カタログの init segment を demux できること");
                let tracks = demuxer.tracks().expect("初期化した track 情報を取れること");
                assert_eq!(tracks.len(), 1, "音声の track を 1 本だけ持つこと");
                assert_eq!(
                    tracks[0].timescale.get(),
                    AUDIO_TIMESCALE,
                    "live capture の音声の timescale は 1,000,000 であること"
                );

                let now_us = epoch_us_now();
                let mut previous_tfdt = None;
                for (group_id, payload) in &audio_streams {
                    // live capture の音声 Object は prft + moof + mdat であること
                    let (chunk_body, prft) = split_live_capture_prft(payload);
                    assert_eq!(
                        chunk_body.get(4..8),
                        Some(b"moof".as_slice()),
                        "prft の直後に音声の moof が続くこと: group={group_id}"
                    );
                    let samples = demuxer
                        .handle_media_segment(payload)
                        .expect("音声の moof + mdat を demux できること");
                    assert_eq!(samples.len(), 1, "1 Object = 1 sample であること");
                    let sample = &samples[0];
                    assert_prft_matches_tfdt(
                        &prft,
                        sample.timestamp,
                        cmaf_packaging::CMAF_TRACK_ID,
                    );
                    assert!(sample.keyframe, "音声の sample は sync sample であること");
                    assert_eq!(
                        sample.duration, SAMPLE_DURATION,
                        "trun の duration が Opus の 20 ms であること"
                    );
                    // live capture の tfdt は capture の Unix epoch マイクロ秒である。
                    // テスト実行時刻から大きく離れていないことを確かめる
                    assert!(
                        sample.timestamp.abs_diff(now_us) < 10_000_000,
                        "tfdt が Unix epoch マイクロ秒であること: tfdt={}, now={now_us}",
                        sample.timestamp
                    );
                    if let Some(previous) = previous_tfdt {
                        assert!(
                            sample.timestamp > previous,
                            "tfdt が Group の並びで逆行しないこと: previous={previous}, tfdt={}",
                            sample.timestamp
                        );
                    }
                    previous_tfdt = Some(sample.timestamp);
                    // trun の size と data_offset が mdat の payload を指すこと
                    let start = usize::try_from(sample.data_offset)
                        .expect("data_offset が usize に収まること");
                    assert_eq!(
                        sample.data_size,
                        payload.len() - start,
                        "trun の size が mdat の payload のサイズと一致すること"
                    );
                }

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// CMAF 入力のカタログが Content Protection と refID を渡すこと
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections) / §4.1.2 (Content Protection
        /// Reference IDs): 保護された CMAF 入力を配信するときは、CMAF Header の pssh から
        /// 作った entry を root に載せ、track が refID で参照する。平文の入力ではどちらも
        /// 持たない。
        #[test]
        fn prepare_catalog_tracks_passes_protected_cmaf_content_protections() {
            let fixture = TempMp4::new("cmaf-protected");
            write_protected_cmaf_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let config = peer_config(&["--input-cmaf", fixture_path]);
            let inputs = PreparedInputs {
                mp4_reader: None,
                reencode_reader: None,
                cmaf_audio_reader: None,
                cmaf_reader: Some(
                    CmafVideoReader::open(fixture.path(), DrmOptions::default())
                        .expect("保護された CMAF を開けること"),
                ),
            };
            // CMAF 入力はエンコーダを使わないため、カタログに使う値だけを埋める
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };

            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("カタログのトラックを組み立てられること");
            assert_eq!(
                tracks.content_protections.len(),
                1,
                "pssh ごとに 1 つの Content Protection を持つこと"
            );
            assert_eq!(
                tracks.content_protections[0].ref_id, "cp-0",
                "refID が規則どおりであること"
            );
            let catalog_video = tracks.video.as_ref().expect("映像トラックを持つこと");
            assert_eq!(
                catalog_video.content_protection_ref_ids.as_deref(),
                Some(&["cp-0".to_string()][..]),
                "track が Content Protection を参照すること"
            );

            // 平文の CMAF 入力は Content Protection を持たない
            let plain_fixture = TempMp4::new("cmaf-clear");
            write_cmaf_fixture(plain_fixture.path());
            let plain_path = plain_fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let plain_config = peer_config(&["--input-cmaf", plain_path]);
            let plain_inputs = PreparedInputs {
                mp4_reader: None,
                reencode_reader: None,
                cmaf_audio_reader: None,
                cmaf_reader: Some(
                    CmafVideoReader::open(plain_fixture.path(), DrmOptions::default())
                        .expect("平文の CMAF を開けること"),
                ),
            };
            // 生成した Content Protection をカタログ JSON に通し、入力由来の UUID が
            // MsfCatalog の検証と decode / encode の往復を通ることを固定する
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: None,
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("カタログ JSON を組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(
                catalog.content_protections.len(),
                1,
                "root の contentProtections が 1 要素であること"
            );
            assert_eq!(
                catalog.content_protections[0].drm_system.system_id,
                "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
                "Widevine の systemID が UUID 表記で載ること"
            );
            assert_eq!(
                catalog.content_protections[0].default_kids,
                vec!["11111111-1111-1111-1111-111111111111".to_string()],
                "tenc の KID が UUID 表記で載ること"
            );
            assert_eq!(
                catalog.content_protections[0].scheme.as_str(),
                "cenc",
                "schm の scheme_type が scheme に載ること"
            );
            assert_eq!(
                catalog.tracks[0].content_protection_ref_ids.as_deref(),
                Some(&["cp-0".to_string()][..]),
                "track が contentProtectionRefIDs を持つこと"
            );
            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成したカタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成したカタログが往復すること"
            );

            let plain_tracks = prepare_catalog_tracks(&plain_config, &plain_inputs, &video, &audio)
                .expect("平文のカタログのトラックを組み立てられること");
            assert!(
                plain_tracks.content_protections.is_empty(),
                "平文の配信は Content Protection を持たないこと"
            );
            assert!(
                plain_tracks
                    .video
                    .as_ref()
                    .expect("映像トラックを持つこと")
                    .content_protection_ref_ids
                    .is_none(),
                "平文の track は refID を持たないこと"
            );
        }

        /// `--input-cmaf` の DRM オプションがカタログの Content Protection に配線されること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL) / §4.1.2 (Content Protection
        /// Reference IDs): `--drm-system` で選んだシステムの entry に `--drm-la-url` を載せ、
        /// track がその entry を参照する。DRM の値は `CatalogContext` に保持され、GOAWAY
        /// 移行後のカタログ再構築でも同じ値を使う。保護されていない track ではオプションを
        /// 無視し、entry も `contentProtectionRefIDs` も作らない。
        #[test]
        fn prepare_inputs_wires_the_drm_options_to_the_catalog() {
            let fixture = TempMp4::new("cmaf-drm-options");
            write_protected_cmaf_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                fixture_path,
                "--drm-system",
                "widevine",
                "--drm-la-url",
                "https://example.com/license",
            ]);
            let inputs =
                prepare_inputs(&mut config).expect("保護された CMAF と DRM オプションを扱えること");
            // CMAF 入力はエンコーダを使わないため、カタログに使う値だけを埋める
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };
            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("カタログのトラックを組み立てられること");
            assert_eq!(
                tracks.content_protections.len(),
                1,
                "pssh ごとに 1 つの Content Protection を持つこと"
            );
            assert_eq!(
                tracks.content_protections[0].drm_system.la_url,
                Some(CmsfDrmUrl {
                    url: "https://example.com/license".to_string(),
                    kind: None,
                }),
                "選択した Widevine の entry に laURL を載せること"
            );

            // CatalogContext に渡した値を JSON にすると、GOAWAY 移行後の再構築と同じ経路で
            // laURL が url だけの JSON になる
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: None,
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("カタログ JSON を組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(
                catalog.content_protections[0].drm_system.la_url,
                Some(CmsfDrmUrl {
                    url: "https://example.com/license".to_string(),
                    kind: None,
                }),
                "laURL がカタログの decode を往復すること"
            );
            assert_eq!(
                catalog.content_protections[0].drm_system.system_id,
                "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
                "systemID が decode を往復すること"
            );
            assert_eq!(
                catalog.content_protections[0].default_kids,
                vec!["11111111-1111-1111-1111-111111111111".to_string()],
                "defaultKID が decode を往復すること"
            );
            assert_eq!(
                catalog.content_protections[0].scheme.as_str(),
                "cenc",
                "scheme が decode を往復すること"
            );
            assert!(
                catalog.content_protections[0].drm_system.pssh.is_some(),
                "pssh が decode を往復すること"
            );
            assert_eq!(
                catalog.tracks[0].content_protection_ref_ids.as_deref(),
                Some(&["cp-0".to_string()][..]),
                "track の contentProtectionRefIDs が decode を往復すること"
            );
            let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
            assert!(
                text.contains(r#""laURL":{"url":"https://example.com/license"}"#),
                "laURL の JSON が url だけを持つこと: {text}"
            );
            assert!(
                !text.contains(r#""laURL":{"url":"https://example.com/license","type""#),
                "laURL に type が入らないこと: {text}"
            );

            // 保護されていない track では DRM オプションを無視する
            let plain_fixture = TempMp4::new("cmaf-drm-plain");
            write_cmaf_fixture(plain_fixture.path());
            let plain_path = plain_fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut plain_config = peer_config(&[
                "--input-cmaf",
                plain_path,
                "--drm-system",
                "clearkey",
                "--drm-la-url",
                "https://example.com/license",
            ]);
            let plain_inputs = prepare_inputs(&mut plain_config)
                .expect("平文の CMAF と DRM オプションを扱えること");
            let plain_tracks = prepare_catalog_tracks(&plain_config, &plain_inputs, &video, &audio)
                .expect("平文のカタログのトラックを組み立てられること");
            assert!(
                plain_tracks.content_protections.is_empty(),
                "保護されていない track では Content Protection を作らないこと"
            );
            assert!(
                plain_tracks
                    .video
                    .as_ref()
                    .expect("映像トラックを持つこと")
                    .content_protection_ref_ids
                    .is_none(),
                "保護されていない track は refID を持たないこと"
            );
        }

        /// `--drm-cert-url` が FairPlay の Content Protection をカタログへ配線されること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.4.3 (Certificate URL) / §4.1.1.4.5 (PSSH): 入力の
        /// FairPlay の pssh は Base64 のまま残し、`--drm-cert-url` を `certURL` に載せる。
        /// track はその entry の refID を参照し、catalog の decode / encode を往復する。
        #[test]
        fn prepare_inputs_wires_the_fairplay_certificate_url_to_the_catalog() {
            let fixture = TempMp4::new("cmaf-fairplay-cert");
            write_protected_cmaf_fixture_with_system(fixture.path(), FAIRPLAY_SYSTEM_ID);
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                fixture_path,
                "--drm-cert-url",
                "https://example.com/fairplay/cert",
            ]);
            let inputs =
                prepare_inputs(&mut config).expect("FairPlay の pssh と証明書 URL を扱えること");
            // CMAF 入力はエンコーダを使わないため、カタログに使う値だけを埋める
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };
            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("カタログのトラックを組み立てられること");
            assert_eq!(
                tracks.content_protections.len(),
                1,
                "FairPlay の entry を 1 つだけ作ること"
            );
            let entry = &tracks.content_protections[0];
            assert_eq!(
                entry.drm_system.system_id, "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
                "systemID が FairPlay の値であること"
            );
            assert_eq!(
                entry.drm_system.cert_url,
                Some(CmsfDrmUrl {
                    url: "https://example.com/fairplay/cert".to_string(),
                    kind: None,
                }),
                "certURL が url だけを持つこと"
            );
            assert!(
                entry.drm_system.pssh.is_some(),
                "入力の FairPlay の pssh を残すこと"
            );
            assert!(
                entry.drm_system.la_url.is_none(),
                "laURL の指定が無ければ載せないこと"
            );

            // CatalogContext に渡した値をカタログ JSON にし、decode / encode を往復する
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: None,
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("カタログ JSON を組み立てられること");
            let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
            assert!(
                text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert"}"#),
                "certURL の JSON が url だけを持つこと: {text}"
            );
            assert!(
                !text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert","type""#),
                "certURL に type が入らないこと: {text}"
            );
            let document = MsfCatalogDocument::decode(text.as_bytes(), MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(
                catalog.content_protections[0].drm_system.system_id,
                "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
                "systemID が decode を往復すること"
            );
            assert_eq!(
                catalog.content_protections[0].drm_system.cert_url,
                Some(CmsfDrmUrl {
                    url: "https://example.com/fairplay/cert".to_string(),
                    kind: None,
                }),
                "certURL が decode を往復すること"
            );
            assert!(
                catalog.content_protections[0].drm_system.pssh.is_some(),
                "pssh が decode を往復すること"
            );
            assert_eq!(
                catalog.tracks[0].content_protection_ref_ids.as_deref(),
                Some(&["cp-0".to_string()][..]),
                "track の contentProtectionRefIDs が decode を往復すること"
            );
            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成したカタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成したカタログが往復すること"
            );
        }

        /// FairPlay の pssh が無く `--drm-cert-url` だけの入力でも catalog を publish できること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.4.5 (PSSH): FairPlay の pssh は Optional であるため、
        /// `certURL` だけで宣言できる。pssh を持たない保護 track の従来のエラーにならない。
        #[test]
        fn prepare_inputs_declares_fairplay_without_pssh() {
            let fixture = TempMp4::new("cmaf-fairplay-no-pssh");
            write_protected_cmaf_fixture_without_pssh(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                fixture_path,
                "--drm-cert-url",
                "https://example.com/fairplay/cert",
            ]);
            let inputs = prepare_inputs(&mut config)
                .expect("pssh の無い保護 track を FairPlay として扱えること");
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };
            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("カタログのトラックを組み立てられること");
            assert_eq!(
                tracks.content_protections.len(),
                1,
                "FairPlay の entry を 1 つだけ作ること"
            );
            let entry = &tracks.content_protections[0];
            assert_eq!(
                entry.drm_system.system_id, "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
                "systemID が FairPlay の値であること"
            );
            assert_eq!(
                entry.drm_system.cert_url,
                Some(CmsfDrmUrl {
                    url: "https://example.com/fairplay/cert".to_string(),
                    kind: None,
                }),
                "certURL を載せること"
            );
            assert!(
                entry.drm_system.pssh.is_none(),
                "pssh を持たない entry であること"
            );

            // カタログの decode は FairPlay の certURL を必須とするため、往復できること
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: None,
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("カタログ JSON を組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成したカタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成したカタログが往復すること"
            );
        }

        /// FairPlay 以外の pssh だけの入力に `--drm-cert-url` を指定すると、FairPlay の
        /// entry を別に足すこと
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.4.3 (Certificate URL) / §4.1.1.4.5 (PSSH): pssh が
        /// Widevine だけでも、certURL だけで FairPlay を宣言できる。Widevine の entry には
        /// certURL を載せず、track は両方の entry を参照する。
        #[test]
        fn prepare_inputs_adds_fairplay_alongside_widevine() {
            let fixture = TempMp4::new("cmaf-fairplay-widevine");
            write_protected_cmaf_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                fixture_path,
                "--drm-system",
                "widevine",
                "--drm-cert-url",
                "https://example.com/fairplay/cert",
            ]);
            let inputs = prepare_inputs(&mut config)
                .expect("Widevine と FairPlay の Content Protection を扱えること");
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };
            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("カタログのトラックを組み立てられること");
            assert_eq!(
                tracks.content_protections.len(),
                2,
                "Widevine と FairPlay の 2 entry を作ること"
            );
            let widevine_entry = tracks
                .content_protections
                .iter()
                .find(|entry| entry.drm_system.system_id == "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed")
                .expect("Widevine の entry を持つこと");
            assert!(
                widevine_entry.drm_system.cert_url.is_none(),
                "Widevine に certURL を載せないこと"
            );
            assert!(
                widevine_entry.drm_system.pssh.is_some(),
                "Widevine の pssh を残すこと"
            );
            let fairplay_entry = tracks
                .content_protections
                .iter()
                .find(|entry| entry.drm_system.system_id == "94ce86fb-07ff-4f43-adb8-93d2fa968ca2")
                .expect("FairPlay の entry を持つこと");
            assert_eq!(
                fairplay_entry.drm_system.cert_url,
                Some(CmsfDrmUrl {
                    url: "https://example.com/fairplay/cert".to_string(),
                    kind: None,
                }),
                "FairPlay に certURL を載せること"
            );
            assert_eq!(
                tracks
                    .video
                    .as_ref()
                    .expect("映像トラックを持つこと")
                    .content_protection_ref_ids
                    .as_deref(),
                Some(&["cp-0".to_string(), "cp-1".to_string()][..]),
                "track が両方の entry を参照すること"
            );

            // カタログの decode / encode を往復する
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: None,
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("カタログ JSON を組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成したカタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成したカタログが往復すること"
            );
        }

        /// 映像と音声の両方に `--drm-cert-url` と `--drm-la-url` を指定したとき、FairPlay を
        /// システム数に数えずに Widevine の entry へ laURL を載せること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL) / §4.1.1.4.3 (Certificate URL):
        /// FairPlay は laURL の適用先にしない。映像が FairPlay と Widevine、音声が Widevine でも
        /// 適用先の Widevine は 1 つであるため、`--drm-system` を省略して成功する。
        /// `--drm-cert-url` は映像 track にだけ適用する。
        #[test]
        fn prepare_inputs_assigns_the_urls_across_the_video_and_audio_tracks() {
            let video_fixture = TempMp4::new("cmaf-fairplay-widevine-av-video");
            write_protected_cmaf_fixture_with_pssh_boxes(
                video_fixture.path(),
                vec![
                    PsshBox {
                        version: 0,
                        system_id: FAIRPLAY_SYSTEM_ID,
                        kids: Vec::new(),
                        data: b"fairplay".to_vec(),
                    },
                    PsshBox {
                        version: 0,
                        system_id: WIDEVINE_SYSTEM_ID,
                        kids: Vec::new(),
                        data: b"widevine".to_vec(),
                    },
                ],
            );
            let audio_fixture = TempMp4::new("cmaf-fairplay-widevine-av-audio");
            write_protected_cmaf_audio_fixture(audio_fixture.path());
            let video_path = video_fixture
                .path()
                .to_str()
                .expect("一時映像 CMAF のパスが UTF-8 であること");
            let audio_path = audio_fixture
                .path()
                .to_str()
                .expect("一時音声 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                video_path,
                "--input-cmaf-audio",
                audio_path,
                "--drm-cert-url",
                "https://example.com/fairplay/cert",
                "--drm-la-url",
                "https://example.com/license",
            ]);
            let inputs = prepare_inputs(&mut config)
                .expect("FairPlay を数えなければ映像と音声の URL を割り当てられること");
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };
            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("カタログのトラックを組み立てられること");

            assert_eq!(
                tracks.content_protections.len(),
                3,
                "映像 2 entry と音声 1 entry を連結すること"
            );
            let fairplay_entry = tracks
                .content_protections
                .iter()
                .find(|entry| entry.drm_system.system_id == "94ce86fb-07ff-4f43-adb8-93d2fa968ca2")
                .expect("FairPlay の entry を持つこと");
            assert_eq!(
                fairplay_entry.drm_system.cert_url,
                Some(CmsfDrmUrl {
                    url: "https://example.com/fairplay/cert".to_string(),
                    kind: None,
                }),
                "FairPlay に certURL を載せること"
            );
            assert!(
                fairplay_entry.drm_system.la_url.is_none(),
                "FairPlay に laURL を載せないこと"
            );
            for widevine_entry in tracks.content_protections.iter().filter(|entry| {
                entry.drm_system.system_id == "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"
            }) {
                assert_eq!(
                    widevine_entry.drm_system.la_url,
                    Some(CmsfDrmUrl {
                        url: "https://example.com/license".to_string(),
                        kind: None,
                    }),
                    "Widevine の entry に laURL を載せること"
                );
                assert!(
                    widevine_entry.drm_system.cert_url.is_none(),
                    "Widevine に certURL を載せないこと"
                );
            }
            assert_eq!(
                tracks
                    .video
                    .as_ref()
                    .expect("映像トラックを持つこと")
                    .content_protection_ref_ids
                    .as_deref(),
                Some(&["cp-0".to_string(), "cp-1".to_string()][..]),
                "映像 track が映像の 2 entry を参照すること"
            );
            assert_eq!(
                tracks
                    .audio
                    .as_ref()
                    .expect("音声トラックを持つこと")
                    .content_protection_ref_ids
                    .as_deref(),
                Some(&["cp-audio-0".to_string()][..]),
                "音声 track が音声の entry を参照すること"
            );
            assert!(
                tracks
                    .content_protections
                    .iter()
                    .filter(|entry| entry.ref_id.starts_with("cp-audio-"))
                    .all(|entry| entry.drm_system.cert_url.is_none()),
                "音声 track に FairPlay の entry を作らないこと"
            );

            // カタログの decode / encode を往復する
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: tracks.audio.take(),
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("映像と音声のカタログ JSON を組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成したカタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成したカタログが往復すること"
            );
        }

        /// 保護されていない入力に `--drm-cert-url` だけを指定すると、Content Protection を
        /// 作らずに無視すること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.2 (Content Protection Reference IDs): 暗号化されて
        /// いない track に `contentProtectionRefIDs` を載せてはならない。警告は
        /// [`drm_options_on_a_plain_cmaf_input_warn_once`] とは別に、映像と音声を見た後で
        /// 1 回だけ出す。
        #[test]
        fn prepare_inputs_ignores_the_certificate_url_on_a_plain_track() {
            let fixture = TempMp4::new("cmaf-cert-plain");
            write_cmaf_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                fixture_path,
                "--drm-cert-url",
                "https://example.com/fairplay/cert",
            ]);
            let inputs = prepare_inputs(&mut config)
                .expect("保護されていない CMAF と証明書 URL を扱えること");
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 64,
                encode_height: 64,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };
            let tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("平文のカタログのトラックを組み立てられること");
            assert!(
                tracks.content_protections.is_empty(),
                "contentProtections を作らないこと"
            );
            assert!(
                tracks
                    .video
                    .as_ref()
                    .expect("映像トラックを持つこと")
                    .content_protection_ref_ids
                    .is_none(),
                "contentProtectionRefIDs を作らないこと"
            );
        }

        /// `--input-cmaf-audio` の入力をカタログの音声トラックへ渡すこと
        ///
        /// draft-einarsson-moq-locmaf-02 §5 / §6: locmaf の track は packagingMetadata に
        /// version を持ち、CMAF Header を inline の initDataList entry として initRef から指す。
        /// codec / samplerate / channelConfig / bitrate は CMAF Header の sample entry と
        /// 入力の全 sample から取る。オーディオの設定は Object property で送らない。
        #[test]
        fn prepare_catalog_tracks_uses_the_cmaf_audio_track() {
            let fixture = TempMp4::new("cmaf-audio-catalog");
            write_cmaf_audio_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let config = peer_config(&["--input-cmaf-audio", fixture_path]);
            let inputs = PreparedInputs {
                mp4_reader: None,
                reencode_reader: None,
                cmaf_reader: None,
                cmaf_audio_reader: Some(
                    CmafAudioReader::open(fixture.path(), DrmOptions::default())
                        .expect("音声の CMAF を開けること"),
                ),
            };
            // CMAF 音声入力はエンコーダを使わないため、カタログに使う値だけを埋める
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 0,
                encode_height: 0,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };

            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("カタログのトラックを組み立てられること");
            assert!(
                tracks.video.is_none(),
                "音声だけの入力は映像トラックを載せないこと"
            );
            let catalog_audio = tracks.audio.as_ref().expect("音声トラックを載せること");
            assert_eq!(
                catalog_audio.packaging,
                MsfPackaging::Locmaf,
                "LOCMAF packaging で配信すること"
            );
            assert!(
                catalog_audio.init_segment.is_some(),
                "CMAF Header を init segment として保持すること"
            );
            assert_eq!(
                catalog_audio.codec, "opus",
                "sample entry の codec を使うこと"
            );
            assert_eq!(
                catalog_audio.samplerate, 48_000,
                "sample entry の samplerate を使うこと"
            );
            assert_eq!(
                catalog_audio.channel_config, "1",
                "sample entry の channelcount を channelConfig にすること"
            );
            assert!(
                catalog_audio.bitrate > 0,
                "入力の全 sample から求めた bitrate を使うこと: {}",
                catalog_audio.bitrate
            );
            assert!(
                !catalog_audio.audio_config_in_objects,
                "Audio Config を Object property で送らないこと"
            );
            assert!(
                catalog_audio.content_protection_ref_ids.is_none(),
                "保護されていない音声 track は contentProtectionRefIDs を持たないこと"
            );

            // 生成した track をカタログ JSON に通し、映像なしの音声だけのカタログとして
            // decode / encode の往復を通ることを固定する
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: tracks.audio,
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("音声だけのカタログを組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(catalog.tracks.len(), 1, "音声 track を 1 本だけ持つこと");
            assert_eq!(
                catalog.tracks[0].name, AUDIO_TRACK_NAME,
                "音声の track 名は固定であること"
            );
            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成したカタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成したカタログが往復すること"
            );
        }

        /// `--input-cmaf-audio` の保護された音声 track が Content Protection をカタログへ
        /// 渡すこと
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections) / §4.1.2 (Content Protection
        /// Reference IDs): 保護された音声 track は、CMAF Header の pssh から組み立てた entry を
        /// root に載せ、`contentProtectionRefIDs` で参照する。refID は映像と衝突しない
        /// `cp-audio-` prefix を使う。
        #[test]
        fn prepare_catalog_tracks_uses_the_protected_cmaf_audio_track() {
            let fixture = TempMp4::new("cmaf-audio-protected");
            write_protected_cmaf_audio_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&["--input-cmaf-audio", fixture_path]);
            let inputs =
                prepare_inputs(&mut config).expect("保護された音声の CMAF を準備できること");
            // CMAF 音声入力はエンコーダを使わないため、カタログに使う値だけを埋める
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 0,
                encode_height: 0,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };

            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("保護された音声のカタログのトラックを組み立てられること");
            assert_eq!(
                tracks.content_protections.len(),
                1,
                "pssh ごとに 1 つの Content Protection を持つこと"
            );
            let entry = &tracks.content_protections[0];
            assert_eq!(
                entry.ref_id, "cp-audio-0",
                "音声の refID が映像と衝突しない prefix であること"
            );
            assert_eq!(
                entry.default_kids,
                vec!["22222222-2222-2222-2222-222222222222".to_string()],
                "defaultKID が tenc の KID の UUID 表記であること"
            );
            assert_eq!(
                entry.scheme.as_str(),
                "cenc",
                "schm の scheme_type が scheme に載ること"
            );
            assert_eq!(
                entry.drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
                "systemID が pssh の system ID の UUID 表記であること"
            );
            // pssh は入力の PSSH box を再エンコードした Base64 である
            use base64ct::{Base64, Encoding};

            let pssh_base64 = entry
                .drm_system
                .pssh
                .as_deref()
                .expect("保護された音声 track は pssh を持つこと");
            let pssh_bytes =
                Base64::decode_vec(pssh_base64).expect("カタログの pssh が Base64 であること");
            let (decoded_pssh, _) = shiguredo_mp4::boxes::PsshBox::decode(&pssh_bytes)
                .expect("カタログの pssh が PSSH box として decode できること");
            assert_eq!(
                decoded_pssh,
                PsshBox {
                    version: 0,
                    system_id: [
                        0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc,
                        0xd5, 0x1d, 0x21, 0xed
                    ],
                    kids: Vec::new(),
                    data: b"widevine".to_vec(),
                },
                "カタログの pssh が入力の PSSH box と同じであること"
            );
            let catalog_audio = tracks.audio.as_ref().expect("音声トラックを持つこと");
            assert_eq!(
                catalog_audio.content_protection_ref_ids.as_deref(),
                Some(&["cp-audio-0".to_string()][..]),
                "音声 track が自分の entry を参照すること"
            );

            // カタログ JSON の decode / encode で往復できることを固定する
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: tracks.audio.take(),
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("保護された音声のカタログ JSON を組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(
                catalog.content_protections.len(),
                1,
                "root の contentProtections が 1 要素であること"
            );
            assert_eq!(
                catalog.tracks[0].content_protection_ref_ids.as_deref(),
                Some(&["cp-audio-0".to_string()][..]),
                "音声 track の contentProtectionRefIDs が decode を往復すること"
            );
            let encoded = document
                .encode(MsfCompression::None)
                .expect("生成したカタログを encode できること");
            assert_eq!(
                MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode 結果を decode できること"),
                document,
                "生成したカタログが往復すること"
            );
        }

        /// 映像と音声の両方が保護されているカタログで、refID が衝突せず各 track が自分の
        /// entry だけを参照すること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.1 (Reference ID) / §4.1.2 (Content Protection
        /// Reference IDs): refID はカタログ内で一意であり、track は自分の entry だけを参照する。
        /// 映像と音声が同じ DRM システムなら、同じ laURL を両方の entry に載せられる。
        #[test]
        fn prepare_catalog_tracks_keeps_video_and_audio_ref_ids_apart() {
            let video_fixture = TempMp4::new("cmaf-protected-av-video");
            write_protected_cmaf_fixture(video_fixture.path());
            let audio_fixture = TempMp4::new("cmaf-protected-av-audio");
            write_protected_cmaf_audio_fixture(audio_fixture.path());
            let video_path = video_fixture
                .path()
                .to_str()
                .expect("一時映像 CMAF のパスが UTF-8 であること");
            let audio_path = audio_fixture
                .path()
                .to_str()
                .expect("一時音声 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                video_path,
                "--input-cmaf-audio",
                audio_path,
                "--drm-la-url",
                "https://example.com/license",
            ]);
            let inputs =
                prepare_inputs(&mut config).expect("保護された A/V の CMAF を準備できること");
            let video = PreparedVideoEncoder {
                encoder: None,
                timescale: None,
                reencode_timescale: None,
                encode_width: 0,
                encode_height: 0,
                encode_fps: 0,
            };
            let audio = PreparedAudioEncoder {
                encoder: None,
                samples_per_frame: None,
                timescale: None,
                config_bytes: None,
            };

            let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
                .expect("保護された映像と音声のカタログのトラックを組み立てられること");
            assert_eq!(
                tracks.content_protections.len(),
                2,
                "映像と音声の entry が並ぶこと"
            );
            assert_eq!(
                tracks.content_protections[0].ref_id, "cp-0",
                "映像の refID が規則どおりであること"
            );
            assert_eq!(
                tracks.content_protections[1].ref_id, "cp-audio-0",
                "音声の refID が映像と衝突しないこと"
            );
            for entry in &tracks.content_protections {
                assert_eq!(
                    entry.drm_system.la_url,
                    Some(CmsfDrmUrl {
                        url: "https://example.com/license".to_string(),
                        kind: None,
                    }),
                    "同じ Widevine の両方の entry に laURL を載せること"
                );
            }
            let catalog_video = tracks.video.as_ref().expect("映像トラックを持つこと");
            assert_eq!(
                catalog_video.content_protection_ref_ids.as_deref(),
                Some(&["cp-0".to_string()][..]),
                "映像 track が自分の entry だけを参照すること"
            );
            let catalog_audio = tracks.audio.as_ref().expect("音声トラックを持つこと");
            assert_eq!(
                catalog_audio.content_protection_ref_ids.as_deref(),
                Some(&["cp-audio-0".to_string()][..]),
                "音声 track が自分の entry だけを参照すること"
            );

            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: config.track_name.clone(),
                sync: CatalogSyncParams {
                    render_group: CATALOG_RENDER_GROUP,
                    target_latency_ms: u64::from(config.target_latency_ms),
                },
                video: tracks.video.take(),
                audio: tracks.audio.take(),
                content_protections: tracks.content_protections.clone(),
            };
            let json = context
                .json(&[])
                .expect("保護された映像と音声のカタログ JSON を組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成したカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(
                catalog.content_protections.len(),
                2,
                "root の contentProtections が映像と音声を持つこと"
            );
            let video_track = catalog
                .tracks
                .iter()
                .find(|track| track.role.as_deref() == Some("video"))
                .expect("映像 track を持つこと");
            assert_eq!(
                video_track.content_protection_ref_ids.as_deref(),
                Some(&["cp-0".to_string()][..]),
                "映像 track の contentProtectionRefIDs が往復すること"
            );
            let audio_track = catalog
                .tracks
                .iter()
                .find(|track| track.role.as_deref() == Some("audio"))
                .expect("音声 track を持つこと");
            assert_eq!(
                audio_track.content_protection_ref_ids.as_deref(),
                Some(&["cp-audio-0".to_string()][..]),
                "音声 track の contentProtectionRefIDs が往復すること"
            );
        }

        /// 映像と音声の DRM システムが異なるとき、`--drm-system` 未指定の `--drm-la-url` を
        /// カタログ連結時に英語のエラーにすること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): laURL は 1 つの DRM システムに
        /// 対するライセンスサーバーである。両方の入力は単独では laURL を載せられる組み合わせ
        /// であり、連結時のシステム数の検査だけがエラーの理由になる。
        #[test]
        fn prepare_inputs_rejects_different_drm_systems_with_a_license_url() {
            /// ClearKey の system ID (draft-ietf-moq-cmsf-01 §4.1.1.4.1 Table 4 / §4.3)
            const CLEARKEY_SYSTEM_ID: [u8; 16] = [
                0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2,
                0xfb, 0x4b,
            ];

            let video_fixture = TempMp4::new("cmaf-protected-mixed-video");
            write_protected_cmaf_fixture_with_system(video_fixture.path(), CLEARKEY_SYSTEM_ID);
            let audio_fixture = TempMp4::new("cmaf-protected-mixed-audio");
            write_protected_cmaf_audio_fixture(audio_fixture.path());
            let video_path = video_fixture
                .path()
                .to_str()
                .expect("一時映像 CMAF のパスが UTF-8 であること");
            let audio_path = audio_fixture
                .path()
                .to_str()
                .expect("一時音声 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                video_path,
                "--input-cmaf-audio",
                audio_path,
                "--drm-la-url",
                "https://example.com/license",
            ]);
            // 入力だけで決まる不正のため、relay へ接続する前の入力の準備で検出する
            let Err(error) = prepare_inputs(&mut config) else {
                panic!("DRM システムの異なる A/V に --drm-la-url を指定したらエラーになること");
            };
            let message = format!("{error}");
            assert!(
                message.contains("--drm-system"),
                "エラーが --drm-system の指定を促すこと: {message}"
            );
        }
        /// テスト用の Opus の音声 fMP4 (CMAF) fixture を書き出し、そのバイト列を返す
        ///
        /// 実 Opus の sample entry を持ち、segment を 2 つ、各 segment を 2 つの chunk
        /// (1 chunk = 1 sample、Opus の 20 ms) で構成する。`styp` を付けるため
        /// 1 segment = 1 MOQT group になる。
        fn write_cmaf_audio_fixture(path: &Path) -> Vec<u8> {
            /// 各 chunk の sample データ (segment ごとにキーフレームから始まる)
            const SAMPLE_DATA: &[&[u8]] = &[b"opus0", b"opus1", b"opus2", b"opus3"];
            write_cmaf_audio_fixture_with(path, SAMPLE_DATA, 2)
        }

        /// テスト用の音声 fMP4 (CMAF) fixture を、sample データと 1 segment あたりの
        /// chunk 数を指定して書き出す
        fn write_cmaf_audio_fixture_with(
            path: &Path,
            sample_data: &[&[u8]],
            chunks_per_segment: usize,
        ) -> Vec<u8> {
            use shiguredo_mp4::bitstream::opus::{
                ChannelCount, OpusSampleEntryConfig, build_opus_box,
            };

            /// 入力のタイムスケール (48 kHz)
            const TIMESCALE: u32 = 48_000;
            /// 1 sample の尺 (Opus の 20 ms)
            const SAMPLE_DURATION: u32 = 960;

            let entry = SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
                channel_count: ChannelCount::Mono,
                pre_skip: 312,
                input_sample_rate: TIMESCALE,
                output_gain: 0,
            }));
            let styp = StypBox {
                major_brand: Brand::new(*b"cmfs"),
                minor_version: 0,
                compatible_brands: vec![Brand::new(*b"cmfs")],
            }
            .encode_to_vec()
            .expect("styp をエンコードできること");
            let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
            let mut media = Vec::new();
            let mut first_sample = true;
            for chunk_data in sample_data.chunks(chunks_per_segment) {
                media.extend_from_slice(&styp);
                for (chunk, data) in chunk_data.iter().enumerate() {
                    let sample = Sample {
                        track_kind: TrackKind::Audio,
                        sample_entry: first_sample.then(|| entry.clone()),
                        keyframe: chunk == 0,
                        timescale: NonZeroU32::new(TIMESCALE)
                            .expect("timescale は非ゼロであること"),
                        duration: SAMPLE_DURATION,
                        composition_time_offset: None,
                        data_offset: 0,
                        data_size: data.len(),
                        encryption_info: None,
                    };
                    let metadata = muxer
                        .create_media_segment_metadata(&[sample])
                        .expect("メディアセグメントを組み立てられること");
                    media.extend_from_slice(&metadata);
                    media.extend_from_slice(data);
                    first_sample = false;
                }
            }
            let init = muxer
                .init_segment_bytes()
                .expect("初期化セグメントを組み立てられること");
            let mut file_bytes = init;
            file_bytes.extend_from_slice(&media);
            std::fs::write(path, &file_bytes).expect("音声 CMAF ファイルを書き込めること");
            file_bytes
        }

        /// `--input-cmaf-audio` で音声の LOCMAF Object が配信されること
        ///
        /// draft-einarsson-moq-locmaf-02 §3: 1 MOQT group = 1 CMAF segment、1 MOQT Object =
        /// 1 CMAF chunk であり、group の全 Object を単一の subgroup (Subgroup ID 0) に載せる。
        /// §7.1: group の最初の moof を持つ Object は full header、以降は delta header である。
        /// LOCMAF の Object payload は genBox / locmafHeader / mdat だけであり、Properties を
        /// 運ばない。音声だけを配信するため、映像の PUBLISH も映像キャプチャも行わない。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_audio_input_publishes_locmaf_audio_objects() {
            run_with_timeout(async {
                /// 入力のタイムスケール (48 kHz)
                const AUDIO_TIMESCALE: u32 = 48_000;
                /// 1 sample の尺 (Opus の 20 ms)
                const AUDIO_SAMPLE_DURATION: u32 = 960;

                let fixture = TempMp4::new("cmaf-audio");
                write_cmaf_audio_fixture(fixture.path());
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 CMAF のパスが UTF-8 であること");
                let config = peer_config_for_url(&url, &["--input-cmaf-audio", fixture_path]);
                // 音声だけを配信し、映像キャプチャと映像エンコーダを開かず、datagram も使わない
                assert!(!config.video_enabled, "音声だけを配信すること");
                assert!(config.audio_enabled, "音声トラックを広告すること");
                assert!(!config.audio_datagram, "LOCMAF の音声は subgroup 配送であること");
                let namespace = config.namespace.clone();

                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                // 映像を配信しないため、PUBLISH は audio と catalog の 2 本になる
                let request_ids = accept_initial_publishes(
                    &mut peer,
                    &[b"audio".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                assert!(
                    !request_ids.contains_key(b"video".as_slice()),
                    "映像の PUBLISH を発行しないこと"
                );

                // catalog が LOCMAF の音声 track の signaling を持つこと
                let mut catalog = None;
                let (group_id, subgroup_id, objects) = loop {
                    let (track_alias, group_id, subgroup_id, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    match track_alias {
                        CATALOG_TRACK_ALIAS => {
                            assert_eq!(objects.len(), 1, "catalog は 1 Object であること");
                            catalog = Some(objects[0].1.clone());
                        }
                        AUDIO_TRACK_ALIAS => break (group_id, subgroup_id, objects),
                        other => panic!("配信していない track alias の stream が届いた: {other}"),
                    }
                };
                let catalog = catalog.expect("catalog の Object を受信できること");
                let text = String::from_utf8(catalog).expect("catalog は UTF-8 の JSON であること");
                assert!(
                    text.contains(r#""packaging":"locmaf""#),
                    "catalog の packaging が locmaf であること: {text}"
                );
                assert!(
                    text.contains(r#""packagingMetadata":"version=0.4""#),
                    "catalog の packagingMetadata が version=0.4 であること: {text}"
                );
                assert!(
                    text.contains(r#""type":"inline""#),
                    "CMAF Header が inline の initDataList entry で運ばれること: {text}"
                );
                assert!(
                    text.contains(r#""codec":"opus""#),
                    "audio の codec が sample entry から決まること: {text}"
                );
                assert!(
                    text.contains(r#""samplerate":48000"#),
                    "sample entry の samplerate が載ること: {text}"
                );
                assert!(
                    text.contains(r#""channelConfig":"1""#),
                    "sample entry の channelcount が載ること: {text}"
                );
                assert!(
                    !text.contains("streamMapping"),
                    "LOCMAF は streamMapping を定義しないこと: {text}"
                );
                assert!(
                    !text.contains("object-property"),
                    "Audio Config を Object property で送らないこと: {text}"
                );

                // 1 group = 1 CMAF segment の 2 chunk が、Subgroup 0 に Object ID 0 から順に載る
                assert_eq!(
                    subgroup_id,
                    Some(0),
                    "LOCMAF の group は単一の Subgroup 0 に載せること"
                );
                assert_eq!(
                    objects.len(),
                    2,
                    "1 segment の 2 chunk が 2 Object として届くこと: group_id={group_id}"
                );
                for (index, (object, payload)) in objects.iter().enumerate() {
                    assert_eq!(
                        object.object_id, index as u64,
                        "Object ID が group 内で 0 から 1 ずつ増えること"
                    );
                    assert!(
                        object.properties_bytes.is_none(),
                        "LOCMAF の Object は Properties を載せないこと"
                    );
                    let decoded =
                        LocmafObject::decode(payload).expect("LOCMAF Object をデコードできること");
                    let expected_kind = if index == 0 {
                        LocmafHeaderKind::Full
                    } else {
                        LocmafHeaderKind::Delta
                    };
                    assert_eq!(
                        decoded.header_kind(),
                        Some(expected_kind),
                        "group の最初は full header、以降は delta header であること"
                    );
                }

                // 2 番目の segment (group) の先頭 Object が full header に戻ること
                let second_group = loop {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias == AUDIO_TRACK_ALIAS {
                        break (group_id, objects);
                    }
                };
                assert_eq!(
                    second_group.1.len(),
                    2,
                    "2 番目の segment の 2 chunk が 2 Object として届くこと: group_id={}",
                    second_group.0
                );
                let decoded = LocmafObject::decode(&second_group.1[0].1)
                    .expect("2 番目の group の Object をデコードできること");
                assert_eq!(
                    decoded.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "segment が変わったら先頭 Object は full header に戻ること"
                );

                // 受信 SUBSCRIBE の購読者にも PUBLISH と同じ bytes を送ること
                //
                // draft-ietf-moq-transport-23 §3.1: publisher は一致する購読ごとに Object を
                // 1 回送る。同じ Location の payload を経路ごとに組み立て直すと、同じ Object の
                // bytes が変わり Malformed 条件に触れるため、同じ payload を共有する。
                let subscribe_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                wait_for(peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                    request_id: subscribe_request_id,
                    track_namespace: namespace.clone(),
                    track_name: AUDIO_TRACK_NAME.as_bytes().to_vec(),
                    parameters: MessageParameters::new(),
                })))
                .await
                .expect("SUBSCRIBE を送信できること");
                expect_subscribe_ok(
                    wait_for(peer.recv_response(subscribe_request_id))
                        .await
                        .expect("SUBSCRIBE_OK を読めること"),
                );

                let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut matched = None;
                while matched.is_none() {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias == CATALOG_TRACK_ALIAS {
                        continue;
                    }
                    let payloads: Vec<Vec<u8>> = objects
                        .iter()
                        .map(|(_, payload)| payload.clone())
                        .collect();
                    if track_alias == AUDIO_TRACK_ALIAS {
                        publish_groups.insert(group_id, payloads);
                    } else {
                        assert_eq!(
                            payloads.len(),
                            2,
                            "受信 SUBSCRIBE は group 単位の writer で同じ group の全 Object を 1 本の \
                             subgroup stream に載せること: group={group_id}"
                        );
                        peer_groups.insert(group_id, payloads);
                    }
                    matched = publish_groups.iter().find_map(|(group_id, publish_payloads)| {
                        peer_groups
                            .get(group_id)
                            .map(|peer_payloads| (*group_id, publish_payloads.clone(), peer_payloads.clone()))
                    });
                }
                let (matched_group_id, publish_payloads, peer_payloads) =
                    matched.expect("同じ group の PUBLISH と購読の stream が揃うこと");
                assert_eq!(
                    publish_payloads, peer_payloads,
                    "受信 SUBSCRIBE と PUBLISH で同じ Location の bytes が一致すること: group={matched_group_id}"
                );

                // media_cache (FETCH 応答) でも同じ bytes を返し、Properties を載せないこと
                //
                // draft-einarsson-moq-locmaf-02 §7: LOCMAF の Object は Properties を運ばない。
                // FETCH 応答は保持した Object の `has_properties` に従う。
                let first_group_id = matched_group_id.min(
                    *publish_groups
                        .keys()
                        .min()
                        .expect("PUBLISH の group があること"),
                );
                let first_group_payloads = publish_groups
                    .get(&first_group_id)
                    .expect("FETCH に使う group の payload があること")
                    .clone();
                let fetch_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
                    request_id: fetch_request_id,
                    track_namespace: namespace.clone(),
                    track_name: AUDIO_TRACK_NAME.as_bytes().to_vec(),
                    parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: first_group_id,
                            object_id: 0,
                        },
                        // 対象 group の 2 chunk 分 (Object ID 0 から 1 まで) を要求する
                        end_group_delta: 0,
                        end_object: 1,
                    }),
                })))
                .await
                .expect("FETCH を送信できること");
                expect_request_ok(
                    wait_for(peer.recv_response(fetch_request_id))
                        .await
                        .expect("FETCH_OK を読めること"),
                );
                // 配信中の audio / catalog の Subgroup stream も届くため、FETCH 応答の
                // stream (先頭が FETCH_HEADER の type) が見つかるまで読み飛ばす
                let mut fetch_stream = None;
                for _ in 0..32 {
                    let bytes = wait_for(peer.recv_uni_data_stream())
                        .await
                        .expect("uni stream を読めること");
                    if bytes.first() == Some(&0x05) {
                        fetch_stream = Some(bytes);
                        break;
                    }
                }
                let entries = decode_fetch_stream(
                    &fetch_stream.expect("FETCH 応答 stream が届くこと"),
                    fetch_request_id,
                );
                let mut fetched = Vec::new();
                for (entry, payload) in &entries {
                    match entry {
                        DecodedFetchEntry::Object(object) => {
                            assert_eq!(
                                (object.group_id, object.object_id),
                                (first_group_id, fetched.len() as u64),
                                "保持した Object が Location の順に並ぶこと"
                            );
                            assert!(
                                object.properties_bytes.is_none(),
                                "FETCH 応答も Properties を載せないこと"
                            );
                            fetched.push(payload.clone());
                        }
                        other => panic!("FETCH 応答に Object 以外の entry が届いた: {other:?}"),
                    }
                }
                assert_eq!(
                    fetched, first_group_payloads,
                    "FETCH 応答が PUBLISH と同じ Location の bytes を返すこと"
                );

                // 音声のタイムスケールと sample の尺が入力のままであること
                let decoded = LocmafObject::decode(&first_group_payloads[0])
                    .expect("LOCMAF Object をデコードできること");
                let mut state = LocmafGroupState::new(
                    LocmafTrackDefaults {
                        track_id: 1,
                        timescale: AUDIO_TIMESCALE,
                        handler_type: *b"soun",
                        has_edit_list: false,
                        trex: LocmafTrexDefaults {
                            default_sample_description_index: 1,
                            default_sample_duration: AUDIO_SAMPLE_DURATION,
                            default_sample_size: 5,
                            default_sample_flags: 0,
                        },
                        tenc: None,
                    },
                );
                let chunk = state
                    .apply(&decoded)
                    .expect("full header を適用できること")
                    .expect("moof を持つ Object であること");
                assert_eq!(
                    chunk.sample_count, 1,
                    "1 chunk = 1 sample であること"
                );
                assert_eq!(
                    chunk.sample_durations,
                    vec![AUDIO_SAMPLE_DURATION],
                    "入力の sample の尺を保つこと"
                );
                // 周回するたびに BMDT が 1 周分 (2 segment × 2 sample) だけ進む
                let loop_duration = u64::from(AUDIO_SAMPLE_DURATION) * 4;
                assert_eq!(
                    chunk.base_media_decode_time % loop_duration,
                    0,
                    "BMDT が入力の sample の尺の倍数であること: {}",
                    chunk.base_media_decode_time
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// ライブ LOCMAF の音声 Group が Object ごとに進まないこと
        ///
        /// draft-einarsson-moq-locmaf-02 §3: LOCMAF の Group の全 Object を単一の Subgroup に
        /// 載せる MUST があり、Group の最初の moof を持つ Object は full LOCMAF chunk で
        /// なければならない。1 sample = 1 Group で送ると 50 本/秒の Subgroup を開閉し、
        /// delta header が一度も使われない。映像を配信しないライブ配信では `--gop-duration`
        /// の時間窓で Group を区切る。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_live_locmaf_audio_keeps_a_window_in_one_subgroup() {
            run_with_timeout(async {
                /// 音声 Group の長さ (ms)。1 sample が 20 ms なので 1 Group に約 10 Object 載る
                const GOP_DURATION_MS: u32 = 200;
                /// 観測する音声 Group の数
                const GROUPS: usize = 4;

                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                // 映像を配信せず、音声だけをライブ LOCMAF で送る
                let config = peer_config_for_url(
                    &url,
                    &[
                        "--fake-capture-device",
                        "--no-video",
                        "--packaging",
                        "locmaf",
                        "--gop-duration",
                        &GOP_DURATION_MS.to_string(),
                    ],
                );
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(
                    &mut peer,
                    &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
                )
                .await;

                // 音声の Group を順に読み、Group ごとの Object 数と header の種類を確かめる
                let mut groups = Vec::new();
                while groups.len() < GROUPS {
                    let (track_alias, group_id, subgroup_id, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias != AUDIO_TRACK_ALIAS {
                        continue;
                    }
                    assert_eq!(
                        subgroup_id,
                        Some(0),
                        "LOCMAF の Group は単一の Subgroup 0 に載せること: group={group_id}"
                    );
                    groups.push((group_id, objects));
                }

                let mut multi_object_groups = 0;
                for (index, (group_id, objects)) in groups.iter().enumerate() {
                    assert!(
                        !objects.is_empty(),
                        "音声の Group は Object を 1 つ以上持つこと: group={group_id}"
                    );
                    // Group の先頭 Object は full header である (§3 / §7.1)
                    let first = LocmafObject::decode(&objects[0].1)
                        .expect("LOCMAF Object をデコードできること");
                    assert_eq!(
                        first.header_kind(),
                        Some(LocmafHeaderKind::Full),
                        "Group の先頭 Object は full header であること: group={group_id}"
                    );
                    if objects.len() > 1 {
                        multi_object_groups += 1;
                        // 2 番目以降は delta header になることが多いが、捕獲時刻が揺れて
                        // BMDT が不連続になった場合は full header で再アンカーする (§12.2)。
                        // どちらも仕様に適合するため、ここでは全 Object がデコードできること
                        // だけを確認し、delta の生成は時刻を制御できる単体テストで固定する
                        for (_, payload) in &objects[1..] {
                            let object = LocmafObject::decode(payload)
                                .expect("LOCMAF Object をデコードできること");
                            assert!(
                                matches!(
                                    object.header_kind(),
                                    Some(LocmafHeaderKind::Full) | Some(LocmafHeaderKind::Delta)
                                ),
                                "2 番目以降は full か delta のどちらかであること: group={group_id}"
                            );
                        }
                    }
                    // Group ID は Group を跨ぐときにだけ進む (§3)
                    if index > 0 {
                        assert!(
                            groups[index - 1].0 < *group_id,
                            "音声の Group ID が単調に増えること: previous={}, current={group_id}",
                            groups[index - 1].0
                        );
                    }
                }
                // 最初の Group はカタログ確定までに保持した sample だけで短いことがある。
                // 残りの Group が複数の Object を 1 本の Subgroup に載せていることを確かめる
                assert!(
                    multi_object_groups >= GROUPS - 1,
                    "音声の Group が Object ごとに進まないこと: multi_object_groups={multi_object_groups}"
                );

                publisher
                    .stop()
                    .await
                    .expect("publisher がエラーなく停止すること");
            })
            .await;
        }

        /// ライブ LOCMAF の音声 Group が映像のキーフレーム境界に揃うこと
        ///
        /// draft-einarsson-moq-locmaf-02 §3: 「Audio MOQT groups typically have the same
        /// duration as the video MOQT groups with which they will be muxed, to enable joint
        /// tune-in.」映像の Group はキーフレームで始まるため、音声の Group も同じ境界で
        /// 進める。音声が Object ごとに Group を進めると、音声の Group 数が映像より桁違いに
        /// 多くなる。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_live_locmaf_audio_groups_follow_the_video_keyframes() {
            run_with_timeout(async {
                /// 観測する Group の数
                const GROUPS: usize = 4;

                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let mut args = TEST_VIDEO_ARGS.to_vec();
                args.extend_from_slice(&["--packaging", "locmaf"]);
                let config = peer_config_for_url(&url, &args);
                assert!(config.video_enabled, "映像を配信すること");
                assert!(config.audio_enabled, "音声を配信すること");
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(
                    &mut peer,
                    &[
                        b"video".as_slice(),
                        AUDIO_TRACK_NAME.as_bytes(),
                        MSF_CATALOG_TRACK_NAME,
                    ],
                )
                .await;

                // 映像と音声の Group を数える
                let mut video_groups = 0;
                let mut audio_groups = 0;
                while video_groups < GROUPS || audio_groups < GROUPS {
                    let (track_alias, _, _, _) = recv_subgroup_with_payloads(&mut peer).await;
                    match track_alias {
                        VIDEO_TRACK_ALIAS => video_groups += 1,
                        AUDIO_TRACK_ALIAS => audio_groups += 1,
                        _ => {}
                    }
                }
                assert!(
                    video_groups >= GROUPS,
                    "映像の Group を {GROUPS} 個観測できること: video_groups={video_groups}"
                );
                assert!(
                    audio_groups >= GROUPS,
                    "音声の Group を {GROUPS} 個観測できること: audio_groups={audio_groups}"
                );
                // Group の開始の位相が音声 Object 1 つ分ずれることがあるため、その分だけ
                // 差を許す。Object ごとに Group を進める実装ではこの差に収まらない
                assert!(
                    video_groups.abs_diff(audio_groups) <= 2,
                    "音声の Group 数が映像と同じ間隔で進むこと: video_groups={video_groups}, audio_groups={audio_groups}"
                );

                publisher
                    .stop()
                    .await
                    .expect("publisher がエラーなく停止すること");
            })
            .await;
        }

        /// `--input-cmaf-audio` の rawBoxes Object の直後は full header に戻ること
        ///
        /// draft-einarsson-moq-locmaf-02 §8.4 / §9.3: moof と mdat の間に box を持つ chunk は
        /// rawBoxes で運び、rawBoxes の Object は in-group の参照状態を捨てる。次の moof を
        /// 持つ Object は full header でなければならない。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_audio_input_sends_raw_boxes_objects() {
            run_with_timeout(async {
                /// 3 chunk (1 chunk = 1 sample) の segment
                const SAMPLE_DATA: &[&[u8]] = &[b"opus0", b"opus1", b"opus2"];
                let fixture = TempMp4::new("cmaf-audio-raw");
                let mut file_bytes =
                    write_cmaf_audio_fixture_with(fixture.path(), SAMPLE_DATA, SAMPLE_DATA.len());
                // group の 2 番目の chunk を rawBoxes にする。group の先頭ではないため、
                // rawBoxes の直後に full header へ戻るかどうかを検証できる
                insert_between_box(&mut file_bytes, 1);
                std::fs::write(fixture.path(), &file_bytes).expect("CMAF を書き込めること");
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 CMAF のパスが UTF-8 であること");
                let config = peer_config_for_url(&url, &["--input-cmaf-audio", fixture_path]);
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(&mut peer, &[b"audio".as_slice(), MSF_CATALOG_TRACK_NAME])
                    .await;

                let (group_id, objects) = loop {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias == AUDIO_TRACK_ALIAS {
                        break (group_id, objects);
                    }
                };
                assert_eq!(
                    objects.len(),
                    3,
                    "1 segment の 3 chunk が 3 Object として届くこと: group_id={group_id}"
                );
                let first = LocmafObject::decode(&objects[0].1)
                    .expect("LOCMAF Object をデコードできること");
                assert_eq!(
                    first.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "group の最初の Object は full header であること"
                );
                let second = LocmafObject::decode(&objects[1].1)
                    .expect("LOCMAF Object をデコードできること");
                assert!(
                    second.header_kind().is_none(),
                    "moof と mdat の間に box を持つ chunk は rawBoxes Object になること"
                );
                let third = LocmafObject::decode(&objects[2].1)
                    .expect("LOCMAF Object をデコードできること");
                assert_eq!(
                    third.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "rawBoxes の直後の Object は full header であること"
                );
                publisher
                    .stop()
                    .await
                    .expect("publisher がエラーなく停止すること");
            })
            .await;
        }

        /// BMDT が導出値と合わない音声 chunk が full header で送られること
        ///
        /// draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
        /// sample duration の合計から導出される。ずれた chunk は full header で出さなければ
        /// ならない。実際の fMP4 の 2 番目の moof の tfdt を進めて、ずれを作る。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_audio_input_sends_a_full_header_after_a_timeline_jump() {
            run_with_timeout(async {
                /// 1 sample の尺 (Opus の 20 ms)
                const AUDIO_SAMPLE_DURATION: u32 = 960;

                let fixture = TempMp4::new("cmaf-audio-jump");
                let mut file_bytes =
                    write_cmaf_audio_fixture_with(fixture.path(), &[b"opus0", b"opus1"], 2);
                // 2 番目の chunk の tfdt を 1 sample 分余計に進める。前の chunk の尺から
                // 導出される BMDT (960) と合わなくなる
                set_moof_tfdt(&mut file_bytes, 1, u64::from(AUDIO_SAMPLE_DURATION) * 3);
                std::fs::write(fixture.path(), &file_bytes).expect("CMAF を書き込めること");
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 CMAF のパスが UTF-8 であること");
                let config = peer_config_for_url(&url, &["--input-cmaf-audio", fixture_path]);
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(&mut peer, &[b"audio".as_slice(), MSF_CATALOG_TRACK_NAME])
                    .await;

                let objects = loop {
                    let (track_alias, _, _, objects) = recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias == AUDIO_TRACK_ALIAS {
                        break objects;
                    }
                };
                assert_eq!(
                    objects.len(),
                    2,
                    "segment の 2 chunk が 2 Object として届くこと"
                );
                let first = LocmafObject::decode(&objects[0].1)
                    .expect("LOCMAF Object をデコードできること");
                assert_eq!(
                    first.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "group の最初の Object は full header であること"
                );
                let second = LocmafObject::decode(&objects[1].1)
                    .expect("LOCMAF Object をデコードできること");
                assert_eq!(
                    second.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "BMDT がずれた chunk は full header で送ること"
                );
                publisher
                    .stop()
                    .await
                    .expect("publisher がエラーなく停止すること");
            })
            .await;
        }

        /// 指定した番号の moof の tfdt を書き換える
        ///
        /// `Fmp4SegmentMuxer` は version 0 (32 bit) の tfdt を書き出すため、同じ幅のまま値を
        /// 書き換えれば moof のサイズは変わらない。`timescale` は値を 32 bit に収めるための
        /// 上限計算に使う。
        fn set_moof_tfdt(file: &mut [u8], moof_index: usize, value: u64) {
            /// moof の FourCC
            const MOOF: &[u8; 4] = b"moof";
            let position = file
                .windows(MOOF.len())
                .enumerate()
                .filter(|(_, window)| *window == MOOF)
                .nth(moof_index)
                .map(|(position, _)| position)
                .expect("fixture に指定した番号の moof があること");
            let start = position - 4;
            let size = u32::from_be_bytes(
                file[start..position]
                    .try_into()
                    .expect("moof のサイズフィールド"),
            ) as usize;
            let end = start + size;
            let (mut moof, _) = shiguredo_mp4::boxes::MoofBox::decode(&file[start..end])
                .expect("moof をデコードできること");
            let tfdt = moof.traf_boxes[0]
                .tfdt_box
                .as_mut()
                .expect("moof が tfdt を持つこと");
            assert_eq!(
                tfdt.version, 0,
                "muxer は version 0 の tfdt を書き出すこと (幅が変わらないこと)"
            );
            assert!(
                value < u64::from(u32::MAX),
                "32 bit の tfdt に収まる値であること: {value}"
            );
            tfdt.base_media_decode_time = value;
            let bytes = moof.encode_to_vec().expect("moof をエンコードできること");
            assert_eq!(
                bytes.len(),
                size,
                "tfdt の書き換えで moof のサイズが変わらないこと"
            );
            file[start..end].copy_from_slice(&bytes);
        }

        /// 映像が平文で音声だけ保護されている場合、`--drm-cert-url` を無視した警告を出すこと
        ///
        /// `--drm-cert-url` は映像 track にだけ適用する。映像が保護されていない以上、
        /// 証明書 URL を使う先が無いため、音声が保護されていても警告する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn cert_url_on_a_plain_video_track_warns_once() {
            let _guard = DRM_LOG_LOCK.lock().await;
            let mut logs = subscribe_run_logs();
            let video_fixture = TempMp4::new("cmaf-cert-plain-video");
            write_cmaf_fixture(video_fixture.path());
            let audio_fixture = TempMp4::new("cmaf-cert-protected-audio");
            write_protected_cmaf_audio_fixture(audio_fixture.path());
            let video_path = video_fixture
                .path()
                .to_str()
                .expect("一時映像 CMAF のパスが UTF-8 であること");
            let audio_path = audio_fixture
                .path()
                .to_str()
                .expect("一時音声 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                video_path,
                "--input-cmaf-audio",
                audio_path,
                "--drm-cert-url",
                "https://example.com/fairplay/cert",
            ]);
            prepare_inputs(&mut config).expect("入力を準備できること");
            wait_for_log(&mut logs, "Ignoring --drm-cert-url").await;
        }

        /// 保護された映像と平文の音声を併用したときは DRM の警告を出さないこと
        ///
        /// DRM のオプションは保護された track に使われる。片方でも保護されていれば
        /// 「保護されていないので無視した」と伝えるのは誤りである
        /// (draft-ietf-moq-cmsf-01 §4.1.2 は保護されていない track に refID を載せない)。
        #[test]
        fn drm_options_with_a_protected_track_do_not_warn() {
            let video_fixture = TempMp4::new("cmaf-drm-protected-video");
            write_protected_cmaf_fixture(video_fixture.path());
            let audio_fixture = TempMp4::new("cmaf-drm-plain-audio");
            write_cmaf_audio_fixture(audio_fixture.path());
            let video_path = video_fixture
                .path()
                .to_str()
                .expect("一時映像 CMAF のパスが UTF-8 であること");
            let audio_path = audio_fixture
                .path()
                .to_str()
                .expect("一時音声 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                video_path,
                "--input-cmaf-audio",
                audio_path,
                "--drm-system",
                "widevine",
            ]);
            let logs = capture_sync_logs(|| {
                prepare_inputs(&mut config).expect("入力を準備できること");
            });
            // 保護された映像があるため、オプションを無視したという警告は出ない
            assert!(
                !logs.iter().any(|message| message.contains("not protected")),
                "保護された track があるときは無視した警告を出さないこと: {logs:?}"
            );
        }

        /// 保護されていない入力に DRM オプションを指定すると警告が 1 回だけ出ること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.2 (Content Protection Reference IDs): 暗号化されて
        /// いない track に `contentProtectionRefIDs` を載せてはならない。オプションは無視し、
        /// そのことを 1 回だけ英語で知らせる (映像と音声で二重に警告しない)。
        #[test]
        fn drm_options_on_a_plain_cmaf_input_warn_once() {
            let fixture = TempMp4::new("cmaf-drm-plain");
            write_cmaf_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                fixture_path,
                "--drm-system",
                "clearkey",
                "--drm-la-url",
                "https://example.com/license",
            ]);
            let logs = capture_sync_logs(|| {
                prepare_inputs(&mut config).expect("入力を準備できること");
            });
            let warnings = logs
                .iter()
                .filter(|message| message.contains("not protected"))
                .count();
            assert_eq!(warnings, 1, "警告は 1 回だけ出ること: {logs:?}");
        }

        /// 保護されていない入力に `--drm-cert-url` だけを指定しても警告が 1 回だけ出ること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.2 (Content Protection Reference IDs): 暗号化されて
        /// いない track に `contentProtectionRefIDs` を載せてはならない。FairPlay の
        /// 証明書 URL だけを指定した場合も entry を作らず、1 回だけ英語で知らせる。
        #[test]
        fn cert_url_on_a_plain_cmaf_input_warns_once() {
            let fixture = TempMp4::new("cmaf-cert-plain-log");
            write_cmaf_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config = peer_config(&[
                "--input-cmaf",
                fixture_path,
                "--drm-cert-url",
                "https://example.com/fairplay/cert",
            ]);
            let logs = capture_sync_logs(|| {
                prepare_inputs(&mut config).expect("入力を準備できること");
            });
            let warnings = logs
                .iter()
                .filter(|message| message.contains("not protected"))
                .count();
            assert_eq!(warnings, 1, "警告は 1 回だけ出ること: {logs:?}");
        }

        /// CMAF 音声の入力では音声エンコーダを作らないこと
        ///
        /// 音声は入力の sample をそのまま運ぶため、エンコーダもフレーム単位の設定も要らない。
        /// (draft-einarsson-moq-locmaf-02 §6 の CMAF Header をそのまま使う)
        #[test]
        fn cmaf_audio_input_does_not_build_an_audio_encoder() {
            let fixture = TempMp4::new("cmaf-audio-encoder");
            write_cmaf_audio_fixture(fixture.path());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let config = peer_config(&["--input-cmaf-audio", fixture_path]);
            let inputs = PreparedInputs {
                mp4_reader: None,
                reencode_reader: None,
                cmaf_reader: None,
                cmaf_audio_reader: Some(
                    CmafAudioReader::open(fixture.path(), DrmOptions::default())
                        .expect("音声の CMAF を開けること"),
                ),
            };
            let audio =
                prepare_audio_encoder(&config, &inputs).expect("音声の入力を準備できること");
            assert!(
                audio.encoder.is_none(),
                "CMAF 音声の入力では音声エンコーダを作らないこと"
            );
            assert!(
                audio.samples_per_frame.is_none(),
                "CMAF 音声の入力ではフレーム単位の設定を作らないこと"
            );
        }

        /// `--input-cmaf-audio` で無視されるオプションが警告されること
        ///
        /// 入力から決まるオプションは黙って捨てず、英語の警告ログで知らせる。音声だけを
        /// 配信するときの映像エンコーダ向けオプションも同じ扱いにする。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn cmaf_audio_ignored_options_are_warned() {
            let mut run_logs = subscribe_run_logs();
            let args = [
                "--url",
                "moqt://127.0.0.1:4443",
                "--namespace",
                "moq-example",
                "--input-cmaf-audio",
                "audio.mp4",
                "--audio-subgroup",
                "--audio-bitrate",
                "96",
                "--audio-device-id",
                "device",
                "--audio-redundancy",
                "2",
                "--datagram-max-size",
                "1200",
                "--device-id",
                "camera",
                "--fake-capture-device",
                "--video-codec",
                "h264",
                "--width",
                "640",
                "--height",
                "480",
                "--fps",
                "60",
                "--bitrate",
                "5000",
                "--gop-duration",
                "1000",
            ];
            let config = crate::cli::parse_args(&args)
                .expect("オプションの解析に成功すること")
                .expect("設定が返ること");
            assert!(!config.video_enabled, "映像トラックは配信しないこと");

            for needle in [
                "--audio-bitrate is ignored when --input-cmaf-audio is set",
                "--audio-device-id is ignored when --input-cmaf-audio is set",
                "--audio-redundancy is ignored when --input-cmaf-audio is set",
                "--datagram-max-size is ignored when --input-cmaf-audio is set",
                "--device-id is ignored when --input-cmaf-audio is set",
                "--fake-capture-device is ignored when --input-cmaf-audio is set",
                "--video-codec is ignored when only --input-cmaf-audio is set",
                "--width / --height / --fps are ignored when only --input-cmaf-audio is set",
                "--bitrate is ignored when only --input-cmaf-audio is set",
                "--gop-duration is ignored when only --input-cmaf-audio is set",
            ] {
                wait_for_log(&mut run_logs, needle).await;
            }
        }

        /// `--packaging cmaf` で datagram 専用のオプションが警告されて無視されること
        ///
        /// cmaf の音声は `--audio-subgroup` の指定が無くても Subgroup 0 で送る
        /// (draft-ietf-moq-msf-02 §6)。datagram の上限と冗長化は意味を持たないため、
        /// 黙って捨てずに英語の警告ログで知らせる。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn cmaf_ignored_datagram_options_are_warned() {
            let mut run_logs = subscribe_run_logs();
            let config = crate::cli::parse_args(&[
                "--url",
                "moqt://127.0.0.1:4443",
                "--namespace",
                "moq-example",
                "--packaging",
                "cmaf",
                "--datagram-max-size",
                "1200",
                "--audio-redundancy",
                "2",
            ])
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
            assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
            assert!(
                !config.audio_datagram,
                "cmaf の音声は datagram 配送にしないこと"
            );

            for needle in [
                "--datagram-max-size is ignored because the audio track is not sent as datagrams",
                "--audio-redundancy is ignored because the audio track is not sent as datagrams",
            ] {
                wait_for_log(&mut run_logs, needle).await;
            }
        }

        /// 映像と音声の fMP4 の先頭 tfdt の差が 1 秒以上なら警告すること
        ///
        /// `--input-cmaf` と `--input-cmaf-audio` は別ファイルであり、同じ時間原点 (先頭
        /// tfdt) と同じ timescale を持ち、同じ周回長で先頭へ戻ることを前提にする。満たさない
        /// 入力の A/V 同期は保証しないため、入力の責任で揃えることを促す警告を出す。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn prepare_inputs_warns_when_the_av_origins_differ() {
            /// 1 秒を 48 kHz の timescale で表した値
            const ONE_SECOND: u64 = 48_000;

            let video_fixture = TempMp4::new("cmaf-av-video");
            write_cmaf_fixture(video_fixture.path());
            let audio_fixture = TempMp4::new("cmaf-av-audio");
            // sample を 1 つだけにして、先頭 tfdt を進めても時刻が単調のままにする
            let mut audio_bytes =
                write_cmaf_audio_fixture_with(audio_fixture.path(), &[b"opus0"], 1);
            // 音声の先頭 tfdt を 1 秒進め、映像 (tfdt = 0) との差を作る
            set_moof_tfdt(&mut audio_bytes, 0, ONE_SECOND);
            std::fs::write(audio_fixture.path(), &audio_bytes).expect("音声 CMAF を書き込めること");

            let video_path = video_fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let audio_path = audio_fixture
                .path()
                .to_str()
                .expect("一時 CMAF のパスが UTF-8 であること");
            let mut config =
                peer_config(&["--input-cmaf", video_path, "--input-cmaf-audio", audio_path]);

            // 警告は `prepare_inputs` が入力の検証時点で出す。購読は run の起動前に作る
            let mut run_logs = subscribe_run_logs();
            let inputs = prepare_inputs(&mut config).expect("入力ソースを開けること");
            assert!(
                inputs.cmaf_reader.is_some() && inputs.cmaf_audio_reader.is_some(),
                "映像と音声の両方のリーダーを開くこと"
            );
            assert!(
                config.video_enabled && config.audio_enabled,
                "映像と音声の両方を配信すること"
            );
            wait_for_log(&mut run_logs, "A/V sync is not guaranteed").await;
        }

        /// `run` を `--input-cmaf` で起動し、LOCMAF packaging の Object が配信されること
        ///
        /// draft-einarsson-moq-locmaf-02 §3: 1 MOQT group = 1 CMAF segment、1 MOQT Object =
        /// 1 CMAF chunk であり、group の全 Object を単一の subgroup (Subgroup ID 0) に載せる。
        /// §7.1: group の最初の moof を持つ Object は full header、以降は delta header である。
        /// LOCMAF の Object payload は genBox / locmafHeader / mdat だけであり、Properties を
        /// 運ばない。catalog は LOCMAF の catalog signaling を持つ。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_input_publishes_locmaf_objects() {
            run_with_timeout(async {
                /// 入力のタイムスケール (90 kHz)
                const TIMESCALE: u32 = 90_000;
                /// 1 chunk 分の sample データ (fixture と同じ並び)
                const SAMPLE_DATA: &[&[u8]] = &[b"key0", b"delta0", b"key1", b"delta1"];

                let fixture = TempMp4::new("cmaf");
                let file_bytes = write_cmaf_fixture(fixture.path());
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 CMAF のパスが UTF-8 であること");
                let config = peer_config_for_url(&url, &["--input-cmaf", fixture_path]);
                assert!(!config.audio_enabled, "CMAF 入力は音声を配信しないこと");
                let namespace = config.namespace.clone();

                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                // 音声を配信しないため、PUBLISH は video と catalog の 2 本になる
                accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                    .await;

                let mut catalog = None;
                let (group_id, subgroup_id, objects) = loop {
                    let (track_alias, group_id, subgroup_id, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    match track_alias {
                        CATALOG_TRACK_ALIAS => {
                            assert_eq!(objects.len(), 1, "catalog は 1 Object であること");
                            catalog = Some(objects[0].1.clone());
                        }
                        VIDEO_TRACK_ALIAS => break (group_id, subgroup_id, objects),
                        other => panic!("配信していない track alias の stream が届いた: {other}"),
                    }
                };

                // catalog が LOCMAF の signaling を持つこと
                let catalog = catalog.expect("catalog の Object を受信できること");
                let text = String::from_utf8(catalog).expect("catalog は UTF-8 の JSON であること");
                assert!(
                    text.contains(r#""packaging":"locmaf""#),
                    "catalog の packaging が locmaf であること: {text}"
                );
                assert!(
                    text.contains(r#""packagingMetadata":"version=0.4""#),
                    "catalog の packagingMetadata が version=0.4 であること: {text}"
                );
                assert!(
                    text.contains(r#""type":"inline""#),
                    "CMAF Header が inline の initDataList entry で運ばれること: {text}"
                );
                assert!(
                    !text.contains("streamMapping"),
                    "LOCMAF は streamMapping を定義しないこと: {text}"
                );

                // 1 group = 1 CMAF segment の 2 chunk が、Subgroup 0 に Object ID 0 から順に載る
                assert_eq!(
                    subgroup_id,
                    Some(0),
                    "LOCMAF の group は単一の Subgroup 0 に載せること"
                );
                assert_eq!(
                    objects.len(),
                    2,
                    "1 segment の 2 chunk が 2 Object として届くこと: group_id={group_id}"
                );
                for (index, (object, payload)) in objects.iter().enumerate() {
                    assert_eq!(
                        object.object_id, index as u64,
                        "Object ID が group 内で 0 から 1 ずつ増えること"
                    );
                    assert!(
                        object.properties_bytes.is_none(),
                        "LOCMAF の Object は Properties を載せないこと"
                    );
                    let decoded =
                        LocmafObject::decode(payload).expect("LOCMAF Object をデコードできること");
                    let expected_kind = if index == 0 {
                        LocmafHeaderKind::Full
                    } else {
                        LocmafHeaderKind::Delta
                    };
                    assert_eq!(
                        decoded.header_kind(),
                        Some(expected_kind),
                        "group の最初は full header、以降は delta header であること"
                    );
                }

                // 2 番目の segment (group) の先頭 Object が full header に戻ること
                // (segment の境界で参照状態を捨てる実配管の検証)
                let second_group = loop {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias == VIDEO_TRACK_ALIAS {
                        break (group_id, objects);
                    }
                };
                assert_eq!(
                    second_group.1.len(),
                    2,
                    "2 番目の segment の 2 chunk が 2 Object として届くこと: group_id={}",
                    second_group.0
                );
                let decoded = LocmafObject::decode(&second_group.1[0].1)
                    .expect("2 番目の group の Object をデコードできること");
                assert_eq!(
                    decoded.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "segment が変わったら先頭 Object は full header に戻ること"
                );
                let decoded = LocmafObject::decode(&second_group.1[1].1)
                    .expect("2 番目の group の Object をデコードできること");
                assert_eq!(
                    decoded.header_kind(),
                    Some(LocmafHeaderKind::Delta),
                    "同じ segment の 2 番目の Object は delta header であること"
                );

                // 受信 SUBSCRIBE の購読者にも PUBLISH と同じ bytes を送ること
                //
                // draft-ietf-moq-transport-23 §3.1: publisher は一致する購読ごとに Object を
                // 1 回送る。同じ Location の payload を経路ごとに組み立て直すと、同じ Object の
                // bytes が変わり Malformed 条件に触れるため、同じ payload を共有する。
                let subscribe_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                wait_for(peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                    request_id: subscribe_request_id,
                    track_namespace: namespace.clone(),
                    track_name: b"video".to_vec(),
                    parameters: MessageParameters::new(),
                })))
                .await
                .expect("SUBSCRIBE を送信できること");
                expect_subscribe_ok(
                    wait_for(peer.recv_response(subscribe_request_id))
                        .await
                        .expect("SUBSCRIBE_OK を読めること"),
                );

                let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
                let mut matched = None;
                while matched.is_none() {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias == CATALOG_TRACK_ALIAS {
                        continue;
                    }
                    let payloads: Vec<Vec<u8>> = objects
                        .iter()
                        .map(|(_, payload)| payload.clone())
                        .collect();
                    if track_alias == VIDEO_TRACK_ALIAS {
                        publish_groups.insert(group_id, payloads);
                    } else {
                        peer_groups.insert(group_id, payloads);
                    }
                    matched = publish_groups.iter().find_map(|(group_id, publish_payloads)| {
                        peer_groups.get(group_id).map(|peer_payloads| {
                            (
                                *group_id,
                                publish_payloads.clone(),
                                peer_payloads.clone(),
                            )
                        })
                    });
                }
                let (matched_group_id, publish_payloads, peer_payloads) =
                    matched.expect("同じ group の PUBLISH と購読の stream が揃うこと");
                assert_eq!(
                    publish_payloads, peer_payloads,
                    "PUBLISH と受信 SUBSCRIBE の購読で同じ bytes を送ること: group_id={matched_group_id}"
                );

                // FETCH 応答でも PUBLISH と同じ bytes を返すこと
                //
                // draft-ietf-moq-transport-23 §11.4 (Fetch): FETCH の応答は保持している
                // Object の payload をそのまま運ぶ。Properties を持たない LOCMAF の Object は
                // Properties Length も載せない。
                let fetch_request_id = peer
                    .next_request_id()
                    .expect("peer 側の Request ID を採番できること");
                let end_object = u64::try_from(publish_payloads.len() - 1)
                    .expect("group の Object 数が u64 に収まること");
                wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
                    request_id: fetch_request_id,
                    track_namespace: namespace.clone(),
                    track_name: b"video".to_vec(),
                    parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: matched_group_id,
                            object_id: 0,
                        },
                        end_group_delta: 0,
                        end_object,
                    }),
                })))
                .await
                .expect("FETCH を送信できること");
                expect_request_ok(
                    wait_for(peer.recv_response(fetch_request_id))
                        .await
                        .expect("FETCH_OK を読めること"),
                );
                // 配信中の映像 stream が混ざり得るため、FETCH 応答の Request ID が一致する
                // stream を見つけるまで読み進める
                let mut fetched = None;
                for _ in 0..16 {
                    let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                        .await
                        .expect("FETCH 応答 stream を読めること");
                    if end != RequestStreamEnd::Fin {
                        continue;
                    }
                    if let Some(entries) = match_fetch_stream(&bytes, fetch_request_id) {
                        fetched = Some(entries);
                        break;
                    }
                }
                let entries = fetched.expect("FETCH 応答を受け取れること");
                let fetched_payloads: Vec<Vec<u8>> = entries
                    .iter()
                    .map(|(entry, payload)| match entry {
                        DecodedFetchEntry::Object(object) => {
                            assert!(
                                object.properties_bytes.is_none(),
                                "LOCMAF の Object は FETCH 応答でも Properties を載せないこと"
                            );
                            payload.clone()
                        }
                        other => panic!("FETCH 応答は Object だけであること: {other:?}"),
                    })
                    .collect();
                assert_eq!(
                    fetched_payloads, publish_payloads,
                    "FETCH 応答が PUBLISH と同じ bytes を返すこと: group_id={matched_group_id}"
                );

                // 再構成した sample が入力の sample と一致すること
                let init_end = {
                    let ftyp_size =
                        u32::from_be_bytes(file_bytes[..4].try_into().expect("ftyp の size"))
                            as usize;
                    let moov_size = u32::from_be_bytes(
                        file_bytes[ftyp_size..ftyp_size + 4]
                            .try_into()
                            .expect("moov の size"),
                    ) as usize;
                    ftyp_size + moov_size
                };
                let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
                demuxer
                    .handle_init_segment(&file_bytes[..init_end])
                    .expect("CMAF Header を demuxer に渡せること");
                let defaults = LocmafTrackDefaults {
                    track_id: 1,
                    timescale: TIMESCALE,
                    handler_type: *b"vide",
                    has_edit_list: false,
                    trex: LocmafTrexDefaults {
                        default_sample_description_index: 1,
                        default_sample_duration: 0,
                        default_sample_size: 0,
                        default_sample_flags: 0,
                    },
                    tenc: None,
                };
                let mut state = LocmafGroupState::new(defaults.clone());
                for (index, (_, payload)) in objects.iter().enumerate() {
                    let decoded =
                        LocmafObject::decode(payload).expect("LOCMAF Object をデコードできること");
                    let chunk = state
                        .apply(&decoded)
                        .expect("Object を参照状態へ適用できること")
                        .expect("moof を持つ Object であること");
                    let bytes = chunk
                        .reconstruct(&defaults)
                        .expect("CMAF chunk を再構成できること");
                    let samples = demuxer
                        .handle_media_segment(&bytes)
                        .expect("再構成した chunk を demux できること");
                    assert_eq!(samples.len(), 1, "1 chunk = 1 sample であること");
                    let sample = &samples[0];
                    let offset = sample.data_offset as usize;
                    assert_eq!(
                        &bytes[offset..offset + sample.data_size],
                        SAMPLE_DATA[index],
                        "入力の sample データが再構成できること"
                    );
                }

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// moof と mdat の間の box を持つ chunk が rawBoxes Object として届き、
        /// その直後の Object が full header に戻ること
        ///
        /// draft-einarsson-moq-locmaf-02 §8.4: moof と mdat の間に box がある CMAF chunk は、
        /// box を移さずに rawBoxes Object として運ぶ。§9.3: rawBoxes は in-group の参照状態を
        /// 捨てるため、次の moof を持つ Object は full header になる。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_cmaf_input_sends_raw_boxes_objects() {
            run_with_timeout(async {
                /// 3 chunk (1 chunk = 1 sample) の segment
                const SAMPLE_DATA: &[&[u8]] = &[b"key0", b"delta0", b"key1"];
                let fixture = TempMp4::new("cmaf-raw");
                let mut file_bytes =
                    write_cmaf_fixture_with(fixture.path(), SAMPLE_DATA, SAMPLE_DATA.len());
                // group の 2 番目の chunk を rawBoxes にする。group の先頭ではないため、
                // rawBoxes の直後に full header へ戻るかどうかを検証できる
                insert_between_box(&mut file_bytes, 1);
                std::fs::write(fixture.path(), &file_bytes).expect("CMAF を書き込めること");
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let fixture_path = fixture
                    .path()
                    .to_str()
                    .expect("一時 CMAF のパスが UTF-8 であること");
                let config = peer_config_for_url(&url, &["--input-cmaf", fixture_path]);
                let publisher = RunningPublisher::start(config);
                let mut peer = accept_publisher(&mut server).await;
                accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                    .await;

                let (group_id, objects) = loop {
                    let (track_alias, group_id, _, objects) =
                        recv_subgroup_with_payloads(&mut peer).await;
                    if track_alias == VIDEO_TRACK_ALIAS {
                        break (group_id, objects);
                    }
                };
                assert_eq!(
                    objects.len(),
                    3,
                    "1 segment の 3 chunk が 3 Object として届くこと: group_id={group_id}"
                );
                let first = LocmafObject::decode(&objects[0].1)
                    .expect("LOCMAF Object をデコードできること");
                assert_eq!(
                    first.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "group の最初の Object は full header であること"
                );
                let second = LocmafObject::decode(&objects[1].1)
                    .expect("LOCMAF Object をデコードできること");
                assert!(
                    second.header_kind().is_none(),
                    "moof と mdat の間に box を持つ chunk は rawBoxes Object になること"
                );
                let third = LocmafObject::decode(&objects[2].1)
                    .expect("LOCMAF Object をデコードできること");
                assert_eq!(
                    third.header_kind(),
                    Some(LocmafHeaderKind::Full),
                    "rawBoxes の直後の Object は full header であること"
                );
                publisher
                    .stop()
                    .await
                    .expect("publisher がエラーなく停止すること");
            })
            .await;
        }

        /// request stream GOAWAY の非空 URI が現在の URL と同じとき、現在の session に
        /// PUBLISH が再発行されること
        ///
        /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): URI が現在の session を指す場合、
        /// 当該 request を現在の session で再発行する。旧 request は PUBLISH_DONE で終端する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn request_stream_goaway_republishes_on_the_current_session() {
            run_with_timeout(async {
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let mut args = TEST_VIDEO_ARGS.to_vec();
                args.push("--no-audio");
                let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
                let mut peer = accept_publisher(&mut server).await;
                let mut request_ids = accept_initial_publishes(
                    &mut peer,
                    &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                let catalog_request_id = request_ids
                    .remove(MSF_CATALOG_TRACK_NAME)
                    .expect("カタログの request id があること");

                // 非空 URI が現在の URL と同じ場合の GOAWAY
                wait_for(peer.send_goaway_on_request_stream(
                    catalog_request_id,
                    url.into_bytes(),
                    5_000,
                ))
                .await
                .expect("request stream に GOAWAY を送れること");

                // 同じ session に新しい PUBLISH が届く
                let (new_request_id, publish) = accept_publish(&mut peer).await;
                assert_eq!(
                    publish.track_name,
                    MSF_CATALOG_TRACK_NAME.to_vec(),
                    "カタログの PUBLISH が再発行されること"
                );
                assert_eq!(
                    publish.track_alias, CATALOG_TRACK_ALIAS,
                    "同じ track は同じ Track Alias を使い続けること"
                );
                assert_ne!(
                    new_request_id, catalog_request_id,
                    "再発行された PUBLISH は新しい request id を持つこと"
                );

                // 旧 request は PUBLISH_DONE で終端される
                match wait_for(peer.recv_request_stream_message(catalog_request_id))
                    .await
                    .expect("旧 request stream の後続メッセージを読めること")
                {
                    RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                        assert_eq!(
                            done.status_code, PUBLISH_DONE_GOING_AWAY,
                            "旧 request は GOING_AWAY の PUBLISH_DONE で終端すること"
                        );
                    }
                    other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
                }

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// request stream GOAWAY の非空 URI が別 URL のとき、新しい session に PUBLISH が
        /// 移行し、旧 session の他の track の送信が続くこと
        ///
        /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): 指定 URI の session で当該 request を
        /// 再発行する。移行した track は新 session へ送り、他の track は旧 session へ送り続ける。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn request_stream_goaway_migrates_the_track_and_the_old_session_keeps_streaming() {
            run_with_timeout(async {
                let mut server_a = start_peer_server().await;
                let url_a = format!("moqt://{}", server_a.local_addr());
                let mut server_b = start_peer_server().await;
                let url_b = format!("moqt://{}", server_b.local_addr());
                let mut args = TEST_VIDEO_ARGS.to_vec();
                args.push("--no-audio");
                let publisher = RunningPublisher::start(peer_config_for_url(&url_a, &args));
                let mut peer_a = accept_publisher(&mut server_a).await;
                let mut request_ids = accept_initial_publishes(
                    &mut peer_a,
                    &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                let catalog_request_id = request_ids
                    .remove(MSF_CATALOG_TRACK_NAME)
                    .expect("カタログの request id があること");
                // 移行前の映像 Group を 1 本読み、カタログの Subgroup を読み捨てておく
                let _ = recv_video_subgroup(&mut peer_a).await;

                let migration_started_us = epoch_us_now();
                wait_for(peer_a.send_goaway_on_request_stream(
                    catalog_request_id,
                    url_b.into_bytes(),
                    5_000,
                ))
                .await
                .expect("request stream に GOAWAY を送れること");

                // 新しい session でカタログの PUBLISH が再発行される
                let mut peer_b = accept_publisher(&mut server_b).await;
                let (_, publish) = accept_publish(&mut peer_b).await;
                assert_eq!(
                    publish.track_name,
                    MSF_CATALOG_TRACK_NAME.to_vec(),
                    "新しい session へカタログの PUBLISH が移行すること"
                );
                assert_eq!(
                    publish.track_alias, CATALOG_TRACK_ALIAS,
                    "移行しても同じ Track Alias を使うこと"
                );
                // 新しい session でもカタログの Object が送り直される
                let (catalog_alias, _, catalog_objects) = recv_subgroup(&mut peer_b).await;
                assert_eq!(
                    catalog_alias, CATALOG_TRACK_ALIAS,
                    "新しい session でカタログの Object が届くこと"
                );
                assert_eq!(
                    catalog_objects.len(),
                    1,
                    "カタログの Object は 1 件であること"
                );

                // 旧 session のカタログ request は PUBLISH_DONE で終端される
                match wait_for(peer_a.recv_request_stream_message(catalog_request_id))
                    .await
                    .expect("旧 request stream の後続メッセージを読めること")
                {
                    RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
                    other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
                }

                // 旧 session では映像の配信が続く。移行後に開始した Group の Object の
                // TIMESTAMP が移行開始時刻より後になることまで待つ
                let mut continued = false;
                for _ in 0..6 {
                    let (_, objects) = recv_video_subgroup(&mut peer_a).await;
                    for object in &objects {
                        if object.payload_length > 0
                            && object_timestamp(object) > migration_started_us
                        {
                            continued = true;
                        }
                    }
                    if continued {
                        break;
                    }
                }
                assert!(
                    continued,
                    "移行後も旧 session の映像 Object が送られ続けること"
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// 同一の移行先 URL を指す複数の request が 1 つの新しい session を共有すること
        ///
        /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、request stream 上の GOAWAY を
        /// 受けた側に移行を SHOULD で求める。同じ URI を指す複数の PUBLISH を 1 本の side
        /// session にまとめるのは、それを受けた本 example の設計判断であり、仕様が要求する
        /// ものではない。テストは移行先の接続を 1 本だけ受理し、その 1 本で 2 本の PUBLISH を
        /// 受理できることを確認する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn request_scoped_migrations_to_the_same_url_share_one_side_session() {
            run_with_timeout(async {
                let mut server_a = start_peer_server().await;
                let url_a = format!("moqt://{}", server_a.local_addr());
                let mut server_b = start_peer_server().await;
                let url_b = format!("moqt://{}", server_b.local_addr());
                let mut args = TEST_VIDEO_ARGS.to_vec();
                args.push("--no-audio");
                let publisher = RunningPublisher::start(peer_config_for_url(&url_a, &args));
                let mut peer_a = accept_publisher(&mut server_a).await;
                let request_ids = accept_initial_publishes(
                    &mut peer_a,
                    &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                let video_request_id = request_ids[b"video".as_slice()];
                let catalog_request_id = request_ids[MSF_CATALOG_TRACK_NAME];

                // 同じ移行先 URL を指す GOAWAY を 2 本の request stream に送る
                wait_for(peer_a.send_goaway_on_request_stream(
                    catalog_request_id,
                    url_b.clone().into_bytes(),
                    5_000,
                ))
                .await
                .expect("カタログの request stream に GOAWAY を送れること");
                wait_for(peer_a.send_goaway_on_request_stream(
                    video_request_id,
                    url_b.into_bytes(),
                    5_000,
                ))
                .await
                .expect("映像の request stream に GOAWAY を送れること");

                // 移行先の接続は 1 本だけ受理する。2 本目の接続が張られていれば、その
                // PUBLISH はこの peer へ届かないため、下の 2 本の受理が上限時間で失敗する
                let mut peer_b = accept_publisher(&mut server_b).await;
                let (_, first) = accept_publish(&mut peer_b).await;
                let (_, second) = accept_publish(&mut peer_b).await;
                let mut tracks = vec![first.track_name, second.track_name];
                tracks.sort();
                let mut expected = vec![b"video".to_vec(), MSF_CATALOG_TRACK_NAME.to_vec()];
                expected.sort();
                assert_eq!(
                    tracks, expected,
                    "同じ新しい session で映像とカタログの PUBLISH を受理すること"
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// 移行期限切れで「Failed to migrate the ... PUBLISH to another session」の警告を
        /// 出して移行を諦め、main ループが終了し、`run` が終了して NO_ERROR (0) の
        /// CONNECTION_CLOSE を送ること
        ///
        /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の Timeout までに移行先を確立できなければ、
        /// 移行を諦めて既存の終了経路へ進む。このとき `run` は正常終了し、旧 session は
        /// NO_ERROR で閉じる。テストはログを購読し、期限切れの警告が届いたことと
        /// CONNECTION_CLOSE のコードの両方を確認する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn request_scoped_migration_deadline_closes_the_session_with_no_error() {
            run_with_timeout(async {
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let mut args = TEST_VIDEO_ARGS.to_vec();
                args.push("--no-audio");
                // 警告ログは run の起動後に出るため、起動前に購読を始める
                let mut run_logs = subscribe_run_logs();
                let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
                let mut peer = accept_publisher(&mut server).await;
                let request_ids = accept_initial_publishes(
                    &mut peer,
                    &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                let catalog_request_id = request_ids[MSF_CATALOG_TRACK_NAME];

                // 到達できない移行先を、切れる期限 (200 ms) 付きで指定する。guard は
                // テスト終了まで保持し、ポートが他のテストに再利用されないようにする
                let reserved_port = ReservedUdpPort::new();
                let unreachable = format!("moqt://127.0.0.1:{}", reserved_port.port());
                // 警告ログの URL は移行先 (unreachable) のものを秘匿表示したものである
                let migration_log = format!(
                    "Failed to migrate the Catalog PUBLISH to another session: url={unreachable}"
                );
                wait_for(peer.send_goaway_on_request_stream(
                    catalog_request_id,
                    unreachable.into_bytes(),
                    200,
                ))
                .await
                .expect("request stream に GOAWAY を送れること");

                // 移行期限切れの警告が届くまで待つ。needle は実装の文言に合わせる
                wait_for_log(&mut run_logs, &migration_log).await;

                // main ループが終了し、NO_ERROR (0) の CONNECTION_CLOSE が届く
                assert_eq!(
                    wait_for(peer.recv_close_code())
                        .await
                        .expect("終了コードを観測できること"),
                    0,
                    "移行期限切れの終了は NO_ERROR (0x0) で閉じること"
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// 音声の request stream GOAWAY で別 URL の session へ移行した後、最初の音声 Object に
        /// PROP_AUDIO_CONFIG が載ること
        ///
        /// Audio Config は最初にフィルタを通過した Object にだけ載せるため、購読が変わった
        /// 直後は載せ直す必要がある。harness は Object を decode しない
        /// ため、Subgroup Object の Properties のバイト列を LOC デコーダで確認する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn audio_config_is_sent_again_on_the_first_audio_object_after_migration() {
            run_with_timeout(async {
                let mut server_a = start_peer_server().await;
                let url_a = format!("moqt://{}", server_a.local_addr());
                let mut server_b = start_peer_server().await;
                let url_b = format!("moqt://{}", server_b.local_addr());
                let publisher = RunningPublisher::start(peer_config_for_url(&url_a, TEST_AUDIO_ARGS));
                let mut peer_a = accept_publisher(&mut server_a).await;
                let request_ids = accept_initial_publishes(
                    &mut peer_a,
                    &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                let audio_request_id = request_ids[AUDIO_TRACK_NAME.as_bytes()];

                // 移行前に最初の音声 Object が旧 session に届き、Audio Config が載っている
                // ことを確認する。Audio Config は最初の Object にだけ載るため、この確認を
                // しないと移行後の再送を「最初の Object に載せ直した」ことと区別できない
                let initial_objects = recv_audio_subgroup(&mut peer_a).await;
                let initial_object = initial_objects
                    .first()
                    .expect("旧 session の最初の音声 Object があること");
                assert!(
                    decode_loc_properties(initial_object)
                        .audio_config()
                        .is_some(),
                    "移行前の最初の音声 Object に Audio Config が載ること"
                );

                // 音声の request stream に別 URL の GOAWAY を送り、音声だけを移行する
                wait_for(peer_a.send_goaway_on_request_stream(
                    audio_request_id,
                    url_b.into_bytes(),
                    5_000,
                ))
                .await
                .expect("音声の request stream に GOAWAY を送れること");

                let mut peer_b = accept_publisher(&mut server_b).await;
                let (_, publish) = accept_publish(&mut peer_b).await;
                assert_eq!(
                    publish.track_name,
                    AUDIO_TRACK_NAME.as_bytes().to_vec(),
                    "新しい session へ音声の PUBLISH が移行すること"
                );
                assert_eq!(
                    publish.track_alias, AUDIO_TRACK_ALIAS,
                    "音声の Track Alias が一致すること"
                );

                // 旧 session の音声 request は PUBLISH_DONE で終端される
                match wait_for(peer_a.recv_request_stream_message(audio_request_id))
                    .await
                    .expect("旧 request stream の後続メッセージを読めること")
                {
                    RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
                    other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
                }

                // 移行後の最初の音声 Object を新しい session で受け取り、Properties を確認する
                let (track_alias, _, objects) = recv_subgroup(&mut peer_b).await;
                assert_eq!(
                    track_alias, AUDIO_TRACK_ALIAS,
                    "音声の Track Alias で Subgroup が届くこと"
                );
                let object = objects
                    .first()
                    .expect("移行後の最初の音声 Object があること");
                assert!(object.payload_length > 0, "音声 Object は payload を持つこと");
                let properties = decode_loc_properties(object);
                let audio_config = properties
                    .audio_config()
                    .expect("移行後の最初の音声 Object に PROP_AUDIO_CONFIG が載ること");
                assert!(
                    audio_config.starts_with(b"OpusHead"),
                    "Audio Config が Opus の OpusHead であること: {audio_config:?}"
                );
                assert!(
                    properties.timestamp().is_some(),
                    "音声 Object に TIMESTAMP が載ること"
                );
                assert_eq!(
                    properties.timescale(),
                    None,
                    "live capture の音声は TIMESTAMP を epoch マイクロ秒で送るため Timescale を載せないこと"
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }

        /// 現在の URL を指す request stream GOAWAY で音声を再発行した後、最初の音声 Object に
        /// PROP_AUDIO_CONFIG が載ること
        ///
        /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): 非空 URI が現在の URL と同じ場合は、
        /// 現在の session で当該 request を再発行する (side session は作られない)。購読が
        /// 新しい request に変わるため、Audio Config を最初の Object に載せ直す必要がある。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn audio_config_is_sent_again_after_republishing_on_the_current_session() {
            run_with_timeout(async {
                let mut server = start_peer_server().await;
                let url = format!("moqt://{}", server.local_addr());
                let publisher = RunningPublisher::start(peer_config_for_url(&url, TEST_AUDIO_ARGS));
                let mut peer = accept_publisher(&mut server).await;
                let request_ids = accept_initial_publishes(
                    &mut peer,
                    &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
                )
                .await;
                let audio_request_id = request_ids[AUDIO_TRACK_NAME.as_bytes()];

                // 再発行前に最初の音声 Object を受け取り、Audio Config が載っていること
                // (audio_config_sent が真になること) を確認する
                let initial_objects = recv_audio_subgroup(&mut peer).await;
                let initial_object = initial_objects
                    .first()
                    .expect("再発行前の最初の音声 Object があること");
                assert!(
                    decode_loc_properties(initial_object)
                        .audio_config()
                        .is_some(),
                    "再発行前の最初の音声 Object に Audio Config が載ること"
                );

                // 非空 URI が現在の URL と同じ request stream GOAWAY
                wait_for(peer.send_goaway_on_request_stream(
                    audio_request_id,
                    url.into_bytes(),
                    5_000,
                ))
                .await
                .expect("request stream に GOAWAY を送れること");

                // 現在の session で音声の PUBLISH が再発行される
                let (new_request_id, publish) = accept_publish(&mut peer).await;
                assert_eq!(
                    publish.track_name,
                    AUDIO_TRACK_NAME.as_bytes().to_vec(),
                    "現在の session で音声の PUBLISH が再発行されること"
                );
                assert_eq!(
                    publish.track_alias, AUDIO_TRACK_ALIAS,
                    "同じ track は同じ Track Alias を使い続けること"
                );
                assert_ne!(
                    new_request_id, audio_request_id,
                    "再発行された PUBLISH は新しい request id を持つこと"
                );
                // 旧 request は PUBLISH_DONE で終端される
                match wait_for(peer.recv_request_stream_message(audio_request_id))
                    .await
                    .expect("旧 request stream の後続メッセージを読めること")
                {
                    RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
                    other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
                }

                // 再発行後の音声 Object を読み、Audio Config が載る Object が現れることまで
                // 待つ。Audio Config は購読が変わった後の最初の Pass にだけ載るため、古い
                // 購読の Object には載らない。ここで見つかる Object が再発行後の最初の
                // Object である (古い購読の Object を読み捨てても検出できる)。
                let mut found = false;
                for _ in 0..20 {
                    let objects = recv_audio_subgroup(&mut peer).await;
                    let Some(object) = objects.first() else {
                        continue;
                    };
                    if decode_loc_properties(object).audio_config().is_some() {
                        found = true;
                        break;
                    }
                }
                assert!(
                    found,
                    "再発行後の最初の音声 Object に PROP_AUDIO_CONFIG が載ること"
                );

                let result = publisher.stop().await;
                assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
            })
            .await;
        }
    }

    // マイクロ秒から入力の単位へ戻す換算
    #[test]
    fn media_time_from_micros_converts_and_saturates() {
        assert_eq!(
            media_time_from_micros(1_000_000, 48_000),
            48_000,
            "1 秒は timescale ぶんの値になること"
        );
        assert_eq!(
            media_time_from_micros(20_000, 48_000),
            960,
            "20 ms は 960 サンプルになること"
        );
        assert_eq!(
            media_time_from_micros(u64::MAX, u64::MAX),
            u64::MAX,
            "u64 に収まらない値は飽和すること"
        );
    }
}

/// LOCMAF の Object 選択 (full / delta) のテスト
#[cfg(test)]
mod locmaf_tests {
    use super::*;
    use shiguredo_moqt::locmaf::{LocmafHeaderKind, LocmafTrexDefaults};

    /// テスト用の再構成既定値
    fn track_defaults() -> LocmafTrackDefaults {
        LocmafTrackDefaults {
            track_id: 1,
            timescale: 90_000,
            handler_type: *b"vide",
            has_edit_list: false,
            trex: LocmafTrexDefaults {
                default_sample_description_index: 1,
                default_sample_duration: 3_000,
                default_sample_size: 5,
                default_sample_flags: 0,
            },
            tenc: None,
        }
    }

    /// テスト用の 1 sample の chunk を作る
    fn chunk(sequence_number: u32, base_media_decode_time: u64) -> LocmafChunk {
        LocmafChunk {
            sample_count: 1,
            base_media_decode_time,
            sequence_number,
            sample_description_index: 1,
            sample_durations: vec![3_000],
            sample_sizes: vec![5],
            sample_flags: vec![0],
            composition_time_offsets: vec![0],
            cenc: None,
            gen_boxes: Vec::new(),
            mdat_payload: b"abcde".to_vec(),
        }
    }

    /// テスト用の音声 track の再構成既定値
    ///
    /// draft-einarsson-moq-locmaf-02 §15.6: handler type が `vide` でない track の canonical
    /// trun version は composition time offset だけで決まる。
    fn audio_track_defaults() -> LocmafTrackDefaults {
        LocmafTrackDefaults {
            track_id: 1,
            timescale: 48_000,
            handler_type: *b"soun",
            has_edit_list: false,
            trex: LocmafTrexDefaults {
                default_sample_description_index: 1,
                default_sample_duration: 960,
                default_sample_size: 5,
                default_sample_flags: 0,
            },
            tenc: None,
        }
    }

    /// テスト用の 1 sample の音声 chunk を作る
    fn audio_chunk(sequence_number: u32, base_media_decode_time: u64) -> LocmafChunk {
        LocmafChunk {
            sample_count: 1,
            base_media_decode_time,
            sequence_number,
            sample_description_index: 1,
            sample_durations: vec![960],
            sample_sizes: vec![5],
            sample_flags: vec![0],
            composition_time_offsets: vec![0],
            cenc: None,
            gen_boxes: Vec::new(),
            mdat_payload: b"abcde".to_vec(),
        }
    }

    /// 音声 track でも group の最初は full、続く chunk は delta になること
    ///
    /// draft-einarsson-moq-locmaf-02 §3 / §7.1: group の最初の moof を持つ Object は完全な
    /// 参照を持つ full header でなければならない。以降は直前の chunk との差分でよい。
    /// track 種別に依存しない規則であることを音声でも固定する。
    #[test]
    fn audio_chunks_use_a_full_header_first_and_delta_afterwards() {
        let mut state = LocmafGroupState::new(audio_track_defaults());
        let first = encode_locmaf_object(&mut state, &audio_chunk(1, 0))
            .expect("Object を組み立てられること");
        assert_eq!(
            first.header_kind(),
            Some(LocmafHeaderKind::Full),
            "音声 group の最初の chunk は full header であること"
        );
        let second = encode_locmaf_object(&mut state, &audio_chunk(2, 960))
            .expect("Object を組み立てられること");
        assert_eq!(
            second.header_kind(),
            Some(LocmafHeaderKind::Delta),
            "音声 group の 2 番目以降の chunk は delta header であること"
        );
    }

    /// 音声 chunk の BMDT が導出値と合わないとき full header で出し直すこと
    ///
    /// draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
    /// sample duration の合計から導出される。ずれた chunk は full header で出さなければ
    /// ならない。
    #[test]
    fn an_audio_timeline_discontinuity_sends_a_full_header() {
        let mut state = LocmafGroupState::new(audio_track_defaults());
        encode_locmaf_object(&mut state, &audio_chunk(1, 0)).expect("Object を組み立てられること");
        // 直前の chunk の duration は 960 であるため、BMDT 3840 は導出値 960 と合わない
        let discontinuous = encode_locmaf_object(&mut state, &audio_chunk(2, 3_840))
            .expect("Object を組み立てられること");
        assert_eq!(
            discontinuous.header_kind(),
            Some(LocmafHeaderKind::Full),
            "ChunkMismatch の音声 chunk は full header になること"
        );
    }

    /// group の最初は full header、続く chunk は delta header になること
    ///
    /// draft-einarsson-moq-locmaf-02 §3 / §7.1: group の最初の moof を持つ Object は完全な
    /// 参照を持つ full header でなければならない。以降は直前の chunk との差分でよい。
    #[test]
    fn first_chunk_is_full_and_later_chunks_are_delta() {
        let mut state = LocmafGroupState::new(track_defaults());
        let first =
            encode_locmaf_object(&mut state, &chunk(1, 0)).expect("Object を組み立てられること");
        assert_eq!(
            first.header_kind(),
            Some(LocmafHeaderKind::Full),
            "group の最初の chunk は full header であること"
        );
        let second = encode_locmaf_object(&mut state, &chunk(2, 3_000))
            .expect("Object を組み立てられること");
        assert_eq!(
            second.header_kind(),
            Some(LocmafHeaderKind::Delta),
            "2 番目以降の chunk は delta header であること"
        );
        let third = encode_locmaf_object(&mut state, &chunk(3, 6_000))
            .expect("Object を組み立てられること");
        assert_eq!(
            third.header_kind(),
            Some(LocmafHeaderKind::Delta),
            "delta header が続くこと"
        );
    }

    /// segment (group) の切り替えで full header に戻ること
    ///
    /// 1 group = 1 CMAF segment であるため、segment の先頭では `LocmafGroupState` を作り直し、
    /// 最初の chunk を full header にする (draft-einarsson-moq-locmaf-02 §3)。
    #[test]
    fn a_new_group_starts_with_a_full_header() {
        let mut first_segment = LocmafGroupState::new(track_defaults());
        encode_locmaf_object(&mut first_segment, &chunk(1, 0))
            .expect("Object を組み立てられること");
        let second = encode_locmaf_object(&mut first_segment, &chunk(2, 3_000))
            .expect("Object を組み立てられること");
        assert_eq!(
            second.header_kind(),
            Some(LocmafHeaderKind::Delta),
            "同じ segment の 2 番目の chunk は delta であること"
        );

        // segment の切り替えは新しい group state を作り直す
        let mut second_segment = LocmafGroupState::new(track_defaults());
        let first = encode_locmaf_object(&mut second_segment, &chunk(3, 6_000))
            .expect("Object を組み立てられること");
        assert_eq!(
            first.header_kind(),
            Some(LocmafHeaderKind::Full),
            "segment の先頭の chunk は full header に戻ること"
        );
    }

    /// BMDT が導出値と合わない chunk は full header で出し直すこと
    ///
    /// draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
    /// sample duration の合計から導出される。ずれた chunk (splice など) は full header で
    /// 出さなければならない。
    #[test]
    fn a_timeline_discontinuity_sends_a_full_header() {
        let mut state = LocmafGroupState::new(track_defaults());
        encode_locmaf_object(&mut state, &chunk(1, 0)).expect("Object を組み立てられること");
        // 直前の chunk の duration は 3000 であるため、BMDT 9000 は導出値 3000 と合わない
        let discontinuous = encode_locmaf_object(&mut state, &chunk(2, 9_000))
            .expect("Object を組み立てられること");
        assert_eq!(
            discontinuous.header_kind(),
            Some(LocmafHeaderKind::Full),
            "ChunkMismatch の chunk は full header になること"
        );
        // full header で参照を作り直したため、次の chunk は再び delta になる
        let next = encode_locmaf_object(&mut state, &chunk(3, 12_000))
            .expect("Object を組み立てられること");
        assert_eq!(
            next.header_kind(),
            Some(LocmafHeaderKind::Delta),
            "full header の後は delta header に戻ること"
        );
    }

    /// rawBoxes の直後は full header に戻ること
    ///
    /// draft-einarsson-moq-locmaf-02 §9.3: rawBoxes Object は in-group の参照状態を捨てる。
    /// 次の moof を持つ Object は full header でなければならない。
    #[test]
    fn raw_boxes_reset_returns_to_a_full_header() {
        let mut state = LocmafGroupState::new(track_defaults());
        encode_locmaf_object(&mut state, &chunk(1, 0)).expect("Object を組み立てられること");
        state.reset();
        let after_reset = encode_locmaf_object(&mut state, &chunk(2, 3_000))
            .expect("Object を組み立てられること");
        assert_eq!(
            after_reset.header_kind(),
            Some(LocmafHeaderKind::Full),
            "rawBoxes の直後の chunk は full header になること"
        );
    }
}
