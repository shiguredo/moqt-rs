//! subscriber の全体パイプライン
//!
//! 接続 → SETUP → カタログ購読 (FILL_PARAMETERS 付き SUBSCRIBE) → ビデオ / オーディオ SUBSCRIBE
//! → データストリーム受信
//! → デコード (AV1 / H.264 / H.265 / VP8 / VP9 / Opus / AAC-LC) → フレーム送出の流れを、
//! `shiguredo_moqt::session::core::Session` を駆動する
//! [`tokio_moq::moqt_client::MoqtClient`] と結線する。
//!
//! `--mp4` 指定時は受信したエンコード済みサンプルを `mp4` モジュールの writer へ渡して
//! MP4 ファイルへ保存する。`--mp4` と `--no-play` を併用した場合はデコードをスキップして
//! 保存だけを行う。

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::group_switch::{GroupSwitchHandle, SharedGroupSwitchGate};
use base64ct::{Base64, Encoding};
use bytes::Bytes;
use shiguredo_moqt::error::{MessageError, STREAM_CANCELLED};
use shiguredo_moqt::locmaf::LOCMAF_VERSION;
use shiguredo_moqt::moqt_uri::{ServerUrl, same_session_url};
// テストのフィクスチャ (URL のパース) だけで使う
use shiguredo_moqt::loc::LocProperties;
#[cfg(test)]
use shiguredo_moqt::moqt_uri::parse_url;
// 抽出関数は LocProperties の accessor 経由で値を読むため、pipeline 本体ではプロパティ ID と
// 値型を使わない。テストのフィクスチャ構築だけで使う。
use shiguredo_moqt::loc::TimestampKind;
#[cfg(test)]
use shiguredo_moqt::loc::{
    LocPropertyValue, PROP_AUDIO_CONFIG, PROP_AUDIO_LEVEL, PROP_TIMESCALE, PROP_TIMESTAMP,
    PROP_VIDEO_CONFIG, PROP_VIDEO_FRAME_MARKING,
};
use shiguredo_moqt::message_parameter::{
    audio_subscribe_parameters, catalog_subscribe_parameters, fetch_range_parameters,
    plan_fetch_range, video_subscribe_parameters, with_rendezvous_timeout,
};
use shiguredo_moqt::msf::receiver::{
    MsfCatalogApplyOutcome, MsfCatalogObject, MsfCatalogReceiver, track_names,
};
use shiguredo_moqt::msf::selection::{
    SubscribedTrackLatency, TrackRole, catalog_target_latency_ms, locmaf_init_ref_is_inline,
    resolve_track_namespace, select_track,
};
use shiguredo_moqt::pending_subgroup_buffer::{
    DEFAULT_PENDING_SUBGROUP_BUFFER_OPTIONS, PendingNotifyReason, PendingSubgroupBuffer,
};
use shiguredo_moqt::playout::catch_up::{AudioReceiveCatchUp, AudioReceiveCatchUpObservation};
use shiguredo_moqt::session::types::{
    DatagramAcceptance, RequestStreamEnd, SessionError, TrackDataAcceptance,
};
use shiguredo_moqt::stream::datagram::ObjectDatagram;
use shiguredo_moqt::stream::subgroup::SubgroupHeader;
use shiguredo_moqt::video_decode_order::{
    VideoDecodeOrder, VideoObjectAdmission, VideoObjectPosition, VideoObjectSkipReason,
    prior_object_id_gap_of,
};
use shiguredo_moqt::video_object_reorder::{
    VideoObjectReorderBuffer, VideoObjectReorderResult, VideoObjectToReorder,
};
use shiguredo_moqt::{
    message::ControlMessage, message::Publish, message::common::Location,
    message::common::TrackNamespace, message_parameter::MessageParameters,
    msf::MSF_CATALOG_TRACK_NAME, msf::MsfCatalog, msf::MsfCompression, msf::MsfInitDataKind,
    msf::MsfPackaging, msf::MsfTrack, msf::StreamMapping, name::serialize_namespace,
    name::serialize_track_name, session::types::DataStreamId, session::types::RequestKind,
    session::types::SessionEvent, session::types::TerminationReason,
    stream::decoder::DecodedFetchEntry, stream::decoder::DecodedSubgroupObject,
    stream::decoder::FetchStreamDecoder, stream::decoder::SubgroupStreamDecoder,
    stream::fetch::FetchHeader, track_properties::TrackProperties,
};

use crate::audio_playout_queue::AudioFrameSender;
use crate::cli::Config;
use crate::decoder::{self, AudioDecoder, DecodedAudioFrame, DecodedVideoFrame};
use crate::error::{Error, Result};
use crate::locmaf::{
    self, LocmafGroupReceiver, LocmafGroupReceiverSet, LocmafObjectOutcome, LocmafSample,
    LocmafTrack, decode_time_us,
};
use crate::mp4::{
    AudioCodecKind, AudioConfigState, AudioSample, AudioSetup, FragmentedSample, Recorder,
    RecorderSender, Setup, TrackId, VideoSample, VideoSetup, is_recordable_audio_codec,
    parse_audio_config,
};
use crate::stream_reader::{self, StreamType};

/// 表示待ちの映像フレーム数の上限
///
/// これを超えたら映像の group をまるごと捨てる。デコードは表示より速く進むため、
/// 上限が無いと待ちフレームが増え続けて CPU を飽和させ、同じ runtime で動く
/// QUIC エンドポイントの I/O が飢えて受信パケットが落ちる。
/// 捨てる単位を group (stream) にするのは、途中のフレームを捨てると
/// 後続のフレームが参照フレームを失って復号できないためである。
/// 録画中 (`--mp4`) は group を捨てずにデコードだけをスキップし、録画を継続する。
const MAX_DISPLAY_BACKLOG: i64 = 20;

/// 購読の Largest Object から遡って映像の FETCH で要求する Group 数
///
/// 途中参加した購読者は購読より前に publish された Object を受け取れない。SUBSCRIBE_OK が
/// 運んだ Largest Object を基準に直近の Group を FETCH で埋める
/// (draft-ietf-moq-transport-23 §3.5.1 (Dynamically Starting New Groups) が示す
/// 「SUBSCRIBE で Largest Object を観測し、Group の先頭まで FETCH で遡る」パターン)。
/// 映像はこの範囲のキーフレームから復号を始められる。音声の明示 FETCH は発行しないため、
/// この値を使うのは映像だけである。
const FETCH_RECENT_GROUPS: u64 = 4;

/// デコード済み映像フレームの送り先
struct FrameSink<'a> {
    frame_tx: &'a std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// 表示待ちのフレーム数 (受信側が増やし、表示側が減らす)
    display_backlog: &'a std::sync::atomic::AtomicI64,
}

/// 音声 Object を送出してよいかの判定結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioDeliveryAdmission {
    /// 送出してよい
    Deliver,
    /// 送出済みの位置以下か、位置を比較できず TIMESTAMP が古いため送出しない
    Stale,
}

/// 重複の判定のために覚える直近の音声 Object の識別子の数
///
/// datagram は再送されないため (RFC 9221 §3)、損失に備えて publisher が同じ Object を
/// 複数回送ることがある。同じ Object の 2 回目は直後に届くため、これだけ覚えておけば足りる。
const AUDIO_RECENT_OBJECT_LOCATIONS_MAX: usize = 256;

/// 音声配送の判定で落とした Object の累計
///
/// 再生経路へ流さなかった Object の内訳を、原因の切り分けに使えるようにする。落下は
/// 正常な動作 (datagram の冗長化・購読前の配信・並び替え) でも起きるため、1 件ごとの
/// debug ログだけでは傾向を掴めない。累計を 100 ms の tick で比較し、増えたときだけ
/// info で出す ([`log_audio_delivery_counters`] を参照)。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AudioDeliveryCounters {
    /// 直近に届いた Object と同じ識別子だったため捨てた Object の累計
    duplicate_objects: u64,
    /// 送出済みの位置か TIMESTAMP との比較で古いと判定した Object の累計
    stale_objects: u64,
    /// 購読の境界以下だったため捨てた Object の累計
    before_boundary_objects: u64,
}

/// 音声 Object を送出してよいかを、購読の境界と送出済みの位置・TIMESTAMP で決める状態機械
///
/// 音声は 1 Object = 1 Group で届き (draft-ietf-moq-loc-05 §4.1 (Application with one audio
/// track))、購読より前に publish された Group は relay の replay で届きうる。購読の境界は
/// `SUBSCRIBE_OK` が運んだ Largest Object であり (draft-ietf-moq-transport-23 §3.1.4
/// (Largest Object) / §9.19.17 (LARGEST OBJECT Parameter))、境界以下は購読より前の配信で
/// ある。音声の明示 FETCH は発行しないが、境界の判定は relay の replay への防御として残す
/// (将来 fill を入れる場合は、fill range が Largest Object を超えず (draft-ietf-moq-transport-23
/// §3.4 (Fill Semantics))、起動時の購読では fill で届く Object がすべて境界以下になるため、
/// 境界の規則を同時に見直す必要がある)。
///
/// 判定は 3 段階である。
///
/// - 直近に届いた Object と同じ識別子の 2 回目は捨てる ([`Self::is_duplicate`])。datagram は
///   再送されない (RFC 9221 §3) ため、publisher が同じ Object を n 回送ることがある。
/// - 購読の境界 (`SUBSCRIBE_OK` の Largest Object) 以下は購読より前に publish された分で
///   あり、送出しない ([`Self::is_before_boundary`])。境界の位置の Object は live と replay の
///   両方で届きうるが、どちらも境界以下であるため二重に送出されない。moqt-js の CatchUpGate
///   が `SUBSCRIBE_OK` の `LARGEST_OBJECT` を境界に cache の分を再生しない扱いと同じである。
/// - 境界より後は、送出済みの位置より後の Object を通す ([`Self::admit`])。
///   live の datagram は並び替わって届きうる (draft-ietf-moq-transport-23 §2.2 (Subgroups) /
///   §2.3.1 (Group IDs))。一方、配信時計の補正では、位置が進んでも TIMESTAMP は戻りうる。
///   位置を比較できない場合に限り、送出済みの TIMESTAMP より古い Object を落とす。
///
/// 判定は位置と TIMESTAMP だけで決まり、時計も I/O も扱わない。購読ごとに 1 つ持ち、
/// 音声の配送経路 (datagram / subgroup stream) で共有する。落とした Object の
/// 内訳は累計 ([`Self::counters`]) に残し、原因の切り分けに使う。
#[derive(Debug)]
struct AudioDeliveryOrder {
    /// 購読の境界 (`SUBSCRIBE_OK` の Largest Object)。`None` は境界が無く、すべて live として
    /// 扱う (購読の時点で Object が publish されていない場合)
    boundary: Option<Location>,
    /// 送出する判定を通った音声のうち、最後に位置が分かっていた Object の位置
    last_location: Option<Location>,
    /// 送出する判定を通った音声のうち、最後に TIMESTAMP が分かっていた Object の時刻
    last_pts_us: Option<i64>,
    /// 直近に届いた Object の識別子 (古い順)。重複の判定に使う
    ///
    /// `Location` が `Hash` を実装していないため、集合を別に持たず線形に探す。高々
    /// [`AUDIO_RECENT_OBJECT_LOCATIONS_MAX`] 件であり、音声は 1 秒あたり数十件しか届かない。
    recent_locations: std::collections::VecDeque<Location>,
    /// 重複として捨てた Object の累計 (原因の切り分け用)
    duplicate_objects: u64,
    /// 送出済みの位置か TIMESTAMP との比較で古いと判定した Object の累計
    stale_objects: u64,
    /// 購読の境界以下として捨てた Object の累計 (原因の切り分け用)
    before_boundary_objects: u64,
}

impl AudioDeliveryOrder {
    /// 購読の境界を指定して作る (`None` は Largest Object が告知されなかった場合)
    fn new(boundary: Option<Location>) -> Self {
        Self {
            boundary,
            last_location: None,
            last_pts_us: None,
            recent_locations: std::collections::VecDeque::new(),
            duplicate_objects: 0,
            stale_objects: 0,
            before_boundary_objects: 0,
        }
    }

    /// 購読の境界を設定する
    ///
    /// `None` は `SUBSCRIBE_OK` が Largest Object を告知しなかった場合であり、すべて live と
    /// して扱う (draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) は Object が
    /// publish されていれば MUST 含むと定めるため、省略は未 publish を意味する)。
    fn set_boundary(&mut self, boundary: Option<Location>) {
        self.boundary = boundary;
    }

    /// session 移行のために購読の境界だけを更新する
    ///
    /// 旧 session で最後に受信した Object の Location を新しい境界にする。移行先の購読は
    /// その位置を Location Filter の Absolute Start (0x02) にして張り直すため
    /// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER
    /// Parameter) Table 6。draft 由来の仕様であり将来変更されうる)、境界と同じ位置の
    /// Object だけが再送される。境界を「最後に受信した位置」にすることで、移行中に抜けた
    /// それ以降の音声は live として通り、移行前の音声を再生し直さずに済む。
    ///
    /// 移行先は同じ publisher の続きのため、送出済みの位置と TIMESTAMP、直近の Object の
    /// 記憶を維持する。ここで捨てると、再送された移行前の音声を再生し直すことになる。
    fn reset_for_migration(&mut self, boundary: Option<Location>) {
        self.boundary = boundary;
    }

    /// `location` が購読の境界以下かを判定する
    ///
    /// 境界が無い場合と位置が分からない場合は、境界と比べられないため `false` (live 扱い) を
    /// 返す。状態は変えない。境界以下だったときは、原因の切り分け用の累計
    /// (`before_boundary_objects`) を進める。
    fn is_before_boundary(&mut self, location: Option<Location>) -> bool {
        let (Some(boundary), Some(location)) = (self.boundary, location) else {
            return false;
        };
        // `Location` の順序は (group_id, object_id) の辞書順である (§8.2)
        if location <= boundary {
            self.before_boundary_objects += 1;
            return true;
        }
        false
    }

    /// `location` の Object が直近に届いたものと同じかを判定する
    ///
    /// 初めて見る位置なら覚えて `false` を返し、既に覚えている位置なら `true` を返す。
    /// 窓 ([`AUDIO_RECENT_OBJECT_LOCATIONS_MAX`] 件) から溢れた古い位置は忘れる。
    /// 位置が分からない Object (`None`) は判定できないため覚えずに `false` を返す。
    ///
    /// 同じ識別子の Object は copy ごとに中身が同じであるため、2 回目は復号も送出も録画も
    /// しない (捨てないと同じ音を 2 回鳴らし、媒体時刻が実時間より先へ進む)。重複と判定した
    /// ときは、原因の切り分け用の累計 (`duplicate_objects`) を進める。
    fn is_duplicate(&mut self, location: Option<Location>) -> bool {
        let Some(location) = location else {
            return false;
        };
        if self.recent_locations.contains(&location) {
            self.duplicate_objects += 1;
            return true;
        }
        self.recent_locations.push_back(location);
        if self.recent_locations.len() > AUDIO_RECENT_OBJECT_LOCATIONS_MAX {
            self.recent_locations.pop_front();
        }
        false
    }

    /// 購読の境界を返す (ログ用)
    fn boundary(&self) -> Option<Location> {
        self.boundary
    }

    /// 位置と TIMESTAMP から音声 Object を送出してよいかを判定する
    ///
    /// 位置を比較できる場合は、配信時計の補正で TIMESTAMP が後退しても前進した位置は通す。
    /// 位置の比較ができない場合は TIMESTAMP を使い、どちらも比較できなければ通す。
    /// 通した Object だけが、比較の基準を更新する。
    fn admit(&mut self, location: Option<Location>, pts_us: Option<i64>) -> AudioDeliveryAdmission {
        let stale = match (location, self.last_location) {
            (Some(location), Some(last_location)) => location <= last_location,
            _ => matches!((pts_us, self.last_pts_us), (Some(pts_us), Some(last)) if pts_us < last),
        };
        if stale {
            self.stale_objects += 1;
            return AudioDeliveryAdmission::Stale;
        }
        if location.is_some() {
            self.last_location = location;
        }
        if pts_us.is_some() {
            self.last_pts_us = pts_us;
        }
        AudioDeliveryAdmission::Deliver
    }

    /// 直近に送出した音声の TIMESTAMP (マイクロ秒)。まだ送出していなければ `None`
    fn last_pts_us(&self) -> Option<i64> {
        self.last_pts_us
    }

    /// 落とした Object の累計を返す
    ///
    /// 原因の切り分け用に、100 ms の tick で前回のログから増えていれば info で出す
    /// ([`log_audio_delivery_counters`] を参照)。
    fn counters(&self) -> AudioDeliveryCounters {
        AudioDeliveryCounters {
            duplicate_objects: self.duplicate_objects,
            stale_objects: self.stale_objects,
            before_boundary_objects: self.before_boundary_objects,
        }
    }
}

/// 映像 Object を表示経路へ送出してよいかを購読の境界で決める状態機械
///
/// 音声の [`AudioDeliveryOrder`] と同じく、購読より前に publish された映像 Object (relay の
/// replay や FETCH の応答で届く) は表示しない。購読の境界は `SUBSCRIBE_OK` が運んだ Largest
/// Object であり (draft-ietf-moq-transport-23 §3.1.4 (Largest Object) / §9.19.17 (LARGEST
/// OBJECT Parameter))、境界以下は購読より前の配信である。境界の位置の Object は live と
/// FETCH の両方で届きうるため、どちらも境界以下として落とし二重送出を防ぐ。
///
/// 映像は音声と違い、境界以下でも復号は行う。境界以降のフレームが境界以下のフレームを参照
/// しうるためである (moqt-js の CatchUpGate と同じ扱い)。判定は復号の後、`frame_tx` への
/// 送出前に行う。
///
/// 判定は Location の比較だけで決まり、時計も I/O も扱わない。live の Subgroup stream と
/// FETCH 応答で同じ状態を共有する。`Location` の順序は (group_id, object_id) の辞書順で
/// ある (§8.2 (Location Structure))。Group ID が時間とともに増える track を前提とする
/// (§2.3.1 (Group IDs) は original publisher に SHOULD で求める。比較できない publisher の
/// track では本 example の境界判定は意味を持たない)。
///
/// 境界は後退させない ([`Self::advance_boundary`])。再購読では「最後に受信した Location」を
/// 候補にするが、replay の受信途中や映像を 1 つも受信していない間は候補が現在の境界より
/// 前になったり `None` になったりするため、そのまま設定すると購読より前の Object が再送
/// されたときに表示経路へ戻る。進めた境界は「その位置まで受信済み」を意味するため、境界
/// より前で未受信の Object が後から届いても表示しない (out-of-order の取りこぼしは許容する。
/// draft-ietf-moq-transport-23 §2.2 (Subgroups))。
#[derive(Debug)]
struct VideoDeliveryOrder {
    /// 購読の境界 (`SUBSCRIBE_OK` の Largest Object、再購読では最後に受信した Location)。
    /// `None` は境界が無く、すべて live として扱う (購読の時点で Object が publish されて
    /// いない場合)
    boundary: Option<Location>,
    /// 購読の境界以下として送出しなかった Object の累計 (原因の切り分け用)
    ///
    /// 境界判定まで到達した Object だけを数える。復号器が無い経路 (再生しない指定、表示待ち
    /// 超過) と、[`VideoDecodeOrder`] が復号しない Object は含まない。累計が 1 種類だけなのは、
    /// 重複と並び替えの判定を [`VideoDecodeOrder`] が担うためである。境界以下を落とすのは
    /// 正常な動作 (relay の replay や FETCH の応答) でも起きるため、1 件ごとの debug ログ
    /// だけでは傾向を掴めない。累計を 100 ms の tick で比較し、増えたときだけ info で出す
    /// ([`log_video_boundary_counter`] を参照)。
    before_boundary_objects: u64,
}

impl VideoDeliveryOrder {
    /// 購読の境界を指定して作る (`None` は Largest Object が告知されなかった場合)
    ///
    /// 初期化専用である。作成後の境界の更新は [`Self::advance_boundary`] だけを使う
    /// (単調性を迂回して境界を後退させないため)。
    fn new(boundary: Option<Location>) -> Self {
        Self {
            boundary,
            before_boundary_objects: 0,
        }
    }

    /// 購読の境界を、現在の境界より後ろの位置にだけ進める
    ///
    /// `candidate` が `None` の場合は何もしない (旧 session で映像 Object を 1 つも受信して
    /// いない場合の `None` は候補が無いことを意味し、既に知っている境界を消す理由にはなら
    /// ない)。後退させない理由は型の doc を参照。
    fn advance_boundary(&mut self, candidate: Option<Location>) {
        let Some(candidate) = candidate else {
            return;
        };
        self.boundary = Some(match self.boundary {
            Some(current) => current.max(candidate),
            None => candidate,
        });
    }

    /// `location` が購読の境界以下かを判定する
    ///
    /// 境界が無い場合は比較できないため `false` (live 扱い) を返す。境界以下だったときは、
    /// 原因の切り分け用の累計 (`before_boundary_objects`) を進める。音声と違い位置を
    /// `Option` で受けないのは、映像の配送経路 (live の Subgroup stream と FETCH 応答) が
    /// 常に Location を持つためである。
    fn is_before_boundary(&mut self, location: Location) -> bool {
        let Some(boundary) = self.boundary else {
            return false;
        };
        // `Location` の順序は (group_id, object_id) の辞書順である (§8.2)
        if location <= boundary {
            self.before_boundary_objects += 1;
            return true;
        }
        false
    }

    /// 現在の購読の境界を返す (ログ用)
    fn boundary(&self) -> Option<Location> {
        self.boundary
    }

    /// 購読の境界以下として送出しなかった Object の累計を返す
    fn before_boundary_objects(&self) -> u64 {
        self.before_boundary_objects
    }
}

/// 映像の購読境界以下として送出しなかった Object の累計が、前回のログから増えていれば info で出す
///
/// 累計が増えたときだけ info に出す。`previous` は前回ログを出した時点の累計で、増えていない
/// ときは更新しない (同じ内容を出し続けてログを埋もれさせないため)。累計の意味は
/// [`VideoDeliveryOrder::before_boundary_objects`] を参照。
fn log_video_boundary_counter(previous: &mut u64, current: u64) {
    if current == *previous {
        return;
    }
    tracing::info!("Video delivery counters: before_boundary={current}");
    *previous = current;
}

/// 音声配送の累計が前回のログから増えていれば info で出す
///
/// 落とした Object の内訳は原因の切り分けに使う。1 件ごとの debug ログは既定の RUST_LOG では
/// 消えるため、累計が増えたときだけ info に出す。`previous` は前回ログを出した時点の累計で、
/// 増えていないときは更新しない (同じ内容を出し続けてログを埋もれさせないため)。
fn log_audio_delivery_counters(
    previous: &mut AudioDeliveryCounters,
    current: AudioDeliveryCounters,
) {
    if current == *previous {
        return;
    }
    tracing::info!(
        "Audio delivery counters: duplicated={}, stale={}, before_boundary={}",
        current.duplicate_objects,
        current.stale_objects,
        current.before_boundary_objects,
    );
    *previous = current;
}

/// datagram で届いた音声 Object の位置
///
/// OBJECT_DATAGRAM のヘッダが位置を持つ (draft-ietf-moq-transport-23 §11.2.1)。
fn datagram_object_location(datagram: &ObjectDatagram) -> Location {
    Location {
        group_id: datagram.group_id,
        object_id: datagram.object_id,
    }
}

/// subgroup stream で届いた音声 Object の位置
///
/// Group ID は Subgroup Header が持ち (draft-ietf-moq-transport-23 §11.3.1)、Object ID は
/// Subgroup 内のデルタが解決済みの値を使う。呼び出し側が別の Group ID を渡せないよう、
/// Header そのものを受け取る。
fn subgroup_object_location(header: &SubgroupHeader, object: &DecodedSubgroupObject) -> Location {
    Location {
        group_id: header.group_id,
        object_id: object.object_id,
    }
}

/// 音声 Object を再生経路へ流すための共有状態
///
/// 音声 Object は subgroup stream と datagram の両方で届く (draft-ietf-moq-loc-05 §4.1)。
/// 経路に依存しない値をここへまとめ、重複の判定 → 購読境界の判定 → 録画 → Audio Config の
/// 検証 → 送出順の判定 → デコード → catch-up の観測 → デコード済みフレームの送出という順序が
/// 経路ごとに食い違わないようにする。重複と境界以下は Audio Config の検証だけを行い、復号・
/// 送出、録画、catch-up の観測をしない。
struct AudioDelivery<'a> {
    /// デコード済み音声フレームの送り先
    audio_tx: &'a AudioFrameSender,
    /// Audio Config の処理 (Opus はここで検証し、AAC は録画器が解釈する) を試みた
    /// session の世代
    /// (購読で 1 つ共有する)
    ///
    /// 移行のたびに main ループが session の世代を進める。自分が読む session の世代が
    /// これより新しければ、その session で最初に届いた Audio Config として処理する。
    audio_config_validated_generation: &'a std::sync::atomic::AtomicU64,
    /// この配送経路が読む session の世代
    session_generation: u64,
    /// catalog の codec 種別 (Audio Config の中身は codec 依存のため)
    codec: AudioCodecKind,
    /// catalog が宣言したサンプルレート (Audio Config の検証に使う)
    catalog_sample_rate: u32,
    /// catalog が宣言したチャンネル数 (Audio Config の検証に使う)
    catalog_channels: u8,
    /// 録画先 (`--mp4` 指定時のみ)
    recorder: Option<&'a RecorderSender>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    termination_tx: &'a tokio::sync::mpsc::Sender<SessionError>,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    ///
    /// 復号器の中に溜まった音で遅れが固定されたら、復号器を作り直して live へ戻す。
    /// 状態はストリーム経路と datagram 経路で共有する。
    catch_up: &'a std::sync::Mutex<AudioReceiveCatchUp>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    ///
    /// 購読より前に publish された Group は relay の replay で届きうる。`SUBSCRIBE_OK` の
    /// Largest Object 以下の音声は送出も録画も復号もしない (境界の位置の Object が live と
    /// replay の両方で届いても二重にならない)。同じ識別子の Object の 2 回目 (datagram の
    /// 冗長化による copy) も落とす。境界より後でも、送出済みの位置より古い音声は復号・
    /// 送出しない。位置を比較できないときだけ TIMESTAMP を使う。この判定は datagram 経路と
    /// subgroup stream 経路で共有する。
    delivery_order: &'a std::sync::Mutex<AudioDeliveryOrder>,
}

/// この Audio Config を処理すべきか
///
/// 処理を試みた session の世代を単調非減少に記録し、自分の session の世代がそれより新しければ
/// true を返す。`fetch_max` は更新前の値を返すため、移行前の session の Object が後から
/// 届いても、移行後の session の記録を巻き戻さない。
fn claim_audio_config_generation(
    audio_config_validated_generation: &std::sync::atomic::AtomicU64,
    session_generation: u64,
) -> bool {
    audio_config_validated_generation.fetch_max(session_generation, Ordering::AcqRel)
        < session_generation
}

impl AudioDelivery<'_> {
    /// 音声 Object 1 つを再生経路へ流す
    ///
    /// `location` は Object の位置であり、購読の境界と比べて
    /// 購読より前に publish された音声を落とす。位置が分からない場合は境界と比べられないため
    /// live として扱う。直近に届いた Object と同じ識別子であれば (publisher が datagram を
    /// 冗長化して送った 2 回目)、購読の境界と比べる前に捨てる。
    ///
    /// `decoder` が `None` のとき (再生しない指定、デコーダを生成できないとき) は
    /// 録画だけを行う (購読の境界以下は Audio Config の検証だけを行い、録画も復号もしない)。
    /// 返り値は呼び出し側が処理を継続してよいかどうかで、`false` は LOC Properties の書式違反で
    /// セッション終了を依頼したか、デコード済みフレームの送り先が閉じたことを表す。malformed
    /// Track (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1
    /// (Malformed Tracks) 条件 9) はセッション終了を依頼せず、この Object だけを捨てて `true`
    /// を返す ([`skip_object_on_properties_error`])。
    ///
    /// Properties の書式違反は「配送する Object」だけを対象にする。フィルタ不通過などで
    /// 配送しない Object は呼び出し側がこの関数を呼ばない。
    ///
    /// 復号の出力を観測するときは、受信の入口の入力の遅れ (Object の到着 − LOC TIMESTAMP) も
    /// 渡す。判定は、出力の遅れから入力の遅れを引いた「復号が足している遅れ」で行う
    /// ([`shiguredo_moqt::playout::catch_up`] を参照)。
    async fn deliver(
        &self,
        location: Option<Location>,
        properties_bytes: Option<&[u8]>,
        payload: &[u8],
        decoder: Option<&mut AudioDecoder>,
    ) -> bool {
        // 書式違反は配送の有無や検証済み世代に関わらず毎 Object で検出するため、
        // ここでは常に抽出する (検証は下の世代判定で session ごとに 1 回に絞る)
        let audio_config = match extract_audio_config(properties_bytes) {
            Ok(config) => config,
            Err(e) => return skip_object_on_properties_error(self.termination_tx, &e),
        };
        let (timestamp, timescale) = match extract_timestamp_timescale(properties_bytes) {
            Ok(ts) => ts,
            Err(e) => return skip_object_on_properties_error(self.termination_tx, &e),
        };
        // TIMESTAMP の種類を求める。壁時計の TIMESTAMP を持つ音だけが、受信側の時間軸へ
        // 観測して表示時刻を決められる (TIMESCALE を持つ音はメディア時刻である)
        let timestamp_kind = shiguredo_moqt::loc::timestamp_kind(timestamp, timescale);
        // 重複の判定と購読の境界の判定は録画より前に行う。境界以下の音声は購読より前に
        // publish された分であり、送出も録画も復号もしない (境界の位置の Object が live と
        // relay の replay の両方で届いても、どちらもここで落ちるため二重にならない)。
        // Audio Config の検証だけは Properties から行うため、この時点では return しない。
        //
        // 同じ識別子の Object を publisher が複数回送ることがある (datagram は再送されない
        // ため、RFC 9221 §3)。2 回目はここで捨て、録画、Audio Config の検証、復号、送出へ
        // 渡さない。覚えるのは最初の 1 回だけで、重複した到着では窓を変えない
        let (duplicate, before_boundary, boundary) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let duplicate = delivery_order.is_duplicate(location);
            // 重複は境界と比べる前に落とすため、重複した Object で境界以下の累計を二重に
            // 数えない (累計は「落とした理由」の内訳として読む)
            let before_boundary = !duplicate && delivery_order.is_before_boundary(location);
            (duplicate, before_boundary, delivery_order.boundary())
        };
        if duplicate {
            // 同じ Object の 2 回目は直後に届くため warn にはしない
            tracing::debug!("Skipping a duplicated audio object: location={location:?}");
            return true;
        }
        if before_boundary {
            // 購読のたびに数 Object 出るため warn にはしない
            tracing::debug!(
                "Skipping an audio object before the subscription boundary: \
                 location={location:?}, boundary={boundary:?}"
            );
        } else if let Some(recorder) = self.recorder {
            record_audio_object(
                recorder,
                timestamp,
                timescale,
                audio_config.as_deref(),
                self.codec,
                payload,
            );
        }
        // Audio Config を含む Object を受信した session ごとに、最初の 1 回だけ
        // 処理する (途中参加で Audio Config を受信しない場合はスキップされる)。subgroup stream と
        // datagram のどちらで届いても 1 回で済むよう、状態は購読で共有する。
        // 処理済みの世代と自分の session の世代を比べるため、移行前の session の Object が
        // 後から届いても、移行後の session の処理状態を巻き戻さない。
        if let Some(config_bytes) = audio_config.as_deref()
            && claim_audio_config_generation(
                self.audio_config_validated_generation,
                self.session_generation,
            )
        {
            match self.codec {
                AudioCodecKind::Opus => {
                    match shiguredo_moqt::loc::audio_config::OpusHead::parse(config_bytes) {
                        Some(head) => {
                            for warning in validate_audio_config(
                                &head,
                                self.catalog_sample_rate,
                                self.catalog_channels,
                            ) {
                                tracing::warn!("{warning}");
                            }
                        }
                        None => {
                            tracing::warn!(
                                "Failed to parse Audio Config (OpusHead): len={}, head={:02x?}",
                                config_bytes.len(),
                                &config_bytes[..config_bytes.len().min(8)],
                            );
                        }
                    }
                }
                AudioCodecKind::Aac => {
                    // AAC (mp4a.*) の Audio Config は AudioSpecificConfig であり、OpusHead とは
                    // 別の形式である。録画の sample entry は録画器が Audio Config から構築し、
                    // 再生のデコーダは catalog のサンプルレートとチャンネル数で構成する
                    tracing::debug!(
                        "Audio Config (AudioSpecificConfig) is used for MP4 recording: len={}",
                        config_bytes.len(),
                    );
                }
                AudioCodecKind::Other => {
                    tracing::debug!(
                        "Audio Config is not interpreted for codecs other than opus and aac: len={}",
                        config_bytes.len(),
                    );
                }
            }
        }
        if before_boundary {
            // 境界以下の音声は復号しない。復号器は datagram と subgroup stream で 1 つを
            // 共有しており、live の音声を復号したあとに古い音声で状態を進めると、次に
            // 届く live の音声が不連続になるためである (Audio Config は Properties から検証
            // できるため、復号しなくても適用は落ちない)。送出も録画もしない。catch-up の観測へも
            // 渡さない (古い TIMESTAMP で遅れが跳ね、復号器が作り直される)
            return true;
        }
        let Some(decoder) = decoder else {
            return true;
        };
        let pts_us = shiguredo_moqt::loc::timestamp_us(timestamp, timescale);
        // 遅着した古い音声で復号器の状態を進めると、次の音声が不連続になるため、復号前に
        // 順序を判定する。配信時計の補正と遅着を区別するため、分かる限り Object の位置を使う。
        // ロックは await をまたがない (判定だけの同期処理)。
        let (admission, previous_location, previous_pts_us) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let previous_location = delivery_order.last_location;
            let previous_pts_us = delivery_order.last_pts_us();
            (
                delivery_order.admit(location, pts_us),
                previous_location,
                previous_pts_us,
            )
        };
        if admission == AudioDeliveryAdmission::Stale {
            // 境界より後の live の音声が並び替わって届いた場合である (draft-ietf-moq-transport-23
            // §2.2 (Subgroups) / §2.3.1 (Group IDs))。購読より前に publish された音声は
            // 境界の判定で既に落ちている。異常ではないため warn にはしない
            tracing::debug!(
                "Skipping an audio object that is older than the delivered frame: \
                 location={location:?}, last_location={previous_location:?}, \
                 pts_us={pts_us:?}, last_pts_us={previous_pts_us:?}"
            );
            return true;
        }
        // 受信の入口で測った入力の遅れを求めるため、復号へ渡す直前の到着の壁時計を残す。
        // 復号は入力と 1 対 1 で対応するため (Opus は同期、AAC は専用スレッドの完了待ち)、
        // この観測はそのまま復号の出力の観測と対応する
        let arrival_us = crate::wall_clock_us();
        let pcm = match decoder.decode(payload).await {
            Ok(pcm) => pcm,
            Err(e) => {
                tracing::warn!("Audio decode error: {e}, payload_len={}", payload.len());
                return true;
            }
        };
        // 復号の出力が揃った時点で 2 つの時計を読む。壁時計は A/V の観測に使い、
        // 単調時計は再生予約までの待ち時間に使う。プレイヤー側の滞留を A/V の学習に混ぜない。
        let decoded_at = Instant::now();
        let decoded_us = crate::wall_clock_us();
        // サンプルレートとチャンネル数はデコーダの出力を使う。AAC は AudioToolbox の出力が
        // ステレオ固定で catalog の channelConfig と食い違うことがあるが、そのまま再生を
        // 継続する (validate_audio_config の警告と同じ方針)
        let sample_rate = decoder.sample_rate();
        let channels = decoder.channels();
        // 復号の出力が送られた TIMESTAMP からどれだけ遅れて出てきたかを観測する。復号器の
        // 中に溜まった音で遅れが固定されたら、復号器を作り直して live へ戻す。壁時計の
        // TIMESTAMP を持つ音でだけ、受信の入口の入力の遅れ (Object の到着 − TIMESTAMP) を
        // 測って渡す。判定は、出力の遅れから入力の遅れを引いた「復号が足している遅れ」で
        // 行うため、経路が遅いだけの状態では作り直さない
        if let Some(pts_us) = pts_us {
            let now_us = crate::wall_clock_us();
            let lag_us = now_us.saturating_sub(pts_us);
            let input_lag_us = receive_input_lag_us(timestamp, timescale, arrival_us, pts_us);
            // 端末間遅延 (publisher が載せた壁時計の TIMESTAMP から受信まで) を 5 秒に
            // 1 回 debug で出す。relay が peer 窓のぶんだけ送信バッファへデータを溜めて
            // いるとこの値が伸びるため、受信側が広告する窓の大きさの影響を見る診断である。
            // TIMESTAMP が壁時計でない音では測れない (input_lag_us が None)
            if let Some(lag_us) = input_lag_us {
                log_audio_end_to_end_lag(arrival_us, lag_us);
            }
            // ロックは await をまたがない (観測と判定だけの同期処理)
            let (decision, stats) = {
                let mut catch_up = self
                    .catch_up
                    .lock()
                    .expect("audio catch up の lock が poison されていないこと");
                let decision = catch_up.observe(AudioReceiveCatchUpObservation {
                    now_us,
                    lag_us,
                    input_lag_us,
                    duration_us: pcm_duration_us(pcm.len(), usize::from(channels), sample_rate),
                    timestamp_us: pts_us,
                });
                (decision, catch_up.snapshot())
            };
            if decision.rebuild_decoder {
                tracing::info!(
                    "Rebuilding the audio decoder to catch up (lag {}ms, input_lag {}ms, decode_lag {}ms, starts {})",
                    lag_us / 1_000,
                    optional_ms_log(stats.input_lag_ms),
                    optional_ms_log(stats.decode_lag_ms),
                    stats.catch_up_starts,
                );
                if let Err(e) = decoder.reset() {
                    tracing::warn!("Failed to rebuild the audio decoder: {e}");
                }
            }
        }
        let frame = DecodedAudioFrame {
            pcm,
            sample_rate,
            channels,
            location,
            pts_us: pts_us.unwrap_or(0),
            arrival_us,
            decoded_us,
            timestamp_kind,
        };
        self.audio_tx.send(frame, decoded_at)
    }

    /// LOCMAF の音声 Object 1 つを sample 単位で再生経路へ流す
    ///
    /// draft-einarsson-moq-locmaf-02 §7 / §9 / §15: Object を CMAF chunk に戻して demux した
    /// sample を 1 sample ずつ復号・送出・録画する。重複と購読境界の判定は Object 単位で
    /// 行い、規則は LOC 経路 ([`Self::deliver`]) と同じである。
    ///
    /// 音声の OpusHead の catalog との整合は、CMAF Header の dOps から作った OpusHead を
    /// 使って起動時に検証済みである。ここでは Properties を持たない Object をそのまま
    /// 復号する。
    ///
    /// 戻り値は呼び出し側が処理を継続してよいかどうかである (`false` は送出先が閉じた
    /// ことを表す)。
    async fn deliver_locmaf_object(
        &self,
        location: Location,
        samples: &[LocmafSample],
        timescale: u32,
        decoder: Option<&mut AudioDecoder>,
    ) -> bool {
        let (duplicate, before_boundary, boundary) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let duplicate = delivery_order.is_duplicate(Some(location));
            let before_boundary = !duplicate && delivery_order.is_before_boundary(Some(location));
            (duplicate, before_boundary, delivery_order.boundary())
        };
        if duplicate {
            tracing::debug!("Skipping a duplicated LOCMAF audio object: location={location:?}");
            return true;
        }
        if before_boundary {
            tracing::debug!(
                "Skipping a LOCMAF audio object before the subscription boundary: location={location:?}, boundary={boundary:?}"
            );
            return true;
        }

        // 録画は復号の可否に関わらず行う
        if let Some(recorder) = self.recorder {
            record_locmaf_audio_samples(recorder, samples, timescale);
        }
        let Some(decoder) = decoder else {
            return true;
        };
        let Some(first) = samples.first() else {
            return true;
        };
        let first_pts_us = decode_time_us(first.decode_time, timescale);
        let (admission, previous_location, previous_pts_us) = {
            let mut delivery_order = self
                .delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと");
            let previous_location = delivery_order.last_location;
            let previous_pts_us = delivery_order.last_pts_us();
            (
                delivery_order.admit(Some(location), Some(first_pts_us)),
                previous_location,
                previous_pts_us,
            )
        };
        if admission == AudioDeliveryAdmission::Stale {
            tracing::debug!(
                "Skipping a LOCMAF audio object that is older than the delivered frame: location={location:?}, last_location={previous_location:?}, pts_us={first_pts_us}, last_pts_us={previous_pts_us:?}"
            );
            return true;
        }

        for sample in samples {
            let pts_us = decode_time_us(sample.decode_time, timescale);
            let arrival_us = crate::wall_clock_us();
            let pcm = match decoder.decode(&sample.data).await {
                Ok(pcm) => pcm,
                Err(e) => {
                    tracing::warn!("Audio decode error: {e}, payload_len={}", sample.data.len());
                    continue;
                }
            };
            let decoded_at = Instant::now();
            let decoded_us = crate::wall_clock_us();
            let sample_rate = decoder.sample_rate();
            let channels = decoder.channels();
            // LOCMAF の音声の時刻はメディア時刻であるため、壁時計との対応を持たない。
            // 受信の入口の観測も無いため、遅れの観測値はどちらも「未観測」として渡す。
            // ここで `now_us - pts_us` を遅れとして渡すと、epoch でないメディア時刻では
            // 常に巨大な遅れになり、catch-up が毎回デコーダを作り直してしまう。
            let now_us = crate::wall_clock_us();
            // 遅れは「未観測」を表す 0 にする (0 は catch-up の開始条件を満たさない)
            let lag_us = 0;
            let (decision, stats) = {
                let mut catch_up = self
                    .catch_up
                    .lock()
                    .expect("audio catch up の lock が poison されていないこと");
                let decision = catch_up.observe(AudioReceiveCatchUpObservation {
                    now_us,
                    lag_us,
                    input_lag_us: None,
                    duration_us: pcm_duration_us(pcm.len(), usize::from(channels), sample_rate),
                    timestamp_us: pts_us,
                });
                (decision, catch_up.snapshot())
            };
            if decision.rebuild_decoder {
                tracing::info!(
                    "Rebuilding the audio decoder to catch up (lag {}ms, input_lag {}ms, decode_lag {}ms, starts {})",
                    lag_us / 1_000,
                    optional_ms_log(stats.input_lag_ms),
                    optional_ms_log(stats.decode_lag_ms),
                    stats.catch_up_starts,
                );
                if let Err(e) = decoder.reset() {
                    tracing::warn!("Failed to rebuild the audio decoder: {e}");
                }
            }
            let frame = DecodedAudioFrame {
                pcm,
                sample_rate,
                channels,
                location: Some(location),
                pts_us,
                arrival_us,
                decoded_us,
                timestamp_kind: TimestampKind::MediaTime,
            };
            if !self.audio_tx.send(frame, decoded_at) {
                return false;
            }
        }
        true
    }
}

/// PCM (S16 interleaved) の長さをマイクロ秒で返す
///
/// チャンネル数とサンプルレートが 0 のときは 0 を返す。端数は四捨五入する
/// (moqt-js の `numberOfFrames / sampleRate * 1_000_000` を `Math.round` するのと同じ向き)。
fn pcm_duration_us(pcm_len: usize, channels: usize, sample_rate: u32) -> i64 {
    if channels == 0 || sample_rate == 0 {
        return 0;
    }
    let frames = pcm_len / channels;
    i64::try_from(frames)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000_000)
        .saturating_add(i64::from(sample_rate) / 2)
        / i64::from(sample_rate)
}

/// ミリ秒の観測値をログ用の文字列にする
///
/// 測れなかった値 (`None`) は `none` にする。追いつきの観測値は測れない場合があり、そのまま
/// 数を出すと測れなかったことがログから分からなくなるためである。
fn optional_ms_log(value: Option<i64>) -> String {
    value.map_or_else(|| "none".to_string(), |value| value.to_string())
}

/// stream task の終了を待つ上限
///
/// STOP_SENDING を送っても peer が data stream を reset しない場合に、shutdown の完了
/// (録画中は finalize) に到達できなくならないようにするための保険。
const STREAM_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 移行の切替で旧 session の stream task を打ち切ってから回収するまでの上限
///
/// 切替の前に旧世代の stream task が frame / audio の sink へ書かないことを保証するため、
/// `JoinSet::abort_all` のあとに回収する。abort は await 点で効くため、block_in_place で
/// デコード中の task が戻るまでの短い猶予としてこの上限を使う。超えた場合は警告を残して
/// 切替を続ける (残った task は旧 data_plane しか触らない)。移行はまれな出来事であり、
/// この間 main ループが止まることは許容する。
const MIGRATION_STREAM_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// GOAWAY 移行の連鎖を抑える時間窓
///
/// 移行先がまた GOAWAY を返す構成では、移行を無制限に繰り返すと再接続ストームになる。
/// 直近のこの期間に [`MIGRATION_LIMIT_MAX`] 回を超える移行は拒否する。
const MIGRATION_LIMIT_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

/// [`MIGRATION_LIMIT_WINDOW`] の中で許す移行回数
const MIGRATION_LIMIT_MAX: usize = 5;

/// 移行の購読張り直しに失敗したときの再試行で、最初に待つ時間
const MIGRATION_RETRY_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// 移行の購読張り直しに失敗したときの再試行で待つ時間の上限
///
/// 期限が長い場合でも、失敗した移行先へ間隔を空けずに接続し直さないようにする。
const MIGRATION_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_millis(1000);

/// 移行の 1 回の購読張り直しに与える時間の上限
///
/// 残り時間の全部を 1 回の試行に使うと、張り直しがタイムアウトした時点で期限も尽きて
/// 再試行できなくなる。張り直しは SUBSCRIBE の応答待ちだけであり数秒で終わるため、
/// 1 回の試行に上限を設けて再試行の余地を残す。
const MIGRATION_RESUBSCRIBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// catalog の更新を stream task から main ループへ渡すチャネルの容量
///
/// catalog は 1 Group あたり数 Object であり、容量が小さいと埋まった時点で
/// stream task が待つ (送信側の backpressure)。数 Object ぶんの余裕を持たせる。
const CATALOG_CHANNEL_SIZE: usize = 8;

/// request 単位移行タスクが main ループへイベントを渡すチャネルの容量
///
/// 流れるのは移行の結果と、移行後に side session で観測した session イベントだけであり、
/// まとめて届くことはない。詰まった場合は side session の受信を止めて main ループの処理を
/// 待つため、小さな容量で十分である。
const REQUEST_MIGRATION_EVENT_CHANNEL_SIZE: usize = 32;

/// 同一 URL の side session へ再発行の要求を送るチャネルの容量
///
/// side session は同じ URL を指す request の移行を相乗りさせるため、要求が続けて届く
/// ことがある。処理は 1 件ずつであり、詰まった場合は main ループが送信で待つ。少数の
/// 余裕を持たせる。
const SIDE_SESSION_COMMAND_CHANNEL_SIZE: usize = 8;

/// 同時に処理する data stream 数の上限
///
/// 音声は 1 object = 1 stream、映像は 1 group = 1 stream で届く。制限しないと
/// デコードが CPU を使い切り、同じ runtime で動く QUIC エンドポイントの I/O が
/// 飢えて受信パケットが落ちる。
const MAX_CONCURRENT_STREAMS: usize = 4;
use shiguredo_moqt::error::{PublishDoneKind, publish_done_kind};
use tokio_moq::MigrationDeadline;
use tokio_moq::MigrationLimiter;
use tokio_moq::MigrationScope;
use tokio_moq::RetryPolicy;
use tokio_moq::Transport;
use tokio_moq::error::TransportError;
use tokio_moq::error::{normalize_publish_done_code, session_error_code};
use tokio_moq::moqt_client::{
    ClientEvent, DataPlaneHandle, FetchHeaderRegistration, FetchHeaderResolution, MoqtClient,
    StreamRead, SubscribeResult,
};
use tokio_moq::multipath::MultipathOptions;
use tokio_moq::transport;
use tokio_moq::webtransport::WtSessionState;

/// カタログから取得したビデオトラック情報
struct VideoTrackInfo {
    /// 購読に使う namespace
    ///
    /// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は track が宣言した namespace が
    /// catalog track の namespace を上書きすると定めるため、宣言があればそれを使う。
    namespace: TrackNamespace,
    track_name: String,
    codec: String,
    width: u32,
    height: u32,
    fps: f64,
    /// LOC packaging の Object を MOQT Stream へ割り当てるモード
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging
    /// metadata): `packagingMetadata` の `streamMapping` で通知される。キーが無い場合は
    /// `group` である。
    stream_mapping: StreamMapping,
    /// LOCMAF の track の再構成情報 (loc packaging の track は `None`)
    ///
    /// 保護された track は復号しないが、CENC の per-sample 情報を保持したまま録画するため
    /// ここに残る。
    locmaf: Option<Arc<LocmafTrack>>,
    /// CENC で保護された track か
    ///
    /// カタログの `contentProtectionRefIDs` と CMAF Header の `tenc` の両方が保護を示す
    /// 場合だけ `true` になる (draft-ietf-moq-cmsf-01 §4.1.2 / §4.2)。保護された track は
    /// 復号できないため再生せず、購読と録画だけを行う。
    protected: bool,
}

/// カタログから取得した音声トラック情報
struct AudioTrackInfo {
    /// 購読に使う namespace (解決の規則は [`VideoTrackInfo::namespace`] と同じ)
    namespace: TrackNamespace,
    track_name: String,
    codec: String,
    samplerate: u32,
    channel_config: String,
    /// LOCMAF の track の再構成情報 (loc packaging の track は `None`)
    locmaf: Option<Arc<LocmafTrack>>,
    /// CENC で保護された track か (規則は [`VideoTrackInfo::protected`] と同じ)
    protected: bool,
}

/// 停滞の切り分け用の診断ログを出すかどうか。
///
/// `MOQT_STREAM_DIAG=1` を設定したときだけ有効にする。100ms ごとに
/// 受信ループの内訳を出すため、常時有効にすると計測そのものが結果を歪める。
fn stream_diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MOQT_STREAM_DIAG").is_ok_and(|v| v == "1"))
}

/// 終了コード付きでセッションを閉じ、結果をログに残す
///
/// 失敗しても `?` では伝播させない (閉じた事実を `Session closed: {:#x} {}` の形式で
/// 記録して終了する)。呼び出し側は「送信して閉じた」ことを `session_terminated` に反映する。
async fn close_session(client: &mut MoqtClient, termination: SessionError) {
    if let Err(e) = client
        .close(termination.code, termination.reason.clone())
        .await
    {
        tracing::warn!("Failed to close session: {e}");
    }
    tracing::warn!(
        "Session closed: {:#x} {}",
        termination.code,
        termination.reason,
    );
}

/// 正常終了の後始末で STOP_SENDING を送るか
///
/// peer が subscription / session を終了させた場合 (購読は既に Terminated で、
/// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) により
/// STOP_SENDING は拒否される) と、自側で終了コード付きに閉じた場合 (session が
/// Closing / Closed で状態機械に拒否される) は送らない。
/// GOAWAY は subscription state に影響しないため、この条件には含めない。
fn should_stop_sending(peer_ended: bool, session_terminated: bool) -> bool {
    !peer_ended && !session_terminated
}

/// shutdown 時の STOP_SENDING 対象を判定する
///
/// 対象は「まだ active な購読」のみである。PUBLISH_DONE を受けた購読
/// (`active_requests` から外れた request id) と、`video_request_id` などを参照できても
/// 終端済みで active でない購読は、`Session::stop_sending` が Terminated を拒否するため
/// 対象外にする (STOP_SENDING 失敗の警告を再発させない)。全部 media track が恒久終了して
/// `peer_ended` を立てる終了経路では `should_stop_sending` が偽になるため、外側の
/// 全体ゲートで送らない。残った catalog は session close で終わる。
fn stop_sending_targets(
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    catalog_request_id: Option<u64>,
    active_requests: &HashSet<u64>,
) -> Vec<(TrackKind, u64)> {
    let mut targets = Vec::new();
    if let Some(rid) = video_request_id
        && active_requests.contains(&rid)
    {
        targets.push((TrackKind::Video, rid));
    }
    if let Some(rid) = audio_request_id
        && active_requests.contains(&rid)
    {
        targets.push((TrackKind::Audio, rid));
    }
    if let Some(rid) = catalog_request_id
        && active_requests.contains(&rid)
    {
        targets.push((TrackKind::Catalog, rid));
    }
    targets
}

/// 全 media track が恒久的に終了し、移行待ちも無いか
///
/// catalog だけが残っていても media が無ければパイプラインを終える (catalog の終了では
/// media が終了した扱いにしない)。media の移行待ち (`migration_pending_tracks` の Video /
/// Audio) がある間は、移行先で再開する可能性があるため終えない。catalog が GoingAway で
/// `migration_pending_tracks` に載っていても、この判定には影響しない。
///
/// 購読していない track (`subscribe_video` / `subscribe_audio` が偽) は、終了を待たずに
/// 終了済みとして扱う。
fn all_media_tracks_ended(
    subscribe_video: bool,
    subscribe_audio: bool,
    permanently_ended_tracks: &HashSet<TrackKind>,
    migration_pending_tracks: &HashSet<TrackKind>,
) -> bool {
    let video_done = permanently_ended_tracks.contains(&TrackKind::Video);
    let audio_done = permanently_ended_tracks.contains(&TrackKind::Audio);
    let media_done = (video_done || !subscribe_video) && (audio_done || !subscribe_audio);
    let media_migration_pending = migration_pending_tracks
        .iter()
        .any(|kind| matches!(kind, TrackKind::Video | TrackKind::Audio));
    media_done && !media_migration_pending
}

/// 正常終了の後始末で GOAWAY と正常 close (`close(0, "")`) を送るか
///
/// 自側で終了コード付きに閉じた場合は送らない (閉じた session への送信は拒否され、
/// 誤解を招く警告ログになる)。
fn should_close_gracefully(session_terminated: bool) -> bool {
    !session_terminated
}

/// LOC Properties の書式違反を受けてセッション終了を main ループへ依頼する
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は書式違反の受信を
/// セッション終了の対象とする MUST を定める。Properties の解釈経路 (`deliver` 系) は
/// [`request_session_termination_for_decode_error`] の分類対象外であり、
/// `MessageError::data_plane_session_termination_code` で終了コードを決める
/// (Object の直列化の破損は MALFORMED_OBJECT / MALFORMED_KEY_VALUE などに写る)。
///
/// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1 (Malformed
/// Tracks) 条件 9 の malformed Track はここへ渡さない ([`skip_object_on_properties_error`]
/// が Object を捨てるだけに留める)。セッション終了を依頼された場合、呼び出し側はこの後
/// その stream の処理を打ち切る。transport close を送出できるのは `MoqtClient` を所有する
/// main ループだけであり (`DataPlaneHandle` は `Session` しか共有していない)、stream task から
/// 直接 `Session::close` を呼ぶと main ループが `SessionEvent::CloseSession` を観測できない
/// まま accept 分岐が接続クローズを拾い、`Session closed: ...` のログが落ちる。そのため終了
/// コードと理由を渡し、close は I/O 層である main ループが行う。
///
/// `try_send` が失敗するのは、別の終了依頼が既に積まれている (容量 1 のため理由を問わず
/// 2 件目は入らない) か、main ループが受信ループを終えて受信側を drop した場合である。
/// 複数の stream が同時に失敗した場合は最初の 1 件のコードで閉じる。受信ループの終了後は
/// join の前に 1 件だけ回収し、それ以降に届いた依頼は破棄される。
fn request_session_termination(
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
    error: &MessageError,
) {
    // データプレーンの decode エラーは Object のシリアライズ単位で分類する
    // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
    let code = error
        .data_plane_session_termination_code()
        .unwrap_or(shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION);
    let reason = error.reason();
    if termination_tx
        .try_send(SessionError::new(code, reason))
        .is_err()
    {
        tracing::debug!("Session termination is already requested or the main loop has stopped");
        return;
    }
    tracing::warn!("Closing session on LOC property error: {code:#x} {reason}");
}

/// Properties の再 decode 失敗を分類し、この Object を捨てて配送を続けるかを返す
///
/// 返り値は「この Object だけを捨てて配送を続けるか」である。
///
/// - `MalformedTrack`: draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) /
///   §12.1 (Malformed Tracks) 条件 9 の malformed Track は、セッション終了ではなく同じ
///   Track の購読 / fetch の cancel を求める。Session の data plane が同じ Object Properties
///   を decode して既に cancel しているため、ここでセッションを閉じると無関係な Track まで
///   巻き込む。セッション終了は依頼せず、`true` を返してこの Object を捨てる
/// - それ以外: draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の書式違反で
///   あり、[`request_session_termination`] へ渡して `false` を返す (配送を打ち切る)
///
/// どちらの場合もアプリへは配送しない (Properties を解釈できない Object は正しい表示時刻や
/// コーデック設定を持たない)。
fn skip_object_on_properties_error(
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
    error: &MessageError,
) -> bool {
    if let MessageError::MalformedTrack(reason) = error {
        tracing::warn!("Skipping an object of a malformed track: {reason}");
        return true;
    }
    request_session_termination(termination_tx, error);
    false
}

/// data stream の decoder が返した復号エラーを受けてセッション終了を main ループへ依頼する
///
/// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) / §11.1.2 (Object Properties) の
/// MUST に従い、不正な header / Object / Properties はセッション終了を要求する。
/// `UnexpectedEof` と `MalformedTrack` は
/// [`shiguredo_moqt::error::MessageError::data_stream_termination_code`] が `None` を返すため依頼しない
/// (前者はデータ不足として decoder が吸収し、後者は §12.1 の cancel 対象である)。
fn request_session_termination_for_decode_error(
    termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
    error: &MessageError,
) {
    let Some(code) = error.data_stream_termination_code() else {
        return;
    };
    let reason = error.reason();
    if termination_tx
        .try_send(SessionError::new(code, reason))
        .is_err()
    {
        tracing::debug!("Session termination is already requested or the main loop has stopped");
        return;
    }
    tracing::warn!("Closing session on data stream decode error: {code:#x} {reason}");
}

/// peer request を拒否するときの REQUEST_ERROR コードと理由を返す
///
/// draft-ietf-moq-transport-23 §9.8 (PUBLISH): "A subscriber receiving a PUBLISH for a Track
/// it does not wish to receive SHOULD send PUBLISH_ERROR with error code UNINTERESTED"。
/// PUBLISH_ERROR は §1.5 (Response Message Naming) の shorthand で wire 上は REQUEST_ERROR
/// である。UNINTERESTED (0x20) は PUBLISH / PUBLISH_NAMESPACE への応答用 (§12.3) であり、
/// それ以外の request は従来どおり NOT_SUPPORTED とする。
fn request_rejection(message: &ControlMessage) -> (u64, &'static str) {
    match message {
        ControlMessage::Publish(_) => (
            shiguredo_moqt::error::REQUEST_UNINTERESTED,
            "subscriber is not interested in this track",
        ),
        _ => (
            shiguredo_moqt::error::REQUEST_NOT_SUPPORTED,
            "subscriber does not serve requests",
        ),
    }
}

/// SUBSCRIBE_TRACKS の結果として届いた PUBLISH を受理するか
///
/// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter) は、PUBLISH が
/// 起因する namespace 購読の Request ID を運ぶ。自側が送った SUBSCRIBE_TRACKS の Request ID と
/// 一致する場合だけ受理する。SUBSCRIBE_TRACKS を送っていない状態や、値が一致しない PUBLISH は
/// 従来どおり不要な PUBLISH として拒否する。
fn accepts_subscribe_tracks_publish(publish: &Publish, tracks_request_id: Option<u64>) -> bool {
    match tracks_request_id {
        Some(request_id) => publish.parameters.subscribe_tracks_id() == Some(request_id),
        None => false,
    }
}

/// 既に SUBSCRIBE している Full Track Name の PUBLISH か
///
/// `subscribed` は catalog / 映像 / 音声で購読している Full Track Name の一覧である。
/// 同じ Track を SUBSCRIBE と PUBLISH の両方で購読すると同じ Object を 2 系統で受け取るため、
/// 重複を判別して Object を捨てるために使う。
fn is_already_subscribed_publish(
    publish: &Publish,
    subscribed: &[(TrackNamespace, Vec<u8>)],
) -> bool {
    subscribed.iter().any(|(namespace, track_name)| {
        namespace == &publish.track_namespace && track_name == &publish.track_name
    })
}

/// session で共有する保留バッファ
///
/// Track Alias 未確立の Subgroup ストリームを保持するバッファは、session (run) スコープで
/// 1 つ共有する。stream task ごとに持つと per-session の上限が per-stream の上限としてしか
/// 働かないためである。各 stream task は自分の entry の識別子を保持し、
/// [`shiguredo_moqt::pending_subgroup_buffer::PendingSubgroupBuffer::take_ready_for`] で
/// 自分の通知だけを引き取る。
type SharedPendingSubgroupBuffer = std::sync::Arc<tokio::sync::Mutex<PendingSubgroupBuffer>>;

/// data stream の同時処理枠
///
/// `MAX_CONCURRENT_STREAMS` 本を上限に stream task が 1 枠ずつ保持する。CPU を使わない
/// 待機 (PUBLISH の到着を待つ fill の保留) の間は [`StreamSlot::release`] で枠を手放し、
/// 待機が明けたら [`StreamSlot::reacquire`] で取り直す。枠を保持したまま待つと、保留が
/// 上限本そろったときに他の stream の処理が保留の期限まで止まるためである。手放している
/// 間もセマフォの総数は変わらないので、同時に処理する stream 数は上限を超えない。
struct StreamSlot {
    /// 枠の総数を管理するセマフォ (session スコープで共有)
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    /// 現在保持している枠 (手放している間は `None`)
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl StreamSlot {
    fn new(
        semaphore: std::sync::Arc<tokio::sync::Semaphore>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        Self {
            semaphore,
            permit: Some(permit),
        }
    }

    /// 枠を手放す
    fn release(&mut self) {
        self.permit = None;
    }

    /// 手放した枠を取り直す
    async fn reacquire(&mut self) {
        if self.permit.is_some() {
            return;
        }
        // セマフォは session の生存中に close されないため、取得の失敗は起こらない
        self.permit = Some(
            std::sync::Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .expect("stream slot semaphore must not be closed"),
        );
    }
}

/// FETCH 応答の配送先の対応表
///
/// 自側が発行した FETCH と、catalog 購読の fill fetch の Request ID から配送先を引く。
/// request 単位移行の side session では再発行のたびに新しい Request ID を足すため、
/// 移行タスクと複数の stream task から `Arc<Mutex<...>>` で共有する。ロックは await を
/// またがない短い処理に限る。
type SharedFetchTargets = std::sync::Arc<std::sync::Mutex<HashMap<u64, FetchTarget>>>;

/// FETCH 応答の対応表をロックする
///
/// ロックの失敗 (poison) はプログラムの不具合であり、受信を続けても正しい配送ができない
/// ため `expect` で停止する。ロックを保持したまま await しないこと。
fn lock_fetch_targets(
    fetch_targets: &SharedFetchTargets,
) -> std::sync::MutexGuard<'_, HashMap<u64, FetchTarget>> {
    fetch_targets
        .lock()
        .expect("fetch targets lock is not poisoned")
}

/// data stream の処理タスクが使う購読の状態
///
/// stream ごとに変わる値 (stream そのもの、処理枠、stream 番号) はタスク起動時に別引数で
/// 渡し、購読で 1 つだけ作る状態とチャネルをここへまとめる。stream task はこの構造体を
/// 所有するため、タスクの生存中は参照が有効である。
struct StreamTaskContext {
    /// 受信した data stream を Session へ登録するためのハンドル
    data_plane: DataPlaneHandle,
    /// Track Alias から track 種別を引く表 (session 移行のたびに差し替える)
    track_map: HashMap<u64, TrackKind>,
    /// 自側が発行した FETCH の配送先 (Request ID → 配送先)
    fetch_targets: SharedFetchTargets,
    /// 映像の codec (catalog の値)
    video_codec: Option<String>,
    /// 音声の codec (catalog の値)
    audio_codec: Option<String>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    audio_params: Option<(u32, u8)>,
    /// デコード済み映像フレームの送り先
    frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    audio_tx: AudioFrameSender,
    /// このタスクが処理する stream の通し番号
    stream_num: u64,
    /// 表示待ちの映像フレーム数
    display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// 映像の復号順の判定 (購読で 1 つ共有する)
    video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// 映像の購読境界と送出順の判定 (購読で 1 つ共有する)
    video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// object モードの並べ替えと復号器の共有状態 (購読で 1 つ共有する)
    object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    group_switch: GroupSwitchHandle,
    /// 音声デコーダ (購読で 1 つ共有する)
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// Audio Config の処理を試みた session の世代 (購読で 1 つ共有する)
    audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// このタスクが読む session の世代
    session_generation: u64,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置 (再購読の Location Filter に使う)
    last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// カタログの Object を main ループへ渡すチャネル
    catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog の圧縮方式
    catalog_compression: Option<MsfCompression>,
    /// Track Alias 未確立の Subgroup ストリームの保留バッファ
    pending_subgroups: SharedPendingSubgroupBuffer,
    /// 再生するか
    playback: bool,
    /// 録画先 (`--mp4` 指定時のみ)
    recorder: Option<RecorderSender>,
    /// LOCMAF の映像 track の再構成情報 (locmaf を購読しない場合は `None`)
    locmaf_video: Option<std::sync::Arc<LocmafTrack>>,
    /// LOCMAF の音声 track の再構成情報 (locmaf を購読しない場合は `None`)
    locmaf_audio: Option<std::sync::Arc<LocmafTrack>>,
    /// LOCMAF の映像 track が対応外になったことを共有する状態
    locmaf_video_unsupported: Option<std::sync::Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_audio_unsupported: Option<std::sync::Arc<crate::locmaf::LocmafUnsupportedTrack>>,
}

/// 受け入れた data stream の処理タスクを起動する。
///
/// `permit` はこの stream の処理枠である。タスクの終了時に手放すので、
/// 処理中は同時実行数が `MAX_CONCURRENT_STREAMS` を超えない。
fn spawn_stream_task(
    join_set: &mut tokio::task::JoinSet<()>,
    task_monitor: &tokio_metrics::TaskMonitor,
    stream: transport::RecvStream,
    permit: tokio::sync::OwnedSemaphorePermit,
    stream_slots: &std::sync::Arc<tokio::sync::Semaphore>,
    context: StreamTaskContext,
) {
    let slots = std::sync::Arc::clone(stream_slots);
    join_set.spawn(task_monitor.clone().instrument(async move {
        let mut slot = StreamSlot::new(slots, permit);
        handle_incoming_stream(stream, &mut slot, &context).await;
        // stream の処理が終わるまで枠を保持する
        drop(slot);
    }));
}

/// トラック種別 (data stream 処理で使用)
#[derive(PartialEq, Eq, Debug, Clone, Copy, Hash)]
enum TrackKind {
    Video,
    Audio,
    /// カタログトラック
    ///
    /// 購読は LARGEST_OBJECT の取得と、以後に配られるカタログ (独立カタログと delta) の
    /// 受信に使う (draft-ietf-moq-msf-02 §5 (Catalog))。購読で届くカタログは、stream task が
    /// 読み出した Object を main ループへ渡し、`MsfCatalogReceiver` を所有する main ループが
    /// MSF の配置規則で適用する。
    Catalog,
    /// SUBSCRIBE_TRACKS の結果として受理した PUBLISH の購読
    ///
    /// この example は catalog が示す映像・音声だけを再生するため、namespace prefix の
    /// 購読で増えた track の Object は再生・録画に使わない。alias の解決と stream の会計は
    /// Session に任せ、受信した Object は読み捨てる。
    Discard,
}

/// 移行先の session で張り直す購読の指定
///
/// catalog は PUBLISH_DONE で恒久終了した場合 (最後の `catalog_state` を使う場合) は
/// `None` になる。
#[derive(Clone)]
struct ResubscribePlan {
    /// catalog track の namespace (購読する場合)
    catalog_namespace: Option<TrackNamespace>,
    /// 映像トラック (購読する場合)
    video: Option<SubscribeTarget>,
    /// 音声トラック (購読する場合)
    audio: Option<SubscribeTarget>,
    /// 張り直す SUBSCRIBE に載せる RENDEZVOUS_TIMEOUT (ミリ秒)
    ///
    /// publisher が一時的に居なくなった場合に relay が購読を保持する時間である。
    /// 起動時と同じ値を移行先・再発行先でも使う (draft-ietf-moq-transport-23 §9.19.6)。
    rendezvous_timeout_ms: u64,
}

/// 購読する track の指定
#[derive(Clone)]
struct SubscribeTarget {
    /// 購読に使う namespace
    namespace: TrackNamespace,
    /// track 名
    track_name: Vec<u8>,
}

/// メディア FETCH を再発行するための指定
///
/// request stream の GOAWAY は request 単位の移行を求める (draft-ietf-moq-transport-23
/// §9.2 (GOAWAY))。FETCH は同じ要求内容で発行し直す必要があるため、発行時の namespace /
/// track name とメッセージパラメータ (要求 range を含む) を Request ID とともに保持する。
/// 仕様は draft 由来であり将来変更されうる。
#[derive(Clone)]
struct FetchRequestTarget {
    /// FETCH を発行する track の指定 (namespace と track name)
    target: SubscribeTarget,
    /// FETCH に載せたメッセージパラメータ (要求 range を含む)
    parameters: MessageParameters,
}

/// 張り直した購読の結果
///
/// catalog は `plan.catalog_namespace` が `None` (PUBLISH_DONE で恒久終了した場合) の
/// 場合は `None` になり、最後の `catalog_state` を使う。
struct Resubscribed {
    /// catalog の購読 (購読する場合)
    catalog: Option<SubscribeResult>,
    /// 映像の購読 (購読する場合)
    video: Option<SubscribeResult>,
    /// 音声の購読 (購読する場合)
    audio: Option<SubscribeResult>,
    /// 移行先で発行した FETCH の対応表 (Request ID → 配送先)
    ///
    /// Request ID は session ごとに払い出されるため、旧 session の対応表は移行先では
    /// 使えない。移行に成功した時点でこの表へ差し替える
    fetch_targets: HashMap<u64, FetchTarget>,
    /// 移行先で発行した FETCH の再発行に必要な指定 (Request ID → 要求内容)
    ///
    /// 移行先の Request ID で request stream の GOAWAY が届いたときに、同じ要求を
    /// 発行し直せるようにする
    fetch_requests: HashMap<u64, FetchRequestTarget>,
}

/// GOAWAY による移行開始時の plan 組み立てと、恒久終了扱いにする終了待ち entry の列挙
///
/// `base` は起動時の購読指定である。plan は次の規則で構成する。
///
/// - `permanently_ended_tracks` に含まれる track (cleanup 完了済みの恒久終了) は
///   plan から除外する。catalog が恒久終了した場合は catalog の購読も張り直さず、
///   最後の `catalog_state` を使う (`ResubscribePlan.catalog_namespace` を `None` にする)
/// - 終了待ち entry (`pending`) の disposition も参照する。`TrackEnded` / `Error` の
///   entry は plan から除外し、返り値の `resolve_as_ended` に載せて呼び出し側が
///   `permanently_ended_tracks` へ移して entry を解消させる (移行開始から cleanup 完了まで
///   の窓で plan に載せないため)。`GoingAway` の entry は plan に含める (移行先で張り
///   直すため; base は恒久終了でない限り plan に載っている)。`GoingAway` の entry の
///   解消は移行成功時に行う
///
/// draft-ietf-moq-transport-23 §12.4 の status code による track の恒久終了を移行経路で
/// 侵入させないための規則である。
fn plan_for_migration(
    base: &ResubscribePlan,
    permanently_ended_tracks: &HashSet<TrackKind>,
    pending: &HashMap<u64, (TrackKind, PublishDoneKind)>,
) -> (ResubscribePlan, Vec<(u64, TrackKind)>) {
    // cleanup 完了済みの恒久終了と、終了待ち entry の TrackEnded / Error を plan から
    // 外す対象として集める
    let mut exclude_kinds: HashSet<TrackKind> = HashSet::new();
    let mut resolve_as_ended: Vec<(u64, TrackKind)> = Vec::new();
    for kind in permanently_ended_tracks {
        exclude_kinds.insert(*kind);
    }
    for (request_id, (kind, disposition)) in pending {
        // SUBSCRIBE_TRACKS の結果として受理した PUBLISH は移行先で張り直さない。
        // track の恒久終了として記録すると媒体トラックの終了判定に混ざるため、
        // 計画からは外すだけにする (移行成功時に publish_done_pending ごと破棄される)
        if *kind == TrackKind::Discard {
            continue;
        }
        match disposition {
            PublishDoneKind::TrackEnded | PublishDoneKind::Error => {
                // 新たに恒久終了扱いにする track (既に恒久終了済みなら 2 つ目以降の
                // PUBLISH_DONE で解消だけ起こる) を解消対象に載せる。cleanup 完了を
                // 待たずに plan から外す
                exclude_kinds.insert(*kind);
                resolve_as_ended.push((*request_id, *kind));
            }
            PublishDoneKind::GoingAway => {
                // plan に含める (base が恒久終了でなければ載る)
            }
        }
    }
    let plan = ResubscribePlan {
        catalog_namespace: if exclude_kinds.contains(&TrackKind::Catalog) {
            None
        } else {
            base.catalog_namespace.clone()
        },
        video: if exclude_kinds.contains(&TrackKind::Video) {
            None
        } else {
            base.video.clone()
        },
        audio: if exclude_kinds.contains(&TrackKind::Audio) {
            None
        } else {
            base.audio.clone()
        },
        rendezvous_timeout_ms: base.rendezvous_timeout_ms,
    };
    (plan, resolve_as_ended)
}

/// request stream の GOAWAY を受けた request の再発行の可否
///
/// 終端済み購読 (終了待ち entry あり / tick 解消済み) が request stream の GOAWAY を後着
/// させたときの判定を 1 か所にまとめる (`publish_done_pending` が tick で空になった後に
/// 判定しても状態が崩れないよう、`permanently_ended_tracks` も参照する)。
///
/// - `permanently_ended_tracks` に含まれる track は恒久終了したため再発行しない
///   (`None` を返す)
/// - 終了待ち entry の disposition が `TrackEnded` / `Error` の request は恒久終了のため
///   再発行しない。entry は解消しない (cleanup 経路と後続の plan 組み立ての disposition
///   参照を維持する)
/// - 終了待ち entry の disposition が `GoingAway` の request と、entry が無い request
///   (Established または tick 解消済みの移行待ち) は再発行する
fn reissue_request_target(
    kind: TrackKind,
    pending: Option<PublishDoneKind>,
    permanently_ended_tracks: &HashSet<TrackKind>,
) -> Option<TrackKind> {
    if permanently_ended_tracks.contains(&kind) {
        return None;
    }
    match pending {
        Some(PublishDoneKind::TrackEnded) | Some(PublishDoneKind::Error) => None,
        Some(PublishDoneKind::GoingAway) | None => Some(kind),
    }
}

/// request の再発行の前に STOP_SENDING を送るか
///
/// `Session::stop_sending` は Terminated を拒否するため、PUBLISH_DONE 済みの購読 (終了待ち
/// entry が残っている場合) と、tick で解消済みの移行待ち (`migration_pending_tracks` に
/// 載っている kind) には送らない (STOP_SENDING 失敗の警告を再発させない)。Established の通常
/// 再発行では送る。`permanently_ended_tracks` に含まれる track は再発行しないため
/// 判定対象外である (安全側として送らない)。
fn reissue_send_stop_sending(
    pending: Option<PublishDoneKind>,
    permanently_ended_tracks: &HashSet<TrackKind>,
    migration_pending_tracks: &HashSet<TrackKind>,
    kind: TrackKind,
) -> bool {
    if permanently_ended_tracks.contains(&kind) {
        return false;
    }
    // 移行待ち (tick 解消済み) の subscription は PUBLISH_DONE 受信時点で Terminated に
    // 遷移しているため、送っても拒否される
    match pending {
        Some(PublishDoneKind::TrackEnded) | Some(PublishDoneKind::Error) => false,
        Some(PublishDoneKind::GoingAway) => false,
        None if migration_pending_tracks.contains(&kind) => false,
        None => true,
    }
}

/// GOAWAY または transport drain による再購読の経路
#[derive(Debug, Clone, Copy)]
enum ResubscribeRoute {
    /// session 移行。旧 session の stream task を止めて新しい data plane へ切り替える経路
    SessionMigration,
    /// request stream 単位の再発行。同じ session で購読を張り直す経路
    RequestReissue,
}

/// 再購読で購読の境界の候補になる位置
///
/// どちらを使うかは経路で決まる ([`select_video_subscription_boundary`])。どちらも
/// `Option<Location>` であり、呼び出し側で取り違えても型では検出できないため、名前付きの
/// フィールドで渡す。
#[derive(Debug, Clone, Copy)]
struct VideoBoundaryCandidates {
    /// 再購読の開始時に Location Filter へ渡した開始位置
    snapshot: Option<Location>,
    /// 再購読の完了後に読み直した最後の受信位置
    ///
    /// session 移行では旧 session の stream task を止めて切り替える直前、request stream 単位の
    /// 再発行では再発行の完了後に読み直した値である。
    reread: Option<Location>,
}

/// 再購読のあとに映像へ適用する購読の境界の候補を選ぶ
///
/// GOAWAY または transport drain による再購読では、新しい `SUBSCRIBE_OK` の Largest Object を
/// 境界にしない。Largest Object は「publisher がそのメッセージを処理した時点で、その Track で
/// 最大の Location」であるため (draft-ietf-moq-transport-23 §3.1.4 (Largest Object))、移行中・
/// 再発行中に publish された Object を境界以下として捨ててしまう。境界は経路ごとに次の位置を
/// 使う。
///
/// - session 移行は、旧 session の stream task を止めて新しい data plane へ切り替える直前に
///   `last_received_locations` から読み直した値 (`reread`) を使う。再購読の開始時に
///   Location Filter へ渡したスナップショット (`snapshot`) を使うと、移行中に旧 session で
///   受信した Object を新しい購読の再送分として送出し直す
/// - request stream 単位の再発行は、再発行の前に取得した最後に受信した Location
///   (`snapshot`) を使う。`record_last_location` は Object の送出前に記録するため、再発行の
///   完了後に読み直した値を境界にすると、記録済みだがまだ送出していない Object を境界以下
///   として落とす競合がある
///
/// この選択は `VideoDeliveryOrder::advance_boundary` に渡され、境界は後退しない。記録が
/// 送出前に行われるため、切り替え直前に記録された Object が送出されないまま境界以下になる
/// 競合は残るが、対象は高々数 Object である。
///
/// draft 由来の仕様に依存する判断であり、将来変更される可能性がある。
fn select_video_subscription_boundary(
    route: ResubscribeRoute,
    candidates: VideoBoundaryCandidates,
) -> Option<Location> {
    match route {
        ResubscribeRoute::SessionMigration => candidates.reread,
        ResubscribeRoute::RequestReissue => candidates.snapshot,
    }
}

/// track ごとに最後に受信した Object の Location
///
/// セッション移行では、再購読の Location Filter を「最後に届いた Object の位置」から
/// 始めることで、移行中に publish された Object の取りこぼしを抑える
/// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER
/// Parameter) Table 6 の Type 0x02 (Absolute Start))。Object は各 stream task が配送経路へ
/// 流すため、`Arc<Mutex<...>>` で共有し、配送のたびに最大値を記録する。
///
/// 記録するのは「配送経路へ流した Object」に限る。フィルタで落とした Object や payload を
/// 持たない Object は、再開位置として意味を持たないため記録しない。購読の境界以下として
/// 送出しなかった Object も、購読より前に publish された分を含むため再購読の開始位置として
/// 記録する。Group ID / Object ID は単調に増えるとは限らない (Group Order が降順の
/// publisher もいる) ため、単純な代入ではなく最大値を残す。`Location` の順序は
/// (group_id, object_id) の辞書順である (§8.2)。
///
/// draft 由来の仕様に依存する値であり、将来変更される可能性がある。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LastReceivedLocations {
    /// catalog track で最後に受信した Object の Location
    catalog: Option<Location>,
    /// 映像 track で最後に受信した Object の Location
    video: Option<Location>,
    /// 音声 track で最後に受信した Object の Location
    audio: Option<Location>,
}

impl LastReceivedLocations {
    /// 指定した track 種別の最後の Location を返す
    fn get(&self, kind: TrackKind) -> Option<Location> {
        match kind {
            TrackKind::Catalog => self.catalog,
            TrackKind::Video => self.video,
            TrackKind::Audio => self.audio,
            // SUBSCRIBE_TRACKS 由来の購読は再開位置を使わない
            TrackKind::Discard => None,
        }
    }

    /// 受信した Object の Location を記録する
    ///
    /// 同じ track で既に記録した位置より新しい場合だけ更新する。
    fn record(&mut self, kind: TrackKind, location: Location) {
        let slot = match kind {
            TrackKind::Catalog => &mut self.catalog,
            TrackKind::Video => &mut self.video,
            TrackKind::Audio => &mut self.audio,
            // 購読の再開に使わない track は位置を記録しない
            TrackKind::Discard => return,
        };
        *slot = Some(match *slot {
            Some(current) => current.max(location),
            None => location,
        });
    }
}

/// track ごとの最後の Location を共有状態へ記録する
///
/// stream task と main ループの両方から呼ぶ。ロックは await をまたがない短い同期処理で
/// 完結するため `std::sync::Mutex` を使う (`AudioReceiveCatchUp` などと同じ方針)。
fn record_last_location(
    last_locations: &std::sync::Mutex<LastReceivedLocations>,
    kind: TrackKind,
    location: Location,
) {
    last_locations
        .lock()
        .expect("last locations の lock が poison されていないこと")
        .record(kind, location);
}

/// 移行先の session で購読を張り直す
///
/// catalog は FILL_PARAMETERS 付き SUBSCRIBE で張り直す (draft-ietf-moq-msf-02 §5 (Catalog)
/// が catalog の取得に求める経路)。映像は SUBSCRIBE のあとに SUBSCRIBER_PRIORITY の
/// REQUEST_UPDATE を送る (起動時と同じ手順)。音声は SUBSCRIBE だけである。
/// 映像だけ、購読のあとに直近 Group の FETCH を発行する (起動時と同じ手順)。音声の明示
/// FETCH は発行しない。
///
/// `last_locations` は前の session で最後に受信した Object の位置である。映像と音声は
/// これを Location Filter の Absolute Start (0x02) として SUBSCRIBE に載せ、移行中に
/// publish された Object を取得し直す (draft-ietf-moq-transport-23 §3.3.1 / §9.19.9。
/// draft 由来の仕様であり将来変更されうる)。位置が分からない場合 (まだ 1 つも配送して
/// いない) はフィルタを載せず、起動時と同じ「購読後の live のみ」になる。
///
/// catalog だけは位置を使わない。catalog は「最新の完全なカタログと、それに続く delta」を
/// 状態へ適用し続ける必要があり (draft-ietf-moq-msf-02 §5 (Catalog))、移行中に更新が
/// 抜けた場合に delta だけを再開すると状態が壊れる。起動時と同じ Next Object の購読に
/// 戻し、移行後に publish される次のカタログ (独立カタログまたは delta) を受け直す。
/// なお移行後の fill fetch stream は受信ループの stream task が読み捨てるため (起動時の
/// `receive_catalog` だけが fill を読む)、移行直後の完全なカタログの再取得は次の publish に
/// 依存する。この制約は移行前からあるものであり、本変更では広げていない。
///
/// track alias は peer が SUBSCRIBE_OK で決めるため、起動時と同じ値になる保証はない。
/// 返った alias で `track_map` を更新するのは呼び出し側の責務である。
///
/// catalog の購読は `plan.catalog_namespace` が `None` の場合は張り直さない
/// (PUBLISH_DONE で catalog が恒久終了した場合は、最後の `catalog_state` を使う)。
async fn resubscribe_tracks(
    client: &mut MoqtClient,
    plan: &ResubscribePlan,
    last_locations: &LastReceivedLocations,
) -> Result<Resubscribed> {
    let catalog = match &plan.catalog_namespace {
        Some(namespace) => {
            let sub = client
                .subscribe_track_with_parameters(
                    namespace.clone(),
                    MSF_CATALOG_TRACK_NAME.to_vec(),
                    with_rendezvous_timeout(
                        catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            tracing::info!(
                "Resubscribed to catalog track: alias={}, request_id={}",
                sub.track_alias,
                sub.request_id,
            );
            Some(sub)
        }
        None => None,
    };

    let mut fetch_targets: HashMap<u64, FetchTarget> = HashMap::new();
    // FETCH の Request ID → 再発行に必要な指定。request stream の GOAWAY で同じ要求を
    // 発行し直せるようにする
    let mut fetch_requests: HashMap<u64, FetchRequestTarget> = HashMap::new();
    // catalog 購読の fill fetch stream をカタログとして適用するため、Request ID を登録する
    // (移行中に更新された catalog が fill の完全な catalog で届く)
    if let Some(sub) = &catalog {
        fetch_targets.insert(sub.request_id, FetchTarget::Catalog);
    }
    let video = match &plan.video {
        Some(target) => {
            let sub = client
                .subscribe_track_with_parameters(
                    target.namespace.clone(),
                    target.track_name.clone(),
                    with_rendezvous_timeout(
                        video_subscribe_parameters(last_locations.get(TrackKind::Video)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            tracing::info!(
                "Resubscribed to video track: alias={}, request_id={}, filter_start={:?}",
                sub.track_alias,
                sub.request_id,
                last_locations.get(TrackKind::Video),
            );
            // 起動時と同じく SUBSCRIBER_PRIORITY を送る。C4M 認可トークンは
            // `MoqtClient::send_request_update` が付ける (draft-ietf-moq-msf-02 §11.5.3)
            let mut params = shiguredo_moqt::message_parameter::MessageParameters::new();
            params.push(shiguredo_moqt::message_parameter::MessageParameter {
                param_type: shiguredo_moqt::message_parameter::PARAM_SUBSCRIBER_PRIORITY,
                value: shiguredo_moqt::message_parameter::MessageParameterValue::Uint8(192),
            });
            if let Err(e) = client.send_request_update(sub.request_id, params).await {
                tracing::warn!("Failed to send REQUEST_UPDATE for video subscription: {e}");
            }
            // FETCH は購読の優先度を変えたあとに発行する。先に発行すると、FETCH 応答の
            // Object が既定の SUBSCRIBER_PRIORITY で届く
            // (draft-ietf-moq-transport-23 §9.19.7 (SUBSCRIBER PRIORITY Parameter) / §9.11)
            if let Some((request_id, request)) =
                fetch_recent_video_groups(client, target, sub.largest_object).await
            {
                fetch_targets.insert(request_id, FetchTarget::Video);
                fetch_requests.insert(request_id, request);
            }
            Some(sub)
        }
        None => None,
    };

    let audio = match &plan.audio {
        Some(target) => {
            let sub = client
                .subscribe_track_with_parameters(
                    target.namespace.clone(),
                    target.track_name.clone(),
                    with_rendezvous_timeout(
                        audio_subscribe_parameters(last_locations.get(TrackKind::Audio)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            tracing::info!(
                "Resubscribed to audio track: alias={}, request_id={}, filter_start={:?}",
                sub.track_alias,
                sub.request_id,
                last_locations.get(TrackKind::Audio),
            );
            Some(sub)
        }
        None => None,
    };

    Ok(Resubscribed {
        catalog,
        video,
        audio,
        fetch_targets,
        fetch_requests,
    })
}

/// メディアの購読の track 種別を FETCH の配送先へ写す
///
/// `FetchTarget` を持つのは映像と catalog だけであり、音声は `None` になる (音声の明示
/// FETCH は発行しない)。再発行で同じ track の旧 Request ID を対応表から外すときに使う。
fn fetch_target_of(kind: TrackKind) -> Option<FetchTarget> {
    match kind {
        TrackKind::Video => Some(FetchTarget::Video),
        TrackKind::Catalog => Some(FetchTarget::Catalog),
        TrackKind::Audio | TrackKind::Discard => None,
    }
}

/// 購読した映像 track の直近 Group を FETCH で要求する
///
/// 音声の明示 FETCH は発行しない。音声は 1 Object = 1 Group で届き (draft-ietf-moq-loc-05
/// §4.1)、起動時の実測で明示 FETCH の起動・再生・録画への寄与が無かった。残る OpusHead の
/// 取得も再生に必須ではなく、録画は catalog の値で代替できる。映像だけを対象にすることは
/// 関数名 (`fetch_recent_video_groups`) で示す。
///
/// `largest` に Largest Object が無い場合は FETCH しない ([`plan_fetch_range`])。発行できたら
/// 「Request ID → 配送先」の対応表へ記録できるよう、Request ID と再発行に必要な指定
/// ([`FetchRequestTarget`]) を返す。FETCH_OK の受信時に記録するのではなく発行直後に
/// 記録するのは、応答 stream が FETCH_OK より先に届きうるためである。発行に失敗した場合
/// (Session が送信を拒否した場合を含む) は warn ログを残して live の購読を続ける
/// (FETCH は欠落した Group を埋めるための補助であり、live の受信を止める理由にはならない)。
///
/// peer が REQUEST_ERROR で拒否した場合は応答 stream が届かない。拒否は `MoqtClient::next_event`
/// の `SessionEvent::RequestErrorReceived` で届き、メインループがログに残して対応表から
/// 当該 Request ID を外す。live の購読は影響を受けない。
async fn fetch_recent_video_groups(
    client: &mut MoqtClient,
    target: &SubscribeTarget,
    largest: Option<Location>,
) -> Option<(u64, FetchRequestTarget)> {
    let Some((start, end)) = plan_fetch_range(largest, FETCH_RECENT_GROUPS) else {
        tracing::info!(
            "Skipping FETCH for the video track: SUBSCRIBE_OK carried no Largest Object"
        );
        return None;
    };
    let parameters = fetch_range_parameters(start, end);
    match client
        .fetch(
            target.namespace.clone(),
            target.track_name.clone(),
            parameters.clone(),
        )
        .await
    {
        Ok(request_id) => {
            tracing::info!(
                "Sent FETCH for the recent groups: request_id={request_id}, \
                 start=({}, {}), end=({}, {})",
                start.group_id,
                start.object_id,
                end.group_id,
                end.object_id,
            );
            Some((
                request_id,
                FetchRequestTarget {
                    target: target.clone(),
                    parameters,
                },
            ))
        }
        Err(e) => {
            tracing::warn!("Failed to send FETCH for the video track: {e}");
            None
        }
    }
}

/// 音声だけを購読しているか
///
/// 映像トラックを購読しない構成 (catalog に無い、または `--no-video`) で音声だけが有効な
/// とき true である。音声の再生はこのときだけ到着基準の再生の遅れに下限を足し、目標の
/// 時刻を守らない並べ方にする (プレイヤーの `AudioPlayoutAssembly::set_audio_only`)。
fn is_audio_only_subscription(subscribe_video: bool, subscribe_audio: bool) -> bool {
    subscribe_audio && !subscribe_video
}

/// request stream の GOAWAY が対象とする track 種別を、現在の Request ID から決める
///
/// request stream 上の GOAWAY は当該 request だけの移行を求める (§9.2。draft 由来の仕様で
/// あり将来変更されうる)。どの track の request かは、現在購読している Request ID との
/// 一致で判定する。どれにも一致しない (既に終端した request など) 場合は `None` を返し、
/// 呼び出し側は何もしない。
fn goaway_request_kind(
    request_id: u64,
    catalog_request_id: Option<u64>,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
) -> Option<TrackKind> {
    // catalog が既に恒久終了 (`catalog_request_id = None`) の場合は照合しない
    // (移行先で media の request id が 0 から採番され、旧 session の catalog request id
    // 0 と衝突するため)
    if catalog_request_id == Some(request_id) {
        return Some(TrackKind::Catalog);
    }
    if video_request_id == Some(request_id) {
        return Some(TrackKind::Video);
    }
    if audio_request_id == Some(request_id) {
        return Some(TrackKind::Audio);
    }
    None
}

/// request stream の GOAWAY が対象とする request の種別
///
/// SUBSCRIBE 系の request は [`goaway_request_kind`] が Request ID から種別を決める。
/// FETCH は応答の配送先を持たないため、再発行に必要な指定を保持する
/// [`FetchRequestTarget`] の対応表で判定する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoawayRequestTarget {
    /// SUBSCRIBE 系の request (catalog / 映像 / 音声)
    Subscribe(TrackKind),
    /// メディア FETCH の request
    Fetch,
}

/// request stream の GOAWAY が対象とする request を、現在の状態から決める
///
/// SUBSCRIBE 系の照合を先に行い、一致しなければ FETCH の対応表を照合する。どちらにも
/// 一致しない (既に終端した request など) 場合は `None` を返し、呼び出し側は何もしない。
fn goaway_request_target(
    request_id: u64,
    catalog_request_id: Option<u64>,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
    fetch_requests: &HashMap<u64, FetchRequestTarget>,
) -> Option<GoawayRequestTarget> {
    if let Some(kind) = goaway_request_kind(
        request_id,
        catalog_request_id,
        video_request_id,
        audio_request_id,
    ) {
        return Some(GoawayRequestTarget::Subscribe(kind));
    }
    fetch_requests
        .contains_key(&request_id)
        .then_some(GoawayRequestTarget::Fetch)
}

/// side session の接続先をキーにする
///
/// side session は接続先 (authority / path / query / fragment) ごとに 1 本にする。
/// [`shiguredo_moqt::moqt_uri::same_session_url`] は authority / path (query を含む) / fragment を比較する
/// ため、キーも同じ範囲を区別できなければならない。
///
/// query と fragment は認可トークンを含み得る (draft-ietf-moq-msf-02 §11.5.2 / §11.1.1)。
/// キーは `HashMap` の索引とイベントの照合にだけ使い、実値を持たせない。query は
/// `?q={:016x}`、fragment は `#{:016x}` の形で `DefaultHasher` のハッシュに置き換える
/// (`?q=` は実在の query パラメータではなく、実 URL と区別するための目印である)。path は
/// `?` より前だけを使い、query と fragment が無いときは対応する部分を省く。
///
/// 64 bit のハッシュなので、query と fragment だけが異なる URL が衝突すると別の接続先を
/// 同じ side session にまとめてしまう。衝突は side session の共有にとどまり、認可の判断には
/// 使わない。ログにはこのキーを直接出さず、[`side_session_url_display`] を通す。
fn side_session_url_key(url: &ServerUrl) -> String {
    use std::hash::{Hash, Hasher};
    let (path, query) = match url.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url.path.as_str(), None),
    };
    let mut key = format!("moqt://{}{}", url.authority, path);
    if let Some(query) = query {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        query.hash(&mut hasher);
        key.push_str(&format!("?q={:016x}", hasher.finish()));
    }
    if let Some(fragment) = &url.fragment {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        fragment.fragment_type.hash(&mut hasher);
        fragment.value.hash(&mut hasher);
        key.push_str(&format!("#{:016x}", hasher.finish()));
    }
    key
}

/// side session の接続先をログに出すための表示文字列にする
///
/// [`side_session_url_key`] は query と fragment をハッシュにしているが、authority は実値の
/// ままである。authority は userinfo (`user:password@host`) を含み得るため、ログには
/// `@` より前を除いた host / port だけを出す (RFC 3986 §3.2.1)。キーは照合に使うため
/// userinfo を含む実値の authority のままにし、ログだけこの関数を通す。
///
/// 現在の side session の URL は [`tokio_moq::migration_target`] が返した値だけで、
/// `migration_target` は authority に userinfo を含む New Session URI を拒否する。そのため
/// `@` を含む authority は通常は到達しない。この関数は将来 `migration_target` の扱いが
/// 変わったときの防御として残す。
fn side_session_url_display(key: &str) -> String {
    // キーは `moqt://<authority><path>...` の形をしているため、scheme の後ろから
    // path の手前までが authority になる。呼び出し側は side_session_url_key の戻り値
    // (必ず `moqt://` で始まる) だけを渡す
    let Some(rest) = key.strip_prefix("moqt://") else {
        // キー以外の入力は想定していない。実値が混ざった文字列をそのまま返さないよう、
        // 未知の入力は固定の伏せ字にする
        return "moqt://<redacted>".to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    match authority.rsplit_once('@') {
        // userinfo の区切りは最後の `@` とする (userinfo に `@` は現れないが、安全側に倒す)
        Some((_, host)) => format!("moqt://{host}{tail}"),
        None => key.to_string(),
    }
}

/// 移行を開始してよいかの判定結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigrationStart {
    /// 移行を開始してよい (連鎖防止の記録も済み)
    Start,
    /// 既に移行が進行中である
    AlreadyInProgress,
    /// 短期間に移行が集中しているため拒否した
    RateLimited,
}

/// 移行を開始してよいかを判定し、開始する場合は連鎖防止の記録を行う
///
/// 移行中は記録しない。連鎖防止の記録を「実際に開始した移行」に限ることで、移行中の
/// 2 回目の GOAWAY (draft-ietf-moq-transport-23 §9.2 (GOAWAY) は control stream の
/// GOAWAY を 1 回までとするため通常は届かないが、request stream の GOAWAY は届きうる) で
/// 記録を消費しない。draft 由来の仕様であり将来変更されうる。
fn begin_migration(
    migration_in_progress: bool,
    limiter: &mut MigrationLimiter,
    now: Instant,
) -> MigrationStart {
    if migration_in_progress {
        return MigrationStart::AlreadyInProgress;
    }
    if !limiter.check_and_record(now) {
        return MigrationStart::RateLimited;
    }
    MigrationStart::Start
}

/// 移行の再試行を続けてよいかを、移行期限と現在時刻から決める
///
/// 期限が切れていれば `false` を返し、呼び出し側は最後の失敗を返す (試行回数の上限は
/// 設けず、期限で打ち切る)。再試行の間には必ず待ち時間を入れるため、期限内でも
/// タイトループにはならない。
fn should_retry_migration(deadline: MigrationDeadline, now: Instant) -> bool {
    !deadline.expired_at(now)
}

/// 移行の再試行で待つ時間を、試行回数と残り時間から決める
///
/// 指数バックオフ (初回 [`MIGRATION_RETRY_INITIAL_DELAY`]、倍々) を
/// [`MIGRATION_RETRY_MAX_DELAY`] で頭打ちにし、残り時間を超えないよう cap する。
/// 残り時間が 0 なら 0 を返し、呼び出し側は再試行しない。
fn migration_retry_delay(attempt: u32, remaining: std::time::Duration) -> std::time::Duration {
    // 指数部を飽和させてから掛ける (巨大な attempt でもオーバーフローしない)
    let factor = 1u32 << attempt.min(16);
    MIGRATION_RETRY_INITIAL_DELAY
        .saturating_mul(factor)
        .min(MIGRATION_RETRY_MAX_DELAY)
        .min(remaining)
}

/// バックグラウンドの移行タスクへ渡す要求
struct MigrationRequest {
    /// 移行先の URL
    url: ServerUrl,
    /// 接続経路 (現在の接続と同じものを使う)
    transport: Transport,
    /// TLS の CA 証明書パス (現在の接続と同じものを使う)
    cert: Option<String>,
    /// 証明書検証をスキップするか (現在の接続と同じものを使う)
    insecure: bool,
    /// Multipath QUIC の設定 (現在の接続と同じものを使う)
    multipath: MultipathOptions,
    /// 移行先で張り直す購読の指定
    plan: ResubscribePlan,
    /// 再購読の Location Filter に使う、track ごとの最後の Location
    last_locations: LastReceivedLocations,
    /// 移行期限 (GOAWAY の Timeout から作る)
    deadline: MigrationDeadline,
}

/// バックグラウンドの移行タスクが main ループへ返す成功結果
struct MigrationOutcome {
    /// 移行先の session
    client: MoqtClient,
    /// 移行先の stream acceptor
    recv_acceptor: transport::StreamAcceptor,
    /// 移行先の data plane ハンドル
    data_plane: DataPlaneHandle,
    /// 移行先で張り直した購読
    resubscribed: Resubscribed,
    /// 移行先の URL
    url: ServerUrl,
}

/// 移行の失敗理由
///
/// 失敗の種類 (接続失敗 / 期限切れ / 購読の失敗) はログの文言に含める。main ループは
/// 失敗の種類によらず旧 session の終了経路へ進むため、型で分ける必要がない。
struct MigrationFailure {
    /// ログに出す失敗の説明
    reason: String,
}

impl MigrationFailure {
    /// 説明から失敗を作る
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for MigrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reason)
    }
}

/// 移行タスクが main ループへ返す結果
///
/// 移行タスクは結果を必ず 1 件送る。main ループが先に receiver を drop した場合だけ送信が
/// 失敗するが、その結果は誰も読まないため無視してよい。
type MigrationResult = std::result::Result<MigrationOutcome, MigrationFailure>;

/// 移行先の session を確立し、購読を張り直す
///
/// 期限 ([`MigrationDeadline`]) は GOAWAY を受信した時刻から起算する。接続は
/// [`tokio_moq::connect_with_retry`] が期限内で指数バックオフ再試行する。
///
/// 接続のあとの購読の張り直しは、一時的な失敗 (SUBSCRIBE のタイムアウトなど) で移行全体を
/// 諦めないよう、期限が残っている限り connect からやり直す。待ち時間は
/// [`migration_retry_delay`] が指数バックオフ (上限 1 秒) と残り時間から決める。期限が
/// 切れたら最後の失敗を返し、main ループは旧 session の終了経路へ進む。
///
/// 途中まで確立した session (接続はできたが購読の張り直しに失敗した場合) は、試行ごとに
/// NO_ERROR で閉じる。放置すると peer が timeout まで資源を保持するためである。
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY) は
/// draft 由来の仕様であり、将来変更される可能性がある。
async fn migrate_to_target(
    request: MigrationRequest,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> std::result::Result<MigrationOutcome, MigrationFailure> {
    let params = tokio_moq::ConnectParams {
        url: &request.url,
        transport: request.transport,
        cert: request.cert.as_deref(),
        insecure: request.insecure,
        impl_name: "moq-sub",
        // subscriber は WebTransport 経路で datagram を継続受信する
        receive_datagrams: true,
        // subscriber は datagram を送らない
        datagram_max_size: None,
        multipath: request.multipath.clone(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let mut attempt: u32 = 0;
    loop {
        // 接続の失敗は connect_with_retry が期限内で再試行済みであるため、ここでは再試行
        // しない (同じ設定で失敗し続けるだけになる)
        let (mut new_client, new_acceptor) = tokio_moq::connect_with_retry(
            &params,
            request.deadline,
            RetryPolicy::default(),
            task_monitor,
        )
        .await
        .map_err(|e| {
            MigrationFailure::new(format!("failed to connect to the migration target: {e}"))
        })?;
        new_client.set_control_message_timeout_ms(Some(30000));
        new_client.set_data_stream_timeout_ms(Some(30000));
        let new_data_plane = new_client.data_plane();

        // 接続に要した時間は期限から差し引かれている。残り時間が無ければ張り直しはできない
        let remaining = request.deadline.remaining();
        if remaining.is_zero() {
            close_abandoned_migration_session(&mut new_client).await;
            return Err(MigrationFailure::new(
                "the migration deadline expired before resubscribing",
            ));
        }
        // 1 回の試行に上限を設けて再試行の余地を残す (残り時間が短ければ残り時間)
        let attempt_timeout = remaining.min(MIGRATION_RESUBSCRIBE_TIMEOUT);
        let resubscribed = match tokio::time::timeout(
            attempt_timeout,
            resubscribe_tracks(&mut new_client, &request.plan, &request.last_locations),
        )
        .await
        {
            Ok(Ok(resubscribed)) => resubscribed,
            Ok(Err(e)) => {
                close_abandoned_migration_session(&mut new_client).await;
                let failure =
                    MigrationFailure::new(format!("failed to resubscribe on the new session: {e}"));
                if !wait_before_migration_retry(request.deadline, attempt, &failure).await {
                    return Err(failure);
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
            Err(_) => {
                close_abandoned_migration_session(&mut new_client).await;
                let failure = MigrationFailure::new(
                    "the resubscribe did not complete within the migration deadline",
                );
                if !wait_before_migration_retry(request.deadline, attempt, &failure).await {
                    return Err(failure);
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        };

        return Ok(MigrationOutcome {
            client: new_client,
            recv_acceptor: new_acceptor,
            data_plane: new_data_plane,
            resubscribed,
            url: request.url,
        });
    }
}

/// 移行の途中で確立した session を閉じる
///
/// 購読の張り直しに失敗した試行の session を放置すると、peer が GOAWAY の Timeout まで
/// 資源を保持する。NO_ERROR で閉じる (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session
/// Migration)。draft 由来の仕様であり将来変更されうる)。
async fn close_abandoned_migration_session(client: &mut MoqtClient) {
    if let Err(e) = client.close(0, "").await {
        tracing::debug!(
            "Failed to close the new session after an unsuccessful migration attempt: {e}"
        );
    }
}

/// 購読の張り直しに失敗したあと、次の試行まで待つ
///
/// 期限が残っていなければ `false` を返し、呼び出し側は最後の失敗を返す。残っていれば
/// [`migration_retry_delay`] の時間だけ待って `true` を返す。タイトループを避けるため、
/// 待ち時間が 0 になる場合 (残り時間が無い) も `false` を返す。
async fn wait_before_migration_retry(
    deadline: MigrationDeadline,
    attempt: u32,
    failure: &MigrationFailure,
) -> bool {
    let remaining = deadline.remaining();
    if !should_retry_migration(deadline, Instant::now()) {
        return false;
    }
    let delay = migration_retry_delay(attempt, remaining);
    if delay.is_zero() {
        return false;
    }
    tracing::warn!(
        "Retrying the migration after a failed resubscribe (attempt={}, delay_ms={}): {failure}",
        attempt.saturating_add(1),
        delay.as_millis(),
    );
    tokio::time::sleep(delay).await;
    true
}

/// バックグラウンドの移行タスクを起動する
///
/// main ループは旧 session の受信、catalog の適用、stream の accept を続け、結果は
/// oneshot で受け取る (draft-ietf-moq-transport-23 §6.6.1 は移行をアプリケーションへ
/// 透過的に行うことを求める。draft 由来の仕様であり将来変更されうる)。送信側を
/// 呼び出し元へ返さないのは、移行タスクが結果を必ず 1 件送るためである。
fn spawn_migration(
    task_monitor: &tokio_metrics::TaskMonitor,
    request: MigrationRequest,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<MigrationResult>,
) {
    let connect_monitor = task_monitor.clone();
    let instrument_monitor = task_monitor.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(instrument_monitor.instrument(async move {
        let result = migrate_to_target(request, &connect_monitor).await;
        // main ループが先に終了した場合 (移行結果はもう誰も読まない) だけ失敗する
        if tx.send(result).is_err() {
            tracing::debug!("Dropping the migration result");
        }
    }));
    (handle, rx)
}

/// 移行後に旧 session を終了するタスクを起動する
///
/// 旧 session の購読に STOP_SENDING を送り、NO_ERROR で閉じる
/// (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) は、Established の
/// 購読が無くなった時点で NO_ERROR で閉じることを RECOMMENDED とする。draft 由来の仕様で
/// あり将来変更されうる)。GOAWAY の Timeout は待たない。待つと移行先の処理を始めるのが
/// 遅れ、main ループを塞ぐことにもなるためである。送信と close を別タスクにすることで
/// main ループは移行先の受信を続けられる。
fn spawn_old_session_close(
    task_monitor: &tokio_metrics::TaskMonitor,
    mut old_client: MoqtClient,
    request_ids: Vec<u64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(task_monitor.clone().instrument(async move {
        for request_id in request_ids {
            if let Err(e) = old_client.stop_sending(request_id).await {
                // 旧 session はこの直後に閉じるため、送れなくても購読は session の終了で終わる
                tracing::warn!(
                    "Failed to send STOP_SENDING for request {request_id} during migration: {e}"
                );
            }
        }
        match old_client.close(0, "").await {
            Ok(()) => tracing::info!("Closed the old session after migration"),
            Err(e) => {
                tracing::debug!("Failed to close the old session after migration: {e}");
            }
        }
    }))
}

/// request stream の GOAWAY で再発行した購読
struct ReissuedRequest {
    /// 再発行した購読の結果
    subscription: SubscribeResult,
    /// 再発行に伴って発行した FETCH の対応表 (Request ID → 配送先)
    fetch_targets: HashMap<u64, FetchTarget>,
    /// 再発行に伴って発行した FETCH の再発行に必要な指定 (Request ID → 要求内容)
    fetch_requests: HashMap<u64, FetchRequestTarget>,
}

/// request stream の GOAWAY で、現在の session に同じ購読を再発行する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream 上の GOAWAY は当該 request
/// だけの移行であり、session は維持する。New Session URI が空 (現在の URI の再利用) の
/// 場合は同じ session で購読を再発行する。別 URI への移行は、専用タスクが確立した side
/// session でこの関数を呼ぶ (経路の判定は呼び出し側が行う)。
///
/// 旧 request stream は STOP_SENDING で閉じる (§6.4.2.3 (Request Cancellation and
/// Rejection))。ただし発行済みの購読が既に Terminated の場合 (PUBLISH_DONE の
/// `GOING_AWAY` 受信済みの再発行) は送らない (`Session::stop_sending` は Terminated を
/// 拒否し、STOP_SENDING 失敗の警告が出るため)。購読の張り直しは移行時と同じ手順 (映像は
/// SUBSCRIBER_PRIORITY の REQUEST_UPDATE と直近 Group の FETCH、音声は SUBSCRIBE だけ)
/// で行う。draft 由来の仕様であり、将来変更される可能性がある。
async fn reissue_request(
    client: &mut MoqtClient,
    kind: TrackKind,
    request_id: u64,
    plan: &ResubscribePlan,
    last_locations: &LastReceivedLocations,
    send_stop_sending: bool,
) -> Result<ReissuedRequest> {
    // 旧 request stream を閉じる。購読は Terminated へ遷移する
    // (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
    // peer が既に終端させていた場合は状態機械に拒否されるが、その場合も再発行は続ける
    if send_stop_sending && let Err(e) = client.stop_sending(request_id).await {
        tracing::warn!(
            "Failed to send STOP_SENDING for request {request_id} before re-issuing it: {e}"
        );
    }
    let mut fetch_targets: HashMap<u64, FetchTarget> = HashMap::new();
    // 再発行に伴う FETCH も request 単位の移行の対象になるため、再発行に必要な指定を
    // 対応表へ記録する
    let mut fetch_requests: HashMap<u64, FetchRequestTarget> = HashMap::new();
    let subscription = match kind {
        TrackKind::Catalog => {
            let Some(namespace) = &plan.catalog_namespace else {
                return Err(Error::Other(
                    "the catalog subscription is not configured".to_string(),
                ));
            };
            let sub = client
                .subscribe_track_with_parameters(
                    namespace.clone(),
                    MSF_CATALOG_TRACK_NAME.to_vec(),
                    with_rendezvous_timeout(
                        catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            // 再発行した catalog 購読の fill fetch stream をカタログとして適用するため、
            // Request ID を対応表に登録する
            fetch_targets.insert(sub.request_id, FetchTarget::Catalog);
            sub
        }
        TrackKind::Video => {
            let Some(target) = plan.video.as_ref() else {
                return Err(Error::Other(
                    "the video subscription is not configured".to_string(),
                ));
            };
            let sub = client
                .subscribe_track_with_parameters(
                    target.namespace.clone(),
                    target.track_name.clone(),
                    with_rendezvous_timeout(
                        video_subscribe_parameters(last_locations.get(TrackKind::Video)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?;
            // 起動時・移行時と同じく SUBSCRIBER_PRIORITY を送る
            let mut params = shiguredo_moqt::message_parameter::MessageParameters::new();
            params.push(shiguredo_moqt::message_parameter::MessageParameter {
                param_type: shiguredo_moqt::message_parameter::PARAM_SUBSCRIBER_PRIORITY,
                value: shiguredo_moqt::message_parameter::MessageParameterValue::Uint8(192),
            });
            if let Err(e) = client.send_request_update(sub.request_id, params).await {
                tracing::warn!("Failed to send REQUEST_UPDATE for video subscription: {e}");
            }
            if let Some((fetch_request_id, fetch_request)) =
                fetch_recent_video_groups(client, target, sub.largest_object).await
            {
                fetch_targets.insert(fetch_request_id, FetchTarget::Video);
                fetch_requests.insert(fetch_request_id, fetch_request);
            }
            sub
        }
        TrackKind::Audio => {
            let Some(target) = plan.audio.as_ref() else {
                return Err(Error::Other(
                    "the audio subscription is not configured".to_string(),
                ));
            };
            client
                .subscribe_track_with_parameters(
                    target.namespace.clone(),
                    target.track_name.clone(),
                    with_rendezvous_timeout(
                        audio_subscribe_parameters(last_locations.get(TrackKind::Audio)),
                        plan.rendezvous_timeout_ms,
                    ),
                )
                .await?
        }
        // PUBLISH 起点の購読は publisher が開始したものであり、自側からは再発行できない
        TrackKind::Discard => {
            return Err(Error::Other(
                "a PUBLISH-originated subscription cannot be re-issued".to_string(),
            ));
        }
    };
    Ok(ReissuedRequest {
        subscription,
        fetch_targets,
        fetch_requests,
    })
}

/// FETCH の旧 request stream を STOP_SENDING と RESET_STREAM で終端する
///
/// draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management) は、FETCH を取り消す
/// subscriber に bidi request stream への STOP_SENDING を MUST で求める。終端に失敗しても
/// セッションは閉じず、新しい session での再発行は旧 request stream の終端を待たない。
/// draft 由来の仕様であり将来変更されうる。
async fn stop_fetch_request_stream(client: &mut MoqtClient, old_request_id: u64) {
    if let Err(e) = client.stop_fetch_sending(old_request_id).await {
        tracing::warn!(
            "Could not terminate the FETCH request stream with STOP_SENDING: \
             request_id={old_request_id}, error={e}"
        );
    }
}

/// request stream の GOAWAY で、現在の session にメディア FETCH を再発行する
///
/// `send_stop_sending` が真のときは旧 request stream を STOP_SENDING で閉じる
/// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
/// side session では旧 session の request を同じ関数で終端できないため、呼び出し側が
/// 偽を渡す。FETCH は namespace / track name / メッセージパラメータ (要求 range を含む) を
/// そのまま使って発行し直す。draft 由来の仕様であり、将来変更される可能性がある。
async fn reissue_fetch(
    client: &mut MoqtClient,
    old_request_id: u64,
    target: &SubscribeTarget,
    parameters: &MessageParameters,
    send_stop_sending: bool,
) -> Result<u64> {
    if send_stop_sending {
        stop_fetch_request_stream(client, old_request_id).await;
    }
    let request_id = client
        .fetch(
            target.namespace.clone(),
            target.track_name.clone(),
            parameters.clone(),
        )
        .await?;
    Ok(request_id)
}

/// request stream の GOAWAY で別 URL の session へ移行する要求を扱うタスクのイベント
///
/// side session の確立と request の再発行の結果と、移行後に side session で観測した session
/// イベントを main ループへ渡す。main ループは `MoqtClient` を 1 つだけ所有するため、
/// 移行対象の request は専用タスクが確立した side session で受信する
/// (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "re-issue that specific request on a
/// session at the specified URI"。draft 由来の仕様であり将来変更されうる)。
///
/// side session は接続先 URL ごとに 1 本であり、同じ URL を指す複数の request の移行を
/// 1 本の session に相乗りさせる。そのためイベントには、どの side session のものかを
/// 識別する URL を付ける。
#[derive(Debug)]
enum RequestMigrationEvent {
    /// side session で request の再発行に成功した
    Migrated {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// 再発行した要求の種別
        request: MigratedRequest,
        /// 旧 session の request の Request ID (main ループが STOP_SENDING で終端する)
        old_request_id: u64,
        /// side session で再発行した request の Request ID
        new_request_id: u64,
    },
    /// 期限切れ・接続失敗・再発行失敗
    Failed {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// 移行できなかった要求の種別
        request: MigratedRequest,
        /// 移行できなかった旧 session の Request ID
        old_request_id: u64,
        /// ログに出す失敗の説明
        reason: String,
    },
    /// side session で観測した session イベント (PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close)
    SessionEvent {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// イベントの対象が移行した購読なら、その track 種別
        ///
        /// side session は複数の request を扱うため、Request ID から track を解決できない
        /// イベント (GOAWAY / close) は `None` になる。
        kind: Option<TrackKind>,
        /// side session で観測したイベント
        event: SessionEvent,
    },
    /// side session のタスクが終了した
    ///
    /// 移行済みの request は配送されなくなるが、他の track の受信は続ける。main ループは
    /// 同じ URL の slot を捨て、以後の request 単位移行で新しい session を起動できるようにする。
    Ended {
        /// side session の URL ([`side_session_url_key`] のキー)
        url: String,
        /// side session の世代 (同じ URL で作り直した session との取り違えを防ぐ)
        generation: u64,
        /// ログに出す終了理由
        reason: String,
    },
}

/// 再発行に成功した要求の種別
///
/// main ループは購読と FETCH で状態の更新方法が異なるため、成功イベントでも区別する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigratedRequest {
    /// SUBSCRIBE 系の要求 (catalog / 映像 / 音声)
    Subscribe(TrackKind),
    /// メディア FETCH の要求
    Fetch,
}

/// side session へ送る再発行の要求
///
/// main ループは request stream の GOAWAY を受けるたびに、この要求を URL ごとの side
/// session へ送る。side session タスクは要求を 1 件ずつ処理し、結果を main ループへ返す。
enum SideSessionCommand {
    /// SUBSCRIBE 系の request を再発行する
    Reissue {
        /// 再発行する track 種別
        kind: TrackKind,
        /// 旧 session の request の Request ID (終端は main ループが行う)
        old_request_id: u64,
        /// 再発行する購読の指定
        plan: ResubscribePlan,
        /// 再購読の Location Filter に使う、track ごとの最後の Location
        last_locations: LastReceivedLocations,
        /// この要求の移行期限 (GOAWAY の Timeout から作る)
        deadline: MigrationDeadline,
    },
    /// メディア FETCH を再発行する
    ReissueFetch {
        /// 旧 session の request の Request ID (終端は main ループが行う)
        old_request_id: u64,
        /// 再発行する FETCH の track の指定 (namespace と track name)
        target: SubscribeTarget,
        /// FETCH に載せたメッセージパラメータ (要求 range を含む)
        parameters: MessageParameters,
        /// この要求の移行期限 (GOAWAY の Timeout から作る)
        deadline: MigrationDeadline,
    },
}

impl SideSessionCommand {
    /// この要求の移行期限
    fn deadline(&self) -> MigrationDeadline {
        match self {
            Self::Reissue { deadline, .. } | Self::ReissueFetch { deadline, .. } => *deadline,
        }
    }

    /// 旧 session の request の Request ID
    fn old_request_id(&self) -> u64 {
        match self {
            Self::Reissue { old_request_id, .. } | Self::ReissueFetch { old_request_id, .. } => {
                *old_request_id
            }
        }
    }

    /// ログと [`RequestMigrationEvent`] に載せる要求の種別
    fn migrated_request(&self) -> MigratedRequest {
        match self {
            Self::Reissue { kind, .. } => MigratedRequest::Subscribe(*kind),
            Self::ReissueFetch { .. } => MigratedRequest::Fetch,
        }
    }

    /// ログに出す要求の説明
    fn describe(&self) -> String {
        match self {
            Self::Reissue {
                kind,
                old_request_id,
                ..
            } => format!("{kind:?} subscription (old_request_id={old_request_id})"),
            Self::ReissueFetch {
                old_request_id,
                target,
                ..
            } => format!(
                "FETCH namespace={}, track={} (old_request_id={old_request_id})",
                serialize_namespace(&target.namespace),
                serialize_track_name(&target.track_name),
            ),
        }
    }
}

/// 同一 URL の side session の進行状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SideSessionState {
    /// 接続と最初の request の再発行が進行中
    Connecting,
    /// session が確立済みで、追加の request を同じ session で再発行できる
    Established,
}

/// 同一 URL の side session を共有するためのスロット
struct SideSessionSlot {
    /// side session へ再発行の要求を送るチャネル
    commands: tokio::sync::mpsc::Sender<SideSessionCommand>,
    /// side session の進行状態
    state: SideSessionState,
    /// side session の世代
    ///
    /// `Ended` の世代と照合し、同じ URL で作り直した session の slot を誤って
    /// 捨てないようにする。
    generation: u64,
}

/// side session タスクへ渡す接続の指定
struct SideSessionRequest {
    /// 移行先の URL (GOAWAY の New Session URI)
    url: ServerUrl,
    /// 接続経路 (現在の接続と同じものを使う)
    transport: Transport,
    /// TLS の CA 証明書パス (現在の接続と同じものを使う)
    cert: Option<String>,
    /// 証明書検証をスキップするか (現在の接続と同じものを使う)
    insecure: bool,
    /// Multipath QUIC の設定 (現在の接続と同じものを使う)
    multipath: MultipathOptions,
    /// 接続の期限 (最初の再発行要求の GOAWAY の Timeout から作る)
    ///
    /// 追加の要求は確立済みの session に相乗りするため、接続の期限は最初の要求で決まる。
    deadline: MigrationDeadline,
    /// 最初に再発行する要求
    initial: SideSessionCommand,
}

/// side session タスクへ渡す共有状態
///
/// main ループが所有する状態をタスクへ clone して渡す。`MoqtClient` は side session を
/// 確立するタスクが 1 つだけ所有し、main ループは旧 session の `MoqtClient` を所有し続ける。
struct RequestMigrationShared {
    /// デコード済み映像フレームの送り先 (main ループと同じプレイヤーへ渡す)
    frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先 (main ループと同じプレイヤーへ渡す)
    audio_tx: AudioFrameSender,
    /// catalog の更新を main ループへ渡すチャネル (state は main ループが所有する)
    catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 音声デコーダ (購読で 1 つ共有する)
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 映像の復号順の判定状態 (購読で 1 つ共有する)
    video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// 映像の購読境界と送出順の判定状態 (購読で 1 つ共有する)
    video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// object モードの並べ替えと復号器の共有状態 (購読で 1 つ共有する)
    object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// 表示待ちの映像フレーム数 (受信側が増やし、表示側が減らす)
    display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    group_switch: std::sync::Arc<SharedGroupSwitchGate>,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置 (再購読の Location Filter に使う)
    last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// Audio Config の処理を試みた session の世代 (購読で 1 つ共有する)
    audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// side session の世代
    ///
    /// side session は旧 session より新しい世代にして、side session で最初に届いた
    /// Audio Config を処理させる (`Audio Config の検証済み世代` と比べる)。
    generation: u64,
    /// Track Alias 未確立の Subgroup ストリームの保留バッファ (main ループと共有する)
    pending_subgroups: SharedPendingSubgroupBuffer,
    /// 録画先 (`--mp4` 指定時のみ)
    recorder: Option<RecorderSender>,
    /// 再生するか
    playback: bool,
    /// 映像の codec (catalog の値)
    video_codec: Option<String>,
    /// 音声の codec (catalog の値)
    audio_codec: Option<String>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    audio_params: Option<(u32, u8)>,
    /// LOCMAF の映像 track の再構成情報
    locmaf_video: Option<Arc<LocmafTrack>>,
    /// LOCMAF の音声 track の再構成情報
    locmaf_audio: Option<Arc<LocmafTrack>>,
    /// LOCMAF の映像 track が対応外になったことを共有する状態
    locmaf_video_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_audio_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// data stream の同時処理枠 (main ループと共有する)
    stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
}

/// side session タスクの `tokio::select!` が返す「何が起きたか」
///
/// `MoqtClient` はタスクが 1 つだけ所有するため、`select!` の腕では `client` を借用する
/// future だけを待ち、結果を受けて `client` を使う処理は `select!` の外で行う。その
/// 受け渡しに使う。腕ごとに完了した事実だけを持ち、判定は select の後で行う。
enum SideSessionStep {
    /// main ループから届いた再発行要求 (チャネルが閉じたら `None`)
    Command(Option<SideSessionCommand>),
    /// `MoqtClient::next_event` の結果
    Event(std::result::Result<Option<ClientEvent>, TransportError>),
    /// side session が data stream を受理した結果
    Accepted(std::result::Result<Option<transport::RecvStream>, TransportError>),
    /// side session の datagram 受信結果 (受信タスクが終了したら `None`)
    Datagrams(Option<std::result::Result<Vec<Vec<u8>>, TransportError>>),
    /// 100 ms 周期の tick
    Tick,
    /// side session で検出した書式違反による終了依頼
    Termination(SessionError),
}

/// 同一 URL の side session を起動する
///
/// 戻り値はタスクのハンドルと、追加の再発行要求を送るチャネルである。main ループは URL
/// ごとにこのチャネルを保持し、同じ URL への request 単位移行を 1 本の session に
/// 相乗りさせる。タスクは移行に成功した後も side session の受信を続けるため、main ループの
/// 終了時 (または control GOAWAY による session 移行の成功時) に abort する。
fn spawn_side_session(
    task_monitor: &tokio_metrics::TaskMonitor,
    request: SideSessionRequest,
    shared: RequestMigrationShared,
    events: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::mpsc::Sender<SideSessionCommand>,
) {
    let connect_monitor = task_monitor.clone();
    let instrument_monitor = task_monitor.clone();
    let (command_tx, command_rx) = tokio::sync::mpsc::channel(SIDE_SESSION_COMMAND_CHANNEL_SIZE);
    let handle = tokio::spawn(instrument_monitor.instrument(async move {
        run_side_session(request, shared, connect_monitor, events, command_rx).await;
    }));
    (handle, command_tx)
}

/// side session の起動と要求の送信に使う main ループ側の状態
///
/// URL ごとの side session の管理 (slot とタスク) と、移行先へ接続するときの設定を
/// まとめる。side session を起動する経路と、既存の session へ要求を送る経路が同じ設定を
/// 使うため、引数で個別に渡さずここへ集約する。
struct SideSessionRuntime<'a> {
    /// URL ごとの side session の slot
    sessions: &'a mut HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク (main ループの終了時に abort する)
    tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    /// タスクメトリクスの monitor
    task_monitor: &'a tokio_metrics::TaskMonitor,
    /// 移行の進行を main ループへ通知するチャネル
    events: &'a tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// 接続経路 (現在の接続と同じものを使う)
    transport: Transport,
    /// TLS の CA 証明書パス (現在の接続と同じものを使う)
    cert: Option<String>,
    /// 証明書検証をスキップするか (現在の接続と同じものを使う)
    insecure: bool,
    /// Multipath QUIC の設定 (現在の接続と同じものを使う)
    multipath: MultipathOptions,
}

/// side session へ渡す共有状態を main ループの状態から組み立てる
///
/// 世代は side session を起動する時点で決まるため、ここでは 0 を入れておき
/// [`dispatch_side_session_command`] が起動直前に実際の世代へ更新する。
fn build_side_session_shared(state: &PipelineState) -> RequestMigrationShared {
    let PipelineState {
        frame_tx,
        audio_tx,
        catalog_tx,
        termination_tx,
        audio_decoder,
        video_decode_order,
        video_delivery_order,
        object_mode_video,
        display_backlog,
        group_switch,
        audio_catch_up,
        audio_delivery_order,
        last_received_locations,
        audio_config_validated_generation,
        locmaf_video,
        locmaf_audio,
        locmaf_video_unsupported,
        locmaf_audio_unsupported,
        pending_subgroups,
        recorder_sender,
        playback,
        video_codec,
        audio_codec,
        audio_params,
        stream_slots,
        ..
    } = state;
    RequestMigrationShared {
        frame_tx: frame_tx.clone(),
        audio_tx: audio_tx.clone(),
        catalog_tx: catalog_tx.clone(),
        termination_tx: termination_tx.clone(),
        audio_decoder: audio_decoder.clone(),
        video_decode_order: std::sync::Arc::clone(video_decode_order),
        video_delivery_order: std::sync::Arc::clone(video_delivery_order),
        object_mode_video: std::sync::Arc::clone(object_mode_video),
        display_backlog: std::sync::Arc::clone(display_backlog),
        group_switch: std::sync::Arc::clone(group_switch),
        audio_catch_up: std::sync::Arc::clone(audio_catch_up),
        audio_delivery_order: std::sync::Arc::clone(audio_delivery_order),
        last_received_locations: std::sync::Arc::clone(last_received_locations),
        audio_config_validated_generation: std::sync::Arc::clone(audio_config_validated_generation),
        generation: 0,
        pending_subgroups: std::sync::Arc::clone(pending_subgroups),
        recorder: recorder_sender.clone(),
        playback: *playback,
        video_codec: video_codec.clone(),
        audio_codec: audio_codec.clone(),
        audio_params: *audio_params,
        locmaf_video: locmaf_video.clone(),
        locmaf_audio: locmaf_audio.clone(),
        locmaf_video_unsupported: locmaf_video_unsupported.clone(),
        locmaf_audio_unsupported: locmaf_audio_unsupported.clone(),
        stream_slots: std::sync::Arc::clone(stream_slots),
    }
}

/// side session を開始して main ループの slot に登録する
///
/// 世代は side session の識別子として使う。main ループは side session を起動するたびに
/// 新しい世代を払い出す。
fn start_side_session(
    runtime: &mut SideSessionRuntime<'_>,
    url: ServerUrl,
    initial: SideSessionCommand,
    shared: RequestMigrationShared,
) {
    let key = side_session_url_key(&url);
    let deadline = initial.deadline();
    let generation = shared.generation;
    tracing::info!(
        "Starting a request migration side session: url={}, request={}",
        side_session_url_display(&key),
        initial.describe(),
    );
    let (handle, commands) = spawn_side_session(
        runtime.task_monitor,
        SideSessionRequest {
            url,
            transport: runtime.transport,
            cert: runtime.cert.clone(),
            insecure: runtime.insecure,
            multipath: runtime.multipath.clone(),
            deadline,
            initial,
        },
        shared,
        runtime.events.clone(),
    );
    runtime.tasks.push(handle);
    runtime.sessions.insert(
        key,
        SideSessionSlot {
            commands,
            state: SideSessionState::Connecting,
            generation,
        },
    );
}

/// request 単位移行の要求を、URL ごとの side session へ送る
///
/// 同じ URL の side session があればその session に相乗りさせる。無ければ新しい side
/// session を起動する。既存の slot のタスクが既に終了していた場合 (送信に失敗した場合) は、
/// `Ended` の到着を待たずに slot を捨てて新しい session を起動し、要求をやり直す。
///
/// side session を起動するときだけ、世代を 1 つ進めてから `build_shared` で共有状態を
/// 組み立てる。Audio Config の検証済み世代と比べる世代は session ごとに新しくする必要が
/// あるため、相乗りする場合は現在の世代を消費しない。
async fn dispatch_side_session_command(
    runtime: &mut SideSessionRuntime<'_>,
    url: ServerUrl,
    command: SideSessionCommand,
    session_generation: &mut u64,
    mut shared: RequestMigrationShared,
) {
    let key = side_session_url_key(&url);
    if let Some(slot) = runtime.sessions.get_mut(&key) {
        tracing::info!(
            "Sharing the request migration side session: url={}, state={:?}, request={}",
            side_session_url_display(&key),
            slot.state,
            command.describe(),
        );
        if let Err(tokio::sync::mpsc::error::SendError(command)) = slot.commands.send(command).await
        {
            // side session のタスクは終了済みである。Ended の到着を待たずに slot を捨て、
            // 新しい session で要求をやり直す
            tracing::debug!(
                "Replacing a closed request migration side session: url={}",
                side_session_url_display(&key)
            );
            runtime.sessions.remove(&key);
            *session_generation = session_generation.saturating_add(1);
            shared.generation = *session_generation;
            start_side_session(runtime, url, command, shared);
        }
        return;
    }
    *session_generation = session_generation.saturating_add(1);
    shared.generation = *session_generation;
    start_side_session(runtime, url, command, shared);
}

/// 再発行の失敗を `Failed` として main ループへ送る
async fn send_migration_failed(
    events: &tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    url: &str,
    command: &SideSessionCommand,
    reason: &str,
) {
    // main ループが先に終了した場合だけ送信に失敗する。その結果は誰も読まないため無視する
    let _ = events
        .send(RequestMigrationEvent::Failed {
            url: url.to_string(),
            request: command.migrated_request(),
            old_request_id: command.old_request_id(),
            reason: reason.to_string(),
        })
        .await;
}

/// 終了した side session に残っている要求を `Failed` として main ループへ返す
///
/// `Ended` を先に送ると main ループは同じ URL の slot を捨てる。slot の送信側が drop される
/// までチャネルに届いた要求を回収し、再発行されないまま黙って失われる要求を無くす。
async fn drain_failed_side_session_commands(
    events: &tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    url: &str,
    reason: &str,
    commands: &mut tokio::sync::mpsc::Receiver<SideSessionCommand>,
) {
    while let Some(command) = commands.recv().await {
        send_migration_failed(events, url, &command, reason).await;
    }
}

/// side session で 1 件の再発行要求を処理する
///
/// 成功したら `Migrated` を、失敗したら `Failed` を main ループへ送る。1 件の要求の失敗は
/// side session 全体の失敗ではないため、処理を続ける (session 全体の失敗は接続失敗と受信
/// ループの終了で扱う)。戻り値が `false` になるのは、main ループが先に終了してイベントを
/// 送れなかった場合だけである。
async fn reissue_on_side_session(
    client: &mut MoqtClient,
    events: &tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    url: &str,
    command: &SideSessionCommand,
    track_map: &mut HashMap<u64, TrackKind>,
    subscription_requests: &mut HashMap<u64, TrackKind>,
    fetch_targets: &SharedFetchTargets,
) -> bool {
    let url_display = side_session_url_display(url);
    let remaining = command.deadline().remaining();
    if remaining.is_zero() {
        send_migration_failed(
            events,
            url,
            command,
            "the migration deadline expired before re-issuing the request",
        )
        .await;
        return true;
    }
    match command {
        SideSessionCommand::Reissue {
            kind,
            old_request_id,
            plan,
            last_locations,
            ..
        } => {
            // 旧 request の終端は main ループが `stop_sending` で行うため、STOP_SENDING は
            // 送らない
            // この side session には既に移行済みの track があるため、追加の再発行の応答待ちで
            // 受信ループを長時間止めない。control GOAWAY 移行の 1 回の再購読と同じ上限を使う
            let wait = remaining.min(MIGRATION_RESUBSCRIBE_TIMEOUT);
            let reissued = match tokio::time::timeout(
                wait,
                reissue_request(client, *kind, *old_request_id, plan, last_locations, false),
            )
            .await
            {
                Ok(Ok(reissued)) => reissued,
                Ok(Err(e)) => {
                    let reason = format!("failed to re-issue the request on the new session: {e}");
                    send_migration_failed(events, url, command, &reason).await;
                    return true;
                }
                Err(_) => {
                    let reason =
                        "the request re-issue did not complete within the migration timeout";
                    send_migration_failed(events, url, command, reason).await;
                    return true;
                }
            };
            // 再発行した購読の Track Alias は peer が決めるため、受信中の stream と以後の
            // data stream の両方で解決できるよう、この side session の表へ足す
            track_map.insert(reissued.subscription.track_alias, *kind);
            subscription_requests.insert(reissued.subscription.request_id, *kind);
            // 再発行に伴って発行した FETCH (catalog の fill と映像の直近 Group) の応答を
            // この side session で配送できるよう、Request ID を対応表へ足す
            lock_fetch_targets(fetch_targets).extend(reissued.fetch_targets);
            tracing::info!(
                "Re-issued the request on the request migration side session: url={url_display}, \
                 kind={kind:?}, old_request_id={old_request_id}, new_request_id={}, \
                 alias={}, filter_start={:?}",
                reissued.subscription.request_id,
                reissued.subscription.track_alias,
                last_locations.get(*kind),
            );
            if events
                .send(RequestMigrationEvent::Migrated {
                    url: url.to_string(),
                    request: MigratedRequest::Subscribe(*kind),
                    old_request_id: *old_request_id,
                    new_request_id: reissued.subscription.request_id,
                })
                .await
                .is_err()
            {
                return false;
            }
            true
        }
        SideSessionCommand::ReissueFetch {
            old_request_id,
            target,
            parameters,
            ..
        } => {
            // 旧 request の終端は main ループが `stop_sending` で行うため、STOP_SENDING は
            // 送らない
            match tokio::time::timeout(
                remaining,
                reissue_fetch(client, *old_request_id, target, parameters, false),
            )
            .await
            {
                Ok(Ok(new_request_id)) => {
                    // 応答 data stream を配送できるよう、新しい Request ID をこの side
                    // session の対応表へ足す
                    lock_fetch_targets(fetch_targets).insert(new_request_id, FetchTarget::Video);
                    tracing::info!(
                        "Re-issued the media FETCH on the request migration side session: \
                         url={url_display}, old_request_id={old_request_id}, \
                         new_request_id={new_request_id}, namespace={}, track={}",
                        serialize_namespace(&target.namespace),
                        serialize_track_name(&target.track_name),
                    );
                    if events
                        .send(RequestMigrationEvent::Migrated {
                            url: url.to_string(),
                            request: MigratedRequest::Fetch,
                            old_request_id: *old_request_id,
                            new_request_id,
                        })
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                Ok(Err(e)) => {
                    let reason = format!("failed to re-issue the FETCH on the new session: {e}");
                    send_migration_failed(events, url, command, &reason).await;
                }
                Err(_) => {
                    let reason =
                        "the FETCH re-issue did not complete within the migration deadline";
                    send_migration_failed(events, url, command, reason).await;
                }
            }
            true
        }
    }
}

/// side session の本体
///
/// 次の順に進む。
///
/// 1. 移行先の session を [`tokio_moq::connect_with_retry`] で確立する。接続の設定・
///    接続は期限まで指数的に再試行する。接続に失敗した場合は、処理待ちの要求をすべて
///    `Failed` として main ループへ返す。
/// 2. main ループと同じタイムアウトを設定する。
/// 3. 最初の要求を [`reissue_on_side_session`] で再発行し、続く要求をチャネルから受けて
///    同じ session で再発行する。
/// 4. side session の受信ループを回す。session イベントの転送、data stream の処理、音声
///    datagram の配送、100 ms 周期の tick を行う。
///
/// `MoqtClient` をこのタスクが 1 つだけ所有するため、`tokio::select!` の腕では「何が
/// 起きたか」だけを返し、`client` を使う処理は `select!` の外で行う。
///
/// 期限 ([`MigrationDeadline`]) は GOAWAY の Timeout から作る。期限内に接続と再発行を
/// 終えられなければ `Failed` を送る。移行に成功した後の期限は、旧 session を peer が閉じる
/// 時刻であり、side session の寿命ではないため `Failed` にしない。
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は draft 由来の仕様であり、将来変更され
/// うる。
async fn run_side_session(
    request: SideSessionRequest,
    shared: RequestMigrationShared,
    task_monitor: tokio_metrics::TaskMonitor,
    events: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    mut commands: tokio::sync::mpsc::Receiver<SideSessionCommand>,
) {
    let url = side_session_url_key(&request.url);
    // ログには userinfo を除いた表示用の値を使う。`url` はイベントの照合に使うキーである
    let url_display = side_session_url_display(&url);
    let generation = shared.generation;

    // 1. 移行先の session を確立する
    //
    // 接続の失敗は connect_with_retry が期限内で再試行済みであるため、ここでは再試行しない
    // (同じ設定で失敗し続けるだけになる)。認可トークンの引き継ぎは migration_target が
    // 済ませている (同一 origin のときだけ引き継ぐ)。
    let params = tokio_moq::ConnectParams {
        url: &request.url,
        transport: request.transport,
        cert: request.cert.as_deref(),
        insecure: request.insecure,
        impl_name: "moq-sub",
        // subscriber は WebTransport 経路で datagram を継続受信する
        receive_datagrams: true,
        // subscriber は datagram を送らない
        datagram_max_size: None,
        multipath: request.multipath.clone(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let (mut client, mut recv_acceptor) = match tokio_moq::connect_with_retry(
        &params,
        request.deadline,
        RetryPolicy::default(),
        &task_monitor,
    )
    .await
    {
        Ok(connected) => connected,
        Err(e) => {
            let reason = format!("failed to connect to the migration target: {e}");
            send_migration_failed(&events, &url, &request.initial, &reason).await;
            // Ended を先に送って main ループへ slot を捨てさせる。続けてチャネルに残った
            // 要求を回収し、接続の失敗で再発行できなかった要求をすべて報告する
            let _ = events
                .send(RequestMigrationEvent::Ended {
                    url: url.clone(),
                    generation,
                    reason: reason.clone(),
                })
                .await;
            drain_failed_side_session_commands(&events, &url, &reason, &mut commands).await;
            return;
        }
    };

    // 2. main ループと同じタイムアウトを設定する
    client.set_control_message_timeout_ms(Some(30000));
    client.set_data_stream_timeout_ms(Some(30000));

    // 3. side session の受信状態
    //
    // 移行した購読の Track Alias は peer が決めるため、再発行のたびにこの表へ足す。
    // stream task は spawn した時点の表を複製して使う (main ループと同じ)。
    let mut track_map: HashMap<u64, TrackKind> = HashMap::new();
    // 移行した購読の Request ID → track 種別。side session で観測した PUBLISH_DONE などを
    // main ループの track に結び付ける
    let mut subscription_requests: HashMap<u64, TrackKind> = HashMap::new();
    // FETCH 応答の配送先。ReissueFetch のたびに新しい Request ID を足す
    let fetch_targets: SharedFetchTargets =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    if !reissue_on_side_session(
        &mut client,
        &events,
        &url,
        &request.initial,
        &mut track_map,
        &mut subscription_requests,
        &fetch_targets,
    )
    .await
    {
        // main ループが先に終了した。side session はこのタスクの終了で閉じる
        return;
    }

    // 4. side session の受信ループ
    //
    // tick の周期は main ループと同じ 100 ms にする。`MoqtClient` の tick は session の
    // タイマー (control message timeout / data stream timeout / GOAWAY deadline) を進める
    // ため、ここが止まると side session の進行も止まる。
    //
    // side session の stream task が検出した書式違反は、この side session を閉じる。
    // main session の終了依頼チャネルへ流すと、違反していない main session を閉じてしまう
    let (side_termination_tx, mut side_termination_rx) =
        tokio::sync::mpsc::channel::<SessionError>(1);
    let mut tick_interval = tokio::time::interval(std::time::Duration::from_millis(100));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let data_plane = client.data_plane();
    // datagram の受信には handle を直接使う (client を借用しないため select の腕に置ける)
    let handle = client.handle();
    // datagram の受信は専用タスクへ分ける。100 ms の tick と同じ `select!` で
    // `handle.recv_datagrams()` を待つと、tick のたびに future が捨てられ、datagram の
    // 受信を待ち直すことになる。
    //
    // side session に音声の購読が相乗りすることがあるため、移行対象の種別によらず受ける
    // (音声の購読が無ければ `plan_datagram` が配送先なしとして捨てる)
    let (datagram_tx, mut datagram_rx) =
        tokio::sync::mpsc::channel::<std::result::Result<Vec<Vec<u8>>, TransportError>>(8);
    let datagram_task = tokio::spawn(async move {
        loop {
            match handle.recv_datagrams().await {
                Ok(batch) => {
                    // WebTransport の受信はバッファが空でも即座に空のバッチを返す。
                    // 空バッチを送ると consumer が 10 ms sleep を繰り返し、実際の
                    // datagram の配送が遅れるため、ここで休めてから次回へ進む
                    if batch.is_empty() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        continue;
                    }
                    if datagram_tx.send(Ok(batch)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = datagram_tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });
    let mut join_set = tokio::task::JoinSet::new();
    let mut pending_streams: std::collections::VecDeque<transport::RecvStream> =
        std::collections::VecDeque::new();
    let mut stream_num: u64 = 0;
    // メディアとして扱えないトラックの datagram を 1 回だけ記録するための alias
    let mut unsupported_aliases: HashSet<u64> = HashSet::new();
    // LOCMAF の track の datagram を 1 回だけ記録するための alias
    let mut locmaf_aliases: HashSet<u64> = HashSet::new();
    // main ループからの要求チャネルが閉じたか。閉じても移行済みの request の受信は続ける
    let mut commands_open = true;
    // side session を抜けた理由。`break 'receive` のすべての経路で代入する
    let end_reason: String;
    'receive: loop {
        // 空いた枠のぶんだけ待機中の stream を処理へ回す。permit は使った分だけ取るので、
        // 枠が無いときは 1 つも取らずにすぐ抜ける (main ループと同じ手順)
        while let Ok(permit) = std::sync::Arc::clone(&shared.stream_slots).try_acquire_owned() {
            let Some(stream) = pending_streams.pop_front() else {
                // 枠を余分に取ってしまったので返す
                drop(permit);
                break;
            };
            stream_num += 1;
            spawn_stream_task(
                &mut join_set,
                &task_monitor,
                stream,
                permit,
                &shared.stream_slots,
                StreamTaskContext {
                    data_plane: data_plane.clone(),
                    track_map: track_map.clone(),
                    fetch_targets: std::sync::Arc::clone(&fetch_targets),
                    video_codec: shared.video_codec.clone(),
                    audio_codec: shared.audio_codec.clone(),
                    audio_params: shared.audio_params,
                    frame_tx: shared.frame_tx.clone(),
                    audio_tx: shared.audio_tx.clone(),
                    stream_num,
                    display_backlog: std::sync::Arc::clone(&shared.display_backlog),
                    video_decode_order: std::sync::Arc::clone(&shared.video_decode_order),
                    video_delivery_order: std::sync::Arc::clone(&shared.video_delivery_order),
                    object_mode_video: std::sync::Arc::clone(&shared.object_mode_video),
                    group_switch: GroupSwitchHandle::new(std::sync::Arc::clone(
                        &shared.group_switch,
                    )),
                    audio_decoder: shared.audio_decoder.clone(),
                    audio_config_validated_generation: std::sync::Arc::clone(
                        &shared.audio_config_validated_generation,
                    ),
                    session_generation: shared.generation,
                    audio_catch_up: std::sync::Arc::clone(&shared.audio_catch_up),
                    audio_delivery_order: std::sync::Arc::clone(&shared.audio_delivery_order),
                    last_received_locations: std::sync::Arc::clone(&shared.last_received_locations),
                    termination_tx: side_termination_tx.clone(),
                    catalog_tx: shared.catalog_tx.clone(),
                    catalog_compression: None,
                    pending_subgroups: std::sync::Arc::clone(&shared.pending_subgroups),
                    playback: shared.playback,
                    recorder: shared.recorder.clone(),
                    locmaf_video: shared.locmaf_video.clone(),
                    locmaf_audio: shared.locmaf_audio.clone(),
                    locmaf_video_unsupported: shared.locmaf_video_unsupported.clone(),
                    locmaf_audio_unsupported: shared.locmaf_audio_unsupported.clone(),
                },
            );
        }

        // 水が多すぎるときは accept を止める。select の分岐に入らなければ接続が stream を
        // 保持する (main ループと同じ)
        let accepting = pending_streams.len() < MAX_CONCURRENT_STREAMS * 4;

        let step = tokio::select! {
            command = commands.recv(), if commands_open => SideSessionStep::Command(command),
            event = client.next_event() => SideSessionStep::Event(event),
            accepted = recv_acceptor.accept_recv_stream(), if accepting => {
                SideSessionStep::Accepted(accepted)
            }
            received = datagram_rx.recv() => SideSessionStep::Datagrams(received),
            termination = side_termination_rx.recv() => match termination {
                Some(termination) => SideSessionStep::Termination(termination),
                None => {
                    end_reason = "the side session termination channel closed".to_string();
                    break 'receive;
                }
            },
            _ = tick_interval.tick() => SideSessionStep::Tick,
        };
        match step {
            SideSessionStep::Command(Some(command)) => {
                if !reissue_on_side_session(
                    &mut client,
                    &events,
                    &url,
                    &command,
                    &mut track_map,
                    &mut subscription_requests,
                    &fetch_targets,
                )
                .await
                {
                    // main ループが先に終了した。side session はこのタスクの終了で閉じる
                    end_reason = "the main loop stopped receiving side session events".to_string();
                    break 'receive;
                }
            }
            SideSessionStep::Command(None) => {
                // main ループが slot を捨てた。移行済みの request の受信は続ける
                commands_open = false;
            }
            SideSessionStep::Event(received) => match received {
                Ok(Some(ClientEvent::Session(event))) => {
                    // PUBLISH_DONE / REQUEST_ERROR は移行した購読の Request ID で届くため、
                    // 対象の track 種別をここで解決して main ループへ渡す
                    let kind = match &event {
                        SessionEvent::PublishDoneReceived { request_id, .. }
                        | SessionEvent::RequestErrorReceived { request_id, .. } => {
                            subscription_requests.get(request_id).copied()
                        }
                        _ => None,
                    };
                    // REQUEST_ERROR で拒否された FETCH は応答 stream が届かないため、
                    // 配送先の対応表から外す
                    if let SessionEvent::RequestErrorReceived { request_id, .. } = &event {
                        let mut targets = lock_fetch_targets(&fetch_targets);
                        if matches!(targets.get(request_id), Some(FetchTarget::Video)) {
                            targets.remove(request_id);
                            tracing::debug!(
                                "Removed a rejected FETCH from the side session fetch targets: \
                                 request_id={request_id}"
                            );
                        }
                    }
                    // PUBLISH_DONE / REQUEST_ERROR / GOAWAY / close は main ループへ渡す。
                    // main ループが先に終了した場合は移行結果を読む者がいないため、
                    // side session の受信を終える
                    if events
                        .send(RequestMigrationEvent::SessionEvent {
                            url: url.clone(),
                            kind,
                            event,
                        })
                        .await
                        .is_err()
                    {
                        end_reason =
                            "the main loop stopped receiving side session events".to_string();
                        break 'receive;
                    }
                }
                // side session では main ループと同じく peer request を処理しない。応答を
                // 返さないと peer の control message timeout を招くため拒否する
                Ok(Some(ClientEvent::Request(request))) => {
                    let (code, reason) = request_rejection(&request.message);
                    tracing::warn!(
                        "Rejecting unexpected peer request on the request migration side session: \
                         request_id={} code={code:#x}",
                        request.request_id
                    );
                    if let Err(e) = client
                        .send_request_error(request.request_id, code, reason)
                        .await
                    {
                        tracing::warn!(
                            "Failed to reject a peer request on the request migration side session: {e}"
                        );
                        end_reason =
                            "failed to reject a peer request on the side session".to_string();
                        break 'receive;
                    }
                }
                // REQUEST_UPDATE は必ず 1 通の REQUEST_OK / REQUEST_ERROR で応答する MUST
                Ok(Some(ClientEvent::RequestUpdate(update))) => {
                    tracing::info!(
                        "Received REQUEST_UPDATE on the request migration side session: \
                         request_id={}",
                        update.request_id
                    );
                    if let Err(e) = client.send_request_ok(update.request_id).await {
                        tracing::warn!(
                            "Failed to send REQUEST_OK on the request migration side session: {e}"
                        );
                        end_reason = "failed to answer a peer request update on the side session"
                            .to_string();
                        break 'receive;
                    }
                }
                Ok(None) => {
                    end_reason = "the side session ended".to_string();
                    break 'receive;
                }
                Err(e) => {
                    end_reason = format!("the side session event loop failed: {e}");
                    break 'receive;
                }
            },
            SideSessionStep::Accepted(received) => match received {
                Ok(Some(stream)) => pending_streams.push_back(stream),
                Ok(None) => {
                    end_reason = "no more data streams on the side session".to_string();
                    break 'receive;
                }
                Err(e) => {
                    // セッション終了と接続クローズは期待される終了であるため info に揃える
                    if matches!(e, TransportError::ConnectionClosed) {
                        tracing::info!("Request migration side session closed by transport: {e}");
                    } else {
                        tracing::warn!(
                            "Failed to accept a data stream on the request migration side session: {e}"
                        );
                    }
                    end_reason = format!("failed to accept a data stream on the side session: {e}");
                    break 'receive;
                }
            },
            SideSessionStep::Datagrams(None) => {
                // datagram 受信タスクが終了した (side session の終了など)
                end_reason = "the datagram receive task ended".to_string();
                break 'receive;
            }
            SideSessionStep::Datagrams(Some(received)) => match received {
                Ok(datagrams) => {
                    let batch_len = datagrams.len();
                    for raw in datagrams {
                        // type 分岐と wire の書式検証は Session が行う (main ループと同じ)
                        let acceptance = match data_plane.recv_datagram(&raw) {
                            Ok(acceptance) => acceptance,
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to process a datagram on the request migration side \
                                     session: {e}"
                                );
                                continue;
                            }
                        };
                        let DatagramAcceptance::Object(TrackDataAcceptance::Accepted) = acceptance
                        else {
                            continue;
                        };
                        match plan_datagram(
                            &raw,
                            &track_map,
                            shared.locmaf_video.is_some(),
                            shared.locmaf_audio.is_some(),
                        ) {
                            DatagramAction::DeliverAudio { datagram, payload } => {
                                // 音声の配送経路は main ループの datagram タスクと同じ状態を
                                // 共有する。session の世代は side session のものを渡す
                                let delivery = AudioDelivery {
                                    audio_tx: &shared.audio_tx,
                                    audio_config_validated_generation: &shared
                                        .audio_config_validated_generation,
                                    session_generation: shared.generation,
                                    codec: shared
                                        .audio_codec
                                        .as_deref()
                                        .map_or(AudioCodecKind::Other, AudioCodecKind::from_codec),
                                    catalog_sample_rate: shared
                                        .audio_params
                                        .map_or(0, |(sample_rate, _)| sample_rate),
                                    catalog_channels: shared
                                        .audio_params
                                        .map_or(0, |(_, channels)| channels),
                                    recorder: shared.recorder.as_ref(),
                                    termination_tx: &shared.termination_tx,
                                    catch_up: shared.audio_catch_up.as_ref(),
                                    delivery_order: shared.audio_delivery_order.as_ref(),
                                };
                                // デコーダは購読で 1 つを共有する (main ループと同じ)
                                let mut decoder = match shared.audio_decoder.as_ref() {
                                    Some(decoder) => Some(decoder.lock().await),
                                    None => None,
                                };
                                // 移行後の再購読で使う「最後に受信した位置」を記録する
                                let location = datagram_object_location(&datagram);
                                record_last_location(
                                    &shared.last_received_locations,
                                    TrackKind::Audio,
                                    location,
                                );
                                if !delivery
                                    .deliver(
                                        Some(location),
                                        datagram.properties_data.as_deref(),
                                        payload,
                                        decoder.as_deref_mut(),
                                    )
                                    .await
                                {
                                    // LOC Properties の書式違反でセッション終了を依頼したか、
                                    // 再生側が終了した。main ループの終了経路に任せる
                                    end_reason = "the audio delivery requested the session to stop"
                                        .to_string();
                                    break 'receive;
                                }
                            }
                            // 移行対象が音声でない side session では、他の alias の datagram は
                            // 届かない。届いた場合は 1 回だけ記録する
                            DatagramAction::Unsupported { track_alias } => {
                                if unsupported_aliases.insert(track_alias) {
                                    tracing::warn!(
                                        "Ignoring media delivered as a datagram on an unsupported \
                                         track of the request migration side session: \
                                         alias={track_alias}"
                                    );
                                }
                            }
                            DatagramAction::Locmaf { track_alias } => {
                                if locmaf_aliases.insert(track_alias) {
                                    tracing::warn!(
                                        "Ignoring a LOCMAF object delivered as a datagram on the \
                                         request migration side session: LOCMAF requires stream \
                                         delivery (alias={track_alias})"
                                    );
                                }
                            }
                            DatagramAction::Ignore => {}
                        }
                    }
                    // 空のバッチのときだけ受信ループを休める (main ループと同じ)
                    if should_sleep_after_datagram_batch(batch_len) {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }
                Err(e) => {
                    if matches!(e, TransportError::ConnectionClosed) {
                        tracing::info!(
                            "Request migration side session datagram receive stopped: {e}"
                        );
                    } else {
                        tracing::warn!(
                            "Request migration side session datagram receive error: {e}"
                        );
                    }
                    end_reason = format!("the side session datagram receive failed: {e}");
                    break 'receive;
                }
            },
            SideSessionStep::Tick => {
                // main ループと同じく、session のタイマーを進める
                client.tick_now();
            }
            SideSessionStep::Termination(termination) => {
                // side session で見つけた書式違反は side session を閉じる
                close_session(&mut client, termination).await;
                end_reason =
                    "the side session was closed after a data stream format violation".to_string();
                break 'receive;
            }
        }
    }
    // datagram の受信タスクを止める。join_set が drop され、side session の stream task も
    // 打ち切られる
    datagram_task.abort();
    let _ = datagram_task.await;
    tracing::info!(
        "The request migration side session ended: url={url_display}, reason={end_reason}"
    );
    // 移行済みの request は配送されなくなる。main ループへ終了を伝えて slot を捨てさせる
    let _ = events
        .send(RequestMigrationEvent::Ended {
            url: url.clone(),
            generation,
            reason: end_reason.clone(),
        })
        .await;
    // Ended の処理で slot が捨てられるまでに届いた要求も、再発行されないまま失われないよう
    // 失敗として返す
    drain_failed_side_session_commands(&events, &url, &end_reason, &mut commands).await;
}

/// datagram 受信タスクが読む session の宛先
///
/// session 移行のたびに handle / data_plane / alias 表 / 世代が同時に変わるため、1 つの値と
/// して watch チャネルで受け渡す。別々に更新すると、旧 session の datagram を新しい表で
/// 解釈する窓ができる。
#[derive(Clone)]
struct DatagramSession {
    /// datagram を受信する handle
    handle: transport::StreamHandle,
    /// datagram を Session へ登録するための handle
    data_plane: DataPlaneHandle,
    /// Track Alias から track 種別を引く表 (session ごとに変わる)
    track_map: std::sync::Arc<HashMap<u64, TrackKind>>,
    /// この session の世代 (Audio Config の検証状態の判定に使う)
    generation: u64,
}

/// datagram 受信タスクが使う購読の状態
///
/// datagram で届く音声 Object の配送は、subgroup stream と同じデコーダ・Audio Config の
/// 検証状態・追いつき・購読境界を共有する。session 移行のたびに handle と alias 表が
/// 変わるため、それらは watch チャネルで受け取る。
struct DatagramTaskContext {
    /// 音声デコーダ (購読で 1 つ共有する)
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// Audio Config の処理を試みた session の世代 (購読で 1 つ共有する)
    audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 音声の codec (catalog の値)
    audio_codec: Option<String>,
    /// 録画先 (`--mp4` 指定時のみ)
    recorder: Option<RecorderSender>,
    /// 書式違反によるセッション終了を main ループへ依頼するチャネル
    termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// デコード済み音声フレームの送り先
    audio_tx: AudioFrameSender,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定 (購読で 1 つ共有する)
    audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置 (再購読の Location Filter に使う)
    last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    audio_params: Option<(u32, u8)>,
    /// 購読している映像 track が LOCMAF packaging か
    locmaf_video: bool,
    /// 購読している音声 track が LOCMAF packaging か
    locmaf_audio: bool,
}

/// datagram を受信し、音声 Object を subgroup stream と同じ配送経路へ流す
///
/// OBJECT_DATAGRAM の type 分岐と wire の書式検証は Session が行う (`recv_datagram`)。
/// Session は payload をアプリへ返さないため、メディアとして使う Object はこのタスクで
/// decode する。
///
/// session 移行で handle / data_plane / alias 表を差し替えるときは、その 3 つと世代を
/// 1 つの値として watch チャネルで受け取る。別々に更新すると、旧 session の datagram を
/// 新しい表で解釈する窓ができるためである。タスクを起動し直さないのは、デコーダと
/// 配送経路の状態をそのまま引き継ぐためである。
async fn run_datagram_task(
    context: DatagramTaskContext,
    mut session: tokio::sync::watch::Receiver<DatagramSession>,
) {
    // Audio Config の処理とデコードは subgroup stream と共有する。datagram の音声は
    // 購読した audio track でしか届かないため、catalog の値はここで確定できる
    // (audio track を購読していなければ audio_params は None だが、その場合
    //  track_map に Audio が入らないため配送経路には来ない)。
    // メディアとして扱えないトラックの datagram を 1 回だけ記録するための alias
    let mut unsupported_aliases: HashSet<u64> = HashSet::new();
    // LOCMAF の track の datagram を 1 回だけ記録するための alias
    let mut locmaf_aliases: HashSet<u64> = HashSet::new();
    // 最初の datagram を受け取ったことを 1 回だけ記録する。届いていないのか、届いて
    // いるのに配送経路へ流れていないのかを切り分けるために出す
    let mut datagram_received = false;
    let mut current = session.borrow_and_update().clone();
    // `recv_datagrams` は transport から datagram を取り出した後に await しないため
    // (`StreamHandle::recv_datagrams`)、select が `changed()` を選んで future を捨てても
    // 取り出し済みの datagram は失われない。新 session の datagram は新 handle 側に残る
    'receive: loop {
        let received = tokio::select! {
            received = current.handle.recv_datagrams() => received,
            changed = session.changed() => {
                if changed.is_err() {
                    // 送信側 (`run`) がこのタスクを abort する前に drop した場合に限り到達する。
                    // 受信タスクは `run` の終了時に abort されるため、通常はここへ来ない
                    break 'receive;
                }
                current = session.borrow_and_update().clone();
                tracing::info!("Datagram receive task switched to the migrated session");
                continue 'receive;
            }
        };
        let datagrams = match received {
            Ok(datagrams) => datagrams,
            Err(e) => {
                // セッション終了 (§6) と接続クローズは期待される終了であるため、
                // 異常 (warn) ではなく info に揃える
                if matches!(e, TransportError::ConnectionClosed) {
                    tracing::info!("Datagram receive error: {e}");
                } else {
                    tracing::warn!("Datagram receive error: {e}");
                }
                // 旧 session のエラーでタスクを終わらせない。GOAWAY の移行中に旧接続が
                // 閉じることは §9.2 が許容しており (timeout 前の close)、ここで終了すると
                // 移行後の datagram (音声) を受信する者が居なくなる。
                // 移行の通知 (watch の更新) を待って新しい session へ切り替える。
                // 送信側 (`run`) が drop された場合だけ終わる (run は終了時に abort する)
                if session.changed().await.is_err() {
                    break 'receive;
                }
                current = session.borrow_and_update().clone();
                tracing::info!(
                    "Datagram receive task switched to the migrated session after a receive error"
                );
                continue 'receive;
            }
        };
        if !datagram_received && !datagrams.is_empty() {
            datagram_received = true;
            tracing::info!(
                "Received the first datagram batch from the relay: count={}",
                datagrams.len()
            );
        }
        // 空のバッチのときだけ受信ループを休める。`recv_datagrams` は QUIC と QMux では
        // 1 件以上届くまで待つため、バッチがあるときの sleep はそのまま受信から再生までの
        // 遅延になる。WebTransport の `take_buffered_datagrams` はバッファが空でも即座に
        // 返りうるため、空のときだけ sleep して空回りを防ぐ
        let batch_len = datagrams.len();
        for raw in datagrams {
            if !deliver_datagram(
                &raw,
                &current,
                &context,
                &mut unsupported_aliases,
                &mut locmaf_aliases,
            )
            .await
            {
                break 'receive;
            }
        }
        if should_sleep_after_datagram_batch(batch_len) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

/// datagram 1 つを Session へ渡し、音声 Object なら配送経路へ流す
///
/// 戻り値は受信ループを続けるかどうかである。`false` は LOC Properties の書式違反で
/// セッション終了を依頼したか、再生側が終了したことを表す。`unsupported_aliases` は、
/// メディアとして扱えない track の datagram を 1 回だけ記録するために使う。
/// `locmaf_aliases` は、LOCMAF の track の datagram を 1 回だけ記録するために使う。
async fn deliver_datagram(
    raw: &[u8],
    session: &DatagramSession,
    context: &DatagramTaskContext,
    unsupported_aliases: &mut HashSet<u64>,
    locmaf_aliases: &mut HashSet<u64>,
) -> bool {
    // type 分岐は Session が行う。未知 type は
    // draft-ietf-moq-transport-23 §11 (Data Streams and Datagrams) に従いセッションクローズになる。
    // アプリ側で decode を代行せず raw を渡すのは、wire の検証順序と終了コードを
    // Session に一本化するためである (payload は改めて decode する)
    let acceptance = match session.data_plane.recv_datagram(raw) {
        Ok(acceptance) => acceptance,
        Err(e) => {
            // Session がセッションを閉じる経路である。close は main ループが送る
            tracing::warn!("Failed to process datagram: {e}");
            return true;
        }
    };
    // Padding Datagram と、フィルタを通過しなかった Object / キャンセル済み
    // subscription の Object はメディアとして扱わない
    // (draft-ietf-moq-transport-23 §3.1 (Subscriptions) / §11.5.2 (Padding Datagrams))
    let DatagramAcceptance::Object(TrackDataAcceptance::Accepted) = acceptance else {
        return true;
    };
    // 種別の判定には、この handle と同時に受け取った表を使う
    match plan_datagram(
        raw,
        &session.track_map,
        context.locmaf_video,
        context.locmaf_audio,
    ) {
        DatagramAction::DeliverAudio { datagram, payload } => {
            // session の世代は切り替えのたびに変わるため、配送のたびに作る
            let delivery = AudioDelivery {
                audio_tx: &context.audio_tx,
                audio_config_validated_generation: &context.audio_config_validated_generation,
                session_generation: session.generation,
                codec: context
                    .audio_codec
                    .as_deref()
                    .map_or(AudioCodecKind::Other, AudioCodecKind::from_codec),
                catalog_sample_rate: context
                    .audio_params
                    .map_or(0, |(sample_rate, _)| sample_rate),
                catalog_channels: context.audio_params.map_or(0, |(_, channels)| channels),
                recorder: context.recorder.as_ref(),
                termination_tx: &context.termination_tx,
                catch_up: context.audio_catch_up.as_ref(),
                delivery_order: context.audio_delivery_order.as_ref(),
            };
            // デコーダは subscription で 1 つを共有する。stream task と同じく
            // デコードが終わるまでロックを保持する
            let mut decoder = match context.audio_decoder.as_ref() {
                Some(decoder) => Some(decoder.lock().await),
                None => None,
            };
            // 移行後の再購読で使う「最後に受信した位置」を記録する
            let location = datagram_object_location(&datagram);
            record_last_location(&context.last_received_locations, TrackKind::Audio, location);
            delivery
                .deliver(
                    Some(location),
                    datagram.properties_data.as_deref(),
                    payload,
                    decoder.as_deref_mut(),
                )
                .await
        }
        // 映像とカタログの datagram は本 example では扱わない。LOC の映像は
        // 1 group = 1 unidirectional stream で配送され (draft-ietf-moq-loc-05 §4.2)、
        // moq-pub も datagram では送らない
        DatagramAction::Unsupported { track_alias } => {
            if unsupported_aliases.insert(track_alias) {
                tracing::warn!(
                    "Ignoring media delivered as a datagram on an unsupported track: alias={track_alias}"
                );
            }
            true
        }
        DatagramAction::Locmaf { track_alias } => {
            if locmaf_aliases.insert(track_alias) {
                tracing::warn!(
                    "Ignoring a LOCMAF object delivered as a datagram: LOCMAF requires stream delivery (alias={track_alias})"
                );
            }
            true
        }
        DatagramAction::Ignore => true,
    }
}

/// 接続とカタログ購読の結果
///
/// [`run`] の前半 (接続・タイムアウト設定・カタログ購読・カタログの解決) で作り、後半
/// (トラックの購読・録画器とチャネルの準備) へ渡す。
struct CatalogSession {
    /// 現在の session を駆動するクライアント
    client: MoqtClient,
    /// 現在の session の data stream の受信口
    recv_acceptor: transport::StreamAcceptor,
    /// 受信 stream を Session へ登録するためのハンドル
    data_plane: DataPlaneHandle,
    /// SUBSCRIBE_TRACKS に使う namespace prefix
    subscribe_tracks_namespace: TrackNamespace,
    /// session 移行で catalog を張り直すときに使う namespace
    catalog_namespace_for_migration: TrackNamespace,
    /// catalog 購読の結果
    catalog_sub: SubscribeResult,
    /// 起動時の catalog の圧縮方式
    initial_catalog_compression: Option<MsfCompression>,
    /// 適用済みのカタログ状態
    catalog_state: MsfCatalogReceiver,
    /// catalog から解決したビデオトラック情報
    video_info: Option<VideoTrackInfo>,
    /// catalog から解決したオーディオトラック情報
    audio_info: Option<AudioTrackInfo>,
    /// 映像トラックを購読するか
    subscribe_video: bool,
    /// 音声トラックを購読するか
    subscribe_audio: bool,
    /// 現在受信前提の購読の request id
    active_requests: HashSet<u64>,
    /// PUBLISH_DONE の終端待ち
    publish_done_pending: HashMap<u64, (TrackKind, PublishDoneKind)>,
    /// 恒久的に終了した track
    permanently_ended_tracks: HashSet<TrackKind>,
    /// 移行待ち (GOING_AWAY) の track
    migration_pending_tracks: HashSet<TrackKind>,
}

/// トラック購読と実行時状態の準備に使う入力
///
/// [`prepare_runtime`] へ、[`run`] の引数のうち購読の確立後に受け取るものをまとめて渡す。
struct RuntimeSetup<'a> {
    /// パイプラインの設定
    config: &'a Config,
    /// 再生するか
    playback: bool,
    /// 生成するタスクのメトリクスを収集する monitor
    task_monitor: &'a tokio_metrics::TaskMonitor,
    /// デコード済み映像フレームの送り先
    frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    audio_tx: AudioFrameSender,
    /// 表示待ちの映像フレーム数
    display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// graceful shutdown の契機を受信する monitor
    shutdown_monitor: tokio_utils::ShutdownMonitor,
    /// 再生側の終了を伝える受信器
    player_stop: tokio::sync::oneshot::Receiver<()>,
}

/// 接続を確立した session の状態
///
/// カタログ購読の前に確定する値をまとめ、カタログ購読の関数へ渡す。
struct ConnectedSession {
    /// 現在の session を駆動するクライアント
    client: MoqtClient,
    /// 現在の session の data stream の受信口
    recv_acceptor: transport::StreamAcceptor,
    /// 受信 stream を Session へ登録するためのハンドル
    data_plane: DataPlaneHandle,
    /// SUBSCRIBE_TRACKS に使う namespace prefix
    subscribe_tracks_namespace: TrackNamespace,
    /// catalog 購読に使う namespace
    catalog_namespace: TrackNamespace,
}

/// 接続を確立し、SETUP ハンドシェイクとタイムアウト設定を行う
///
/// 名前解決、解決したアドレスのフォールバック、transport ごとの分岐は tokio_moq の共通の
/// 接続経路が担う (GOAWAY 後の移行でも同じ経路を使う)。
async fn connect_subscriber(
    config: &Config,
    namespace: TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<ConnectedSession> {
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

    // 1. 接続確立と SETUP ハンドシェイク
    //
    // 名前解決、解決したアドレスのフォールバック、transport ごとの分岐は
    // tokio_moq の共通の接続経路が担う (GOAWAY 後の移行でも同じ経路を使う)。
    let (mut client, recv_acceptor) = tokio_moq::connect(
        &tokio_moq::ConnectParams {
            url: &config.url,
            transport: config.transport,
            cert: config.cert.as_deref(),
            insecure: config.insecure,
            impl_name: "moq-sub",
            // subscriber は WebTransport 経路で datagram を継続受信する
            receive_datagrams: true,
            // subscriber は datagram を送らない
            datagram_max_size: None,
            multipath: config.multipath.clone(),
            happy_eyeballs: happy_eyeballs::Config::default(),
        },
        task_monitor,
    )
    .await?;

    // CLI で §8.8 表現としてパース済みの namespace をそのまま使う
    // `config` から move して受け取る。購読呼び出しを catalog track の namespace に変える 1 行の
    // 変更は、move 済みの値の再利用としてコンパイルエラーになる
    // SUBSCRIBE_TRACKS の prefix と、GOAWAY 移行後に同じ prefix で送り直すための複製。
    // `namespace` は catalog の購読で move するため、先に複製を取っておく
    let subscribe_tracks_namespace = namespace.clone();
    let data_plane = client.data_plane();

    // 2. タイムアウト設定
    client.set_control_message_timeout_ms(Some(30000));
    client.set_data_stream_timeout_ms(Some(30000));
    tracing::info!(
        "Session timeouts: control={:?}ms, data={:?}ms",
        client.control_message_timeout_ms(),
        client.data_stream_timeout_ms(),
    );

    Ok(ConnectedSession {
        client,
        recv_acceptor,
        data_plane,
        subscribe_tracks_namespace,
        catalog_namespace: namespace,
    })
}

/// FILL_PARAMETERS 付き SUBSCRIBE でカタログを取得し、購読する track を決める
///
/// カタログを購読して fill fetch stream と購読で届くカタログを解決し、映像 / 音声の
/// 購読可否と `targetLatency` の反映までを担う。
async fn subscribe_catalog(
    connected: ConnectedSession,
    config: &Config,
    target_latency_ms: &std::sync::Arc<std::sync::atomic::AtomicI64>,
    video_subscribed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<CatalogSession> {
    let ConnectedSession {
        mut client,
        mut recv_acceptor,
        data_plane,
        subscribe_tracks_namespace,
        catalog_namespace: namespace,
    } = connected;

    // 3. カタログを FILL_PARAMETERS 付き SUBSCRIBE で取得する
    // 移行 (GOAWAY) で catalog を張り直すときに使う namespace
    let catalog_namespace_for_migration = namespace.clone();
    let catalog_sub = subscribe_catalog_track(&mut client, config, &namespace).await?;

    // 現在受信前提の購読の request id。PUBLISH_DONE を受けた request はここから外し、
    // shutdown 時の STOP_SENDING 対象を絞る
    let mut active_requests: HashSet<u64> = HashSet::new();
    active_requests.insert(catalog_sub.request_id);
    // PUBLISH_DONE で Terminated になった購読の終了待ち
    //
    // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) は購読単位の終端であり、
    // §12.4 (Publish Done Codes) は status ごとに意味が異なる。1 track の終了で
    // `peer_ended` を立ててパイプライン全体を終了させるのではなく、終了待ちの
    // request を Session の cleanup_ready の完了まで追い、cleanup できた track だけを
    // 終了させる
    let publish_done_pending: HashMap<u64, (TrackKind, PublishDoneKind)> = HashMap::new();
    // 恒久的に終了した track (media に加えて catalog も) と、移行待ち
    // (GOING_AWAY) の track。全 media 終了の判定は video / audio のみを見るため、
    // catalog がこの集合に載っても media の終了判定には影響しない
    //
    // 起動時の購読 (catalog / video / audio) は、購読を確立したときに active_requests へ
    // 登録する。reissue / session 移行の経路は張り直した new request_id を登録する。reissue
    // 成功時 / session 移行成功時に `migration_pending_tracks` は解除される
    let permanently_ended_tracks: HashSet<TrackKind> = HashSet::new();
    let migration_pending_tracks: HashSet<TrackKind> = HashSet::new();

    // fill fetch stream と購読で届くカタログを読み、MSF の配置規則で適用する
    let initial_catalog_compression = catalog_track_compression(&catalog_sub.track_properties)?;
    let CatalogResolution {
        state: catalog_state,
        video: video_info,
        audio: audio_info,
        video_latency,
        audio_latency,
    } = resolve_initial_catalog(
        &mut recv_acceptor,
        &data_plane,
        &catalog_sub,
        namespace,
        initial_catalog_compression,
    )
    .await?;
    log_catalog_tracks(&video_info, &audio_info);
    let (subscribe_video, subscribe_audio) =
        select_subscription_targets(config, &video_info, &audio_info, video_subscribed)?;
    apply_catalog_target_latency(
        &catalog_state,
        target_latency_ms,
        video_latency,
        audio_latency,
        subscribe_video,
        subscribe_audio,
    );

    Ok(CatalogSession {
        client,
        recv_acceptor,
        data_plane,
        subscribe_tracks_namespace,
        catalog_namespace_for_migration,
        catalog_sub,
        initial_catalog_compression,
        catalog_state,
        video_info,
        audio_info,
        subscribe_video,
        subscribe_audio,
        active_requests,
        publish_done_pending,
        permanently_ended_tracks,
        migration_pending_tracks,
    })
}

/// FILL_PARAMETERS 付き SUBSCRIBE でカタログトラックを購読する
///
/// MSF は catalog の取得に "SUBSCRIBE with a Joining FETCH (offset = 0)" を MUST とする
/// (draft-ietf-moq-msf-02 §5 (Catalog))。Joining FETCH は draft-20 で削除され
/// (draft-ietf-moq-transport-23 Appendix A.4 の "Since draft-ietf-moq-transport-19" に記録)、
/// §3.5 (Joining an Ongoing Track) が示す購読パターンに置き換わった:
///
/// 1. catalog track を Location Filter Next Object (§9.19.9 Table 6 の Type 0x05) と
///    FILL_PARAMETERS (§9.19.15) で SUBSCRIBE する。FILL 内側の Location Filter は
///    現在 Group の先頭から埋める Relative Start (Type 0x01 の StartGroup=1) にする
/// 2. publisher は fill range を fill fetch stream (§3.4) で送る。購読より前に publish
///    された独立カタログがこれで届き、以後の delta は購読で届く。どちらも同じ
///    `MsfCatalogReceiver` へ到着順に適用する
///
/// Group ID を 0 と仮定してはならない。publisher は再起動時に以前 publish したどの
/// Group ID よりも大きい値から始める MUST があり (draft-ietf-moq-msf-02 §6.1
/// (Group numbering))、Unix epoch ミリ秒を開始値にする実装が一般的である。
///
/// C4M 認可トークンは `MoqtClient` が URL の C4M トークンをすべて付けるため、ここでは
/// 指定しない (draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization))。
async fn subscribe_catalog_track(
    client: &mut MoqtClient,
    config: &Config,
    namespace: &TrackNamespace,
) -> Result<SubscribeResult> {
    let catalog_params = with_rendezvous_timeout(
        catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
        config.rendezvous_timeout_ms,
    );
    let catalog_sub = client
        .subscribe_track_with_parameters(
            namespace.clone(),
            MSF_CATALOG_TRACK_NAME.to_vec(),
            catalog_params,
        )
        .await?;
    tracing::info!(
        "Subscribed to catalog track: alias={}, request_id={}, largest_object={:?}",
        catalog_sub.track_alias,
        catalog_sub.request_id,
        catalog_sub.largest_object,
    );
    Ok(catalog_sub)
}

/// fill fetch stream と購読で届くカタログを読み、MSF の配置規則で適用する
async fn resolve_initial_catalog(
    recv_acceptor: &mut transport::StreamAcceptor,
    data_plane: &DataPlaneHandle,
    catalog_sub: &SubscribeResult,
    namespace: TrackNamespace,
    compression: Option<MsfCompression>,
) -> Result<CatalogResolution> {
    receive_catalog(
        recv_acceptor,
        data_plane,
        catalog_sub.request_id,
        catalog_sub.track_alias,
        namespace,
        compression,
    )
    .await
}

/// catalog から解決したトラックの情報をログに出す
fn log_catalog_tracks(video_info: &Option<VideoTrackInfo>, audio_info: &Option<AudioTrackInfo>) {
    if let Some(v) = video_info {
        tracing::info!(
            "Catalog video track: namespace={}, name={}, codec={}, {}x{} @ {} fps",
            serialize_namespace(&v.namespace),
            v.track_name,
            v.codec,
            v.width,
            v.height,
            v.fps,
        );
    }
    if let Some(a) = audio_info {
        tracing::info!(
            "Catalog audio track: namespace={}, name={}, codec={}, samplerate={}, channel_config={}",
            serialize_namespace(&a.namespace),
            a.track_name,
            a.codec,
            a.samplerate,
            a.channel_config,
        );
    }
}

/// 購読する track を決め、プレイヤーへ映像購読の有無を渡す
///
/// cli で無効化されたトラックは購読しない。映像トラックを購読しているかをプレイヤーへ
/// 渡す。音声だけの購読では、プレイヤーが到着基準の再生の遅れに下限を足し、目標の時刻を
/// 守らない並べ方にする。
fn select_subscription_targets(
    config: &Config,
    video_info: &Option<VideoTrackInfo>,
    audio_info: &Option<AudioTrackInfo>,
    video_subscribed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(bool, bool)> {
    let subscribe_video = config.video_enabled && video_info.is_some();
    let subscribe_audio = config.audio_enabled && audio_info.is_some();
    if !subscribe_video && !subscribe_audio {
        return Err(Error::Other(
            "no tracks to subscribe (catalog does not provide enabled video/audio track)"
                .to_string(),
        ));
    }
    let audio_only_subscription = is_audio_only_subscription(subscribe_video, subscribe_audio);
    video_subscribed.store(subscribe_video, std::sync::atomic::Ordering::Relaxed);
    if audio_only_subscription {
        tracing::info!(
            "Subscribing to the audio track only; the audio playout uses the audio-only arrival delay floor"
        );
    }
    Ok((subscribe_video, subscribe_audio))
}

/// カタログの targetLatency をプレイヤーへ渡す
///
/// プレイヤーは時間軸の表示の遅れの下限として反映する。対象は実際に購読する track の
/// render group に属する track に限る (別の render group の宣言値を購読中の track に
/// 適用しない。draft-ietf-moq-msf-02 §5.2.9 は同じ render group の track が同一の
/// targetLatency を持つことを MUST とする)。
fn apply_catalog_target_latency(
    catalog_state: &MsfCatalogReceiver,
    target_latency_ms: &std::sync::Arc<std::sync::atomic::AtomicI64>,
    video_latency: Option<SubscribedTrackLatency>,
    audio_latency: Option<SubscribedTrackLatency>,
    subscribe_video: bool,
    subscribe_audio: bool,
) {
    let subscribed_latencies = subscribed_track_latencies(
        video_latency,
        audio_latency,
        subscribe_video,
        subscribe_audio,
    );
    let catalog_target_latency_ms = match catalog_state.catalog() {
        Some(catalog) => catalog_target_latency_ms(&catalog.tracks, &subscribed_latencies),
        None => None,
    };
    if let Some(catalog_target_latency_ms) = catalog_target_latency_ms {
        target_latency_ms.store(
            catalog_target_latency_ms,
            std::sync::atomic::Ordering::Relaxed,
        );
        tracing::info!("Using catalog targetLatency: {catalog_target_latency_ms}ms");
    }
}

/// 接続を確立し、タイムアウトを設定してカタログを購読・解決する
///
/// カタログの購読は FILL_PARAMETERS 付き SUBSCRIBE で行い、fill fetch stream と購読で
/// 届くカタログを解決する。解決した track の選択 (映像 / 音声の購読可否) と
/// `targetLatency` の反映までを担う。
async fn connect_and_subscribe_catalog(
    config: &Config,
    namespace: TrackNamespace,
    task_monitor: &tokio_metrics::TaskMonitor,
    target_latency_ms: &std::sync::Arc<std::sync::atomic::AtomicI64>,
    video_subscribed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<CatalogSession> {
    let connected = connect_subscriber(config, namespace, task_monitor).await?;
    subscribe_catalog(connected, config, target_latency_ms, video_subscribed).await
}

/// トラックを購読し、録画器・デコーダ・チャネルを用意して受信ループの状態を組み立てる
///
/// カタログが示す映像 / 音声トラックを購読し、MP4 録画とデコーダを準備する。その後、
/// stream task と datagram 受信タスクが使うチャネルと共有状態を作り、[`PipelineState`] を返す。
/// 映像トラックの購読に使う main ループ側の状態
struct SubscribeVideoContext<'a> {
    /// 現在の session を駆動するクライアント
    client: &'a mut MoqtClient,
    /// catalog から解決した映像トラック情報
    video_info: &'a Option<VideoTrackInfo>,
    /// パイプラインの設定
    config: &'a Config,
    /// Track Alias から track 種別を引く表
    track_map: &'a mut HashMap<u64, TrackKind>,
    /// 現在受信前提の購読の request id
    active_requests: &'a mut HashSet<u64>,
    /// 自側が発行した FETCH の配送先
    fetch_targets: &'a SharedFetchTargets,
    /// 再発行に使うメディア FETCH の要求内容
    fetch_requests: &'a mut HashMap<u64, FetchRequestTarget>,
    /// 映像購読の request id
    video_request_id: &'a mut Option<u64>,
    /// 映像購読の track alias
    video_alias: &'a mut Option<u64>,
    /// 映像の購読境界 (SUBSCRIBE_OK の Largest Object)
    video_largest_object: &'a mut Option<Location>,
    /// 映像の codec (catalog の値)
    video_codec: &'a mut Option<String>,
    /// 再生するか
    playback: bool,
    /// 録画するか
    recording_requested: bool,
}

/// 映像トラックを購読し、直近の Group の FETCH と復号器の確認を行う
///
/// 購読より前に publish された Group は購読では届かないため、SUBSCRIBE_OK の Largest Object を
/// 基準に直近の Group を FETCH で要求する。再生する場合は復号器を 1 つ作って利用可能か
/// 確認する (録画のみの場合は復号器が無くても録画を続ける)。
async fn subscribe_video_track(context: SubscribeVideoContext<'_>) -> Result<()> {
    let SubscribeVideoContext {
        client,
        video_info,
        config,
        track_map,
        active_requests,
        fetch_targets,
        fetch_requests,
        video_request_id,
        video_alias,
        video_largest_object,
        video_codec,
        playback,
        recording_requested,
    } = context;

    let v = video_info.as_ref().expect("video_info is Some");
    let video_sub = client
        .subscribe_track_with_parameters(
            v.namespace.clone(),
            v.track_name.as_bytes().to_vec(),
            // 起動時は前の session が無いため Location Filter を載せない
            with_rendezvous_timeout(
                video_subscribe_parameters(None),
                config.rendezvous_timeout_ms,
            ),
        )
        .await?;
    tracing::info!(
        "Subscribed to video track: alias={}, request_id={}",
        video_sub.track_alias,
        video_sub.request_id,
    );
    track_map.insert(video_sub.track_alias, TrackKind::Video);
    *video_alias = Some(video_sub.track_alias);
    *video_request_id = Some(video_sub.request_id);
    active_requests.insert(video_sub.request_id);
    *video_largest_object = video_sub.largest_object;

    // REQUEST_UPDATE で video subscription の subscriber priority を変更するサンプル
    //
    // C4M 認可トークンは `MoqtClient::send_request_update` が付けるため、ここでは
    // 指定しない (draft-ietf-moq-msf-02 §11.5.3)。SUBSCRIBE と同じトークンを
    // REQUEST_UPDATE にも MUST 付与する。
    let mut params = shiguredo_moqt::message_parameter::MessageParameters::new();
    params.push(shiguredo_moqt::message_parameter::MessageParameter {
        param_type: shiguredo_moqt::message_parameter::PARAM_SUBSCRIBER_PRIORITY,
        value: shiguredo_moqt::message_parameter::MessageParameterValue::Uint8(192),
    });
    if let Err(e) = client
        .send_request_update(video_sub.request_id, params)
        .await
    {
        tracing::warn!("Failed to send REQUEST_UPDATE for video subscription: {e}");
    }

    // 購読より前に publish された Group は購読では届かない。SUBSCRIBE_OK の
    // Largest Object を基準に直近の Group を FETCH で要求し、映像はその範囲の
    // キーフレームから復号を始められるようにする (draft-ietf-moq-transport-23 §3.5.1)。
    // 購読の優先度を変えたあとに発行する (§9.19.7 の SUBSCRIBER PRIORITY を
    // FETCH 応答にも効かせるため)
    if let Some((request_id, request)) = fetch_recent_video_groups(
        client,
        &SubscribeTarget {
            namespace: v.namespace.clone(),
            track_name: v.track_name.as_bytes().to_vec(),
        },
        video_sub.largest_object,
    )
    .await
    {
        lock_fetch_targets(fetch_targets).insert(request_id, FetchTarget::Video);
        fetch_requests.insert(request_id, request);
    }

    // ビデオデコーダの初期化確認 (再生を行わない場合はデコードしないため省略する)。
    // 録画中はデコーダが使えなくても録画を続けるため、警告に留める。
    //
    // 保護された track は復号できないため、デコーダのプローブも行わない。カタログの
    // codec をそのまま受け入れる (再生しないことはカタログ解決時に警告済み)
    if playback && !v.protected {
        match decoder::build_video_decoder(&v.codec) {
            Ok(_probe) => {
                drop(_probe);
                tracing::info!("Video decoder available (codec={})", v.codec);
            }
            Err(e) if recording_requested => {
                tracing::warn!(
                    "Video decoder is unavailable; recording without video playback: {e}"
                );
            }
            Err(e) => return Err(e),
        }
    }
    *video_codec = Some(v.codec.clone());
    Ok(())
}

/// 音声トラックの購読に使う main ループ側の状態
struct SubscribeAudioContext<'a> {
    /// 現在の session を駆動するクライアント
    client: &'a mut MoqtClient,
    /// catalog から解決した音声トラック情報
    audio_info: &'a Option<AudioTrackInfo>,
    /// パイプラインの設定
    config: &'a Config,
    /// Track Alias から track 種別を引く表
    track_map: &'a mut HashMap<u64, TrackKind>,
    /// 現在受信前提の購読の request id
    active_requests: &'a mut HashSet<u64>,
    /// 音声購読の request id
    audio_request_id: &'a mut Option<u64>,
    /// 音声購読の track alias
    audio_alias: &'a mut Option<u64>,
    /// 音声の購読境界 (SUBSCRIBE_OK の Largest Object)
    audio_largest_object: &'a mut Option<Location>,
}

/// 音声トラックを購読し、catalog の channelConfig をサンプルレートとチャンネル数へ解決する
async fn subscribe_audio_track(context: SubscribeAudioContext<'_>) -> Result<Option<(u32, u8)>> {
    let SubscribeAudioContext {
        client,
        audio_info,
        config,
        track_map,
        active_requests,
        audio_request_id,
        audio_alias,
        audio_largest_object,
    } = context;

    let a = audio_info.as_ref().expect("audio_info is Some");
    let audio_sub = client
        .subscribe_track_with_parameters(
            a.namespace.clone(),
            a.track_name.as_bytes().to_vec(),
            // 起動時は前の session が無く、パイプラインが載せるパラメータは無い
            with_rendezvous_timeout(
                audio_subscribe_parameters(None),
                config.rendezvous_timeout_ms,
            ),
        )
        .await?;
    tracing::info!(
        "Subscribed to audio track: alias={}, request_id={}",
        audio_sub.track_alias,
        audio_sub.request_id,
    );
    track_map.insert(audio_sub.track_alias, TrackKind::Audio);
    *audio_alias = Some(audio_sub.track_alias);
    *audio_request_id = Some(audio_sub.request_id);
    active_requests.insert(audio_sub.request_id);
    *audio_largest_object = audio_sub.largest_object;

    let channels = match a.channel_config.as_str() {
        "1" => 1u8,
        "2" => 2u8,
        other => {
            return Err(Error::Other(format!(
                "unsupported audio channel_config: {other}"
            )));
        }
    };
    Ok(Some((a.samplerate, channels)))
}

/// 録音器とデコーダの準備に使う入力
struct RecorderSetup<'a> {
    /// パイプラインの設定
    config: &'a Config,
    /// 再生するか
    playback: bool,
    /// 録画するか
    recording_requested: bool,
    /// 映像トラックを購読するか
    subscribe_video: bool,
    /// catalog から解決した映像トラック情報
    video_info: &'a Option<VideoTrackInfo>,
    /// catalog から解決した音声トラック情報
    audio_info: &'a Option<AudioTrackInfo>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    audio_params: Option<(u32, u8)>,
    /// 音声の codec (catalog の値)
    audio_codec: Option<&'a str>,
}

/// 録音器と共有デコーダを準備した結果
struct PreparedResources {
    /// 購読で共有する音声デコーダ
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画先の録画器 (`--mp4` 指定時のみ)
    recorder: Option<Recorder>,
    /// 録画器への送り口 (`--mp4` 指定時のみ)
    recorder_sender: Option<RecorderSender>,
}

/// 音声デコーダ、MP4 録画のセットアップ、録画器を準備する
///
/// デコーダは録画のセットアップより先に作る。AAC は AudioToolbox の出力がステレオ固定で
/// catalog の channelConfig と食い違うことがあり、再生と録画に渡すチャンネル数を
/// デコーダの出力に合わせるためである。
/// 録画対象のトラック情報を確定してライタースレッドを起動する
fn start_media_recorder(
    config: &Config,
    subscribe_video: bool,
    video_info: &Option<VideoTrackInfo>,
    audio_info: &Option<AudioTrackInfo>,
    audio_params: Option<(u32, u8)>,
    audio_codec: Option<&str>,
) -> Result<(Option<Recorder>, Option<RecorderSender>)> {
    // 録画対象のトラック情報を確定してライタースレッドを起動する。stream task が動き出す前に
    // 起動するため、最初のサンプルより先にセットアップが反映される。
    let mut video_setup = if subscribe_video {
        let v = video_info.as_ref().expect("video_info is Some");
        Some(VideoSetup {
            codec: v.codec.clone(),
            fps: v.fps,
            width: v.width,
            height: v.height,
            sample_entry: v
                .locmaf
                .as_ref()
                .map(|locmaf| locmaf.sample_entry().clone()),
        })
    } else {
        None
    };
    // LOCMAF の track は CMAF Header の stsd に sample entry を持つため、Opus だけでなく
    // AAC もその entry のまま録画できる。
    let locmaf_audio_entry = audio_info
        .as_ref()
        .and_then(|audio| audio.locmaf.as_ref())
        .map(|locmaf| locmaf.sample_entry().clone());
    // LOC の MP4 録画の音声トラックは Opus と AAC-LC に対応する。bare `mp4a` は AAC-LC を
    // 特定しない (RFC 6381 §3.3) ため、音声の録画対象には入れるが、Audio Config が AAC-LC と
    // 解析できた場合だけ sample entry を作る (録画器が判定する)。それ以外の codec は音声を
    // 録画せず警告する (映像のみの MP4 になる)
    let mut audio_setup = match (audio_params, audio_codec, locmaf_audio_entry) {
        (Some((sample_rate, channels)), Some(codec), Some(sample_entry)) => Some(AudioSetup {
            sample_rate,
            channels,
            codec: codec.to_string(),
            sample_entry: Some(sample_entry),
        }),
        (Some((sample_rate, channels)), Some(codec), None) if is_recordable_audio_codec(codec) => {
            Some(AudioSetup {
                sample_rate,
                channels,
                codec: codec.to_string(),
                sample_entry: None,
            })
        }
        (Some(_), Some(codec), None) if config.mp4.is_some() => {
            tracing::warn!(
                "MP4 recording supports Opus and AAC-LC audio for loc packaging; audio is not recorded (catalog codec: {codec})"
            );
            None
        }
        _ => None,
    };

    // 録画する track に CENC で保護されたものが含まれる場合だけ fragmented MP4 にする。
    // CENC の per-sample 情報は非 fragmented MP4 の `Mp4FileMuxer` では表現できない
    // (ISO/IEC 23001-7:2023 7.2)。保護が 1 つも含まれない場合は従来の非 fragmented の
    // 経路をそのまま使う。
    let video_protected =
        video_setup.is_some() && video_info.as_ref().is_some_and(|video| video.protected);
    let audio_protected =
        audio_setup.is_some() && audio_info.as_ref().is_some_and(|audio| audio.protected);
    // 録画しない場合は形式も録画対象も決めない (警告も出さない)
    let fragmented = config.mp4.is_some() && (video_protected || audio_protected);
    let mut pssh_boxes = Vec::new();
    if fragmented {
        // fragmented 経路に載せられるのは LOCMAF の track だけである。loc packaging の
        // track は chunk 単位の sample 列と CMAF Header の sample entry を持たないため、
        // 録画対象から外す
        let mut excluded = Vec::new();
        if let Some(video) = video_info.as_ref()
            && video_setup.is_some()
            && video.locmaf.is_none()
        {
            excluded.push(video.track_name.clone());
            video_setup = None;
        }
        if let Some(audio) = audio_info.as_ref()
            && audio_setup.is_some()
            && audio.locmaf.is_none()
        {
            excluded.push(audio.track_name.clone());
            audio_setup = None;
        }
        if !excluded.is_empty() {
            tracing::warn!(
                "Excluding non-LOCMAF tracks from the fragmented MP4 recording: tracks={excluded:?}"
            );
        }
        // 録画する track の CMAF Header の pssh を和集合にする (映像、音声の順)。
        // 同一の box だけを重複から除く。カタログの pssh は Base64 文字列であり init
        // segment の box と同一とは限らないため、init segment を正とする
        let mut append_pssh = |locmaf: &LocmafTrack| {
            for pssh_box in locmaf.pssh_boxes() {
                if !pssh_boxes.contains(pssh_box) {
                    pssh_boxes.push(pssh_box.clone());
                }
            }
        };
        if video_setup.is_some()
            && let Some(locmaf) = video_info.as_ref().and_then(|video| video.locmaf.as_ref())
        {
            append_pssh(locmaf);
        }
        if audio_setup.is_some()
            && let Some(locmaf) = audio_info.as_ref().and_then(|audio| audio.locmaf.as_ref())
        {
            append_pssh(locmaf);
        }
    }
    let recorder = match config.mp4.as_deref() {
        Some(path) => Some(Recorder::start(
            path,
            Setup {
                video: video_setup,
                audio: audio_setup,
                fragmented,
                pssh_boxes,
            },
        )?),
        None => None,
    };
    let recorder_sender = recorder.as_ref().map(|recorder| recorder.sender());
    Ok((recorder, recorder_sender))
}

fn prepare_recorders_and_decoders(inputs: RecorderSetup<'_>) -> Result<PreparedResources> {
    let RecorderSetup {
        config,
        playback,
        recording_requested,
        subscribe_video,
        video_info,
        audio_info,
        audio_params,
        audio_codec,
    } = inputs;

    // 音声は 1 object = 1 subgroup stream で届く (LOC draft-ietf-moq-loc-05 §4.1)。
    // stream ごとにデコーダを作り直すと 20 ms ごとにデコーダ状態が失われ、
    // フレーム境界で波形が不連続になってノイズになる。
    // subscription で 1 つのデコーダを共有し、Audio Config の検証済み世代も共有する。
    // 録画中はデコーダが使えなくても録画を続けるため、警告に留める。
    //
    // デコーダは録画のセットアップより先に作る。AAC は AudioToolbox の出力がステレオ固定で
    // catalog の channelConfig と食い違うことがあり、再生と録画に渡すチャンネル数を
    // デコーダの出力に合わせるためである。
    //
    // CENC で保護された track は復号できないため、デコーダを作らない (再生しない)。
    // 判定はカタログ解決時の [`resolve_locmaf_protection`] が track ごとに 1 回だけ行う。
    let audio_protected = audio_info.as_ref().is_some_and(|audio| audio.protected);
    let audio_decoder = if audio_protected {
        None
    } else {
        match (playback, audio_params, audio_codec) {
            (true, Some((sample_rate, channels)), Some(codec)) => {
                match AudioDecoder::build(codec, sample_rate, channels) {
                    Ok(decoder) => {
                        tracing::info!(
                            "Audio decoder available (codec={}, sample_rate={}, channels={})",
                            codec,
                            sample_rate,
                            decoder.channels()
                        );
                        // AAC は入力がモノラルでも AudioToolbox がステレオへアップミックスする。
                        // catalog の channelConfig と食い違っても再生と録画は継続する
                        // (Opus の OpusHead 検証と同じ方針)
                        if decoder.channels() != channels {
                            tracing::warn!(
                                "Audio decoder output channels {} do not match catalog channelConfig {} (playback continues)",
                                decoder.channels(),
                                channels,
                            );
                        }
                        Some(decoder)
                    }
                    Err(e) if recording_requested => {
                        tracing::warn!(
                            "Audio decoder is unavailable; recording without audio playback: {e}"
                        );
                        None
                    }
                    Err(e) => return Err(e),
                }
            }
            // `audio_params` が Some なら catalog の audio track は codec を持つ
            // (extract_audio_info が codec を必須とする) ため、この経路は型上の防御である
            (true, Some(_), None) => {
                tracing::warn!("Audio track has no codec; audio playback is disabled");
                None
            }
            _ => None,
        }
    };

    let (recorder, recorder_sender) = start_media_recorder(
        config,
        subscribe_video,
        video_info,
        audio_info,
        audio_params,
        audio_codec,
    )?;

    // stream task は `Arc<Mutex<...>>` でデコーダを共有する
    let audio_decoder =
        audio_decoder.map(|decoder| std::sync::Arc::new(tokio::sync::Mutex::new(decoder)));
    Ok(PreparedResources {
        audio_decoder,
        recorder,
        recorder_sender,
    })
}

/// チャネル生成に使う、購読の確立後に用意できる値
struct ChannelSetupInputs<'a> {
    /// 現在の session を駆動するクライアント
    client: &'a MoqtClient,
    /// 受信 stream を Session へ登録するためのハンドル
    data_plane: &'a DataPlaneHandle,
    /// 生成するタスクのメトリクスを収集する monitor
    task_monitor: &'a tokio_metrics::TaskMonitor,
    /// Track Alias から track 種別を引く表 (Arc で共有する前のもの)
    track_map: HashMap<u64, TrackKind>,
    /// デコード済み音声フレームの送り先
    audio_tx: &'a AudioFrameSender,
    /// 購読で共有する音声デコーダ
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 音声のサンプルレートとチャンネル数
    audio_params: Option<(u32, u8)>,
    /// 音声の codec
    audio_codec: Option<String>,
    /// 録画先の録画器
    recorder: Option<Recorder>,
    /// 録画器への送り口
    recorder_sender: Option<RecorderSender>,
    /// 音声の購読境界
    audio_largest_object: Option<Location>,
    /// 映像の購読境界
    video_largest_object: Option<Location>,
    /// LOCMAF の映像 track の再構成情報 (loc packaging の track は `None`)
    locmaf_video: Option<Arc<LocmafTrack>>,
    /// LOCMAF の音声 track の再構成情報 (loc packaging の track は `None`)
    locmaf_audio: Option<Arc<LocmafTrack>>,
    /// LOCMAF の映像 track が対応外になったことを共有する状態
    locmaf_video_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_audio_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
}

/// 受信ループと stream task が使うチャネル・共有状態
struct StreamChannels {
    /// session の世代
    session_generation: u64,
    /// Audio Config の処理を試みた session の世代
    audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 受信側の音声の追いつき
    audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定
    audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// 映像の購読境界と送出順の判定
    video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// Track Alias から track 種別を引く表
    track_map: std::sync::Arc<std::sync::RwLock<HashMap<u64, TrackKind>>>,
    /// パイプライン開始時刻
    start: Instant,
    /// 100 ms 周期の tick
    tick_interval: tokio::time::Interval,
    /// 受信した data stream の通し番号
    total_streams: u64,
    /// stream task の join 集合
    join_set: tokio::task::JoinSet<()>,
    /// data stream の同時処理枠
    stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Track Alias 未確立の Subgroup の保留バッファ
    pending_subgroups: SharedPendingSubgroupBuffer,
    /// 処理枠が空くのを待つ data stream
    pending_streams: std::collections::VecDeque<transport::RecvStream>,
    /// 書式違反によるセッション終了の依頼
    termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 書式違反によるセッション終了の依頼の受信
    termination_rx: tokio::sync::mpsc::Receiver<SessionError>,
    /// catalog Object を main ループへ渡すチャネル
    catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog Object の受信
    catalog_rx: tokio::sync::mpsc::Receiver<MsfCatalogObject>,
    /// track ごとに最後に受信した Object の位置
    last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// datagram 受信タスクへ session を差し替える通知
    datagram_session_tx: tokio::sync::watch::Sender<DatagramSession>,
    /// datagram 受信タスク
    datagram_task: tokio::task::JoinHandle<()>,
    /// peer が購読 / session を終了させたか
    peer_ended: bool,
    /// GOAWAY を受信したか
    goaway_received: bool,
    /// 自側でセッションを閉じたか
    session_terminated: bool,
    /// パイプラインを異常終了させるエラー
    fatal_error: Option<Error>,
    /// 前回ログを出した音声配送の累計
    logged_audio_delivery_counters: AudioDeliveryCounters,
    /// 前回ログを出した映像境界の累計
    logged_video_boundary_objects: u64,
    /// session 移行の結果の受信器
    migration_rx: Option<tokio::sync::oneshot::Receiver<MigrationResult>>,
    /// session 移行が進行中か
    migration_in_progress: bool,
    /// session 移行タスク
    migration_task: Option<tokio::task::JoinHandle<()>>,
    /// 移行開始時点の受信位置
    migration_boundary_snapshot: Option<LastReceivedLocations>,
    /// 移行の回数を抑える limiter
    migration_limiter: MigrationLimiter,
    /// 旧 session を閉じるタスク
    old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク
    request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// side session からの移行結果の送信
    request_migration_tx: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// side session からの移行結果の受信
    request_migration_rx: tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    /// WebTransport の drain 状態の受信器
    wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>>,
    /// 購読で共有する音声デコーダ
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画先の録画器 (`--mp4` 指定時のみ)
    recorder: Option<Recorder>,
    /// 録画器への送り口 (`--mp4` 指定時のみ)
    recorder_sender: Option<RecorderSender>,
    /// 音声のサンプルレートとチャンネル数
    audio_params: Option<(u32, u8)>,
    /// 音声の codec
    audio_codec: Option<String>,
    /// LOCMAF の映像 track の再構成情報
    locmaf_video: Option<Arc<LocmafTrack>>,
    /// LOCMAF の音声 track の再構成情報
    locmaf_audio: Option<Arc<LocmafTrack>>,
    /// LOCMAF の映像 track が対応外になったことを共有する状態
    locmaf_video_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_audio_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
}

/// 受信ループの実行状態とチャネル
struct StreamLoopState {
    /// session の世代
    session_generation: u64,
    /// Audio Config の処理を試みた session の世代
    audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Track Alias から track 種別を引く表
    track_map: std::sync::Arc<std::sync::RwLock<HashMap<u64, TrackKind>>>,
    /// パイプライン開始時刻
    start: Instant,
    /// 100 ms 周期の tick
    tick_interval: tokio::time::Interval,
    /// 受信した data stream の通し番号
    total_streams: u64,
    /// stream task の join 集合
    join_set: tokio::task::JoinSet<()>,
    /// data stream の同時処理枠
    stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Track Alias 未確立の Subgroup の保留バッファ
    pending_subgroups: SharedPendingSubgroupBuffer,
    /// 処理枠が空くのを待つ data stream
    pending_streams: std::collections::VecDeque<transport::RecvStream>,
    /// 書式違反によるセッション終了の依頼
    termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 書式違反によるセッション終了の依頼の受信
    termination_rx: tokio::sync::mpsc::Receiver<SessionError>,
    /// catalog Object を main ループへ渡すチャネル
    catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog Object の受信
    catalog_rx: tokio::sync::mpsc::Receiver<MsfCatalogObject>,
    /// peer が購読 / session を終了させたか
    peer_ended: bool,
    /// GOAWAY を受信したか
    goaway_received: bool,
    /// 自側でセッションを閉じたか
    session_terminated: bool,
    /// パイプラインを異常終了させるエラー
    fatal_error: Option<Error>,
    /// 前回ログを出した音声配送の累計
    logged_audio_delivery_counters: AudioDeliveryCounters,
    /// 前回ログを出した映像境界の累計
    logged_video_boundary_objects: u64,
}

/// 音声と映像の購読境界・追いつきの状態
struct StreamDeliveryState {
    /// 受信側の音声の追いつき
    audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定
    audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// 映像の購読境界と送出順の判定
    video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// track ごとに最後に受信した Object の位置
    last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// LOCMAF の映像 track が対応外になったことを共有する状態
    locmaf_video_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_audio_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
}

/// バックグラウンド移行の実行状態
struct StreamMigrationState {
    /// session 移行の結果の受信器
    migration_rx: Option<tokio::sync::oneshot::Receiver<MigrationResult>>,
    /// session 移行が進行中か
    migration_in_progress: bool,
    /// session 移行タスク
    migration_task: Option<tokio::task::JoinHandle<()>>,
    /// 移行開始時点の受信位置
    migration_boundary_snapshot: Option<LastReceivedLocations>,
    /// 移行の回数を抑える limiter
    migration_limiter: MigrationLimiter,
    /// 旧 session を閉じるタスク
    old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク
    request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// side session からの移行結果の送信
    request_migration_tx: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// side session からの移行結果の受信
    request_migration_rx: tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    /// WebTransport の drain 状態の受信器
    wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>>,
}

/// 受信ループと stream task のチャネル、共有状態、datagram 受信タスクを用意する
///
/// `run` の終了時に datagram 受信タスクを止められるよう、タスクのハンドルも返す。
fn prepare_stream_channels(inputs: ChannelSetupInputs<'_>) -> StreamChannels {
    let delivery = prepare_delivery_state(&inputs);
    let loop_state = prepare_loop_state(&inputs.track_map);
    let (datagram_session_tx, datagram_task) =
        spawn_datagram_receiver(&inputs, &delivery, &loop_state);
    let migration = prepare_migration_state(inputs.client);
    let ChannelSetupInputs {
        audio_decoder,
        recorder,
        recorder_sender,
        audio_params,
        audio_codec,
        locmaf_video,
        locmaf_audio,
        ..
    } = inputs;
    StreamChannels {
        session_generation: loop_state.session_generation,
        audio_config_validated_generation: loop_state.audio_config_validated_generation,
        audio_catch_up: delivery.audio_catch_up,
        audio_delivery_order: delivery.audio_delivery_order,
        video_delivery_order: delivery.video_delivery_order,
        track_map: loop_state.track_map,
        start: loop_state.start,
        tick_interval: loop_state.tick_interval,
        total_streams: loop_state.total_streams,
        join_set: loop_state.join_set,
        stream_slots: loop_state.stream_slots,
        pending_subgroups: loop_state.pending_subgroups,
        pending_streams: loop_state.pending_streams,
        termination_tx: loop_state.termination_tx,
        termination_rx: loop_state.termination_rx,
        catalog_tx: loop_state.catalog_tx,
        catalog_rx: loop_state.catalog_rx,
        last_received_locations: delivery.last_received_locations,
        datagram_session_tx,
        datagram_task,
        peer_ended: loop_state.peer_ended,
        goaway_received: loop_state.goaway_received,
        session_terminated: loop_state.session_terminated,
        fatal_error: loop_state.fatal_error,
        logged_audio_delivery_counters: loop_state.logged_audio_delivery_counters,
        logged_video_boundary_objects: loop_state.logged_video_boundary_objects,
        migration_rx: migration.migration_rx,
        migration_in_progress: migration.migration_in_progress,
        migration_task: migration.migration_task,
        migration_boundary_snapshot: migration.migration_boundary_snapshot,
        migration_limiter: migration.migration_limiter,
        old_session_closers: migration.old_session_closers,
        request_migration_sessions: migration.request_migration_sessions,
        request_migration_tasks: migration.request_migration_tasks,
        request_migration_tx: migration.request_migration_tx,
        request_migration_rx: migration.request_migration_rx,
        wt_session_state_rx: migration.wt_session_state_rx,
        audio_decoder,
        recorder,
        recorder_sender,
        audio_params,
        audio_codec,
        locmaf_video,
        locmaf_audio,
        locmaf_video_unsupported: delivery.locmaf_video_unsupported,
        locmaf_audio_unsupported: delivery.locmaf_audio_unsupported,
    }
}

/// 音声と映像の購読境界・追いつきの状態を用意する
fn prepare_delivery_state(inputs: &ChannelSetupInputs<'_>) -> StreamDeliveryState {
    // 受信側の追いつきの状態。ストリーム経路と datagram 経路で共有する
    let audio_catch_up = Arc::new(std::sync::Mutex::new(AudioReceiveCatchUp::new()));
    // 音声の購読境界と送出順の状態。datagram 経路と subgroup stream 経路で共有する
    let audio_delivery_order = Arc::new(std::sync::Mutex::new(AudioDeliveryOrder::new(
        inputs.audio_largest_object,
    )));
    // 映像の購読境界の状態。live の Subgroup stream と FETCH 応答経路で共有する
    let video_delivery_order = Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(
        inputs.video_largest_object,
    )));
    // track ごとに最後に受信した Object の位置。移行後の再購読の Location Filter に使う。
    // stream task と datagram task、main ループ (catalog) が共有する
    let last_received_locations: Arc<std::sync::Mutex<LastReceivedLocations>> =
        Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
    // LOCMAF の track が対応外になったことを track ごとに 1 つだけ共有する。同じ
    // インスタンスを stream task と FETCH 応答の経路へ配る
    let locmaf_video_unsupported = inputs.locmaf_video_unsupported.clone();
    let locmaf_audio_unsupported = inputs.locmaf_audio_unsupported.clone();
    StreamDeliveryState {
        audio_catch_up,
        audio_delivery_order,
        video_delivery_order,
        last_received_locations,
        locmaf_video_unsupported,
        locmaf_audio_unsupported,
    }
}

/// データストリーム受信ループの実行状態とチャネルを用意する
fn prepare_loop_state(track_map: &HashMap<u64, TrackKind>) -> StreamLoopState {
    let session_generation: u64 = 1;
    let audio_config_validated_generation =
        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    // 移行 (GOAWAY) では peer が決める track alias が変わりうるため、書き換え可能にする。
    // 読み出しは短い区間に限り、await をまたいでロックを保持しない
    let track_map: Arc<std::sync::RwLock<HashMap<u64, TrackKind>>> =
        Arc::new(std::sync::RwLock::new(track_map.clone()));

    // 7. データストリーム受信ループ
    let start = Instant::now();
    let mut tick_interval = tokio::time::interval(std::time::Duration::from_millis(100));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let total_streams: u64 = 0;
    let join_set = tokio::task::JoinSet::new();
    // 同時に処理する data stream 数を制限する。
    //
    // 制限しないと AV1 / Opus のデコードが CPU を使い切り、同じ runtime で動く
    // QUIC エンドポイントの I/O が飢えて受信パケットが落ちる。落ちたパケットで
    // relay 側の輻輳ウィンドウが最小値まで崩壊し、配送が止まる。
    //
    // 枠が埋まっている間は新しく accept した stream を `pending_streams` に積み、
    // ループの先頭で枠が空いた分だけ流し込む。`select!` の分岐の中で permit を
    // 待ってはならない。分岐の中で待つと、permit が返るまで `client.next_event()`
    // が poll されず、session の ACK 送信とタイマー処理が止まる。QUIC の endpoint は
    // バックグラウンドで駆動しているが、MOQT session の進行は `next_event()` の poll に
    // 依存するため、ここが止まると受信も送信も完全に停止し、relay 側の輻輳ウィンドウが
    // 最小値へ落ちて復帰しない。
    let stream_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_STREAMS));
    // Track Alias 未確立の Subgroup ストリームの保留バッファ。stream task ごとに持つと
    // per-session の上限が per-stream の上限としてしか働かず、未知 alias のストリームが
    // 枠の数だけ同時に届いたときに合計を抑えられないため、session で 1 つ共有する。
    // 各 task は自分の entry の識別子を保持して `take_ready_for` を呼ぶため、他の task の
    // entry を引き取ることはない。
    //
    // `Mutex` を使うのは、バッファが複数の stream task から共有され、どの操作も await を
    // またがない短い同期処理で完結するためである。状態を 1 つのタスクへ所有させてチャネルで
    // 操作を依頼する構成は、チャンク 1 つごとに往復が増えて受信経路が応答待ちになるため採らない。
    let pending_subgroups: SharedPendingSubgroupBuffer =
        std::sync::Arc::new(tokio::sync::Mutex::new(PendingSubgroupBuffer::new(
            DEFAULT_PENDING_SUBGROUP_BUFFER_OPTIONS,
        )));
    // 枠待ちの stream。accept 済みだがまだ処理を開始していない
    let pending_streams: std::collections::VecDeque<transport::RecvStream> =
        std::collections::VecDeque::new();
    // stream task からのセッション終了依頼。close は I/O 層である main ループが行う。
    // 送信側の原本を main ループが保持するため、受信ループが動いている間このチャネルは
    // 閉じない (`select!` の受信分岐は `Some` のみを受ける)。
    let (termination_tx, termination_rx) = tokio::sync::mpsc::channel::<SessionError>(1);
    // catalog の更新は状態を所有する main ループが適用する。stream task は読み出した
    // Object をこのチャネルへ渡す
    let (catalog_tx, catalog_rx) =
        tokio::sync::mpsc::channel::<MsfCatalogObject>(CATALOG_CHANNEL_SIZE);

    // peer が subscription / session を終了させて受信ループを抜けたか。
    // この場合の subscription は Terminated であり、STOP_SENDING は不要である
    let peer_ended = false;
    // GOAWAY を受信したか。GOAWAY は subscription state に影響しないため、peer_ended とは
    // 分けて扱う (購読は Established のままなので cleanup で STOP_SENDING を送れる)
    let goaway_received = false;
    // 自側の判断 (LOC の書式違反など) でセッションを閉じて受信ループを抜けたか。
    // 閉じた session への GOAWAY / 正常 close は状態機械に拒否され、誤解を招く
    // 警告ログになるため送らない
    let session_terminated = false;
    // transport 自体のエラーで受信ループを抜けたか。後始末 (stream task の join と録画の
    // finalize) を終えてから `run` の戻り値として返す
    let fatal_error: Option<Error> = None;
    // 音声配送の累計を最後にログへ出した時点の値。100 ms の tick で増えたときだけ出す
    let logged_audio_delivery_counters = AudioDeliveryCounters::default();
    // 映像の購読境界以下として落とした Object の累計を最後にログへ出した値。同じく tick で
    // 増えたときだけ出す
    let logged_video_boundary_objects: u64 = 0;

    StreamLoopState {
        session_generation,
        audio_config_validated_generation,
        track_map,
        start,
        tick_interval,
        total_streams,
        join_set,
        stream_slots,
        pending_subgroups,
        pending_streams,
        termination_tx,
        termination_rx,
        catalog_tx,
        catalog_rx,
        peer_ended,
        goaway_received,
        session_terminated,
        fatal_error,
        logged_audio_delivery_counters,
        logged_video_boundary_objects,
    }
}

/// datagram 受信タスクを起動し、session を差し替える watch チャネルを返す
///
/// OBJECT_DATAGRAM の type 分岐と wire の書式検証は Session が行う (`recv_datagram`)。
/// Session は payload をアプリへ返さないため、メディアとして使う Object はこのタスクで
/// decode し、subgroup stream と同じ配送経路へ流す。終了依頼のチャネルを必要とするため、
/// チャネルを用意した後で起動する。
fn spawn_datagram_receiver(
    inputs: &ChannelSetupInputs<'_>,
    delivery: &StreamDeliveryState,
    loop_state: &StreamLoopState,
) -> (
    tokio::sync::watch::Sender<DatagramSession>,
    tokio::task::JoinHandle<()>,
) {
    // 移行 (GOAWAY) で session を差し替えたら、新しい handle / data_plane と alias 表を
    // このチャネルでまとめて渡す。alias は peer が SUBSCRIBE_OK で決めるため session ごとに
    // 変わりうる。handle と表を別々に更新すると、旧 session の datagram を新しい表で解釈する
    // 窓ができるため、1 つの値にして同時に切り替える。
    // タスクを起動し直さないのは、デコーダと配送経路の状態をそのまま引き継ぐためである
    let datagram_track_map = Arc::new(
        loop_state
            .track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone(),
    );
    // 最後の値は session 移行のたびに進む epoch である。datagram 受信タスクは、届いた
    // Object をどの session のものとして Audio Config の検証状態に反映するかをこの値で決める。
    let (datagram_session_tx, datagram_session_rx) = tokio::sync::watch::channel(DatagramSession {
        handle: inputs.client.handle(),
        data_plane: inputs.data_plane.clone(),
        track_map: Arc::clone(&datagram_track_map),
        generation: loop_state.session_generation,
    });
    // datagram の受信は専用タスクへ分け、音声 Object の配送状態は stream task と同じものを
    // 共有する。session 移行のたびに handle / data_plane / alias 表と世代を watch チャネルで
    // まとめて渡し、タスクは起動し直さない (デコーダと配送経路の状態を引き継ぐため)。
    let datagram_task = tokio::spawn(inputs.task_monitor.clone().instrument(run_datagram_task(
        DatagramTaskContext {
            audio_decoder: inputs.audio_decoder.clone(),
            audio_config_validated_generation: Arc::clone(
                &loop_state.audio_config_validated_generation,
            ),
            audio_codec: inputs.audio_codec.clone(),
            recorder: inputs.recorder_sender.clone(),
            termination_tx: loop_state.termination_tx.clone(),
            audio_tx: inputs.audio_tx.clone(),
            audio_catch_up: Arc::clone(&delivery.audio_catch_up),
            audio_delivery_order: Arc::clone(&delivery.audio_delivery_order),
            last_received_locations: Arc::clone(&delivery.last_received_locations),
            audio_params: inputs.audio_params,
            locmaf_video: inputs.locmaf_video.is_some(),
            locmaf_audio: inputs.locmaf_audio.is_some(),
        },
        datagram_session_rx,
    )));
    (datagram_session_tx, datagram_task)
}

/// バックグラウンド移行の状態を用意する
///
/// 移行の結果は oneshot で main ループへ返す。移行のたびに作るため、受信器は `Option` で
/// 保持し、`migration_in_progress` が真の間だけ受信分岐を有効にする。
fn prepare_migration_state(client: &MoqtClient) -> StreamMigrationState {
    // 進行中の移行タスク。run の終了時に打ち切る
    let migration_task: Option<tokio::task::JoinHandle<()>> = None;
    // 進行中の移行で再購読の Location Filter に渡したスナップショット。
    // VideoBoundaryCandidates の snapshot として選択関数へ渡し、選ばれた候補と実効境界は
    // 切替時にログへ出す (session 移行では再読み値が選ばれるため境界の決定には影響しない。
    // select_video_subscription_boundary を参照)
    let migration_boundary_snapshot: Option<LastReceivedLocations> = None;
    // 短期間に連続する移行を制限する (移行先がまた GOAWAY を返す構成への防御)
    let migration_limiter = MigrationLimiter::new(MIGRATION_LIMIT_WINDOW, MIGRATION_LIMIT_MAX);
    // 移行後に旧 session を終了するタスク。run の終了時に打ち切る
    let old_session_closers: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // request 単位の移行 (別 URL の request stream GOAWAY) の状態
    //
    // 当該 request だけを専用タスクが確立した side session で受信し、移行の結果と side
    // session のイベントは共有の mpsc で main ループへ返す。side session は接続先 URL
    // ごとに 1 本であり、同じ URL を指す複数の request の移行を 1 本の session に
    // 相乗りさせる。別の URL の side session は同時に何本あってもよい。
    let request_migration_sessions: HashMap<String, SideSessionSlot> = HashMap::new();
    // 進行中の side session のタスク。run の終了時と、session 全体の移行に成功した
    // ときにすべて打ち切る
    let request_migration_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    // 全 side session のイベントを 1 本に集約する。受信器は main ループが 1 つだけ持つ。
    // session 全体の移行に成功したときは、abort 済みの side session が送信済みのイベントを
    // 捨てるため、チャネルを作り直す (sender は main ループだけが持つ)
    let (request_migration_tx, request_migration_rx) =
        tokio::sync::mpsc::channel::<RequestMigrationEvent>(REQUEST_MIGRATION_EVENT_CHANNEL_SIZE);
    // WebTransport の drain (WT_DRAIN_SESSION / HTTP/3 GOAWAY) を観測する。
    // QUIC 直接接続と QMux では drain の通知が無いため `None` になる
    let wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>> =
        client.wt_session_state();
    StreamMigrationState {
        migration_rx: None,
        migration_in_progress: false,
        migration_task,
        migration_boundary_snapshot,
        migration_limiter,
        old_session_closers,
        request_migration_sessions,
        request_migration_tasks,
        request_migration_tx,
        request_migration_rx,
        wt_session_state_rx,
    }
}
/// 映像・音声の購読で更新する状態
struct MediaSubscriptionState {
    /// Track Alias から track 種別を引く表
    track_map: HashMap<u64, TrackKind>,
    /// 自側が発行した FETCH の配送先
    fetch_targets: SharedFetchTargets,
    /// 再発行に使うメディア FETCH の要求内容
    fetch_requests: HashMap<u64, FetchRequestTarget>,
    /// 映像の codec (catalog の値)
    video_codec: Option<String>,
    /// 映像購読の request id
    video_request_id: Option<u64>,
    /// 音声購読の request id
    audio_request_id: Option<u64>,
    /// 映像購読の track alias
    video_alias: Option<u64>,
    /// 音声購読の track alias
    audio_alias: Option<u64>,
    /// 音声の購読境界 (SUBSCRIBE_OK の Largest Object)
    audio_largest_object: Option<Location>,
    /// 映像の購読境界 (SUBSCRIBE_OK の Largest Object)
    video_largest_object: Option<Location>,
    /// 映像の復号順の判定 (購読で 1 つ共有する)
    video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    group_switch: std::sync::Arc<SharedGroupSwitchGate>,
    /// object モードの並べ替えと復号器の共有状態 (購読で 1 つ共有する)
    object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    audio_params: Option<(u32, u8)>,
    /// 音声の codec (catalog の値)
    audio_codec: Option<String>,
    /// LOCMAF の映像 track の再構成情報
    locmaf_video: Option<Arc<LocmafTrack>>,
    /// LOCMAF の音声 track の再構成情報
    locmaf_audio: Option<Arc<LocmafTrack>>,
    /// LOCMAF の映像 track が対応外になったことを共有する状態
    locmaf_video_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_audio_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
}

/// SUBSCRIBE_TRACKS の結果を管理する状態
struct TrackSubscriptionState {
    /// SUBSCRIBE_TRACKS で購読する track の一覧
    subscribed_tracks: Vec<(TrackNamespace, Vec<u8>)>,
    /// SUBSCRIBE_TRACKS の request id
    tracks_request_id: Option<u64>,
    /// PUBLISH 起点の購読の request id と alias
    ignored_publish_requests: HashMap<u64, u64>,
}

/// 移行と再発行に使う catalog 購読の状態
struct CatalogSubscriptionState {
    /// 再購読 / 再発行の計画
    resubscribe_plan: ResubscribePlan,
    /// catalog 購読の request id
    catalog_request_id: Option<u64>,
    /// catalog 購読の track alias
    catalog_alias: Option<u64>,
    /// catalog の圧縮方式
    catalog_compression: Option<MsfCompression>,
}

/// トラックを購読し、録画器・デコーダ・チャネルを用意して受信ループの状態を組み立てる
///
/// カタログが示す映像 / 音声トラックを購読し、MP4 録画とデコーダを準備する。その後、
/// stream task と datagram 受信タスクが使うチャネルと共有状態を作り、[`PipelineState`] を返す。
async fn prepare_runtime(
    mut session: CatalogSession,
    inputs: RuntimeSetup<'_>,
) -> Result<PipelineState> {
    let recording_requested = inputs.config.mp4.is_some();
    let mut media = prepare_media_state(&session, inputs.playback);
    subscribe_media_tracks(
        &mut session,
        inputs.config,
        inputs.playback,
        recording_requested,
        &mut media,
    )
    .await?;
    let subscriptions = prepare_track_subscriptions(&mut session, inputs.config).await;
    let catalog = prepare_catalog_subscription(&session, inputs.config);
    let resources = prepare_recorders_and_decoders(RecorderSetup {
        config: inputs.config,
        playback: inputs.playback,
        recording_requested,
        subscribe_video: session.subscribe_video,
        video_info: &session.video_info,
        audio_info: &session.audio_info,
        audio_params: media.audio_params,
        audio_codec: media.audio_codec.as_deref(),
    })?;
    let channels = prepare_stream_channels(ChannelSetupInputs {
        client: &session.client,
        data_plane: &session.data_plane,
        task_monitor: inputs.task_monitor,
        // `track_map` と `audio_codec` は stream へ渡した後も `PipelineState` の組み立てで
        // 使うため、ここでは複製を渡す (どちらも起動時に 1 回だけの複製である)
        track_map: media.track_map.clone(),
        audio_tx: &inputs.audio_tx,
        audio_decoder: resources.audio_decoder,
        audio_params: media.audio_params,
        audio_codec: media.audio_codec.clone(),
        recorder: resources.recorder,
        recorder_sender: resources.recorder_sender,
        audio_largest_object: media.audio_largest_object,
        video_largest_object: media.video_largest_object,
        locmaf_video: media.locmaf_video.clone(),
        locmaf_audio: media.locmaf_audio.clone(),
        locmaf_video_unsupported: media.locmaf_video_unsupported.clone(),
        locmaf_audio_unsupported: media.locmaf_audio_unsupported.clone(),
    });
    Ok(build_pipeline_state(
        session,
        inputs,
        media,
        subscriptions,
        catalog,
        channels,
    ))
}

/// 映像・音声の購読で更新する状態を初期化する
fn prepare_media_state(session: &CatalogSession, playback: bool) -> MediaSubscriptionState {
    let mut track_map: HashMap<u64, TrackKind> = HashMap::new();
    // カタログの購読は TrackKind::Catalog として登録し、届いた Object は main ループが適用する
    track_map.insert(session.catalog_sub.track_alias, TrackKind::Catalog);
    // 自側が発行した FETCH (映像と catalog の fill) の対応表 (Request ID → 配送先)。
    // 応答 Object は通常の再生経路へ流すが、どの track の応答かは FETCH 応答 stream の
    // FETCH_HEADER が運ぶ Request ID でしか分からないため、ここで記録する。
    // catalog 購読の Request ID も登録する。FILL_PARAMETERS 付き SUBSCRIBE には publisher が
    // fill fetch stream を返し (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))、その
    // FETCH_HEADER は起因 SUBSCRIBE の Request ID を運ぶ。移行後に catalog を張り直したとき
    // の fill をカタログとして適用するため、種別をここで対応づける。
    // 移行 (GOAWAY) では、張り直した購読に対して発行した FETCH の対応表へ差し替える
    // (Request ID は session ごとに払い出される)
    //
    // request 単位移行の side session は、再発行のたびに新しい Request ID をこの表へ足す。
    // stream task がヘッダを読んだ時点の内容で配送先を決められるよう、`Arc<Mutex<...>>`
    // で共有する (ロックは await をまたがない)。
    let fetch_targets: SharedFetchTargets =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    lock_fetch_targets(&fetch_targets).insert(session.catalog_sub.request_id, FetchTarget::Catalog);
    // 自側が発行したメディア FETCH の再発行に必要な指定 (Request ID → 要求内容)。
    // request stream の GOAWAY で同じ namespace / track name / range の FETCH を
    // 発行し直せるようにする
    let fetch_requests: HashMap<u64, FetchRequestTarget> = HashMap::new();
    let video_codec: Option<String> = None;
    let video_request_id: Option<u64> = None;
    let audio_request_id: Option<u64> = None;
    // peer が SUBSCRIBE_OK で決める track alias は移行で変わりうるため、現在の値を保持する
    let video_alias: Option<u64> = None;
    let audio_alias: Option<u64> = None;
    // 音声の購読境界 (SUBSCRIBE_OK の Largest Object)。境界以下は購読より前に publish された
    // 音声であり、Audio Config の検証だけを行い、送出も録画も復号もしない
    let audio_largest_object: Option<Location> = None;
    // 映像の購読境界 (SUBSCRIBE_OK の Largest Object)。境界以下は購読より前に publish された
    // 映像であり、復号はするが表示しない
    let video_largest_object: Option<Location> = None;
    // 映像 Object を復号してよいかの判定状態は購読で 1 つ持つ。Group ごとに別の Subgroup
    // ストリームで届くため (draft-ietf-moq-transport-23 §2.2 (Subgroups))、stream ごとに
    // 判定を持つと「前の Group の Object が次の Group のキーフレームより後に届く」場合を
    // 判定できない。映像のトラックを切り替えて decoder を作り直す経路を足すときは、
    // この状態を reset してから次のキーフレームで復号を始め直すこと。
    let video_decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
    // Group の切り替えで次の Group の映像 Object を保留する gate は購読で 1 つ持つ。
    // stream task 間で共有し、session 移行の直前に世代を進めて状態を捨てる
    let group_switch = std::sync::Arc::new(SharedGroupSwitchGate::new());
    // object モードの並べ替えと復号器の共有状態は購読で 1 つ持つ。Group モードでは
    // 並べ替えも復号器の共有もしない (既存の stream ごとの復号を変えない)
    let object_mode_video = std::sync::Arc::new(ObjectModeVideo::new(
        session
            .video_info
            .as_ref()
            .filter(|_| session.subscribe_video)
            .map(|video| video.stream_mapping)
            .unwrap_or(StreamMapping::Group),
        playback,
        session
            .video_info
            .as_ref()
            .filter(|_| session.subscribe_video)
            .map(|video| video.codec.as_str()),
    ));
    // Audio Config の解釈 (codec 判定) と音声デコーダの生成に使う catalog の audio codec
    let audio_codec = session.audio_info.as_ref().map(|a| a.codec.clone());
    // LOCMAF の再構成情報は、購読する track に限って stream task へ配る
    let locmaf_video = session
        .video_info
        .as_ref()
        .filter(|_| session.subscribe_video)
        .and_then(|video| video.locmaf.clone());
    let locmaf_audio = session
        .audio_info
        .as_ref()
        .filter(|_| session.subscribe_audio)
        .and_then(|audio| audio.locmaf.clone());
    // 対応外 (0 でない composition time offset など) になったことを track ごとに 1 つだけ
    // 共有する。同じインスタンスを stream task と FETCH 応答の経路へ配る
    let locmaf_video_unsupported = locmaf_video
        .as_ref()
        .map(|_| std::sync::Arc::new(crate::locmaf::LocmafUnsupportedTrack::new()));
    let locmaf_audio_unsupported = locmaf_audio
        .as_ref()
        .map(|_| std::sync::Arc::new(crate::locmaf::LocmafUnsupportedTrack::new()));
    MediaSubscriptionState {
        track_map,
        fetch_targets,
        fetch_requests,
        video_codec,
        video_request_id,
        audio_request_id,
        video_alias,
        audio_alias,
        audio_largest_object,
        video_largest_object,
        video_decode_order,
        group_switch,
        object_mode_video,
        audio_params: None,
        audio_codec,
        locmaf_video,
        locmaf_audio,
        locmaf_video_unsupported,
        locmaf_audio_unsupported,
    }
}

/// 映像と音声のトラックを購読する
async fn subscribe_media_tracks(
    session: &mut CatalogSession,
    config: &Config,
    playback: bool,
    recording_requested: bool,
    media: &mut MediaSubscriptionState,
) -> Result<()> {
    if session.subscribe_video {
        subscribe_video_track(SubscribeVideoContext {
            client: &mut session.client,
            video_info: &session.video_info,
            config,
            track_map: &mut media.track_map,
            active_requests: &mut session.active_requests,
            fetch_targets: &media.fetch_targets,
            fetch_requests: &mut media.fetch_requests,
            video_request_id: &mut media.video_request_id,
            video_alias: &mut media.video_alias,
            video_largest_object: &mut media.video_largest_object,
            video_codec: &mut media.video_codec,
            playback,
            recording_requested,
        })
        .await?;
    }
    if session.subscribe_audio {
        media.audio_params = subscribe_audio_track(SubscribeAudioContext {
            client: &mut session.client,
            audio_info: &session.audio_info,
            config,
            track_map: &mut media.track_map,
            active_requests: &mut session.active_requests,
            audio_request_id: &mut media.audio_request_id,
            audio_alias: &mut media.audio_alias,
            audio_largest_object: &mut media.audio_largest_object,
        })
        .await?;
    }
    Ok(())
}

/// SUBSCRIBE_TRACKS を送り、重複判定に使う一覧と request id を返す
///
/// SUBSCRIBE_TRACKS は catalog / 映像 / 音声の購読を確立したあとに送る。この example は
/// catalog が示す track だけを再生するため、受理する PUBLISH は既存の購読と重複する
/// track が中心になるが、catalog に載らない track も受理して観測できる。
/// 付加的な購読であり、失敗しても既存の再生は止めない。
///
/// 既に SUBSCRIBE している Full Track Name を PUBLISH でも購読すると同じ Object を
/// 2 系統で受け取るため、重複判定に使う一覧をここで作る。
async fn prepare_track_subscriptions(
    session: &mut CatalogSession,
    config: &Config,
) -> TrackSubscriptionState {
    let mut subscribed_tracks: Vec<(TrackNamespace, Vec<u8>)> = vec![(
        session.subscribe_tracks_namespace.clone(),
        MSF_CATALOG_TRACK_NAME.to_vec(),
    )];
    if session.subscribe_video
        && let Some(info) = &session.video_info
    {
        subscribed_tracks.push((info.namespace.clone(), info.track_name.as_bytes().to_vec()));
    }
    if session.subscribe_audio
        && let Some(info) = &session.audio_info
    {
        subscribed_tracks.push((info.namespace.clone(), info.track_name.as_bytes().to_vec()));
    }
    let mut tracks_request_id: Option<u64> = None;
    if config.subscribe_tracks {
        match session
            .client
            .subscribe_tracks(
                session.subscribe_tracks_namespace.clone(),
                MessageParameters::new(),
            )
            .await
        {
            Ok(request_id) => {
                tracks_request_id = Some(request_id);
                tracing::info!(
                    "Sent SUBSCRIBE_TRACKS: request_id={request_id}, namespace={}",
                    serialize_namespace(&session.subscribe_tracks_namespace),
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to send SUBSCRIBE_TRACKS; continuing without the namespace subscription: {e}"
                );
            }
        }
    }
    // SUBSCRIBE_TRACKS の結果として受理した PUBLISH の Request ID → Track Alias。
    // PUBLISH_DONE の drain 完了後に alias を track_map から外すために保持する
    let ignored_publish_requests: HashMap<u64, u64> = HashMap::new();
    TrackSubscriptionState {
        subscribed_tracks,
        tracks_request_id,
        ignored_publish_requests,
    }
}

/// 移行と再発行に使う catalog 購読の状態を組み立てる
///
/// 移行 (GOAWAY) で購読を張り直すための指定と、現在の session の Request ID / alias を
/// まとめる。
fn prepare_catalog_subscription(
    session: &CatalogSession,
    config: &Config,
) -> CatalogSubscriptionState {
    // catalog は移行時に読み直さない。購読済みの指定をそのまま使えば、移行先の session で
    // 届く Object から同じ `MsfCatalogReceiver` が再び更新される。catalog が PUBLISH_DONE で
    // 恒久終了した場合は catalog_namespace を `None` にして張り直さない
    // (`permanently_ended_tracks` は本時点では空のため初期は購読を継続する)
    let resubscribe_plan = ResubscribePlan {
        catalog_namespace: Some(session.catalog_namespace_for_migration.clone()),
        // `subscribe_video` / `subscribe_audio` は catalog から得た track がある場合だけ真に
        // なるため、ここで `Option` の条件と購読の有無が一致する
        video: session
            .video_info
            .as_ref()
            .filter(|_| session.subscribe_video)
            .map(|info| SubscribeTarget {
                namespace: info.namespace.clone(),
                track_name: info.track_name.as_bytes().to_vec(),
            }),
        audio: session
            .audio_info
            .as_ref()
            .filter(|_| session.subscribe_audio)
            .map(|info| SubscribeTarget {
                namespace: info.namespace.clone(),
                track_name: info.track_name.as_bytes().to_vec(),
            }),
        rendezvous_timeout_ms: config.rendezvous_timeout_ms,
    };
    // 現在の catalog 購読の request id と alias。恒久終了後に session 移行で張り直さない
    // 場合は旧 session の値が新 session の request id (0 から採番) と衝突するため、
    // `None` にして照合対象から外す (media の `video_request_id` / `audio_request_id` と
    // 同じ `Option` の契約にする)
    let catalog_request_id: Option<u64> = Some(session.catalog_sub.request_id);
    let catalog_alias: Option<u64> = Some(session.catalog_sub.track_alias);
    // catalog track の MSF_COMPRESSION。SUBSCRIBE_OK の Track Property から解決する。
    // catalog の data stream はこの値で gzip かどうかを決める。
    let catalog_compression = session.initial_catalog_compression;
    CatalogSubscriptionState {
        resubscribe_plan,
        catalog_request_id,
        catalog_alias,
        catalog_compression,
    }
}

/// セットアップで集めた値を 1 つの [`PipelineState`] にまとめる
fn build_pipeline_state(
    session: CatalogSession,
    inputs: RuntimeSetup<'_>,
    media: MediaSubscriptionState,
    subscriptions: TrackSubscriptionState,
    catalog: CatalogSubscriptionState,
    channels: StreamChannels,
) -> PipelineState {
    PipelineState {
        url: inputs.config.url.clone(),
        transport: inputs.config.transport,
        cert: inputs.config.cert.clone(),
        insecure: inputs.config.insecure,
        multipath: inputs.config.multipath.clone(),
        subscribe_tracks: inputs.config.subscribe_tracks,
        task_monitor: inputs.task_monitor.clone(),
        shutdown_monitor: inputs.shutdown_monitor,
        player_stop: inputs.player_stop,
        frame_tx: inputs.frame_tx,
        audio_tx: inputs.audio_tx,
        display_backlog: inputs.display_backlog,
        playback: inputs.playback,
        client: session.client,
        recv_acceptor: session.recv_acceptor,
        subscribe_tracks_namespace: session.subscribe_tracks_namespace,
        catalog_state: session.catalog_state,
        data_plane: session.data_plane,
        active_requests: session.active_requests,
        publish_done_pending: session.publish_done_pending,
        permanently_ended_tracks: session.permanently_ended_tracks,
        migration_pending_tracks: session.migration_pending_tracks,
        subscribe_video: session.subscribe_video,
        subscribe_audio: session.subscribe_audio,
        track_map: channels.track_map,
        fetch_targets: media.fetch_targets,
        fetch_requests: media.fetch_requests,
        video_codec: media.video_codec,
        video_request_id: media.video_request_id,
        audio_request_id: media.audio_request_id,
        video_alias: media.video_alias,
        audio_alias: media.audio_alias,
        video_decode_order: media.video_decode_order,
        group_switch: media.group_switch,
        object_mode_video: media.object_mode_video,
        audio_params: channels.audio_params,
        audio_codec: channels.audio_codec,
        locmaf_video: channels.locmaf_video,
        locmaf_audio: channels.locmaf_audio,
        locmaf_video_unsupported: channels.locmaf_video_unsupported,
        locmaf_audio_unsupported: channels.locmaf_audio_unsupported,
        subscribed_tracks: subscriptions.subscribed_tracks,
        tracks_request_id: subscriptions.tracks_request_id,
        ignored_publish_requests: subscriptions.ignored_publish_requests,
        resubscribe_plan: catalog.resubscribe_plan,
        catalog_request_id: catalog.catalog_request_id,
        catalog_alias: catalog.catalog_alias,
        catalog_compression: catalog.catalog_compression,
        audio_decoder: channels.audio_decoder,
        recorder_sender: channels.recorder_sender,
        session_generation: channels.session_generation,
        audio_config_validated_generation: channels.audio_config_validated_generation,
        audio_catch_up: channels.audio_catch_up,
        audio_delivery_order: channels.audio_delivery_order,
        video_delivery_order: channels.video_delivery_order,
        start: channels.start,
        tick_interval: channels.tick_interval,
        total_streams: channels.total_streams,
        join_set: channels.join_set,
        stream_slots: channels.stream_slots,
        pending_subgroups: channels.pending_subgroups,
        pending_streams: channels.pending_streams,
        termination_tx: channels.termination_tx,
        termination_rx: channels.termination_rx,
        catalog_tx: channels.catalog_tx,
        catalog_rx: channels.catalog_rx,
        last_received_locations: channels.last_received_locations,
        datagram_session_tx: channels.datagram_session_tx,
        datagram_task: channels.datagram_task,
        peer_ended: channels.peer_ended,
        goaway_received: channels.goaway_received,
        session_terminated: channels.session_terminated,
        fatal_error: channels.fatal_error,
        logged_audio_delivery_counters: channels.logged_audio_delivery_counters,
        logged_video_boundary_objects: channels.logged_video_boundary_objects,
        migration_rx: channels.migration_rx,
        migration_in_progress: channels.migration_in_progress,
        migration_task: channels.migration_task,
        migration_boundary_snapshot: channels.migration_boundary_snapshot,
        migration_limiter: channels.migration_limiter,
        old_session_closers: channels.old_session_closers,
        request_migration_sessions: channels.request_migration_sessions,
        request_migration_tasks: channels.request_migration_tasks,
        request_migration_tx: channels.request_migration_tx,
        request_migration_rx: channels.request_migration_rx,
        recorder: channels.recorder,
        wt_session_state_rx: channels.wt_session_state_rx,
    }
}

/// データストリーム受信ループに必要な main ループの状態
///
/// 接続の確立・カタログの取得・購読・録画器とチャネルの準備が済んだ後に作る。受信ループは
/// この状態をすべて受け取り、select! の各分岐で更新する。setup の各段階を関数へ分けるときも
/// この型を返す段階ごとの構造体の集まりとして扱えるよう、状態を 1 か所にまとめている。
struct PipelineState {
    /// 接続先 URL (session 移行で移行先に差し替わる)
    url: ServerUrl,
    /// 接続経路
    transport: Transport,
    /// TLS の CA 証明書パス
    cert: Option<String>,
    /// 証明書検証をスキップするか
    insecure: bool,
    /// Multipath QUIC の設定
    multipath: MultipathOptions,
    /// SUBSCRIBE_TRACKS を送るか
    subscribe_tracks: bool,
    /// 生成するタスクのメトリクスを収集する monitor
    task_monitor: tokio_metrics::TaskMonitor,
    /// graceful shutdown の契機を受信する monitor
    shutdown_monitor: tokio_utils::ShutdownMonitor,
    /// 再生側の終了を伝える受信器
    player_stop: tokio::sync::oneshot::Receiver<()>,
    /// デコード済み映像フレームの送り先
    frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    audio_tx: AudioFrameSender,
    /// 表示待ちの映像フレーム数
    display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// 再生するか
    playback: bool,
    /// 現在の session を駆動するクライアント
    client: MoqtClient,
    /// 現在の session の data stream の受信口
    recv_acceptor: transport::StreamAcceptor,
    /// SUBSCRIBE_TRACKS に使う namespace prefix
    subscribe_tracks_namespace: TrackNamespace,
    /// 受信 stream を Session へ登録するためのハンドル
    data_plane: DataPlaneHandle,
    /// 現在受信前提の購読の request id
    active_requests: HashSet<u64>,
    /// PUBLISH_DONE の終端待ち
    publish_done_pending: HashMap<u64, (TrackKind, PublishDoneKind)>,
    /// 恒久的に終了した track
    permanently_ended_tracks: HashSet<TrackKind>,
    /// 移行待ち (GOING_AWAY) の track
    migration_pending_tracks: HashSet<TrackKind>,
    /// 映像トラックを購読するか
    subscribe_video: bool,
    /// 音声トラックを購読するか
    subscribe_audio: bool,
    /// Track Alias から track 種別を引く表
    /// 適用済みのカタログ状態 (購読で届く更新の適用に引き継ぐ)
    catalog_state: MsfCatalogReceiver,
    track_map: std::sync::Arc<std::sync::RwLock<HashMap<u64, TrackKind>>>,
    /// 自側が発行した FETCH の配送先
    fetch_targets: SharedFetchTargets,
    /// 再発行に使うメディア FETCH の要求内容
    fetch_requests: HashMap<u64, FetchRequestTarget>,
    /// 映像の codec (catalog の値)
    video_codec: Option<String>,
    /// 映像購読の request id
    video_request_id: Option<u64>,
    /// 音声購読の request id
    audio_request_id: Option<u64>,
    /// 映像購読の track alias
    video_alias: Option<u64>,
    /// 音声購読の track alias
    audio_alias: Option<u64>,
    /// 映像の復号順の判定 (購読で 1 つ共有する)
    video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    group_switch: std::sync::Arc<SharedGroupSwitchGate>,
    /// object モードの並べ替えと復号器の共有状態
    object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    audio_params: Option<(u32, u8)>,
    /// 音声の codec (catalog の値)
    audio_codec: Option<String>,
    /// LOCMAF の映像 track の再構成情報
    locmaf_video: Option<Arc<LocmafTrack>>,
    /// LOCMAF の音声 track の再構成情報
    locmaf_audio: Option<Arc<LocmafTrack>>,
    /// LOCMAF の映像 track が対応外になったことを共有する状態
    locmaf_video_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_audio_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// SUBSCRIBE_TRACKS で購読する track の一覧
    subscribed_tracks: Vec<(TrackNamespace, Vec<u8>)>,
    /// SUBSCRIBE_TRACKS の request id
    tracks_request_id: Option<u64>,
    /// PUBLISH 起点の購読の request id と alias
    ignored_publish_requests: HashMap<u64, u64>,
    /// 再購読 / 再発行の計画
    resubscribe_plan: ResubscribePlan,
    /// catalog 購読の request id
    catalog_request_id: Option<u64>,
    /// catalog 購読の track alias
    catalog_alias: Option<u64>,
    /// catalog の圧縮方式
    catalog_compression: Option<MsfCompression>,
    /// 音声デコーダ (購読で 1 つ共有する)
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画先の録画器 (`--mp4` 指定時のみ)
    recorder: Option<Recorder>,
    /// 録画器への送り口 (`--mp4` 指定時のみ)
    recorder_sender: Option<RecorderSender>,
    /// 現在の session の世代
    session_generation: u64,
    /// Audio Config の処理を試みた session の世代
    audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定
    audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// 映像の購読境界と送出順の判定
    video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// パイプライン開始時刻
    start: Instant,
    /// 100 ms 周期の tick
    tick_interval: tokio::time::Interval,
    /// 受信した data stream の通し番号
    total_streams: u64,
    /// stream task の join 集合
    join_set: tokio::task::JoinSet<()>,
    /// data stream の同時処理枠
    stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Track Alias 未確立の Subgroup の保留バッファ
    pending_subgroups: SharedPendingSubgroupBuffer,
    /// 処理枠が空くのを待つ data stream
    pending_streams: std::collections::VecDeque<transport::RecvStream>,
    /// 書式違反によるセッション終了の依頼
    termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 書式違反によるセッション終了の依頼の受信
    termination_rx: tokio::sync::mpsc::Receiver<SessionError>,
    /// catalog Object を main ループへ渡すチャネル
    catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog Object の受信
    catalog_rx: tokio::sync::mpsc::Receiver<MsfCatalogObject>,
    /// track ごとに最後に受信した Object の位置
    last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// datagram 受信タスクへ session を差し替える通知
    datagram_session_tx: tokio::sync::watch::Sender<DatagramSession>,
    /// datagram 受信タスク
    datagram_task: tokio::task::JoinHandle<()>,
    /// peer が購読 / session を終了させたか
    peer_ended: bool,
    /// GOAWAY を受信したか
    goaway_received: bool,
    /// 自側でセッションを閉じたか
    session_terminated: bool,
    /// パイプラインを異常終了させるエラー
    fatal_error: Option<Error>,
    /// 前回ログを出した音声配送の累計
    logged_audio_delivery_counters: AudioDeliveryCounters,
    /// 前回ログを出した映像境界の累計
    logged_video_boundary_objects: u64,
    /// session 移行の結果の受信器
    migration_rx: Option<tokio::sync::oneshot::Receiver<MigrationResult>>,
    /// session 移行が進行中か
    migration_in_progress: bool,
    /// session 移行タスク
    migration_task: Option<tokio::task::JoinHandle<()>>,
    /// 移行開始時点の受信位置
    migration_boundary_snapshot: Option<LastReceivedLocations>,
    /// 移行の回数を抑える limiter
    migration_limiter: MigrationLimiter,
    /// 旧 session を閉じるタスク
    old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク
    request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// side session からの移行結果の送信
    request_migration_tx: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// side session からの移行結果の受信
    request_migration_rx: tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    /// WebTransport の drain 状態の受信器
    wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>>,
}

/// パイプラインとプレイヤー (呼び出し側) の間で受け渡す入出力
///
/// デコード済みフレームの送り先と、再生側と共有する状態をまとめる。再生しない呼び出し側は
/// 受け取ったフレームを破棄すればよい。
pub struct PipelineIo {
    /// デコード済み映像フレームの送り先
    pub frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    ///
    /// CLI は再生専用の有界キューを使う。すべての復号出力が必要なら通常のチャネルを渡せる。
    pub audio_tx: AudioFrameSender,
    /// 表示待ちの映像フレーム数
    ///
    /// 閾値を超えると古い group を捨てる。録画中は読み切って保存するため捨てない。
    pub display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// カタログの `targetLatency` を渡すセル
    ///
    /// 値があるときだけ格納する (対象は実際に購読する track の `renderGroup` に属する
    /// track。§5.2.8)。購読する group が複数あるときは最大値をすべての購読 track に掛ける。
    pub target_latency_ms: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// 映像トラックを購読しているかをプレイヤーへ渡すセル
    ///
    /// カタログを読み終えて購読の有無が決まった時点で格納する。プレイヤーは音声だけの購読で
    /// 到着基準の再生の遅れに下限を足し、目標の時刻を守らない並べ方にする。カタログを読む
    /// 前の初期値は呼び出し側が決める (映像があるものとして扱う)。
    pub video_subscribed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 再生側の終了を伝える受信器
    ///
    /// sender が drop されるとパイプラインは停止する。
    pub player_stop: tokio::sync::oneshot::Receiver<()>,
}

/// パイプラインを実行する
///
/// `config` は接続先・トランスポート・購読するトラック・録画と再生の指定を持つ。
/// `io` はデコード済みフレームの送り先と、プレイヤーと共有する状態である。
/// `task_monitor` は生成されるタスクのメトリクスを収集する。
/// `shutdown_monitor` は graceful shutdown の契機を受信する。
pub async fn run(
    config: Config,
    io: PipelineIo,
    task_monitor: tokio_metrics::TaskMonitor,
    shutdown_monitor: tokio_utils::ShutdownMonitor,
) -> Result<()> {
    // 再生を行わない場合はデコードをスキップし、録画だけを行う
    let playback = !config.no_play;
    // catalog の namespace は catalog 購読へ move するが、購読の確立後も `config` を
    // 参照するため、ここでは複製を渡す
    let namespace = config.namespace.clone();
    let session = connect_and_subscribe_catalog(
        &config,
        namespace,
        &task_monitor,
        &io.target_latency_ms,
        &io.video_subscribed,
    )
    .await?;
    let PipelineIo {
        frame_tx,
        audio_tx,
        display_backlog,
        player_stop,
        ..
    } = io;
    let state = prepare_runtime(
        session,
        RuntimeSetup {
            config: &config,
            playback,
            task_monitor: &task_monitor,
            frame_tx,
            audio_tx,
            display_backlog,
            shutdown_monitor,
            player_stop,
        },
    )
    .await?;
    run_data_stream_loop(state).await
}

/// データストリームを受信し、main ループと終了処理を実行する
///
/// 受け取った状態を分解してローカル変数として扱い、stream の accept・session イベント・
/// 移行の結果・tick を select! で待つ。ループを抜けた後は stream task と移行タスクを止め、
/// 録画を finalize して結果を返す。
/// 受信ループの 1 つの分岐を処理した後の流れ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopFlow {
    /// 受信を続ける
    Continue,
    /// 受信ループを抜けて終了処理へ進む
    Break,
}

/// 空いた処理枠のぶんだけ、待機中の data stream の処理タスクを起動する
///
/// `permit` は使った分だけ取るため、枠が無いときは 1 つも取らずにすぐ戻る。
fn spawn_pending_streams(state: &mut PipelineState) {
    let PipelineState {
        task_monitor,
        frame_tx,
        audio_tx,
        display_backlog,
        playback,
        data_plane,
        track_map,
        fetch_targets,
        video_codec,
        video_decode_order,
        group_switch,
        object_mode_video,
        audio_params,
        audio_codec,
        catalog_compression,
        audio_decoder,
        recorder_sender,
        session_generation,
        audio_config_validated_generation,
        audio_catch_up,
        audio_delivery_order,
        video_delivery_order,
        total_streams,
        join_set,
        stream_slots,
        pending_subgroups,
        pending_streams,
        termination_tx,
        catalog_tx,
        last_received_locations,
        locmaf_video,
        locmaf_audio,
        locmaf_video_unsupported,
        locmaf_audio_unsupported,
        ..
    } = state;
    // 空いた枠のぶんだけ待機中の stream を処理へ回す。permit は使った分だけ
    // 取るので、枠が無いときは 1 つも取らずにすぐ抜ける
    while let Ok(permit) = std::sync::Arc::clone(stream_slots).try_acquire_owned() {
        let Some(stream) = pending_streams.pop_front() else {
            // 枠を余分に取ってしまったので返す
            drop(permit);
            break;
        };
        *total_streams += 1;
        // alias の対応表はタスクごとに複製する (移行で書き換わっても
        // 既に処理中の stream の解釈は変わらない)
        let track_map_snapshot = track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone();
        spawn_stream_task(
            join_set,
            task_monitor,
            stream,
            permit,
            stream_slots,
            StreamTaskContext {
                data_plane: data_plane.clone(),
                track_map: track_map_snapshot,
                fetch_targets: std::sync::Arc::clone(fetch_targets),
                video_codec: video_codec.clone(),
                audio_codec: audio_codec.clone(),
                audio_params: *audio_params,
                frame_tx: frame_tx.clone(),
                audio_tx: audio_tx.clone(),
                stream_num: *total_streams,
                display_backlog: std::sync::Arc::clone(display_backlog),
                video_decode_order: std::sync::Arc::clone(video_decode_order),
                video_delivery_order: std::sync::Arc::clone(video_delivery_order),
                object_mode_video: std::sync::Arc::clone(object_mode_video),
                group_switch: GroupSwitchHandle::new(std::sync::Arc::clone(group_switch)),
                audio_decoder: audio_decoder.clone(),
                audio_config_validated_generation: std::sync::Arc::clone(
                    audio_config_validated_generation,
                ),
                session_generation: *session_generation,
                audio_catch_up: std::sync::Arc::clone(audio_catch_up),
                audio_delivery_order: std::sync::Arc::clone(audio_delivery_order),
                last_received_locations: std::sync::Arc::clone(last_received_locations),
                termination_tx: termination_tx.clone(),
                catalog_tx: catalog_tx.clone(),
                catalog_compression: *catalog_compression,
                pending_subgroups: std::sync::Arc::clone(pending_subgroups),
                playback: *playback,
                recorder: recorder_sender.clone(),
                locmaf_video: locmaf_video.clone(),
                locmaf_audio: locmaf_audio.clone(),
                locmaf_video_unsupported: locmaf_video_unsupported.clone(),
                locmaf_audio_unsupported: locmaf_audio_unsupported.clone(),
            },
        );
    }
}

/// 受け入れた data stream を処理待ちの列へ積む、または受信ループを終了する
///
/// 枠が空くたびに呼ばれる。stream の受入終了と transport の終了では `peer_ended` を立てて
/// ループを抜ける (WebTransport のセッション終了は異常ではないため info に揃える)。
fn handle_accepted_stream(
    state: &mut PipelineState,
    result: std::result::Result<Option<transport::RecvStream>, TransportError>,
) -> LoopFlow {
    let PipelineState {
        pending_streams,
        peer_ended,
        ..
    } = state;
    let stream = match result {
        Ok(Some(s)) => s,
        Ok(None) => {
            tracing::info!("No more data streams");
            *peer_ended = true;
            return LoopFlow::Break;
        }
        Err(e) => {
            // WebTransport のセッション終了 (§6 の CONNECT stream の close /
            // WT_CLOSE_SESSION) と接続クローズは期待される終了であるため、
            // QUIC の `Ok(None)` ("No more data streams") と同じ info に揃える。
            // この分岐は変換前の `TransportError` を持つため、variant で直接判定して
            // 他の accept 失敗のエラーメッセージを変えない
            if matches!(e, TransportError::ConnectionClosed) {
                tracing::info!("Session closed by transport");
            } else {
                tracing::error!("Failed to accept data stream: {e}");
            }
            *peer_ended = true;
            return LoopFlow::Break;
        }
    };
    pending_streams.push_back(stream);
    LoopFlow::Continue
}

/// 購読で届いた catalog の更新を状態へ適用する
///
/// 移行後の再購読の Location Filter に使うため、配送した catalog Object の位置も記録する。
fn handle_catalog_object(state: &mut PipelineState, object: MsfCatalogObject) -> LoopFlow {
    let PipelineState {
        catalog_state,
        last_received_locations,
        ..
    } = state;
    // 購読で届いた catalog の更新を MSF の配置規則で適用する
    // (draft-ietf-moq-msf-02 §5 (Catalog))。起動時に解決したトラックは
    // 変更しないが、カタログの状態は購読が続く限り最新に保つ
    // 移行後の再購読の Location Filter に使うため、配送した catalog Object の
    // 位置も記録する
    record_last_location(last_received_locations, TrackKind::Catalog, object.location);
    if let Err(e) = apply_catalog_object(catalog_state, &object) {
        tracing::warn!("Failed to apply MSF catalog update: {e}");
    }
    LoopFlow::Continue
}

/// session のイベント (GOAWAY / 購読の応答 / PUBLISH など) を処理する
///
/// `?` を async ブロックに閉じ込め、transport のエラーを致命エラーへ写すかどうかを
/// イベントの種別ごとに決める。戻り値が [`LoopFlow::Break`] のときは受信ループを抜ける。
/// GOAWAY を受信したときの処理を行う
///
/// control stream の GOAWAY では session 全体の移行を、request stream の GOAWAY では
/// 当該 request だけの移行をバックグラウンドで開始する。移行を行わない場合は
/// `goaway_received` を立てて、購読の終了 (STOP_SENDING) を送る経路へ乗せる。
/// control stream の GOAWAY による session 全体の移行を開始する
///
/// 移行の連鎖を抑え、移行中は二重に移行しない。移行を開始したらバックグラウンドの
/// タスクへ委ね、main ループは旧 session の受信を続ける。
async fn handle_session_goaway(
    state: &mut PipelineState,
    target: tokio_moq::MigrationTarget,
    timeout: u64,
) -> Result<bool> {
    let PipelineState {
        url: _,
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        publish_done_pending,
        permanently_ended_tracks,
        resubscribe_plan,
        last_received_locations,
        goaway_received,
        migration_rx,
        migration_in_progress,
        migration_task,
        migration_boundary_snapshot,
        migration_limiter,
        ..
    } = state;
    // 移行の連鎖を抑え、移行中は二重に移行しない
    match begin_migration(*migration_in_progress, migration_limiter, Instant::now()) {
        MigrationStart::AlreadyInProgress => {
            tracing::debug!("Ignoring a GOAWAY received while a migration is in progress");
            return Ok(false);
        }
        MigrationStart::RateLimited => {
            tracing::warn!(
                "Refusing to migrate the session: too many migrations within {:?}",
                MIGRATION_LIMIT_WINDOW,
            );
            *goaway_received = true;
            return Ok(true);
        }
        MigrationStart::Start => {}
    }
    // 移行先 URI の msf fragment の connection が現在の
    // 接続経路と矛盾する場合は移行しない
    // (draft-ietf-moq-msf-02 §11.1.1)
    if let Err(e) = tokio_moq::resolve_transport(Some(*transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        // GOAWAY を受けた後に終了するため、購読の終了
        // (STOP_SENDING) を送る経路に乗せる
        *goaway_received = true;
        return Ok(true);
    }
    {
        // control stream の GOAWAY: 移行先の確立と購読の
        // 張り直しはバックグラウンドのタスクへ移す。main
        // ループは旧 session の受信、catalog の適用、stream
        // の accept を続ける (§6.6.1)
        let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
        let last_locations = *last_received_locations
            .lock()
            .expect("last locations の lock が poison されていないこと");
        let request = MigrationRequest {
            url: target.url,
            transport: *transport,
            cert: cert.clone(),
            insecure: *insecure,
            multipath: multipath.clone(),
            plan: {
                let (plan, resolve_as_ended) = plan_for_migration(
                    resubscribe_plan,
                    permanently_ended_tracks,
                    publish_done_pending,
                );
                for (request_id, kind) in resolve_as_ended {
                    // 移行開始時点で恒久終了扱いに切り替える
                    // (cleanup 完了を待たずに plan から外す)
                    publish_done_pending.remove(&request_id);
                    permanently_ended_tracks.insert(kind);
                }
                plan
            },
            last_locations,
            deadline,
        };
        *migration_boundary_snapshot = Some(last_locations);
        let (task, receiver) = spawn_migration(task_monitor, request);
        *migration_task = Some(task);
        *migration_rx = Some(receiver);
        *migration_in_progress = true;
        tracing::info!(
            "Started a background migration: timeout={}ms, local_default={}, last_locations={:?}",
            timeout,
            deadline.uses_local_default(),
            last_locations,
        );
        Ok(false)
    }
}

/// request stream の GOAWAY による request 単位の移行を行う
///
/// session は維持し、当該 request だけを別 URL の side session で再発行するか、
/// 同じ URL なら現在の session で再発行する。
/// request stream の GOAWAY の移行先と期限
struct GoawayRequestContext {
    /// 移行先の session
    target: tokio_moq::MigrationTarget,
    /// GOAWAY を受けた request の Request ID
    request_id: u64,
    /// GOAWAY の Timeout (移行期限に使う)
    timeout: u64,
    /// この request の移行期限
    deadline: MigrationDeadline,
    /// 移行先が別 URL か (false なら同じ session で再発行する)
    new_session_url: bool,
}

/// SUBSCRIBE 系 request の GOAWAY を処理する
///
/// request 単位移行の side session で再発行するか、同じ session で再発行して購読状態を
/// 差し替える。
/// SUBSCRIBE 系 request の移行を side session へ委ねる
///
/// 移行先 URL の side session を確立し、同じ URL の session が既にあれば相乗りさせる。
async fn dispatch_subscribe_migration(
    state: &mut PipelineState,
    context: &GoawayRequestContext,
    kind: TrackKind,
    shared: RequestMigrationShared,
) -> Result<bool> {
    let GoawayRequestContext {
        ref target,
        request_id,
        timeout,
        deadline,
        ..
    } = *context;
    let PipelineState {
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        resubscribe_plan,
        last_received_locations,
        request_migration_sessions,
        request_migration_tasks,
        request_migration_tx,
        session_generation,
        ..
    } = state;
    let last_locations = *last_received_locations
        .lock()
        .expect("last locations の lock が poison されていないこと");
    tracing::info!(
        "Requesting a request migration to a new session: kind={kind:?}, request_id={request_id}, timeout={timeout}ms, local_default={}, last_location={:?}",
        deadline.uses_local_default(),
        last_locations.get(kind),
    );
    // side session の世代は旧 session より
    // 新しくする。Audio Config の検証済み
    // 世代と比べ、side session で最初に届いた
    // Audio Config を処理させる。世代は
    // dispatch が session を起動するときだけ
    // 1 本のカウンタから払い出す
    let mut side_session_runtime = SideSessionRuntime {
        sessions: request_migration_sessions,
        tasks: request_migration_tasks,
        task_monitor,
        events: request_migration_tx,
        transport: *transport,
        cert: cert.clone(),
        insecure: *insecure,
        multipath: multipath.clone(),
    };
    dispatch_side_session_command(
        &mut side_session_runtime,
        target.url.clone(),
        SideSessionCommand::Reissue {
            kind,
            old_request_id: request_id,
            plan: resubscribe_plan.clone(),
            last_locations,
            deadline,
        },
        session_generation,
        shared,
    )
    .await;
    Ok(false)
}

/// 同じ session で SUBSCRIBE 系 request を再発行し、購読状態を差し替える
///
/// 再発行に成功したら alias・境界・FETCH の対応表・active / pending 管理を更新する。
/// 失敗しても session は維持し、当該購読だけを失う。
/// 同じ session で SUBSCRIBE 系 request を再発行する
///
/// 再発行に成功したら購読状態の差し替えへ進み、失敗しても session は維持する。
async fn reissue_subscribe_in_session(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    last_locations: LastReceivedLocations,
) -> Result<bool> {
    let reissued = {
        let PipelineState {
            client,
            publish_done_pending,
            permanently_ended_tracks,
            migration_pending_tracks,
            resubscribe_plan,
            ..
        } = state;
        tracing::info!(
            "Re-issuing the {kind:?} request after a request-scoped GOAWAY: request_id={request_id}"
        );
        // PUBLISH_DONE 済みの購読 (GoingAway の entry あり)
        // は `Session::stop_sending` が Terminated を拒否する
        // ため送らない (tick 解消済みの移行待ちも送らない)
        let send_stop_sending = reissue_send_stop_sending(
            publish_done_pending
                .get(&request_id)
                .map(|(_, disposition)| *disposition),
            permanently_ended_tracks,
            migration_pending_tracks,
            kind,
        );
        reissue_request(
            client,
            kind,
            request_id,
            resubscribe_plan,
            &last_locations,
            send_stop_sending,
        )
        .await
    };
    match reissued {
        Ok(reissued) => {
            apply_reissued_subscription(state, kind, request_id, last_locations, reissued).await
        }
        Err(e) => {
            let PipelineState {
                active_requests, ..
            } = state;
            active_requests.remove(&request_id);
            tracing::warn!(
                "Failed to re-issue request {request_id} after a request-scoped GOAWAY: {e}"
            );
            Ok(false)
        }
    }
}

/// 再発行した購読の種別ごとに、購読状態と境界を更新する
fn apply_reissued_kind(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    last_locations: LastReceivedLocations,
    subscription: &SubscribeResult,
    new_alias: u64,
) {
    let PipelineState {
        catalog_request_id,
        catalog_alias,
        video_request_id,
        video_alias,
        audio_request_id,
        audio_alias,
        video_delivery_order,
        audio_delivery_order,
        last_received_locations,
        ..
    } = state;
    match kind {
        TrackKind::Catalog => {
            *catalog_request_id = Some(subscription.request_id);
            *catalog_alias = Some(new_alias);
        }
        TrackKind::Video => {
            *video_request_id = Some(subscription.request_id);
            *video_alias = Some(new_alias);
            // 同じ session で購読を張り直した
            // ため、復号順と購読境界の状態は
            // 引き継ぎ、境界だけを更新する。
            // 候補は再発行の前に取得した最後の
            // 受信位置である (選び方は
            // select_video_subscription_boundary)
            let video_boundary_candidates = VideoBoundaryCandidates {
                snapshot: last_locations.get(TrackKind::Video),
                reread: last_received_locations
                    .lock()
                    .expect("last locations の lock が poison されていないこと")
                    .get(TrackKind::Video),
            };
            let video_boundary_candidate = select_video_subscription_boundary(
                ResubscribeRoute::RequestReissue,
                video_boundary_candidates,
            );
            let video_boundary = {
                let mut order = video_delivery_order
                    .lock()
                    .expect("video delivery order lock is not poisoned");
                order.advance_boundary(video_boundary_candidate);
                order.boundary()
            };
            tracing::info!(
                "Updated the video subscription boundary for the re-issued request: candidates={video_boundary_candidates:?}, candidate={video_boundary_candidate:?}, boundary={video_boundary:?}"
            );
        }
        TrackKind::Audio => {
            *audio_request_id = Some(subscription.request_id);
            *audio_alias = Some(new_alias);
            // 同じ session で購読を張り直した
            // ため、送出順の状態は引き継ぎ、
            // 境界だけを再発行前の最後の受信
            // 位置へ更新する。新しい購読の Largest
            // Object を使うと再発行中に届いた音声を
            // 境界以下として捨ててしまう
            audio_delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと")
                .set_boundary(last_locations.get(TrackKind::Audio));
        }
        TrackKind::Discard => {
            // `reissue_request` は PUBLISH 起点の
            // 購読を再発行しないため到達しない。
            // 万一到達しても状態を変えない
            tracing::warn!(
                "Re-issued a PUBLISH-originated subscription unexpectedly: request_id={request_id}"
            );
        }
    }
}

/// 再発行した購読の alias と FETCH の対応表、active / pending 管理を更新する
async fn apply_reissued_subscription(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    last_locations: LastReceivedLocations,
    reissued: ReissuedRequest,
) -> Result<bool> {
    let new_alias = {
        let PipelineState {
            track_map,
            catalog_alias,
            video_alias,
            audio_alias,
            ignored_publish_requests,
            ..
        } = state;
        // 旧 alias を外して新しい alias を登録する
        // (alias は peer が決めるため変わりうる)
        let old_alias = match kind {
            TrackKind::Catalog => *catalog_alias,
            TrackKind::Video => *video_alias,
            TrackKind::Audio => *audio_alias,
            // 再発行は catalog / 映像 / 音声だけを
            // 対象とするため通常は到達しない
            TrackKind::Discard => ignored_publish_requests.get(&request_id).copied(),
        };
        let new_alias = reissued.subscription.track_alias;
        {
            let mut map = track_map
                .write()
                .expect("track_map lock must not be poisoned");
            if let Some(alias) = old_alias {
                map.remove(&alias);
            }
            map.insert(new_alias, kind);
        }
        new_alias
    };
    apply_reissued_kind(
        state,
        kind,
        request_id,
        last_locations,
        &reissued.subscription,
        new_alias,
    );
    apply_reissued_state(state, kind, request_id, new_alias, reissued);
    Ok(false)
}

/// 再発行した購読の alias と FETCH の対応表、active / pending 管理を更新する
fn apply_reissued_state(
    state: &mut PipelineState,
    kind: TrackKind,
    request_id: u64,
    new_alias: u64,
    reissued: ReissuedRequest,
) {
    let PipelineState {
        client,
        data_plane,
        active_requests,
        publish_done_pending,
        migration_pending_tracks,
        track_map,
        fetch_targets,
        fetch_requests,
        datagram_session_tx,
        session_generation,
        ..
    } = state;
    // 再発行に伴う FETCH の対応表を足す。同じ
    // track の旧 Request ID は、遅延して届く
    // FETCH / fill stream を誤配送しないよう先に外す
    {
        let mut targets = lock_fetch_targets(fetch_targets);
        targets.retain(|_, target| Some(*target) != fetch_target_of(kind));
        targets.extend(reissued.fetch_targets);
    }
    // 映像の購読を張り直すと、その再発行に伴う
    // FETCH は上の表へ入る。旧 session の映像
    // FETCH の再発行用の指定は対象が入れ替わるため
    // 捨てる
    if kind == TrackKind::Video {
        fetch_requests.clear();
    }
    fetch_requests.extend(reissued.fetch_requests);
    // datagram 受信タスクへ新しい alias 表を渡す
    let datagram_map = Arc::new(
        track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone(),
    );
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: datagram_map,
        generation: *session_generation,
    });
    // 再発行後の request の active と pending 管理
    active_requests.remove(&request_id);
    active_requests.insert(reissued.subscription.request_id);
    publish_done_pending.remove(&request_id);
    // 移行待ち (GoingAway 済み) の track は再発行で
    // active に戻るため、集合から外す
    migration_pending_tracks.remove(&kind);
    tracing::info!(
        "Re-issued the {kind:?} request: alias={new_alias}, request_id={}",
        reissued.subscription.request_id,
    );
}

async fn handle_goaway_subscribe(
    state: &mut PipelineState,
    context: GoawayRequestContext,
    kind: TrackKind,
    shared: RequestMigrationShared,
) -> Result<bool> {
    let request_id = context.request_id;
    let new_session_url = context.new_session_url;
    let PipelineState {
        url: _,
        transport: _,
        cert: _,
        insecure: _,
        task_monitor: _,
        client: _,
        data_plane: _,
        active_requests: _,
        publish_done_pending,
        permanently_ended_tracks,
        migration_pending_tracks: _,
        track_map: _,
        fetch_targets: _,
        fetch_requests: _,
        video_request_id: _,
        audio_request_id: _,
        video_alias: _,
        audio_alias: _,
        ignored_publish_requests: _,
        resubscribe_plan: _,
        catalog_request_id: _,
        catalog_alias: _,
        session_generation: _,
        audio_delivery_order: _,
        video_delivery_order: _,
        last_received_locations,
        datagram_session_tx: _,
        request_migration_sessions: _,
        request_migration_tasks: _,
        request_migration_tx: _,
        ..
    } = state;
    // 終端済み購読の request stream GOAWAY の扱いを
    // 1 か所で決める (`reissue_request_target` 参照)。
    // tick の entry 解消と後着 GOAWAY の順序で
    // `publish_done_pending` が空になっても、
    // `permanently_ended_tracks` /
    // `migration_pending_tracks` の状態で判定が
    // 崩れない
    let Some(kind) = reissue_request_target(
        kind,
        publish_done_pending
            .get(&request_id)
            .map(|(_, disposition)| *disposition),
        permanently_ended_tracks,
    ) else {
        return Ok(false);
    };
    let last_locations = *last_received_locations
        .lock()
        .expect("last locations の lock が poison されていないこと");
    if new_session_url {
        return dispatch_subscribe_migration(state, &context, kind, shared).await;
    }
    reissue_subscribe_in_session(state, kind, request_id, last_locations).await
}

/// メディア FETCH の GOAWAY を処理する
///
/// request 単位移行の side session で FETCH を再発行するか、同じ session で再発行する。
async fn handle_goaway_fetch(
    state: &mut PipelineState,
    context: GoawayRequestContext,
    shared: RequestMigrationShared,
) -> Result<bool> {
    let GoawayRequestContext {
        target,
        request_id,
        timeout,
        deadline,
        new_session_url,
    } = context;
    let PipelineState {
        url: _,
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        client,
        permanently_ended_tracks,
        fetch_targets,
        fetch_requests,
        session_generation,
        request_migration_sessions,
        request_migration_tasks,
        request_migration_tx,
        ..
    } = state;
    // 映像トラックが恒久終了している場合、FETCH は
    // 発行し直さない (応答を使う経路が無い)
    if permanently_ended_tracks.contains(&TrackKind::Video) {
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a FETCH of the permanently ended video track: request_id={request_id}"
        );
        return Ok(false);
    }
    let Some(fetch_request) = fetch_requests.get(&request_id).cloned() else {
        // `goaway_request_target` が存在を確認して
        // いるため到達しない
        return Ok(false);
    };
    if new_session_url {
        tracing::info!(
            "Requesting a FETCH migration to a new session: request_id={request_id}, timeout={timeout}ms, local_default={}",
            deadline.uses_local_default(),
        );
        let mut side_session_runtime = SideSessionRuntime {
            sessions: request_migration_sessions,
            tasks: request_migration_tasks,
            task_monitor,
            events: request_migration_tx,
            transport: *transport,
            cert: cert.clone(),
            insecure: *insecure,
            multipath: multipath.clone(),
        };
        dispatch_side_session_command(
            &mut side_session_runtime,
            target.url.clone(),
            SideSessionCommand::ReissueFetch {
                old_request_id: request_id,
                target: fetch_request.target,
                parameters: fetch_request.parameters,
                deadline,
            },
            session_generation,
            shared,
        )
        .await;
        return Ok(false);
    }
    // 同じ URL を指す GOAWAY は現在の session での
    // 再発行を意味するため、旧 request を終端して
    // 同じ要求内容で発行し直す
    let reissued = reissue_fetch(
        client,
        request_id,
        &fetch_request.target,
        &fetch_request.parameters,
        true,
    )
    .await;
    // 旧 Request ID の応答を誤配送しないよう先に外す
    lock_fetch_targets(fetch_targets).remove(&request_id);
    fetch_requests.remove(&request_id);
    match reissued {
        Ok(new_request_id) => {
            lock_fetch_targets(fetch_targets).insert(new_request_id, FetchTarget::Video);
            fetch_requests.insert(new_request_id, fetch_request);
            tracing::info!(
                "Re-issued the FETCH after a request-scoped GOAWAY: old_request_id={request_id}, new_request_id={new_request_id}"
            );
        }
        Err(e) => {
            tracing::warn!(
                "Failed to re-issue FETCH request {request_id} after a request-scoped GOAWAY: {e}"
            );
        }
    }
    Ok(false)
}

async fn handle_request_goaway(
    state: &mut PipelineState,
    target: tokio_moq::MigrationTarget,
    request_id: u64,
    timeout: u64,
) -> Result<bool> {
    // side session へ渡す共有状態は、state を分解する前に組み立てる
    let shared = build_side_session_shared(state);
    let PipelineState {
        url,
        transport,
        fetch_requests,
        video_request_id,
        audio_request_id,
        ignored_publish_requests,
        catalog_request_id,
        migration_in_progress,
        ..
    } = state;
    // request stream の GOAWAY は当該 request だけの移行で
    // あり、session は維持する (§9.2)
    if *migration_in_progress {
        tracing::debug!(
            "Ignoring a request-scoped GOAWAY received while a migration is in progress: request_id={request_id}"
        );
        return Ok(false);
    }
    if ignored_publish_requests.contains_key(&request_id) {
        // SUBSCRIBE_TRACKS の結果として受理した PUBLISH は
        // publisher 起点の購読であり、自側からは再発行できない。
        // 当該 request の終端は Session の期限に任せる
        tracing::info!(
            "Ignoring a request-scoped GOAWAY for a PUBLISH-originated subscription: request_id={request_id}"
        );
        return Ok(false);
    }
    // SUBSCRIBE 系の request とメディア FETCH のどちらか
    let Some(request_target) = goaway_request_target(
        request_id,
        *catalog_request_id,
        *video_request_id,
        *audio_request_id,
        fetch_requests,
    ) else {
        tracing::warn!(
            "Ignoring a request-scoped GOAWAY for an unknown request: request_id={request_id}"
        );
        return Ok(false);
    };
    let deadline = MigrationDeadline::after_goaway(Instant::now(), timeout);
    // 移行先が別 URL の場合は、当該 request だけを
    // 専用タスクが確立した side session で受信する。
    // 旧 session はそのまま維持し、他の request と
    // data plane の受信を続ける (§9.2)。同じ URL を指す
    // GOAWAY は現在の session での再発行を意味する
    // (`migration_target` の契約)
    let new_session_url = !same_session_url(&target.url, url);
    // 移行先 URI の msf fragment の connection が現在の
    // 接続経路と矛盾する場合は移行しない
    // (draft-ietf-moq-msf-02 §11.1.1)
    if new_session_url && let Err(e) = tokio_moq::resolve_transport(Some(*transport), &target.url) {
        tracing::warn!("GOAWAY migration target conflicts with the current transport: {e}");
        return Ok(false);
    }
    // side session へ渡す共有状態を組み立てる。世代だけは
    // side session の起動時に決まるため引数で受ける

    let context = GoawayRequestContext {
        target,
        request_id,
        timeout,
        deadline,
        new_session_url,
    };
    match request_target {
        GoawayRequestTarget::Subscribe(kind) => {
            handle_goaway_subscribe(state, context, kind, shared).await
        }
        GoawayRequestTarget::Fetch => handle_goaway_fetch(state, context, shared).await,
    }
}

async fn handle_goaway_received(
    state: &mut PipelineState,
    new_session_uri: Vec<u8>,
    timeout: u64,
    on_request_stream: Option<u64>,
) -> Result<bool> {
    let PipelineState {
        url,
        transport: _,
        cert: _,
        insecure: _,
        task_monitor: _,
        frame_tx: _,
        audio_tx: _,
        display_backlog: _,
        playback: _,
        client: _,
        data_plane: _,
        active_requests: _,
        publish_done_pending: _,
        permanently_ended_tracks: _,
        migration_pending_tracks: _,
        track_map: _,
        fetch_targets: _,
        fetch_requests: _,
        video_codec: _,
        video_request_id: _,
        audio_request_id: _,
        video_alias: _,
        audio_alias: _,
        video_decode_order: _,
        group_switch: _,
        object_mode_video: _,
        audio_params: _,
        audio_codec: _,
        ignored_publish_requests: _,
        resubscribe_plan: _,
        catalog_request_id: _,
        catalog_alias: _,
        audio_decoder: _,
        recorder: _,
        recorder_sender: _,
        session_generation: _,
        audio_config_validated_generation: _,
        audio_catch_up: _,
        audio_delivery_order: _,
        video_delivery_order: _,
        stream_slots: _,
        pending_subgroups: _,
        termination_tx: _,
        catalog_tx: _,
        last_received_locations: _,
        datagram_session_tx: _,
        goaway_received,
        migration_rx: _,
        migration_in_progress: _,
        migration_task: _,
        migration_boundary_snapshot: _,
        migration_limiter: _,
        request_migration_sessions: _,
        request_migration_tasks: _,
        request_migration_tx: _,
        ..
    } = state;
    tracing::info!("Received GOAWAY (timeout={timeout}, on_request_stream={on_request_stream:?})");
    // 移行の判断は tokio-moq の共通関数が持つ
    // (draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) /
    // §9.2 (GOAWAY)。draft 由来の仕様であり将来変更されうる)
    match tokio_moq::migration_target(&new_session_uri, on_request_stream, url) {
        // request stream の GOAWAY で New Session URI を解釈できない
        // 場合は session を維持する (該当 request の終端は Session の
        // deadline に任せる)
        Ok(None) => Ok(false),
        Ok(Some(target)) => match target.scope {
            MigrationScope::Session => handle_session_goaway(state, target, timeout).await,
            MigrationScope::Request(request_id) => {
                handle_request_goaway(state, target, request_id, timeout).await
            }
        },
        Err(e) => {
            tracing::warn!(
                "GOAWAY carried an unusable New Session URI; terminating without migration: {e}"
            );
            *goaway_received = true;
            Ok(true)
        }
    }
}

/// Malformed Track で終端された request が、恒久終了させる購読かを返す
///
/// FETCH の終端は同じ Track の購読の終端と別のイベントで届くため、購読の終端だけを
/// 恒久終了の対象にする。Request ID の照合は [`goaway_request_kind`] と同じ規則である。
fn malformed_track_subscription_kind(
    request_id: u64,
    request_kind: RequestKind,
    catalog_request_id: Option<u64>,
    video_request_id: Option<u64>,
    audio_request_id: Option<u64>,
) -> Option<TrackKind> {
    if request_kind != RequestKind::Subscribe {
        return None;
    }
    goaway_request_kind(
        request_id,
        catalog_request_id,
        video_request_id,
        audio_request_id,
    )
}

/// Malformed Track の検出で Session が request を cancel したことを処理する
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) は、Malformed Track を検出した
/// 購読者に該当 Track の購読 / FETCH の cancel とアプリへのエラー通知を求める。Session は
/// 既に cancel 済みであり、`tokio-moq` が `RequestTerminated { reason: MalformedTrack }` を
/// アプリへ届ける。ここでは request を状態から外し、該当 Track を恒久終了として扱う。
///
/// `request_kind` が FETCH の場合は、同じ Track の購読の終端が別のイベントで届くため、
/// FETCH の対応表だけを外して購読の終端を待つ。
fn handle_malformed_track_terminated(
    state: &mut PipelineState,
    request_id: u64,
    request_kind: RequestKind,
    reason: &'static str,
) -> Result<bool> {
    tracing::warn!(
        "Request terminated by a malformed track: request_id={request_id}, \
         kind={request_kind:?}, reason={reason}"
    );
    // 終端済み request への STOP_SENDING を shutdown 時に送らないよう、先に外す。
    state.active_requests.remove(&request_id);
    if request_kind == RequestKind::Fetch {
        lock_fetch_targets(&state.fetch_targets).remove(&request_id);
        state.fetch_requests.remove(&request_id);
        return Ok(false);
    }
    if request_kind != RequestKind::Subscribe {
        return Ok(false);
    }
    let Some(kind) = malformed_track_subscription_kind(
        request_id,
        request_kind,
        state.catalog_request_id,
        state.video_request_id,
        state.audio_request_id,
    ) else {
        // 既に終端した request。PUBLISH_DONE などで状態から外れた後に届いた場合は
        // 何もしない。
        return Ok(false);
    };
    // alias を track_map と datagram 受信タスクの表から外す。PUBLISH_DONE と同じ後始末を
    // 使うが、Session が既に request を回収しているため drain 待ちは不要である。
    detach_ended_subscription(state, request_id, kind);
    match kind {
        TrackKind::Catalog => {
            state.catalog_request_id = None;
            state.catalog_alias = None;
        }
        TrackKind::Video => {
            state.video_request_id = None;
            state.video_alias = None;
            // 映像の FETCH は Session が同じ Track の sibling として cancel 済みである。
            // 再発行に使う対応表も捨てる。
            lock_fetch_targets(&state.fetch_targets)
                .retain(|_, target| *target != FetchTarget::Video);
            state.fetch_requests.clear();
        }
        TrackKind::Audio => {
            state.audio_request_id = None;
            state.audio_alias = None;
        }
        TrackKind::Discard => {}
    }
    Ok(record_ended_track(
        state,
        request_id,
        kind,
        PublishDoneKind::Error,
        "malformed track",
    ))
}

/// PUBLISH_DONE を受信した購読の終端を記録し、drain の完了を待つ
///
/// `GOING_AWAY` は session 移行に伴う終端であり、移行後に購読を張り直す。
async fn handle_publish_done_received(
    state: &mut PipelineState,
    request_id: u64,
    status_code: u64,
    stream_count: u64,
) -> Result<bool> {
    let PipelineState {
        active_requests,
        publish_done_pending,
        video_request_id,
        audio_request_id,
        ignored_publish_requests,
        catalog_request_id,
        ..
    } = state;
    // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) はその
    // subscription の終端であり、§12.4 (Publish Done Codes) は
    // status ごとに意味が異なる。1 track の終了でパイプライン全体を
    // 停止させない。Session は終端済み subscription を drain timer
    // と Stream Count の完了条件を持って回収するため、example 側は
    // それを待ってから track を終端させる
    let disposition = publish_done_kind(normalize_publish_done_code(status_code));
    tracing::info!(
        "Received PUBLISH_DONE (status_code={status_code}, \
                                 normalized_status_code={}, stream_count={stream_count}, \
                                 disposition={:?}, request_id={request_id})",
        normalize_publish_done_code(status_code),
        disposition,
    );
    // SUBSCRIBE_TRACKS の結果として受理した購読の PUBLISH_DONE は、
    // 映像・音声の終了判定に使わない。Session の drain が終わるまで
    // alias を残し、tick で track_map から外す
    if ignored_publish_requests.contains_key(&request_id) {
        publish_done_pending.insert(request_id, (TrackKind::Discard, disposition));
        tracing::info!(
            "PUBLISH_DONE for a PUBLISH-originated subscription: \
                                     request_id={request_id}, disposition={disposition:?}"
        );
        return Ok(false);
    }
    match goaway_request_kind(
        request_id,
        *catalog_request_id,
        *video_request_id,
        *audio_request_id,
    ) {
        Some(kind) => {
            // 終了待ちの request を Session の cleanup_ready の
            // 完了まで追う。shutdown 時の STOP_SENDING はこの
            // request に送らないため active_requests から外す
            active_requests.remove(&request_id);
            match publish_done_pending.get(&request_id) {
                Some((_, existing)) if *existing == disposition => {
                    // 同じ request に重複した PUBLISH_DONE。
                    // 既存の disposition は維持する
                }
                Some((_, existing)) => {
                    // disposition が変わった (通常は起こらない)。
                    // 既存の disposition と異なる PUBLISH_DONE であった
                    // 場合は新しい disposition で上書きする
                    tracing::warn!(
                        "PUBLISH_DONE disposition conflicts with a pending PUBLISH_DONE: request_id={request_id}, existing={existing:?}, new={:?}",
                        disposition,
                    );
                    publish_done_pending.insert(request_id, (kind, disposition));
                }
                None => {
                    publish_done_pending.insert(request_id, (kind, disposition));
                }
            }
            log_publish_done_pending(publish_done_pending, request_id);
        }
        // 移行で request_id は session ごとに変わりうるため、現在の
        // request_id に対応しないものは無視する。
        None => {
            tracing::debug!(
                "Ignoring a PUBLISH_DONE for an unknown request: request_id={request_id}"
            );
        }
    }
    Ok(false)
}

/// 終了待ちとして記録した PUBLISH_DONE の disposition をログに出す
///
/// エラーだけを warn にし、正常終端と移行待ちは info にする。PUBLISH_DONE の直後に
/// GOAWAY が届くことがあるため、PUBLISH_DONE を移行のトリガーにはしない。
fn log_publish_done_pending(
    publish_done_pending: &HashMap<u64, (TrackKind, PublishDoneKind)>,
    request_id: u64,
) {
    let Some((_, disposition)) = publish_done_pending.get(&request_id) else {
        // 終了待ちから外れていれば、対応する disposition は無い
        return;
    };
    let message = match disposition {
        PublishDoneKind::Error => "error status; the track will end after drain".to_string(),
        PublishDoneKind::TrackEnded => "the track ended".to_string(),
        PublishDoneKind::GoingAway => {
            "the session is going away; the track will be re-established after a migration"
                .to_string()
        }
    };
    if PublishDoneKind::Error == *disposition {
        tracing::warn!("PUBLISH_DONE error: {message}");
    } else {
        tracing::info!("PUBLISH_DONE: {message}");
    }
}

/// REQUEST_OK を受信した request の応答処理と、購読の track 情報を確認する
async fn handle_request_ok_received(
    state: &mut PipelineState,
    request_id: u64,
    track_properties: TrackProperties,
) -> Result<bool> {
    let PipelineState {
        catalog_request_id,
        catalog_compression,
        ..
    } = state;
    // catalog 購読の SUBSCRIBE_OK が MSF_COMPRESSION を運んだ場合、
    // catalog の data stream を正しくデコードするために保持する。
    if *catalog_request_id == Some(request_id) {
        *catalog_compression = catalog_track_compression(&track_properties)?;
    }
    Ok(false)
}

/// FETCH_OK を受信したメディア FETCH の応答範囲を記録する
async fn handle_fetch_ok_received(
    state: &mut PipelineState,
    request_id: u64,
    end_location: Location,
) -> Result<bool> {
    let PipelineState { fetch_targets, .. } = state;
    // 自側が発行したメディア FETCH の応答である。FETCH_OK は応答範囲の
    // 終端 (LARGEST_OBJECT または要求の End Location) だけを示し、
    // Track / Group の終端はデータストリームの End of Track /
    // End of Group で通知される (draft-ietf-moq-transport-23
    // §3.2.2 (Gaps in a Fetch Stream) / §11.4.2.2 (Prior Object
    // Fields))。そのため旧 FETCH_OK の End of Track フラグは読まず、
    // 対応表への記録は応答 stream が FETCH_OK より先に届きうるため
    // FETCH の発行時に行っておく。
    // 配送先は共有の対応表で引く。request 単位移行の side session が
    // 再発行した FETCH は side session 側の表にだけ入るため、ここで
    // 見つからなくても異常ではない
    let kind = lock_fetch_targets(fetch_targets).get(&request_id).copied();
    tracing::info!(
        "Received FETCH_OK: request_id={request_id}, kind={kind:?}, \
                                 end_location=({}, {})",
        end_location.group_id,
        end_location.object_id,
    );
    Ok(false)
}

/// REQUEST_ERROR を受信した request の失敗を記録し、必要なら再発行する
async fn handle_request_error_received(
    state: &mut PipelineState,
    request_id: u64,
    error_code: u64,
    retry_interval: u64,
    reason: shiguredo_moqt::message::ReasonPhrase,
    error_details: shiguredo_moqt::message::ErrorDetails,
) -> Result<bool> {
    let PipelineState {
        fetch_targets,
        fetch_requests,
        tracks_request_id,
        ..
    } = state;
    // 自側が送った request が peer に拒否された
    // (draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR))。映像のメディア
    // FETCH の拒否なら応答 stream は届かないため、対応表から外す。
    // 対応表には catalog の購読 (`FetchTarget::Catalog`) の Request ID も
    // 入るため、値で映像 FETCH かを判定する。それ以外 (映像 SUBSCRIBE への
    // REQUEST_UPDATE の失敗など) はログに残すだけで、対応表を変えない。
    // この example はリダイレクトに追随せず、再試行もしない
    let video_fetch = {
        let mut targets = lock_fetch_targets(fetch_targets);
        if matches!(targets.get(&request_id), Some(FetchTarget::Video)) {
            targets.remove(&request_id);
            true
        } else {
            false
        }
    };
    if video_fetch {
        fetch_requests.remove(&request_id);
    }
    // SUBSCRIBE_TRACKS が拒否された場合は、以後に同じ
    // SUBSCRIBE_TRACKS_ID を持つ PUBLISH を受理しないよう対応を外す
    if *tracks_request_id == Some(request_id) {
        *tracks_request_id = None;
    }
    tracing::warn!(
        "Received REQUEST_ERROR: request_id={request_id}, \
                                 video_fetch={video_fetch}, error_code={error_code:#x}, \
                                 retry_interval={retry_interval}, reason={}, redirect={}",
        reason.as_str(),
        error_details.redirect().is_some(),
    );
    Ok(false)
}

/// 自側から終了コード付きでセッションを閉じる
async fn handle_close_session(state: &mut PipelineState, err: SessionError) -> Result<bool> {
    let PipelineState { .. } = state;
    tracing::warn!("Session closed: {:#x} {}", err.code, err.reason);
    Ok(true)
}

/// peer が transport 層でセッションを終了したことを記録する
async fn handle_peer_closed(state: &mut PipelineState, err: SessionError) -> Result<bool> {
    let PipelineState { .. } = state;
    // peer 起点の終了。peer の transport は既に閉じているため
    // 終了コードを送り返さず、終了理由を記録して後始末へ進む
    tracing::warn!("Session closed by peer: {:#x} {}", err.code, err.reason);
    Ok(true)
}

/// RESET_STREAM を受信した data stream の状態を更新する
async fn handle_reset_data_stream(
    state: &mut PipelineState,
    stream_id: DataStreamId,
    error_code: u64,
) -> Result<bool> {
    let PipelineState { .. } = state;
    // subscriber は outgoing data stream (subgroup / fill fetch) を
    // 開かないため、reset すべき stream を持たない。届いた場合は
    // 観測できるようにログだけ残す (draft-ietf-moq-transport-23
    // §5.2 (Delivery Timeouts and Data Reliability))。
    tracing::debug!(
        "Ignoring ResetDataStream for a stream this example does not own: \
                                 stream_id={}, error_code={:#x}",
        stream_id.0,
        error_code
    );
    Ok(false)
}

/// peer から届いた要求 (SUBSCRIBE / FETCH など) へ応答する
async fn handle_incoming_request(
    state: &mut PipelineState,
    request: tokio_moq::moqt_client::IncomingRequest,
) -> Result<bool> {
    // SUBSCRIBE_TRACKS の結果として届いた PUBLISH だけは受理する。
    //
    // draft-ietf-moq-transport-23 §3.6 (Subscribing to Tracks by
    // Prefix) / §9.8 (PUBLISH): publisher は namespace prefix に一致
    // する track を PUBLISH し、購読者は PUBLISH_OK (REQUEST_OK) で
    // 応答する。Track Alias は PUBLISH が運ぶ値をそのまま使う。
    if let ControlMessage::Publish(publish) = &request.message
        && accepts_subscribe_tracks_publish(publish, state.tracks_request_id)
    {
        return accept_subscribe_tracks_publish(state, &request, publish).await;
    }
    // subscriber は上記以外の peer request を処理しない。PUBLISH は
    // 「不要」、それ以外は「未対応」として拒否する。
    let (code, reason) = request_rejection(&request.message);
    tracing::warn!(
        "Rejecting unexpected peer request: request_id={} code={code:#x}",
        request.request_id
    );
    state
        .client
        .send_request_error(request.request_id, code, reason)
        .await?;
    Ok(false)
}

/// SUBSCRIBE_TRACKS の結果として届いた PUBLISH を受理する
///
/// draft-ietf-moq-transport-23 §3.6 (Subscribing to Tracks by Prefix) / §9.8 (PUBLISH):
/// publisher は namespace prefix に一致する track を PUBLISH し、購読者は PUBLISH_OK
/// (REQUEST_OK) で応答する。Track Alias は PUBLISH が運ぶ値をそのまま使う。
async fn accept_subscribe_tracks_publish(
    state: &mut PipelineState,
    request: &tokio_moq::moqt_client::IncomingRequest,
    publish: &Publish,
) -> Result<bool> {
    let PipelineState {
        client,
        data_plane,
        track_map,
        subscribed_tracks,
        ignored_publish_requests,
        session_generation,
        datagram_session_tx,
        ..
    } = state;
    let alias = publish.track_alias;
    let namespace = publish.track_namespace.clone();
    let track_name = publish.track_name.clone();
    let duplicate = is_already_subscribed_publish(publish, subscribed_tracks);
    // 既存の購読と同じ alias が使われると、data stream がどちらの
    // 購読のものか alias だけでは区別できない。同じ track に対する
    // alias の共有は §3.1.3 が許可しているため、既存の再生経路を
    // 壊さないよう、この PUBLISH は受理しない
    let alias_taken = track_map
        .read()
        .expect("track_map lock must not be poisoned")
        .contains_key(&alias);
    if alias_taken {
        tracing::warn!(
            "Rejecting a PUBLISH that reuses an existing track alias: \
                                     request_id={}, namespace={}, track={}, alias={alias}",
            request.request_id,
            serialize_namespace(&namespace),
            serialize_track_name(&track_name),
        );
        client
            .send_request_error(
                request.request_id,
                shiguredo_moqt::error::REQUEST_UNINTERESTED,
                "track alias is already used by another subscription",
            )
            .await?;
        return Ok(false);
    }
    // PUBLISH_OK を送る前に alias を登録する。publisher は
    // PUBLISH_OK の直後に data stream を開きうるため、登録が
    // 遅れると未知 alias として保留されてしまう
    let datagram_map = {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        map.insert(alias, TrackKind::Discard);
        Arc::new(map.clone())
    };
    match client.send_request_ok(request.request_id).await {
        Ok(()) => {
            ignored_publish_requests.insert(request.request_id, alias);
            // datagram 受信タスクの alias 表も差し替える
            let _ = datagram_session_tx.send(DatagramSession {
                handle: client.handle(),
                data_plane: data_plane.clone(),
                track_map: datagram_map,
                generation: *session_generation,
            });
            tracing::info!(
                "Accepted PUBLISH for SUBSCRIBE_TRACKS: request_id={}, \
                                         namespace={}, track={}, alias={alias}, \
                                         duplicate={duplicate}",
                request.request_id,
                serialize_namespace(&namespace),
                serialize_track_name(&track_name),
            );
        }
        Err(e) => {
            // 受理に失敗した PUBLISH の alias を残すと、届いた
            // stream を読み捨てる対象として保持し続けるため、
            // 登録を取り消す
            let datagram_map = {
                let mut map = track_map
                    .write()
                    .expect("track_map lock must not be poisoned");
                map.remove(&alias);
                Arc::new(map.clone())
            };
            let _ = datagram_session_tx.send(DatagramSession {
                handle: client.handle(),
                data_plane: data_plane.clone(),
                track_map: datagram_map,
                generation: *session_generation,
            });
            tracing::warn!(
                "Failed to accept PUBLISH for SUBSCRIBE_TRACKS: \
                                         request_id={}, {e}",
                request.request_id,
            );
        }
    }
    Ok(false)
}

/// peer から届いた REQUEST_UPDATE へ応答する
async fn handle_incoming_request_update(
    state: &mut PipelineState,
    update: tokio_moq::moqt_client::IncomingRequestUpdate,
) -> Result<bool> {
    let PipelineState { client, .. } = state;
    // draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE):
    // 受信側は必ず 1 通の REQUEST_OK / REQUEST_ERROR で応答する MUST。
    // 本 example が受信する更新は、publisher から PUBLISH で確立した
    // 購読に対するものであり (SUBSCRIBE 起点の購読では publisher は
    // REQUEST_UPDATE を送れない)、session 層の検証を通った更新は
    // 購読状態へ反映済みである。
    tracing::info!("Received REQUEST_UPDATE: request_id={}", update.request_id);
    if let Err(e) = client.send_request_ok(update.request_id).await {
        tracing::warn!(
            "Failed to send REQUEST_OK for request {}: {e}",
            update.request_id
        );
    }
    Ok(false)
}

/// SUBSCRIBE_TRACKS で購読を作らなかった track を記録する
async fn handle_publish_skipped_received(
    state: &mut PipelineState,
    request_id: u64,
    track_namespace: TrackNamespace,
    track_name: Vec<u8>,
) -> Result<bool> {
    let PipelineState { .. } = state;
    // draft-ietf-moq-transport-23 §9.18 (PUBLISH_SKIPPED):
    // SUBSCRIBE_TRACKS に一致したが購読を作らなかった track である。
    // 状態は変えず、観測できるようにログだけ残す
    tracing::info!(
        "Received PUBLISH_SKIPPED: request_id={request_id}, \
                                 namespace={}, track={}",
        serialize_namespace(&track_namespace),
        serialize_track_name(&track_name),
    );
    Ok(false)
}

/// `client.next_event` の結果をループの流れへ写す
///
/// transport の終了・MOQT メッセージの書式違反・session の終了依頼を、受信ループを
/// 抜けるか継続するかへ分類する。
async fn apply_client_event_outcome(state: &mut PipelineState, outcome: Result<bool>) -> LoopFlow {
    let PipelineState {
        goaway_received,
        peer_ended,
        client,
        session_terminated,
        fatal_error,
        ..
    } = state;
    match outcome {
        // peer が subscription / session を終了させた
        Ok(true) => {
            // GOAWAY は subscription state に影響しないため peer_ended にしない
            // (cleanup で STOP_SENDING を送り、peer に stream を reset させる)
            if !*goaway_received {
                *peer_ended = true;
            }
            return LoopFlow::Break;
        }
        Ok(false) => {}
        // transport がセッション終了 (§6) や接続クローズを検知した。accept 経路と
        // 同じ正常終了として扱う (`is_transport_session_end`)。
        // session_terminated は立てないため、GOAWAY と `close(0, "")` は送られる
        Err(e) if is_transport_session_end(&e) => {
            tracing::info!("Session closed by transport");
            *peer_ended = true;
            return LoopFlow::Break;
        }
        // MOQT メッセージの encode / decode 失敗。draft-ietf-moq-transport-23 §9
        // (Control Messages) と §9.19.1 (Parameter Scope) は不正なメッセージの受信を
        // 終了コード付きで閉じることを MUST で要求する。decode は codec 層で完結し
        // Session はこの違反を観測できないため、I/O 層である main ループが終了コードを
        // 決めて閉じる
        Err(Error::Moqt(e)) => {
            let code = session_error_code(&e);
            tracing::warn!("Closing session on MOQT message error: {code:#x} {e}");
            close_session(client, SessionError::new(code, e.reason())).await;
            *session_terminated = true;
            // 終了コード付きで閉じた後も `run` の戻り値はエラーとして返す
            // (moq-pub と同じ扱い。閉じた理由を呼び出し側が観測できるようにする)
            *fatal_error = Some(Error::Moqt(e));
            return LoopFlow::Break;
        }
        // peer が bidi request stream を cancel した (§6.4.2.3)。該当 request
        // だけが終端するため、受信と再生は継続する。subscriber は uni data stream を
        // 送らないため、STOP_SENDING を受ける送信経路はこの bidi request stream だけである
        Err(e) if is_peer_stream_reset(&e) => {
            tracing::info!("Request stream was reset by peer; continuing");
        }
        // transport 自体のエラーは後始末 (stream task の join と録画の
        // finalize) を終えてから `run` の戻り値として返す。接続が死んでいるため
        // 終了コード付きの close は送れず、後段の終了依頼の回収も行わない
        // (既知の限界)。
        Err(e) => {
            *fatal_error = Some(e);
            return LoopFlow::Break;
        }
    }
    LoopFlow::Continue
}

async fn handle_client_event(
    state: &mut PipelineState,
    notable: std::result::Result<Option<ClientEvent>, TransportError>,
) -> LoopFlow {
    // 分岐本体を async ブロックに閉じ込め、`?` が `run` を抜けないようにする。
    // `client.next_event()` の結果とピア要求への応答 (`send_request_error`) は
    // どちらも transport I/O を行い、セッション終了後は
    // `TransportError::ConnectionClosed` を返す。`?` を `run` まで通すと
    // `Fatal: session closed` で異常終了し、終了時の後始末 (`close(0, "")` が
    // 送る CONNECT stream の送信側の FIN) に到達しない。
    // `break 'main` はブロックの外に出す (ブロックの中では外側のループを
    // 抜けられない) ため、ブロックは「受信ループを抜けるか」を返す。
    let outcome: Result<bool> = async {
        match notable? {
            Some(ClientEvent::Session(SessionEvent::GoawayReceived {
                new_session_uri,
                timeout,
                on_request_stream,
            })) => handle_goaway_received(state, new_session_uri, timeout, on_request_stream).await,
            Some(ClientEvent::Session(SessionEvent::PublishDoneReceived {
                request_id,
                status_code,
                stream_count,
                ..
            })) => handle_publish_done_received(state, request_id, status_code, stream_count).await,
            Some(ClientEvent::Session(SessionEvent::RequestOkReceived {
                request_id,
                track_properties,
                ..
            })) => handle_request_ok_received(state, request_id, track_properties).await,
            Some(ClientEvent::Session(SessionEvent::FetchOkReceived {
                request_id,
                end_location,
                ..
            })) => handle_fetch_ok_received(state, request_id, end_location).await,
            Some(ClientEvent::Session(SessionEvent::RequestErrorReceived {
                request_id,
                error_code,
                retry_interval,
                reason,
                error_details,
            })) => {
                handle_request_error_received(
                    state,
                    request_id,
                    error_code,
                    retry_interval,
                    reason,
                    error_details,
                )
                .await
            }
            Some(ClientEvent::Session(SessionEvent::RequestTerminated {
                request_id,
                kind,
                reason: TerminationReason::MalformedTrack { reason },
            })) => handle_malformed_track_terminated(state, request_id, kind, reason),
            Some(ClientEvent::Session(SessionEvent::CloseSession(err))) => {
                handle_close_session(state, err).await
            }
            Some(ClientEvent::Session(SessionEvent::PeerClosed(err))) => {
                handle_peer_closed(state, err).await
            }
            Some(ClientEvent::Session(SessionEvent::ResetDataStream {
                stream_id,
                error_code,
                ..
            })) => handle_reset_data_stream(state, stream_id, error_code).await,
            Some(ClientEvent::Request(request)) => handle_incoming_request(state, request).await,
            Some(ClientEvent::RequestUpdate(update)) => {
                handle_incoming_request_update(state, update).await
            }
            Some(ClientEvent::Session(SessionEvent::PublishSkippedReceived {
                request_id,
                track_namespace,
                track_name,
            })) => {
                handle_publish_skipped_received(state, request_id, track_namespace, track_name)
                    .await
            }
            _ => Ok(false),
        }
    }
    .await;
    apply_client_event_outcome(state, outcome).await
}

/// バックグラウンドの session 移行の結果を受けて、移行先へ切り替える
///
/// 移行に成功した場合は、旧 session の購読と stream task を止めて、移行先の session と
/// 再発行済みの要求へ状態を差し替える。
/// 移行先の session へ切り替える前に、request 単位移行の side session を止める
///
/// abort 済みの side session が送信済みのイベントは移行後の状態を壊しうるため、
/// 集約チャネルを作り直して捨てる。
async fn stop_migrated_side_sessions(state: &mut PipelineState) {
    let PipelineState {
        request_migration_tasks,
        request_migration_sessions,
        request_migration_tx,
        request_migration_rx,
        ..
    } = state;
    // request 単位移行の side session をすべて止める。移行先の session は
    // 全 track を張り直すため、同じ track を 2 つの session から受信
    // しないようにする
    let side_session_count = request_migration_tasks.len();
    for handle in request_migration_tasks.drain(..) {
        handle.abort();
        let _ = handle.await;
    }
    request_migration_sessions.clear();
    // abort 済みの side session が送信済みのイベントは、移行後の状態を
    // 壊しうる (古い request id で購読の状態を消すなど)。集約チャネルを
    // 作り直して、これらのイベントを捨てる
    let (new_tx, new_rx) =
        tokio::sync::mpsc::channel::<RequestMigrationEvent>(REQUEST_MIGRATION_EVENT_CHANNEL_SIZE);
    *request_migration_tx = new_tx;
    *request_migration_rx = new_rx;
    if side_session_count > 0 {
        tracing::info!(
            "Stopped the request migration side sessions after a full session migration: count={side_session_count}"
        );
    }
}

/// 旧 session の stream task と、旧 session に紐づく受信状態を捨てる
async fn reset_migrated_stream_state(state: &mut PipelineState) {
    let PipelineState {
        join_set,
        pending_streams,
        pending_subgroups,
        video_decode_order,
        object_mode_video,
        group_switch,
        audio_catch_up,
        ..
    } = state;
    // 旧 session の stream task を止める。abort したあとに回収することで、
    // 切替のあと旧 data_plane しか持たない task が sink へ書かないことを
    // 保証する (§6.6.1 の移行をアプリへ透過にするため)
    join_set.abort_all();
    let drained = tokio::time::timeout(MIGRATION_STREAM_DRAIN_TIMEOUT, async {
        while join_set.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!(
            "Timed out waiting for the old stream tasks to stop; switching the session anyway"
        );
    }
    // 旧 session で受理済みの stream は新しい data_plane では処理できない
    pending_streams.clear();
    // 旧 session の Track Alias で保留中の Subgroup も捨てる。alias は
    // session ごとに払い直されるため、残すと新 session の stream が
    // 保留枠を奪われたうえ、別の track の chunk として解釈されうる
    pending_subgroups.lock().await.reset();
    // 旧 session の復号順と追いつきの状態を捨てる。新 session の live を
    // 古い Group として誤って拒否しないためである
    video_decode_order.lock().await.reset();
    // object モードの並べ替えも捨てる。復号器は同じコーデックを
    // 続けて復号できるため残す
    object_mode_video.reset().await;
    // Group の切り替え gate も初期化する。旧 session の stream task は
    // abort しても await 点でしか止まらず、drain の打ち切り後も動き得る
    // ため、世代を進めて旧い task の begin_stream / end_stream /
    // admit を無視する
    group_switch.reset();
    audio_catch_up
        .lock()
        .expect("audio catch up の lock が poison されていないこと")
        .reset();
}

/// 移行先の購読境界を、旧 session で最後に受信した位置へ更新する
fn advance_migration_boundaries(state: &mut PipelineState) {
    let PipelineState {
        audio_delivery_order,
        video_delivery_order,
        last_received_locations,
        migration_boundary_snapshot,
        ..
    } = state;
    // 音声の購読境界を「旧 session で最後に受信した Location」へ更新する。
    // 移行先の購読はその位置を Location Filter の Absolute Start (0x02) に
    // して張り直すため、境界と同じ位置だけが再送される。移行先の Largest
    // Object を境界にすると、移行中に抜けた音声 (最後の受信位置より後) を
    // 境界以下として捨ててしまう (draft-ietf-moq-transport-23 §9.19.9
    // (LOCATION FILTER Parameter) Table 6。draft 由来の仕様であり将来
    // 変更されうる)
    let audio_boundary = last_received_locations
        .lock()
        .expect("last locations の lock が poison されていないこと")
        .audio;
    audio_delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .reset_for_migration(audio_boundary);
    tracing::info!(
        "Updated the audio subscription boundary for the migrated session: audio_boundary={audio_boundary:?}"
    );
    // 映像の購読境界も更新する。候補は旧 session の stream task を止めた
    // あとに読み直した最後の受信位置である (選び方は
    // select_video_subscription_boundary)
    let video_boundary_candidates = VideoBoundaryCandidates {
        snapshot: migration_boundary_snapshot
            .take()
            .and_then(|locations| locations.video),
        reread: last_received_locations
            .lock()
            .expect("last locations の lock が poison されていないこと")
            .video,
    };
    let video_boundary_candidate = select_video_subscription_boundary(
        ResubscribeRoute::SessionMigration,
        video_boundary_candidates,
    );
    let video_boundary = {
        let mut order = video_delivery_order
            .lock()
            .expect("video delivery order lock is not poisoned");
        order.advance_boundary(video_boundary_candidate);
        order.boundary()
    };
    tracing::info!(
        "Updated the video subscription boundary for the migrated session: candidates={video_boundary_candidates:?}, candidate={video_boundary_candidate:?}, boundary={video_boundary:?}"
    );
}

/// 移行先の alias 表から datagram 受信タスク用の表を作る
fn build_migrated_datagram_map(
    state: &mut PipelineState,
    resubscribed: &Resubscribed,
) -> std::sync::Arc<HashMap<u64, TrackKind>> {
    // alias 表を移行先のものへ差し替える (alias は peer が決めるため変わる)
    let PipelineState { track_map, .. } = state;
    let mut map = track_map
        .write()
        .expect("track_map lock must not be poisoned");
    map.clear();
    if let Some(ref sub) = resubscribed.catalog {
        map.insert(sub.track_alias, TrackKind::Catalog);
    }
    if let Some(ref sub) = resubscribed.video {
        map.insert(sub.track_alias, TrackKind::Video);
    }
    if let Some(ref sub) = resubscribed.audio {
        map.insert(sub.track_alias, TrackKind::Audio);
    }
    std::sync::Arc::new(map.clone())
}

/// 移行先の session へ状態を差し替える
///
/// 旧 session は STOP_SENDING を送ってから別タスクで NO_ERROR で閉じる。
fn switch_to_migrated_session(
    state: &mut PipelineState,
    outcome: MigrationOutcome,
    datagram_map: std::sync::Arc<HashMap<u64, TrackKind>>,
    new_wt_session_state: Option<tokio::sync::watch::Receiver<WtSessionState>>,
) {
    let MigrationOutcome {
        client: new_client,
        recv_acceptor,
        data_plane,
        resubscribed,
        url,
    } = outcome;
    // datagram 受信タスクには、旧 session を閉じる前に新しい handle /
    // data_plane / alias 表を渡す。閉じた後だと旧接続の受信エラーでタスクが
    // 終了してしまう
    advance_session_generation(state, &new_client, &data_plane, &datagram_map);
    // 旧 session は STOP_SENDING を送ってから NO_ERROR で閉じる (§6.6.1 /
    // §9.2)。GOAWAY の Timeout は待たず、main ループを塞がないよう別タスクで
    // 行う
    close_old_after_migration(state, new_client);
    apply_migrated_session_state(
        state,
        url,
        recv_acceptor,
        data_plane,
        resubscribed,
        new_wt_session_state,
    );
}

/// session の世代を進め、datagram 受信タスクへ新しい session を渡す
///
/// 新しい session の世代を進める。Audio Config の検証済み世代と比べることで、移行前の
/// session の遅延 Object が新しい session の検証状態を進めないようにする。
fn advance_session_generation(
    state: &mut PipelineState,
    client: &MoqtClient,
    data_plane: &DataPlaneHandle,
    track_map: &std::sync::Arc<HashMap<u64, TrackKind>>,
) {
    let PipelineState {
        session_generation,
        datagram_session_tx,
        ..
    } = state;
    let new_generation = {
        *session_generation = session_generation.saturating_add(1);
        session_generation
    };
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: std::sync::Arc::clone(track_map),
        generation: *new_generation,
    });
}

/// 旧 session を STOP_SENDING を送ってから別タスクで NO_ERROR で閉じる
///
/// GOAWAY の Timeout は待たず、main ループを塞がないよう別タスクで行う。PUBLISH_DONE で
/// Terminated になった購読と Session が回収済みの購読は STOP_SENDING を送らない
/// (active_requests から外れている)。
fn close_old_after_migration(state: &mut PipelineState, new_client: MoqtClient) {
    let PipelineState {
        task_monitor,
        client,
        active_requests,
        publish_done_pending,
        old_session_closers,
        ..
    } = state;
    let old_request_ids: Vec<u64> = active_requests.iter().copied().collect();
    // 終了待ち entry は Session 入れ替えで request_id がすべて新しくなるため
    // 解消する (張り直した track と旧 request_id のどちらも、移行後の poll で
    // 誤って終了しない)
    publish_done_pending.clear();
    let old_client = std::mem::replace(client, new_client);
    old_session_closers.push(spawn_old_session_close(
        task_monitor,
        old_client,
        old_request_ids,
    ));
}

/// 移行先の session を現在の session として状態へ反映する
///
/// ここから先が移行先への切替である。関連する状態を 1 か所でまとめて差し替え、
/// 旧 session の値と混ざらないようにする。
fn apply_migrated_session_state(
    state: &mut PipelineState,
    new_url: ServerUrl,
    recv_acceptor: transport::StreamAcceptor,
    data_plane: DataPlaneHandle,
    resubscribed: Resubscribed,
    new_wt_session_state: Option<tokio::sync::watch::Receiver<WtSessionState>>,
) {
    let PipelineState {
        url,
        recv_acceptor: current_recv_acceptor,
        data_plane: current_data_plane,
        active_requests,
        migration_pending_tracks,
        fetch_targets,
        fetch_requests,
        video_request_id,
        audio_request_id,
        video_alias,
        audio_alias,
        catalog_request_id,
        catalog_alias,
        wt_session_state_rx,
        ..
    } = state;
    *url = new_url;
    *current_recv_acceptor = recv_acceptor;
    *current_data_plane = data_plane;
    *catalog_request_id = resubscribed.catalog.as_ref().map(|sub| sub.request_id);
    *catalog_alias = resubscribed.catalog.as_ref().map(|sub| sub.track_alias);
    *video_request_id = resubscribed.video.as_ref().map(|sub| sub.request_id);
    *video_alias = resubscribed.video.as_ref().map(|sub| sub.track_alias);
    *audio_request_id = resubscribed.audio.as_ref().map(|sub| sub.request_id);
    *audio_alias = resubscribed.audio.as_ref().map(|sub| sub.track_alias);
    // メディア FETCH の対応表を移行先のものへ差し替える。Request ID は
    // session ごとに払い出されるため、旧 session の表で移行先の FETCH 応答
    // stream を振り分けることはできない
    *fetch_targets = std::sync::Arc::new(std::sync::Mutex::new(resubscribed.fetch_targets));
    *fetch_requests = resubscribed.fetch_requests;
    // 移行先の subscription を active 側に載せ替える
    active_requests.clear();
    if let Some(ref sub) = resubscribed.catalog {
        active_requests.insert(sub.request_id);
    }
    if let Some(ref sub) = resubscribed.video {
        active_requests.insert(sub.request_id);
    }
    if let Some(ref sub) = resubscribed.audio {
        active_requests.insert(sub.request_id);
    }
    // 移行先で張り直した media track は再開したため、移行待ちをクリアする
    // (恒久終了の track は維持する)
    migration_pending_tracks.clear();
    *wt_session_state_rx = new_wt_session_state;
    tracing::info!("Migrated the session to {}", url.authority);
}

/// 移行先の session で SUBSCRIBE_TRACKS を張り直す
async fn resend_subscribe_tracks_on_migrated_session(state: &mut PipelineState) {
    let PipelineState {
        subscribe_tracks,
        client,
        subscribe_tracks_namespace,
        tracks_request_id,
        ignored_publish_requests,
        ..
    } = state;
    // SUBSCRIBE_TRACKS は session 単位の namespace 要求であり、移行先で
    // 張り直す必要がある。PUBLISH 起点の購読と Request ID は旧 session の
    // ものなので破棄する (track_map は上の差し替えで catalog / 映像 / 音声
    // だけになっている)
    ignored_publish_requests.clear();
    *tracks_request_id = None;
    if *subscribe_tracks {
        match client
            .subscribe_tracks(subscribe_tracks_namespace.clone(), MessageParameters::new())
            .await
        {
            Ok(request_id) => {
                *tracks_request_id = Some(request_id);
                tracing::info!(
                    "Re-sent SUBSCRIBE_TRACKS on the migrated session: \
                                         request_id={request_id}"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to re-send SUBSCRIBE_TRACKS on the migrated \
                                         session: {e}"
                );
            }
        }
    }
}

/// 移行に成功した結果を購読状態へ適用する
async fn apply_migrated_session(state: &mut PipelineState, outcome: MigrationOutcome) -> LoopFlow {
    stop_migrated_side_sessions(state).await;
    reset_migrated_stream_state(state).await;
    advance_migration_boundaries(state);
    let datagram_map = build_migrated_datagram_map(state, &outcome.resubscribed);
    let new_wt_session_state = outcome.client.wt_session_state();
    switch_to_migrated_session(state, outcome, datagram_map, new_wt_session_state);
    resend_subscribe_tracks_on_migrated_session(state).await;
    LoopFlow::Continue
}

/// バックグラウンドの session 移行の結果を受けて、移行先へ切り替える
///
/// 移行に成功した場合は受信ループを続け、失敗した場合は終了経路へ進む。
async fn handle_migration_result(
    state: &mut PipelineState,
    result: std::result::Result<MigrationResult, ()>,
) -> LoopFlow {
    {
        let PipelineState {
            migration_in_progress,
            migration_rx,
            migration_task,
            ..
        } = state;
        // バックグラウンドの移行タスクの結果を受ける。成功した場合は
        // ここで 1 か所にまとめて移行先へ切り替える
        *migration_in_progress = false;
        *migration_rx = None;
        *migration_task = None;
    }
    match result {
        Ok(Ok(outcome)) => apply_migrated_session(state, outcome).await,
        Ok(Err(failure)) => {
            // 期限超過・再試行不能なエラーである。旧 session はまだ生きており、
            // GOAWAY は subscription state に影響しないため、購読を STOP_SENDING で
            // 終了してから既存の後始末へ進む
            tracing::warn!("Failed to migrate the session: {failure}");
            LoopFlow::Break
        }
        Err(()) => {
            // 移行タスクが結果を送らずに終了した。移行を続けられないため、
            // 旧 session の終了経路へ進む
            tracing::warn!("The migration task ended without a result");
            LoopFlow::Break
        }
    }
}

/// request 単位移行の side session から届いたイベントを処理する
///
/// 再発行の成功 / 失敗に応じて購読の状態を更新し、side session の終了では同じ URL の slot を
/// 捨てる。
/// side session で request の再発行に成功したときの処理
///
/// side session の進行状態を確立済みへ進め、移行済みの購読を新しい Request ID / alias へ
/// 差し替える。
async fn handle_side_session_migrated(
    state: &mut PipelineState,
    url: String,
    request: MigratedRequest,
    old_request_id: u64,
    new_request_id: u64,
) -> LoopFlow {
    let url_display = side_session_url_display(&url);
    {
        let PipelineState {
            request_migration_sessions,
            ..
        } = state;
        // side session の進行状態を「確立済み」へ進める。同じ URL の次の
        // request はこの session に相乗りする
        if let Some(slot) = request_migration_sessions.get_mut(&url) {
            slot.state = SideSessionState::Established;
        }
    }
    match request {
        MigratedRequest::Subscribe(kind) => {
            let pending_disposition =
                detach_migrated_subscription(state, kind, old_request_id).await;
            apply_migrated_subscription_state(
                state,
                kind,
                &url_display,
                old_request_id,
                new_request_id,
                pending_disposition,
            )
        }
        MigratedRequest::Fetch => {
            handle_migrated_fetch(state, &url_display, old_request_id, new_request_id).await
        }
    }
}

/// 旧 session から移行済みとなった購読を main ループの管理から外す
///
/// 旧 session の request stream を閉じ、旧 alias と request id、FETCH の対応表を外す。
/// 移行の開始から成功までの間に旧 session で PUBLISH_DONE を受けていた場合は、その
/// disposition を返して呼び出し側へ引き継ぐ (track の恒久終了を移行成功で失わないため)。
async fn detach_migrated_subscription(
    state: &mut PipelineState,
    kind: TrackKind,
    old_request_id: u64,
) -> Option<PublishDoneKind> {
    let PipelineState {
        client,
        active_requests,
        publish_done_pending,
        migration_pending_tracks,
        track_map,
        fetch_targets,
        fetch_requests,
        video_request_id,
        audio_request_id,
        video_alias,
        audio_alias,
        catalog_request_id,
        catalog_alias,
        ..
    } = state;
    // 旧 session の request stream を閉じる (§9.2 の "close the
    // old request stream using the appropriate mechanism")。
    // 購読が既に Terminated の場合は状態機械に拒否されるが、
    // 移行自体は成功しているため警告に留める
    if let Err(e) = client.stop_sending(old_request_id).await {
        tracing::warn!(
            "Failed to send STOP_SENDING for the migrated request {old_request_id}: {e}"
        );
    }
    // 旧 alias を外す。以後の Object は side session が配送する
    let old_alias = match kind {
        TrackKind::Catalog => catalog_alias.take(),
        TrackKind::Video => video_alias.take(),
        TrackKind::Audio => audio_alias.take(),
        // 移行は catalog / 映像 / 音声だけを対象とするため
        // 到達しない
        TrackKind::Discard => None,
    };
    {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        if let Some(alias) = old_alias {
            map.remove(&alias);
        }
    }
    // 以後その track は side session が配送するため、main ループの
    // 再発行・期限処理の対象から外す。request id を `None` にすると
    // `goaway_request_kind` の照合対象からも外れる
    match kind {
        TrackKind::Catalog => *catalog_request_id = None,
        TrackKind::Video => *video_request_id = None,
        TrackKind::Audio => *audio_request_id = None,
        TrackKind::Discard => {}
    }
    active_requests.remove(&old_request_id);
    // 移行の開始から成功までの間に旧 session で PUBLISH_DONE を
    // 受けていた場合は disposition を引き継ぐ。track の恒久終了を
    // 移行成功で失わないようにするためである
    let pending_disposition = publish_done_pending
        .remove(&old_request_id)
        .map(|(_, disposition)| disposition);
    migration_pending_tracks.remove(&kind);
    // 旧 session のこの track の FETCH は side session の再発行で
    // 置き換わるため、main ループの対応表から外す
    lock_fetch_targets(fetch_targets).retain(|_, target| Some(*target) != fetch_target_of(kind));
    // 映像の購読を移行すると、それに伴う FETCH も side session が
    // 発行し直す。main ループに残った FETCH の再発行用の指定は
    // 対象を失っているため捨てる
    if kind == TrackKind::Video {
        fetch_requests.clear();
    }
    pending_disposition
}

/// 移行済みの購読を main ループの状態へ反映する
///
/// 旧 session で受けていた PUBLISH_DONE の disposition を反映し、datagram 受信タスクへ
/// 新しい alias 表を渡す。
fn apply_migrated_subscription_state(
    state: &mut PipelineState,
    kind: TrackKind,
    url_display: &str,
    old_request_id: u64,
    new_request_id: u64,
    pending_disposition: Option<PublishDoneKind>,
) -> LoopFlow {
    let PipelineState {
        client,
        data_plane,
        track_map,
        permanently_ended_tracks,
        migration_pending_tracks,
        subscribe_video,
        subscribe_audio,
        session_generation,
        datagram_session_tx,
        peer_ended,
        ..
    } = state;
    match pending_disposition {
        Some(PublishDoneKind::TrackEnded | PublishDoneKind::Error) => {
            tracing::warn!("The {kind:?} track ended permanently during the request migration");
            permanently_ended_tracks.insert(kind);
            if all_media_tracks_ended(
                *subscribe_video,
                *subscribe_audio,
                permanently_ended_tracks,
                migration_pending_tracks,
            ) {
                tracing::info!("All media tracks ended permanently: ending the pipeline");
                *peer_ended = true;
                return LoopFlow::Break;
            }
        }
        Some(PublishDoneKind::GoingAway) | None => {}
    }
    // datagram 受信タスクへ新しい alias 表を渡す。旧 session の
    // 遅延した datagram を移行後の track として配送しないためである
    let datagram_map = Arc::new(
        track_map
            .read()
            .expect("track_map lock must not be poisoned")
            .clone(),
    );
    let _ = datagram_session_tx.send(DatagramSession {
        handle: client.handle(),
        data_plane: data_plane.clone(),
        track_map: datagram_map,
        generation: *session_generation,
    });
    tracing::info!(
        "Migrated the {kind:?} request to the new session: \
                             *url={url_display}, old_request_id={old_request_id}, \
                             new_request_id={new_request_id}"
    );
    LoopFlow::Continue
}

/// 移行済みのメディア FETCH を main ループの管理から外す
///
/// 旧 session の request stream を閉じる。応答は side session が受けるため、main ループの
/// 対応表から外す。
async fn handle_migrated_fetch(
    state: &mut PipelineState,
    url_display: &str,
    old_request_id: u64,
    new_request_id: u64,
) -> LoopFlow {
    let PipelineState {
        client,
        fetch_targets,
        fetch_requests,
        ..
    } = state;
    stop_fetch_request_stream(client, old_request_id).await;
    lock_fetch_targets(fetch_targets).remove(&old_request_id);
    fetch_requests.remove(&old_request_id);
    tracing::info!(
        "Migrated the media FETCH request to the new session: \
                             *url={url_display}, old_request_id={old_request_id}, \
                             new_request_id={new_request_id}"
    );
    LoopFlow::Continue
}

/// side session で request の再発行に失敗したときの処理
async fn handle_side_session_failed(
    state: &mut PipelineState,
    url: String,
    request: MigratedRequest,
    old_request_id: u64,
    reason: String,
) -> LoopFlow {
    let PipelineState {
        client,
        fetch_targets,
        fetch_requests,
        ..
    } = state;
    let url_display = side_session_url_display(&url);
    match request {
        MigratedRequest::Subscribe(kind) => {
            // 期限切れ・接続失敗・再発行失敗である。control GOAWAY の移行
            // 失敗と同じく警告を出し、旧 session の終了経路へ進む
            tracing::warn!(
                "Failed to migrate the {kind:?} request to a new session: \
                                     *url={url_display}, request_id={old_request_id}: {reason}"
            );
            return LoopFlow::Break;
        }
        MigratedRequest::Fetch => {
            // FETCH は欠落した Group を補う補助であり、移行に失敗しても購読は
            // 続く。旧 session の request を終端し、対応表から外す
            tracing::warn!(
                "Failed to migrate the FETCH request to a new session: \
                                     *url={url_display}, request_id={old_request_id}: {reason}"
            );
            stop_fetch_request_stream(client, old_request_id).await;
            lock_fetch_targets(fetch_targets).remove(&old_request_id);
            fetch_requests.remove(&old_request_id);
        }
    }
    LoopFlow::Continue
}

/// side session で観測した session イベントを処理する
async fn handle_side_session_session_event(
    state: &mut PipelineState,
    url: String,
    kind: Option<TrackKind>,
    event: SessionEvent,
) -> LoopFlow {
    let url_display = side_session_url_display(&url);
    match event {
        SessionEvent::PublishDoneReceived {
            request_id,
            status_code,
            stream_count,
            ..
        } => {
            return handle_side_session_publish_done(
                state,
                &url_display,
                kind,
                request_id,
                status_code,
                stream_count,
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
                "Received REQUEST_ERROR on the request migration side session: \
                                     *url={url_display}, kind={kind:?}, request_id={request_id}, \
                                     error_code={error_code:#x}, \
                                     retry_interval={retry_interval}, reason={}",
                reason.as_str(),
            );
        }
        SessionEvent::GoawayReceived {
            new_session_uri,
            timeout,
            on_request_stream,
        } => {
            tracing::warn!(
                "Received GOAWAY on the request migration side session: \
                                     *url={url_display}, timeout={timeout}, \
                                     on_request_stream={on_request_stream:?}, \
                                     new_session_uri_len={}",
                new_session_uri.len(),
            );
        }
        SessionEvent::CloseSession(err) => {
            tracing::warn!(
                "The request migration side session closed: url={url_display}, \
                                     {:#x} {}",
                err.code,
                err.reason,
            );
        }
        SessionEvent::PeerClosed(err) => {
            tracing::warn!(
                "The request migration side session was closed by peer: url={url_display}, \
                                     {:#x} {}",
                err.code,
                err.reason,
            );
        }
        other => {
            tracing::debug!(
                "Ignoring a session event on the request migration side session: \
                                     *url={url_display}, event={other:?}"
            );
        }
    }
    LoopFlow::Continue
}

/// side session の PUBLISH_DONE を処理し、恒久終了の track を状態へ反映する
///
/// 移行済みの購読の終端である。main ループの PUBLISH_DONE と同じ分類でログに残し、
/// 恒久終了だけ状態へ反映する。side session の購読の cleanup は main ループが所有する
/// `MoqtClient` では観測できないため、drain 完了は待たない。
fn handle_side_session_publish_done(
    state: &mut PipelineState,
    url_display: &str,
    kind: Option<TrackKind>,
    request_id: u64,
    status_code: u64,
    stream_count: u64,
) -> LoopFlow {
    let PipelineState {
        permanently_ended_tracks,
        migration_pending_tracks,
        subscribe_video,
        subscribe_audio,
        peer_ended,
        ..
    } = state;
    let disposition = publish_done_kind(normalize_publish_done_code(status_code));
    tracing::info!(
        "Received PUBLISH_DONE on the request migration side session: \
                             *url={url_display}, kind={kind:?}, request_id={request_id}, \
                             status_code={status_code}, \
                             normalized_status_code={}, \
                             stream_count={stream_count}, \
                             disposition={disposition:?}",
        normalize_publish_done_code(status_code),
    );
    match (kind, disposition) {
        (Some(kind), PublishDoneKind::TrackEnded | PublishDoneKind::Error) => {
            permanently_ended_tracks.insert(kind);
            // 全 media track が終了したら pipeline を終える
            // (main ループの tick の終了判定と同じ規則)
            if matches!(kind, TrackKind::Video | TrackKind::Audio)
                && all_media_tracks_ended(
                    *subscribe_video,
                    *subscribe_audio,
                    permanently_ended_tracks,
                    migration_pending_tracks,
                )
            {
                tracing::info!("All media tracks ended permanently: ending the pipeline");
                *peer_ended = true;
                return LoopFlow::Break;
            }
        }
        (Some(kind), PublishDoneKind::GoingAway) => {
            // request stream の GOAWAY は受けるが、side session の
            // 購読をさらに移行する経路は持たない
            tracing::info!(
                "The migrated {kind:?} track is going away on the side session: url={url_display}"
            );
        }
        (None, _) => {
            tracing::warn!(
                "PUBLISH_DONE on the side session does not belong to a migrated subscription: url={url_display}, request_id={request_id}"
            );
        }
    }
    LoopFlow::Continue
}

/// side session のタスクが終了したときの処理
///
/// 同じ URL で作り直した side session の slot を誤って捨てないよう世代を照合する。
async fn handle_side_session_ended(
    state: &mut PipelineState,
    url: String,
    generation: u64,
    reason: String,
) -> LoopFlow {
    let PipelineState {
        request_migration_sessions,
        ..
    } = state;
    let url_display = side_session_url_display(&url);
    // 同じ URL で作り直した side session の slot を消さないよう、
    // 世代が一致する場合だけ slot を捨てる
    let same_session = request_migration_sessions
        .get(&url)
        .is_some_and(|slot| slot.generation == generation);
    if same_session {
        request_migration_sessions.remove(&url);
    }
    // 移行済みの track は配送されなくなるが、他の track の受信は続ける
    tracing::warn!(
        "The request migration side session ended: url={url_display}, \
                             generation={generation}, same_session={same_session}: {reason}"
    );
    LoopFlow::Continue
}

async fn handle_side_session_event(
    state: &mut PipelineState,
    event: RequestMigrationEvent,
) -> LoopFlow {
    match event {
        RequestMigrationEvent::Migrated {
            url,
            request,
            old_request_id,
            new_request_id,
        } => {
            handle_side_session_migrated(state, url, request, old_request_id, new_request_id).await
        }
        RequestMigrationEvent::Failed {
            url,
            request,
            old_request_id,
            reason,
        } => handle_side_session_failed(state, url, request, old_request_id, reason).await,
        RequestMigrationEvent::SessionEvent { url, kind, event } => {
            handle_side_session_session_event(state, url, kind, event).await
        }
        RequestMigrationEvent::Ended {
            url,
            generation,
            reason,
        } => handle_side_session_ended(state, url, generation, reason).await,
    }
}

/// WebTransport の drain / close の状態変化を処理する
///
/// drain を観測したら session 移行を開始する。QUIC 直接接続と QMux では
/// `wt_session_state_rx` が `None` になり、この関数は呼ばれない。
fn handle_webtransport_state_change(
    pipeline: &mut PipelineState,
    changed: std::result::Result<(), ()>,
) -> LoopFlow {
    if changed.is_err() {
        // 送信側 (セッションを所有するタスク) が消えた。以後の changed() は
        // 即座に Err を返して空回りするため、分岐を無効化する
        tracing::debug!(
            "The WebTransport session state watch is closed; drain detection is disabled"
        );
        pipeline.wt_session_state_rx = None;
        return LoopFlow::Continue;
    }
    let Some(state) = pipeline
        .wt_session_state_rx
        .as_mut()
        .map(|rx| *rx.borrow_and_update())
    else {
        // QUIC 直接接続と QMux では drain の通知が無い
        return LoopFlow::Continue;
    };
    match state {
        WtSessionState::Draining => start_transport_drain_migration(pipeline),
        // 終了の通知は通常の終了経路 (accept の終了 / next_event のエラー) に
        // 任せる
        WtSessionState::ClosedByPeer
        | WtSessionState::ClosedLocally
        | WtSessionState::ConnectionFailed => {
            tracing::debug!(
                "Observed the WebTransport session state {state:?}; the normal termination path handles it"
            );
        }
        WtSessionState::Active => {}
    }
    LoopFlow::Continue
}

/// 現在の session を移行先として、バックグラウンドの session 移行を開始する
///
/// drain だけが届いた場合は GOAWAY がまだ届いていないため、Timeout 0 (ローカルの既定値) を
/// 使う。既に移行中か、短期間に移行しすぎている場合は移行を始めない。
fn start_transport_drain_migration(state: &mut PipelineState) {
    let PipelineState {
        url,
        transport,
        cert,
        insecure,
        multipath,
        task_monitor,
        publish_done_pending,
        permanently_ended_tracks,
        resubscribe_plan,
        last_received_locations,
        migration_rx,
        migration_in_progress,
        migration_task,
        migration_boundary_snapshot,
        migration_limiter,
        ..
    } = state;
    match begin_migration(*migration_in_progress, migration_limiter, Instant::now()) {
        MigrationStart::AlreadyInProgress => {
            tracing::debug!("Ignoring a transport drain while a migration is in progress");
        }
        MigrationStart::RateLimited => {
            // drain は session の利用を禁じない (MAY continue)
            // ため、移行を始めずに GOAWAY か通常の終了を待つ
            tracing::warn!(
                "Refusing to migrate on transport drain: too many migrations within {:?}",
                MIGRATION_LIMIT_WINDOW,
            );
        }
        MigrationStart::Start => {
            let deadline = MigrationDeadline::after_goaway(Instant::now(), 0);
            let last_locations = *last_received_locations
                .lock()
                .expect("last locations の lock が poison されていないこと");
            let request = MigrationRequest {
                url: url.clone(),
                transport: *transport,
                cert: cert.clone(),
                insecure: *insecure,
                multipath: multipath.clone(),
                plan: {
                    let (plan, resolve_as_ended) = plan_for_migration(
                        resubscribe_plan,
                        permanently_ended_tracks,
                        publish_done_pending,
                    );
                    for (request_id, kind) in resolve_as_ended {
                        // 移行開始時点で恒久終了扱いに切り替える
                        // (cleanup 完了を待たずに plan から外す)
                        publish_done_pending.remove(&request_id);
                        permanently_ended_tracks.insert(kind);
                    }
                    plan
                },
                last_locations,
                deadline,
            };
            *migration_boundary_snapshot = Some(last_locations);
            let (task, receiver) = spawn_migration(task_monitor, request);
            *migration_task = Some(task);
            *migration_rx = Some(receiver);
            *migration_in_progress = true;
            tracing::info!(
                "Started a background migration on transport drain: local_default={}, last_locations={:?}",
                deadline.uses_local_default(),
                last_locations,
            );
        }
    }
}

/// 自側からセッションを終了コード付きで閉じる
///
/// 書式違反を検出した stream task からの依頼を受けて呼ばれる。
async fn handle_session_termination(
    state: &mut PipelineState,
    termination: SessionError,
) -> LoopFlow {
    let PipelineState {
        client,
        session_terminated,
        ..
    } = state;
    // 自側から終了コード付きで閉じる
    close_session(client, termination).await;
    *session_terminated = true;
    LoopFlow::Break
}

/// 100 ms 周期の tick で session の時計と統計を進める
///
/// 停滞の切り分け用の診断ログ、購読の終端待ちの解消、映像の受信位置の後退の検出、
/// datagram 受信タスクへの session の差し替え通知をまとめて行う。
/// 100 ms 周期の tick で session の時計と統計を進める
///
/// 停滞の切り分け用の診断ログ、配送の累計ログ、購読の終端待ちの解消、
/// datagram 受信タスクへの session の差し替え通知を行う。
fn handle_tick(state: &mut PipelineState) -> LoopFlow {
    let now_ms = Instant::now().duration_since(state.start).as_millis() as u64;
    state.client.tick_now();
    // 停滞の切り分け用の任意診断。MOQT_STREAM_DIAG=1 のときだけ出す。
    // 100ms ごとに、stream 枠の残数・映像の表示待ち・受信済み object 数を
    // 記録し、どこで止まったかを後から追えるようにする。
    if stream_diag_enabled() {
        let free_slots =
            MAX_CONCURRENT_STREAMS.saturating_sub(state.stream_slots.available_permits());
        tracing::info!(
            "STREAMDIAG t={}ms total_streams={} free_slots={} display_backlog={} active_tasks={}",
            now_ms,
            state.total_streams,
            free_slots,
            state.display_backlog.load(Ordering::Relaxed),
            state.join_set.len(),
        );
    }
    // 音声の配送で落とした Object の累計が、前回のログから増えていれば出す。
    // 1 件ごとの debug ログは既定の RUST_LOG で消えるため、原因の切り分けには
    // 増えたときだけ info で出す
    let counters = state
        .audio_delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .counters();
    log_audio_delivery_counters(&mut state.logged_audio_delivery_counters, counters);
    // 映像の購読境界以下として落とした Object の累計も、増えていれば出す
    let video_before_boundary = state
        .video_delivery_order
        .lock()
        .expect("video delivery order lock is not poisoned")
        .before_boundary_objects();
    log_video_boundary_counter(
        &mut state.logged_video_boundary_objects,
        video_before_boundary,
    );
    if resolve_publish_done_pending(state) {
        return LoopFlow::Break;
    }
    remove_ended_discard_subscriptions(state);
    LoopFlow::Continue
}

/// PUBLISH_DONE で終端待ちになった購読の cleanup 状態を確認し、終了できる track を閉じる
fn resolve_publish_done_pending(state: &mut PipelineState) -> bool {
    // PUBLISH_DONE で Terminated になった購読の cleanup 状態を 100 ms tick で
    // 観測する。`Some(true)` (drain timer 満了または Stream Count 超過かつ open
    // stream 0) または `None` (Session が回収済み) になった時点で track を終了させる
    let ready_to_end: Vec<(u64, TrackKind, PublishDoneKind)> = {
        let PipelineState {
            client,
            publish_done_pending,
            ..
        } = state;
        let mut ready_to_end: Vec<(u64, TrackKind, PublishDoneKind)> = Vec::new();
        for (request_id, (kind, disposition)) in publish_done_pending.iter() {
            match client.subscription_cleanup_ready(*request_id) {
                Some(true) | None => {
                    ready_to_end.push((*request_id, *kind, *disposition));
                }
                Some(false) => {
                    // drain 中。late-arriving object を受信経路で処理して待つ
                }
            }
        }
        ready_to_end
    };
    for (request_id, kind, disposition) in ready_to_end {
        if finish_pending_subscription(state, request_id, kind, disposition) {
            return true;
        }
    }
    false
}

/// cleanup の完了した購読を 1 つ終了させ、pipeline を終えるべきか返す
fn finish_pending_subscription(
    state: &mut PipelineState,
    request_id: u64,
    kind: TrackKind,
    disposition: PublishDoneKind,
) -> bool {
    detach_ended_subscription(state, request_id, kind);
    record_ended_track(state, request_id, kind, disposition, "PUBLISH_DONE")
}

/// cleanup の完了した購読を track_map と datagram 受信タスクの alias 表から外す
fn detach_ended_subscription(state: &mut PipelineState, request_id: u64, kind: TrackKind) {
    let PipelineState {
        client,
        data_plane,
        publish_done_pending,
        track_map,
        fetch_targets,
        video_alias,
        audio_alias,
        ignored_publish_requests,
        catalog_alias,
        session_generation,
        datagram_session_tx,
        ..
    } = state;
    publish_done_pending.remove(&request_id);
    let alias = match kind {
        TrackKind::Catalog => *catalog_alias,
        TrackKind::Video => *video_alias,
        TrackKind::Audio => *audio_alias,
        TrackKind::Discard => ignored_publish_requests.get(&request_id).copied(),
    };
    // track_map と datagram 受信タスクの alias 表の両方から該当 alias を
    // 除去する。catalog は fill fetch stream が Request ID で振り分けられる
    // ため `fetch_targets` からも除去する
    {
        let mut map = track_map
            .write()
            .expect("track_map lock must not be poisoned");
        if let Some(alias) = alias {
            map.remove(&alias);
        }
        let map_for_datagram = map.clone();
        let _ = datagram_session_tx.send(DatagramSession {
            handle: client.handle(),
            data_plane: data_plane.clone(),
            track_map: Arc::new(map_for_datagram),
            generation: *session_generation,
        });
    }
    match kind {
        TrackKind::Catalog => {
            // fill fetch stream は Request ID で振り分けられるため、
            // 対応表から外す
            lock_fetch_targets(fetch_targets).remove(&request_id);
        }
        TrackKind::Video | TrackKind::Audio => {}
        TrackKind::Discard => {
            // 映像・音声の終了判定には使わない。後続の PUBLISH_DONE を
            // 別の購読として扱わないよう、対応表から外す
            ignored_publish_requests.remove(&request_id);
        }
    }
}

/// 終了した購読を track 種別ごとに状態へ反映し、pipeline を終えるべきか返す
///
/// `cause` はログに出す終了理由 (`PUBLISH_DONE` / `malformed track`) である。終了理由に
/// よらず、`TrackEnded` / `Error` は恒久終了、`GoingAway` は移行待ちとして扱う。
fn record_ended_track(
    state: &mut PipelineState,
    request_id: u64,
    kind: TrackKind,
    disposition: PublishDoneKind,
    cause: &'static str,
) -> bool {
    let PipelineState {
        permanently_ended_tracks,
        migration_pending_tracks,
        subscribe_video,
        subscribe_audio,
        peer_ended,
        ..
    } = state;
    match kind {
        TrackKind::Catalog => {
            // catalog も恒久終了の状態機械に乗せる (`TrackEnded` / `Error`
            // は恒久終了として記録し、移行先で購読し直さない。最後の
            // `catalog_state` を使う)。`GoingAway` は移行待ちとして
            // `migration_pending_tracks` に登録する (後着の request stream
            // GOAWAY で tick で解消済みの Terminated 済み購読へ STOP_SENDING
            // を送らないための記録。再発行成功時と session 移行成功時に集合から
            // 外れる。全 media 終了の判定は video / audio のみを見るため
            // catalog の登録は media の終了判定に影響しない)
            match disposition {
                PublishDoneKind::TrackEnded | PublishDoneKind::Error => {
                    permanently_ended_tracks.insert(kind);
                }
                PublishDoneKind::GoingAway => {
                    migration_pending_tracks.insert(kind);
                }
            }
            tracing::info!(
                "Catalog subscription ended by {cause} (disposition={:?}, request_id={request_id})",
                disposition,
            );
        }
        TrackKind::Video | TrackKind::Audio => match disposition {
            PublishDoneKind::TrackEnded | PublishDoneKind::Error => {
                permanently_ended_tracks.insert(kind);
                tracing::info!(
                    "Track ended permanently by {cause}: kind={kind:?}, \
                                 request_id={request_id}"
                );
            }
            PublishDoneKind::GoingAway => {
                migration_pending_tracks.insert(kind);
                tracing::info!(
                    "Track pending migration by {cause}: kind={kind:?}, \
                                 request_id={request_id}"
                );
            }
        },
        TrackKind::Discard => {
            tracing::info!(
                "PUBLISH-originated subscription ended: \
                             request_id={request_id}, disposition={disposition:?}"
            );
        }
    }
    // 全 media track が恒久的に終了し、移行待ちも無ければ pipeline を終える
    if matches!(kind, TrackKind::Video | TrackKind::Audio)
        && all_media_tracks_ended(
            *subscribe_video,
            *subscribe_audio,
            permanently_ended_tracks,
            migration_pending_tracks,
        )
    {
        tracing::info!("All media tracks ended permanently: ending the pipeline");
        *peer_ended = true;
        return true;
    }
    false
}

/// 終端した SUBSCRIBE_TRACKS 由来の購読の alias を track_map から外す
fn remove_ended_discard_subscriptions(state: &mut PipelineState) {
    let PipelineState {
        client,
        data_plane,
        publish_done_pending,
        track_map,
        ignored_publish_requests,
        session_generation,
        datagram_session_tx,
        ..
    } = state;
    // SUBSCRIBE_TRACKS 由来の購読は PUBLISH_DONE だけでなく、publisher による
    // request stream の reset でも終端しうる。PUBLISH_DONE の drain 待ちに載って
    // いるものは上のループが扱うため、それ以外で Session の回収が済んだ購読の
    // alias を track_map から外す
    let ended_discard: Vec<u64> = ignored_publish_requests
        .iter()
        .filter(|(request_id, _)| !publish_done_pending.contains_key(request_id))
        .filter(|(request_id, _)| {
            matches!(
                client.subscription_cleanup_ready(**request_id),
                Some(true) | None
            )
        })
        .map(|(request_id, _)| *request_id)
        .collect();
    if !ended_discard.is_empty() {
        let datagram_map = {
            let mut map = track_map
                .write()
                .expect("track_map lock must not be poisoned");
            for request_id in &ended_discard {
                if let Some(alias) = ignored_publish_requests.remove(request_id) {
                    map.remove(&alias);
                }
            }
            Arc::new(map.clone())
        };
        let _ = datagram_session_tx.send(DatagramSession {
            handle: client.handle(),
            data_plane: data_plane.clone(),
            track_map: datagram_map,
            generation: *session_generation,
        });
        tracing::info!(
            "Removed the ended PUBLISH-originated subscriptions: request_ids={ended_discard:?}"
        );
    }
}

/// 受信ループを抜けた後に、移行タスクと stream task を止め、セッションと録画を閉じる
///
/// どの終了経路からも録画の finalize に到達できるよう、stream task の join には上限を設ける。
async fn finish_pipeline(mut state: PipelineState) -> Result<()> {
    abort_background_tasks(&mut state).await;
    stop_subscriptions(&mut state).await;
    join_stream_tasks(&mut state).await;
    close_session_and_finalize(&mut state).await
}

/// 進行中の移行タスクと side session、旧 session の終了タスクを打ち切る
///
/// 確立済みの移行先 session は `MoqtClient` の drop で transport が閉じる。ここでの打ち切りは
/// 異常ではない (run 自体の終了が先に決まった)。
async fn abort_background_tasks(state: &mut PipelineState) {
    let PipelineState {
        migration_task,
        old_session_closers,
        request_migration_sessions,
        request_migration_tasks,
        ..
    } = state;

    // 進行中の移行タスクを打ち切る。確立済みの移行先 session は `MoqtClient` の drop で
    // transport が閉じる。ここでの打ち切りは異常ではない (run 自体の終了が先に決まった)
    if let Some(handle) = migration_task.take() {
        handle.abort();
        let _ = handle.await;
        tracing::debug!("Aborted the in-flight migration task");
    }
    // request 単位移行の side session もすべて打ち切る。各 side session の `MoqtClient` は
    // タスクの終了で drop され、transport が閉じる
    let side_session_count = request_migration_tasks.len();
    for handle in request_migration_tasks.drain(..) {
        handle.abort();
        let _ = handle.await;
    }
    request_migration_sessions.clear();
    if side_session_count > 0 {
        tracing::debug!(
            "Aborted the in-flight request migration side sessions: count={side_session_count}"
        );
    }
    // 旧 session の終了タスクは best-effort である。run の終了を待たせないよう打ち切る
    // (旧 session の transport は `MoqtClient` の drop で閉じる)
    for handle in old_session_closers.drain(..) {
        handle.abort();
    }
}

/// 受信中の購読へ STOP_SENDING を送り、終了待ちの購読を整理する
///
/// peer が購読を終了させた場合は送信先が既に Terminated であり、STOP_SENDING は state machine に
/// 拒否されるため送らない。stream task の join より先に送るのは、受信待ちの live stream で
/// join が終わらないことを防ぐためである。
async fn stop_subscriptions(state: &mut PipelineState) {
    let PipelineState {
        client,
        active_requests,
        video_request_id,
        audio_request_id,
        catalog_request_id,
        termination_rx,
        peer_ended,
        session_terminated,
        fatal_error,
        ..
    } = state;
    // select! で別の終了要因 (accept の終了 / GOAWAY / PUBLISH_DONE / peer の close /
    // shutdown など) が先に成立していても、既に届いている終了依頼があればそのコードで閉じる
    // (draft-ietf-moq-transport-23 §8.3 の MUST を終了コード 0x0 で上書きしない)。
    if fatal_error.is_none()
        && !*session_terminated
        && let Ok(termination) = termination_rx.try_recv()
    {
        close_session(client, termination).await;
        *session_terminated = true;
    }

    // transport 自体のエラーで抜けた場合は接続が死んでいるため、GOAWAY / 正常 close は送らない
    // peer が subscription を終了させた場合は送信先の購読が既に Terminated であり、
    // STOP_SENDING は state machine に拒否される (draft-ietf-moq-transport-23 §3.1
    // (Subscriptions) は Pending / Established のみ STOP_SENDING を認める)。
    // stream task の join より先に送るのは、受信待ちの live stream で join が終わらない
    // ことを防ぐためである。
    // transport 自体のエラーで抜けた場合も接続が生存している可能性があるため、
    // 接続死活の判定と独立に best-effort で送る。
    // GOAWAY 起因の停止に GOING_AWAY (§12.5) ではなく CANCELLED を使うのは、
    // tokio-moq の stop_sending API がコードを指定できないためである。
    if should_stop_sending(*peer_ended, *session_terminated) {
        // 対象は「まだ active な購読」だけである ([`stop_sending_targets`] を参照)。PUBLISH
        // DONE で Terminated になった購読と Session が回収済みの購読は拒否されるため、
        // STOP_SENDING 失敗の警告を出さない
        for (kind, rid) in stop_sending_targets(
            *video_request_id,
            *audio_request_id,
            *catalog_request_id,
            active_requests,
        ) {
            if let Err(e) = client.stop_sending(rid).await {
                // `should_stop_sending` のガードにより、ここでは peer_ended / session_terminated は
                // どちらも偽である (peer 起点の終了では送らず、その他の失敗だけがここに来る)
                log_failure(
                    format_args!("Failed to send STOP_SENDING for {kind:?}: {e}"),
                    is_connection_closed(&e),
                );
            }
        }
    }
}

/// stream task の終了を待つ
///
/// peer が STOP_SENDING に従わない場合でも録画の finalize に到達できるよう上限を設ける。
async fn join_stream_tasks(state: &mut PipelineState) {
    let PipelineState {
        join_set,
        fatal_error,
        ..
    } = state;
    // transport 自体のエラーで抜けた場合は、live stream の FIN を待たずにタスクを打ち切る
    if fatal_error.is_some() {
        join_set.abort_all();
    }
    // peer が STOP_SENDING に従わない場合でも録画の finalize に到達できるよう上限を設ける
    let join_deadline = tokio::time::Instant::now() + STREAM_JOIN_TIMEOUT;
    loop {
        match tokio::time::timeout_at(join_deadline, join_set.join_next()).await {
            Ok(Some(Ok(()))) => {}
            // abort による打ち切りは異常ではない
            Ok(Some(Err(e))) if e.is_cancelled() => {}
            Ok(Some(Err(e))) => tracing::warn!("Stream task panicked: {e}"),
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    "Timed out waiting for stream tasks; aborting them to complete shutdown"
                );
                join_set.abort_all();
                break;
            }
        }
    }
}

/// session を正常終了し、datagram 受信タスクと録画を停止する
///
/// 自側で終了コード付きに閉じた場合は、閉じた session へ GOAWAY / 正常 close を送らない。
async fn close_session_and_finalize(state: &mut PipelineState) -> Result<()> {
    let PipelineState {
        client,
        recorder,
        datagram_task,
        peer_ended,
        session_terminated,
        fatal_error,
        total_streams,
        ..
    } = state;
    // transport 自体のエラーで抜けた場合は接続が死んでいるため、GOAWAY / 正常 close は送らない
    let session_alive = fatal_error.is_none();
    // 自側で終了コード付きに閉じた場合は、閉じた session へ GOAWAY / 正常 close を送らない
    if session_alive && should_close_gracefully(*session_terminated) {
        if let Err(e) = client.send_goaway(Vec::new(), 5000).await {
            // `should_close_gracefully` のガードにより session_terminated はここでは偽である
            log_failure(
                format_args!("Failed to send GOAWAY: {e}"),
                *peer_ended || is_connection_closed(&e),
            );
        }

        if let Err(e) = client.close(0, "").await {
            log_failure(
                format_args!("Failed to close session gracefully: {e}"),
                *peer_ended || is_connection_closed(&e),
            );
        }
    }

    // datagram 受信タスクを止める。このタスクはデコード済み音声フレームの送信側を保持して
    // いるため、残したままだとプレイヤーが「音声チャネルの切断」を観測できず、終了できない
    // (接続は既に閉じており、datagram の受信を続ける意味も無い)。
    datagram_task.abort();
    let _ = datagram_task.await;

    // 録画を finalize してライタースレッドの終了を待つ。ここまでで stream task はすべて
    // 終了している
    if let Some(recorder) = recorder.take()
        && let Err(e) = recorder.finish()
    {
        tracing::error!("Failed to finalize MP4 recording: {e}");
        if fatal_error.is_none() {
            *fatal_error = Some(e);
        }
    }

    if let Some(e) = fatal_error.take() {
        return Err(e);
    }

    tracing::info!("Pipeline stopped: {total_streams} streams received");
    Ok(())
}

async fn run_data_stream_loop(mut state: PipelineState) -> Result<()> {
    'main: loop {
        spawn_pending_streams(&mut state);

        // 水が多すぎるときは accept を止める。select! の分岐に入らなければ
        // 接続が stream を保持する
        let accepting = state.pending_streams.len() < MAX_CONCURRENT_STREAMS * 4;

        tokio::select! {
            result = state.recv_acceptor.accept_recv_stream(), if accepting => {
                if matches!(
                    handle_accepted_stream(&mut state, result),
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            Some(object) = state.catalog_rx.recv() => {
                handle_catalog_object(&mut state, object);
            }
            notable = state.client.next_event() => {
                if matches!(
                    handle_client_event(&mut state, notable).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            result = async {
                // 移行の結果は oneshot で届く。移行していないときは発火しない
                match state.migration_rx.as_mut() {
                    Some(rx) => rx.await.map_err(|_| ()),
                    None => std::future::pending().await,
                }
            }, if state.migration_in_progress => {
                if matches!(
                    handle_migration_result(&mut state, result).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            Some(event) = state.request_migration_rx.recv() => {
                if matches!(
                    handle_side_session_event(&mut state, event).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            changed = async {
                // WebTransport の drain (WT_DRAIN_SESSION / HTTP/3 GOAWAY) を観測する
                // (draft-ietf-webtrans-http3-16 §4.7 / draft-ietf-webtrans-http2-16 §6.13)。
                // draft 由来の仕様であり将来変更されうる。QUIC 直接接続と QMux では
                // `wt_session_state_rx` が `None` になり、この分岐は発火しない
                match state.wt_session_state_rx.as_mut() {
                    Some(rx) => rx.changed().await.map_err(|_| ()),
                    None => std::future::pending().await,
                }
            } => {
                if matches!(
                    handle_webtransport_state_change(&mut state, changed),
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            Some(termination) = state.termination_rx.recv() => {
                if matches!(
                    handle_session_termination(&mut state, termination).await,
                    LoopFlow::Break
                ) {
                    break 'main;
                }
            }
            _ = state.tick_interval.tick() => {
                if matches!(handle_tick(&mut state), LoopFlow::Break) {
                    break 'main;
                }
            }
            _ = state.shutdown_monitor.recv() => {
                tracing::info!("Shutdown signal received");
                break 'main;
            }
            _ = &mut state.player_stop => {
                // プレイヤーの終了 (ウィンドウを閉じた等) でも録画を finalize するため、
                // pipeline を止めて run の後始末 (Recorder の join) へ進む
                tracing::info!("Player stopped, stopping pipeline");
                break 'main;
            }
        }
    }

    finish_pipeline(state).await
}

/// transport がセッション終了 (WebTransport の CONNECT stream の close / WT_CLOSE_SESSION) や
/// 接続クローズを検知したことを表すエラーか
///
/// セッション終了は異常ではなく期待される終了である。`client.next_event()` の中の要求応答
/// (`send_request_error` / `send_request_ok`) も transport I/O を行い、セッション終了後は
/// `TransportError::ConnectionClosed` を返すため、`?` で `run` まで通すと
/// `Fatal: session closed` で異常終了し、終了時の後始末に到達しない。WebTransport で
/// §6 が求めるのは `close(0, "")` が送る CONNECT stream の FIN であり、終了検知後の GOAWAY は
/// 失敗しうる (warn ログになる)。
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

/// transport エラーがセッション終了 (接続クローズ) を表すかどうか
///
/// MoqtClient の API は `Error` ではなく `TransportError` を直接返すものがある。
/// セッション終了の判別は `Error::ConnectionClosed` と同じ variant で行う。
fn is_connection_closed(error: &TransportError) -> bool {
    matches!(error, TransportError::ConnectionClosed)
}

/// セッション終了に伴う失敗を `info!`、それ以外を `warn!` で出す
///
/// WebTransport のセッション終了 (draft-ietf-webtrans-http3-16 §6) は異常ではないため、
/// 終了に伴う失敗を warn として出すとログから実際の異常を区別できない。受信ループの
/// accept / datagram 経路と同じ扱いに揃える。`expected` はセッション終了に伴う失敗かどうかで、
/// 後始末では `close` の送信失敗が接続クローズ以外に畳まれる経路もあるため、呼び出し側が
/// 「セッション終了を観測して後始末に入った」ことも含めて渡す。
fn log_failure(message: std::fmt::Arguments<'_>, expected: bool) {
    if expected {
        tracing::info!("{message}");
    } else {
        tracing::warn!("{message}");
    }
}

/// 受信 data stream から次のチャンクを読む
///
/// Session が STOP_SENDING を指示した場合 (open な subgroup stream の DATA_STREAM_TIMEOUT、
/// subscriber 役 subscription への REQUEST_ERROR 送信 (§9.8 (PUBLISH))、購読状態の削除
/// (§9.9 (PUBLISH_DONE))) は、受信半に STOP_SENDING を送出して読み取りを打ち切る
/// (`SessionEvent::StopSendingDataStream` の doc と
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) を参照)。
/// セッションは閉じないため、購読と他の stream の受信は継続する。
/// 登録済み data stream の受信結果
enum RegisteredStreamData {
    /// データチャンク
    Data(Bytes),
    /// FIN / RESET_STREAM による終端
    End(RequestStreamEnd),
    /// Session が STOP_SENDING を指示した (timeout / 購読削除など)
    StoppedBySession,
}

/// 登録済み data stream から次のデータまたは終端種別を受け取る
///
/// 終端種別を呼び出し側へ返すのは、FIN の途中終了だけを mid-object FIN として報告し、
/// RESET_STREAM (§11.3.2 の正常経路) と STOP_SENDING 指示を区別するためである。
async fn receive_registered_stream_data_outcome(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<RegisteredStreamData> {
    tokio::select! {
        biased;
        error_code = data_plane.wait_data_stream_stop_sending(stream_id) => {
            // Session 側は破棄対象として会計を閉じている。送出に失敗しても読み取りは打ち切る
            // (peer は応答の reset を返すか、遅延した FIN で終端する)。
            // 送出の前に指示の登録を破棄し、同じ stream へ STOP_SENDING を二重に送らない
            // (同じ stream を読み直す呼び出し元 (保留 subgroup の保持ループなど) でも再送されない)。
            // 送出は QMux 経路では await を伴うため、この関数を包む timeout で中断されても
            // 登録が残らないようにする (残ると読み直しのたびに再送される)
            data_plane.clear_data_stream_stop_sending(stream_id);
            if let Err(e) = stream.stop_sending(error_code).await {
                tracing::warn!(
                    "Failed to send STOP_SENDING for data stream: \
                     stream_id={}, error_code={error_code:#x} {e}",
                    stream_id.0
                );
            }
            Ok(RegisteredStreamData::StoppedBySession)
        }
        chunk = stream.receive_chunk() => match chunk? {
            transport::RecvChunk::Data(data) => Ok(RegisteredStreamData::Data(data)),
            transport::RecvChunk::End(end) => {
                data_plane.recv_data_stream_closed(stream_id, end)?;
                Ok(RegisteredStreamData::End(end))
            }
        },
    }
}

/// 登録済み data stream から次のデータを受け取る
///
/// 終端種別を必要としない呼び出し元 (header 待ちループなど) 用の従来 API。
async fn receive_registered_stream_data(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<Option<Bytes>> {
    match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await? {
        RegisteredStreamData::Data(data) => Ok(Some(data)),
        RegisteredStreamData::End(_) | RegisteredStreamData::StoppedBySession => Ok(None),
    }
}

/// 保持経路専用の読み出し。`End` を観測しても Session への会計通知を遅らせる
///
/// [`receive_registered_stream_data_outcome`] と同じ select 構造で、`RecvChunk::End` を観測して
/// も `recv_data_stream_closed` を呼ばない。購読の確立前に FIN まで届いた stream は Session 会
/// 計に残ったまま保持され、保持の解除後に decode ループが `End(Fin)` を観測して初めて
/// `recv_data_stream_closed` を 1 度だけ通る。保持の破棄 (abort 経路) では、Session への会計
/// 通知は `abort_subgroup_stream` の `send_data_stream_stop_sending` が行い、
/// `recv_data_stream_closed` は呼ばない。`draft-ietf-moq-transport-23` §3.1.3.1 は未知 alias
/// の stream を "buffer it briefly" することを許す。
async fn receive_pending_hold_stream_outcome(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<RegisteredStreamData> {
    tokio::select! {
        biased;
        error_code = data_plane.wait_data_stream_stop_sending(stream_id) => {
            // Session 側は破棄対象として会計を閉じている。読み出しを打ち切り、
            // 保持経路の破棄 (abort 経路) に任せる。送出の前に指示の登録を破棄し、
            // 同じ stream へ STOP_SENDING を二重に送らない
            data_plane.clear_data_stream_stop_sending(stream_id);
            if let Err(e) = stream.stop_sending(error_code).await {
                tracing::warn!(
                    "Failed to send STOP_SENDING for data stream: \
                     stream_id={}, error_code={error_code:#x} {e}",
                    stream_id.0
                );
            }
            Ok(RegisteredStreamData::StoppedBySession)
        }
        chunk = stream.receive_chunk() => match chunk? {
            transport::RecvChunk::Data(data) => Ok(RegisteredStreamData::Data(data)),
            // draft-ietf-moq-transport-23 §3.1.3.1 の保持経路では、FIN の会計通知
            // (`recv_data_stream_closed`) の時点を保持の解除後に移すため、ここでは呼ばない。
            // 終端種別は呼び出し側で分類する
            transport::RecvChunk::End(end) => Ok(RegisteredStreamData::End(end)),
        },
    }
}

/// [`abort_subgroup_stream`] の読み捨て。Session への会計通知を遅らせる読み出しを使う
///
/// 保持した stream を破棄する経路から呼ばれる。`recv_data_stream_closed` を呼ばないため、
/// FIN / RESET / STOP_SENDING 指示のいずれの終端でも会計は 2 度通知されない
/// (保持が FIN を session に未通知のまま abort した場合、会計は
/// `send_data_stream_stop_sending` で閉じられる)。
async fn drain_registered_stream_quietly(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<()> {
    loop {
        match receive_pending_hold_stream_outcome(stream, data_plane, stream_id).await? {
            RegisteredStreamData::Data(_) => continue,
            RegisteredStreamData::End(_) | RegisteredStreamData::StoppedBySession => {
                return Ok(());
            }
        }
    }
}

/// `PendingNotifyReason::Subscriber` で起きた task の自分の `recv_subgroup_header` 再試行結果
///
/// 検出元 (自分のループ再試行で `Accepted` を観測した task) は再試行を行わないため `None`
/// になる。Session は受理済みの stream への 2 度目の SUBGROUP_HEADER
/// (`draft-ietf-moq-transport-23` §12.2 の `UNEXPECTED_MESSAGE` (0x303)) を拒否するため、
/// 再試行は検出先だけが行う。
enum PendingSubscriberRetry {
    /// 自分の再試行が `Accepted`
    Accepted,
    /// 自分の再試行が `UnknownTrackAlias`
    UnknownTrackAlias,
    /// 自分の再試行が `Discarded`
    Discarded,
    /// 自分の再試行が `FilteredOut`
    FilteredOut,
    /// 自分の再試行がエラーで終わった (エラーメッセージを含む)
    Error(String),
}

/// `Subscriber` で引き取った entry の処理の分類
///
/// 検出元は受理済みのため復帰する。検出先は自分の header の受理を確認してから復帰する
/// (`draft-ietf-moq-transport-23` §3.1 (Subscriptions) の Object 配信前の header 受理前提)。
enum PendingSubscriberAction {
    /// 保持したチャンクを decoder へ戻して処理を続ける
    Resume,
    /// task ローカルで保留を続ける (entry は引き取り済み・削除済みのためバッファに戻せない)
    HoldLocal,
    /// 会計を閉じて破棄する (`abort_subgroup_stream` を呼ぶ)
    AbortDiscard,
    /// 会計を閉じずに破棄する (ループ再試行の `Err` 分岐と同じ扱い)
    DiscardQuietly,
}

/// 検出元フラグと自分の再試行結果から `Subscriber` 引き取りの処理分類を返す
///
/// 検出元 (検出元フラグが true) は、既に自分で `Accepted` を観測して `note_subscriber` を呼んだ
/// task であるため、entry を引き取った時点で自分の stream は session の受理済み状態であり、
/// 常に復帰する。検出先は引取ったあとに自分の再試行結果で処理を続けるか破棄するかを決める。
/// `None` は検出先で再試行が行われなかった場合 (呼び出し誤り) を表すが、安全性のため
/// 検出元と同じ復帰ではなく破棄にする。
fn pending_subscriber_action(
    detected_self: bool,
    retry: Option<&PendingSubscriberRetry>,
) -> PendingSubscriberAction {
    if detected_self {
        return PendingSubscriberAction::Resume;
    }
    match retry {
        Some(PendingSubscriberRetry::Accepted) => PendingSubscriberAction::Resume,
        Some(PendingSubscriberRetry::UnknownTrackAlias) => PendingSubscriberAction::HoldLocal,
        Some(PendingSubscriberRetry::Discarded | PendingSubscriberRetry::FilteredOut) => {
            PendingSubscriberAction::AbortDiscard
        }
        Some(PendingSubscriberRetry::Error(_)) | None => PendingSubscriberAction::DiscardQuietly,
    }
}

/// 保持ループでの終端観測の処理分類
///
/// FIN は保持を継続する (`draft-ietf-moq-transport-23` §3.1.3.1 の保持の目的を FIN 済みの
/// stream でも果たすため)。Session への会計通知は保持の解除後の decode ループで 1 度だけ
/// 行う。RESET_STREAM と Session の STOP_SENDING 指示による終端は、stream の内容が
/// 欠けている可能性があるため既存どおり破棄する (`draft-ietf-moq-transport-23` §11.3.2
/// (Closing Subgroup Streams) は FIN 受信後の RESET の無視を許すが、保持時の判断は
/// 保守的に破棄とする)。
enum PendingHoldEnd {
    /// FIN を観測した。保持を継続し、Session への会計通知は解除後に遅らせる
    KeepHoldingWithFin,
    /// RESET_STREAM / Session の STOP_SENDING 指示。既存の終端分岐どおり abort する
    AbortDiscard,
}

/// 終端種別 (または Session の STOP_SENDING 指示) から保持ループの処理を分類する
///
/// `end` が `None` の場合は Session の STOP_SENDING 指示 (`StoppedBySession`) を表す。
fn pending_hold_end_decision(end: Option<&RequestStreamEnd>) -> PendingHoldEnd {
    match end {
        Some(RequestStreamEnd::Fin) => PendingHoldEnd::KeepHoldingWithFin,
        None | Some(RequestStreamEnd::Reset { .. }) => PendingHoldEnd::AbortDiscard,
    }
}

/// task ローカルで保持するチャンクと期限
///
/// entry は intake の直後に削除されるため、チャンクと期限の管理を task に移す。
/// `already_fin` は intake 時点で FIN を観測済みであることを伝える (保持の解除後に
/// decode ループが session への会計通知を行うため、FIN は遅延する)。
struct LocalPendingHold {
    chunks: Vec<Vec<u8>>,
    deadline_us: i64,
    already_fin: bool,
}

/// FIN 済みの保留と task ローカル保持の周期待ち間隔 (マイクロ秒)
///
/// 保持ループ (`register_subgroup_header`) と task ローカル保持
/// (`continue_pending_subscriber_locally`) の FIN 済み待機の両方で使う。FIN 済みの stream
/// は読み出しをしないため、購読の確立 (`recv_subgroup_header` 再試行) と `note_subscriber`
/// 通知を定周期で観測する。読み出しを停止し、poll 間隔と deadline 判定で待つため busy loop
/// を作らない。
const LOCAL_PENDING_HOLD_POLL_INTERVAL_US: i64 = 10_000;

/// `Subscriber` で起きた task が `UnknownTrackAlias` だった保留を task ローカルで続ける
///
/// entry は intake の直後に削除済みのため、バッファ側からは通知が再び届かない
/// (`take_ready_for` は `None`、`push` は no-op、`expire` による `Timeout` は発火しない)。
/// そのためチャンクと期限を task ローカルで持ち替え、自分の `recv_subgroup_header` の再試行で
/// 確立を待つ。期限 (`deadline_us`) は intake 時点の値を使い、entry の再追加による期限延長は
/// 行わない。
///
/// 継続中は stream を読み続け、チャンクをバッファに積まないで task 内で保持する。このため
/// チャンクは per-session 上限の集計から外れ、per-stream 上限のみ task 側で適用する
/// (超えたときは既存の overflow 分岐と同じ警告を出して破棄する)。読み出しは session の
/// 会計通知を遅らせる `receive_pending_hold_stream_outcome` を使う。読み出しが終端
/// (`End` / `StoppedBySession` 指示) を観測したら、終端種別を task 内で記録して読み出しを
/// 止める。RESET_STREAM と Session の STOP_SENDING 指示による終端は、ストリームの内容が
/// 欠けている可能性があるため既存の終端分岐と同じく破棄する (abort 経路の
/// `send_data_stream_stop_sending` で会計を閉じるため、unknown stream id の警告は出ない)。
/// FIN は保持を継続する (`read_ended_in_fin`)。
/// FIN を観測した保持は、読み出しを止めて自分の再試行で確立を待ち、確立したら保持チャンクを
/// decoder へ戻す (Session への会計通知は decode ループが 1 度だけ行う)。入力時に既に FIN を
/// 観測していた保持を出し入れするため、`LocalPendingHold::already_fin` を引く。期限切れなら
/// 期限分岐と同じく破棄する (会計は `send_data_stream_stop_sending` で閉じる)。
///
/// 待ち順序は「期限付きの読み出し、そのあとで自分の再試行」である (既存の保留ループとは
/// 逆)。入口の直前に検出先の再試行で `UnknownTrackAlias` を観測済みのため、直後の重複
/// 呼び出しを避ける。保持中にこの stream でチャンクが届かない場合、復帰と破棄の判断は
/// 最初の読み出しが終わったあとに行われるため、確立済みでも残り期限のぶんだけ遅くなり得る。
async fn continue_pending_subscriber_locally(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    decoder: &mut SubgroupStreamDecoder,
    stream_num: u64,
    hold: LocalPendingHold,
) -> bool {
    let LocalPendingHold {
        chunks: mut held,
        deadline_us,
        already_fin,
    } = hold;
    let options = DEFAULT_PENDING_SUBGROUP_BUFFER_OPTIONS;
    let mut held_bytes: usize = held.iter().map(Vec::len).sum();
    // FIN を観測して読み出しを止めた状態。終端種別の task 内での記録である
    // (`draft-ietf-moq-transport-23` §3.1.3.1 は保持で順序入れ替わりを処理する MAY を与える)。
    // FIN 済みの保持は読み出しを止めて自分の再試行で確立を待つ。確立したら保持チャンクを
    // decoder へ戻し、decode ループが FIN の session 会計通知 (recv_data_stream_closed) を
    // 1 度だけ行う。期限までは保持を続け、期限切れは Deadline 分岐と同じく破棄する
    let mut read_ended_in_fin = already_fin;
    loop {
        let remaining_us = deadline_us.saturating_sub(monotonic_now_us());
        if remaining_us <= 0 {
            // 期限までに自分の header が受理されなかった。既存の Timeout 分岐と同じく破棄する
            tracing::warn!(
                "Stream #{stream_num}: dropping the locally held subgroup stream \
                 (track alias={} was not established within {} ms)",
                header.track_alias,
                options.timeout_us / 1000,
            );
            abort_subgroup_stream(stream, data_plane, stream_id).await;
            return false;
        }

        if !read_ended_in_fin {
            match tokio::time::timeout(
                std::time::Duration::from_micros(remaining_us.saturating_sub(1) as u64),
                receive_pending_hold_stream_outcome(stream, data_plane, stream_id),
            )
            .await
            {
                Ok(Ok(RegisteredStreamData::Data(data))) => {
                    if held_bytes.saturating_add(data.len()) > options.per_stream_max_bytes {
                        tracing::warn!(
                            "Stream #{stream_num}: dropping the locally held subgroup stream \
                             (per-stream buffer overflow: track alias={}, limit={} bytes)",
                            header.track_alias,
                            options.per_stream_max_bytes,
                        );
                        abort_subgroup_stream(stream, data_plane, stream_id).await;
                        return false;
                    }
                    held_bytes += data.len();
                    held.push(data.to_vec());
                }
                // 終端。この読み出しは session への会計通知を遅らせるため、FIN はここでは
                // 通知せず、終端種別を記録して以後の読み出しを止める (保持の解除後に
                // decode ループが `End(Fin)` を観測して初めて session 会計を閉じる)
                Ok(Ok(RegisteredStreamData::End(RequestStreamEnd::Fin))) => {
                    tracing::debug!(
                        "Stream #{stream_num}: stream ended with FIN while holding the \
                         subgroup stream (track alias={})",
                        header.track_alias,
                    );
                    read_ended_in_fin = true;
                }
                // RESET_STREAM。session への会計通知はここでは行わない (stream は Session 会
                // 計に残っているため、`abort_subgroup_stream` の
                // `send_data_stream_stop_sending` で会計を閉じ、unknown stream id の警告は
                // 出ない)
                Ok(Ok(RegisteredStreamData::End(RequestStreamEnd::Reset { .. }))) => {
                    tracing::debug!(
                        "Stream #{stream_num}: stream reset while holding the subgroup stream \
                         (track alias={})",
                        header.track_alias,
                    );
                    abort_subgroup_stream(stream, data_plane, stream_id).await;
                    return false;
                }
                Ok(Ok(RegisteredStreamData::StoppedBySession)) => {
                    tracing::debug!(
                        "Stream #{stream_num}: subgroup stream stopped by session instruction \
                         while holding (track alias={})",
                        header.track_alias,
                    );
                    abort_subgroup_stream(stream, data_plane, stream_id).await;
                    return false;
                }
                Ok(Err(e)) => {
                    log_failure(
                        format_args!(
                            "Stream #{stream_num}: failed to read held subgroup stream: {e}"
                        ),
                        is_transport_session_end(&e),
                    );
                    return false;
                }
                // 期限切れは loop 先頭の remaining 判定で処理する
                Err(_) => {}
            }
        }

        // FIN 済み (read_ended_in_fin) のときは読み出しをしない。終端済み stream は FIN を
        // 即時に再配信するため読み出しを loop に入れると busy loop になる。再試行の周期
        // 待ち (poll 間隔) と STOP_SENDING 指示の監視を行い、期限は loop 先頭の deadline 判定
        // で破棄へ収束させる
        if read_ended_in_fin {
            tokio::select! {
                biased;
                stop_code = data_plane.wait_data_stream_stop_sending(stream_id) => {
                    // STOP_SENDING 指示。session が指示で会計を閉じているため、既存の
                    // 終端分岐と同じく破棄する (既存の読み出しヘルパと同じく指示の登録を
                    // 破棄して stream を止める)
                    data_plane.clear_data_stream_stop_sending(stream_id);
                    if let Err(e) = stream.stop_sending(stop_code).await {
                        tracing::warn!(
                            "Failed to send STOP_SENDING for data stream: \
                             stream_id={}, error_code={stop_code:#x} {e}",
                            stream_id.0
                        );
                    }
                    abort_subgroup_stream(stream, data_plane, stream_id).await;
                    return false;
                }
                _ = tokio::time::sleep(std::time::Duration::from_micros(
                    remaining_us
                        .min(LOCAL_PENDING_HOLD_POLL_INTERVAL_US)
                        .saturating_sub(1)
                        as u64,
                )) => {}
            }
        }

        // 自分の再試行で確立を確認する。確立していれば保持したチャンクを decoder へ戻す
        // (FIN 保持中に `UnknownTrackAlias` が続く限り、この再試行が唯一の確立検出手段である)
        match data_plane.recv_subgroup_header(stream_id, header) {
            Ok(TrackDataAcceptance::Accepted) => {
                for chunk in &held {
                    decoder.push(chunk);
                }
                tracing::debug!(
                    "Stream #{stream_num}: released the locally held subgroup stream \
                     (track alias={}, buffered={} bytes)",
                    header.track_alias,
                    held_bytes,
                );
                return true;
            }
            // 保留を続ける。entry は削除済みのため、次の loop の読み出しと再試行で待つ
            Ok(TrackDataAcceptance::UnknownTrackAlias) => {}
            // draft-ietf-moq-transport-23 §3.1.3 (Track Alias): キャンセル済み subscription の
            // alias に届いた不要 Object。session を閉じずに破棄する (既存の再試行分岐と同じ)
            Ok(TrackDataAcceptance::Discarded) => {
                tracing::debug!(
                    "Stream #{stream_num}: discarding objects for cancelled track alias={}",
                    header.track_alias,
                );
                abort_subgroup_stream(stream, data_plane, stream_id).await;
                return false;
            }
            // draft-ietf-moq-transport-23 §3.1 (Subscriptions): フィルタ再適用の結果どの
            // subscription にも属さなかった Object。session を閉じずに捨てる (既存の再試行
            // 分岐と同じ)
            Ok(TrackDataAcceptance::FilteredOut) => {
                tracing::debug!(
                    "Stream #{stream_num}: object filtered out for track alias={}",
                    header.track_alias,
                );
                abort_subgroup_stream(stream, data_plane, stream_id).await;
                return false;
            }
            // 既存の再試行分岐の `Err` と同じく会計を閉じずに破棄する
            Err(e) => {
                tracing::warn!("Stream #{stream_num}: failed to register subgroup header: {e}");
                return false;
            }
        }
    }
}

/// 途中終了した FIN を `Session::report_mid_object_fin` へ報告すべきか
///
/// draft-ietf-moq-transport-23 §11.3 (Subgroup Streams): FIN の途中終了は
/// TRUNCATED_OBJECT でセッションを閉じる。
/// RESET_STREAM は §11.3.2 (Closing Subgroup Streams) の正常経路であり、header 未受信の
/// `finish()` も §11.3 の「シリアライズ途中の Object」ではないため報告しない。
fn mid_object_fin_should_report(
    end: &RequestStreamEnd,
    finish: &core::result::Result<(), MessageError>,
) -> bool {
    matches!(end, RequestStreamEnd::Fin) && matches!(finish, Err(MessageError::UnexpectedEof))
}

/// decoder の `finish()` 結果を見て、必要なときだけ mid-object FIN を報告する
fn report_mid_object_fin_if_needed(
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    end: &RequestStreamEnd,
    finish: &core::result::Result<(), MessageError>,
) {
    if !mid_object_fin_should_report(end, finish) {
        return;
    }
    if let Err(e) = data_plane.report_mid_object_fin(stream_id) {
        tracing::warn!(
            "Failed to report mid-object FIN: stream_id={}, {e}",
            stream_id.0
        );
    }
}

async fn drain_registered_stream_to_end(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<()> {
    loop {
        if receive_registered_stream_data(stream, data_plane, stream_id)
            .await?
            .is_none()
        {
            return Ok(());
        }
    }
}

/// カタログの取得結果
struct CatalogResolution {
    /// 適用済みのカタログ状態 (購読で届く更新の適用に引き継ぐ)
    state: MsfCatalogReceiver,
    /// catalog から解決したビデオトラック情報
    video: Option<VideoTrackInfo>,
    /// catalog から解決したオーディオトラック情報
    audio: Option<AudioTrackInfo>,
    /// 解決した映像 track の targetLatency の決定に使う情報
    video_latency: Option<SubscribedTrackLatency>,
    /// 解決した音声 track の targetLatency の決定に使う情報
    audio_latency: Option<SubscribedTrackLatency>,
}

/// カタログが届くまで待つ上限
///
/// publisher がまだ catalog を publish していない場合は、購読 (Next Object) で最初の
/// 独立したカタログが届くまで待つ。待ち続けないよう上限を設ける。
const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// カタログ購読の SUBSCRIBER_PRIORITY
///
/// draft-ietf-moq-msf-02 Appendix A.1.3: 購読者はカタログ購読に他の同時購読より高い
/// subscriber priority を使うこと (SHOULD)。MOQT §5.1 は値が小さいほど優先度が高いため、
/// media の既定値 128 より小さい 64 を使う。
const CATALOG_SUBSCRIBER_PRIORITY: u8 = 64;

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
/// catalog の Track Properties から MSF_COMPRESSION を解決する
///
/// Track Property が無ければ `None` を返す。Object Property との併用を検出できるよう、
/// 「property が無い」と「値 0 (非圧縮)」を区別する。未サポート値は
/// draft-ietf-moq-msf-02 §12.1 の MUST NOT attempt to process に従いエラーにする。
fn catalog_track_compression(properties: &TrackProperties) -> Result<Option<MsfCompression>> {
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
/// ため、ここでは警告しない (保護の判定は [`resolve_locmaf_protection`] が行う)。
///
/// 選別そのものは [`select_track`] の述語が行う。ここでは、除外された track があることを
/// 運用者が気づけるよう、カタログごとに 1 回だけ英語で警告する。
fn warn_unusable_locmaf_tracks(catalog: &MsfCatalog) {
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

async fn receive_catalog(
    recv_acceptor: &mut transport::StreamAcceptor,
    data_plane: &DataPlaneHandle,
    fill_request_id: u64,
    catalog_alias: u64,
    catalog_namespace: TrackNamespace,
    compression: Option<MsfCompression>,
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
                    ),
                )
                .await
                {
                    Ok(Ok(objects)) => {
                        for object in &objects {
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
                    ),
                )
                .await
                {
                    Ok(Ok(objects)) => {
                        for object in &objects {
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
    // targetLatency は再生側の時間軸が表示の遅れの下限に使う。どの track を購読するかは
    // 呼び出し側が決めるため、ここでは選択した track の情報だけを返し、値の決定は呼び出し側で行う
    warn_unusable_locmaf_tracks(catalog);
    let video_track = select_track(catalog, TrackRole::Video, decoder::is_supported_video_codec);
    // 音声トラックは本 example がデコードできる codec (opus / mp4a.* (AAC)) から選ぶ。
    // codec の文字列は draft-ietf-moq-msf-02 §5.2.19 (Codec) が定める RFC 6381 の表記である。
    // デコードできない codec を購読すると、録画中でも再生時にデコーダを生成できずに失敗する。
    let audio_track = select_track(catalog, TrackRole::Audio, decoder::is_supported_audio_codec);
    let selected_latency = |track: Option<&MsfTrack>| {
        track.map(|track| SubscribedTrackLatency {
            render_group: track.render_group,
            target_latency: track.target_latency,
        })
    };
    let video = video_track
        .map(|track| extract_video_info(track, &catalog_namespace, catalog))
        .transpose()?
        .flatten();
    let audio = audio_track
        .map(|track| extract_audio_info(track, &catalog_namespace, catalog))
        .transpose()?
        .flatten();
    // `state` を move する前に catalog への借用を終わらせる
    let video_latency = selected_latency(video_track);
    let audio_latency = selected_latency(audio_track);
    if video.is_none() && audio.is_none() {
        return Err(Error::Other(
            "no usable tracks found in catalog (expected av01/avc1/hvc1/hev1/opus/mp4a)"
                .to_string(),
        ));
    }
    Ok(CatalogResolution {
        state,
        video,
        audio,
        video_latency,
        audio_latency,
    })
}

/// 破棄する fetch stream の会計を解放し、peer に STOP_SENDING を送出する
///
/// 保留の期限・上限の超過では [`DataPlaneHandle`] が Session の会計を解放済みであるため、
/// `recv_data_stream_closed` を送ると「unknown stream id」になる。ただし期限到達と PUBLISH の
/// 受理が競合した場合は受理済みの stream を取り逃す可能性があるため、`send_data_stream_stop_sending`
/// で会計を解放し直す (未登録ならエラーになるだけで副作用はない)。
/// peer へは「この stream は不要」を STOP_SENDING で伝える (draft-ietf-moq-transport-23 §12.5
/// (Stream Reset Error Codes) の CANCELLED)。
async fn stop_sending_discarded_fetch_stream(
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
async fn register_fetch_header(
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
async fn read_catalog_fetch_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    buf: &[u8],
    expected_request_id: u64,
    compression: Option<MsfCompression>,
) -> Result<Vec<MsfCatalogObject>> {
    let mut decoder = FetchStreamDecoder::new();
    decoder.push(buf);
    let fetch_header = loop {
        if let Some(h) = decoder.try_decode_header()? {
            break h;
        }
        match receive_registered_stream_data(stream, data_plane, stream_id).await? {
            Some(data) => decoder.push(&data),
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
    read_catalog_fetch_objects(stream, data_plane, stream_id, &mut decoder, compression).await
}

/// FETCH_HEADER を登録済みの fetch stream から catalog Object を読み切る
///
/// FETCH_HEADER の decode と `DataPlaneHandle::recv_fetch_header` による登録は呼び出し側の
/// 責務である。登録済みの stream へ同じヘッダを再登録すると
/// `session error` になるため、ヘッダの扱いは [`read_catalog_fetch_stream`] と
/// [`handle_stream_body`] に残し、本関数は entry のループだけを担う。読み出しの終端検知は
/// [`receive_registered_stream_data`] に任せる (同関数が `recv_data_stream_closed` で終端を
/// 通知しており、ここで改めて drain すると二重通知になる)。
async fn read_catalog_fetch_objects(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut FetchStreamDecoder,
    compression: Option<MsfCompression>,
) -> Result<Vec<MsfCatalogObject>> {
    let mut objects = Vec::new();
    loop {
        let entry = match decoder.try_decode_entry()? {
            Some(e) => e,
            None => match receive_registered_stream_data_outcome(stream, data_plane, stream_id)
                .await?
            {
                RegisteredStreamData::Data(data) => {
                    decoder.push(&data);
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
                    Some(data) => decoder.push(&data),
                    None => {
                        return Err(Error::Other(
                            "stream closed before catalog payload".to_string(),
                        ));
                    }
                }
            },
            _ => Vec::new(),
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
        )?);
    }
    Ok(objects)
}

/// catalog の Subgroup stream を読み切り、catalog Object を取り出す
///
/// `catalog_alias` 以外の track alias の stream は catalog のものではないため読み捨てる。
async fn read_catalog_subgroup_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    buf: &[u8],
    catalog_alias: u64,
    compression: Option<MsfCompression>,
) -> Result<Vec<MsfCatalogObject>> {
    let mut decoder = SubgroupStreamDecoder::new();
    decoder.push(buf);
    let header = loop {
        match decoder.try_decode_header()? {
            Some(header) => break header,
            None => match receive_registered_stream_data(stream, data_plane, stream_id).await? {
                Some(data) => decoder.push(&data),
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
async fn read_catalog_objects(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut SubgroupStreamDecoder,
    header: &SubgroupHeader,
    compression: Option<MsfCompression>,
) -> Result<Vec<MsfCatalogObject>> {
    let mut objects = Vec::new();
    loop {
        let object = match decoder.try_decode_object()? {
            Some(object) => object,
            None => match receive_registered_stream_data(stream, data_plane, stream_id).await? {
                Some(data) => {
                    decoder.push(&data);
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
        )?);
    }
    Ok(objects)
}

/// Subgroup stream から次の Object の payload を読み出す
async fn read_catalog_payload(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut SubgroupStreamDecoder,
) -> Result<Vec<u8>> {
    loop {
        if let Some(payload) = decoder.try_read_payload() {
            return Ok(payload);
        }
        match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await? {
            RegisteredStreamData::Data(data) => decoder.push(&data),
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
fn apply_catalog_object(state: &mut MsfCatalogReceiver, object: &MsfCatalogObject) -> Result<()> {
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
fn subscribed_track_latencies(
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

fn extract_video_info(
    track: &MsfTrack,
    inherited_namespace: &TrackNamespace,
    catalog: &MsfCatalog,
) -> Result<Option<VideoTrackInfo>> {
    let codec = track
        .codec
        .clone()
        .ok_or_else(|| Error::Other("catalog video track missing codec".to_string()))?;
    let width = u32::try_from(
        track
            .width
            .ok_or_else(|| Error::Other("catalog track missing width".to_string()))?,
    )
    .map_err(|_| Error::Other("catalog track width is out of u32 range".to_string()))?;
    let height = u32::try_from(
        track
            .height
            .ok_or_else(|| Error::Other("catalog track missing height".to_string()))?,
    )
    .map_err(|_| Error::Other("catalog track height is out of u32 range".to_string()))?;
    let fps = track.framerate.unwrap_or(30.0);
    // LOCMAF の track は initRef から CMAF Header を得る。inline 以外の entry を指す track は
    // ヘッダを取得できないため購読対象から外す (draft-einarsson-moq-locmaf-02 §5 / §6)
    let locmaf = if matches!(track.packaging, MsfPackaging::Locmaf) {
        resolve_locmaf_track(track, catalog, TrackRole::Video, &codec)?
    } else {
        None
    };
    // CMAF Header を取得できない LOCMAF の track は購読対象から外す (§5 / §6)
    if matches!(track.packaging, MsfPackaging::Locmaf) && locmaf.is_none() {
        return Ok(None);
    }
    // 保護の有無はカタログと CMAF Header の両方で判定する。食い違う track は購読対象から
    // 外す (警告は resolve_locmaf_protection が 1 回だけ出す)
    let protected = match locmaf.as_ref() {
        Some(locmaf) => {
            let Some(protected) = resolve_locmaf_protection(track, catalog, locmaf) else {
                return Ok(None);
            };
            protected
        }
        None => false,
    };
    // streamMapping は loc packaging 向けのキーであり、他の packaging では値を解釈しない
    // (draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging metadata))。
    // locmaf は LOCMAF-02 §5 が streamMapping を定義せず、1 group の Object を単一の
    // subgroup に載せる (LOCMAF-02 §3) ため、packaging が定めない track は group モードとして
    // 扱う (draft-ietf-moq-msf-02 §6 (Media transmission): 各 Object は Subgroup 0 に置く SHOULD)
    let stream_mapping = track
        .stream_mapping()
        .map_err(|e| {
            Error::Other(format!(
                "catalog video track {:?} has an invalid streamMapping: {e}",
                track.name
            ))
        })?
        .unwrap_or(StreamMapping::Group);
    Ok(Some(VideoTrackInfo {
        namespace: resolve_track_namespace(track, inherited_namespace)?,
        track_name: track.name.clone(),
        codec,
        width,
        height,
        fps,
        stream_mapping,
        locmaf,
        protected,
    }))
}

fn extract_audio_info(
    track: &MsfTrack,
    inherited_namespace: &TrackNamespace,
    catalog: &MsfCatalog,
) -> Result<Option<AudioTrackInfo>> {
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
    let locmaf = if matches!(track.packaging, MsfPackaging::Locmaf) {
        resolve_locmaf_track(track, catalog, TrackRole::Audio, &codec)?
    } else {
        None
    };
    // CMAF Header を取得できない LOCMAF の track は購読対象から外す (§5 / §6)
    if matches!(track.packaging, MsfPackaging::Locmaf) && locmaf.is_none() {
        return Ok(None);
    }
    // 保護の有無はカタログと CMAF Header の両方で判定する (映像と同じ規則)
    let protected = match locmaf.as_ref() {
        Some(locmaf) => {
            let Some(protected) = resolve_locmaf_protection(track, catalog, locmaf) else {
                return Ok(None);
            };
            protected
        }
        None => false,
    };
    // LOCMAF の Opus track は、catalog の samplerate / channelConfig と dOps から作った
    // OpusHead の整合を起動時に確かめる (LOC 経路の validate_audio_config と同じ規則)
    if let Some(locmaf) = locmaf.as_ref()
        && decoder::is_opus_codec(&codec)
        && let Some(head) = locmaf.opus_head()
    {
        let channels = match channel_config.as_str() {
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
    Ok(Some(AudioTrackInfo {
        namespace: resolve_track_namespace(track, inherited_namespace)?,
        track_name: track.name.clone(),
        codec,
        samplerate,
        channel_config,
        locmaf,
        protected,
    }))
}

/// LOCMAF の track の initRef から CMAF Header を得て、再構成情報を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §5 / §6: initRef は全 role で必須であり、参照先の
/// initDataList entry の type に応じて CMAF Header を取り出す。本実装が取得できるのは
/// `inline` (Base64) の entry だけである。取得できない track は購読対象から外し、英語の
/// 警告を 1 回だけ出す。ヘッダが得られた後の前提検査の失敗は起動の失敗にする
/// (`extract_video_info` の他の失敗と同じ扱い)。
fn resolve_locmaf_track(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    role: TrackRole,
    codec: &str,
) -> Result<Option<Arc<LocmafTrack>>> {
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
    let locmaf = locmaf::decode_init_segment(&bytes, role, codec)
        .map_err(|e| Error::Other(format!("LOCMAF track {:?}: {e}", track.name)))?;
    Ok(Some(Arc::new(locmaf)))
}

/// カタログと CMAF Header から LOCMAF の track の保護を判定した結果
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocmafProtectionFacts {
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

/// カタログと CMAF Header から LOCMAF の track の保護を判定する (ログを出さない)
///
/// draft-ietf-moq-cmsf-01 §4.1.2 (Content Protection Reference IDs): `contentProtectionRefIDs`
/// を持つ track は CENC で保護されており、持たない track は保護されていない。一方、
/// §4.2 (Initialization data for protected tracks): 保護された track の CMAF Header は
/// `sinf` / `schm` / `schi` / `tenc` を持たなければならない。この 2 つが食い違う track は
/// 購読対象から外す。
///
/// 保護されている場合は、参照先の `contentProtections` の `scheme` がすべて同じで、
/// CMAF Header の `schm.scheme_type` と一致することを要求する。一致しない track も購読対象
/// から外す。
///
/// `Err` は購読対象から外す理由 (英語) である。警告は呼び出し側の
/// [`resolve_locmaf_protection`] が 1 回だけ出す。
fn classify_locmaf_protection(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    locmaf: &LocmafTrack,
) -> std::result::Result<LocmafProtectionFacts, String> {
    let catalog_ids = track.content_protection_ref_ids.as_deref();
    let init_protected = locmaf.is_protected();
    match (catalog_ids, init_protected) {
        (None, false) => Ok(LocmafProtectionFacts::Unprotected),
        (None, true) => Err(
            "the CMAF Header is CENC-protected but the catalog has no contentProtectionRefIDs (draft-ietf-moq-cmsf-01 §4.1.2)"
                .to_string(),
        ),
        (Some(_), false) => Err(
            "the catalog declares contentProtectionRefIDs but the CMAF Header is not CENC-protected (draft-ietf-moq-cmsf-01 §4.2)"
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
            let Some(tenc) = locmaf.track_defaults().tenc.as_ref() else {
                // `is_protected` が true なら tenc は必ず存在する
                return Err("the CMAF Header has no tenc defaults".to_string());
            };
            let scheme = match &tenc.scheme_type {
                b"cenc" => "cenc",
                b"cbcs" => "cbcs",
                other => {
                    return Err(format!(
                        "the CMAF Header uses the unsupported protection scheme '{}' (draft-ietf-moq-cmsf-01 §4.1.1.3)",
                        String::from_utf8_lossy(other)
                    ));
                }
            };
            if !schemes.iter().all(|catalog_scheme| *catalog_scheme == scheme) {
                return Err(format!(
                    "the catalog schemes {schemes:?} do not match the CMAF Header scheme '{scheme}'"
                ));
            }
            Ok(LocmafProtectionFacts::Protected { scheme, system_ids })
        }
    }
}

/// カタログと CMAF Header の両方から LOCMAF の track の保護を解決する
///
/// 判定は [`classify_locmaf_protection`] が行い、この関数は結果のログだけを担当する。
/// 購読対象から外す場合は理由を英語で 1 回だけ警告する。保護されている場合は、CMAF Header の
/// `pssh` の systemID が参照先の `contentProtections` にあるかを確かめる。`pssh` は
/// §4.1.1.4.5 で Optional であり、カタログの `pssh` と init segment の box も同一とは限らない
/// (Base64 表現であるため) ので、一致しない場合は警告に留める。
///
/// 戻り値は保護されているかどうかである。`None` は購読対象から外すことを表す。
fn resolve_locmaf_protection(
    track: &MsfTrack,
    catalog: &MsfCatalog,
    locmaf: &LocmafTrack,
) -> Option<bool> {
    let facts = match classify_locmaf_protection(track, catalog, locmaf) {
        Ok(facts) => facts,
        Err(reason) => {
            tracing::warn!(
                "Not subscribing to the LOCMAF track {:?}: {reason}",
                track.name
            );
            return None;
        }
    };
    let LocmafProtectionFacts::Protected { scheme, system_ids } = facts else {
        return Some(false);
    };
    // CMAF Header の pssh が参照先の systemID と一致するかを確かめる
    for pssh_box in locmaf.pssh_boxes() {
        let system_id = uuid_string(&pssh_box.system_id);
        if !system_ids
            .iter()
            .any(|declared| declared.eq_ignore_ascii_case(&system_id))
        {
            tracing::warn!(
                "The CMAF Header of the protected LOCMAF track {:?} has a pssh box for systemID {system_id} which is not declared in the catalog contentProtections",
                track.name
            );
        }
    }
    tracing::info!(
        "Subscribing to the protected LOCMAF track {:?} without playback (scheme={scheme}, system_ids={system_ids:?})",
        track.name
    );
    // 保護された track は復号できないため再生しない。判定は track ごとに 1 回だけ行う
    tracing::warn!(
        "Not playing the protected LOCMAF track {:?}: CENC decryption is not supported by this subscriber",
        track.name
    );
    Some(true)
}

/// 16 バイトの値を CMSF の UUID 表記 (`8-4-4-4-12`) にする
///
/// draft-ietf-moq-cmsf-01 §4.1.1.4.1 (System ID): systemID は
/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` 形式の UUID 文字列で通知する。
fn uuid_string(bytes: &[u8; 16]) -> String {
    let mut text = String::new();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// 受け入れた 1 本の data stream を処理する
///
/// stream の入口と出口で診断ログと Session の会計の後始末を行う。処理の本体は
/// [`handle_stream_body`] に分け、早期 return があっても入口と出口を 1 か所で記録できる
/// ようにしている。
async fn handle_incoming_stream(
    mut stream: transport::RecvStream,
    slot: &mut StreamSlot,
    ctx: &StreamTaskContext,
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
async fn handle_stream_body(
    stream: &mut transport::RecvStream,
    slot: &mut StreamSlot,
    ctx: &StreamTaskContext,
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
async fn handle_fetch_stream(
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
async fn register_fetch_stream(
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
                    Ok(Some(data)) => fetch_decoder.push(&data),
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
async fn deliver_video_fetch_response(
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
    };
    if let Some(track) = ctx.locmaf_video.as_ref() {
        // LOCMAF の映像は sample 単位の配送経路へ流す。FETCH 応答は 1 本の stream で複数の
        // Group を運ぶため、Group ID ごとに再構成状態を切り替える
        let unsupported = ctx
            .locmaf_video_unsupported
            .as_ref()
            .expect("LOCMAF video state is created with the unsupported state");
        let skip_decode = ctx.display_backlog.load(Ordering::Relaxed) > MAX_DISPLAY_BACKLOG;
        // 保護された track は復号できないため、復号器を作らない (再生しない)
        let mut video_decoder = if !locmaf_video_decoding_enabled(track) {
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
        read_video_fetch_stream(
            stream,
            &ctx.data_plane,
            stream_id,
            fetch_decoder,
            ctx.stream_num,
            VideoFetchDecoding::Locmaf {
                groups: Box::new(LocmafGroupReceiverSet::new(std::sync::Arc::clone(track))),
                decoder: video_decoder.as_mut(),
                unsupported,
            },
            &delivery,
        )
        .await;
        return;
    }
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
enum VideoFetchDecoding<'a> {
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
    },
}

/// catalog の fill fetch 応答をカタログの状態へ適用する
///
/// fill fetch stream で届く完全な catalog を、購読で届く catalog と同じ `MsfCatalogReceiver` へ
/// 適用するため main ループへ渡す (draft-ietf-moq-msf-02 §5 (Catalog))。
async fn deliver_catalog_fetch_response(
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
/// LOCMAF の track を復号してよいか
///
/// draft-einarsson-moq-locmaf-02 §13: CENC で保護された track の sample は暗号化されており、
/// 本実装は復号を行わない。そのため保護された track ではデコーダを作らない。
/// 判定はカタログ解決時の [`resolve_locmaf_protection`] が決めた値をそのまま使う。
fn locmaf_video_decoding_enabled(track: &crate::locmaf::LocmafTrack) -> bool {
    !track.is_protected()
}

fn build_stream_video_decoder(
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
async fn handle_subgroup_stream(
    stream: &mut transport::RecvStream,
    stream_id: DataStreamId,
    buffered: &[u8],
    ctx: &StreamTaskContext,
) {
    let mut sg_decoder = SubgroupStreamDecoder::new();
    sg_decoder.push(buffered);
    let Some(header) = read_subgroup_header(stream, stream_id, &mut sg_decoder, ctx).await else {
        return;
    };
    // 再生の間引きで video group を破棄するのは録画していない場合だけにする。
    // 録画中は group を読み切って録画し、デコードだけをスキップする。
    //
    // object モードでは Subgroup を破棄しない。1 つの Subgroup は 1 Object であり、
    // 破棄すると Group 内の Object ID が欠けて、以降の delta を復号できなくなる
    // (次の Group のキーフレームまで復号が止まる)。
    let skip_decode = !ctx.object_mode_video.is_object_mode()
        && ctx.track_map.get(&header.track_alias) == Some(&TrackKind::Video)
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
    let kind = ctx.track_map.get(&header.track_alias);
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
        Some(TrackKind::Discard) => {
            // SUBSCRIBE_TRACKS の結果として受理した購読である。Session への header 登録と
            // stream の会計は済んでいるため、Object を読み捨てて会計だけ閉じる
            tracing::debug!(
                "Stream #{}: discarding objects for a PUBLISH-originated subscription: alias={}",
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
async fn read_subgroup_header(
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
                    Ok(Some(data)) => sg_decoder.push(&data),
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
async fn handle_subgroup_video_stream(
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
async fn decode_subgroup_video_object_mode(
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
async fn decode_subgroup_video_group_mode(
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
    // 保護された track は復号できないため、復号器を作らない (再生しない)
    let protected = ctx
        .locmaf_video
        .as_ref()
        .is_some_and(|track| !locmaf_video_decoding_enabled(track));
    let mut decoder = if protected {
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
    // LOCMAF の Object は property block ではなく LOCMAF の要素列であるため、LOC の
    // 配送経路ではなく sample 単位の LOCMAF 経路へ流す。stream task は track の再構成情報と
    // 対応外の状態を購読から受け取る
    let locmaf = ctx.locmaf_video.as_ref().map(|track| LocmafStreamState {
        track,
        unsupported: ctx
            .locmaf_video_unsupported
            .as_ref()
            .expect("LOCMAF video state is created with the unsupported state"),
    });
    let video_context = VideoStreamContext {
        delivery,
        group_switch: &ctx.group_switch,
        locmaf,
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
async fn handle_subgroup_audio_stream(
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
    // 再生を行わない場合はロックを取らずに録画だけを行う
    let mut decoder = match ctx.audio_decoder.as_ref() {
        Some(decoder) => Some(decoder.lock().await),
        None => None,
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
        locmaf: ctx.locmaf_audio.clone(),
        locmaf_unsupported: ctx.locmaf_audio_unsupported.clone(),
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
async fn handle_subgroup_catalog_stream(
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
async fn register_subgroup_header(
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
                    let buffered: usize = ready.chunks.iter().map(Vec::len).sum();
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
                            for chunk in &ready.chunks {
                                decoder.push(chunk);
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
                pending_subgroups.lock().await.push(id, &data)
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
async fn abort_subgroup_stream(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) {
    let _ = data_plane.send_data_stream_stop_sending(stream_id);
    // 読み捨てには Session 通知を遅らせる読み出しを使う。FIN を session に未通知のまま
    // abort した stream では、会計は `send_data_stream_stop_sending` で 1 度だけ閉じる
    let _ = drain_registered_stream_quietly(stream, data_plane, stream_id).await;
}

/// 単調増加するマイクロ秒時刻
///
/// [`shiguredo_moqt::pending_subgroup_buffer::PendingSubgroupBuffer`] は Sans-I/O のため
/// 時刻を引数 (マイクロ秒の `i64`) で受ける。example ではプロセス起動からの経過時間を渡す。
fn monotonic_now_us() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    i64::try_from(start.elapsed().as_micros()).unwrap_or(i64::MAX)
}

/// Subgroup stream から配送対象の Object を 1 つ読んだ結果
///
/// 読み取りの終端とエラーは、呼び出し側が track 種別ごとの文言でログへ出す。復号エラーでは
/// セッション終了を依頼し、stream の読み捨てもこの関数内で始めている。
enum SubgroupObjectRead {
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
async fn read_subgroup_object(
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
                    Ok(RegisteredStreamData::Data(data)) => sg_decoder.push(&data),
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

/// Subgroup stream から Object の payload を読み切る
///
/// `Ok(None)` は stream の終端 (FIN / RESET_STREAM / Session からの STOP_SENDING 指示) を
/// 表す。呼び出し側は読み取りを打ち切る。
async fn read_subgroup_payload(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    sg_decoder: &mut SubgroupStreamDecoder,
) -> Result<Option<Vec<u8>>> {
    loop {
        if let Some(payload) = sg_decoder.try_read_payload() {
            return Ok(Some(payload));
        }
        match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await? {
            RegisteredStreamData::Data(data) => sg_decoder.push(&data),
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
struct ObjectModeVideoObject {
    /// Object の Group ID
    group_id: u64,
    /// Group 内の Object ID
    object_id: u64,
    /// Object Properties の生バイト (Properties フィールドが無い場合は `None`)
    properties_bytes: Option<Vec<u8>>,
    /// Object の payload
    payload: Vec<u8>,
    /// Object を受信した時刻 (受信側の壁時計、Unix epoch マイクロ秒)
    ///
    /// 欠けた Object を待つ期限は、並べ替えへ渡した時刻ではなくこの時刻から数える。
    received_at_us: i64,
}

/// 並べ替えの判断に使う映像 Object の種別
///
/// キーフレームの判定は復号と録画と同じ規則 ([`is_video_keyframe`]) を使い、Prior Object ID
/// Gap は Object Properties から読む (Property が無ければ 0)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoReorderMetadata {
    /// キーフレームかどうか
    is_key_frame: bool,
    /// Prior Object ID Gap (draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap))
    prior_object_id_gap: u64,
}

impl VideoReorderMetadata {
    /// Object Properties から読む
    ///
    /// 書式違反は「キーフレームでない」「Gap 0」に潰さず、呼び出し側が
    /// [`video_delivery_on_properties_error`] で扱う。
    fn from_properties(properties_bytes: Option<&[u8]>) -> ExtractResult<Self> {
        let video_config = extract_video_config(properties_bytes)?;
        Ok(Self {
            is_key_frame: is_video_keyframe(properties_bytes, video_config.as_deref())?,
            prior_object_id_gap: prior_object_id_gap_of(properties_bytes)?,
        })
    }
}

/// 映像 Object の配送に使う購読の状態
///
/// live の Subgroup stream、FETCH 応答 stream、object モードの配送が共有する。stream task
/// ごとに借用で渡す。並べ替えと復号器は [`ObjectModeVideo`] が共有する。
struct VideoObjectDelivery<'a> {
    /// 映像の復号順の判定 (購読で共有する)
    video_decode_order: &'a std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// 映像の購読境界と送出順の判定 (購読で共有する)
    video_delivery_order: &'a std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// 復号済みフレームの送り先
    sink: &'a FrameSink<'a>,
    /// 録画先 (`--mp4` 指定時のみ)
    recorder: Option<&'a RecorderSender>,
    /// track ごとに最後に受信した Object の位置
    last_received_locations: &'a std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// 書式違反によるセッション終了を依頼するチャネル
    termination_tx: &'a tokio::sync::mpsc::Sender<SessionError>,
}

/// group モードの Subgroup stream で映像 Object を配送するときに使う購読の状態
///
/// [`VideoObjectDelivery`] に Group の切り替え gate を加えたものである。gate は live の
/// Subgroup stream だけで使うため、FETCH 応答と object モードは [`VideoObjectDelivery`] を
/// そのまま受け取る。
struct VideoStreamContext<'a> {
    /// Object の配送経路
    delivery: VideoObjectDelivery<'a>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    group_switch: &'a GroupSwitchHandle,
    /// LOCMAF の映像 track の受信状態 (loc packaging の track は `None`)
    locmaf: Option<LocmafStreamState<'a>>,
}

/// live の Subgroup ストリームで使う LOCMAF の track 情報
struct LocmafStreamState<'a> {
    /// 初期化済みの demuxer と sample entry を持つ track
    track: &'a Arc<LocmafTrack>,
    /// 対応外になったことを共有する状態
    unsupported: &'a crate::locmaf::LocmafUnsupportedTrack,
}

/// object モードの映像 Object の並べ替えと復号器の共有状態
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) の `object` モードでは、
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
struct ObjectModeVideo {
    /// カタログが通知した stream mapping
    mapping: StreamMapping,
    /// 並べ替えバッファと復号器
    ///
    /// 復号器を排他的に借りる `deliver_video_object` を保持したまま呼ぶため、stream task 間で
    /// 直列化する。actor にすると Object ごとに往復が増え、受信側の backpressure と
    /// 終了処理が複雑になるため Mutex を使う。ロックの保持は 1 Object の配送に限られる。
    state: tokio::sync::Mutex<ObjectModeVideoState>,
}

/// [`ObjectModeVideo`] がロックで保護する状態
struct ObjectModeVideoState {
    /// Group ごとの Object ID 順の並べ替えバッファ
    reorder: VideoObjectReorderBuffer<ObjectModeVideoObject>,
    /// 購読で共有する映像の復号器
    ///
    /// 再生しない場合と、復号器を生成できなかった場合は `None`。
    decoder: Option<decoder::VideoDecoder>,
}

impl ObjectModeVideo {
    /// stream mapping と映像の設定から作る
    ///
    /// `object` モードで再生する場合は、購読で共有する復号器をここで 1 つ作る。
    /// 復号器を生成できない場合は警告を残して復号なしで動く (録画は続く)。起動時の
    /// 復号器の確認 (`run`) が再生時にエラーにするため、通常はここで失敗しない。
    fn new(mapping: StreamMapping, playback: bool, codec: Option<&str>) -> Self {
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
        }
    }

    /// object モードかどうか
    fn is_object_mode(&self) -> bool {
        self.mapping == StreamMapping::Object
    }

    /// session 移行の直前に並べ替えの状態を捨てる
    ///
    /// 旧 session の Object を配送すると、新しい session の復号順の判定を古い位置で
    /// 汚すためである。復号器は同じコーデックを続けて復号できるため残す。
    async fn reset(&self) {
        self.state.lock().await.reorder.reset();
    }

    /// ライブの Object を並べ替えへ追加し、復号へ渡してよい Object を順に流す
    ///
    /// 戻り値は配送の結果である。`MalformedTrack` / `Terminated` は呼び出し側が読み取りを
    /// 打ち切る必要がある。
    async fn deliver_object(
        &self,
        object: ObjectModeVideoObject,
        delivery: &VideoObjectDelivery<'_>,
    ) -> VideoDelivery {
        // キーフレームと Gap を読めない Object は並べ替えへ入れない (書式違反は録画と復号の
        // 経路と同じ扱いにする)
        let metadata =
            match VideoReorderMetadata::from_properties(object.properties_bytes.as_deref()) {
                Ok(metadata) => metadata,
                Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
            };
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
        Self::release(&mut state, result, delivery, 0).await
    }

    /// 映像の FETCH 応答の Object を、ライブと同じ復号器で復号する
    ///
    /// FETCH 応答は Object ID 順に届く (draft-ietf-moq-transport-23 §2.3 / §11.4)。FETCH で
    /// 渡した位置をライブの起点として記録し
    /// ([`VideoObjectReorderBuffer::observe_fill`])、ライブの delta が FETCH の続きから
    /// 復号できるようにする。FETCH より先に届いたライブの delta は、FETCH で参照が揃った
    /// 時点で FETCH の Object の後に渡す。復号してよいかの最終判定は、ライブと同じく
    /// 復号順の判定 ([`VideoDecodeOrder`]) が行う。
    async fn deliver_fetched_object(
        &self,
        group_id: u64,
        object_id: u64,
        properties_bytes: Option<&[u8]>,
        payload: &[u8],
        delivery: &VideoObjectDelivery<'_>,
    ) -> VideoDelivery {
        let metadata = match VideoReorderMetadata::from_properties(properties_bytes) {
            Ok(metadata) => metadata,
            Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
        };
        let mut state = self.state.lock().await;
        let result = state.reorder.observe_fill(
            group_id,
            object_id,
            metadata.is_key_frame,
            metadata.prior_object_id_gap,
            crate::wall_clock_us(),
        );
        let frames = match deliver_video_object(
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
        };
        Self::release(&mut state, result, delivery, frames).await
    }

    /// 並べ替えの結果を配送する
    ///
    /// 渡してよい Object は順に復号する。捨てた Object は復号も録画もしない。どちらも
    /// 移行後の再購読に使う位置は進める (捨てた Object を移行先から取り直しても、同じ理由で
    /// 捨てることになるため)。`frames` はそれまでに復号したフレーム数である。
    async fn release(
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
            // 移行後の再購読に使う位置は、復号順の判定より前に記録する (購読の境界以下でも
            // 受信済みとして再開位置を進める。既存の group モードと同じ規則)
            record_last_location(
                delivery.last_received_locations,
                TrackKind::Video,
                Location {
                    group_id: object.group_id,
                    object_id: object.object_id,
                },
            );
            let result = deliver_video_object(
                object.group_id,
                object.object_id,
                object.value.properties_bytes.as_deref(),
                &object.value.payload,
                state.decoder.as_mut(),
                delivery,
            )
            .await;
            match result {
                VideoDelivery::Delivered(delivered) => frames += delivered,
                other => return other,
            }
        }
        VideoDelivery::Delivered(frames)
    }
}

/// object モードの 1 本の Subgroup ストリームから映像 Object を取り出して配送する
///
/// Subgroup ストリームの Object はすべて同じ Group に属する
/// (draft-ietf-moq-transport-23 §2.2 (Subgroups))。publisher は `object` モードで 1 Object を
/// 1 Subgroup に載せるが、この関数は 1 本に複数の Object が載る場合も受け付ける。
/// 並べ替えと復号器の共有は [`ObjectModeVideo`] が担う。
async fn decode_object_mode_video_stream(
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
            SubgroupObjectRead::Ended => return frames,
            SubgroupObjectRead::DecodeFailed(e) => {
                tracing::warn!("Failed to decode object: {e}");
                return frames;
            }
            SubgroupObjectRead::RegisterFailed(e) => {
                tracing::warn!("Failed to register video object: {e}");
                return frames;
            }
            SubgroupObjectRead::ReadFailed(e) => {
                log_failure(
                    format_args!("Failed to read object: {e}"),
                    is_transport_session_end(&e),
                );
                return frames;
            }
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
async fn decode_video_stream(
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
    let mut frames: u64 = 0;
    loop {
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
            SubgroupObjectRead::Ended => return frames,
            SubgroupObjectRead::DecodeFailed(e) => {
                tracing::warn!("Failed to decode object: {e}");
                return frames;
            }
            SubgroupObjectRead::RegisterFailed(e) => {
                tracing::warn!("Failed to register video object: {e}");
                return frames;
            }
            SubgroupObjectRead::ReadFailed(e) => {
                log_failure(
                    format_args!("Failed to read object: {e}"),
                    is_transport_session_end(&e),
                );
                return frames;
            }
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
        // 配送は live の Subgroup stream と FETCH 応答 stream で同じ関数を通す。LOCMAF の
        // track は Object payload が LOCMAF の要素列であるため、sample 単位の配送経路へ流す
        let delivered = if let Some(receiver) = locmaf_receiver.as_mut() {
            let unsupported = context
                .locmaf
                .as_ref()
                .expect("the receiver is created from the LOCMAF state")
                .unsupported;
            deliver_locmaf_video_object(
                group_id,
                object.object_id,
                object.properties_bytes.as_deref(),
                &payload,
                receiver,
                video_decoder.as_deref_mut(),
                delivery,
                unsupported,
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
async fn wait_until_video_deliverable(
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
enum VideoDelivery {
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
fn video_delivery_on_properties_error(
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
async fn deliver_video_object(
    group_id: u64,
    object_id: u64,
    properties_bytes: Option<&[u8]>,
    payload: &[u8],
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
        Ok(config) => config,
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

/// LOCMAF の映像 Object 1 つを sample 単位の配送経路へ流す
///
/// draft-einarsson-moq-locmaf-02 §7 / §9 / §15: Object を [`LocmafGroupReceiver`] で
/// CMAF chunk に戻して demux し、得た sample を 1 sample ずつ復号・送出・録画する。判定と
/// 時刻付けの規則は LOC 経路 ([`deliver_video_object`]) と同じである。
///
/// - 録画は復号の可否に関わらず行う
/// - キーフレームの判定は demux した sample の `keyframe` を使う (§16)
/// - 表示時刻は sample の DTS を CMAF Header の timescale でマイクロ秒に換算する (§16)
/// - 復号順の判定には既存の [`VideoDecodeOrder`] を使い、Prior Object ID Gap は Object
///   Properties から読む (§10.9 (Prior Object ID Gap)。無ければ 0)
/// - composition time offset が 0 でない sample を検出したら、その track を対応外にして
///   [`RecorderSender::abandon_video`] で録画器へ伝える
#[expect(clippy::too_many_arguments)]
async fn deliver_locmaf_video_object(
    group_id: u64,
    object_id: u64,
    properties_bytes: Option<&[u8]>,
    payload: &[u8],
    receiver: &mut LocmafGroupReceiver,
    video_decoder: Option<&mut decoder::VideoDecoder>,
    delivery: &VideoObjectDelivery<'_>,
    unsupported: &crate::locmaf::LocmafUnsupportedTrack,
) -> VideoDelivery {
    if unsupported.is_marked() {
        // 対応外になった track の Object は、読み捨てるだけで復号も録画もしない
        return VideoDelivery::Delivered(0);
    }
    let samples = match receiver.accept_object(object_id, payload) {
        LocmafObjectOutcome::Samples(samples) => samples,
        LocmafObjectOutcome::Dropped => return VideoDelivery::Delivered(0),
        LocmafObjectOutcome::UnsupportedCompositionOffset => {
            if unsupported.mark() {
                tracing::error!(
                    "The LOCMAF video track uses non-zero composition time offsets, which this subscriber does not support; discarding the track (group={group_id}, object={object_id})"
                );
                if let Some(recorder) = delivery.recorder {
                    recorder.abandon_video();
                }
            }
            return VideoDelivery::Delivered(0);
        }
    };
    if samples.is_empty() {
        return VideoDelivery::Delivered(0);
    }

    let timescale = receiver.track().track_defaults().timescale;
    // 録画は復号の可否に関わらず行う (LOC 経路と同じ)
    if let Some(recorder) = delivery.recorder {
        record_locmaf_video_samples(recorder, &samples, timescale);
    }
    // 再生しない指定と、表示待ちの超過でデコードをスキップする場合は復号器が無い
    let Some(video_decoder) = video_decoder else {
        return VideoDelivery::Delivered(0);
    };

    // Prior Object ID Gap は Object Properties から読む (Property が無ければ 0)
    let prior_object_id_gap = match prior_object_id_gap_of(properties_bytes) {
        Ok(gap) => gap,
        Err(e) => return video_delivery_on_properties_error(delivery.termination_tx, &e),
    };
    // chunk の先頭 sample がキーフレームかどうかで Object の種別を決める。LOCMAF は 1 Object
    // が 1 CMAF chunk であり、full chunk の先頭がキーフレームである (§3 / §7.1)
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
            "Skipping a LOCMAF video object (group={group_id}, object={object_id}, reason={reason:?})",
        );
        return VideoDelivery::Delivered(0);
    }

    // 購読の境界以下でも復号は行う。境界以降のフレームが境界以下のフレームを参照しうる
    // ためである (LOC 経路と同じ)。判定は復号の後、`frame_tx` への送出前に行う
    let video_config = receiver.track().video_config();
    let mut decoded_samples = Vec::new();
    for sample in &samples {
        let decoded = tokio::task::block_in_place(|| {
            decode_video_frames(&sample.data, video_config, video_decoder)
        });
        decoded_samples.push((
            decoded,
            decode_time_us(sample.decode_time, timescale),
            crate::wall_clock_us(),
        ));
    }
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
            "Skipping LOCMAF video display before the subscription boundary (group={group_id}, object={object_id}, boundary={boundary:?})",
        );
        return VideoDelivery::Delivered(0);
    }
    let mut frames = 0;
    for (decoded, timestamp_us, decoded_us) in decoded_samples {
        frames += send_decoded_frames(
            decoded,
            Some(timestamp_us),
            TimestampKind::MediaTime,
            decoded_us,
            delivery.sink,
        );
    }
    VideoDelivery::Delivered(frames)
}

/// LOCMAF の映像 sample を 1 sample ずつ録画器へ送る
///
/// 録画器のトラックタイムスケールはマイクロ秒 (1,000,000) 固定であるため、DTS を
/// マイクロ秒へ換算した値をタイムスタンプとして渡す。composition time offset は書かない
/// (LOCMAF の映像は届いた順 (復号順) に表示される)。
///
/// 録画する track に保護されたものが含まれる場合は fragmented MP4 で書くため、sample を
/// chunk 単位の [`FragmentedSample`] として渡す。このとき timestamp / duration はソースの
/// CMAF chunk の値をそのまま使い、マイクロ秒へ換算しない。
fn record_locmaf_video_samples(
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

/// LOCMAF の音声 sample を録画器へ送る
///
/// 非 fragmented の経路では 1 sample ずつマイクロ秒へ換算して渡す。fragmented の経路では
/// chunk 単位の [`FragmentedSample`] として渡し、timestamp / duration はソースの CMAF
/// chunk の値をそのまま使う。
fn record_locmaf_audio_samples(
    recorder: &RecorderSender,
    samples: &[LocmafSample],
    timescale: u32,
) {
    if recorder.is_fragmented() {
        recorder.fragmented_chunk(TrackId::Audio, timescale, fragmented_samples(samples));
        return;
    }
    for sample in samples {
        let timestamp_us = decode_time_us(sample.decode_time, timescale);
        recorder.audio(AudioSample {
            timestamp: Some(u64::try_from(timestamp_us).unwrap_or(u64::MAX)),
            timescale: Some(1_000_000),
            // CMAF Header の sample entry を録画器が持つため、sample ごとの設定は不要
            config: AudioConfigState::None,
            data: sample.data.clone(),
        });
    }
}

/// LOCMAF の sample 列を fragmented MP4 用の sample 列へ写す
///
/// CENC の per-sample 情報は demux した `Sample::encryption_info` をそのまま写す。保護された
/// track では全 sample が `Some` であり、`cbcs` の full-sample 暗号化 + constant IV では
/// 全フィールドが空の `Some` になる (draft-einarsson-moq-locmaf-02 §15.8)。
fn fragmented_samples(samples: &[LocmafSample]) -> Vec<FragmentedSample> {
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
fn decode_video_frames(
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
fn send_decoded_frames(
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
type ExtractResult<T> = std::result::Result<T, MessageError>;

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
fn extract_video_config(properties_bytes: Option<&[u8]>) -> ExtractResult<Option<Vec<u8>>> {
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
fn extract_timestamp_timescale(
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
fn extract_video_keyframe(properties_bytes: Option<&[u8]>) -> ExtractResult<Option<bool>> {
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
fn is_video_keyframe(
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
fn record_video_object(
    recorder: &RecorderSender,
    properties_bytes: Option<&[u8]>,
    video_config: Option<&[u8]>,
    payload: &[u8],
) -> ExtractResult<()> {
    let keyframe = is_video_keyframe(properties_bytes, video_config)?;
    let (timestamp, timescale) = extract_timestamp_timescale(properties_bytes)?;
    recorder.video(VideoSample {
        timestamp,
        timescale,
        keyframe,
        config: video_config.map(<[u8]>::to_vec),
        data: payload.to_vec(),
    });
    Ok(())
}

/// audio object を録画用に writer へ送る
///
/// Audio Config の中身はコーデック依存 (draft-ietf-moq-loc-05 §2.3.3.1 (Audio Config)) の
/// ため、codec 種別に応じて OpusHead / AudioSpecificConfig として解釈する。解析できない
/// 設定は [`AudioConfigState::Invalid`] として渡し、録画器が「未観測」と取り違えないようにする。
fn record_audio_object(
    recorder: &RecorderSender,
    timestamp: Option<u64>,
    timescale: Option<u64>,
    audio_config: Option<&[u8]>,
    codec: AudioCodecKind,
    payload: &[u8],
) {
    recorder.audio(AudioSample {
        timestamp,
        timescale,
        config: parse_audio_config(codec, audio_config),
        data: payload.to_vec(),
    });
}

/// 受信の入口で測った入力の遅れ (マイクロ秒) を求める
///
/// Object の到着の壁時計 − LOC TIMESTAMP である。受信側の追いつき
/// ([`shiguredo_moqt::playout::catch_up`]) が、復号の出力の遅れからこの値を引いた
/// 「復号が足している遅れ」で復号器を作り直すかどうかを決める。経路が遅いだけの状態では
/// この値も同じだけ上がるため作り直さず、受信側が溜めたまま戻らない状態 (この値は健全で
/// 出力の遅れだけが大きい) で作り直す。
///
/// 壁時計の TIMESTAMP を持つ音でだけ測れる。判定は [`loc_timestamp_us`] と同じ規則
/// (Timescale が無いか 0 なら Timestamp は Unix epoch からのマイクロ秒である) に従う。
/// TIMESTAMP が無い音は表示の時刻を決められず、Timescale がある音はメディア時刻であり
/// 壁時計と対応しないため、どちらも `None` を返す。`None` のときの判定は出力の遅れを
/// そのまま使う (入力の遅れを導入する前と同じ挙動)。
///
/// `timestamp` と `timescale` は LOC の Timestamp / Timescale (無い場合は `None`)、
/// `arrival_us` は Object の到着の壁時計 (マイクロ秒)、`pts_us` は TIMESTAMP から求めた
/// 時刻 (マイクロ秒) である。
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
fn log_audio_end_to_end_lag(arrival_us: i64, lag_us: i64) {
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

fn receive_input_lag_us(
    timestamp: Option<u64>,
    timescale: Option<u64>,
    arrival_us: i64,
    pts_us: i64,
) -> Option<i64> {
    // TIMESTAMP が無い音では測れない
    timestamp?;
    if matches!(timescale, Some(timescale) if timescale > 0) {
        // Timescale がある音はメディア時刻であり、壁時計の到着と対応しない
        return None;
    }
    Some(arrival_us.saturating_sub(pts_us))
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
fn extract_audio_config(properties_bytes: Option<&[u8]>) -> ExtractResult<Option<Vec<u8>>> {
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
fn validate_audio_config(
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
fn should_sleep_after_datagram_batch(batch_len: usize) -> bool {
    batch_len == 0
}

/// 受信した OBJECT_DATAGRAM をメディアとしてどう扱うか
enum DatagramAction<'a> {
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
/// `locmaf_video` / `locmaf_audio` は、購読している映像 / 音声の track が LOCMAF packaging
/// かどうかを表す。LOCMAF は Datagram Delivery Mode を使わない MUST NOT があるため
/// (draft-einarsson-moq-locmaf-02 §3)、LOCMAF の track の datagram はメディアとして扱わない。
fn plan_datagram<'a>(
    raw: &'a [u8],
    track_map: &HashMap<u64, TrackKind>,
    locmaf_video: bool,
    locmaf_audio: bool,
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
    match track_map.get(&datagram.track_alias) {
        Some(TrackKind::Audio) if locmaf_audio => DatagramAction::Locmaf {
            track_alias: datagram.track_alias,
        },
        Some(TrackKind::Video) if locmaf_video => DatagramAction::Locmaf {
            track_alias: datagram.track_alias,
        },
        Some(TrackKind::Audio) => DatagramAction::DeliverAudio {
            datagram,
            payload: &raw[header_len..],
        },
        Some(TrackKind::Video | TrackKind::Catalog) => DatagramAction::Unsupported {
            track_alias: datagram.track_alias,
        },
        // SUBSCRIBE_TRACKS 由来の購読は再生・録画に使わない
        Some(TrackKind::Discard) => DatagramAction::Ignore,
        // 未知の alias は Session が Accepted にしないため到達しない
        None => DatagramAction::Ignore,
    }
}

/// 音声の Subgroup stream を処理するときに使う購読の状態
///
/// `header` は Group ID と Track Alias を持つ Subgroup ヘッダである。音声の配送は
/// [`AudioDelivery`] が担い、track ごとに最後に受信した位置は stream task 間で共有する。
struct AudioSubgroupContext<'a> {
    /// この stream の Subgroup ヘッダ
    header: &'a SubgroupHeader,
    /// 音声 Object の配送経路
    delivery: &'a AudioDelivery<'a>,
    /// track ごとに最後に受信した Object の位置
    last_received_locations: &'a std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// LOCMAF の音声 track の再構成情報 (loc packaging の track は `None`)
    locmaf: Option<Arc<LocmafTrack>>,
    /// LOCMAF の音声 track が対応外になったことを共有する状態
    locmaf_unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
}

/// 1 本の audio subgroup ストリームから音声パケットを順次デコードする
///
/// LOC draft-ietf-moq-loc-05 §4.1 (Application with one audio track) では「1 audio chunk = 1
/// Object = 1 Group」と例示されているが、防御的に subgroup 内の object をすべて処理する。
///
/// 配送 (録画、Audio Config の検証、デコード、フレーム送出) は [`AudioDelivery::deliver`] が
/// 行う。datagram で届く音声も同じ関数を通る。
async fn decode_audio_stream(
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
        .locmaf
        .as_ref()
        .map(|track| LocmafGroupReceiver::new(std::sync::Arc::clone(track)));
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
            if let Some(unsupported) = context.locmaf_unsupported.as_ref()
                && unsupported.is_marked()
            {
                // 対応外になった track の Object は読み捨てる
                continue;
            }
            let track = context
                .locmaf
                .as_ref()
                .expect("the receiver is created from the LOCMAF track");
            let timescale = track.track_defaults().timescale;
            match receiver.accept_object(object.object_id, &payload) {
                LocmafObjectOutcome::Samples(samples) => {
                    if !delivery
                        .deliver_locmaf_object(
                            location,
                            &samples,
                            timescale,
                            audio_decoder.as_deref_mut(),
                        )
                        .await
                    {
                        return chunks;
                    }
                }
                LocmafObjectOutcome::Dropped => {}
                LocmafObjectOutcome::UnsupportedCompositionOffset => {
                    let unsupported = context
                        .locmaf_unsupported
                        .as_ref()
                        .expect("the LOCMAF audio state carries the unsupported state");
                    if unsupported.mark() {
                        tracing::error!(
                            "The LOCMAF audio track uses non-zero composition time offsets, which this subscriber does not support; discarding the track (location={location:?})"
                        );
                    }
                }
            }
            chunks += 1;
            continue;
        }
        if !delivery
            .deliver(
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

/// FETCH 応答 stream の配送先
///
/// 自側が FETCH を発行するのは映像と catalog (catalog 購読の fill fetch) だけである。音声の
/// 明示 FETCH は発行しないため、音声を配送先に持たないことを型で保証する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchTarget {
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
enum FetchStreamAction {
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
fn fetch_stream_action(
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
async fn read_fetch_entry(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    decoder: &mut FetchStreamDecoder,
) -> Result<Option<(DecodedFetchEntry, Vec<u8>)>> {
    loop {
        let entry = match decoder.try_decode_entry()? {
            Some(entry) => entry,
            None => match receive_registered_stream_data_outcome(stream, data_plane, stream_id)
                .await?
            {
                RegisteredStreamData::Data(data) => {
                    decoder.push(&data);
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
                    RegisteredStreamData::Data(data) => decoder.push(&data),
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
            _ => Vec::new(),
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
fn log_fetch_boundary(stream_num: u64, entry: &DecodedFetchEntry) {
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
async fn read_video_fetch_stream(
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
            } => {
                // 同じ Group ID の間は同じ再構成状態を使い、Group ID が変わったら前の状態を
                // 捨てる (draft-einarsson-moq-locmaf-02 §3)
                let receiver = groups.receiver_for(obj.group_id);
                deliver_locmaf_video_object(
                    obj.group_id,
                    obj.object_id,
                    obj.properties_bytes.as_deref(),
                    &payload,
                    receiver,
                    decoder.as_deref_mut(),
                    delivery,
                    unsupported,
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
fn video_fetch_stream_needs_cleanup(delivery: VideoDelivery) -> bool {
    matches!(delivery, VideoDelivery::MalformedTrack)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shiguredo_moqt::error::{PUBLISH_DONE_GOING_AWAY, PUBLISH_DONE_TRACK_ENDED};
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_RENDEZVOUS_TIMEOUT,
    };
    use shiguredo_moqt::msf::{MsfCatalog, MsfPackaging, parse_catalog_namespace};
    use shiguredo_moqt::stream::subgroup::SubgroupIdMode;
    use shiguredo_moqt::stream::subgroup::SubgroupObject;

    /// `Subscriber` 引き取りの処理分類を固定する
    ///
    /// 検出元 (自分の再試行で `Accepted` を観測した task) は、session は受理済みの stream に
    /// 対する 2 度目の SUBGROUP_HEADER を UNEXPECTED_MESSAGE (0x303) で拒否するため、
    /// 常に再試行せずに復帰する。検出先は自分の再試行結果で処理を決める。
    mod pending_subscriber_action_tests {
        use super::*;

        /// 検出元は再試行結果が既に定まっていない case でも復帰すること
        #[test]
        fn detected_self_resumes_without_retry() {
            assert!(
                matches!(
                    pending_subscriber_action(true, None),
                    PendingSubscriberAction::Resume
                ),
                "検出元は再試行せず復帰すること"
            );
        }

        /// 検出先が Accept したなら復帰すること
        #[test]
        fn cross_wake_with_accepted_resumes() {
            assert!(
                matches!(
                    pending_subscriber_action(false, Some(&PendingSubscriberRetry::Accepted)),
                    PendingSubscriberAction::Resume
                ),
                "自分の再試行の受理では復帰すること"
            );
        }

        /// 検出先が未知 alias なら task ローカルの保留継続になること
        #[test]
        fn cross_wake_with_unknown_alias_holds_locally() {
            assert!(
                matches!(
                    pending_subscriber_action(
                        false,
                        Some(&PendingSubscriberRetry::UnknownTrackAlias)
                    ),
                    PendingSubscriberAction::HoldLocal
                ),
                "未知 alias で保留を続けること"
            );
        }

        /// 検出先が破棄判定なら会計を閉じること
        #[test]
        fn cross_wake_with_discard_aborts() {
            assert!(
                matches!(
                    pending_subscriber_action(false, Some(&PendingSubscriberRetry::Discarded)),
                    PendingSubscriberAction::AbortDiscard
                ),
                "Discarded は会計を閉じて破棄すること"
            );
            assert!(
                matches!(
                    pending_subscriber_action(false, Some(&PendingSubscriberRetry::FilteredOut)),
                    PendingSubscriberAction::AbortDiscard
                ),
                "FilteredOut は会計を閉じて破棄すること"
            );
        }

        /// 検出先の再試行がエラーのときは会計を閉じずに破棄すること
        #[test]
        fn cross_wake_with_error_discards_quietly() {
            assert!(
                matches!(
                    pending_subscriber_action(
                        false,
                        Some(&PendingSubscriberRetry::Error(
                            "subgroup header received for unknown stream id".to_string()
                        ))
                    ),
                    PendingSubscriberAction::DiscardQuietly
                ),
                "エラーは会計を閉じずに破棄すること (既存の Err 分岐と同じ)"
            );
        }

        /// 検出先で再試行が行われていない (誤用) のときは破棄に倒すこと
        #[test]
        fn cross_wake_without_retry_discards_quietly() {
            assert!(
                matches!(
                    pending_subscriber_action(false, None),
                    PendingSubscriberAction::DiscardQuietly
                ),
                "再試行の無い検出先は破棄に倒すこと"
            );
        }
    }

    /// 保持ループの終端観測の処理分類を固定する
    ///
    /// FIN は保持を継続する (`draft-ietf-moq-transport-23` §3.1.3.1 の保持の目的を FIN 済み
    /// stream でも果たす)。RESET_STREAM と Session の STOP_SENDING 指示は stream の内容が
    /// 欠けている可能性があるため既存どおり abort する。
    mod pending_hold_end_decision_tests {
        use super::*;

        /// FIN は保持を継続すること
        #[test]
        fn fin_keeps_holding() {
            assert!(
                matches!(
                    pending_hold_end_decision(Some(&RequestStreamEnd::Fin)),
                    PendingHoldEnd::KeepHoldingWithFin
                ),
                "FIN は保持を継続すること"
            );
        }

        /// RESET_STREAM は既存どおり abort すること
        #[test]
        fn reset_aborts() {
            assert!(
                matches!(
                    pending_hold_end_decision(Some(&RequestStreamEnd::Reset {
                        error_code: None,
                        reliable_size: None,
                    })),
                    PendingHoldEnd::AbortDiscard
                ),
                "RESET_STREAM は abort すること"
            );
        }

        /// Session の STOP_SENDING 指示 (end が None) は既存どおり abort すること
        #[test]
        fn stop_sending_indication_aborts() {
            assert!(
                matches!(
                    pending_hold_end_decision(None),
                    PendingHoldEnd::AbortDiscard
                ),
                "STOP_SENDING 指示は abort すること"
            );
        }
    }

    use shiguredo_moqt::error::SESSION_MALFORMED_KEY_VALUE;
    use shiguredo_moqt::loc::LocProperty;
    use shiguredo_opus::{Application, Encoder, EncoderConfig, FrameDuration};

    /// track ごとの最後の Location は最大値を残すこと
    ///
    /// Group Order が降順の publisher や、FETCH で古い Object が後から届く場合に備え、
    /// 単純な代入ではなく最大値を残す。
    #[test]
    fn last_received_locations_keep_the_maximum_per_track() {
        let mut locations = LastReceivedLocations::default();
        assert_eq!(
            locations.get(TrackKind::Video),
            None,
            "初期値は None であること"
        );

        locations.record(
            TrackKind::Video,
            Location {
                group_id: 3,
                object_id: 5,
            },
        );
        locations.record(
            TrackKind::Video,
            Location {
                group_id: 3,
                object_id: 2,
            },
        );
        assert_eq!(
            locations.get(TrackKind::Video),
            Some(Location {
                group_id: 3,
                object_id: 5,
            }),
            "同じ Group では Object ID の最大値を残すこと"
        );

        locations.record(
            TrackKind::Audio,
            Location {
                group_id: 1,
                object_id: 0,
            },
        );
        assert_eq!(
            locations.get(TrackKind::Audio),
            Some(Location {
                group_id: 1,
                object_id: 0,
            }),
            "track ごとに独立して記録すること"
        );
        assert_eq!(
            locations.get(TrackKind::Video),
            Some(Location {
                group_id: 3,
                object_id: 5,
            }),
            "他の track の記録で上書きしないこと"
        );
        assert_eq!(
            locations.get(TrackKind::Catalog),
            None,
            "記録していない track は None のままであること"
        );
    }

    /// 移行時に音声の購読境界だけを「最後に受信した Location」へ更新すること
    ///
    /// 移行先の購読はその位置を Location Filter の Absolute Start にして張り直すため、
    /// 境界と同じ位置だけが再送される。移行中に抜けた Object (境界より後) は live として
    /// 通り、移行前の音声は再生し直さない。
    ///
    /// 送出済みの位置と TIMESTAMP、直近の Object の記憶は維持する
    /// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters)
    /// / §9.19.9 (LOCATION FILTER Parameter) Table 6。draft 由来の仕様であり将来変更
    /// されうる)。
    #[test]
    fn audio_delivery_order_reset_for_migration_updates_only_the_boundary() {
        let mut order = AudioDeliveryOrder::new(Some(Location {
            group_id: 1,
            object_id: 0,
        }));
        // 旧 session で位置 5 の音声を送出済みにしておく
        let last_received = Location {
            group_id: 5,
            object_id: 0,
        };
        assert!(
            !order.is_before_boundary(Some(last_received)),
            "旧 session の境界より後であること"
        );
        assert!(
            !order.is_duplicate(Some(last_received)),
            "初めて見る位置であること"
        );
        assert_eq!(
            order.admit(Some(last_received), Some(50_000)),
            AudioDeliveryAdmission::Deliver,
            "旧 session では送出済みであること"
        );
        assert_eq!(order.last_pts_us(), Some(50_000));

        // 移行では最後に受信した位置を新しい境界にする
        order.reset_for_migration(Some(last_received));
        assert_eq!(
            order.boundary(),
            Some(last_received),
            "境界を最後に受信した位置へ更新すること"
        );
        assert_eq!(
            order.last_pts_us(),
            Some(50_000),
            "送出済みの TIMESTAMP を維持すること"
        );
        assert_eq!(
            order.last_location,
            Some(last_received),
            "送出済みの位置を維持すること"
        );
        assert!(
            order.is_duplicate(Some(last_received)),
            "直近に届いた Object の記憶を維持すること"
        );

        // 境界と同じ位置 (Absolute Start の再送) は境界以下として落とす
        assert!(
            order.is_before_boundary(Some(last_received)),
            "境界と同じ位置は再送されても落とすこと"
        );

        // 移行中に抜けた位置は送出すること
        let gap = Location {
            group_id: 6,
            object_id: 0,
        };
        assert!(
            !order.is_before_boundary(Some(gap)),
            "移行中に抜けた位置は境界より後であること"
        );
        assert_eq!(
            order.admit(Some(gap), Some(60_000)),
            AudioDeliveryAdmission::Deliver,
            "移行中に抜けた音声を送出すること"
        );

        // 位置が分からない場合は、移行後も TIMESTAMP で遅着を判定する
        assert_eq!(
            order.admit(None, Some(55_000)),
            AudioDeliveryAdmission::Stale,
            "送出済みの TIMESTAMP より古い Object は落とすこと"
        );
    }

    /// request stream の GOAWAY が対象とする track を Request ID で判定すること
    #[test]
    fn goaway_request_kind_matches_the_request_id() {
        assert_eq!(
            goaway_request_kind(1, Some(1), Some(2), Some(3)),
            Some(TrackKind::Catalog),
            "catalog の Request ID を判定できること"
        );
        assert_eq!(
            goaway_request_kind(2, Some(1), Some(2), Some(3)),
            Some(TrackKind::Video),
            "映像の Request ID を判定できること"
        );
        assert_eq!(
            goaway_request_kind(3, Some(1), Some(2), Some(3)),
            Some(TrackKind::Audio),
            "音声の Request ID を判定できること"
        );
        assert_eq!(
            goaway_request_kind(4, Some(1), Some(2), Some(3)),
            None,
            "未知の Request ID は判定できないこと"
        );
        assert_eq!(
            goaway_request_kind(2, Some(1), None, None),
            None,
            "購読していない track の Request ID は判定できないこと"
        );
        assert_eq!(
            goaway_request_kind(0, None, Some(0), None),
            Some(TrackKind::Video),
            "catalog が恒久終了している場合は照合対象から外すこと (移行先で media request id 0 との衝突を防ぐ)"
        );
    }

    /// Malformed Track の終端では購読だけを恒久終了の対象にすること
    ///
    /// FETCH の終端は同じ Track の購読の終端と別のイベントで届く。FETCH を購読として
    /// 扱うと、まだ処理していない購読の終端を先に記録してしまう。
    #[test]
    fn malformed_track_subscription_kind_matches_only_subscriptions() {
        assert_eq!(
            malformed_track_subscription_kind(2, RequestKind::Subscribe, Some(1), Some(2), Some(3)),
            Some(TrackKind::Video),
            "購読の Request ID を判定できること"
        );
        assert_eq!(
            malformed_track_subscription_kind(4, RequestKind::Fetch, Some(1), Some(2), Some(3)),
            None,
            "FETCH は恒久終了の対象にしないこと"
        );
        assert_eq!(
            malformed_track_subscription_kind(9, RequestKind::Subscribe, Some(1), Some(2), Some(3)),
            None,
            "既に状態から外れた Request ID は対象にしないこと"
        );
    }

    /// request stream の GOAWAY が FETCH の Request ID も対象にできること
    ///
    /// FETCH は応答の配送先を持たないため、購読の Request ID との照合では判定できない。
    /// 再発行に必要な指定を保持する対応表で判定する。購読と FETCH の両方に同じ Request ID が
    /// 現れることは Session の採番では起きないが、照合の優先順位を固定しておく。
    #[test]
    fn goaway_request_target_matches_fetches() {
        let fetch_request = FetchRequestTarget {
            target: SubscribeTarget {
                namespace: TrackNamespace::new(vec![b"live".to_vec()])
                    .expect("名前空間を作れること"),
                track_name: b"video".to_vec(),
            },
            parameters: MessageParameters::new(),
        };
        let mut fetch_requests = HashMap::new();
        fetch_requests.insert(9, fetch_request);
        assert_eq!(
            goaway_request_target(1, Some(1), Some(2), Some(3), &fetch_requests),
            Some(GoawayRequestTarget::Subscribe(TrackKind::Catalog)),
            "購読の Request ID を購読として判定すること"
        );
        assert_eq!(
            goaway_request_target(9, Some(1), Some(2), Some(3), &fetch_requests),
            Some(GoawayRequestTarget::Fetch),
            "FETCH の Request ID を FETCH として判定すること"
        );
        assert_eq!(
            goaway_request_target(4, Some(1), Some(2), Some(3), &fetch_requests),
            None,
            "どちらの対応表にも無い Request ID は判定できないこと"
        );
        assert_eq!(
            goaway_request_target(2, Some(1), Some(2), Some(3), &fetch_requests),
            Some(GoawayRequestTarget::Subscribe(TrackKind::Video)),
            "購読と FETCH の両方に一致する場合は購読を優先すること"
        );
    }

    /// side session を共有するキーが接続先の違いを区別すること
    ///
    /// 同じ URL を指す request だけが 1 本の side session を共有する。authority / path /
    /// fragment のどれかが違えば別の session になる (`same_session_url` と同じ比較対象)。
    #[test]
    fn side_session_url_key_identifies_the_connection_target() {
        let base = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
            .expect("URL をパースできること");
        let same = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
            .expect("同じ URL をパースできること");
        assert_eq!(
            side_session_url_key(&base),
            side_session_url_key(&same),
            "同じ接続先は同じキーになること"
        );
        assert!(
            !side_session_url_key(&base).contains("moq-example--video"),
            "fragment の値をキーに含めないこと (cat の認可トークンをログに出さない)"
        );
        let other_fragment = parse_url("moqt://relay.example:443/live#msf:moq-example--audio")
            .expect("別 fragment の URL をパースできること");
        assert_ne!(
            side_session_url_key(&base),
            side_session_url_key(&other_fragment),
            "fragment が異なる URL は別の side session にすること"
        );
        let other_path = parse_url("moqt://relay.example:443/other#msf:moq-example--video")
            .expect("別 path の URL をパースできること");
        assert_ne!(
            side_session_url_key(&base),
            side_session_url_key(&other_path),
            "path が違えば別のキーになること"
        );
        let other_authority = parse_url("moqt://relay.example:444/live#msf:moq-example--video")
            .expect("別ポートの URL をパースできること");
        assert_ne!(
            side_session_url_key(&base),
            side_session_url_key(&other_authority),
            "authority が違えば別のキーになること"
        );
        let other_fragment = parse_url("moqt://relay.example:443/live#msf:moq-example--audio")
            .expect("別 fragment の URL をパースできること");
        assert_ne!(
            side_session_url_key(&base),
            side_session_url_key(&other_fragment),
            "fragment が違えば別のキーになること"
        );
        let no_fragment = parse_url("moqt://relay.example:443/live")
            .expect("fragment 無しの URL をパースできること");
        assert_eq!(
            side_session_url_key(&no_fragment),
            "moqt://relay.example:443/live",
            "fragment が無いときは path までをキーにすること"
        );
    }

    /// query の認可トークンをキーに含めないこと
    ///
    /// query は認可トークンを含み得るため、キーにはハッシュだけを入れる。query が異なる URL は
    /// 別の side session にするため、キーも異ならせる。
    #[test]
    fn side_session_url_key_hides_query_tokens() {
        let base =
            parse_url("moqt://relay.example:443/live?token=SECRETVALUE#msf:moq-example--video")
                .expect("URL をパースできること");
        let key = side_session_url_key(&base);
        assert!(
            !key.contains("SECRETVALUE"),
            "キーに query の実値を含めないこと: {key}"
        );
        // query が無い場合との区別と、query 違いの区別
        let no_query = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
            .expect("query 無しの URL をパースできること");
        assert_ne!(
            key,
            side_session_url_key(&no_query),
            "query の有無を区別すること"
        );
        let other_query =
            parse_url("moqt://relay.example:443/live?token=OTHERVALUE#msf:moq-example--video")
                .expect("別 query の URL をパースできること");
        assert_ne!(
            key,
            side_session_url_key(&other_query),
            "query が違えば別のキーにすること"
        );
        // fragment が無く query だけの場合も実値を含めない
        let query_only = parse_url("moqt://relay.example:443/live?token=SECRETVALUE")
            .expect("fragment 無しの URL をパースできること");
        let key = side_session_url_key(&query_only);
        assert!(
            !key.contains("SECRETVALUE"),
            "fragment が無くても query の実値を含めないこと: {key}"
        );
        assert!(
            key.starts_with("moqt://relay.example:443/live?q="),
            "path は `?` より前を使うこと: {key}"
        );
        // 空の query と query 無しは別の接続先として扱う
        let empty_query = parse_url("moqt://relay.example:443/live?")
            .expect("空 query の URL をパースできること");
        assert_ne!(
            side_session_url_key(&empty_query),
            side_session_url_key(&no_query),
            "空の query と query 無しを区別すること"
        );
    }

    /// 表示値が userinfo を除き、それ以外はキーと同じであること
    ///
    /// userinfo はパスワードなどの機密値を含み得るため、ログには `@` より後ろだけを出す。
    #[test]
    fn side_session_url_display_hides_userinfo() {
        // userinfo を含まないキーは表示値も変わらない
        let plain = parse_url("moqt://relay.example:443/live?token=SECRETVALUE")
            .expect("URL をパースできること");
        let key = side_session_url_key(&plain);
        assert_eq!(
            side_session_url_display(&key),
            key,
            "userinfo を含まないキーは表示値も同じであること"
        );
        // userinfo を含むキーは `@` より前を落とし、query と fragment のハッシュは残す
        let url = parse_url(
            "moqt://alice:s3cr3t@relay.example:443/live?token=SECRETVALUE#msf:moq-example--video",
        )
        .expect("URL をパースできること");
        let key = side_session_url_key(&url);
        let display = side_session_url_display(&key);
        assert!(
            !display.contains("alice"),
            "userinfo のユーザ名を表示値に含めないこと: {display}"
        );
        assert!(
            !display.contains("s3cr3t"),
            "userinfo のパスワードを表示値に含めないこと: {display}"
        );
        assert!(
            !display.contains("SECRETVALUE"),
            "表示値に query の実値を含めないこと: {display}"
        );
        assert!(
            display.contains("relay.example:443"),
            "host と port は表示すること: {display}"
        );
        assert!(
            display.contains("?q="),
            "query のハッシュは表示値に残すこと: {display}"
        );
        assert!(
            display.contains('#'),
            "fragment のハッシュは表示値に残すこと: {display}"
        );
        // キー以外の入力は実値をそのまま返さない
        assert_eq!(
            side_session_url_display("https://alice:s3cr3t@relay.example/live?token=SECRETVALUE"),
            "moqt://<redacted>",
            "キー以外の入力は実値を返さないこと"
        );
    }

    /// PUBLISH_DONE の status code から disposition を判定すること
    ///
    /// draft-ietf-moq-transport-23 §12.4 (Publish Done Codes)。`TRACK_ENDED` (0x2) は
    /// 正常終端、`GOING_AWAY` (0x4) は移行に伴う終端、それ以外はエラー終結である。
    /// 未知 code は §13 (Grease) の MUST に従い INTERNAL_ERROR に正規化されるため、
    /// 分類はエラーとなる (UNKNOWN code 単体の分類の上限は session library が担う)。
    #[test]
    fn publish_done_disposition_matches_the_status_code() {
        assert_eq!(
            publish_done_kind(PUBLISH_DONE_TRACK_ENDED),
            PublishDoneKind::TrackEnded,
            "TRACK_ENDED は正常終端として扱うこと"
        );
        assert_eq!(
            publish_done_kind(PUBLISH_DONE_GOING_AWAY),
            PublishDoneKind::GoingAway,
            "GOING_AWAY は移行待ちとして扱うこと"
        );
        // その他の既知 code (INTERNAL_ERROR 0x0 / UNAUTHORIZED 0x1 / TOO_FAR_BEHIND 0x5 /
        // EXPIRED 0x6 / EXPIRED_AUTH_TOKEN 0x7 / UPDATE_FAILED 0x8 / EXCESSIVE_LOAD 0x9 /
        // MALFORMED_TRACK 0x12) はエラーとして扱う
        for code in [0x0, 0x1, 0x5, 0x6, 0x7, 0x8, 0x9, 0x12] {
            assert_eq!(
                publish_done_kind(code),
                PublishDoneKind::Error,
                "エラーの status code をエラー disposition にすること: code={code:#}"
            );
        }
        // 未知 code は §13 (Grease) MUST で INTERNAL_ERROR (0x0) に正規化される。
        // 呼び出し側は normalize_publish_done_code を先に通すため、分類はエラーになる
        assert_eq!(
            publish_done_kind(normalize_publish_done_code(0x18)),
            PublishDoneKind::Error,
            "未知 code は INTERNAL_ERROR に正規化してエラー disposition にすること"
        );
    }

    /// 空 URI の request stream GOAWAY だけ現在の session で再発行すること
    ///
    /// `migration_target` は空 URI のとき現在の URL をそのまま返す。URL が同じなら同じ
    /// session で再発行し、違えば専用タスクが確立した side session へ移行する。
    #[test]
    fn same_session_url_compares_authority_path_and_fragment() {
        let current = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
            .expect("現在の URL をパースできること");
        let reused = tokio_moq::migration_target(&[], Some(1), &current)
            .expect("判断に失敗しないこと")
            .expect("移行先があること");
        assert!(
            same_session_url(&reused.url, &current),
            "空 URI は現在の URL と同じであること"
        );

        let other_path = parse_url("moqt://relay.example:443/other#msf:moq-example--video")
            .expect("別 path の URL をパースできること");
        assert!(
            !same_session_url(&other_path, &current),
            "path が違えば別の session であること"
        );
        let other_authority = parse_url("moqt://relay.example:444/live#msf:moq-example--video")
            .expect("別ポートの URL をパースできること");
        assert!(
            !same_session_url(&other_authority, &current),
            "authority が違えば別の session であること"
        );
    }

    /// 移行の開始判定が二重移行と連鎖を防ぐこと
    ///
    /// 移行中に 2 回目の GOAWAY が届いても二重移行せず、時間窓内の移行回数が上限に達したら
    /// 移行しない (接続の再試行ストームへの防御)。移行中は連鎖防止の記録も消費しない。
    #[test]
    fn begin_migration_prevents_duplicate_and_chained_migrations() {
        let now = Instant::now();
        let mut limiter = tokio_moq::MigrationLimiter::new(std::time::Duration::from_secs(600), 1);
        // 移行中は記録を消費しない
        assert_eq!(
            begin_migration(true, &mut limiter, now),
            MigrationStart::AlreadyInProgress,
            "移行中は二重移行しないこと"
        );
        assert_eq!(
            begin_migration(false, &mut limiter, now),
            MigrationStart::Start,
            "移行中に消費した記録が無いため開始できること"
        );
        // 同じ時間窓では上限に達している
        assert_eq!(
            begin_migration(false, &mut limiter, now),
            MigrationStart::RateLimited,
            "上限に達したら移行しないこと"
        );
        // 時間窓を過ぎれば再び移行できる
        assert_eq!(
            begin_migration(
                false,
                &mut limiter,
                now + std::time::Duration::from_secs(601)
            ),
            MigrationStart::Start,
            "時間窓を過ぎたら移行できること"
        );
    }

    /// 移行の再試行は期限が残っている間だけ続けること
    ///
    /// 試行回数の上限は設けず、移行期限 (`MigrationDeadline`) で打ち切る。
    #[test]
    fn should_retry_migration_uses_the_deadline() {
        let base = Instant::now();
        let deadline = MigrationDeadline::after_goaway(base, 1000);
        assert!(
            should_retry_migration(deadline, base + std::time::Duration::from_millis(500)),
            "期限内なら再試行すること"
        );
        assert!(
            should_retry_migration(deadline, base + std::time::Duration::from_millis(999)),
            "期限の直前までは再試行すること"
        );
        assert!(
            !should_retry_migration(deadline, base + std::time::Duration::from_millis(1000)),
            "期限に達したら再試行しないこと"
        );
        assert!(
            !should_retry_migration(deadline, base + std::time::Duration::from_secs(2)),
            "期限を過ぎたら再試行しないこと"
        );
    }

    /// 移行の再試行の待ち時間は指数バックオフし、上限と残り時間で cap されること
    ///
    /// タイトループを避けるため、待ち時間は必ず正になる (残り時間がある場合)。
    #[test]
    fn migration_retry_delay_backs_off_and_is_capped() {
        let enough = std::time::Duration::from_secs(10);
        assert_eq!(
            migration_retry_delay(0, enough),
            std::time::Duration::from_millis(200),
            "初回は 200ms 待つこと"
        );
        assert_eq!(
            migration_retry_delay(1, enough),
            std::time::Duration::from_millis(400),
            "2 回目は倍の 400ms 待つこと"
        );
        assert_eq!(
            migration_retry_delay(2, enough),
            std::time::Duration::from_millis(800),
            "3 回目は倍の 800ms 待つこと"
        );
        assert_eq!(
            migration_retry_delay(3, enough),
            std::time::Duration::from_millis(1000),
            "上限の 1 秒で頭打ちにすること"
        );
        assert_eq!(
            migration_retry_delay(u32::MAX, enough),
            std::time::Duration::from_millis(1000),
            "試行回数が大きくてもオーバーフローせず上限で頭打ちにすること"
        );
        assert_eq!(
            migration_retry_delay(0, std::time::Duration::from_millis(50)),
            std::time::Duration::from_millis(50),
            "残り時間が短ければ残り時間を上限にすること"
        );
        assert_eq!(
            migration_retry_delay(10, std::time::Duration::from_millis(300)),
            std::time::Duration::from_millis(300),
            "バックオフより残り時間が短ければ残り時間を返すこと"
        );
        assert_eq!(
            migration_retry_delay(0, std::time::Duration::ZERO),
            std::time::Duration::ZERO,
            "残り時間が無ければ待たないこと"
        );
    }

    /// テスト用: targetLatency 付きの track を作る
    fn track_with_target_latency(target_latency: Option<u64>) -> MsfTrack {
        let mut track = MsfTrack::new(
            "video".to_string(),
            shiguredo_moqt::msf::MsfPackaging::Loc,
            true,
        );
        track.target_latency = target_latency;
        track
    }

    /// テスト用: render group を宣言した track を作る
    fn track_in_render_group(render_group: Option<u64>, target_latency: Option<u64>) -> MsfTrack {
        let mut track = track_with_target_latency(target_latency);
        track.render_group = render_group;
        track
    }

    /// テスト用: 購読する track の情報を作る
    fn subscribed_track(
        render_group: Option<u64>,
        target_latency: Option<u64>,
    ) -> SubscribedTrackLatency {
        SubscribedTrackLatency {
            render_group,
            target_latency,
        }
    }

    /// テスト用の namespace を v02 の `/` 区切り表現から解決する
    fn test_namespace(value: &str) -> TrackNamespace {
        parse_catalog_namespace(value).expect("namespace を解決できること")
    }

    /// テスト用: locmaf の initDataList を持たないカタログ
    fn empty_catalog() -> MsfCatalog {
        MsfCatalog::new()
    }

    /// テスト用: 除外されない映像 track の情報を取り出す
    ///
    /// loc packaging の track は CMAF Header の取得を必要としないため、除外 (`Ok(None)`) は
    /// 起きない。起きた場合はテストの前提が壊れている。
    fn extract_video_info_for_test(
        track: &MsfTrack,
        namespace: &TrackNamespace,
    ) -> Result<VideoTrackInfo> {
        extract_video_info(track, namespace, &empty_catalog())?
            .ok_or_else(|| Error::Other("test video track must not be excluded".to_string()))
    }

    /// テスト用: 除外されない音声 track の情報を取り出す
    fn extract_audio_info_for_test(
        track: &MsfTrack,
        namespace: &TrackNamespace,
    ) -> Result<AudioTrackInfo> {
        extract_audio_info(track, namespace, &empty_catalog())?
            .ok_or_else(|| Error::Other("test audio track must not be excluded".to_string()))
    }

    /// テスト用の track (codec と namespace だけを設定する)
    fn track_with_namespace(codec: &str, namespace: Option<&str>) -> MsfTrack {
        let mut track = MsfTrack::new(
            "track".to_string(),
            shiguredo_moqt::msf::MsfPackaging::Loc,
            true,
        );
        track.codec = Some(codec.to_string());
        track.namespace = namespace.map(|value| value.to_string());
        track
    }

    /// namespace を宣言した track は宣言された namespace を購読に使う
    ///
    /// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は track が宣言した namespace が継承した
    /// namespace を上書きすると定める。MOQT の購読は Full Track Name に対して行うため
    /// (draft-ietf-moq-transport-23 §2.4.1 (Track Naming))、catalog track の namespace を使うと
    /// 別の track を購読するか DOES_NOT_EXIST になる。
    #[test]
    fn video_track_info_uses_declared_namespace() {
        let mut track = track_with_namespace("av01.0.04M.08", Some("moq-example/video"));
        track.width = Some(1920);
        track.height = Some(1080);
        let info = extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .expect("トラック情報を取り出せること");
        assert_eq!(
            info.namespace,
            test_namespace("moq-example/video"),
            "宣言された namespace を使うこと"
        );
    }

    /// library の種別判定と example のデコード可否を組み合わせて選択すること
    #[test]
    fn catalog_track_selection_uses_library_classification_and_decoder_support() {
        let mut catalog = MsfCatalog::new();
        catalog
            .tracks
            .push(track_with_namespace("av01.0.08M.08", None));
        catalog.tracks.push(track_with_namespace("opus", None));
        assert!(
            select_track(
                &catalog,
                TrackRole::Video,
                decoder::is_supported_video_codec
            )
            .is_some(),
            "AV1 は映像として選ぶこと"
        );
        assert!(
            select_track(
                &catalog,
                TrackRole::Audio,
                decoder::is_supported_audio_codec
            )
            .is_some(),
            "Opus は音声として選ぶこと"
        );

        // library が video / audio と判定しても example がデコードできない codec は選ばない
        let mut catalog = MsfCatalog::new();
        catalog
            .tracks
            .push(track_with_namespace("avc3.640028", None));
        catalog.tracks.push(track_with_namespace("flac", None));
        assert!(
            select_track(
                &catalog,
                TrackRole::Video,
                decoder::is_supported_video_codec
            )
            .is_none()
        );
        assert!(
            select_track(
                &catalog,
                TrackRole::Audio,
                decoder::is_supported_audio_codec
            )
            .is_none()
        );

        // library が登録外と判定する codec は選ばない
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(track_with_namespace("av01x", None));
        catalog.tracks.push(track_with_namespace("opusx", None));
        catalog.tracks.push(track_with_namespace("opus.2", None));
        assert!(
            select_track(
                &catalog,
                TrackRole::Video,
                decoder::is_supported_video_codec
            )
            .is_none()
        );
        assert!(
            select_track(
                &catalog,
                TrackRole::Audio,
                decoder::is_supported_audio_codec
            )
            .is_none()
        );
    }

    /// LOC 以外の packaging は media として選ばないこと
    #[test]
    fn catalog_track_selection_requires_loc_packaging() {
        let mut track = track_with_namespace("av01.0.04M.08", None);
        track.width = Some(1920);
        track.height = Some(1080);
        assert!(
            shiguredo_moqt::msf::selection::is_loc_packaging(&track),
            "既定の loc は選べること"
        );
        track.packaging = MsfPackaging::MediaTimeline;
        assert!(
            !shiguredo_moqt::msf::selection::is_loc_packaging(&track),
            "timeline は LOC として選ばないこと"
        );
        track.packaging = MsfPackaging::Catalog;
        assert!(
            !shiguredo_moqt::msf::selection::is_loc_packaging(&track),
            "catalog は LOC として選ばないこと"
        );
    }

    /// 予約 role がメディア種別と合わない track を選ばないこと
    #[test]
    fn catalog_track_selection_respects_reserved_roles() {
        let mut track = track_with_namespace("av01.0.04M.08", None);
        // role 無しと予約外の custom role は codec と packaging で選ぶ
        assert!(
            shiguredo_moqt::msf::selection::role_allows_video(&track)
                && shiguredo_moqt::msf::selection::role_allows_audio(&track)
        );
        track.role = Some("custom-role".to_string());
        assert!(
            shiguredo_moqt::msf::selection::role_allows_video(&track)
                && shiguredo_moqt::msf::selection::role_allows_audio(&track)
        );
        // 映像の予約 role
        for role in ["video", "signlanguage"] {
            track.role = Some(role.to_string());
            assert!(
                shiguredo_moqt::msf::selection::role_allows_video(&track),
                "映像として選ぶこと: {role}"
            );
            assert!(
                !shiguredo_moqt::msf::selection::role_allows_audio(&track),
                "音声として選ばないこと: {role}"
            );
        }
        // 音声の予約 role
        for role in ["audio", "audiodescription"] {
            track.role = Some(role.to_string());
            assert!(
                shiguredo_moqt::msf::selection::role_allows_audio(&track),
                "音声として選ぶこと: {role}"
            );
            assert!(
                !shiguredo_moqt::msf::selection::role_allows_video(&track),
                "映像として選ばないこと: {role}"
            );
        }
        // data はどちらでもない
        track.role = Some("data".to_string());
        assert!(
            !shiguredo_moqt::msf::selection::role_allows_video(&track)
                && !shiguredo_moqt::msf::selection::role_allows_audio(&track)
        );
    }

    /// 映像の width / height が u32 の範囲外ならエラーにすること
    #[test]
    fn video_track_info_rejects_out_of_range_dimensions() {
        let mut track = track_with_namespace("av01.0.04M.08", None);
        track.width = Some(u64::from(u32::MAX) + 1);
        track.height = Some(1080);
        assert!(
            extract_video_info_for_test(&track, &test_namespace("moq-example")).is_err(),
            "width の切り捨ては行わないこと"
        );
        track.width = Some(1920);
        track.height = Some(u64::from(u32::MAX) + 1);
        assert!(
            extract_video_info_for_test(&track, &test_namespace("moq-example")).is_err(),
            "height の切り捨ては行わないこと"
        );
    }

    /// 音声の samplerate が u32 の範囲外ならエラーにすること
    #[test]
    fn audio_track_info_rejects_out_of_range_samplerate() {
        let mut track = track_with_namespace("opus", None);
        track.channel_config = Some("2".to_string());
        track.samplerate = Some(u64::from(u32::MAX) + 1);
        assert!(
            extract_audio_info_for_test(&track, &test_namespace("moq-example")).is_err(),
            "samplerate の切り捨ては行わないこと"
        );
    }

    /// カタログの streamMapping を映像トラックの情報へ引き継ぐこと
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging
    /// metadata): `streamMapping` がない場合は `group` と仮定する MUST。`object` は
    /// 1 Object ごとに 1 Subgroup で届くモードである。
    #[test]
    fn video_track_info_reads_the_stream_mapping() {
        let mut track = track_with_namespace("av01.0.04M.08", None);
        track.width = Some(1920);
        track.height = Some(1080);
        assert_eq!(
            extract_video_info_for_test(&track, &test_namespace("moq-example"))
                .expect("トラック情報を取り出せること")
                .stream_mapping,
            StreamMapping::Group,
            "packagingMetadata がない場合は group と仮定すること"
        );

        track.packaging_metadata = Some("streamMapping=object".to_string());
        assert_eq!(
            extract_video_info_for_test(&track, &test_namespace("moq-example"))
                .expect("トラック情報を取り出せること")
                .stream_mapping,
            StreamMapping::Object,
            "streamMapping=object を object モードとして読むこと"
        );

        track.packaging_metadata = Some("streamMapping=group".to_string());
        assert_eq!(
            extract_video_info_for_test(&track, &test_namespace("moq-example"))
                .expect("トラック情報を取り出せること")
                .stream_mapping,
            StreamMapping::Group,
            "streamMapping=group を group モードとして読むこと"
        );
    }

    /// 不正な streamMapping を持つ映像トラックはエラーにすること
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 の許容値は `group` / `object` だけである。値を解釈できない
    /// まま group と仮定すると、object モードの publisher を誤って group として受信する。
    #[test]
    fn video_track_info_with_invalid_stream_mapping_is_an_error() {
        let mut track = track_with_namespace("av01.0.04M.08", None);
        track.width = Some(1920);
        track.height = Some(1080);
        track.packaging_metadata = Some("streamMapping=spam".to_string());
        let error = extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .err()
            .expect("不正な streamMapping はエラーになること");
        assert!(
            error.to_string().contains("invalid streamMapping"),
            "streamMapping の解釈失敗として分かること: {error}"
        );
    }

    /// namespace を宣言しない track は catalog track の namespace を継承する
    ///
    /// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は宣言が無い場合に catalog track の
    /// namespace を継承する MUST を定める。
    #[test]
    fn video_track_info_inherits_catalog_namespace() {
        let mut track = track_with_namespace("av01.0.04M.08", None);
        track.width = Some(1920);
        track.height = Some(1080);
        let info = extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .expect("トラック情報を取り出せること");
        assert_eq!(
            info.namespace,
            test_namespace("moq-example"),
            "catalog track の namespace を継承すること"
        );
    }

    /// 解決できない namespace を宣言した track はエラーにする
    ///
    /// カタログは publisher の契約であり、本 example は draft-ietf-moq-msf-02 §5.2.2 の
    /// `/` 区切り表現を前提とするため、解決できない namespace を publisher のバグとして扱う。
    /// 黙って catalog track の namespace を継承すると別の track を購読して気づかない誤動作になる。
    #[test]
    fn video_track_info_with_invalid_namespace_is_an_error() {
        let mut track = track_with_namespace("av01.0.04M.08", Some("moq-example//video"));
        track.width = Some(1920);
        track.height = Some(1080);
        let error = extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .err()
            .expect("解決できない namespace はエラーになること");
        assert!(
            error.to_string().contains("invalid namespace"),
            "namespace の解決失敗として分かること: {error}"
        );
    }

    /// 空の namespace を宣言した映像 track はエラーにする
    ///
    /// draft-ietf-moq-msf-02 §5.2.2 は少なくとも 1 つの空でない field を要求するため、
    /// 空文字は namespace として解決できない。`tokio_moq::resolve_namespace` と同じ前提で、
    /// 1 つ以上のフィールドを持つ namespace だけを扱う。
    #[test]
    fn video_track_info_with_empty_namespace_is_an_error() {
        let mut track = track_with_namespace("av01.0.04M.08", Some(""));
        track.width = Some(1920);
        track.height = Some(1080);
        let error = extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .err()
            .expect("空の namespace はエラーになること");
        assert!(
            error.to_string().contains("MUST NOT be empty"),
            "空の namespace として分かること: {error}"
        );
    }

    /// 空の namespace を宣言した音声 track もエラーにする (映像と同じ扱い)
    #[test]
    fn audio_track_info_with_empty_namespace_is_an_error() {
        let mut track = track_with_namespace("opus", Some(""));
        track.samplerate = Some(48000);
        track.channel_config = Some("2".to_string());
        let error = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
            .err()
            .expect("空の namespace はエラーになること");
        assert!(
            error.to_string().contains("MUST NOT be empty"),
            "空の namespace として分かること: {error}"
        );
    }

    /// 音声 track でも宣言された namespace を購読に使う
    #[test]
    fn audio_track_info_uses_declared_namespace() {
        let mut track = track_with_namespace("opus", Some("moq-example/audio"));
        track.samplerate = Some(48000);
        track.channel_config = Some("2".to_string());
        let info = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
            .expect("トラック情報を取り出せること");
        assert_eq!(
            info.namespace,
            test_namespace("moq-example/audio"),
            "宣言された namespace を使うこと"
        );
    }

    /// 音声 track でも catalog track の namespace を継承する
    #[test]
    fn audio_track_info_inherits_catalog_namespace() {
        let mut track = track_with_namespace("opus", None);
        track.samplerate = Some(48000);
        track.channel_config = Some("2".to_string());
        let info = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
            .expect("トラック情報を取り出せること");
        assert_eq!(
            info.namespace,
            test_namespace("moq-example"),
            "catalog track の namespace を継承すること"
        );
    }

    /// 解決できない namespace を宣言した音声 track もエラーにする (映像と同じ扱い)
    #[test]
    fn audio_track_info_with_invalid_namespace_is_an_error() {
        let mut track = track_with_namespace("opus", Some("moq-example//audio"));
        track.samplerate = Some(48000);
        track.channel_config = Some("2".to_string());
        let error = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
            .err()
            .expect("解決できない namespace はエラーになること");
        assert!(
            error.to_string().contains("invalid namespace"),
            "namespace の解決失敗として分かること: {error}"
        );
    }

    // カタログの targetLatency をそのまま読む
    #[test]
    fn catalog_target_latency_reads_the_value() {
        let tracks = [
            track_with_target_latency(Some(200)),
            track_with_target_latency(Some(200)),
        ];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
            Some(200),
            "render group を宣言していない track だけのときは全 track から値を読む"
        );
    }

    // targetLatency を持つ track が 1 つだけでも読む
    #[test]
    fn catalog_target_latency_ignores_tracks_without_the_value() {
        let tracks = [
            track_with_target_latency(None),
            track_with_target_latency(Some(150)),
        ];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
            Some(150),
            "値を持つ track だけを見る"
        );
    }

    // どの track も targetLatency を持たなければ None になる
    #[test]
    fn catalog_target_latency_is_none_without_the_value() {
        let tracks = [track_with_target_latency(None)];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
            None,
            "値が無ければ時間軸は自分の遅れだけを使う"
        );
    }

    // 値が食い違うときは大きい方を採る (表示の遅れを短くしないため)
    #[test]
    fn catalog_target_latency_takes_the_larger_value() {
        let tracks = [
            track_with_target_latency(Some(100)),
            track_with_target_latency(Some(300)),
        ];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
            Some(300),
            "食い違うときは大きい方を採る"
        );
    }

    // i64 に収まらない値は targetLatency として扱わない
    #[test]
    fn catalog_target_latency_ignores_values_out_of_range() {
        let tracks = [track_with_target_latency(Some(u64::MAX))];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
            None,
            "i64 に収まらない値は無いものとして扱う"
        );
    }

    // 同じ render group の別の track が宣言した値を採る (購読 track 自身は値を持たなくてもよい)
    #[test]
    fn catalog_target_latency_reads_the_value_of_another_track_in_the_group() {
        let tracks = [
            // 購読する映像 (group 1 を宣言し targetLatency は省略)
            track_in_render_group(Some(1), None),
            // 同じ group の別の track (購読しない音声)
            track_in_render_group(Some(1), Some(500)),
        ];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(Some(1), None)]),
            Some(500),
            "同じ render group の track が宣言した値を採ること"
        );
    }

    // 購読 track が group を宣言しているときは、購読しない group の値に引っ張られない
    #[test]
    fn catalog_target_latency_ignores_unsubscribed_render_groups() {
        let tracks = [
            track_in_render_group(Some(1), Some(100)),
            track_in_render_group(None, Some(200)),
            // 購読しない group 9 のより大きい値
            track_in_render_group(Some(9), Some(900)),
        ];
        assert_eq!(
            catalog_target_latency_ms(
                &tracks,
                &[
                    subscribed_track(Some(1), Some(100)),
                    subscribed_track(None, Some(200)),
                ],
            ),
            Some(200),
            "購読する track が group を宣言しているときは購読しない group の値を見ないこと"
        );
    }

    // 購読しない track は対象から外れる
    #[test]
    fn subscribed_track_latencies_excludes_tracks_not_subscribed() {
        let video = subscribed_track(Some(1), Some(100));
        let audio = subscribed_track(Some(2), Some(500));
        let only_video = subscribed_track_latencies(Some(video), Some(audio), true, false);
        assert_eq!(
            only_video.len(),
            1,
            "音声を購読しないときは音声の情報を渡さないこと"
        );
        assert_eq!(
            only_video[0].render_group,
            Some(1),
            "購読する映像の情報だけを渡すこと"
        );
        let only_audio = subscribed_track_latencies(Some(video), Some(audio), false, true);
        assert_eq!(
            only_audio.len(),
            1,
            "映像を購読しないときは映像の情報を渡さないこと"
        );
        assert_eq!(
            only_audio[0].render_group,
            Some(2),
            "購読する音声の情報だけを渡すこと"
        );
    }

    // 購読する track の render group だけが対象になる (購読しない track の group の値は採らない)
    #[test]
    fn catalog_target_latency_uses_the_subscribed_render_group() {
        let tracks = [
            // 購読する映像 (group 1)
            track_in_render_group(Some(1), Some(100)),
            // --no-audio で購読しない音声 (group 2)
            track_in_render_group(Some(2), Some(500)),
        ];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(Some(1), Some(100))]),
            Some(100),
            "購読しない render group の値は採らないこと"
        );
    }

    // 購読する track が複数の render group にまたがるときは大きい方を採る
    #[test]
    fn catalog_target_latency_takes_the_larger_value_across_subscribed_groups() {
        let tracks = [
            track_in_render_group(Some(1), Some(100)),
            track_in_render_group(Some(3), Some(300)),
        ];
        assert_eq!(
            catalog_target_latency_ms(
                &tracks,
                &[
                    subscribed_track(Some(1), Some(100)),
                    subscribed_track(Some(3), Some(300)),
                ],
            ),
            Some(300),
            "時間軸は映像と音声で 1 つの値を使うため大きい方を採ること"
        );
    }

    // 片方だけが render group を宣言しているとき、宣言していない側の値も対象に残る
    #[test]
    fn catalog_target_latency_keeps_the_value_of_a_track_without_render_group() {
        let tracks = [
            track_in_render_group(Some(1), None),
            track_in_render_group(None, Some(200)),
        ];
        assert_eq!(
            catalog_target_latency_ms(
                &tracks,
                &[
                    subscribed_track(Some(1), None),
                    subscribed_track(None, Some(200)),
                ],
            ),
            Some(200),
            "render group を宣言していない購読 track の値を落とさないこと"
        );
    }

    // 購読する track が 1 つも render group を宣言していないときは全 track を見る (従来の挙動)
    #[test]
    fn catalog_target_latency_falls_back_to_all_tracks_without_render_group() {
        let tracks = [
            track_in_render_group(None, Some(100)),
            track_in_render_group(Some(2), Some(900)),
        ];
        assert_eq!(
            catalog_target_latency_ms(&tracks, &[subscribed_track(None, Some(100))]),
            Some(900),
            "group が分からないときは安全側に倒して全 track の最大値を採ること"
        );
    }

    // timestamp が None なら時刻は決まらない
    #[test]
    fn loc_timestamp_us_returns_none_when_timestamp_is_none() {
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(None, Some(48_000)),
            None,
            "timestamp が None なら時刻は決まらない"
        );
    }

    // timescale が 0 のときは Timescale が無いものとして扱い、Timestamp をマイクロ秒とする
    #[test]
    fn loc_timestamp_us_treats_zero_timescale_as_microseconds() {
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(100), Some(0)),
            Some(100),
            "timescale が 0 なら Timestamp をそのままマイクロ秒として扱う"
        );
    }

    // TIMESTAMP が無ければ種類も無い
    #[test]
    fn timestamp_kind_of_returns_none_without_a_timestamp() {
        assert_eq!(
            shiguredo_moqt::loc::timestamp_kind(None, None),
            TimestampKind::None,
            "TIMESTAMP が無ければ種類は無い"
        );
        assert_eq!(
            shiguredo_moqt::loc::timestamp_kind(None, Some(48_000)),
            TimestampKind::None,
            "TIMESTAMP が無ければ TIMESCALE があっても種類は無い"
        );
    }

    // TIMESCALE が無い TIMESTAMP は壁時計の時刻である
    #[test]
    fn timestamp_kind_of_returns_wall_clock_without_a_timescale() {
        assert_eq!(
            shiguredo_moqt::loc::timestamp_kind(Some(1_700_000_000_000_000), None),
            TimestampKind::WallClock,
            "TIMESCALE が無ければ TIMESTAMP は Unix epoch からのマイクロ秒である"
        );
    }

    // TIMESCALE がある TIMESTAMP は publisher のメディア時刻である
    #[test]
    fn timestamp_kind_of_returns_media_time_with_a_timescale() {
        assert_eq!(
            shiguredo_moqt::loc::timestamp_kind(Some(48_000), Some(48_000)),
            TimestampKind::MediaTime,
            "TIMESCALE があれば TIMESTAMP はメディア時刻である"
        );
        assert_eq!(
            shiguredo_moqt::loc::timestamp_kind(Some(100), Some(0)),
            TimestampKind::MediaTime,
            "TIMESCALE が 0 でも TIMESCALE があるものとしてメディア時刻にする"
        );
    }

    // timescale が None のときは Timestamp を Unix epoch からのマイクロ秒として扱う
    // (draft-ietf-moq-loc-05 §2.3.1.1)
    #[test]
    fn loc_timestamp_us_treats_missing_timescale_as_microseconds() {
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(1_700_000_000_000_000), None),
            Some(1_700_000_000_000_000),
            "timescale が None なら Timestamp は epoch マイクロ秒である"
        );
    }

    // 通常の値で正しくマイクロ秒に変換する
    #[test]
    fn loc_timestamp_us_converts_normal_values() {
        // 1_000_000 / 1_000_000 * 1_000_000 = 1_000_000
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(1_000_000), Some(1_000_000)),
            Some(1_000_000),
            "timestamp と timescale が等しければ 1 秒 (1_000_000 us)"
        );
        // 音声のサンプル数として解釈される例: 48_000 / 48_000 = 1 秒
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(48_000), Some(48_000)),
            Some(1_000_000),
            "Timescale があるときはその時間軸の値として換算する"
        );
    }

    // 巨大な Timestamp でもオーバーフローせず i64::MAX に飽和する (旧実装は debug で panic した)
    #[test]
    fn loc_timestamp_us_saturates_on_huge_timestamp() {
        // 1e13 * 1_000_000 = 1e19 > i64::MAX (約 9.2e18) なので飽和する
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(10_000_000_000_000), Some(1)),
            Some(i64::MAX),
            "巨大な Timestamp は i64::MAX に飽和する"
        );
        // u64::MAX でも panic せず飽和する
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(u64::MAX), Some(1)),
            Some(i64::MAX),
            "u64::MAX でも panic せず飽和する"
        );
        // Timescale が無いときは換算しないため、そのまま飽和する
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(u64::MAX), None),
            Some(i64::MAX),
            "Timescale が無いときも i64::MAX に飽和する"
        );
    }

    // 巨大な Timescale でも符号ラップせず正しく計算する
    #[test]
    fn loc_timestamp_us_does_not_wrap_on_huge_timescale() {
        // u64::MAX * 1_000_000 / u64::MAX = 1_000_000 (u128 中間計算でオーバーフローしない)
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(u64::MAX), Some(u64::MAX)),
            Some(1_000_000),
            "巨大な Timescale でも符号ラップせず正しく計算する"
        );
    }

    // i64 範囲に収まる大きな値は飽和せずそのまま返す
    #[test]
    fn loc_timestamp_us_returns_large_value_without_saturation() {
        // 9e12 * 1_000_000 = 9e18 < i64::MAX (約 9.223e18) なので飽和しない
        assert_eq!(
            shiguredo_moqt::loc::timestamp_us(Some(9_000_000_000_000), Some(1)),
            Some(9_000_000_000_000_000_000),
            "i64 に収まる大きな値は飽和せずそのまま返す"
        );
    }

    // 壁時計の TIMESTAMP (Timescale が無い) では、到着と TIMESTAMP の差を入力の遅れとする
    #[test]
    fn receive_input_lag_us_measures_the_wall_clock_timestamp() {
        assert_eq!(
            receive_input_lag_us(Some(1_000_000), None, 1_250_000, 1_000_000),
            Some(250_000),
            "到着の壁時計から TIMESTAMP を引いた値をマイクロ秒で返す"
        );
        // Timescale が 0 のときも Timescale が無いものとして扱う (loc_timestamp_us と同じ規則)
        assert_eq!(
            receive_input_lag_us(Some(1_000_000), Some(0), 1_250_000, 1_000_000),
            Some(250_000),
            "Timescale が 0 なら壁時計として測る"
        );
        // 到着が TIMESTAMP より前の音 (配信側の時計が先へ進んでいる) は負になる
        assert_eq!(
            receive_input_lag_us(Some(2_000_000), None, 1_000_000, 2_000_000),
            Some(-1_000_000),
            "到着のほうが早いときは負の遅れになる"
        );
    }

    // TIMESTAMP が無い音と、Timescale がある (メディア時刻である) 音では測れない
    #[test]
    fn receive_input_lag_us_returns_none_when_the_timestamp_is_not_a_wall_clock() {
        assert_eq!(
            receive_input_lag_us(None, None, 1_250_000, 0),
            None,
            "TIMESTAMP が無い音では測れない"
        );
        assert_eq!(
            receive_input_lag_us(None, Some(48_000), 1_250_000, 0),
            None,
            "TIMESTAMP が無い音では Timescale があっても測れない"
        );
        assert_eq!(
            receive_input_lag_us(Some(48_000), Some(48_000), 1_250_000, 1_000_000),
            None,
            "Timescale がある音はメディア時刻であり壁時計と対応しないため測れない"
        );
    }

    /// テスト用: OpusHead を構築する (RFC 7845 §5.1 のフォーマット)
    fn build_test_opus_head(sample_rate: u32, channels: u8) -> Vec<u8> {
        shiguredo_moqt::loc::audio_config::OpusHead::new(sample_rate, channels).encode()
    }

    /// PROP_VIDEO_FRAME_MARKING の I ビットでキーフレームを判定できる (RFC 9626 §3.2)
    #[test]
    fn extract_video_keyframe_reads_i_bit() {
        use shiguredo_moqt::loc::LocProperty;

        // 1 octet 形式は |S|E|I|D|0 0 0 0| であり、I ビット (0x20) が独立フレームを表す
        for (marking, expected) in [
            (0xE0u8, true),
            (0xC0, false),
            (0x20, true),
            (0x00, false),
            (0xA0, true),
        ] {
            let mut props = LocProperties::new();
            props.push(LocProperty {
                prop_id: PROP_VIDEO_FRAME_MARKING,
                value: LocPropertyValue::Bytes(vec![marking]),
            });
            let bytes = props
                .encode()
                .expect("テストフィクスチャの前提条件を満たす");
            assert_eq!(
                extract_video_keyframe(Some(&bytes)),
                Ok(Some(expected)),
                "marking={marking:#04x} の I ビット判定"
            );
        }
    }

    /// PROP_VIDEO_FRAME_MARKING が無ければ Ok(None)、切り詰めはエラー
    #[test]
    fn extract_video_keyframe_handles_absent_and_truncated() {
        let props = LocProperties::new();
        let bytes = props
            .encode()
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            extract_video_keyframe(Some(&bytes)),
            Ok(None),
            "持たなければ Ok(None) であること"
        );
        assert_eq!(
            extract_video_keyframe(None),
            Ok(None),
            "properties 自体が無ければ Ok(None) であること"
        );
        assert_eq!(
            extract_video_keyframe(Some(&[0xFF, 0xFF, 0xFF])),
            Err(MessageError::UnexpectedEof),
            "切り詰められた properties は UnexpectedEof であること"
        );
    }

    /// キーフレーム判定は PROP_VIDEO_FRAME_MARKING を優先し、無ければ PROP_VIDEO_CONFIG で代用する
    ///
    /// 録画と復号順の判定が同じ規則を使うことを固定する。
    #[test]
    fn is_video_keyframe_falls_back_to_video_config() {
        use shiguredo_moqt::loc::LocProperty;

        // PROP_VIDEO_FRAME_MARKING があればその I ビットを使う (PROP_VIDEO_CONFIG の有無より優先)
        let mut marked = LocProperties::new();
        marked.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(vec![0xC0]),
        });
        let marked_bytes = marked
            .encode()
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            is_video_keyframe(Some(&marked_bytes), Some(&[0x01])),
            Ok(false),
            "I ビットが立っていなければキーフレームとしないこと"
        );

        // PROP_VIDEO_FRAME_MARKING が無ければ PROP_VIDEO_CONFIG の有無で代用する
        let props = LocProperties::new();
        let bytes = props
            .encode()
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            is_video_keyframe(Some(&bytes), Some(&[0x01])),
            Ok(true),
            "Video Config を持つ Object をキーフレームとみなすこと"
        );
        assert_eq!(
            is_video_keyframe(Some(&bytes), None),
            Ok(false),
            "Video Config を持たなければキーフレームとしないこと"
        );
        assert_eq!(
            is_video_keyframe(None, Some(&[0x01])),
            Ok(true),
            "Properties が無くても Video Config があればキーフレームとみなすこと"
        );

        // 書式違反は「キーフレームでない」に潰さない
        assert_eq!(
            is_video_keyframe(Some(&[0xFF, 0xFF, 0xFF]), None),
            Err(MessageError::UnexpectedEof),
            "切り詰められた properties は UnexpectedEof であること"
        );
    }

    /// PROP_AUDIO_CONFIG の抽出: 付与されていればバイト列が取り出せる
    #[test]
    fn extract_audio_config_returns_bytes_when_present() {
        use shiguredo_moqt::loc::{LocProperty, LocPropertyValue, PROP_AUDIO_CONFIG};
        let head = build_test_opus_head(48_000, 1);
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(head.clone()),
        });
        let encoded = props.encode().expect("encode に成功すること");
        assert_eq!(
            extract_audio_config(Some(&encoded)),
            Ok(Some(head)),
            "Audio Config のバイト列が取り出せること"
        );
    }

    /// PROP_AUDIO_CONFIG の抽出: 無ければ Ok(None)
    #[test]
    fn extract_audio_config_returns_none_when_absent() {
        let props = LocProperties::new();
        let encoded = props.encode().expect("encode に成功すること");
        assert_eq!(
            extract_audio_config(Some(&encoded)),
            Ok(None),
            "Audio Config が無ければ Ok(None) であること"
        );
        assert_eq!(
            extract_audio_config(None),
            Ok(None),
            "properties 自体が無ければ Ok(None) であること"
        );
    }

    /// PROP_AUDIO_CONFIG の抽出: 切り詰められた properties は UnexpectedEof
    ///
    /// `[0xFF, 0xFF, 0xFF]` は 8 バイト形 varint の途中終端であり、プロパティ無しの
    /// `Ok(None)` とは区別される (呼び出し側はセッションを閉じる)。
    #[test]
    fn extract_audio_config_reports_eof_on_truncated_properties() {
        assert_eq!(
            extract_audio_config(Some(&[0xFF, 0xFF, 0xFF])),
            Err(MessageError::UnexpectedEof),
            "切り詰められた properties は UnexpectedEof であること"
        );
    }

    /// PROP_VIDEO_CONFIG の抽出: LOC の Public Properties から parameter set を取り出せる
    ///
    /// draft-ietf-moq-loc-05 §2.2 (MOQ Object Mapping) は LOC の Public Properties を
    /// MOQ Object Properties に載せると規定する。Subgroup 経路と FETCH 経路の両方が
    /// この関数を通して H.264/H.265 の AVCDecoderConfigurationRecord を取り出す。
    #[test]
    fn extract_video_config_returns_config() {
        use shiguredo_moqt::loc::LocProperty;

        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_VIDEO_CONFIG,
            value: LocPropertyValue::Bytes(vec![0x01, 0x64, 0x00, 0x1F]),
        });
        let bytes = props
            .encode()
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            extract_video_config(Some(&bytes)),
            Ok(Some(vec![0x01, 0x64, 0x00, 0x1F])),
            "PROP_VIDEO_CONFIG のバイト列を取り出せること"
        );
    }

    /// LOC の書式違反 (Video Frame Marking の宣言長 5) は MalformedKeyValue
    ///
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、理解している型の
    /// Length/Value が定義と一致しない場合に MALFORMED_KEY_VALUE (0x6) で
    /// セッションを閉じる MUST を定める。Video Frame Marking の Length は 1-4 バイト
    /// (draft-ietf-moq-loc-05 §2.3.2.2 (Video Frame Marking)) である。
    /// 書式違反をプロパティ無しに潰さないことを固定する。
    #[test]
    fn extract_video_config_reports_key_value_formatting_error() {
        // LocProperties::encode は違反値を拒否するため、生バイト列を組み立てる
        // (Properties Length = 7 = delta 1 バイト + Length 1 バイト + 値 5 バイト)
        let mut bytes = vec![0x07, 0x09, 0x05];
        bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05]);
        let err = extract_video_config(Some(&bytes)).expect_err("書式違反はエラーになること");
        assert!(
            matches!(err, MessageError::MalformedKeyValue(_)),
            "Video Frame Marking の宣言長違反は MalformedKeyValue であること: {err:?}"
        );
    }

    /// PROP_VIDEO_CONFIG の抽出: Properties 自体が無ければ Ok(None)
    #[test]
    fn extract_video_config_returns_none_when_absent() {
        assert_eq!(
            extract_video_config(None),
            Ok(None),
            "properties 自体が無ければ Ok(None) であること"
        );
    }

    /// PROP_VIDEO_CONFIG の抽出: 切り詰められた properties は UnexpectedEof
    #[test]
    fn extract_video_config_reports_eof_on_truncated_properties() {
        assert_eq!(
            extract_video_config(Some(&[0xFF, 0xFF, 0xFF])),
            Err(MessageError::UnexpectedEof),
            "切り詰められた properties は UnexpectedEof であること"
        );
    }

    /// PROP_VIDEO_CONFIG の抽出: 他の Bytes プロパティしか無ければ Ok(None)
    ///
    /// PROP_AUDIO_CONFIG も奇数 ID の Bytes 値であるため、prop_id を見ずに値型だけで
    /// 判定する実装でも取り出せてしまう。prop_id の判定が効いていることを固定する。
    #[test]
    fn extract_video_config_ignores_other_bytes_properties() {
        use shiguredo_moqt::loc::LocProperty;

        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(vec![0xAA, 0xBB]),
        });
        let bytes = props
            .encode()
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            extract_video_config(Some(&bytes)),
            Ok(None),
            "PROP_AUDIO_CONFIG しか無ければ Ok(None) であること"
        );
    }

    /// PROP_VIDEO_CONFIG の抽出: 持たない場合は Ok(None)
    #[test]
    fn extract_video_config_returns_none_without_config() {
        use shiguredo_moqt::loc::LocProperty;

        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1),
        });
        let bytes = props
            .encode()
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            extract_video_config(Some(&bytes)),
            Ok(None),
            "VIDEO_CONFIG を持たない Properties は Ok(None) であること"
        );
    }

    /// LOC の書式違反 (Audio Level 256) は MalformedKeyValue
    ///
    /// Audio Level は 8 bit 範囲 (draft-ietf-moq-loc-05 §2.3.3.2 (Audio Level)) のため、256 は
    /// §8.3 (Key-Value-Pair Structure) の書式違反になる。Audio Config / Timestamp /
    /// Timescale の抽出も同じ扱いであることを固定する。
    #[test]
    fn extract_audio_fields_report_key_value_formatting_error() {
        // Properties Length = 3 / delta=0x0C (Audio Level) / vi64 の 256 (2 バイト形)
        let mut bytes = vec![0x03, 0x0C];
        shiguredo_moqt::varint::encode(256, &mut bytes);
        assert_eq!(
            usize::from(bytes[0]),
            bytes.len() - 1,
            "宣言した Properties Length と実データ長が一致すること"
        );
        let err = extract_audio_config(Some(&bytes)).expect_err("書式違反はエラーになること");
        assert!(
            matches!(err, MessageError::MalformedKeyValue(_)),
            "Audio Level の値域違反は MalformedKeyValue であること: {err:?}"
        );
        let err =
            extract_timestamp_timescale(Some(&bytes)).expect_err("書式違反はエラーになること");
        assert!(
            matches!(err, MessageError::MalformedKeyValue(_)),
            "Timestamp / Timescale の抽出でも同じエラーになること: {err:?}"
        );
    }

    /// Timestamp / Timescale の抽出: 最上位リストに値がある場合
    ///
    /// accessor への置き換えで、最上位リストの値と戻り値の順序 (Timestamp, Timescale) の
    /// 配線が壊れていないことを固定する。
    #[test]
    fn extract_timestamp_timescale_reads_top_level() {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(7_200_000),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESCALE,
            value: LocPropertyValue::VarInt(90_000),
        });
        let encoded = props.encode().expect("encode に成功すること");
        assert_eq!(
            extract_timestamp_timescale(Some(&encoded)),
            Ok((Some(7_200_000), Some(90_000))),
            "最上位リストの Timestamp / Timescale を取得できること"
        );
    }

    /// Timestamp / Timescale の抽出: 無ければ Ok((None, None))
    #[test]
    fn extract_timestamp_timescale_returns_none_when_absent() {
        let props = LocProperties::new();
        let encoded = props.encode().expect("encode に成功すること");
        assert_eq!(
            extract_timestamp_timescale(Some(&encoded)),
            Ok((None, None)),
            "Timestamp / Timescale が無ければ Ok((None, None)) であること"
        );
        assert_eq!(
            extract_timestamp_timescale(None),
            Ok((None, None)),
            "properties 自体が無ければ Ok((None, None)) であること"
        );
    }

    /// テスト用: IMMUTABLE_PROPERTIES (0x0B) の内側だけに値を持つ properties バイト列を
    /// 組み立てる
    ///
    /// IMMUTABLE_PROPERTIES の値は外側の Properties Length を伴わない delta-key KVP 列で
    /// ある (draft-ietf-moq-transport-23 §10.7 (Immutable Properties) / §8.3
    /// (Key-Value-Pair Structure))。内側のプロパティ列は `LocProperties::encode` で正規の
    /// KVP 表現を作り、先頭の Properties Length だけを読み飛ばして 0x0B の値に格納する。
    /// 外側の mutable リストには 0x0B だけを置く。
    fn immutable_only_properties_bytes(inner: &LocProperties) -> Vec<u8> {
        use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

        let encoded_inner = inner
            .encode()
            .expect("テストフィクスチャの内側 KVP の encode は成功する");
        let (_, length_field_len) = shiguredo_moqt::varint::decode(&encoded_inner)
            .expect("Properties Length の varint を読めること");

        let mut outer = LocProperties::new();
        outer.push(LocProperty {
            prop_id: PROP_IMMUTABLE_PROPERTIES,
            value: LocPropertyValue::Bytes(encoded_inner[length_field_len..].to_vec()),
        });
        outer
            .encode()
            .expect("テストフィクスチャの外側 KVP の encode は成功する")
    }

    /// IMMUTABLE_PROPERTIES (0x0B) の内側に任意のバイト列を持つ properties を組み立てる
    ///
    /// `LocProperties::encode` はローカル入力の検証として 0x0B の内側の構造・値域を検証する
    /// ため、破損した内側を意図的に持つフィクスチャは wire 形式を直接組み立てる。
    /// `video_config` を渡すと最上位リストに Video Config (0x0D) も置く。
    fn properties_with_inner_immutable(inner: &[u8], video_config: Option<&[u8]>) -> Vec<u8> {
        use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

        let mut kvp = Vec::new();
        shiguredo_moqt::varint::encode(PROP_IMMUTABLE_PROPERTIES, &mut kvp);
        shiguredo_moqt::varint::encode(inner.len() as u64, &mut kvp);
        kvp.extend_from_slice(inner);
        if let Some(video_config) = video_config {
            shiguredo_moqt::varint::encode(PROP_VIDEO_CONFIG - PROP_IMMUTABLE_PROPERTIES, &mut kvp);
            shiguredo_moqt::varint::encode(video_config.len() as u64, &mut kvp);
            kvp.extend_from_slice(video_config);
        }

        let mut wire = Vec::new();
        shiguredo_moqt::varint::encode(kvp.len() as u64, &mut wire);
        wire.extend_from_slice(&kvp);
        wire
    }

    /// IMMUTABLE_PROPERTIES の内側だけにある Video Config を取り出せること
    ///
    /// IMMUTABLE_PROPERTIES (0x0B) の内側だけに値がある Object を固定する。
    #[test]
    fn extract_video_config_reads_immutable_properties() {
        let config = vec![0x01, 0x64, 0x00, 0x1F];
        let mut inner = LocProperties::new();
        inner.push(LocProperty {
            prop_id: PROP_VIDEO_CONFIG,
            value: LocPropertyValue::Bytes(config.clone()),
        });
        let bytes = immutable_only_properties_bytes(&inner);
        assert_eq!(
            extract_video_config(Some(&bytes)),
            Ok(Some(config)),
            "IMMUTABLE_PROPERTIES の内側の Video Config を取り出せること"
        );
    }

    /// IMMUTABLE_PROPERTIES の内側だけにある Timestamp / Timescale を取り出せること
    ///
    /// display time を内側だけに置く publisher の Object を固定する。
    #[test]
    fn extract_timestamp_timescale_reads_immutable_properties() {
        let mut inner = LocProperties::new();
        inner.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(7_200_000),
        });
        inner.push(LocProperty {
            prop_id: PROP_TIMESCALE,
            value: LocPropertyValue::VarInt(90_000),
        });
        let bytes = immutable_only_properties_bytes(&inner);
        assert_eq!(
            extract_timestamp_timescale(Some(&bytes)),
            Ok((Some(7_200_000), Some(90_000))),
            "IMMUTABLE_PROPERTIES の内側の Timestamp / Timescale を取り出せること"
        );
    }

    /// IMMUTABLE_PROPERTIES の内側だけにある Audio Config を取り出せること
    ///
    /// Audio Config を内側だけに置く publisher の Object を固定する。
    #[test]
    fn extract_audio_config_reads_immutable_properties() {
        let head = build_test_opus_head(48_000, 1);
        let mut inner = LocProperties::new();
        inner.push(LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(head.clone()),
        });
        let bytes = immutable_only_properties_bytes(&inner);
        assert_eq!(
            extract_audio_config(Some(&bytes)),
            Ok(Some(head)),
            "IMMUTABLE_PROPERTIES の内側の Audio Config を取り出せること"
        );
    }

    /// IMMUTABLE_PROPERTIES の内側だけにある Video Frame Marking でキーフレーム判定できること
    ///
    /// Video Frame Marking を内側だけに置く publisher の Object を固定する。
    #[test]
    fn extract_video_keyframe_reads_immutable_properties() {
        for (marking, expected) in [(0x20u8, true), (0xC0, false)] {
            let mut inner = LocProperties::new();
            inner.push(LocProperty {
                prop_id: PROP_VIDEO_FRAME_MARKING,
                value: LocPropertyValue::Bytes(vec![marking]),
            });
            let bytes = immutable_only_properties_bytes(&inner);
            assert_eq!(
                extract_video_keyframe(Some(&bytes)),
                Ok(Some(expected)),
                "IMMUTABLE_PROPERTIES の内側の Video Frame Marking (marking={marking:#04x}) から I ビットを判定できること"
            );
        }
    }

    /// IMMUTABLE_PROPERTIES の内側だけにある LOC 固有の値域違反は Ok(None) になる
    ///
    /// 内側だけにある LOC 固有の検証 (Audio Level の 8 bit 超過など) は `LocProperties` の
    /// getter が `None` に写すため、抽出関数は「プロパティ無し」として `Ok(None)` を返す。
    /// この既知の制約 (docs/missing-features.md §4.1) を固定し、将来のエラー分類対応で
    /// 挙動が変わったときに気づけるようにする。
    #[test]
    fn malformed_inner_loc_property_is_reported_as_error() {
        let mut inner_bytes = Vec::new();
        shiguredo_moqt::varint::encode(PROP_AUDIO_LEVEL, &mut inner_bytes);
        shiguredo_moqt::varint::encode(256, &mut inner_bytes); // 0-255 の範囲外
        let bytes = properties_with_inner_immutable(&inner_bytes, None);

        // 内側の値域違反は LocProperties::decode が MalformedKeyValue として拒否するため、
        // どの抽出関数もエラーを返す (「値が無い」に潰さない)。
        assert!(
            extract_timestamp_timescale(Some(&bytes)).is_err(),
            "内側の値域違反は Timestamp / Timescale の取得エラーになること"
        );
        assert!(
            extract_video_config(Some(&bytes)).is_err(),
            "内側の値域違反は Video Config の取得エラーになること"
        );
        assert!(
            extract_video_keyframe(Some(&bytes)).is_err(),
            "内側の値域違反は Video Frame Marking の取得エラーになること"
        );
        assert!(
            extract_audio_config(Some(&bytes)).is_err(),
            "内側の値域違反は Audio Config の取得エラーになること"
        );
    }

    /// 内側の Video Frame Marking 長さ違反は取得エラーになる
    ///
    /// 内側だけの Video Frame Marking が 1-4 バイトの長さ違反を持つ場合、
    /// `LocProperties::decode` が MalformedKeyValue を返すため、`extract_video_keyframe` と
    /// `is_video_keyframe` はエラーを返す。書式違反をキーフレーム代用に潰さないことを固定する。
    #[test]
    fn malformed_inner_video_frame_marking_is_reported_as_error() {
        let mut inner_bytes = Vec::new();
        shiguredo_moqt::varint::encode(PROP_VIDEO_FRAME_MARKING, &mut inner_bytes);
        shiguredo_moqt::varint::encode(5, &mut inner_bytes); // 1-4 バイトの範囲外
        inner_bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05]);

        let bytes = properties_with_inner_immutable(&inner_bytes, Some(&[0xAA]));

        // 内側の Video Frame Marking 長さ違反は decode 全体を失敗させるため、
        // 最上位の Video Config も含めて抽出はエラーになる。
        assert!(
            extract_video_config(Some(&bytes)).is_err(),
            "内側の長さ違反は Video Config の取得エラーになること"
        );
        assert!(
            extract_video_keyframe(Some(&bytes)).is_err(),
            "内側の長さ違反は Video Frame Marking の取得エラーになること"
        );
        assert!(
            is_video_keyframe(Some(&bytes), Some(&[0xAA])).is_err(),
            "内側の長さ違反はキーフレーム判定のエラーになること"
        );
    }

    /// 終了要因ごとに後始末の送信有無が決まること
    #[test]
    fn cleanup_decisions_follow_termination_cause() {
        // 通常終了 (peer も自側も終了していない) は STOP_SENDING と GOAWAY / 正常 close を送る
        assert!(
            should_stop_sending(false, false),
            "通常終了では STOP_SENDING を送ること"
        );
        assert!(
            should_close_gracefully(false),
            "通常終了では GOAWAY と正常 close を送ること"
        );

        // peer が終了させた場合は STOP_SENDING だけを送らない
        assert!(
            !should_stop_sending(true, false),
            "peer が終了させた場合は STOP_SENDING を送らないこと"
        );
        assert!(
            should_close_gracefully(false),
            "peer が終了させた場合も GOAWAY と正常 close は送ること"
        );

        // 自側で終了コード付きに閉じた場合はどちらも送らない
        assert!(
            !should_stop_sending(false, true),
            "自側で閉じた場合は STOP_SENDING を送らないこと"
        );
        assert!(
            !should_close_gracefully(true),
            "自側で閉じた場合は GOAWAY と正常 close を送らないこと"
        );

        // 回収経路では peer の終了と自側の終了が同時に立ち得る
        assert!(
            !should_stop_sending(true, true),
            "両方が終了した場合は STOP_SENDING を送らないこと"
        );
        assert!(
            !should_close_gracefully(true),
            "両方が終了した場合は GOAWAY と正常 close を送らないこと"
        );
    }

    /// shutdown 時の STOP_SENDING 対象が active な購読に絞られること
    ///
    /// PUBLISH_DONE を受けた購読 (`active_requests` から外れた request id) と、request id
    /// が残っていても active でない購読は対象外にする (library (`shiguredo_moqt`) の
    /// `Session` は Terminated を拒否するため)。active な購読は送信対象に含める。
    #[test]
    fn stop_sending_targets_follow_active_requests() {
        let mut active_requests = HashSet::new();
        active_requests.insert(3);
        active_requests.insert(5);

        // active な request id (audio 5 / catalog 3) だけが対象になる。video 2 は active
        // から外れている (PUBLISH_DONE を受けた購読)
        let targets = stop_sending_targets(Some(2), Some(5), Some(3), &active_requests);
        assert_eq!(
            targets,
            vec![(TrackKind::Audio, 5), (TrackKind::Catalog, 3)],
            "active な購読だけを送信対象とすること"
        );

        // 全部の request id が active でなければ対象は空である (送らない)
        let empty: HashSet<u64> = HashSet::new();
        assert!(
            stop_sending_targets(Some(2), Some(5), Some(3), &empty).is_empty(),
            "active でない購読は対象外とすること"
        );

        // video / audio を購読していない場合 (request id が None) は対象に含まれない
        let targets = stop_sending_targets(None, None, Some(3), &active_requests);
        assert_eq!(
            targets,
            vec![(TrackKind::Catalog, 3)],
            "購読していない track は対象外とすること"
        );
    }

    /// 全 media track の終了判定が購読の有無、移行待ち、catalog を正しく扱うこと
    ///
    /// 移行済み track の PUBLISH_DONE と main ループの tick の両方から使う判定である。
    /// media の移行待ちがある間は終えない。catalog の恒久終了と移行待ちは media の判定に
    /// 影響しない。購読していない track は終了済みとして扱う。
    #[test]
    fn all_media_tracks_ended_requires_both_media_tracks_without_migration() {
        let none: HashSet<TrackKind> = HashSet::new();

        // 両方を購読していて両方が恒久終了したら終える
        let mut ended = HashSet::new();
        ended.insert(TrackKind::Video);
        ended.insert(TrackKind::Audio);
        assert!(
            all_media_tracks_ended(true, true, &ended, &none),
            "両方の media track が恒久終了したら終えること"
        );

        // 片方だけでは終えない
        let mut video_only = HashSet::new();
        video_only.insert(TrackKind::Video);
        assert!(
            !all_media_tracks_ended(true, true, &video_only, &none),
            "片方の media track が残っている間は終えないこと"
        );

        // media の移行待ちがある間は終えない
        let mut pending = HashSet::new();
        pending.insert(TrackKind::Audio);
        assert!(
            !all_media_tracks_ended(true, true, &ended, &pending),
            "media の移行待ちがある間は終えないこと"
        );

        // catalog の恒久終了と移行待ちは media の判定に影響しない
        let mut catalog = HashSet::new();
        catalog.insert(TrackKind::Catalog);
        assert!(
            all_media_tracks_ended(true, true, &ended, &catalog),
            "catalog の状態は media の終了判定に影響しないこと"
        );

        // 購読していない track は終了済みとして扱う (音声だけの購読)
        let mut audio_only = HashSet::new();
        audio_only.insert(TrackKind::Audio);
        assert!(
            all_media_tracks_ended(false, true, &audio_only, &none),
            "購読していない映像を待たずに終えること"
        );
    }

    /// 移行開始時の plan 組み立てと恒久終了化の対象が disposition を参照すること
    ///
    /// 終了待ち entry の `TrackEnded` / `Error` は plan から除外し (`permanently_ended_tracks`
    /// へ移す対象として返す)、`GoingAway` の entry は plan に含める。
    #[test]
    fn plan_for_migration_follows_pending_dispositions() {
        let base = ResubscribePlan {
            catalog_namespace: Some(
                TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること"),
            ),
            video: Some(SubscribeTarget {
                namespace: TrackNamespace::new(vec![b"live".to_vec()])
                    .expect("名前空間を作れること"),
                track_name: b"video".to_vec(),
            }),
            audio: None,
            rendezvous_timeout_ms: 10_000,
        };

        // 終了待ちが無ければ base の plan がそのまま使われる
        let empty: HashSet<TrackKind> = HashSet::new();
        let pending: HashMap<u64, (TrackKind, PublishDoneKind)> = HashMap::new();
        let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
        assert!(plan.catalog_namespace.is_some(), "catalog を含めること");
        assert!(plan.video.is_some(), "video を含めること");
        assert!(plan.audio.is_none(), "購読していない audio は含めないこと");
        assert!(resolve.is_empty(), "解消対象が無いこと");

        // video の PUBLISH_DONE(TRACK_ENDED) が終了待ちのまま移行が始まった場合:
        // plan から video を外し、恒久終了化の対象として返す
        let mut pending = HashMap::new();
        pending.insert(2, (TrackKind::Video, PublishDoneKind::TrackEnded));
        let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
        assert!(
            plan.video.is_none(),
            "恒久終了予定の video を plan から外すこと"
        );
        assert!(plan.catalog_namespace.is_some(), "catalog は維持すること");
        assert_eq!(
            resolve,
            vec![(2, TrackKind::Video)],
            "恒久終了化して entry を解消する対象として返すこと"
        );

        // PUBLISH_DONE(GOING_AWAY) は plan に含める (移行先で張り直す)。base に track が
        // ある GoingAway ケースで「含める」を固定する (外して解消もしない regress を
        // 検出できるようにする)
        let mut pending = HashMap::new();
        pending.insert(5, (TrackKind::Video, PublishDoneKind::GoingAway));
        let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
        assert!(
            plan.video.is_some(),
            "移行待ち (GoingAway) の track は plan に含めること"
        );
        assert!(resolve.is_empty(), "GoingAway は恒久終了化しないこと");

        // PUBLISH_DONE の Error disposition は TrackEnded と同じ恒久終了扱いであること
        let mut pending = HashMap::new();
        pending.insert(7, (TrackKind::Video, PublishDoneKind::Error));
        let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
        assert!(
            plan.video.is_none(),
            "エラー status の track を plan から外すこと"
        );
        assert_eq!(
            resolve,
            vec![(7, TrackKind::Video)],
            "エラー status の track を恒久終了化する対象として返すこと"
        );

        // cleanup 完了済みの恒久終了 track は plan から外れる (entry は解消済み)
        let mut ended: HashSet<TrackKind> = HashSet::new();
        ended.insert(TrackKind::Video);
        let pending: HashMap<u64, (TrackKind, PublishDoneKind)> = HashMap::new();
        let (plan, resolve) = plan_for_migration(&base, &ended, &pending);
        assert!(
            plan.video.is_none(),
            "恒久終了済みの video を plan から外すこと"
        );
        assert!(
            resolve.is_empty(),
            "既に恒久終了済みの entry は解消対象外とすること"
        );

        // SUBSCRIBE_TRACKS 由来の購読 (Discard) は移行先で張り直さないため、plan にも
        // 恒久終了化の対象にも載せない (媒体トラックの終了判定に混ざらないこと)
        let mut pending = HashMap::new();
        pending.insert(9, (TrackKind::Discard, PublishDoneKind::TrackEnded));
        let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
        assert!(plan.catalog_namespace.is_some(), "catalog は維持すること");
        assert!(plan.video.is_some(), "video は維持すること");
        assert!(
            resolve.is_empty(),
            "PUBLISH 起点の購読は恒久終了化しないこと"
        );
    }

    /// 終端済み購読の request stream GOAWAY の再発行判定が disposition と状態を参照すること
    ///
    /// tick の entry 解消 (恒久終了 / 移行待ち) と後着 GOAWAY の順序で
    /// `publish_done_pending` が空になっても判定が崩れないこと。
    #[test]
    fn reissue_request_target_and_send_stop_sending_follow_states() {
        let empty: HashSet<TrackKind> = HashSet::new();

        // 終了待ち entry なし (Established の通常再発行): 再発行して STOP_SENDING を送る
        assert_eq!(
            reissue_request_target(TrackKind::Video, None, &empty),
            Some(TrackKind::Video),
            "active な購読は再発行すること"
        );
        assert!(
            reissue_send_stop_sending(None, &empty, &empty, TrackKind::Video),
            "Established の通常再発行では STOP_SENDING を送ること"
        );

        // 終了待ち entry が TrackEnded / Error: 再発行しない (STOP_SENDING も送らない)
        assert_eq!(
            reissue_request_target(TrackKind::Video, Some(PublishDoneKind::TrackEnded), &empty),
            None,
            "恒久終了予定の購読は再発行しないこと"
        );
        assert!(
            !reissue_send_stop_sending(
                Some(PublishDoneKind::TrackEnded),
                &empty,
                &empty,
                TrackKind::Video
            ),
            "Terminated 済みの購読へ STOP_SENDING を送らないこと"
        );

        // 終了待ち entry が GoingAway: 再発行するが STOP_SENDING は送らない
        assert_eq!(
            reissue_request_target(TrackKind::Audio, Some(PublishDoneKind::GoingAway), &empty),
            Some(TrackKind::Audio),
            "移行待ちの購読は同じ session で再発行すること"
        );
        assert!(
            !reissue_send_stop_sending(
                Some(PublishDoneKind::GoingAway),
                &empty,
                &empty,
                TrackKind::Audio
            ),
            "Terminated 済みの購読へ STOP_SENDING を送らないこと"
        );

        // tick 解消済みの移行待ち (entry 無し、migration_pending_tracks に載っている):
        // 再発行するが STOP_SENDING は送らない (Terminated 済み)
        let mut migration_pending: HashSet<TrackKind> = HashSet::new();
        migration_pending.insert(TrackKind::Audio);
        assert_eq!(
            reissue_request_target(TrackKind::Audio, None, &empty),
            Some(TrackKind::Audio),
            "移行待ち解消済みの購読も再発行すること"
        );
        assert!(
            !reissue_send_stop_sending(None, &empty, &migration_pending, TrackKind::Audio),
            "tick 解消済みの Terminated 済み購読へ STOP_SENDING を送らないこと"
        );

        // catalog の GoingAway (tick 解消済み) も移行待ち集合で保護される。Terminated
        // 済みのため STOP_SENDING は送らない (media と同一の規則)
        let mut catalog_pending: HashSet<TrackKind> = HashSet::new();
        catalog_pending.insert(TrackKind::Catalog);
        assert_eq!(
            reissue_request_target(TrackKind::Catalog, None, &empty),
            Some(TrackKind::Catalog),
            "tick 解消済みの catalog 移行待ちも再発行すること"
        );
        assert!(
            !reissue_send_stop_sending(None, &empty, &catalog_pending, TrackKind::Catalog),
            "tick 解消済みの Terminated 済み catalog へ STOP_SENDING を送らないこと"
        );

        // 恒久終了済みの track は再発行しない
        let mut ended: HashSet<TrackKind> = HashSet::new();
        ended.insert(TrackKind::Video);
        assert_eq!(
            reissue_request_target(TrackKind::Video, None, &ended),
            None,
            "恒久終了済みの track を再発行しないこと"
        );
        assert!(
            !reissue_send_stop_sending(None, &ended, &empty, TrackKind::Video),
            "恒久終了済みの購読へ STOP_SENDING を送らないこと"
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
    /// セッション終了として扱わないエラーは後始末 (stream task の join と録画の finalize) を
    /// 終えてから `run` の戻り値として返る (終了コード 1)。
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
            Error::Moqt(MessageError::UnexpectedEof),
        ] {
            assert!(
                !is_transport_session_end(&error),
                "transport 以外のエラーはセッション終了として扱わないこと: {error}"
            );
        }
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

    /// 検出した書式違反が main ループへ終了依頼として届くこと
    ///
    /// stream task は `request_session_termination` で終了コードと理由を送り、
    /// main ループが `MoqtClient::close` を呼ぶ。ここでは送信までを固定する
    /// (close の実行は transport を必要とするため実機確認で扱う)。
    #[tokio::test]
    async fn request_session_termination_sends_error_and_keeps_first_request() {
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel::<SessionError>(1);

        // 書式違反は MALFORMED_KEY_VALUE (0x6) として送られる
        let error = MessageError::MalformedKeyValue("LOC property value is out of range");
        request_session_termination(&termination_tx, &error);

        // 容量 1 のため、依頼が積まれている間の 2 件目は届かない (panic もしない)
        request_session_termination(&termination_tx, &MessageError::UnexpectedEof);

        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), termination_rx.recv())
                .await
                .expect("終了依頼が送られること"),
            Some(SessionError::new(
                SESSION_MALFORMED_KEY_VALUE,
                "LOC property value is out of range",
            )),
            "先に積まれた書式違反の依頼が届き、後続の依頼で置き換わらないこと"
        );
    }

    /// 検証: 整合する場合は警告が 0 件
    #[test]
    fn validate_audio_config_matching_values_no_warnings() {
        let head = shiguredo_moqt::loc::audio_config::OpusHead {
            channel_count: 1,
            input_sample_rate: 48_000,
            pre_skip: 0,
            output_gain: 0,
        };
        let warnings = validate_audio_config(&head, 48_000, 1);
        assert!(
            warnings.is_empty(),
            "整合する場合は警告が 0 件であること: {warnings:?}"
        );
    }

    /// 検証: Input Sample Rate 不一致で警告が出ること (値 0 は unspecified のため不一致としない)
    #[test]
    fn validate_audio_config_sample_rate_mismatch_warns() {
        let head = shiguredo_moqt::loc::audio_config::OpusHead {
            channel_count: 1,
            input_sample_rate: 44_100,
            pre_skip: 0,
            output_gain: 0,
        };
        let warnings = validate_audio_config(&head, 48_000, 1);
        assert_eq!(
            warnings.len(),
            1,
            "Sample Rate 不一致で警告が 1 件であること"
        );
        assert!(
            warnings[0].contains("input sample rate 44100")
                && warnings[0].contains("catalog sample rate 48000")
                && warnings[0].contains("does not affect playback"),
            "警告に OpusHead と catalog の両方の値と再生非影響の旨が含まれること: {}",
            warnings[0],
        );
        // unspecified (0) は不一致としない
        let head_zero = shiguredo_moqt::loc::audio_config::OpusHead {
            channel_count: 1,
            input_sample_rate: 0,
            pre_skip: 0,
            output_gain: 0,
        };
        assert!(
            validate_audio_config(&head_zero, 48_000, 1).is_empty(),
            "Input Sample Rate 0 (unspecified) は不一致としないこと"
        );
    }

    /// 検証: Channel Count 不一致で警告が出ること
    #[test]
    fn validate_audio_config_channel_mismatch_warns() {
        let head = shiguredo_moqt::loc::audio_config::OpusHead {
            channel_count: 2,
            input_sample_rate: 48_000,
            pre_skip: 0,
            output_gain: 0,
        };
        let warnings = validate_audio_config(&head, 48_000, 1);
        assert_eq!(
            warnings.len(),
            1,
            "Channel Count 不一致で警告が 1 件であること"
        );
        assert!(
            warnings[0].contains("channel count 2") && warnings[0].contains("channelConfig 1"),
            "警告に OpusHead と catalog の両方の値が含まれること: {}",
            warnings[0],
        );
    }

    /// 検証: Sample Rate と Channel Count の両方が不一致なら警告が 2 件
    #[test]
    fn validate_audio_config_both_mismatch_warns_twice() {
        let head = shiguredo_moqt::loc::audio_config::OpusHead {
            channel_count: 2,
            input_sample_rate: 44_100,
            pre_skip: 0,
            output_gain: 0,
        };
        let warnings = validate_audio_config(&head, 48_000, 1);
        assert_eq!(
            warnings.len(),
            2,
            "両方の不一致で警告が 2 件であること: {warnings:?}"
        );
    }

    /// FETCH 応答 stream を映像 / カタログへ振り分けること
    ///
    /// 音声のメディア FETCH は発行しないため、対応表の値 (`FetchTarget`) に音声は無い。
    /// catalog 購読の fill fetch stream はカタログとして適用する (移行後に catalog を張り
    /// 直すと、FILL_PARAMETERS 付き SUBSCRIBE への fill fetch stream で完全な catalog が
    /// 届く。読み捨てると移行中に更新された catalog が反映されない。
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics)。draft 由来の仕様であり将来変更
    /// されうる)。
    #[test]
    fn fetch_stream_action_routes_media_fetches() {
        let mut fetch_targets = HashMap::new();
        fetch_targets.insert(10, FetchTarget::Video);
        fetch_targets.insert(11, FetchTarget::Catalog);
        assert_eq!(
            fetch_stream_action(10, &fetch_targets),
            FetchStreamAction::DeliverVideo,
            "映像の FETCH 応答は映像の配送経路へ流すこと"
        );
        assert_eq!(
            fetch_stream_action(11, &fetch_targets),
            FetchStreamAction::DeliverCatalog,
            "catalog 購読の fill fetch 応答はカタログへ流すこと"
        );
    }

    /// 対応表に無い Request ID は配送先なしとして扱うこと
    ///
    /// `fetch_targets` は自側が発行した要求 (映像 FETCH と catalog 購読) の Request ID だけを
    /// 持つ。PUBLISH 起点の初回 fill は peer の PUBLISH の Request ID を載せるため
    /// (draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams))、表に
    /// 現れない。`Ignore` は「このアプリに配送先が無い」ことだけを意味し、Session への登録
    /// (FETCH_HEADER の受理と stream の会計) は [`handle_stream_body`] が本判定より先に
    /// [`DataPlaneHandle::recv_fetch_header`] で行う。この順序により、表に無いことだけを理由に
    /// PUBLISH 起点の fill を Session へ届けずに失うことはない。
    #[test]
    fn fetch_stream_action_ignores_unknown_request_ids() {
        let mut fetch_targets = HashMap::new();
        fetch_targets.insert(10, FetchTarget::Video);
        fetch_targets.insert(11, FetchTarget::Catalog);
        assert_eq!(
            fetch_stream_action(0, &fetch_targets),
            FetchStreamAction::Ignore,
            "対応表に無い Request ID の stream は読み捨てること"
        );
    }

    /// 保留待ちの間は同時処理枠を手放し、待機後に取り直すこと
    ///
    /// fill の保留は PUBLISH の到着を最長 5 秒待つ。その間も枠を保持すると、保留が
    /// `MAX_CONCURRENT_STREAMS` 本そろったときに他の stream の処理が止まる。
    /// 手放している間はセマフォの空きが増え、取り直すと元に戻ることを固定する。
    #[tokio::test]
    async fn stream_slot_releases_and_reacquires_permit() {
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = std::sync::Arc::clone(&semaphore)
            .acquire_owned()
            .await
            .expect("テストフィクスチャの前提条件を満たす");
        let mut slot = StreamSlot::new(std::sync::Arc::clone(&semaphore), permit);
        assert_eq!(semaphore.available_permits(), 0, "枠を保持していること");
        slot.release();
        assert_eq!(semaphore.available_permits(), 1, "待機の前に枠を手放すこと");
        slot.reacquire().await;
        assert_eq!(
            semaphore.available_permits(),
            0,
            "待機の後に枠を取り直すこと"
        );
    }

    /// テスト用: Opus の 20 ms フレームを 1 つエンコードする
    ///
    /// 入力は無音 (全 0 サンプル) とする。エンコーダは本物 (shiguredo_opus) を使う。
    fn encode_opus_silence(sample_rate: u32, channels: u8) -> Vec<u8> {
        let mut config = EncoderConfig::new(sample_rate, channels);
        config.bitrate = Some(64_000);
        config.application = Some(Application::Audio);
        config.frame_duration = Some(FrameDuration::Ms20);
        let mut encoder = Encoder::new(config).expect("Opus エンコーダを生成できること");
        let pcm = vec![0i16; encoder.frame_samples() * usize::from(channels)];
        encoder
            .encode(&pcm)
            .expect("無音の Opus フレームをエンコードできること")
    }

    /// テスト用: RFC 7845 §5.1 (Identification Header) の OpusHead を組み立てる
    ///
    /// publisher が Audio Config に載せる値と同じ形式である。
    fn opus_head(sample_rate: u32, channels: u8) -> Vec<u8> {
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.push(1);
        head.push(channels);
        head.extend_from_slice(&0u16.to_le_bytes());
        head.extend_from_slice(&sample_rate.to_le_bytes());
        head.extend_from_slice(&0u16.to_le_bytes());
        head.push(0);
        head
    }

    /// テスト用: 音声 Object の LOC Properties を組み立てる
    ///
    /// publisher は 1 audio chunk = 1 Object = 1 Group の datagram に Timestamp / Timescale を
    /// 載せ、最初の Object にだけ Audio Config (OpusHead) を載せる
    /// (draft-ietf-moq-loc-05 §4.1)。
    fn audio_loc_properties(
        timestamp: u64,
        timescale: u64,
        audio_config: Option<&[u8]>,
    ) -> LocProperties {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(timestamp),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESCALE,
            value: LocPropertyValue::VarInt(timescale),
        });
        if let Some(config) = audio_config {
            props.push(LocProperty {
                prop_id: PROP_AUDIO_CONFIG,
                value: LocPropertyValue::Bytes(config.to_vec()),
            });
        }
        props
    }

    /// テスト用: Timescale を載せない LOC プロパティ (壁時計の TIMESTAMP) を組み立てる
    ///
    /// Timescale が無いときの Timestamp は Unix epoch からのマイクロ秒である
    /// (draft-ietf-moq-loc-05 §2.3.1.1)。受信の入口の入力の遅れを測れる音はこの形である。
    fn audio_loc_properties_without_timescale(
        timestamp: u64,
        audio_config: Option<&[u8]>,
    ) -> LocProperties {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(timestamp),
        });
        if let Some(config) = audio_config {
            props.push(LocProperty {
                prop_id: PROP_AUDIO_CONFIG,
                value: LocPropertyValue::Bytes(config.to_vec()),
            });
        }
        props
    }

    /// テスト用: OBJECT_DATAGRAM のワイヤ表現を組み立てる
    ///
    /// 位置は Group ID と Object ID で指定する (取り違えを検出できるようにするため)。
    fn object_datagram_wire(
        track_alias: u64,
        group_id: u64,
        object_id: u64,
        properties: Option<&LocProperties>,
        payload: &[u8],
        status: Option<u64>,
    ) -> Vec<u8> {
        let datagram = ObjectDatagram {
            track_alias,
            group_id,
            object_id,
            publisher_priority: Some(128),
            properties_data: properties
                .map(|props| props.encode().expect("LOC プロパティを encode できること")),
            end_of_group: false,
            status,
        };
        let mut raw = datagram
            .encode()
            .expect("OBJECT_DATAGRAM を encode できること");
        raw.extend_from_slice(payload);
        raw
    }

    /// 再生予約を行わず、すべての復号出力を検査するためのチャネルを作る
    fn test_audio_channel() -> (
        AudioFrameSender,
        std::sync::mpsc::Receiver<DecodedAudioFrame>,
    ) {
        let (sender, receiver) = std::sync::mpsc::channel();
        (sender.into(), receiver)
    }

    /// テスト用: 音声 Object を配送する `AudioDelivery` を作る
    ///
    /// catalog は 48 kHz / 1ch の Opus を宣言しているものとする。`recorder` が `None` のときは
    /// 録画しない。`delivery_order` は購読で共有する送出順の状態であり、呼び出し側が
    /// `AudioDelivery` より長く保持する。`session_generation` はこの配送経路が読む session の
    /// 世代であり、`audio_config_validated_generation` と比べて Audio Config の処理可否を決める。
    fn test_audio_delivery<'a>(
        audio_tx: &'a AudioFrameSender,
        audio_config_validated_generation: &'a std::sync::atomic::AtomicU64,
        session_generation: u64,
        termination_tx: &'a tokio::sync::mpsc::Sender<SessionError>,
        catch_up: &'a std::sync::Mutex<AudioReceiveCatchUp>,
        delivery_order: &'a std::sync::Mutex<AudioDeliveryOrder>,
        recorder: Option<&'a RecorderSender>,
    ) -> AudioDelivery<'a> {
        AudioDelivery {
            audio_tx,
            audio_config_validated_generation,
            session_generation,
            codec: AudioCodecKind::Opus,
            catalog_sample_rate: 48_000,
            catalog_channels: 1,
            recorder,
            termination_tx,
            catch_up,
            delivery_order,
        }
    }

    /// datagram で届いた音声 Object が subgroup stream と同じ経路でデコードされること
    ///
    /// moq-pub は `--audio-subgroup` を指定しない限り 1 audio chunk = 1 Object = 1 Group の datagram を送る
    /// (draft-ietf-moq-loc-05 §4.1)。購読側は payload を decode してデコード済みフレームを
    /// 送出する必要がある。
    #[tokio::test]
    async fn audio_datagram_object_is_decoded_into_a_frame() {
        const AUDIO_ALIAS: u64 = 7;

        let packet = encode_opus_silence(48_000, 1);
        let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
        let raw = object_datagram_wire(AUDIO_ALIAS, 0, 0, Some(&properties), &packet, None);

        // 購読では audio track の alias が Audio として登録される
        let mut track_map = HashMap::new();
        track_map.insert(AUDIO_ALIAS, TrackKind::Audio);
        let DatagramAction::DeliverAudio { datagram, payload } =
            plan_datagram(&raw, &track_map, false, false)
        else {
            panic!("音声トラックの datagram は配送対象になること");
        };
        assert_eq!(
            payload,
            packet.as_slice(),
            "header の消費バイト数より後ろが payload であること"
        );

        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        let deliver = delivery
            .deliver(
                Some(Location {
                    group_id: datagram.group_id,
                    object_id: datagram.object_id,
                }),
                datagram.properties_data.as_deref(),
                payload,
                Some(&mut decoder),
            )
            .await;
        assert!(deliver, "デコードに成功したときは配送を継続すること");

        let frame = audio_rx
            .try_recv()
            .expect("デコード済みの音声フレームが届くこと");
        assert_eq!(
            frame.sample_rate, 48_000,
            "サンプルレートは catalog の値であること"
        );
        assert_eq!(frame.channels, 1, "チャンネル数は catalog の値であること");
        assert!(!frame.pcm.is_empty(), "PCM が空でないこと");
        // LOC の Timestamp 960 / Timescale 48000 は 20 ms である
        assert_eq!(
            frame.pts_us, 20_000,
            "LOC の Timestamp がマイクロ秒へ換算されること"
        );
        // 復号へ渡す直前の到着時刻は、復号の出力が揃った時刻以前である
        assert!(
            frame.arrival_us <= frame.decoded_us,
            "復号へ渡す直前の到着時刻は復号の完了時刻以前であること: \
             arrival_us={}, decoded_us={}",
            frame.arrival_us,
            frame.decoded_us,
        );
        // どちらも受信側の壁時計 (Unix epoch マイクロ秒) であり、このテストの実行時刻を
        // 大きく超えない
        let now_us = crate::wall_clock_us();
        assert!(
            frame.arrival_us > 0 && frame.decoded_us <= now_us,
            "到着時刻と復号の完了時刻は受信側の壁時計であること: \
             arrival_us={}, decoded_us={}, now_us={}",
            frame.arrival_us,
            frame.decoded_us,
            now_us,
        );
        assert_eq!(
            audio_config_validated_generation.load(Ordering::Acquire),
            1,
            "Audio Config を検証済みとして記録すること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
    }

    /// Object Status のみの Object と未知の alias はメディアとして扱わないこと
    ///
    /// Object Status のみの Object は payload を持たず (draft-ietf-moq-transport-23 §11.2.1)、
    /// 未知の alias は Session が Accepted にしない。どちらも payload を decode しない。
    #[test]
    fn plan_datagram_ignores_objects_without_media() {
        const AUDIO_ALIAS: u64 = 7;

        let mut track_map = HashMap::new();
        track_map.insert(AUDIO_ALIAS, TrackKind::Audio);

        // Object Status のみ (payload なし) の Object
        let status_only = object_datagram_wire(AUDIO_ALIAS, 0, 0, None, &[], Some(0x0));
        assert!(
            matches!(
                plan_datagram(&status_only, &track_map, false, false),
                DatagramAction::Ignore
            ),
            "Object Status のみの Object は配送しないこと"
        );

        // 購読していない alias
        let properties = audio_loc_properties(960, 48_000, None);
        let unknown_alias =
            object_datagram_wire(AUDIO_ALIAS + 1, 0, 0, Some(&properties), b"payload", None);
        assert!(
            matches!(
                plan_datagram(&unknown_alias, &track_map, false, false),
                DatagramAction::Ignore
            ),
            "未知の alias は配送しないこと"
        );
    }

    /// 映像とカタログの datagram は非対応のトラックとして報告されること
    ///
    /// LOC の映像は 1 group = 1 unidirectional stream で配送される
    /// (draft-ietf-moq-loc-05 §4.2)。moq-sub は datagram の映像 / カタログを扱わない。
    #[test]
    fn plan_datagram_reports_tracks_this_subscriber_does_not_handle() {
        let mut track_map = HashMap::new();
        track_map.insert(1, TrackKind::Video);
        track_map.insert(2, TrackKind::Catalog);

        let properties = audio_loc_properties(960, 48_000, None);
        for alias in [1u64, 2u64] {
            let raw = object_datagram_wire(alias, 0, 0, Some(&properties), b"payload", None);
            assert!(
                matches!(
                    plan_datagram(&raw, &track_map, false, false),
                    DatagramAction::Unsupported { track_alias } if track_alias == alias
                ),
                "映像 / カタログの datagram は非対応として報告すること: alias={alias}"
            );
        }
    }

    /// datagram 受信ループは空バッチのときだけ休むこと
    ///
    /// `recv_datagrams` は QUIC と QMux では 1 件以上届くまで待つため、バッチがあるときに
    /// sleep するとそのまま受信から再生までの遅延になる。WebTransport の
    /// `take_buffered_datagrams` はバッファが空でも即座に返りうるため、空のときだけ sleep して
    /// 空回りを防ぐ。
    #[test]
    fn datagram_receive_loop_sleeps_only_for_an_empty_batch() {
        assert!(
            should_sleep_after_datagram_batch(0),
            "空のバッチでは sleep して空回りを防ぐこと"
        );
        for batch_len in [1, 2, 10, 1_000] {
            assert!(
                !should_sleep_after_datagram_batch(batch_len),
                "1 件以上届いたバッチでは sleep しないこと: batch_len={batch_len}"
            );
        }
    }

    /// data stream の復号エラー分類: 終了対象のみ依頼されること
    #[tokio::test]
    async fn decode_error_requests_session_termination_only_for_terminating_errors() {
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel::<SessionError>(1);
        // 対象外: UnexpectedEof と MalformedTrack は依頼しない
        request_session_termination_for_decode_error(&termination_tx, &MessageError::UnexpectedEof);
        request_session_termination_for_decode_error(
            &termination_tx,
            &MessageError::MalformedTrack("malformed track"),
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "対象外の復号エラーではセッション終了を依頼しないこと"
        );

        // 対象: ProtocolViolation は PROTOCOL_VIOLATION (0x3) で依頼する
        request_session_termination_for_decode_error(
            &termination_tx,
            &MessageError::ProtocolViolation("bad subgroup header"),
        );
        let termination = termination_rx
            .try_recv()
            .expect("セッション終了が依頼されること");
        assert_eq!(
            termination.code,
            shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION,
            "PROTOCOL_VIOLATION の終了コードであること"
        );
    }

    /// 途中終了の FIN だけを mid-object FIN として報告すること
    #[test]
    fn mid_object_fin_reports_only_fin_with_unexpected_eof() {
        use shiguredo_moqt::error::MessageError;
        assert!(
            mid_object_fin_should_report(&RequestStreamEnd::Fin, &Err(MessageError::UnexpectedEof)),
            "FIN + UnexpectedEof は報告すること"
        );
        assert!(
            !mid_object_fin_should_report(&RequestStreamEnd::Fin, &Ok(())),
            "Object 境界の FIN は報告しないこと"
        );
        assert!(
            !mid_object_fin_should_report(
                &RequestStreamEnd::Reset {
                    error_code: Some(1),
                    reliable_size: None,
                },
                &Err(MessageError::UnexpectedEof)
            ),
            "RESET_STREAM は §11.3.2 の正常経路であり報告しないこと"
        );
    }

    /// peer request の拒否コード: PUBLISH だけ UNINTERESTED になり、それ以外は NOT_SUPPORTED
    #[test]
    fn request_rejection_uses_uninterested_only_for_publish() {
        use shiguredo_moqt::error::{REQUEST_NOT_SUPPORTED, REQUEST_UNINTERESTED};
        use shiguredo_moqt::message::{Publish, RequestOk};
        use shiguredo_moqt::track_properties::TrackProperties;
        let publish = ControlMessage::Publish(Publish {
            request_id: 1,
            track_namespace: TrackNamespace::new(Vec::new())
                .expect("空の namespace を作成できること"),
            track_name: b"cam".to_vec(),
            track_alias: 700,
            parameters: MessageParameters::new(),
            track_properties: TrackProperties::new(),
        });
        assert_eq!(
            request_rejection(&publish).0,
            REQUEST_UNINTERESTED,
            "PUBLISH は UNINTERESTED で拒否すること"
        );
        let other = ControlMessage::RequestOk(RequestOk {
            parameters: MessageParameters::new(),
            track_properties: TrackProperties::new(),
        });
        assert_eq!(
            request_rejection(&other).0,
            REQUEST_NOT_SUPPORTED,
            "PUBLISH 以外は NOT_SUPPORTED で拒否すること"
        );
    }

    /// LOC Properties の書式違反でセッション終了を依頼すること
    ///
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は書式違反の受信を
    /// セッション終了の対象とする MUST を定める。datagram 経路も stream 経路と同じ扱いにする。
    #[tokio::test]
    async fn audio_delivery_requests_session_termination_on_malformed_loc_properties() {
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );

        // Properties Length の宣言に対して実データが足りない壊れたバイト列
        let deliver = delivery
            .deliver(Some(loc(1, 0)), Some(&[0xFF, 0xFF, 0xFF]), b"payload", None)
            .await;

        assert!(!deliver, "書式違反では配送を打ち切ること");
        let termination = termination_rx
            .try_recv()
            .expect("セッション終了が依頼されること");
        assert_eq!(
            termination.code,
            shiguredo_moqt::error::SESSION_MALFORMED_OBJECT,
            "Object の直列化を復号できないため MALFORMED_OBJECT であること"
        );
        assert!(
            audio_rx.try_recv().is_err(),
            "書式違反の Object はデコードしないこと"
        );
    }

    /// テスト用: 同じ LOC Property ID を繰り返す Properties の wire 表現を作る
    ///
    /// LOC Properties は `Properties Length (varint) | Key-Value-Pairs...` であり、同じ ID は
    /// delta=0 で表現する。単一に限られる既知 ID を繰り返すと malformed Track
    /// (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1 (Malformed
    /// Tracks) 条件 9)、未知 ID を繰り返すと正当な複数インスタンスになる。
    fn duplicate_loc_properties(prop_id: u64, values: &[u64]) -> Vec<u8> {
        let mut inner = Vec::new();
        shiguredo_moqt::varint::encode(prop_id, &mut inner);
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                shiguredo_moqt::varint::encode(0, &mut inner);
            }
            shiguredo_moqt::varint::encode(*value, &mut inner);
        }
        let mut block = Vec::new();
        shiguredo_moqt::varint::encode(inner.len() as u64, &mut block);
        block.extend_from_slice(&inner);
        block
    }

    /// 音声配送は既知 LOC Property の重複をセッション終了へ変換しないこと
    ///
    /// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1 (Malformed
    /// Tracks) 条件 9 はセッション終了ではなく購読 / fetch の cancel を求める。Session の
    /// data plane が同じ Object Properties を decode して cancel 済みのため、ここでは
    /// セッション終了を依頼せず、この Object だけを捨てて配送を続ける。
    #[tokio::test]
    async fn audio_delivery_does_not_request_session_termination_on_malformed_track() {
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );

        // TIMESTAMP (0x10) を 2 インスタンス持つ Object Properties
        let properties = duplicate_loc_properties(0x10, &[1_000, 2_000]);
        let deliver = delivery
            .deliver(Some(loc(1, 0)), Some(&properties), b"payload", None)
            .await;

        assert!(
            deliver,
            "malformed Track はこの Object だけを捨てて配送を続けること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "malformed Track でセッション終了を依頼しないこと"
        );
        assert!(
            audio_rx.try_recv().is_err(),
            "malformed Track の Object はデコードしないこと"
        );
    }

    /// 音声配送は未知 LOC Property の複数インスタンスを受理すること
    ///
    /// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) の "MUST allow multiple
    /// instances of the Property" / §16.8 (Properties) の "Endpoints MUST ignore unknown
    /// Property types"。
    #[tokio::test]
    async fn audio_delivery_accepts_unknown_duplicate_loc_properties() {
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );

        // 未知 ID (0x1000) を同値・異値で 2 インスタンス持つ Object Properties
        let properties = duplicate_loc_properties(0x1000, &[1, 2]);
        let deliver = delivery
            .deliver(Some(loc(1, 0)), Some(&properties), b"payload", None)
            .await;

        assert!(deliver, "未知 ID の重複は配送を妨げないこと");
        assert!(
            termination_rx.try_recv().is_err(),
            "未知 ID の重複でセッション終了を依頼しないこと"
        );
        assert!(
            audio_rx.try_recv().is_err(),
            "デコーダが無いためフレームは送出しないこと"
        );
    }

    /// 映像配送は既知 LOC Property の重複をセッション終了へ変換しないこと
    ///
    /// 音声配送と同じく、malformed Track はセッション終了ではなく配送の打ち切りになる。
    #[tokio::test]
    async fn video_delivery_does_not_request_session_termination_on_malformed_track() {
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };

        // VIDEO_CONFIG (0x0D) を 2 インスタンス持つ Object Properties を手組みする
        // (奇数型は長さ付きバイト列であり、`duplicate_loc_properties` は varint 値専用のため)
        let mut inner = Vec::new();
        shiguredo_moqt::varint::encode(0x0D, &mut inner);
        shiguredo_moqt::varint::encode(1, &mut inner);
        inner.push(0xAA);
        shiguredo_moqt::varint::encode(0, &mut inner);
        shiguredo_moqt::varint::encode(1, &mut inner);
        inner.push(0xBB);
        let mut properties = Vec::new();
        shiguredo_moqt::varint::encode(inner.len() as u64, &mut properties);
        properties.extend_from_slice(&inner);

        // deliver_video_object は位置の記録を行わないため、この経路では空の状態を渡す
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: None,
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
        };
        let result =
            deliver_video_object(10, 0, Some(&properties), b"payload", None, &delivery).await;

        assert!(
            matches!(result, VideoDelivery::MalformedTrack),
            "malformed Track として配送を打ち切ること: {result:?}"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "malformed Track でセッション終了を依頼しないこと"
        );
        assert!(
            frame_rx.try_recv().is_err(),
            "malformed Track の Object は送出しないこと"
        );
    }

    /// FETCH 応答の映像配送が malformed Track で打ち切られたら stream を後始末すること
    ///
    /// FETCH 応答 stream を Session の会計に残したままだと、DATA_STREAM_TIMEOUT
    /// (30 秒) でセッションが閉じる。malformed Track はセッション終了ではなく
    /// 購読 / fetch の cancel で扱うため、STOP_SENDING と drain で会計から外す必要がある。
    /// 配送の継続とセッション終了の依頼では後始末しないことも固定する。
    #[test]
    fn video_fetch_stream_cleanup_follows_the_delivery_outcome() {
        assert!(
            video_fetch_stream_needs_cleanup(VideoDelivery::MalformedTrack),
            "malformed Track では STOP_SENDING と drain で stream を会計から外すこと"
        );
        assert!(
            !video_fetch_stream_needs_cleanup(VideoDelivery::Delivered(1)),
            "配送を続ける Object では stream を打ち切らないこと"
        );
        assert!(
            !video_fetch_stream_needs_cleanup(VideoDelivery::Terminated),
            "セッション終了を依頼したら stream の後始末はしないこと"
        );
    }

    /// datagram の音声 Object が MP4 へ保存されること
    ///
    /// `--mp4` は受信した payload を再エンコードせずに mux する。datagram 経路も
    /// stream 経路と同じ `record_audio_object` を通るため、録画対象になる。
    #[tokio::test]
    async fn audio_delivery_records_a_datagram_audio_object() {
        let path =
            std::env::temp_dir().join(format!("moq-sub-datagram-audio-{}.mp4", std::process::id()));
        std::fs::remove_file(&path).ok();

        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let packet = encode_opus_silence(48_000, 1);
        let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
        let (audio_tx, _audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            Some(&recorder_sender),
        );

        // 再生しない指定と同じくデコーダ無しでも録画は行う
        let properties_bytes = properties
            .encode()
            .expect("LOC プロパティを encode できること");
        let deliver = delivery
            .deliver(Some(loc(0, 0)), Some(&properties_bytes), &packet, None)
            .await;
        assert!(deliver, "録画のみの経路でも配送を継続すること");
        recorder.finish().expect("MP4 を finalize できること");

        // 書き出した MP4 を読み戻し、audio トラック 1 本にサンプルが 1 つ入っていることを見る
        let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
        let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(shiguredo_mp4::demux::Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        assert_eq!(
            demuxer
                .tracks()
                .expect("トラック情報を取得できること")
                .len(),
            1,
            "audio トラック 1 本の MP4 になること"
        );
        let mut samples = 0;
        while demuxer
            .next_sample()
            .expect("サンプルを読めること")
            .is_some()
        {
            samples += 1;
        }
        assert_eq!(
            samples, 1,
            "datagram で届いた音声が 1 サンプル保存されること"
        );

        std::fs::remove_file(&path).ok();
    }

    /// テスト用: 位置を作る
    fn loc(group_id: u64, object_id: u64) -> Location {
        Location {
            group_id,
            object_id,
        }
    }

    /// テスト用: LOC の TIMESTAMP と位置を指定して音声 Object を 1 つ配送する
    ///
    /// Timescale は 1_000_000 とする。Timestamp がそのままマイクロ秒になり、受信側の
    /// 壁時計と比べられる値 (draft-ietf-moq-loc-05 §2.3.1.1) をそのまま渡せる。
    async fn deliver_audio_at(
        delivery: &AudioDelivery<'_>,
        decoder: &mut AudioDecoder,
        location: Option<Location>,
        pts_us: i64,
        payload: &[u8],
    ) -> bool {
        let timestamp = u64::try_from(pts_us).expect("TIMESTAMP は 0 以上であること");
        let properties = audio_loc_properties(timestamp, 1_000_000, None);
        let properties_bytes = properties
            .encode()
            .expect("LOC プロパティを encode できること");
        delivery
            .deliver(location, Some(&properties_bytes), payload, Some(decoder))
            .await
    }

    /// 再生側が止まっている間も復号を続け、再開時には新しい音から鳴らせること
    #[tokio::test]
    async fn audio_delivery_keeps_the_newest_pcm_when_playout_falls_behind() {
        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = crate::audio_playout_queue::channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        // 取り出さないまま 20 ms の実 Opus を 10 件復号し、再生前に PCM を溜める。
        let locations: Vec<_> = (1..=10).map(|group| loc(group, 0)).collect();
        for (index, &location) in locations.iter().enumerate() {
            let pts_us = i64::try_from(index).expect("添字を変換できること") * 20_000;
            assert!(
                deliver_audio_at(&delivery, &mut decoder, Some(location), pts_us, &packet).await,
                "再生待ちの上限を超えても音声の受信を続けること"
            );
        }

        let ready: Vec<_> = std::iter::from_fn(|| audio_rx.try_recv().ok())
            .map(|(frame, _)| frame.location.expect("音声 Object の位置が残ること"))
            .collect();
        let drops = audio_rx.drops();
        assert!(ready.len() <= 8, "再生待ちに 160 ms を超えて残さないこと");
        if drops.expired == 0 {
            assert_eq!(ready, locations[2..], "古い 2 件だけを捨てること");
        } else {
            // テストの実行中にも、スレッドが一時停止されれば待ち時間超過で捨てる。
            assert!(
                ready
                    .iter()
                    .all(|location| locations[2..].contains(location))
                    && ready.windows(2).all(|pair| pair[0] < pair[1]),
                "追加の破棄があっても、古い音へ戻らず順序を守ること"
            );
        }
        assert_eq!(
            ready.len() as u64 + drops.overflow + drops.expired,
            locations.len() as u64,
            "受け取ったか、滞留対策で捨てた音として全件を数えること"
        );
    }

    /// 同じ識別子の音声 Object の 2 回目は録画も復号も送出もしないこと
    ///
    /// datagram は再送されない (RFC 9221 §3) ため、損失に備えて publisher が同じ Object を
    /// 複数回送ることがある。2 回目を捨てないと同じ音を 2 回鳴らし、録画も重複する。
    #[tokio::test]
    async fn audio_delivery_drops_a_duplicated_object() {
        let path = std::env::temp_dir().join(format!(
            "moq-sub-duplicated-audio-{}.mp4",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();

        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            Some(&recorder_sender),
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        // 同じ Object (識別子も TIMESTAMP も同じ) を 2 回配送する。冗長化した datagram の
        // 1 回目と 2 回目がこれにあたる
        let base_us = crate::wall_clock_us();
        for copy in 0..2 {
            assert!(
                deliver_audio_at(&delivery, &mut decoder, Some(loc(5, 0)), base_us, &packet).await,
                "重複した音声でも配送を継続すること: copy={copy}"
            );
        }
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );

        // 復号と送出は 1 回だけである。2 回目も復号していれば、同じ TIMESTAMP のフレームが
        // もう 1 つ届く
        let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
            .map(|frame| frame.pts_us)
            .collect();
        assert_eq!(
            sent,
            vec![base_us],
            "同じ識別子の 2 回目は復号も送出もしないこと (送出順={sent:?})"
        );
        assert!(
            audio_rx.try_recv().is_err(),
            "2 回目で追加のフレームを送出しないこと"
        );
        // 重複として落とした 1 件を累計に残す。原因の切り分け用の内訳である
        let counters = delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .counters();
        assert_eq!(
            counters.duplicate_objects, 1,
            "重複として落とした Object を累計に数えること"
        );
        assert_eq!(
            counters.stale_objects, 0,
            "重複の経路では stale を数えないこと"
        );
        assert_eq!(
            counters.before_boundary_objects, 0,
            "境界が無いため境界以下を数えないこと"
        );

        recorder.finish().expect("MP4 を finalize できること");

        // 書き出した MP4 を読み戻し、録画も 1 サンプルだけであることを見る
        let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
        let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(shiguredo_mp4::demux::Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let mut samples = 0;
        while demuxer
            .next_sample()
            .expect("サンプルを読めること")
            .is_some()
        {
            samples += 1;
        }
        assert_eq!(
            samples, 1,
            "同じ識別子の 2 回目は録画もしないこと (サンプル数={samples})"
        );

        std::fs::remove_file(&path).ok();
    }

    /// 音声配送の累計が増えたときだけログ用に更新すること
    ///
    /// 100 ms の tick で累計を前回のログと比べ、増えたときだけ info を出す。増えていないときに
    /// 同じ内容を出し続けるとログが埋もれ、原因の切り分けに使えなくなる。
    #[test]
    fn audio_delivery_counters_are_logged_only_when_they_increase() {
        let mut previous = AudioDeliveryCounters::default();
        log_audio_delivery_counters(&mut previous, AudioDeliveryCounters::default());
        assert_eq!(
            previous,
            AudioDeliveryCounters::default(),
            "増えていないときはログを出さず、前回の値を変えないこと"
        );

        let current = AudioDeliveryCounters {
            duplicate_objects: 2,
            stale_objects: 3,
            before_boundary_objects: 4,
        };
        log_audio_delivery_counters(&mut previous, current);
        assert_eq!(
            previous, current,
            "増えたときはログを出して前回の値を更新すること"
        );

        // 同じ累計をもう一度渡しても、ログは出さず前回の値も変えない
        log_audio_delivery_counters(&mut previous, current);
        assert_eq!(previous, current, "同じ累計では前回の値を変えないこと");
    }

    /// 重複の判定は直近 256 件の識別子だけを覚え、窓から溢れた古い識別子は忘れること
    ///
    /// 冗長化した datagram の 2 回目は 1 回目の直後に届くため、これだけ覚えておけば足りる。
    /// 窓を無制限にすると、長時間の配信で覚える識別子が増え続ける。
    #[test]
    fn audio_delivery_order_forgets_locations_that_fall_out_of_the_window() {
        let mut order = AudioDeliveryOrder::new(None);

        // 位置が分からない Object は重複と判定できないため、何度届いても重複としない
        assert!(
            !order.is_duplicate(None),
            "位置が分からない Object は重複としないこと"
        );
        assert!(
            !order.is_duplicate(None),
            "位置が分からない Object は 2 回目も重複としないこと"
        );

        // 窓の大きさぶんは覚えている
        for index in 0..AUDIO_RECENT_OBJECT_LOCATIONS_MAX as u64 {
            assert!(
                !order.is_duplicate(Some(loc(index, 0))),
                "初めて届いた識別子は重複としないこと: index={index}"
            );
        }
        assert!(
            order.is_duplicate(Some(loc(0, 0))),
            "窓に入っている識別子の 2 回目は重複とすること"
        );

        // 257 件目で最も古い識別子が窓から溢れ、忘れる
        assert!(
            !order.is_duplicate(Some(loc(256, 0))),
            "257 件目の識別子は重複としないこと"
        );
        assert!(
            !order.is_duplicate(Some(loc(0, 0))),
            "窓から溢れた古い識別子は覚えていないこと"
        );
        assert!(
            order.is_duplicate(Some(loc(0, 0))),
            "忘れたあとに届いた識別子は改めて覚えること"
        );

        // 落とした理由の内訳として、重複の累計だけが 2 になる
        let counters = order.counters();
        assert_eq!(
            counters.duplicate_objects, 2,
            "重複と判定した Object だけを数えること"
        );
        assert_eq!(
            counters.stale_objects, 0,
            "重複の判定では stale を数えないこと"
        );
        assert_eq!(
            counters.before_boundary_objects, 0,
            "重複の判定では境界以下を数えないこと"
        );
    }

    /// 位置を比較できない音声では、送出済みの TIMESTAMP で順序を判定すること
    ///
    /// - 最初の Object は送出する
    /// - 進んだ TIMESTAMP は送出し、判定の基準を更新する
    /// - 古い TIMESTAMP は送出しない (判定の基準は変えない)
    /// - 同じ TIMESTAMP は送出する (同じ TIMESTAMP を持つ別の Object でありうる)
    /// - TIMESTAMP を持たない Object は送出し、判定の基準は変えない
    #[test]
    fn audio_delivery_order_admits_only_timestamps_that_do_not_rewind() {
        let mut order = AudioDeliveryOrder::new(None);
        assert_eq!(
            order.last_pts_us(),
            None,
            "最初は送出済みの TIMESTAMP を持たないこと"
        );

        assert_eq!(
            order.admit(None, Some(2_000)),
            AudioDeliveryAdmission::Deliver,
            "最初の Object は送出すること"
        );
        assert_eq!(
            order.last_pts_us(),
            Some(2_000),
            "送出した TIMESTAMP を基準にすること"
        );

        assert_eq!(
            order.admit(None, Some(2_020)),
            AudioDeliveryAdmission::Deliver,
            "進んだ TIMESTAMP は送出すること"
        );
        assert_eq!(
            order.last_pts_us(),
            Some(2_020),
            "基準を新しい TIMESTAMP へ進めること"
        );

        // 並び替わって、送出済みの TIMESTAMP より古い音声が遅れて届く場合がこれにあたる
        assert_eq!(
            order.admit(None, Some(1_920)),
            AudioDeliveryAdmission::Stale,
            "送出済みの TIMESTAMP より古い音声は送出しないこと"
        );
        assert_eq!(
            order.last_pts_us(),
            Some(2_020),
            "送出しなかった Object で基準を戻さないこと"
        );

        assert_eq!(
            order.admit(None, Some(2_020)),
            AudioDeliveryAdmission::Deliver,
            "同じ TIMESTAMP の音声は送出すること"
        );

        // TIMESTAMP を持たない Object は順序を判定できないため、基準を変えずに送出する
        assert_eq!(
            order.admit(None, None),
            AudioDeliveryAdmission::Deliver,
            "TIMESTAMP を持たない音声は送出すること"
        );
        assert_eq!(
            order.last_pts_us(),
            Some(2_020),
            "TIMESTAMP を持たない音声で基準を変えないこと"
        );
        assert_eq!(
            order.admit(None, Some(2_040)),
            AudioDeliveryAdmission::Deliver,
            "TIMESTAMP を持たない音声の後でも、基準より新しい音声は送出すること"
        );

        // 古い TIMESTAMP で落とした 1 件だけを stale の累計に数える
        let counters = order.counters();
        assert_eq!(
            counters.stale_objects, 1,
            "送出済みの TIMESTAMP より古い音声だけを数えること"
        );
        assert_eq!(
            counters.duplicate_objects, 0,
            "送出順の判定では重複を数えないこと"
        );
        assert_eq!(
            counters.before_boundary_objects, 0,
            "送出順の判定では境界以下を数えないこと"
        );
    }

    /// 位置の分からない音声が並び替わって届いても、送出済みの TIMESTAMP を巻き戻さないこと
    ///
    /// live の datagram は並び替わって届きうる (draft-ietf-moq-transport-23 §2.2 (Subgroups) /
    /// §2.3.1 (Group IDs))。音声の再生は TIMESTAMP の順を前提とする
    /// (映像と違い、復号の出力がそのまま提示の順になる) ため、古い音声は送出しない。
    ///
    /// 判定が無いと、遅れて届いた古い TIMESTAMP が再生経路へ流れ、送出済みの TIMESTAMP
    /// から巻き戻る。
    #[tokio::test]
    async fn audio_delivery_does_not_send_objects_older_than_the_delivered_one() {
        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        // TIMESTAMP は受信側の壁時計と比べられる (受信側の追いつきの判定)。大きく離れていると
        // 復号器の作り直しが動くため、実際に受信するときと同じく現在時刻を基準にする
        let base_us = crate::wall_clock_us();
        // 20 ms 間隔の音声。0 から 3 が購読より前、4 以降が購読のあとである
        let pts_us = |index: i64| base_us + index * 20_000;

        // 1. live の音声 (購読後に届いた最新のもの) を送出する
        assert!(
            deliver_audio_at(&delivery, &mut decoder, None, pts_us(4), &packet).await,
            "live の音声は配送を継続すること"
        );
        // 2. 並び替わって、購読後に届いた音声より古い TIMESTAMP の音声が遅れて届く
        for index in 0..4 {
            assert!(
                deliver_audio_at(&delivery, &mut decoder, None, pts_us(index), &packet).await,
                "古い音声でも配送を継続すること"
            );
        }
        // 3. live の音声が続く
        assert!(
            deliver_audio_at(&delivery, &mut decoder, None, pts_us(5), &packet).await,
            "live の音声は配送を継続すること"
        );

        // 4. Object Status のみの Object と違反ではないため、セッション終了は依頼されない
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );

        let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
            .map(|frame| frame.pts_us)
            .collect();
        for pair in sent.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "音声の PTS が巻き戻らないこと: {} -> {}",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(
            sent,
            vec![pts_us(4), pts_us(5)],
            "送出済みの TIMESTAMP より古い音声は再生経路へ流さないこと (送出順={sent:?})"
        );
        assert_eq!(
            delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと")
                .last_pts_us(),
            Some(pts_us(5)),
            "送出順の判定は datagram と subgroup stream の経路で共有すること"
        );
        // 送出済みの TIMESTAMP より古い 4 件を累計に残す
        let counters = delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .counters();
        assert_eq!(
            counters.stale_objects, 4,
            "送出済みの TIMESTAMP より古い音声を累計に数えること"
        );
        assert_eq!(
            counters.duplicate_objects, 0,
            "位置が分からない Object は重複として数えないこと"
        );
        assert_eq!(
            counters.before_boundary_objects, 0,
            "境界が無いため境界以下を数えないこと"
        );
    }

    /// 配送順の逆転と、配信時計の後方補正を区別すること
    #[tokio::test]
    async fn audio_delivery_preserves_a_backward_wall_clock_step_in_location_order() {
        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        // 送信側の壁時計が約 3 秒戻る直前の Group 11 の Object が、補正後の Group 12 の
        // Object より遅れて届く。新しい TIMESTAMP を持つ遅着を落とし、補正後の音声を通す。
        let before_step = crate::wall_clock_us();
        let after_step = before_step - 3_000_000;
        for (position, timestamp_us) in [
            (loc(10, 0), before_step),
            (loc(12, 0), after_step),
            (loc(11, 0), before_step + 20_000),
            (loc(13, 0), after_step + 20_000),
        ] {
            let timestamp = u64::try_from(timestamp_us).expect("壁時計は 0 以上であること");
            let properties = audio_loc_properties_without_timescale(timestamp, None)
                .encode()
                .expect("LOC プロパティを encode できること");
            assert!(
                delivery
                    .deliver(
                        Some(position),
                        Some(&properties),
                        &packet,
                        Some(&mut decoder)
                    )
                    .await,
                "位置と TIMESTAMP の順序が異なっても配送を継続すること"
            );
        }
        let sent: Vec<_> = audio_rx
            .try_iter()
            .map(|frame| (frame.location, frame.pts_us, frame.timestamp_kind))
            .collect();
        assert_eq!(
            sent,
            [
                (Some(loc(10, 0)), before_step, TimestampKind::WallClock),
                (Some(loc(12, 0)), after_step, TimestampKind::WallClock),
                (
                    Some(loc(13, 0)),
                    after_step + 20_000,
                    TimestampKind::WallClock,
                ),
            ],
            "進んだ位置の時計補正を通し、遅着した補正前の音声を落とすこと"
        );
    }

    /// 購読の境界の判定が位置だけで決まること
    ///
    /// - 境界が無いときは、すべて live として扱う (Largest Object を告知しない publisher)
    /// - 位置が分からない Object は、境界と比べられないため live として扱う
    /// - 境界と同じ位置と、境界より前の位置は「境界以下」である
    /// - 境界より後の位置は live である
    /// - 再購読で境界を更新すると、新しい境界で判定する
    #[test]
    fn audio_delivery_order_detects_objects_at_or_before_the_boundary() {
        let mut order = AudioDeliveryOrder::new(None);
        assert!(
            !order.is_before_boundary(Some(loc(100, 5))),
            "境界が無いときは live として扱うこと"
        );

        order.set_boundary(Some(Location {
            group_id: 100,
            object_id: 5,
        }));
        assert!(
            !order.is_before_boundary(None),
            "位置が分からない Object は live として扱うこと"
        );
        assert!(
            order.is_before_boundary(Some(loc(100, 5))),
            "境界と同じ位置は境界以下であること"
        );
        assert!(
            order.is_before_boundary(Some(loc(100, 4))),
            "境界より前の Object ID は境界以下であること"
        );
        assert!(
            order.is_before_boundary(Some(loc(99, 9))),
            "境界より前の Group は境界以下であること"
        );
        assert!(
            !order.is_before_boundary(Some(loc(100, 6))),
            "境界より後の Object ID は live であること"
        );
        assert!(
            !order.is_before_boundary(Some(loc(101, 0))),
            "境界より後の Group は live であること"
        );

        // GOAWAY の移行で張り直した購読の Largest Object へ更新する
        order.set_boundary(Some(Location {
            group_id: 200,
            object_id: 0,
        }));
        assert!(
            order.is_before_boundary(Some(loc(100, 6))),
            "更新前の境界より後の位置でも、更新後の境界より前なら境界以下であること"
        );
        assert!(
            order.is_before_boundary(Some(loc(200, 0))),
            "更新後の境界と同じ位置は境界以下であること"
        );
        assert!(
            !order.is_before_boundary(Some(loc(200, 1))),
            "更新後の境界より後の位置は live であること"
        );

        // 境界を外す (Largest Object を告知しない publisher へ張り直した場合)
        order.set_boundary(None);
        assert!(
            !order.is_before_boundary(Some(loc(1, 0))),
            "境界を外したあとは、すべて live として扱うこと"
        );

        // 境界以下と判定した 5 件を累計に数える (境界を外したあとの 1 件は数えない)
        let counters = order.counters();
        assert_eq!(
            counters.before_boundary_objects, 5,
            "境界以下と判定した Object だけを数えること"
        );
        assert_eq!(
            counters.duplicate_objects, 0,
            "境界の判定では重複を数えないこと"
        );
        assert_eq!(
            counters.stale_objects, 0,
            "境界の判定では stale を数えないこと"
        );
    }

    /// 購読の境界以下の音声が再生経路へ流れないこと
    ///
    /// 購読の境界は `SUBSCRIBE_OK` の Largest Object であり、その位置の Object は live と relay の
    /// replay の両方で届きうる (draft-ietf-moq-transport-23 §3.1.4)。境界以下を送出しないため、
    /// どちらで届いても再生経路へは流れない。
    ///
    /// 境界より後の live の音声は送出し、順序の判定も境界より後の分だけで働く。
    /// 境界以下の音声は catch-up の観測へも渡さない。
    ///
    /// 同じ位置を 3 回届ける手順があるが、2 回目以降は同じ識別子の重複として先に落ちる
    /// (datagram の冗長化による copy と同じ扱い)。境界以下の判定そのものは、位置の異なる
    /// 手順で固定する。
    #[tokio::test]
    async fn audio_delivery_does_not_send_objects_before_the_subscription_boundary() {
        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        // 購読の境界 (SUBSCRIBE_OK の Largest Object) は Group 100 / Object 0 とする
        delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .set_boundary(Some(Location {
                group_id: 100,
                object_id: 0,
            }));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        // TIMESTAMP は受信側の壁時計と比べられる (受信側の追いつきの判定)。実際に受信するときと
        // 同じく現在時刻を基準にする
        let base_us = crate::wall_clock_us();
        let pts_us = |index: i64| base_us + index * 20_000;

        // 1. 境界の位置の Object が relay の replay で届く
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 0)),
                pts_us(0),
                &packet
            )
            .await,
            "境界以下の音声でも配送を継続すること"
        );
        // 2. 境界より前の Group の Object が届く
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(99, 3)),
                pts_us(1),
                &packet
            )
            .await,
            "境界以下の音声でも配送を継続すること"
        );

        // 境界以下の音声は復号も送出もしないため、catch-up の観測にも渡らない
        assert_eq!(
            catch_up
                .lock()
                .expect("audio catch up の lock が poison されていないこと")
                .snapshot()
                .lag_ms,
            None,
            "境界以下の音声を catch-up の観測へ渡さないこと"
        );

        // 3. live の音声が届く
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 1)),
                pts_us(2),
                &packet
            )
            .await,
            "live の音声は配送を継続すること"
        );
        // 4. 境界の位置の Object が live でも届く (1. と同じ位置)
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 0)),
                pts_us(0),
                &packet
            )
            .await,
            "境界の位置の音声でも配送を継続すること"
        );
        // 5. live の音声が続く
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 2)),
                pts_us(3),
                &packet
            )
            .await,
            "live の音声は配送を継続すること"
        );
        // 6. 境界以下の音声が、live よりずっと古い TIMESTAMP で届く (replay が遅れた場合)。
        // 復号も観測もしないため、追いつきの遅れは live の値から動かない
        let lag_after_live = catch_up
            .lock()
            .expect("audio catch up の lock が poison されていないこと")
            .snapshot()
            .lag_ms;
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 0)),
                base_us - 5_000_000,
                &packet
            )
            .await,
            "境界以下の音声でも配送を継続すること"
        );
        assert_eq!(
            catch_up
                .lock()
                .expect("audio catch up の lock が poison されていないこと")
                .snapshot()
                .lag_ms,
            lag_after_live,
            "境界以下の音声で catch-up の遅れを更新しないこと"
        );

        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
        let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
            .map(|frame| frame.pts_us)
            .collect();
        assert_eq!(
            sent,
            vec![pts_us(2), pts_us(3)],
            "境界以下の音声は再生経路へ流さないこと (送出順={sent:?})"
        );
        assert_eq!(
            delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと")
                .last_pts_us(),
            Some(pts_us(3)),
            "境界より後の live だけで送出順の基準を進めること"
        );
        // 落とした理由の内訳を固定する。境界の位置を 3 回届けているが、2 回目以降は重複として
        // 先に落ちるため、境界以下の累計は重複と二重に数えない
        let counters = delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .counters();
        assert_eq!(
            counters.duplicate_objects, 2,
            "同じ識別子の 2 回目を重複として数えること"
        );
        assert_eq!(
            counters.before_boundary_objects, 2,
            "境界以下と判定した Object を数えること"
        );
        assert_eq!(
            counters.stale_objects, 0,
            "境界以下の音声は送出順の判定まで至らないこと"
        );
    }

    /// 受信の入口の入力の遅れが、復号の出力の遅れから引かれた「復号が足している遅れ」として
    /// 追いつきの観測へ渡ること
    ///
    /// 壁時計の TIMESTAMP (Timescale なし) を持つ音では、復号へ渡す直前の到着から入力の遅れを
    /// 測り、復号の出力の遅れから引いた値を統計へ残す。TIMESTAMP に Timescale がある
    /// (メディア時刻である) 音では測れず、出力の遅れをそのまま使う。
    #[tokio::test]
    async fn audio_delivery_passes_the_input_lag_to_the_catch_up() {
        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        // 1. 壁時計の TIMESTAMP (Timescale なし) を持つ音。配送の直前に測った壁時計を
        // TIMESTAMP にするため、入力の遅れは 0 前後になる
        let base_us = crate::wall_clock_us();
        let timestamp = u64::try_from(base_us).expect("壁時計は 0 以上であること");
        let properties = audio_loc_properties_without_timescale(timestamp, None);
        let properties_bytes = properties
            .encode()
            .expect("LOC プロパティを encode できること");
        assert!(
            delivery
                .deliver(None, Some(&properties_bytes), &packet, Some(&mut decoder))
                .await,
            "壁時計の TIMESTAMP を持つ音でも配送を継続すること"
        );
        let stats = catch_up
            .lock()
            .expect("audio catch up の lock が poison されていないこと")
            .snapshot();
        let lag_ms = stats.lag_ms.expect("復号の出力の遅れを観測すること");
        let input_lag_ms = stats
            .input_lag_ms
            .expect("壁時計の TIMESTAMP では入力の遅れを測ること");
        let decode_lag_ms = stats
            .decode_lag_ms
            .expect("「復号が足している遅れ」を残すこと");
        assert!(
            (0..=1_000).contains(&input_lag_ms),
            "配送の直前の TIMESTAMP なので入力の遅れは 0 前後になること: {input_lag_ms}"
        );
        assert_eq!(
            lag_ms - input_lag_ms,
            decode_lag_ms,
            "出力の遅れから入力の遅れを引いた値が「復号が足している遅れ」であること"
        );

        // 2. Timescale がある (メディア時刻である) 音。入力の遅れは測れないため、出力の遅れを
        // そのまま使う (負の遅れは健全な状態として 0 に寄せる)
        let media_pts_us = base_us + 20_000;
        let media_timestamp = u64::try_from(media_pts_us).expect("時刻は 0 以上であること");
        let properties = audio_loc_properties(media_timestamp, 1_000_000, None);
        let properties_bytes = properties
            .encode()
            .expect("LOC プロパティを encode できること");
        assert!(
            delivery
                .deliver(None, Some(&properties_bytes), &packet, Some(&mut decoder))
                .await,
            "メディア時刻の音でも配送を継続すること"
        );
        let stats = catch_up
            .lock()
            .expect("audio catch up の lock が poison されていないこと")
            .snapshot();
        assert_eq!(
            stats.input_lag_ms, None,
            "Timescale がある音では入力の遅れを測らないこと"
        );
        assert_eq!(
            stats.decode_lag_ms,
            stats.lag_ms.map(|lag_ms| lag_ms.max(0)),
            "測れないときは出力の遅れをそのまま使い、負の遅れは 0 に寄せること"
        );

        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
        let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
            .map(|frame| frame.pts_us)
            .collect();
        assert_eq!(
            sent,
            vec![base_us, media_pts_us],
            "どちらの音も再生経路へ流すこと (送出順={sent:?})"
        );
    }

    /// Largest Object を告知しない購読では、すべての音声を live として送出すること
    ///
    /// draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) は Object が publish
    /// されていれば LARGEST_OBJECT を MUST 含むと定めるため、省略は未 publish を意味する。
    /// 境界が無いことを理由に無音にしない。
    #[tokio::test]
    async fn audio_delivery_sends_objects_when_there_is_no_boundary() {
        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        // 境界を設定しない (Largest Object が告知されなかった購読)
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        let base_us = crate::wall_clock_us();
        let pts_us = |index: i64| base_us + index * 20_000;

        // 位置が分からない Object も live として送出する
        assert!(
            deliver_audio_at(&delivery, &mut decoder, None, pts_us(0), &packet).await,
            "位置が分からない音声でも配送を継続すること"
        );
        // 位置が分かる Object も、境界が無いため live として送出する
        assert!(
            deliver_audio_at(&delivery, &mut decoder, Some(loc(1, 0)), pts_us(1), &packet).await,
            "境界が無いときの音声でも配送を継続すること"
        );

        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
        let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
            .map(|frame| frame.pts_us)
            .collect();
        assert_eq!(
            sent,
            vec![pts_us(0), pts_us(1)],
            "境界が無いときはすべての音声を送出すること (送出順={sent:?})"
        );
    }

    /// 購読の境界以下の音声でも Audio Config の検証が行われること
    ///
    /// 境界以下は送出も録画も復号もしないが、Audio Config は Properties から検証する。
    /// OpusHead は publisher が最初の音声 Object にだけ載せ、その Object は購読の境界以下と
    /// して落ちるためである。
    #[tokio::test]
    async fn audio_delivery_validates_audio_config_before_the_subscription_boundary() {
        let packet = encode_opus_silence(48_000, 1);
        let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
        let properties_bytes = properties
            .encode()
            .expect("LOC プロパティを encode できること");

        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .set_boundary(Some(Location {
                group_id: 10,
                object_id: 0,
            }));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        let deliver = delivery
            .deliver(
                Some(loc(10, 0)),
                Some(&properties_bytes),
                &packet,
                Some(&mut decoder),
            )
            .await;

        assert!(deliver, "境界以下の音声でも配送を継続すること");
        assert_eq!(
            audio_config_validated_generation.load(Ordering::Acquire),
            1,
            "境界以下の音声でも Audio Config を検証済みとして記録すること"
        );
        assert!(
            audio_rx.try_recv().is_err(),
            "境界以下の音声は復号済みフレームを送出しないこと"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
    }

    /// 購読の境界以下の音声が MP4 へ保存されないこと
    ///
    /// 録画は復号の可否に関わらず行うが、購読より前に publish された音声は購読の時点で
    /// 不要である。境界以下を録画しないため、同じ Object が live と relay の replay の両方で
    /// 届いても MP4 に重複が残らない。
    #[tokio::test]
    async fn audio_delivery_does_not_record_objects_before_the_subscription_boundary() {
        let path =
            std::env::temp_dir().join(format!("moq-sub-audio-boundary-{}.mp4", std::process::id()));
        std::fs::remove_file(&path).ok();

        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        // 境界以下の音声 (relay の replay) と live の音声で TIMESTAMP と payload を変える。
        // MP4 の先頭サンプルの decode timestamp は 0 になるため、保存された Object は
        // payload で見分ける
        let boundary_below = audio_loc_properties(960, 48_000, None)
            .encode()
            .expect("LOC プロパティを encode できること");
        let live = audio_loc_properties(1_920, 48_000, None)
            .encode()
            .expect("LOC プロパティを encode できること");
        let boundary_below_payload = b"boundary-before-live";
        let live_payload = b"live";

        let (audio_tx, _audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .set_boundary(Some(Location {
                group_id: 10,
                object_id: 0,
            }));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            Some(&recorder_sender),
        );

        // 境界以下の音声は録画しない
        assert!(
            delivery
                .deliver(
                    Some(loc(10, 0)),
                    Some(&boundary_below),
                    boundary_below_payload,
                    None
                )
                .await,
            "境界以下の音声でも配送を継続すること"
        );
        // 境界より後の live の音声は録画する
        assert!(
            delivery
                .deliver(Some(loc(10, 1)), Some(&live), live_payload, None)
                .await,
            "live の音声でも配送を継続すること"
        );
        recorder.finish().expect("MP4 を finalize できること");

        // 書き出した MP4 を読み戻し、live の音声だけが 1 サンプル入っていることを見る
        let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
        let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(shiguredo_mp4::demux::Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let mut samples = 0;
        let mut recorded: Vec<u8> = Vec::new();
        while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
            samples += 1;
            let start = sample.data_offset as usize;
            recorded.extend_from_slice(&bytes[start..start + sample.data_size]);
        }
        assert_eq!(
            samples, 1,
            "境界以下の音声は保存せず、live の音声だけを保存すること"
        );
        assert_eq!(
            recorded,
            live_payload.to_vec(),
            "保存された音声が live の Object であること"
        );

        std::fs::remove_file(&path).ok();
    }

    /// 音声 Object の位置が datagram / subgroup stream それぞれの Group ID と Object ID から
    /// 取れること
    ///
    /// 2 つの経路は位置の持ち方が異なるため、取り違えをここで固定する。位置を取り違えると、
    /// 購読の境界と比べられず境界以下の音声が再生経路へ流れる。
    #[test]
    fn audio_object_location_comes_from_each_paths_group_and_object_id() {
        const AUDIO_ALIAS: u64 = 7;
        const GROUP_ID: u64 = 1_000;
        const OBJECT_ID: u64 = 42;

        // datagram は OBJECT_DATAGRAM のヘッダが位置を持つ
        let properties = audio_loc_properties(960, 48_000, None);
        let raw = object_datagram_wire(
            AUDIO_ALIAS,
            GROUP_ID,
            OBJECT_ID,
            Some(&properties),
            b"payload",
            None,
        );
        let mut track_map = HashMap::new();
        track_map.insert(AUDIO_ALIAS, TrackKind::Audio);
        let DatagramAction::DeliverAudio { datagram, .. } =
            plan_datagram(&raw, &track_map, false, false)
        else {
            panic!("音声トラックの datagram は配送対象になること");
        };
        assert_eq!(
            datagram_object_location(&datagram),
            loc(GROUP_ID, OBJECT_ID),
            "datagram の位置はヘッダの Group ID と Object ID であること"
        );

        // subgroup stream は Group ID を Subgroup Header が持ち、Object ID はデルタ解決済みである。
        // 実エンコーダで組み立てたバイト列を実デコーダで復号した値を使う
        let header = SubgroupHeader {
            track_alias: AUDIO_ALIAS,
            group_id: GROUP_ID,
            subgroup_id: SubgroupIdMode::Zero,
            publisher_priority: Some(128),
            has_properties: false,
            end_of_group: false,
            first_object: true,
        };
        let mut bytes = header.encode();
        let object = SubgroupObject {
            object_id_delta: OBJECT_ID,
            payload_length: 1,
            status: None,
        };
        object
            .encode(false, None, &mut bytes)
            .expect("SUBGROUP_OBJECT を encode できること");
        bytes.extend_from_slice(b"x");
        let mut decoder = SubgroupStreamDecoder::new();
        decoder.push(&bytes);
        let decoded_header = decoder
            .try_decode_header()
            .expect("SUBGROUP_HEADER を decode できること")
            .expect("SUBGROUP_HEADER が揃っていること");
        let decoded_object = decoder
            .try_decode_object()
            .expect("SUBGROUP_OBJECT を decode できること")
            .expect("SUBGROUP_OBJECT が揃っていること");
        assert_eq!(
            subgroup_object_location(&decoded_header, &decoded_object),
            loc(GROUP_ID, OBJECT_ID),
            "subgroup stream の位置は Header の Group ID と解決済みの Object ID であること"
        );
    }

    /// 境界より後の live の音声が並び替わって届いたときも、古い位置の音声を送出しないこと
    ///
    /// 境界の判定は購読より前の音声だけを落とすため、境界より後の並び替え
    /// (draft-ietf-moq-transport-23 §2.2 (Subgroups) / §2.3.1 (Group IDs)) は
    /// 位置の判定が防ぐ。GOAWAY の移行直後などに起こりうる。
    #[tokio::test]
    async fn audio_delivery_drops_reordered_live_objects_after_the_boundary() {
        let packet = encode_opus_silence(48_000, 1);
        let (audio_tx, audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(Some(loc(100, 0))));
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

        let base_us = crate::wall_clock_us();
        let pts_us = |index: i64| base_us + index * 20_000;

        // 1. 境界より後の live の音声を送出する
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 2)),
                pts_us(5),
                &packet
            )
            .await,
            "live の音声は配送を継続すること"
        );
        // 2. 境界より後の live の音声が、送出済みの位置より前の位置で遅れて届く
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 1)),
                pts_us(3),
                &packet
            )
            .await,
            "並び替わった音声でも配送を継続すること"
        );
        // 3. live の音声が続く
        assert!(
            deliver_audio_at(
                &delivery,
                &mut decoder,
                Some(loc(100, 3)),
                pts_us(6),
                &packet
            )
            .await,
            "live の音声は配送を継続すること"
        );

        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
        let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
            .map(|frame| frame.pts_us)
            .collect();
        assert_eq!(
            sent,
            vec![pts_us(5), pts_us(6)],
            "境界より後に並び替わって届いた古い音声は送出しないこと (送出順={sent:?})"
        );
        assert_eq!(
            delivery_order
                .lock()
                .expect("audio delivery order の lock が poison されていないこと")
                .last_pts_us(),
            Some(pts_us(6)),
            "送出しなかった音声で基準を戻さないこと"
        );
        // 並び替わって届いた古い 1 件を stale の累計に残す
        let counters = delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .counters();
        assert_eq!(
            counters.stale_objects, 1,
            "並び替わって届いた古い音声を累計に数えること"
        );
        assert_eq!(
            counters.duplicate_objects, 0,
            "位置が異なるため重複では数えないこと"
        );
        assert_eq!(
            counters.before_boundary_objects, 0,
            "境界より後だけを届けるため境界以下では数えないこと"
        );
    }

    /// 音声だけの購読かどうかの判定
    ///
    /// 映像トラックを購読しない構成で音声だけが有効なときだけ true になる。プレイヤーは
    /// このときだけ到着基準の再生の遅れに下限を足し、目標の時刻を守らない。
    #[test]
    fn audio_only_subscription_requires_audio_without_video() {
        assert!(
            is_audio_only_subscription(false, true),
            "映像を購読せず音声だけを購読するときは音声だけの再生であること"
        );
        assert!(
            !is_audio_only_subscription(true, true),
            "映像も購読しているときは音声だけの再生ではないこと"
        );
        assert!(
            !is_audio_only_subscription(false, false),
            "何も購読していないときは音声だけの再生ではないこと"
        );
        assert!(
            !is_audio_only_subscription(true, false),
            "映像だけを購読しているときは音声だけの再生ではないこと"
        );
    }

    /// 映像の購読境界の判定を固定する
    ///
    /// 購読より前に publish された映像は relay の replay や FETCH の応答で届く。境界以下の
    /// 映像は復号はするが表示しない、という規則を実デコーダと MP4 の読み戻しで確認する。
    /// モックやスタブは使わない。
    mod video_delivery_boundary_tests {
        use super::*;

        /// テスト用: 購読境界の状態を共有する `Arc` を作る
        fn delivery_order_with_boundary(
            boundary: Option<Location>,
        ) -> std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>> {
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(boundary)))
        }

        /// テスト用: 映像 Object の LOC Properties を組み立てる
        ///
        /// `video_config` を渡すと PROP_VIDEO_CONFIG を載せる。キーフレームは
        /// PROP_VIDEO_FRAME_MARKING の I ビット (0x20) で示す (RFC 9626 §3.2)。
        fn video_loc_properties(
            timestamp: u64,
            timescale: u64,
            video_config: Option<&[u8]>,
            is_keyframe: bool,
        ) -> LocProperties {
            let mut props = LocProperties::new();
            props.push(LocProperty {
                prop_id: PROP_TIMESTAMP,
                value: LocPropertyValue::VarInt(timestamp),
            });
            props.push(LocProperty {
                prop_id: PROP_TIMESCALE,
                value: LocPropertyValue::VarInt(timescale),
            });
            props.push(LocProperty {
                prop_id: PROP_VIDEO_FRAME_MARKING,
                value: LocPropertyValue::Bytes(vec![if is_keyframe { 0x20 } else { 0x00 }]),
            });
            if let Some(config) = video_config {
                props.push(LocProperty {
                    prop_id: PROP_VIDEO_CONFIG,
                    value: LocPropertyValue::Bytes(config.to_vec()),
                });
            }
            props
        }

        /// object モードで到着順が入れ替わっても Object ID 順に復号し、復号器を共有すること
        ///
        /// publisher が 1 Object を 1 Subgroup に載せる object モードでは、Group 内の
        /// Subgroup が到着順に入れ替わる。並べ替えバッファが Object ID 順に配送し、
        /// 購読で共有する 1 つの復号器でキーフレームと delta を続けて復号できることを
        /// 実 VP8 エンコーダ / デコーダで確かめる。Object ごとに復号器を作ると、先に届いた
        /// delta は参照フレームを持たず復号できない。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn object_mode_reorders_objects_and_shares_one_decoder() {
            let (keyframe, inter) = encode_vp8_frames();
            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };
            let video_decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let video_delivery_order = delivery_order_with_boundary(None);
            let last_received_locations =
                std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations {
                    catalog: None,
                    video: None,
                    audio: None,
                }));
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let object_mode_video = ObjectModeVideo::new(StreamMapping::Object, true, Some("vp8"));
            let delivery = VideoObjectDelivery {
                video_decode_order: &video_decode_order,
                video_delivery_order: &video_delivery_order,
                sink: &sink,
                recorder: None,
                last_received_locations: &last_received_locations,
                termination_tx: &termination_tx,
            };
            let group_id = 7;

            // 後ろの Object (delta) を先に届ける。キーフレームが届くまで保留する。保留の期限
            // (受信から 20 ms) がテストの実行時間で切れないよう、受信時刻を 10 秒先にする
            let inter_properties = video_loc_properties(1_000, 1_000, None, false)
                .encode()
                .expect("LOC プロパティを encode できること");
            let result = object_mode_video
                .deliver_object(
                    ObjectModeVideoObject {
                        group_id,
                        object_id: 1,
                        properties_bytes: Some(inter_properties),
                        payload: inter,
                        received_at_us: crate::wall_clock_us() + 10_000_000,
                    },
                    &delivery,
                )
                .await;
            assert_eq!(
                result,
                VideoDelivery::Delivered(0),
                "キーフレームが届くまでは復号せず保留すること"
            );
            assert!(
                frame_rx.try_recv().is_err(),
                "保留中の Object を先に復号しないこと"
            );

            // キーフレームが届くと、同じ復号器で Object 0 → 1 の順に復号する
            let keyframe_properties = video_loc_properties(0, 1_000, None, true)
                .encode()
                .expect("LOC プロパティを encode できること");
            let result = object_mode_video
                .deliver_object(
                    ObjectModeVideoObject {
                        group_id,
                        object_id: 0,
                        properties_bytes: Some(keyframe_properties),
                        payload: keyframe,
                        received_at_us: crate::wall_clock_us(),
                    },
                    &delivery,
                )
                .await;
            assert_eq!(
                result,
                VideoDelivery::Delivered(2),
                "キーフレームが揃ったら Object ID 順に 2 フレームを復号すること"
            );
            let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
            assert_eq!(
                frames.len(),
                2,
                "キーフレームと delta の 2 フレームが送出されること"
            );
            assert_eq!(
                frames[0].timestamp_us,
                Some(0),
                "先頭のキーフレームが先に送出されること"
            );
            assert_eq!(
                frames[1].timestamp_us,
                Some(1_000_000),
                "後続の delta が後に送出されること"
            );
            assert!(
                frames.iter().all(|frame| frame.decoded_us > 0),
                "媒体時刻と別に、復号の完了を観測した壁時計の時刻を載せること"
            );
            assert_eq!(
                last_received_locations
                    .lock()
                    .expect("last locations の lock が poison されていないこと")
                    .video,
                Some(Location {
                    group_id,
                    object_id: 1,
                }),
                "配送した最後の Object の位置を記録すること"
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反としてセッション終了を依頼しないこと"
            );
        }

        /// object モードの FETCH 応答とライブを同じ復号器で続けて復号すること
        ///
        /// FETCH で Group の先頭 (キーフレーム) を取得し、その続きの delta がライブの Subgroup で
        /// 届く場合を確かめる。ライブの delta が FETCH より先に届いても、FETCH で参照が揃った
        /// 時点で FETCH の Object の後に復号する。FETCH を別の復号器で復号すると、ライブの
        /// delta は参照フレームを持たない。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn object_mode_continues_live_objects_after_the_fetched_prefix() {
            let (keyframe, inter) = encode_vp8_frames();
            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };
            let video_decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let video_delivery_order = delivery_order_with_boundary(None);
            let last_received_locations =
                std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations {
                    catalog: None,
                    video: None,
                    audio: None,
                }));
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let object_mode_video = ObjectModeVideo::new(StreamMapping::Object, true, Some("vp8"));
            let delivery = VideoObjectDelivery {
                video_decode_order: &video_decode_order,
                video_delivery_order: &video_delivery_order,
                sink: &sink,
                recorder: None,
                last_received_locations: &last_received_locations,
                termination_tx: &termination_tx,
            };
            let group_id = 9;

            // ライブの delta が FETCH より先に届く。参照 (Object 0) が揃うまで保留する。保留の
            // 期限 (受信から 20 ms) がテストの実行時間で切れないよう、受信時刻を 10 秒先にする
            let inter_properties = video_loc_properties(1_000, 1_000, None, false)
                .encode()
                .expect("LOC プロパティを encode できること");
            let result = object_mode_video
                .deliver_object(
                    ObjectModeVideoObject {
                        group_id,
                        object_id: 1,
                        properties_bytes: Some(inter_properties),
                        payload: inter,
                        received_at_us: crate::wall_clock_us() + 10_000_000,
                    },
                    &delivery,
                )
                .await;
            assert_eq!(
                result,
                VideoDelivery::Delivered(0),
                "参照が揃うまではライブの delta を復号しないこと"
            );

            // FETCH 応答でキーフレームが届くと、同じ復号器でキーフレーム → ライブの delta の
            // 順に復号する
            let keyframe_properties = video_loc_properties(0, 1_000, None, true)
                .encode()
                .expect("LOC プロパティを encode できること");
            let result = object_mode_video
                .deliver_fetched_object(
                    group_id,
                    0,
                    Some(&keyframe_properties),
                    &keyframe,
                    &delivery,
                )
                .await;
            assert_eq!(
                result,
                VideoDelivery::Delivered(2),
                "FETCH のキーフレームと、その続きのライブの delta を復号すること"
            );
            let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
            assert_eq!(frames.len(), 2, "2 フレームが送出されること");
            assert_eq!(
                frames[0].timestamp_us,
                Some(0),
                "FETCH のキーフレームが先に送出されること"
            );
            assert_eq!(
                frames[1].timestamp_us,
                Some(1_000_000),
                "ライブの delta が後に送出されること"
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反としてセッション終了を依頼しないこと"
            );
        }

        /// テスト用: 実エンコーダで VP8 のキーフレームと後続の inter frame を 1 つずつ作る
        ///
        /// 実デコーダで復号できる本物のフレームを使う。
        pub(super) fn encode_vp8_frames() -> (Vec<u8>, Vec<u8>) {
            use std::num::NonZeroUsize;

            use shiguredo_libvpx::{
                CodecConfig, EncodeOptions, Encoder, EncoderConfig, ImageData, ImageFormat,
                Vp8Config,
            };

            const WIDTH: usize = 64;
            const HEIGHT: usize = 48;
            // 単色ではなく位置に応じて値を変え、実デコーダを通ったことを確かめられるようにする
            let mut y = vec![0u8; WIDTH * HEIGHT];
            for row in 0..HEIGHT {
                for col in 0..WIDTH {
                    y[row * WIDTH + col] = ((row + col) % 200) as u8;
                }
            }
            let u = vec![96u8; WIDTH / 2 * (HEIGHT / 2)];
            let v = vec![160u8; WIDTH / 2 * (HEIGHT / 2)];
            let mut config = EncoderConfig::new(
                WIDTH,
                HEIGHT,
                ImageFormat::I420,
                CodecConfig::Vp8(Vp8Config::default()),
            );
            // 2 フレーム目を inter frame にするため、キーフレームの自動挿入を止める
            config.keyframe_interval = NonZeroUsize::new(300);
            config.lag_in_frames = NonZeroUsize::new(1);
            let mut encoder = Encoder::new(config).expect("テスト用エンコーダを作成できること");
            let image = ImageData::I420 {
                y: &y,
                u: &u,
                v: &v,
            };
            encoder
                .encode(
                    &image,
                    &EncodeOptions {
                        force_keyframe: true,
                    },
                )
                .expect("テスト用キーフレームをエンコードできること");
            // 次の encode の前に、next_frame が None を返すまで取り出す
            let mut keyframe = None;
            while let Some(frame) = encoder.next_frame() {
                if keyframe.is_none() {
                    assert!(
                        frame.is_keyframe(),
                        "テスト用フレームがキーフレームであること"
                    );
                    keyframe = Some(frame.data().to_vec());
                }
            }
            let keyframe = keyframe.expect("キーフレームのエンコード結果が得られること");
            encoder
                .encode(
                    &image,
                    &EncodeOptions {
                        force_keyframe: false,
                    },
                )
                .expect("テスト用 inter frame をエンコードできること");
            let mut inter_frame = None;
            while let Some(frame) = encoder.next_frame() {
                if inter_frame.is_none() {
                    assert!(
                        !frame.is_keyframe(),
                        "2 つ目のテスト用フレームが inter frame であること"
                    );
                    inter_frame = Some(frame.data().to_vec());
                }
            }
            let inter_frame = inter_frame.expect("inter frame のエンコード結果が得られること");
            (keyframe, inter_frame)
        }

        /// テスト用: MP4 を読み戻し、(timestamp, payload) の列を返す
        fn read_mp4_samples(path: &std::path::Path) -> Vec<(u64, Vec<u8>)> {
            let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
            let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
            while let Some(required) = demuxer.required_input() {
                let position = required.position as usize;
                demuxer.handle_input(shiguredo_mp4::demux::Input {
                    position: required.position,
                    data: &bytes[position..],
                });
            }
            let mut samples = Vec::new();
            while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること")
            {
                let start = sample.data_offset as usize;
                samples.push((
                    sample.timestamp,
                    bytes[start..start + sample.data_size].to_vec(),
                ));
            }
            samples
        }

        /// テスト用: 映像 Object を 1 つ配送経路へ流した結果を返す
        ///
        /// `deliver_video_object` の引数が多いため、テストで位置・時刻・ペイロードだけを
        /// 変えて呼べるようにまとめる。再生するテストでは実デコーダを渡し、録画だけの
        /// テストでは `None` を渡す。
        #[expect(clippy::too_many_arguments)]
        pub(super) async fn deliver_video_at(
            delivery_order: &std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
            decode_order: &std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
            decoder: Option<&mut decoder::VideoDecoder>,
            recorder: Option<&RecorderSender>,
            sink: &FrameSink<'_>,
            termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
            location: Location,
            timestamp: u64,
            timescale: u64,
            video_config: Option<&[u8]>,
            is_keyframe: bool,
            payload: &[u8],
        ) -> VideoDelivery {
            let properties = video_loc_properties(timestamp, timescale, video_config, is_keyframe)
                .encode()
                .expect("LOC プロパティを encode できること");
            // deliver_video_object は位置の記録を行わないため、この経路では空の状態を渡す
            let last_received_locations =
                std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
            let delivery = VideoObjectDelivery {
                video_decode_order: decode_order,
                video_delivery_order: delivery_order,
                sink,
                recorder,
                last_received_locations: &last_received_locations,
                termination_tx,
            };
            deliver_video_object(
                location.group_id,
                location.object_id,
                Some(&properties),
                payload,
                decoder,
                &delivery,
            )
            .await
        }

        /// 購読の境界以下の位置は表示しないこと
        ///
        /// 境界と同じ位置も含める。境界の位置の Object は live と FETCH の両方で届きうる
        /// ため、どちらも落とさないと二重に表示される。`Location` の順序は (group_id,
        /// object_id) の辞書順である (draft-ietf-moq-transport-23 §8.2)。
        #[test]
        fn video_delivery_order_detects_objects_at_or_before_the_boundary() {
            let mut order = VideoDeliveryOrder::new(Some(loc(100, 5)));
            assert!(
                order.is_before_boundary(loc(100, 4)),
                "同じ Group の境界より前の Object は境界以下であること"
            );
            assert!(
                order.is_before_boundary(loc(100, 5)),
                "境界と同じ位置の Object も境界以下であること"
            );
            assert!(
                order.is_before_boundary(loc(99, 100)),
                "前の Group の Object は境界以下であること"
            );
            assert!(
                !order.is_before_boundary(loc(100, 6)),
                "同じ Group の境界より後の Object は live であること"
            );
            assert!(
                !order.is_before_boundary(loc(101, 0)),
                "次の Group の Object は live であること"
            );
        }

        /// 映像配送の累計が増えたときだけログ用に更新すること
        ///
        /// 100 ms の tick で累計を前回のログと比べ、増えたときだけ info を出す。増えていない
        /// ときに同じ内容を出し続けるとログが埋もれ、原因の切り分けに使えなくなる。
        #[test]
        fn video_boundary_counter_is_logged_only_when_it_increases() {
            let mut previous = 0;
            log_video_boundary_counter(&mut previous, 0);
            assert_eq!(previous, 0, "増えていないときは前回の値を変えないこと");

            log_video_boundary_counter(&mut previous, 3);
            assert_eq!(previous, 3, "増えたときは前回の値を更新すること");

            // 同じ累計をもう一度渡しても、前回の値は変えない
            log_video_boundary_counter(&mut previous, 3);
            assert_eq!(previous, 3, "同じ累計では前回の値を変えないこと");
        }

        /// 再購読で境界が後退しないこと
        ///
        /// replay の受信途中では「最後に受信した Location」が起動時の Largest Object より
        /// 前になりうる。境界を後退させると、購読より前に publish された Object が再送された
        /// ときに表示経路へ戻る。候補が `None` の場合も既知の境界を消さない。
        #[test]
        fn video_delivery_order_advances_the_boundary_without_moving_backwards() {
            // 境界が無ければ最初の Object も live である
            let mut order = VideoDeliveryOrder::new(None);
            assert!(
                !order.is_before_boundary(loc(0, 0)),
                "境界が無ければ最初の Object も live であること"
            );

            // 後ろの位置の候補では境界が進む
            order.advance_boundary(Some(loc(10, 2)));
            assert!(
                order.is_before_boundary(loc(10, 2)),
                "進めた境界と同じ位置は境界以下であること"
            );
            assert!(
                !order.is_before_boundary(loc(10, 3)),
                "進めた境界より後は live であること"
            );

            // 前の位置の候補では境界が後退しない
            order.advance_boundary(Some(loc(10, 1)));
            assert!(
                order.is_before_boundary(loc(10, 2)),
                "前の位置の候補では境界が後退しないこと"
            );

            // 候補が無くても既知の境界を消さない
            order.advance_boundary(None);
            assert!(
                order.is_before_boundary(loc(10, 2)),
                "候補が無くても境界を消さないこと"
            );

            // 同じ Group 内の後ろの位置でも境界が進む
            order.advance_boundary(Some(loc(10, 5)));
            assert!(
                order.is_before_boundary(loc(10, 5)),
                "同じ Group 内で進めた境界と同じ位置は境界以下であること"
            );
            assert!(
                !order.is_before_boundary(loc(10, 6)),
                "同じ Group 内で進めた境界より後は live であること"
            );

            // さらに後ろの候補では境界が進む
            order.advance_boundary(Some(loc(20, 0)));
            assert!(
                order.is_before_boundary(loc(10, 2)),
                "進んだ境界以下の位置は境界以下であること"
            );
            assert!(
                !order.is_before_boundary(loc(20, 1)),
                "進んだ境界より後は live であること"
            );
            assert_eq!(
                order.before_boundary_objects(),
                5,
                "境界以下と判定した Object の累計を数えること"
            );
        }

        /// session 移行の映像の境界は再読み値を選ぶこと
        ///
        /// 再購読の開始時に Location Filter へ渡したスナップショットを使うと、移行中に
        /// 旧 session で受信した Object を新しい購読の再送分として送出し直す。
        #[test]
        fn session_migration_uses_the_reread_location_as_the_video_boundary() {
            let snapshot = loc(10, 1);
            let reread = loc(10, 7);
            assert_eq!(
                select_video_subscription_boundary(
                    ResubscribeRoute::SessionMigration,
                    VideoBoundaryCandidates {
                        snapshot: Some(snapshot),
                        reread: Some(reread),
                    },
                ),
                Some(reread),
                "session 移行では切り替え直前に読み直した値を候補にすること"
            );
            assert_eq!(
                select_video_subscription_boundary(
                    ResubscribeRoute::SessionMigration,
                    VideoBoundaryCandidates {
                        snapshot: None,
                        reread: Some(reread),
                    },
                ),
                Some(reread),
                "スナップショットが無くても再読み値を候補にすること"
            );
            assert_eq!(
                select_video_subscription_boundary(
                    ResubscribeRoute::SessionMigration,
                    VideoBoundaryCandidates {
                        snapshot: Some(snapshot),
                        reread: None,
                    },
                ),
                None,
                "再読み値が無ければ候補が無いこと"
            );
        }

        /// request stream 単位の再発行の映像の境界はスナップショットを選ぶこと
        ///
        /// `record_last_location` は Object の送出前に記録するため、再発行の完了後に
        /// 読み直した値を境界にすると、記録済みだがまだ送出していない Object を境界以下
        /// として落とす競合がある。
        #[test]
        fn request_reissue_uses_the_snapshot_location_as_the_video_boundary() {
            let snapshot = loc(10, 1);
            let reread = loc(10, 7);
            assert_eq!(
                select_video_subscription_boundary(
                    ResubscribeRoute::RequestReissue,
                    VideoBoundaryCandidates {
                        snapshot: Some(snapshot),
                        reread: Some(reread),
                    },
                ),
                Some(snapshot),
                "request 単位の再発行では再発行前のスナップショットを候補にすること"
            );
            assert_eq!(
                select_video_subscription_boundary(
                    ResubscribeRoute::RequestReissue,
                    VideoBoundaryCandidates {
                        snapshot: Some(snapshot),
                        reread: None,
                    },
                ),
                Some(snapshot),
                "再読み値が無くてもスナップショットを候補にすること"
            );
            assert_eq!(
                select_video_subscription_boundary(
                    ResubscribeRoute::RequestReissue,
                    VideoBoundaryCandidates {
                        snapshot: None,
                        reread: Some(reread),
                    },
                ),
                None,
                "スナップショットが無ければ候補が無いこと"
            );
        }

        /// 購読の境界以下の映像が `frame_tx` へ送出されないこと
        ///
        /// live の Subgroup stream と FETCH 応答 stream が共有する `deliver_video_object` を
        /// 実 VP8 エンコーダと実デコーダで通す。境界以下でも復号は行う (境界以降のフレームが
        /// 参照しうるため) が、表示経路へは送らない。
        #[tokio::test(flavor = "multi_thread")]
        async fn video_delivery_does_not_send_objects_before_the_subscription_boundary() {
            let (payload, _) = encode_vp8_frames();
            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
            let mut decoder =
                decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };

            let result = deliver_video_at(
                &delivery_order,
                &decode_order,
                Some(&mut decoder),
                None,
                &sink,
                &termination_tx,
                loc(10, 0),
                960,
                48_000,
                None,
                true,
                &payload,
            )
            .await;

            assert!(
                matches!(result, VideoDelivery::Delivered(0)),
                "境界以下の映像は送出しないこと"
            );
            assert!(
                frame_rx.try_recv().is_err(),
                "境界以下の映像は frame_tx へ送出しないこと"
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反が無いためセッション終了は依頼されないこと"
            );
            assert_eq!(
                display_backlog.load(Ordering::Relaxed),
                0,
                "表示待ちへ積まないこと"
            );
            assert_eq!(
                decode_order.lock().await.decoding_group_id(),
                Some(10),
                "境界以下でも復号するため復号順の状態は進むこと"
            );
            assert_eq!(
                delivery_order
                    .lock()
                    .expect("映像の購読境界のロックが毒されていないこと")
                    .before_boundary_objects(),
                1,
                "境界以下として落とした Object の累計に残すこと"
            );
        }

        /// 購読の境界以下の映像を復号していること
        ///
        /// 境界以下のキーフレームを復号しないと、境界より後の inter frame を復号できない。
        /// 境界判定を復号の前に移す誤りを検出するため、境界以下のキーフレームと、その直後の
        /// 境界より後の inter frame を実エンコーダと実デコーダで通す。
        #[tokio::test(flavor = "multi_thread")]
        async fn video_delivery_decodes_objects_before_the_subscription_boundary() {
            let (keyframe, inter_frame) = encode_vp8_frames();
            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
            let mut decoder =
                decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };

            // 境界以下のキーフレームは表示しないが復号する
            let below = deliver_video_at(
                &delivery_order,
                &decode_order,
                Some(&mut decoder),
                None,
                &sink,
                &termination_tx,
                loc(10, 0),
                960,
                48_000,
                None,
                true,
                &keyframe,
            )
            .await;
            assert!(
                matches!(below, VideoDelivery::Delivered(0)),
                "境界以下のキーフレームは送出しないこと"
            );
            assert!(
                frame_rx.try_recv().is_err(),
                "境界以下のキーフレームは frame_tx へ送出しないこと"
            );

            // 境界より後の inter frame は、境界以下のキーフレームを復号していなければ復号できない
            let above = deliver_video_at(
                &delivery_order,
                &decode_order,
                Some(&mut decoder),
                None,
                &sink,
                &termination_tx,
                loc(10, 1),
                1_920,
                48_000,
                None,
                false,
                &inter_frame,
            )
            .await;
            assert!(
                matches!(above, VideoDelivery::Delivered(1)),
                "境界以下のキーフレームを復号していれば inter frame を送出できること: {above:?}"
            );
            assert!(
                frame_rx.try_recv().is_ok(),
                "境界より後の inter frame が frame_tx へ送出されること"
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反が無いためセッション終了は依頼されないこと"
            );
        }

        /// 購読の境界より後の live の映像が従来どおり送出されること
        #[tokio::test(flavor = "multi_thread")]
        async fn video_delivery_sends_live_objects_after_the_subscription_boundary() {
            let (payload, _) = encode_vp8_frames();
            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
            let mut decoder =
                decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };

            // TIMESCALE 48000 の 1920 は 40 ms である
            let result = deliver_video_at(
                &delivery_order,
                &decode_order,
                Some(&mut decoder),
                None,
                &sink,
                &termination_tx,
                loc(10, 1),
                1_920,
                48_000,
                None,
                true,
                &payload,
            )
            .await;

            assert!(
                matches!(result, VideoDelivery::Delivered(1)),
                "境界より後の映像は 1 フレーム送出すること: {result:?}"
            );
            let frame = frame_rx
                .try_recv()
                .expect("境界より後の映像は frame_tx へ送出されること");
            assert_eq!(
                frame.timestamp_us,
                Some(40_000),
                "TIMESTAMP と TIMESCALE から求めた表示時刻を載せること"
            );
            assert_eq!(
                frame.timestamp_kind,
                TimestampKind::MediaTime,
                "TIMESCALE がある映像はメディア時刻であること"
            );
            assert_eq!(
                display_backlog.load(Ordering::Relaxed),
                1,
                "表示待ちを 1 つ増やすこと"
            );
        }

        /// 購読の境界が無い場合は映像を送出すること
        #[tokio::test(flavor = "multi_thread")]
        async fn video_delivery_sends_objects_when_there_is_no_boundary() {
            let (payload, _) = encode_vp8_frames();
            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order = delivery_order_with_boundary(None);
            let mut decoder =
                decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };

            let result = deliver_video_at(
                &delivery_order,
                &decode_order,
                Some(&mut decoder),
                None,
                &sink,
                &termination_tx,
                loc(10, 0),
                960,
                48_000,
                None,
                true,
                &payload,
            )
            .await;

            assert!(
                matches!(result, VideoDelivery::Delivered(1)),
                "境界が無ければ映像を送出すること: {result:?}"
            );
            assert!(
                frame_rx.try_recv().is_ok(),
                "境界が無ければ frame_tx へ送出すること"
            );
        }

        /// 購読の境界以下の映像も録画の対象になること
        ///
        /// 録画は境界の判定より前に行う。replay が運ぶキーフレームを録画の基準にする現在の
        /// 挙動を、MP4 の先頭サンプルが replay の Object であることで固定する。再生しない
        /// 指定 (`--no-play`) と同じく、復号器が無くても録画は行う。
        #[tokio::test]
        async fn video_delivery_records_objects_before_the_subscription_boundary() {
            // shiguredo_mp4 のテストデータと同じ AV1 の Sequence Header OBU。MP4 の sample
            // entry を作るために必要である (VP8 は MP4 録画に対応していない)
            const AV1_CONFIG_OBUS: &[u8] = &[
                0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
            ];
            const REPLAY_PAYLOAD: &[u8] = b"replay";
            const LIVE_PAYLOAD: &[u8] = b"live";

            let path = std::env::temp_dir()
                .join(format!("moq-sub-video-boundary-{}.mp4", std::process::id()));
            std::fs::remove_file(&path).ok();
            let recorder = Recorder::start(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: "av01.0.08M.08".to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: None,
                    }),
                    audio: None,
                },
            )
            .expect("録画を開始できること");
            let recorder_sender = recorder.sender();

            let (frame_tx, _frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };

            // 境界以下の replay のキーフレームを録画する
            let replay_result = deliver_video_at(
                &delivery_order,
                &decode_order,
                None,
                Some(&recorder_sender),
                &sink,
                &termination_tx,
                loc(10, 0),
                960,
                48_000,
                Some(AV1_CONFIG_OBUS),
                true,
                REPLAY_PAYLOAD,
            )
            .await;
            assert!(
                matches!(replay_result, VideoDelivery::Delivered(0)),
                "再生しない指定では復号も送出もしないこと"
            );
            // 境界より後の live のキーフレームを録画する
            deliver_video_at(
                &delivery_order,
                &decode_order,
                None,
                Some(&recorder_sender),
                &sink,
                &termination_tx,
                loc(10, 1),
                1_920,
                48_000,
                Some(AV1_CONFIG_OBUS),
                true,
                LIVE_PAYLOAD,
            )
            .await;
            recorder.finish().expect("MP4 を finalize できること");

            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反が無いためセッション終了は依頼されないこと"
            );
            let samples = read_mp4_samples(&path);
            assert_eq!(
                samples.len(),
                2,
                "境界以下と境界より後の 2 サンプルを録画すること"
            );
            assert_eq!(
                samples[0].1,
                REPLAY_PAYLOAD.to_vec(),
                "先頭サンプルは replay のキーフレームであり、録画の基準になること"
            );
            assert_eq!(
                samples[1].1,
                LIVE_PAYLOAD.to_vec(),
                "境界より後の live の Object も録画すること"
            );
            // MP4 のトラックの timescale は 1,000,000 であり、TIMESTAMP の差 (20 ms) が
            // サンプル時刻の差になる。先頭サンプルはトラック内の 0 から始まる
            assert_eq!(
                samples[0].0, 0,
                "先頭サンプルはトラック内の 0 から始まること"
            );
            assert_eq!(
                samples[1].0 - samples[0].0,
                20_000,
                "replay と live の TIMESTAMP の差がサンプル時刻の差になること"
            );

            std::fs::remove_file(&path).ok();
        }
    }

    /// Group の切り替え gate の配線のテスト
    ///
    /// stream task 間の結線 (`begin_stream` / `end_stream` の呼び出し) は
    /// `crate::group_switch` の協調テストと、`decode_video_stream` の戻りで `end_stream` を
    /// 呼ぶことのコード確認で担保する。ここでは、保留が解除されるまで配送せず、解除後に
    /// キーフレーム → inter frame の順で `frame_tx` へ送出することを固定する。
    mod group_switch_tests {
        use super::super::*;
        use super::loc;
        use super::video_delivery_boundary_tests::{deliver_video_at, encode_vp8_frames};

        /// 保留中は配送せず、解除後にキーフレームから順に配送すること
        ///
        /// 実エンコーダで作ったキーフレームと inter frame を、live と同じ `deliver_video_at`
        /// 経由で `frame_tx` へ流す。保留中は `frame_tx` に何も届かず、解除後にキーフレーム、
        /// inter frame の順で 1 枚ずつ届くことを確かめる。
        #[tokio::test(flavor = "multi_thread")]
        async fn held_video_object_is_delivered_in_order_after_release() {
            let (keyframe, inter_frame) = encode_vp8_frames();
            let gate = std::sync::Arc::new(SharedGroupSwitchGate::new());
            // stream task と同じく、購読の世代を固定したハンドルで操作する
            let handle = GroupSwitchHandle::new(std::sync::Arc::clone(&gate));
            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order =
                std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };

            // 前の Group 10 の Object を配送して復号を始め、その stream を開いたままにする
            handle.begin_stream(10, 100);
            handle.wait_until_deliver(10).await;
            let mut decoder =
                decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");

            // 次の Group 11 の stream を開き、キーフレームを保留する。保留中は、この
            // キーフレームを読んだ stream task が復号せずに待つ
            handle.begin_stream(11, 110);
            let waiter = {
                let handle = handle.clone();
                tokio::spawn(async move { handle.wait_until_deliver(11).await })
            };
            // 前の Group の stream が終端したら解除し、キーフレーム → inter frame の順に
            // live と同じ配送経路へ流す。保留中の待機は、時計を止めた
            // held_video_object_is_not_recorded_before_release で固定する
            handle.end_stream(10, 100);
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("前の Group の stream が終端したら保留を解除すること")
                .expect("待機 task が panic しないこと");
            let key_result = deliver_video_at(
                &delivery_order,
                &decode_order,
                Some(&mut decoder),
                None,
                &sink,
                &termination_tx,
                loc(11, 0),
                960,
                48_000,
                None,
                true,
                &keyframe,
            )
            .await;
            assert!(
                matches!(key_result, VideoDelivery::Delivered(1)),
                "解除後にキーフレームを 1 枚送出すること"
            );
            let inter_result = deliver_video_at(
                &delivery_order,
                &decode_order,
                Some(&mut decoder),
                None,
                &sink,
                &termination_tx,
                loc(11, 1),
                1_000,
                48_000,
                None,
                false,
                &inter_frame,
            )
            .await;
            assert!(
                matches!(inter_result, VideoDelivery::Delivered(1)),
                "キーフレームの後に inter frame を 1 枚送出すること"
            );

            // 送出順を固定する。キーフレームを復号していなければ inter frame は復号できない
            let first = frame_rx.try_recv().expect("キーフレームが送出されること");
            let second = frame_rx.try_recv().expect("inter frame が送出されること");
            assert!(
                frame_rx.try_recv().is_err(),
                "送出するのは 2 枚だけであること"
            );
            assert!(
                first.timestamp_us < second.timestamp_us,
                "キーフレーム → inter frame の順に送出すること: first={:?} second={:?}",
                first.timestamp_us,
                second.timestamp_us
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反が無いためセッション終了は依頼されないこと"
            );
            assert_eq!(
                display_backlog.load(Ordering::Relaxed),
                2,
                "表示待ちへ 2 枚積むこと"
            );
        }

        /// 保留した Object の位置を、解除されるまで「最後に受信した位置」に記録しないこと
        ///
        /// 記録が解除より前だと、session 移行で保留を捨てたときに新しい購読の Location
        /// Filter がその位置から取り直せない。
        #[tokio::test(flavor = "current_thread", start_paused = true)]
        async fn held_video_object_is_not_recorded_before_release() {
            let gate = std::sync::Arc::new(SharedGroupSwitchGate::new());
            let handle = GroupSwitchHandle::new(std::sync::Arc::clone(&gate));
            let last_received_locations =
                std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));

            // 前の Group 10 の Object を配送して復号を始め、その stream を開いたままにする
            handle.begin_stream(10, 100);
            handle.wait_until_deliver(10).await;
            handle.begin_stream(11, 110);

            let mut waiter = {
                let handle = handle.clone();
                let last_received_locations = std::sync::Arc::clone(&last_received_locations);
                tokio::spawn(async move {
                    wait_until_video_deliverable(&handle, 11, 0, &last_received_locations).await
                })
            };
            let still_waiting =
                tokio::time::timeout(std::time::Duration::from_millis(1), &mut waiter).await;
            assert!(still_waiting.is_err(), "保留中は記録しないこと");
            assert_eq!(
                last_received_locations
                    .lock()
                    .expect("last locations の lock が poison されていないこと")
                    .video,
                None,
                "保留中の Object を「最後に受信した位置」に記録しないこと"
            );

            handle.end_stream(10, 100);
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("前の Group の stream が終端したら保留を解除すること")
                .expect("待機 task が panic しないこと");
            assert_eq!(
                last_received_locations
                    .lock()
                    .expect("last locations の lock が poison されていないこと")
                    .video,
                Some(Location {
                    group_id: 11,
                    object_id: 0,
                }),
                "解除後に「最後に受信した位置」を記録すること"
            );
        }
    }

    /// SUBSCRIBE_TRACKS 由来の PUBLISH の受理判定を固定する
    mod subscribe_tracks_publish_tests {
        use super::*;
        use shiguredo_moqt::message::Publish;
        use shiguredo_moqt::message_parameter::PARAM_SUBSCRIBE_TRACKS_ID;
        use shiguredo_moqt::track_properties::TrackProperties;

        /// PUBLISH を組み立てる
        ///
        /// `subscribe_tracks_id` が `Some` のときだけ SUBSCRIBE_TRACKS_ID (0x36) を載せる。
        /// 値 `None` は「SUBSCRIBE_TRACKS に起因しない PUBLISH」を表す。
        fn publish(subscribe_tracks_id: Option<u64>) -> Publish {
            let mut parameters = MessageParameters::new();
            if let Some(value) = subscribe_tracks_id {
                parameters.push(MessageParameter {
                    param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                    value: MessageParameterValue::VarInt(value),
                });
            }
            Publish {
                request_id: 5,
                track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                    .expect("テスト用の namespace を作れること"),
                track_name: b"video".to_vec(),
                track_alias: 3,
                parameters,
                track_properties: TrackProperties::new(),
            }
        }

        /// 送信した SUBSCRIBE_TRACKS の Request ID と一致する PUBLISH を受理すること
        #[test]
        fn matching_subscribe_tracks_id_is_accepted() {
            assert!(
                accepts_subscribe_tracks_publish(&publish(Some(9)), Some(9)),
                "SUBSCRIBE_TRACKS_ID が送信した Request ID と一致する PUBLISH は受理すること"
            );
        }

        /// Request ID が一致しない PUBLISH は受理しないこと
        #[test]
        fn different_subscribe_tracks_id_is_rejected() {
            assert!(
                !accepts_subscribe_tracks_publish(&publish(Some(10)), Some(9)),
                "SUBSCRIBE_TRACKS_ID が一致しない PUBLISH は拒否すること"
            );
        }

        /// SUBSCRIBE_TRACKS を送っていない状態では PUBLISH を受理しないこと
        #[test]
        fn publish_is_rejected_without_a_tracks_request() {
            assert!(
                !accepts_subscribe_tracks_publish(&publish(Some(9)), None),
                "SUBSCRIBE_TRACKS を送っていない状態では PUBLISH を拒否すること"
            );
        }

        /// SUBSCRIBE_TRACKS_ID を持たない PUBLISH は受理しないこと
        #[test]
        fn publish_without_subscribe_tracks_id_is_rejected() {
            assert!(
                !accepts_subscribe_tracks_publish(&publish(None), Some(9)),
                "SUBSCRIBE_TRACKS_ID を持たない PUBLISH は拒否すること"
            );
        }

        /// SUBSCRIBE 済みの Full Track Name を重複として判定すること
        #[test]
        fn subscribed_full_track_name_is_a_duplicate() {
            let target = publish(Some(9));
            let subscribed = vec![
                (
                    TrackNamespace::new(vec![b"live".to_vec()])
                        .expect("テスト用の namespace を作れること"),
                    b"video".to_vec(),
                ),
                (
                    TrackNamespace::new(vec![b"live".to_vec()])
                        .expect("テスト用の namespace を作れること"),
                    b"audio".to_vec(),
                ),
            ];
            assert!(
                is_already_subscribed_publish(&target, &subscribed),
                "namespace と track 名の両方が一致する PUBLISH は重複と判定すること"
            );
        }

        /// track 名だけが一致しても、namespace が違えば重複ではないこと
        #[test]
        fn different_namespace_is_not_a_duplicate() {
            let target = publish(Some(9));
            let subscribed = vec![(
                TrackNamespace::new(vec![b"other".to_vec()])
                    .expect("テスト用の namespace を作れること"),
                b"video".to_vec(),
            )];
            assert!(
                !is_already_subscribed_publish(&target, &subscribed),
                "namespace が異なる PUBLISH は重複と判定しないこと"
            );
        }

        /// 購読一覧が空なら重複ではないこと
        #[test]
        fn empty_subscriptions_have_no_duplicate() {
            assert!(
                !is_already_subscribed_publish(&publish(Some(9)), &[]),
                "購読一覧が空のときは重複と判定しないこと"
            );
        }
    }

    /// 移行をまたぐ Audio Config の処理を session の世代で固定する
    mod audio_config_generation_tests {
        use super::*;

        /// 同じ世代では 1 回だけ処理し、新しい世代では処理し直すこと
        ///
        /// `fetch_max` の戻り値で判定するため、低い世代の遅延配送が高い世代の記録を
        /// 巻き戻さないことも同時に固定する。
        #[test]
        fn claim_audio_config_generation_is_monotonic() {
            let validated = std::sync::atomic::AtomicU64::new(0);
            assert!(
                claim_audio_config_generation(&validated, 1),
                "最初の session の Audio Config は処理すること"
            );
            assert!(
                !claim_audio_config_generation(&validated, 1),
                "同じ session の Audio Config は 1 回だけ処理すること"
            );
            assert!(
                claim_audio_config_generation(&validated, 2),
                "移行後の session の Audio Config は処理し直すこと"
            );
            assert!(
                !claim_audio_config_generation(&validated, 1),
                "旧 session の Audio Config で検証済み世代を巻き戻さないこと"
            );
            assert!(
                !claim_audio_config_generation(&validated, 2),
                "移行後の session の Audio Config は 1 回だけ処理すること"
            );
        }

        /// 旧 session の Audio Config が移行後の session の記録を巻き戻さないこと
        ///
        /// 配送経路から `AudioDelivery::deliver` を通しても、旧世代の遅延 Object が
        /// 検証済み世代を進めないことを確認する。移行分岐から世代を進める配線は統合テストで
        /// 確認する。
        #[tokio::test]
        async fn old_session_audio_config_does_not_validate_the_new_generation() {
            let (audio_tx, _audio_rx) = test_audio_channel();
            let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
            let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
            let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
            let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
            let packet = encode_opus_silence(48_000, 1);
            let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
            let properties_bytes = properties
                .encode()
                .expect("LOC プロパティを encode できること");

            // 世代 1 の session で Audio Config を処理する
            let delivery = test_audio_delivery(
                &audio_tx,
                &audio_config_validated_generation,
                1,
                &termination_tx,
                &catch_up,
                &delivery_order,
                None,
            );
            assert!(
                delivery
                    .deliver(Some(loc(0, 0)), Some(&properties_bytes), &packet, None)
                    .await,
                "Audio Config 付きの音声 Object は配送を継続すること"
            );
            assert_eq!(
                audio_config_validated_generation.load(Ordering::Acquire),
                1,
                "世代 1 の Audio Config を処理済みとして記録すること"
            );

            // 新しい session (世代 2) の Audio Config を処理し直す
            let migrated = test_audio_delivery(
                &audio_tx,
                &audio_config_validated_generation,
                2,
                &termination_tx,
                &catch_up,
                &delivery_order,
                None,
            );
            assert!(
                migrated
                    .deliver(Some(loc(1, 0)), Some(&properties_bytes), &packet, None)
                    .await,
                "移行後の Audio Config 付き Object も配送を継続すること"
            );
            assert_eq!(
                audio_config_validated_generation.load(Ordering::Acquire),
                2,
                "移行後の session の Audio Config を処理済みとして記録すること"
            );

            // 移行後に旧 session (世代 1) の遅延 Object が届いても記録は巻き戻らない
            let stale = test_audio_delivery(
                &audio_tx,
                &audio_config_validated_generation,
                1,
                &termination_tx,
                &catch_up,
                &delivery_order,
                None,
            );
            assert!(
                stale
                    .deliver(Some(loc(2, 0)), Some(&properties_bytes), &packet, None)
                    .await,
                "旧 session の Audio Config 付き Object も配送を継続すること"
            );
            assert_eq!(
                audio_config_validated_generation.load(Ordering::Acquire),
                2,
                "旧 session の Audio Config で検証済み世代を巻き戻さないこと"
            );
        }
    }

    /// peer harness を実 QUIC 接続で駆動する統合テスト
    ///
    /// pipeline の private 関数 (`receive_catalog` / `resubscribe_tracks` / `run`) を
    /// クレート内から直接呼ぶ。peer 役は `tokio_moq::peer_harness` の `TestPeer` が
    /// sans-I/O の `Session` と、tobi-quic の実サーバーで
    /// 駆動する (モック / スタブは使わない)。
    /// 待ち合わせはすべて `tokio::time::timeout` とイベント待ちで上限を設け、`sleep` で
    /// タイミングを合わせない。
    ///
    /// run を駆動する async テストはそれぞれ独立した multi_thread runtime を作る。テストが
    /// 並列に走ると、runtime ごとの既定 worker 数 (CPU 数) が積み上がって CPU が過剰に分割
    /// され、QUIC の受信が数秒遅延することがあった。そのため
    /// これらのテストは `worker_threads` を 2 に抑える (同期テスト `#[test]` には runtime が
    /// 無いため関係しない)。
    mod peer_harness_integration_tests {
        use super::*;

        use std::net::SocketAddr;
        use std::sync::Mutex;
        use std::time::Duration;

        use shiguredo_moqt::message::Subscribe;
        use shiguredo_moqt::message_parameter::PARAM_SUBSCRIBE_TRACKS_ID;
        use shiguredo_moqt::stream::encoder::{FetchObjectInput, FetchStreamEncoder};
        use shiguredo_moqt::track_properties::TrackProperties;
        use tokio_moq::Transport;
        use tokio_moq::moqt_client::MoqtClient;
        use tokio_moq::peer_harness::{RequestStreamRead, TestPeer, TestPeerServer};
        use tokio_moq::transport::StreamAcceptor;

        /// 統合テスト全体の上限時間 (ハングを失敗として観測する)
        ///
        /// 内側の待ち合わせ (イベント待ち 8 秒を最大 3 回、shutdown と join は 10 秒ずつ) の
        /// 合計より十分に大きくし、ハング時は内側の待ち合わせで意図した assert に落ちるように
        /// する。
        const HARNESS_TEST_TIMEOUT: Duration = Duration::from_secs(60);

        /// イベント・フレーム・ログを待つ上限時間
        const EVENT_WAIT_TIMEOUT: Duration = Duration::from_secs(8);

        /// shutdown と run タスクの join を待つ上限時間
        const FINISH_TIMEOUT: Duration = Duration::from_secs(10);

        /// テスト本体を上限時間で実行する
        async fn run_with_timeout(future: impl std::future::Future<Output = ()>) {
            tokio::time::timeout(HARNESS_TEST_TIMEOUT, future)
                .await
                .expect("統合テストが上限時間以内に完了すること");
        }

        /// テスト用の Track Namespace (draft-ietf-moq-transport-23 §8.8 表現で `moq-example`)
        fn test_track_namespace() -> TrackNamespace {
            TrackNamespace::new(vec![b"moq-example".to_vec()])
                .expect("テスト用の namespace を作れること")
        }

        /// SUBSCRIBE の RENDEZVOUS_TIMEOUT (0x04) の値を読む
        ///
        /// library は 0x04 を解釈せずアクセサを持たないため、生のパラメータ列から varint を
        /// 取り出す。値が別のエンコーディングで届いた場合はテストの前提が壊れているため panic する。
        fn rendezvous_timeout_of(parameters: &MessageParameters) -> Option<u64> {
            parameters
                .as_slice()
                .iter()
                .find(|parameter| parameter.param_type == PARAM_RENDEZVOUS_TIMEOUT)
                .map(|parameter| match parameter.value {
                    MessageParameterValue::VarInt(value) => value,
                    ref value => {
                        panic!("RENDEZVOUS_TIMEOUT は varint で届くこと: {value:?}")
                    }
                })
        }

        /// テスト用サーバーのアドレスを MOQT URL にする
        fn moqt_url_for(addr: SocketAddr) -> ServerUrl {
            parse_url(&format!("moqt://{addr}/")).expect("テスト用の URL をパースできること")
        }

        /// GOAWAY の New Session URI にする (実サーバーのアドレスを指す)
        fn new_session_uri(addr: SocketAddr) -> Vec<u8> {
            format!("moqt://{addr}/").into_bytes()
        }

        /// 音声トラックだけを持つ独立した MSF カタログの JSON
        ///
        /// 必須フィールド (`version` / `tracks` / `name` / `packaging` / `isLive`) と、
        /// moq-sub が音声トラックを選ぶために必要な `codec` / `samplerate` /
        /// `channelConfig` だけを持つ最小のカタログである。
        fn audio_catalog_json() -> Vec<u8> {
            br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}]}"#.to_vec()
        }

        /// 映像と音声を持つ独立した MSF カタログの JSON
        ///
        /// `width` / `height` は映像の解像度であり、テストが送る VP8 キーフレームの
        /// 解像度に合わせる。
        fn video_and_audio_catalog_json(width: u64, height: u64) -> Vec<u8> {
            format!(
                r#"{{"version":"draft-02","tracks":[{{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":{width},"height":{height},"framerate":30}},{{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}}]}}"#
            )
            .into_bytes()
        }

        /// 同じ Group の delta カタログの JSON (track を 1 つ追加する)
        ///
        /// delta update は version を持ってはならない (draft-ietf-moq-msf-02 §5.3)。
        fn catalog_delta_json(track_name: &str) -> Vec<u8> {
            format!(
                r#"{{"generatedAt":1,"deltaUpdate":[{{"op":"add","tracks":[{{"name":"{track_name}","packaging":"loc","isLive":true}}]}}]}}"#
            )
            .into_bytes()
        }

        /// テスト用サーバーを立て、client を接続して SETUP 交換まで終える
        ///
        /// client の接続と peer の受理は並行に進める (どちらも相手の SETUP を待つため、
        /// 直列に await すると停止する)。
        async fn connect_pair() -> (TestPeer, MoqtClient, StreamAcceptor) {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let url = moqt_url_for(server.local_addr());
            let task_monitor = tokio_metrics::TaskMonitor::new();
            let params = tokio_moq::ConnectParams {
                url: &url,
                transport: Transport::Quic,
                cert: None,
                // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                insecure: true,
                impl_name: "moq-sub-test",
                receive_datagrams: true,
                datagram_max_size: None,
                multipath: tokio_moq::multipath::MultipathOptions::default(),
                happy_eyeballs: happy_eyeballs::Config::default(),
            };
            let (connected, peer) =
                tokio::join!(tokio_moq::connect(&params, &task_monitor), async {
                    let mut peer = server
                        .accept()
                        .await
                        .expect("client の接続を受理できること");
                    peer.establish().await.expect("SETUP を交換できること");
                    peer
                },);
            let (client, acceptor) = connected.expect("client を確立できること");
            (peer, client, acceptor)
        }

        /// client の SUBSCRIBE を peer が受理し、SUBSCRIBE_OK を返す
        ///
        /// client は SUBSCRIBE_OK を受けるまで解決しないため、購読と受理を並行に進める。
        async fn subscribe_with_peer(
            client: &mut MoqtClient,
            peer: &mut TestPeer,
            target: &SubscribeTarget,
            parameters: MessageParameters,
            alias: u64,
            ok_parameters: MessageParameters,
        ) -> SubscribeResult {
            let (subscribed, ()) = tokio::join!(
                client.subscribe_track_with_parameters(
                    target.namespace.clone(),
                    target.track_name.clone(),
                    parameters,
                ),
                async {
                    let message = peer
                        .recv_request_start()
                        .await
                        .expect("SUBSCRIBE の request stream を受理できること");
                    let ControlMessage::Subscribe(subscribe) = message else {
                        panic!("SUBSCRIBE が request stream の先頭に届くこと: {message:?}");
                    };
                    peer.send_subscribe_ok(
                        subscribe.request_id,
                        alias,
                        ok_parameters,
                        TrackProperties::new(),
                    )
                    .await
                    .expect("SUBSCRIBE_OK を送れること");
                },
            );
            subscribed.expect("SUBSCRIBE を確立できること")
        }

        /// catalog track の購読を FILL_PARAMETERS 付きで確立する
        async fn subscribe_catalog_with_peer(
            client: &mut MoqtClient,
            peer: &mut TestPeer,
            alias: u64,
        ) -> SubscribeResult {
            subscribe_with_peer(
                client,
                peer,
                &SubscribeTarget {
                    namespace: test_track_namespace(),
                    track_name: MSF_CATALOG_TRACK_NAME.to_vec(),
                },
                catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
                alias,
                MessageParameters::new(),
            )
            .await
        }

        /// peer が client の SUBSCRIBE を受理し、SUBSCRIBE_OK を返す
        async fn accept_subscription(
            peer: &mut TestPeer,
            alias: u64,
            ok_parameters: MessageParameters,
        ) -> Subscribe {
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE の request stream を受理できること");
            let ControlMessage::Subscribe(subscribe) = message else {
                panic!("SUBSCRIBE が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_subscribe_ok(
                subscribe.request_id,
                alias,
                ok_parameters,
                TrackProperties::new(),
            )
            .await
            .expect("SUBSCRIBE_OK を送れること");
            subscribe
        }

        /// client が受理した data stream を読み始められる状態にする
        ///
        /// stream type を読み、`DataPlaneHandle::recv_data_stream_type` で Session へ登録する。
        /// 登録しないと FETCH_HEADER / SUBGROUP_HEADER の受理が Session で拒否される。
        async fn accept_data_stream(
            acceptor: &mut StreamAcceptor,
            data_plane: &DataPlaneHandle,
        ) -> (DataStreamId, transport::RecvStream, Vec<u8>) {
            let mut stream = acceptor
                .accept_recv_stream()
                .await
                .expect("data stream の受理が失敗しないこと")
                .expect("data stream が届くこと");
            let mut buf = Vec::new();
            let (stream_type_id, _) = match stream_reader::peek_stream_type(&mut stream, &mut buf)
                .await
                .expect("stream type を読めること")
            {
                StreamRead::Value(value) => value,
                StreamRead::Closed(end) => panic!("stream type の前に終端しないこと: {end:?}"),
            };
            let stream_id = DataStreamId(stream.stream_id());
            data_plane
                .recv_data_stream_type(stream_id, stream_type_id)
                .expect("stream type を Session へ登録できること");
            (stream_id, stream, buf)
        }

        /// fill fetch stream としてカタログ Object を書き、FIN で閉じる
        ///
        /// fill fetch stream の FETCH_HEADER は起因 SUBSCRIBE の Request ID を運ぶ
        /// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))。
        async fn send_catalog_fill_fetch_stream(
            peer: &mut TestPeer,
            request_id: u64,
            objects: &[(Location, Vec<u8>)],
        ) {
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("fill fetch stream を開けること");
            let mut encoder = FetchStreamEncoder::new(request_id);
            let mut buf = encoder.encode_header();
            for (location, payload) in objects {
                encoder
                    .encode_object(
                        &FetchObjectInput {
                            group_id: location.group_id,
                            subgroup_id: 0,
                            object_id: location.object_id,
                            publisher_priority: 128,
                            has_properties: false,
                            is_datagram_origin: false,
                            payload_length: payload.len() as u64,
                        },
                        None,
                        &mut buf,
                    )
                    .expect("fill の Object を encode できること");
                buf.extend_from_slice(payload);
            }
            stream
                .send(Bytes::from(buf))
                .await
                .expect("fill fetch stream を送れること");
            stream
                .finish()
                .await
                .expect("fill fetch stream を FIN できること");
        }

        /// メディア FETCH 応答 stream として映像 Object を 1 つ書き、FIN で閉じる
        ///
        /// `request_id` は自側が受理した FETCH の Request ID である。Properties は
        /// FetchStreamEncoder の契約に従い Properties Length を含む形で渡す
        /// (draft-ietf-moq-transport-23 §11.4.2 (Fetch Object)).
        async fn send_video_fetch_stream(
            peer: &mut TestPeer,
            request_id: u64,
            location: Location,
            timestamp: u64,
            packet: &[u8],
        ) {
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("映像の FETCH 応答 stream を開けること");
            let mut encoder = FetchStreamEncoder::new(request_id);
            let mut buf = encoder.encode_header();
            // LocProperties::encode は Properties Length varint を含むため、そのまま渡す
            // (FetchStreamEncoder::encode_object の properties_data と同じ契約)
            let properties = video_loc_properties(timestamp, 90_000)
                .encode()
                .expect("映像の LOC プロパティを encode できること");
            encoder
                .encode_object(
                    &FetchObjectInput {
                        group_id: location.group_id,
                        subgroup_id: 0,
                        object_id: location.object_id,
                        publisher_priority: 128,
                        has_properties: true,
                        is_datagram_origin: false,
                        payload_length: packet.len() as u64,
                    },
                    Some(&properties),
                    &mut buf,
                )
                .expect("FETCH 応答の映像 Object を encode できること");
            buf.extend_from_slice(packet);
            stream
                .send(Bytes::from(buf))
                .await
                .expect("映像の FETCH 応答 stream を送れること");
            stream
                .finish()
                .await
                .expect("映像の FETCH 応答 stream を FIN できること");
        }

        /// FETCH_HEADER だけを書いて FIN する fill fetch stream
        ///
        /// request ID の不一致を `read_catalog_fetch_stream` に検出させるために使う。
        async fn send_fill_fetch_header_only(peer: &mut TestPeer, request_id: u64) {
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("fill fetch stream を開けること");
            let header = FetchStreamEncoder::new(request_id).encode_header();
            stream
                .send(Bytes::from(header))
                .await
                .expect("FETCH_HEADER を送れること");
            stream
                .finish()
                .await
                .expect("fill fetch stream を FIN できること");
        }

        /// stream type だけを書いてすぐ RESET_STREAM する fill fetch stream
        ///
        /// RESET_STREAM は draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes) の
        /// CANCELLED を使う。RESET_STREAM は未配送のデータを破棄しうるため (RFC 9000 §3.2)、
        /// client からは stream type の前の終端として観測されうる。`receive_catalog` がこの
        /// stream を警告なしで読み捨てて次の stream を待つことの確認に使う。
        async fn reset_fill_fetch_stream_after_type(peer: &mut TestPeer) {
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("fill fetch stream を開けること");
            let mut buf = Vec::new();
            shiguredo_moqt::varint::encode(shiguredo_moqt::stream::FETCH_HEADER_TYPE, &mut buf);
            stream
                .send(Bytes::from(buf))
                .await
                .expect("stream type を送れること");
            stream
                .reset(STREAM_CANCELLED, None)
                .await
                .expect("fill fetch stream を RESET_STREAM できること");
        }

        /// subgroup stream としてカタログ Object を書き、FIN で閉じる
        ///
        /// 1 本の subgroup stream は同一 Group の Object だけを持つため、Object ID は昇順に
        /// 並べて渡す。Properties は持たない (カタログ Object は payload の JSON だけでよい)。
        async fn send_catalog_subgroup_stream(
            peer: &mut TestPeer,
            track_alias: u64,
            objects: &[(Location, Vec<u8>)],
        ) {
            let first = objects
                .first()
                .expect("カタログ Object が 1 件以上あること");
            let header = SubgroupHeader {
                track_alias,
                group_id: first.0.group_id,
                subgroup_id: SubgroupIdMode::Zero,
                publisher_priority: Some(128),
                has_properties: false,
                end_of_group: false,
                first_object: true,
            };
            let mut buf = header.encode();
            let mut previous_object_id: Option<u64> = None;
            for (location, payload) in objects {
                assert_eq!(
                    location.group_id, header.group_id,
                    "1 本の subgroup stream の Object は同じ Group であること"
                );
                let object_id_delta = match previous_object_id {
                    None => location.object_id,
                    Some(previous) => location
                        .object_id
                        .saturating_sub(previous.saturating_add(1)),
                };
                let object = SubgroupObject {
                    object_id_delta,
                    payload_length: payload.len() as u64,
                    status: None,
                };
                object
                    .encode(false, None, &mut buf)
                    .expect("subgroup の Object を encode できること");
                buf.extend_from_slice(payload);
                previous_object_id = Some(location.object_id);
            }
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("subgroup stream を開けること");
            stream
                .send(Bytes::from(buf))
                .await
                .expect("subgroup stream を送れること");
            stream
                .finish()
                .await
                .expect("subgroup stream を FIN できること");
        }

        /// 音声 Object 1 つを subgroup stream で送る
        ///
        /// 音声は 1 Object = 1 Group = 1 Subgroup stream で届く (draft-ietf-moq-loc-05 §4.1)。
        /// harness の datagram 送信 API (`TestPeer::send_datagram`) は test-support ビルドでは
        /// 公開されていないため、音声は subgroup stream で届ける。LOC Properties は
        /// TIMESTAMP と TIMESCALE だけを持ち、
        /// Properties Length varint を含む形で Object に載せる
        /// (draft-ietf-moq-transport-23 §11.1.2 (Object Properties))。
        async fn send_audio_subgroup_stream(
            peer: &mut TestPeer,
            track_alias: u64,
            group_id: u64,
            object_id: u64,
            timestamp: u64,
            packet: &[u8],
        ) {
            let header = SubgroupHeader {
                track_alias,
                group_id,
                subgroup_id: SubgroupIdMode::Zero,
                publisher_priority: Some(128),
                has_properties: true,
                end_of_group: true,
                first_object: true,
            };
            let properties = audio_loc_properties(timestamp, 48_000, None)
                .encode()
                .expect("音声の LOC プロパティを encode できること");
            let object = SubgroupObject {
                object_id_delta: object_id,
                payload_length: packet.len() as u64,
                status: None,
            };
            let mut buf = header.encode();
            object
                .encode(true, Some(&properties), &mut buf)
                .expect("音声の Subgroup Object を encode できること");
            buf.extend_from_slice(packet);
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("音声の subgroup stream を開けること");
            stream
                .send(Bytes::from(buf))
                .await
                .expect("音声の subgroup stream を送れること");
            stream
                .finish()
                .await
                .expect("音声の subgroup stream を FIN できること");
        }

        /// 映像 Object 1 つを 1 本の subgroup stream で送る
        ///
        /// object モード (draft-ietf-moq-msf-02 §4.1.1) の publisher を模し、1 Object だけを
        /// 載せた Subgroup を開く。Subgroup ID は `FirstObjectId` (最初の Object ID で解決)
        /// にする。LOC Properties は TIMESTAMP と TIMESCALE、キーフレームの
        /// VIDEO_FRAME_MARKING を持つ。
        async fn send_video_object_subgroup_stream(
            peer: &mut TestPeer,
            track_alias: u64,
            group_id: u64,
            object_id: u64,
            timestamp: u64,
            is_keyframe: bool,
            packet: &[u8],
        ) {
            let header = SubgroupHeader {
                track_alias,
                group_id,
                subgroup_id: SubgroupIdMode::FirstObjectId,
                publisher_priority: Some(128),
                has_properties: true,
                end_of_group: false,
                first_object: true,
            };
            // 時刻の基準をそろえるため、映像の Timescale は 90 kHz にする。
            // VIDEO_FRAME_MARKING の I ビット (0x20) でキーフレームを告知する
            let mut properties = LocProperties::new();
            properties.push(shiguredo_moqt::loc::LocProperty {
                prop_id: PROP_TIMESTAMP,
                value: LocPropertyValue::VarInt(timestamp),
            });
            properties.push(shiguredo_moqt::loc::LocProperty {
                prop_id: PROP_TIMESCALE,
                value: LocPropertyValue::VarInt(90_000),
            });
            properties.push(shiguredo_moqt::loc::LocProperty {
                prop_id: PROP_VIDEO_FRAME_MARKING,
                value: LocPropertyValue::Bytes(vec![if is_keyframe { 0xE0 } else { 0x00 }]),
            });
            let properties = properties
                .encode()
                .expect("映像の LOC プロパティを encode できること");
            let object = SubgroupObject {
                object_id_delta: object_id,
                payload_length: packet.len() as u64,
                status: None,
            };
            let mut buf = header.encode();
            object
                .encode(true, Some(&properties), &mut buf)
                .expect("映像の Subgroup Object を encode できること");
            buf.extend_from_slice(packet);
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("映像の subgroup stream を開けること");
            stream
                .send(Bytes::from(buf))
                .await
                .expect("映像の subgroup stream を送れること");
            stream
                .finish()
                .await
                .expect("映像の subgroup stream を FIN できること");
        }

        /// 音声 Object を 1 本の subgroup stream にまとめて送る
        ///
        /// 1 本の subgroup stream は同一 Group の Object だけを持ち、呼び出し側が並べた順に
        /// 届く。重複 Object の再送のように、到着順が検証結果を左右する場面で使う。
        /// 各要素は `(object_id, timestamp, payload)` で、timestamp の Timescale は 48 kHz。
        async fn send_audio_subgroup_objects(
            peer: &mut TestPeer,
            track_alias: u64,
            group_id: u64,
            objects: &[(u64, u64, Vec<u8>)],
        ) {
            let header = SubgroupHeader {
                track_alias,
                group_id,
                subgroup_id: SubgroupIdMode::Zero,
                publisher_priority: Some(128),
                has_properties: true,
                end_of_group: true,
                first_object: true,
            };
            let mut buf = header.encode();
            let mut previous_object_id: Option<u64> = None;
            for (object_id, timestamp, packet) in objects {
                let properties = audio_loc_properties(*timestamp, 48_000, None)
                    .encode()
                    .expect("音声の LOC プロパティを encode できること");
                let object_id_delta = match previous_object_id {
                    None => *object_id,
                    Some(previous) => object_id.saturating_sub(previous.saturating_add(1)),
                };
                let object = SubgroupObject {
                    object_id_delta,
                    payload_length: packet.len() as u64,
                    status: None,
                };
                object
                    .encode(true, Some(&properties), &mut buf)
                    .expect("音声の Subgroup Object を encode できること");
                buf.extend_from_slice(packet);
                previous_object_id = Some(*object_id);
            }
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("音声の subgroup stream を開けること");
            stream
                .send(Bytes::from(buf))
                .await
                .expect("音声の subgroup stream を送れること");
            stream
                .finish()
                .await
                .expect("音声の subgroup stream を FIN できること");
        }

        /// テストから run のログを待つための tracing layer
        ///
        /// run は非同期タスクとして動くため、thread-local の subscriber では
        /// イベントを取りこぼす。テストプロセスで 1 度だけグローバルに設定し、待ちたい
        /// テストだけが [`subscribe_run_logs`] で受信する。
        ///
        /// run のログ文言は本番のログ契約としてテストが内部状態の同期に使う。並列実行する
        /// 他のテストのログで受信バッファが溢れないよう、pipeline の INFO 以上だけを通す。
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
                metadata.target().starts_with("moq_sub::pipeline")
                    && matches!(
                        *metadata.level(),
                        tracing::Level::ERROR | tracing::Level::WARN | tracing::Level::INFO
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

        /// run のログ購読を作る
        ///
        /// テストプロセスで 1 度だけ購読を設定する。全テストのログが流れるため、
        /// 待つ側は目的のメッセージだけを選ぶ。
        fn subscribe_run_logs() -> tokio::sync::broadcast::Receiver<String> {
            use std::sync::OnceLock;

            use tracing_subscriber::layer::SubscriberExt;

            static LOG_BUS: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
            let tx = LOG_BUS.get_or_init(|| {
                // 並列テストの INFO ログを十分に保持できる容量にする
                let (tx, _) = tokio::sync::broadcast::channel(16_384);
                let subscriber =
                    tracing_subscriber::registry().with(RunLogLayer { tx: tx.clone() });
                tracing::subscriber::set_global_default(subscriber)
                    .expect("テスト用の tracing subscriber を設定できること");
                tx
            });
            tx.subscribe()
        }

        /// 指定した文字列を含むログが届くまで待つ (上限付き)
        ///
        /// run の内部状態が進んだことをログで観測するための同期に使う。ログメッセージは
        /// run の内部状態の契約として固定する。
        async fn wait_for_log(
            receiver: &mut tokio::sync::broadcast::Receiver<String>,
            needle: &str,
        ) {
            // 失敗したときに、待っていた間に流れたログから原因を追えるようにする。
            // needle に一致したログは返す必要がないため保持しない
            let mut received: Vec<String> = Vec::new();
            let wait = tokio::time::timeout(EVENT_WAIT_TIMEOUT, async {
                loop {
                    match receiver.recv().await {
                        Ok(message) if message.contains(needle) => return,
                        Ok(message) => received.push(message),
                        // 容量超過で取りこぼした場合は、次のメッセージを待つ。pipeline の
                        // INFO 以上に絞り、容量を十分に取っているため通常は起きない
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            panic!("ログ購読が閉じないこと")
                        }
                    }
                }
            })
            .await;
            assert!(
                wait.is_ok(),
                "上限時間内にログ {needle:?} が届くこと; 受信したログ: {received:#?}"
            );
        }

        /// テスト用の VP8 キーフレームを 1 フレームエンコードする
        ///
        /// run の映像受信経路 (Subgroup stream → 復号 → frame_tx) を通すため、本物の
        /// libvpx エンコーダで単色でない I420 をキーフレームとしてエンコードする
        /// (モック / スタブは使わない)。
        fn encode_vp8_keyframe(width: usize, height: usize) -> Vec<u8> {
            use std::num::NonZeroUsize;

            use shiguredo_libvpx::{
                CodecConfig, EncodeOptions, Encoder, EncoderConfig, ImageData, ImageFormat,
                Vp8Config,
            };

            let mut config = EncoderConfig::new(
                width,
                height,
                ImageFormat::I420,
                CodecConfig::Vp8(Vp8Config::default()),
            );
            config.keyframe_interval = NonZeroUsize::new(1);
            config.lag_in_frames = NonZeroUsize::new(1);
            let mut encoder =
                Encoder::new(config).expect("テスト用の VP8 エンコーダを生成できること");
            let mut y = vec![0u8; width * height];
            for row in 0..height {
                for col in 0..width {
                    y[row * width + col] = ((row + col) % 200) as u8;
                }
            }
            let u = vec![96u8; width / 2 * (height / 2)];
            let v = vec![160u8; width / 2 * (height / 2)];
            let image = ImageData::I420 {
                y: &y,
                u: &u,
                v: &v,
            };
            encoder
                .encode(
                    &image,
                    &EncodeOptions {
                        force_keyframe: true,
                    },
                )
                .expect("VP8 のキーフレームをエンコードできること");
            encoder
                .next_frame()
                .expect("エンコード結果が得られること")
                .data()
                .to_vec()
        }

        /// 映像 Object の LOC Properties を組み立てる
        ///
        /// TIMESTAMP / TIMESCALE に加えて VIDEO_FRAME_MARKING の I ビットを立て、
        /// キーフレームであることを publisher が告知する。Video Frame Marking は
        /// draft-ietf-moq-loc-05 §2.3.2.2 (Video Frame Marking) が定め、RFC 9626
        /// §3.2 (Short Extension for Non-Scalable Streams) の 1 octet 形式
        /// `|S|E|I|D|0 0 0 0|` を使う (I ビットは 0x20)。
        /// Object Properties への載せ方は draft-ietf-moq-transport-23 §11.1.2。
        fn video_loc_properties(timestamp: u64, timescale: u64) -> LocProperties {
            let mut props = LocProperties::new();
            props.push(shiguredo_moqt::loc::LocProperty {
                prop_id: PROP_TIMESTAMP,
                value: LocPropertyValue::VarInt(timestamp),
            });
            props.push(shiguredo_moqt::loc::LocProperty {
                prop_id: PROP_TIMESCALE,
                value: LocPropertyValue::VarInt(timescale),
            });
            // 1 octet の |S|E|I|D|0 0 0 0| で、I ビット (0x20) が独立フレーム (キーフレーム)
            props.push(shiguredo_moqt::loc::LocProperty {
                prop_id: PROP_VIDEO_FRAME_MARKING,
                value: LocPropertyValue::Bytes(vec![0xE0]),
            });
            props
        }

        /// 映像 Object 1 つを subgroup stream で送る
        ///
        /// 映像は 1 Group = 1 Subgroup stream で届く (draft-ietf-moq-loc-05 §4.2)。
        async fn send_video_subgroup_stream(
            peer: &mut TestPeer,
            track_alias: u64,
            group_id: u64,
            object_id: u64,
            timestamp: u64,
            packet: &[u8],
        ) {
            let header = SubgroupHeader {
                track_alias,
                group_id,
                subgroup_id: SubgroupIdMode::Zero,
                publisher_priority: Some(128),
                has_properties: true,
                end_of_group: true,
                first_object: true,
            };
            let properties = video_loc_properties(timestamp, 90_000)
                .encode()
                .expect("映像の LOC プロパティを encode できること");
            let object = SubgroupObject {
                object_id_delta: object_id,
                payload_length: packet.len() as u64,
                status: None,
            };
            let mut buf = header.encode();
            object
                .encode(true, Some(&properties), &mut buf)
                .expect("映像の Subgroup Object を encode できること");
            buf.extend_from_slice(packet);
            let mut stream = peer
                .open_uni_send_stream()
                .await
                .expect("映像の subgroup stream を開けること");
            stream
                .send(Bytes::from(buf))
                .await
                .expect("映像の subgroup stream を送れること");
            stream
                .finish()
                .await
                .expect("映像の subgroup stream を FIN できること");
        }

        /// 音声の再生を行うテスト用 Config (映像の購読も有効にした設定)
        ///
        /// 映像の購読を無効にすると catalog の映像 track を無視する挙動まで変わるため、
        /// テストの catalog が音声だけでも `video_enabled` は有効のままにする。
        ///
        /// テスト用 peer は自己署名証明書を使うため、システムルートストアでは検証できない。
        /// `insecure` を true にして証明書検証をスキップする。
        fn test_audio_config(addr: SocketAddr) -> Config {
            Config {
                url: moqt_url_for(addr),
                transport: Transport::Quic,
                cert: None,
                insecure: true,
                multipath: tokio_moq::multipath::MultipathOptions::default(),
                namespace: test_track_namespace(),
                video_enabled: true,
                audio_enabled: true,
                audio_output_device: crate::cli::AudioOutputDevice::None,
                audio_min_delay_ms: 50,
                mp4: None,
                no_play: false,
                subscribe_tracks: false,
                rendezvous_timeout_ms: 10_000,
            }
        }

        /// デコード済み音声フレームの受信器 (blocking な std チャネルを非同期テストから待つ)
        ///
        /// `std::sync::mpsc::Receiver` は `Sync` ではないため、`spawn_blocking` での待機と
        /// 残りの取り出しを同じ受信器で行うにはロックが要る。チャネルを分けると
        /// 「run が送ったフレーム」と「テストが待つフレーム」が別経路になり、待ち合わせの
        /// 意味が変わってしまう。ロックは `recv_timeout` / `try_recv` の間だけ保持する。
        type SharedAudioReceiver =
            std::sync::Arc<Mutex<std::sync::mpsc::Receiver<DecodedAudioFrame>>>;

        /// デコード済み映像フレームの受信器 (blocking な std チャネルを非同期テストから待つ)
        ///
        /// 音声と同じ理由でロックを使う。ロックは `recv_timeout` / `try_recv` の間だけ保持する。
        type SharedVideoReceiver =
            std::sync::Arc<Mutex<std::sync::mpsc::Receiver<DecodedVideoFrame>>>;

        /// run を drive するテスト用の束
        struct RunningPipeline {
            /// run のタスク
            handle: tokio::task::JoinHandle<Result<()>>,
            /// graceful shutdown の制御
            shutdown: tokio_utils::ShutdownController,
            /// デコード済み音声フレームの受信器
            audio_rx: SharedAudioReceiver,
            /// デコード済み映像フレームの受信器
            frame_rx: SharedVideoReceiver,
            /// 再生側の終了通知の送信側
            ///
            /// この sender を drop すると run の `player_stop` が成立して pipeline が
            /// 終了するため、テストが終わるまで保持する。
            _player_stop: tokio::sync::oneshot::Sender<()>,
        }

        impl RunningPipeline {
            /// テスト用サーバーのアドレスへ接続する run を起動する
            fn start(addr: SocketAddr) -> Self {
                Self::start_with_config(test_audio_config(addr))
            }

            /// 指定した設定で run を起動する
            ///
            /// `--subscribe-tracks` や RENDEZVOUS_TIMEOUT のように、CLI のフラグで変わる
            /// 設定をテストから有効にするために使う。
            fn start_with_config(config: Config) -> Self {
                let (frame_tx, frame_rx) = std::sync::mpsc::channel();
                let (audio_tx, audio_rx) = test_audio_channel();
                let (player_stop_tx, player_stop_rx) = tokio::sync::oneshot::channel();
                let shutdown = tokio_utils::ShutdownController::new();
                let shutdown_monitor = shutdown.subscribe();
                let task_monitor = tokio_metrics::TaskMonitor::new();
                let handle = tokio::spawn(async move {
                    run(
                        config,
                        PipelineIo {
                            frame_tx,
                            audio_tx,
                            display_backlog: std::sync::Arc::new(
                                std::sync::atomic::AtomicI64::new(0),
                            ),
                            target_latency_ms: std::sync::Arc::new(
                                std::sync::atomic::AtomicI64::new(-1),
                            ),
                            video_subscribed: std::sync::Arc::new(
                                std::sync::atomic::AtomicBool::new(true),
                            ),
                            player_stop: player_stop_rx,
                        },
                        task_monitor,
                        shutdown_monitor,
                    )
                    .await
                });
                Self {
                    handle,
                    shutdown,
                    audio_rx: std::sync::Arc::new(Mutex::new(audio_rx)),
                    frame_rx: std::sync::Arc::new(Mutex::new(frame_rx)),
                    _player_stop: player_stop_tx,
                }
            }

            /// デコード済み音声フレームを 1 つ待つ (上限付き)
            async fn next_audio(&self) -> DecodedAudioFrame {
                let audio_rx = std::sync::Arc::clone(&self.audio_rx);
                tokio::task::spawn_blocking(move || {
                    audio_rx
                        .lock()
                        .expect("音声フレームの受信器ロックが poison されていないこと")
                        .recv_timeout(EVENT_WAIT_TIMEOUT)
                        .expect("上限時間内にデコード済み音声フレームが届くこと")
                })
                .await
                .expect("音声フレーム待ちの blocking タスクが panic しないこと")
            }

            /// デコード済み映像フレームを 1 つ待つ (上限付き)
            async fn next_video(&self) -> DecodedVideoFrame {
                let frame_rx = std::sync::Arc::clone(&self.frame_rx);
                tokio::task::spawn_blocking(move || {
                    frame_rx
                        .lock()
                        .expect("映像フレームの受信器ロックが poison されていないこと")
                        .recv_timeout(EVENT_WAIT_TIMEOUT)
                        .expect("上限時間内にデコード済み映像フレームが届くこと")
                })
                .await
                .expect("映像フレーム待ちの blocking タスクが panic しないこと")
            }

            /// shutdown を要求し、run の終了を待つ
            async fn finish(self) -> Result<()> {
                tokio::time::timeout(FINISH_TIMEOUT, self.shutdown.shutdown())
                    .await
                    .expect("上限時間内に graceful shutdown が完了すること");
                tokio::time::timeout(FINISH_TIMEOUT, self.handle)
                    .await
                    .expect("上限時間内に run が終了すること")
                    .expect("run のタスクが panic しないこと")
            }
        }

        /// 残っている音声フレームをすべて取り出す
        ///
        /// run の終了後は audio チャネルの送信側が drop されるため、これ以上フレームが
        /// 届かないことを `try_recv` で確定できる。
        fn drain_audio(audio_rx: &SharedAudioReceiver) -> Vec<DecodedAudioFrame> {
            let audio_rx = audio_rx
                .lock()
                .expect("音声フレームの受信器ロックが poison されていないこと");
            let mut frames = Vec::new();
            while let Ok(frame) = audio_rx.try_recv() {
                frames.push(frame);
            }
            frames
        }

        /// `receive_catalog` が fill fetch stream の独立カタログと delta を適用すること
        ///
        /// fill fetch stream は購読より前に publish された独立カタログを運び
        /// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))、同じ Group の Object ID 1
        /// 以降は MSF の delta update である (draft-ietf-moq-msf-02 §5 (Catalog))。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn receive_catalog_applies_the_fill_fetch_catalog_and_delta() {
            run_with_timeout(async {
                let (mut peer, mut client, mut acceptor) = connect_pair().await;
                let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
                let data_plane = client.data_plane();
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    subscribed.request_id,
                    &[
                        (
                            Location {
                                group_id: 100,
                                object_id: 0,
                            },
                            audio_catalog_json(),
                        ),
                        (
                            Location {
                                group_id: 100,
                                object_id: 1,
                            },
                            catalog_delta_json("slides"),
                        ),
                    ],
                )
                .await;

                let resolution = tokio::time::timeout(
                    CATALOG_TIMEOUT + Duration::from_secs(2),
                    receive_catalog(
                        &mut acceptor,
                        &data_plane,
                        subscribed.request_id,
                        subscribed.track_alias,
                        test_track_namespace(),
                        None,
                    ),
                )
                .await
                .expect("上限時間内に catalog を解決すること")
                .expect("fill fetch stream から catalog を取得できること");
                let catalog = resolution
                    .state
                    .catalog()
                    .expect("catalog が適用されていること");
                assert_eq!(
                    track_names(catalog),
                    "audio, slides",
                    "独立カタログと delta の両方を適用すること"
                );
            })
            .await;
        }

        /// `receive_catalog` が購読 (subgroup stream) の独立カタログと delta を適用すること
        ///
        /// fill fetch stream が届かない場合 (publisher が fill に未対応など) は、購読で
        /// 再 publish される独立カタログと delta だけで解決する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn receive_catalog_applies_the_subgroup_catalog_and_delta() {
            run_with_timeout(async {
                let (mut peer, mut client, mut acceptor) = connect_pair().await;
                let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
                let data_plane = client.data_plane();
                send_catalog_subgroup_stream(
                    &mut peer,
                    subscribed.track_alias,
                    &[
                        (
                            Location {
                                group_id: 100,
                                object_id: 0,
                            },
                            audio_catalog_json(),
                        ),
                        (
                            Location {
                                group_id: 100,
                                object_id: 1,
                            },
                            catalog_delta_json("slides"),
                        ),
                    ],
                )
                .await;

                let resolution = tokio::time::timeout(
                    CATALOG_TIMEOUT + Duration::from_secs(2),
                    receive_catalog(
                        &mut acceptor,
                        &data_plane,
                        subscribed.request_id,
                        subscribed.track_alias,
                        test_track_namespace(),
                        None,
                    ),
                )
                .await
                .expect("上限時間内に catalog を解決すること")
                .expect("subgroup stream から catalog を取得できること");
                let catalog = resolution
                    .state
                    .catalog()
                    .expect("catalog が適用されていること");
                assert_eq!(
                    track_names(catalog),
                    "audio, slides",
                    "購読の独立カタログと delta の両方を適用すること"
                );
            })
            .await;
        }

        /// `CATALOG_TIMEOUT` までに catalog が決まらない場合だけ `receive_catalog` が Err になること
        ///
        /// 期限より前に終わらない (短い期限に変える退行を検出する) ことと、期限切れの理由が
        /// エラーに残ることを併せて確認する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn receive_catalog_returns_an_error_when_no_catalog_arrives_before_the_timeout() {
            run_with_timeout(async {
                let (mut peer, mut client, mut acceptor) = connect_pair().await;
                let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
                let data_plane = client.data_plane();
                // peer は data stream を 1 本も開かない。catalog は決まらない
                let started = Instant::now();
                let resolution = tokio::time::timeout(
                    CATALOG_TIMEOUT + Duration::from_secs(2),
                    receive_catalog(
                        &mut acceptor,
                        &data_plane,
                        subscribed.request_id,
                        subscribed.track_alias,
                        test_track_namespace(),
                        None,
                    ),
                )
                .await
                .expect("上限時間内に終了すること");
                let error = match resolution {
                    Ok(_) => panic!("catalog が届かないため Err になること"),
                    Err(error) => error,
                };
                // CATALOG_TIMEOUT は 5 秒固定である。期限を短くする退行を検出できるよう、
                // 定数ではなく期待する値 (5 秒) を直接固定する
                assert!(
                    started.elapsed() >= Duration::from_secs(4),
                    "CATALOG_TIMEOUT (5 秒) まで待ってから Err にすること: elapsed={:?}",
                    started.elapsed()
                );
                // エラー文言は契約として固定する
                assert!(
                    error
                        .to_string()
                        .contains("catalog did not arrive within 5000ms"),
                    "5 秒の期限切れが分かるエラーであること: {error}"
                );
            })
            .await;
        }

        /// `read_catalog_fetch_stream` が request ID 不一致、デコード失敗、RESET を Err にすること
        ///
        /// `receive_catalog` はこれらの Err を警告に変えて購読で届く catalog を待つため、
        /// 関数自身は失敗を Err で返す契約であることを固定する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn read_catalog_fetch_stream_reports_mismatch_decode_failure_and_reset() {
            run_with_timeout(async {
                let (mut peer, mut client, mut acceptor) = connect_pair().await;
                let catalog = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
                // request ID 不一致を作るため、別の購読 (映像) の Request ID を使う
                let video = subscribe_with_peer(
                    &mut client,
                    &mut peer,
                    &SubscribeTarget {
                        namespace: test_track_namespace(),
                        track_name: b"video".to_vec(),
                    },
                    video_subscribe_parameters(None),
                    8,
                    MessageParameters::new(),
                )
                .await;
                let data_plane = client.data_plane();

                // (1) request ID の不一致
                send_fill_fetch_header_only(&mut peer, video.request_id).await;
                let (stream_id, mut stream, buf) =
                    accept_data_stream(&mut acceptor, &data_plane).await;
                let error = read_catalog_fetch_stream(
                    &mut stream,
                    &data_plane,
                    stream_id,
                    &buf,
                    catalog.request_id,
                    None,
                )
                .await
                .expect_err("request ID が一致しない fill は Err になること");
                // エラー文言は契約として固定する
                assert!(
                    error.to_string().contains("unexpected fetch request_id"),
                    "request ID の不一致が分かるエラーであること: {error}"
                );

                // (2) カタログとしてデコードできない payload
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        b"not a catalog".to_vec(),
                    )],
                )
                .await;
                let (stream_id, mut stream, buf) =
                    accept_data_stream(&mut acceptor, &data_plane).await;
                let error = read_catalog_fetch_stream(
                    &mut stream,
                    &data_plane,
                    stream_id,
                    &buf,
                    catalog.request_id,
                    None,
                )
                .await
                .expect_err("カタログでない payload は Err になること");
                assert!(
                    error.to_string().contains("invalid MSF catalog"),
                    "デコード失敗が分かるエラーであること: {error}"
                );

                // (3) FETCH_HEADER の途中での RESET_STREAM
                //
                // stream type を client に読ませてから RESET_STREAM する必要があるため、
                // peer はいったん stream を開いたまま type だけを送り、client が type を
                // 読んだ後に reset する。RESET_STREAM は未配送のデータを破棄しうるため
                // (RFC 9000 §3.2)、type を送った直後に reset すると client からは type の
                // 前の終端に見えうる。
                let mut fill_stream = peer
                    .open_uni_send_stream()
                    .await
                    .expect("fill fetch stream を開けること");
                // FETCH_HEADER の type だけを送る
                // (draft-ietf-moq-transport-23 §11.4.1 (Fetch Header))
                let mut stream_type = Vec::new();
                shiguredo_moqt::varint::encode(
                    shiguredo_moqt::stream::FETCH_HEADER_TYPE,
                    &mut stream_type,
                );
                fill_stream
                    .send(Bytes::from(stream_type))
                    .await
                    .expect("stream type だけを送れること");
                let (stream_id, mut stream, buf) =
                    accept_data_stream(&mut acceptor, &data_plane).await;
                fill_stream
                    .reset(STREAM_CANCELLED, None)
                    .await
                    .expect("FETCH_HEADER の前で RESET_STREAM できること");
                let error = read_catalog_fetch_stream(
                    &mut stream,
                    &data_plane,
                    stream_id,
                    &buf,
                    catalog.request_id,
                    None,
                )
                .await
                .expect_err("FETCH_HEADER の前の RESET_STREAM は Err になること");
                assert!(
                    error
                        .to_string()
                        .contains("stream closed before fetch header"),
                    "RESET_STREAM による途中断端が分かるエラーであること: {error}"
                );
            })
            .await;
        }

        /// fill fetch stream が失敗しても `receive_catalog` が購読の catalog を待つこと
        ///
        /// request ID 不一致、デコード失敗、RESET をすべて先に送り、catalog を送らずに
        /// `receive_catalog` を呼ぶ。どれも購読の失敗ではないため、`receive_catalog` は警告に
        /// 留めて購読で届く catalog を待ち続け、CATALOG_TIMEOUT で期限切れの Err を返す。
        /// 失敗を Err に伝播させる退行は期限より前に別のエラーで返るため、待ち時間と
        /// エラー文言で検出できる。その後に購読側の catalog を送り、同じ購読で解決できる
        /// ことまで確認する。
        ///
        /// 内部エラー文字列は、警告ログと原因の切り分けのための契約として固定する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn receive_catalog_continues_after_a_failed_fill_fetch_stream() {
            run_with_timeout(async {
                let (mut peer, mut client, mut acceptor) = connect_pair().await;
                let catalog = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
                // request ID 不一致の相手として使う別購読
                let video = subscribe_with_peer(
                    &mut client,
                    &mut peer,
                    &SubscribeTarget {
                        namespace: test_track_namespace(),
                        track_name: b"video".to_vec(),
                    },
                    video_subscribe_parameters(None),
                    8,
                    MessageParameters::new(),
                )
                .await;
                let data_plane = client.data_plane();

                // 1. FETCH_HEADER の Request ID が購読のものと一致しない
                send_fill_fetch_header_only(&mut peer, video.request_id).await;
                // 2. カタログとしてデコードできない payload
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        b"not a catalog".to_vec(),
                    )],
                )
                .await;
                // 3. FETCH_HEADER の途中での RESET_STREAM
                reset_fill_fetch_stream_after_type(&mut peer).await;

                // 3 本の fill fetch stream の失敗をすべて処理したうえで catalog を待ち続け、
                // 期限切れの Err になること。どれかを Err に伝播させると期限より前に返る
                let started = Instant::now();
                let resolution = tokio::time::timeout(
                    CATALOG_TIMEOUT + Duration::from_secs(2),
                    receive_catalog(
                        &mut acceptor,
                        &data_plane,
                        catalog.request_id,
                        catalog.track_alias,
                        test_track_namespace(),
                        None,
                    ),
                )
                .await
                .expect("上限時間内に終了すること");
                let error = match resolution {
                    Ok(_) => panic!("catalog が届かないため Err になること"),
                    Err(error) => error,
                };
                assert!(
                    started.elapsed() >= Duration::from_secs(4),
                    "fill の失敗を Err にせず CATALOG_TIMEOUT (5 秒) まで待つこと: elapsed={:?}",
                    started.elapsed()
                );
                assert!(
                    error
                        .to_string()
                        .contains("catalog did not arrive within 5000ms"),
                    "fill の失敗ではなく期限切れが分かるエラーであること: {error}"
                );

                // 購読側で完全な catalog を届ける。警告に留めた購読は生きたままなので、
                // 同じ client の receive_catalog でもう一度解決できる
                send_catalog_subgroup_stream(
                    &mut peer,
                    catalog.track_alias,
                    &[(
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        audio_catalog_json(),
                    )],
                )
                .await;
                let resolution = tokio::time::timeout(
                    CATALOG_TIMEOUT,
                    receive_catalog(
                        &mut acceptor,
                        &data_plane,
                        catalog.request_id,
                        catalog.track_alias,
                        test_track_namespace(),
                        None,
                    ),
                )
                .await
                .expect("上限時間内に catalog を解決すること")
                .expect("購読側の catalog で解決できること");
                assert_eq!(
                    track_names(resolution.state.catalog().expect("catalog があること")),
                    "audio",
                    "fill の失敗後も購読側の catalog が適用されること"
                );
            })
            .await;
        }

        /// `apply_catalog_object` が MSF の不変条件に反する delta を Err にすること
        ///
        /// 同じ (namespace, name) の track を add する delta は track の一意性 MUST に反する
        /// ため、カタログを変更せず Err を返す (draft-ietf-moq-msf-02 §5.2.3)。
        #[test]
        fn apply_catalog_object_rejects_an_invalid_delta() {
            let mut state = MsfCatalogReceiver::new(test_track_namespace());
            let full = MsfCatalogObject::decode_with_compression(
                Location {
                    group_id: 100,
                    object_id: 0,
                },
                &audio_catalog_json(),
                MsfCompression::None,
            )
            .expect("独立カタログをデコードできること");
            apply_catalog_object(&mut state, &full).expect("独立カタログを適用できること");
            let invalid = MsfCatalogObject::decode_with_compression(
                Location {
                    group_id: 100,
                    object_id: 1,
                },
                &catalog_delta_json("audio"),
                MsfCompression::None,
            )
            .expect("delta をデコードできること");
            let error = apply_catalog_object(&mut state, &invalid)
                .expect_err("同じ track を add する delta は Err になること");
            // エラー文言は契約として固定する
            assert!(
                error.to_string().contains("already exists"),
                "track の重複が分かるエラーであること: {error}"
            );
            assert_eq!(
                track_names(state.catalog().expect("catalog が残っていること")),
                "audio",
                "適用に失敗した delta でカタログを変えないこと"
            );
        }

        /// `read_catalog_subgroup_stream` が catalog alias 以外の subgroup stream を
        /// 読み捨てること
        ///
        /// catalog track 以外の alias の stream は catalog の Object ではない
        /// (`read_catalog_subgroup_stream` の alias 判定)。中身を適用しないことを、別の
        /// track 名を持つ偽カタログと本物のカタログを並べて確認する。
        ///
        /// 2 本の stream の到着順は保証されないため、先に送った偽カタログの stream を client 側で
        /// 受理して読み切ってから本物を送る。これにより、本物の stream が先に処理されて
        /// alias 判定を踏まない経路を排除する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn read_catalog_subgroup_stream_discards_another_alias() {
            run_with_timeout(async {
                let (mut peer, mut client, mut acceptor) = connect_pair().await;
                let catalog = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
                // 別 alias の stream を「登録済みの alias」にするため、映像も購読しておく。
                // 未知 alias の stream は Session が受理しないため、alias の判定だけを
                // 検証できない
                let video = subscribe_with_peer(
                    &mut client,
                    &mut peer,
                    &SubscribeTarget {
                        namespace: test_track_namespace(),
                        track_name: b"video".to_vec(),
                    },
                    video_subscribe_parameters(None),
                    8,
                    MessageParameters::new(),
                )
                .await;
                let data_plane = client.data_plane();
                let spurious_catalog = br#"{"version":"draft-02","tracks":[{"name":"spurious","packaging":"loc","isLive":true}]}"#.to_vec();
                send_catalog_subgroup_stream(
                    &mut peer,
                    video.track_alias,
                    &[(
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        spurious_catalog,
                    )],
                )
                .await;

                // 偽カタログの stream を受理して読み切る。catalog alias ではないため
                // Object を 1 つも返さず、Session は stream の終端を会計できる
                let (stream_id, mut stream, buf) =
                    accept_data_stream(&mut acceptor, &data_plane).await;
                let discarded = read_catalog_subgroup_stream(
                    &mut stream,
                    &data_plane,
                    stream_id,
                    &buf,
                    catalog.track_alias,
                    None,
                )
                .await
                .expect("別 alias の subgroup stream は Err にせず読み捨てること");
                assert!(
                    discarded.is_empty(),
                    "別 alias の subgroup stream から catalog Object を取り出さないこと"
                );

                // 本物の catalog を送り、receive_catalog が解決すること
                send_catalog_subgroup_stream(
                    &mut peer,
                    catalog.track_alias,
                    &[(
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        audio_catalog_json(),
                    )],
                )
                .await;
                let resolution = tokio::time::timeout(
                    CATALOG_TIMEOUT + Duration::from_secs(2),
                    receive_catalog(
                        &mut acceptor,
                        &data_plane,
                        catalog.request_id,
                        catalog.track_alias,
                        test_track_namespace(),
                        None,
                    ),
                )
                .await
                .expect("上限時間内に catalog を解決すること")
                .expect("catalog alias の stream から catalog を取得できること");
                assert_eq!(
                    track_names(resolution.state.catalog().expect("catalog があること")),
                    "audio",
                    "別 alias の subgroup stream は読み捨てること"
                );
            })
            .await;
        }

        /// `resubscribe_tracks` が移行先で catalog / 映像 / 音声を張り直すこと
        ///
        /// 次の 3 点を固定する。
        ///
        /// - catalog は FILL_PARAMETERS 付きで購読する (移行中に更新された完全な catalog を
        ///   fill で受け直すため。draft-ietf-moq-transport-23 §3.4 / §3.5)
        /// - 映像は購読後に SUBSCRIBER_PRIORITY の REQUEST_UPDATE を送り、直近 Group の
        ///   FETCH を発行する (起動時と同じ手順)
        /// - 映像 / 音声の購読に FILL_PARAMETERS は載せず、音声の明示 FETCH は発行しない
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn resubscribe_tracks_establishes_catalog_video_and_audio() {
            run_with_timeout(async {
                let (mut peer, mut client, _acceptor) = connect_pair().await;
                let plan = ResubscribePlan {
                    catalog_namespace: Some(test_track_namespace()),
                    video: Some(SubscribeTarget {
                        namespace: test_track_namespace(),
                        track_name: b"video".to_vec(),
                    }),
                    audio: Some(SubscribeTarget {
                        namespace: test_track_namespace(),
                        track_name: b"audio".to_vec(),
                    }),
                    rendezvous_timeout_ms: 10_000,
                };
                let last_locations = LastReceivedLocations {
                    catalog: None,
                    video: Some(Location {
                        group_id: 5,
                        object_id: 2,
                    }),
                    audio: Some(Location {
                        group_id: 7,
                        object_id: 0,
                    }),
                };
                // SUBSCRIBE_OK の LARGEST_OBJECT を (6, 3) にして、直近 4 Group の FETCH を
                // 発行させる。映像の再開位置は最後に受信した (5, 2)
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(6, 3);
                let (resubscribed, (catalog_request_id, video_fetch_request_id)) = tokio::join!(
                    resubscribe_tracks(&mut client, &plan, &last_locations),
                    async {
                        // catalog 購読: FILL_PARAMETERS 付きで Next Object から
                        let catalog =
                            accept_subscription(&mut peer, 11, MessageParameters::new()).await;
                        assert!(
                            catalog.parameters.fill_parameters().is_some(),
                            "移行先の catalog 購読に FILL_PARAMETERS を載せること"
                        );
                        assert_eq!(
                            rendezvous_timeout_of(&catalog.parameters),
                            Some(10_000),
                            "移行先の catalog 購読にも RENDEZVOUS_TIMEOUT を載せること"
                        );
                        assert_eq!(
                            catalog
                                .parameters
                                .location_filter_typed()
                                .expect("catalog の LOCATION_FILTER を読めること"),
                            Some(LocationFilter::NextObject),
                            "catalog の購読は Next Object から始めること"
                        );

                        // 映像購読: FILL_PARAMETERS なし・最後の位置から Absolute Start
                        let video = accept_subscription(&mut peer, 12, video_ok_parameters).await;
                        // SUBSCRIBE_OK の LARGEST_OBJECT (6, 3) で FETCH を発行させるが、
                        // publisher が Object を publish 済みでない track への FETCH は
                        // Session が INVALID_RANGE で自動拒否する。FETCH を受理させるため、
                        // SUBSCRIBE_OK の直後に publish 済みの Location を記録する
                        peer.note_published_object(video.request_id, 6, 3)
                            .expect("映像の publish 済み Location を記録できること");
                        assert!(
                            video.parameters.fill_parameters().is_none(),
                            "映像の購読に FILL_PARAMETERS を載せないこと"
                        );
                        assert_eq!(
                            rendezvous_timeout_of(&video.parameters),
                            Some(10_000),
                            "移行先の映像購読にも RENDEZVOUS_TIMEOUT を載せること"
                        );
                        assert_eq!(
                            video
                                .parameters
                                .location_filter_typed()
                                .expect("映像の LOCATION_FILTER を読めること"),
                            Some(LocationFilter::AbsoluteStart {
                                start: Location {
                                    group_id: 5,
                                    object_id: 2,
                                },
                            }),
                            "映像の再購読は最後に受信した位置から始めること"
                        );
                        assert_eq!(
                            video.parameters.new_group_request(),
                            Some(0),
                            "映像の購読で新しい Group を要求すること"
                        );

                        // REQUEST_UPDATE (SUBSCRIBER_PRIORITY=192) を request stream で観測する
                        let update = peer
                            .recv_request_stream_message(video.request_id)
                            .await
                            .expect("映像の request stream を読めること");
                        match update {
                            RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) => {
                                assert_ne!(
                                    update.request_id, video.request_id,
                                    "REQUEST_UPDATE は購読とは別の Request ID を消費すること"
                                );
                                assert_eq!(
                                    update.parameters.subscriber_priority(),
                                    Some(192),
                                    "映像の SUBSCRIBER_PRIORITY を 192 に更新すること"
                                );
                            }
                            other => panic!("REQUEST_UPDATE が届くこと: {other:?}"),
                        }

                        // 映像にだけ直近 Group の FETCH が発行される
                        let message = peer
                            .recv_request_start()
                            .await
                            .expect("FETCH の request stream を受理できること");
                        let ControlMessage::Fetch(fetch) = message else {
                            panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                        };
                        assert_eq!(
                            fetch.track_namespace,
                            test_track_namespace(),
                            "FETCH の namespace が映像の購読と同じであること"
                        );
                        assert_eq!(
                            fetch.track_name,
                            b"video".to_vec(),
                            "FETCH の track 名が映像であること (音声の明示 FETCH は無い)"
                        );
                        assert_eq!(
                            fetch
                                .parameters
                                .location_filter_typed()
                                .expect("FETCH の LOCATION_FILTER を読めること"),
                            Some(LocationFilter::AbsoluteRangeWithEnd {
                                start: Location {
                                    group_id: 3,
                                    object_id: 0,
                                },
                                end_group_delta: 3,
                                end_object: 3,
                            }),
                            "Largest Object (6, 3) を含む直近 4 Group を要求すること"
                        );
                        let video_fetch_request_id = fetch.request_id;

                        // 音声購読: FILL_PARAMETERS なし・最後の位置から Absolute Start
                        let audio =
                            accept_subscription(&mut peer, 13, MessageParameters::new()).await;
                        assert!(
                            audio.parameters.fill_parameters().is_none(),
                            "音声の購読に FILL_PARAMETERS を載せないこと"
                        );
                        assert_eq!(
                            rendezvous_timeout_of(&audio.parameters),
                            Some(10_000),
                            "移行先の音声購読にも RENDEZVOUS_TIMEOUT を載せること"
                        );
                        assert_eq!(
                            audio
                                .parameters
                                .location_filter_typed()
                                .expect("音声の LOCATION_FILTER を読めること"),
                            Some(LocationFilter::AbsoluteStart {
                                start: Location {
                                    group_id: 7,
                                    object_id: 0,
                                },
                            }),
                            "音声の再購読は最後に受信した位置から始めること"
                        );
                        (catalog.request_id, video_fetch_request_id)
                    },
                );
                let resubscribed = resubscribed.expect("移行先の購読を張り直せること");
                assert_eq!(
                    resubscribed.catalog.as_ref().map(|sub| sub.track_alias),
                    Some(11),
                    "catalog の購読を張り直すこと"
                );
                assert_eq!(
                    resubscribed.video.as_ref().map(|sub| sub.track_alias),
                    Some(12),
                    "映像の購読を張り直すこと"
                );
                assert_eq!(
                    resubscribed.audio.as_ref().map(|sub| sub.track_alias),
                    Some(13),
                    "音声の購読を張り直すこと"
                );
                assert_eq!(
                    resubscribed.fetch_requests.len(),
                    1,
                    "発行した FETCH は映像の 1 本だけであること (音声の明示 FETCH は無い)"
                );
                assert_eq!(
                    resubscribed
                        .fetch_requests
                        .get(&video_fetch_request_id)
                        .map(|request| request.target.track_name.clone()),
                    Some(b"video".to_vec()),
                    "FETCH の再発行指定が映像を指すこと"
                );
                assert_eq!(
                    resubscribed.fetch_targets.get(&video_fetch_request_id),
                    Some(&FetchTarget::Video),
                    "映像の FETCH 応答の配送先を返すこと"
                );
                assert_eq!(
                    resubscribed.fetch_targets.get(&catalog_request_id),
                    Some(&FetchTarget::Catalog),
                    "catalog 購読の fill fetch stream をカタログとして適用する対応を返すこと"
                );
            })
            .await;
        }

        /// `--subscribe-tracks` で SUBSCRIBE_TRACKS を送り、relay が返す PUBLISH を
        /// PUBLISH_OK で受理すること
        ///
        /// 次の 4 点を固定する。
        ///
        /// - catalog / 映像 / 音声の SUBSCRIBE に RENDEZVOUS_TIMEOUT (0x04) が載る
        /// - SUBSCRIBE_TRACKS には RENDEZVOUS_TIMEOUT を載せない (§3.6.2)
        /// - SUBSCRIBE_TRACKS_ID が一致する PUBLISH に PUBLISH_OK を返す
        /// - 受理した PUBLISH の alias で届く Object を読み捨て、既存の音声購読は継続する
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_accepts_a_publish_for_subscribe_tracks() {
            run_with_timeout(async {
                // run の受理ログを取り逃さないよう、pipeline の起動前に購読する
                let mut run_logs = subscribe_run_logs();
                let mut server = TestPeerServer::start()
                    .await
                    .expect("テスト用サーバーを起動できること");
                let mut config = test_audio_config(server.local_addr());
                config.subscribe_tracks = true;
                // 既定値と区別できる値にして、設定が SUBSCRIBE まで届くことを確かめる
                config.rendezvous_timeout_ms = 12_345;
                let pipeline = RunningPipeline::start_with_config(config);
                let packet = encode_opus_silence(48_000, 1);
                let peer = tokio::spawn(async move {
                    let mut peer = server.accept().await.expect("接続を受理できること");
                    peer.establish().await.expect("SETUP を交換できること");

                    // catalog 購読: RENDEZVOUS_TIMEOUT を載せ、fill fetch stream で
                    // video / audio を含む独立カタログを届ける
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    assert_eq!(
                        rendezvous_timeout_of(&catalog.parameters),
                        Some(12_345),
                        "catalog の SUBSCRIBE に RENDEZVOUS_TIMEOUT を載せること"
                    );
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            video_and_audio_catalog_json(640, 480),
                        )],
                    )
                    .await;

                    // 映像購読: SUBSCRIBE_OK のあとに REQUEST_UPDATE が届く
                    let video = accept_subscription(&mut peer, 8, MessageParameters::new()).await;
                    assert_eq!(
                        rendezvous_timeout_of(&video.parameters),
                        Some(12_345),
                        "映像の SUBSCRIBE に RENDEZVOUS_TIMEOUT を載せること"
                    );
                    let update = peer
                        .recv_request_stream_message(video.request_id)
                        .await
                        .expect("映像の REQUEST_UPDATE を読めること");
                    assert!(
                        matches!(update, RequestStreamRead::Message(_)),
                        "映像の request stream に REQUEST_UPDATE が届くこと: {update:?}"
                    );

                    // 音声購読
                    let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    assert_eq!(
                        rendezvous_timeout_of(&audio.parameters),
                        Some(12_345),
                        "音声の SUBSCRIBE に RENDEZVOUS_TIMEOUT を載せること"
                    );

                    // SUBSCRIBE_TRACKS は catalog / 映像 / 音声のあとに届く
                    let message = peer
                        .recv_request_start()
                        .await
                        .expect("SUBSCRIBE_TRACKS を受理できること");
                    let ControlMessage::SubscribeTracks(tracks) = message else {
                        panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
                    };
                    assert_eq!(
                        tracks.track_namespace,
                        test_track_namespace(),
                        "SUBSCRIBE_TRACKS の prefix が --namespace と同じであること"
                    );
                    assert_eq!(
                        rendezvous_timeout_of(&tracks.parameters),
                        None,
                        "SUBSCRIBE_TRACKS に RENDEZVOUS_TIMEOUT を載せないこと"
                    );
                    peer.send_request_ok(tracks.request_id)
                        .await
                        .expect("SUBSCRIBE_TRACKS_OK を返せること");

                    // relay は SUBSCRIBE_TRACKS_ID に要求の Request ID を載せた PUBLISH を返す
                    let publish_request_id = peer
                        .next_request_id()
                        .expect("PUBLISH の Request ID を採番できること");
                    let mut publish_parameters = MessageParameters::new();
                    publish_parameters.push(MessageParameter {
                        param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                        value: MessageParameterValue::VarInt(tracks.request_id),
                    });
                    peer.send_request_start(ControlMessage::Publish(Publish {
                        request_id: publish_request_id,
                        track_namespace: test_track_namespace(),
                        track_name: b"extra".to_vec(),
                        track_alias: 42,
                        parameters: publish_parameters,
                        track_properties: TrackProperties::new(),
                    }))
                    .await
                    .expect("PUBLISH を送れること");
                    let response = peer
                        .recv_response(publish_request_id)
                        .await
                        .expect("PUBLISH への応答を読めること");
                    assert!(
                        matches!(response, ControlMessage::RequestOk(_)),
                        "PUBLISH が PUBLISH_OK (REQUEST_OK) で受理されること: {response:?}"
                    );

                    // 受理した alias 42 の Object は読み捨てられる。既存の音声購読 (alias 9) は
                    // 継続することを、同じ接続で音声 Object を届けて確かめる
                    send_audio_subgroup_stream(&mut peer, 42, 0, 0, 0, &packet).await;
                    send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;

                    peer.recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること")
                });

                wait_for_log(&mut run_logs, "Accepted PUBLISH for SUBSCRIBE_TRACKS").await;
                let frame = pipeline.next_audio().await;
                assert_eq!(
                    frame.pts_us, 0,
                    "受理した PUBLISH は読み捨て、既存の音声購読は継続すること"
                );
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "届いた音声 Object が 1 つだけであること"
                );
                assert_eq!(
                    peer.await.expect("peer のタスクが panic しないこと"),
                    0,
                    "shutdown は NO_ERROR (0) で接続を閉じること"
                );
            })
            .await;
        }

        /// 起動時に発行した映像 FETCH の応答 stream を読み、cache の Object を配送経路へ
        /// 流すこと
        ///
        /// SUBSCRIBE_OK の Largest Object (1, 0) から直近 4 Group を要求する。relay は
        /// 要求範囲の先頭 (0, 0) を FETCH 応答で返し、moq-sub は購読境界 (1, 0) 以下として
        /// 表示はしないが復号と配送判定まで通す。境界以下として落ちたことが
        /// "Video delivery counters: before_boundary=1" のログで観測できる。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_consumes_a_video_fetch_response_from_the_relay_cache() {
            run_with_timeout(async {
                let mut run_logs = subscribe_run_logs();
                let mut server = TestPeerServer::start()
                    .await
                    .expect("テスト用サーバーを起動できること");
                let pipeline = RunningPipeline::start(server.local_addr());
                let packet = encode_vp8_keyframe(640, 480);
                let peer = tokio::spawn(async move {
                    let mut peer = server.accept().await.expect("接続を受理できること");
                    peer.establish().await.expect("SETUP を交換できること");

                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            video_and_audio_catalog_json(640, 480),
                        )],
                    )
                    .await;

                    // Largest Object を (1, 0) にして直近 4 Group の FETCH を発行させる
                    let mut video_ok_parameters = MessageParameters::new();
                    video_ok_parameters.set_largest_object(1, 0);
                    let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                    // 発行済みの Location を記録しないと Session が FETCH を INVALID_RANGE で
                    // 自動拒否するため、FETCH を受理する前に記録する
                    peer.note_published_object(video.request_id, 1, 0)
                        .expect("映像の publish 済み Location を記録できること");
                    let update = peer
                        .recv_request_stream_message(video.request_id)
                        .await
                        .expect("映像の REQUEST_UPDATE を読めること");
                    assert!(
                        matches!(update, RequestStreamRead::Message(_)),
                        "映像の request stream に REQUEST_UPDATE が届くこと: {update:?}"
                    );

                    let message = peer
                        .recv_request_start()
                        .await
                        .expect("映像の FETCH を受理できること");
                    let ControlMessage::Fetch(fetch) = message else {
                        panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                    };
                    assert_eq!(
                        fetch
                            .parameters
                            .location_filter_typed()
                            .expect("FETCH の LOCATION_FILTER を読めること"),
                        Some(LocationFilter::AbsoluteRangeWithEnd {
                            start: Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            end_group_delta: 1,
                            end_object: 0,
                        }),
                        "Largest Object (1, 0) を含む直近 4 Group を要求すること"
                    );
                    peer.send_fetch_ok_with_parameters(
                        fetch.request_id,
                        MessageParameters::new(),
                        TrackProperties::new(),
                    )
                    .await
                    .expect("FETCH_OK を返せること");
                    // cache から取得した Group 0 のキーフレームを FETCH 応答で返す
                    send_video_fetch_stream(
                        &mut peer,
                        fetch.request_id,
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        0,
                        &packet,
                    )
                    .await;

                    let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    assert_eq!(
                        audio.track_name,
                        b"audio".to_vec(),
                        "音声の購読が FETCH の後も確立すること"
                    );
                    peer.recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること")
                });

                // FETCH 応答の Object が復号と配送判定まで届いたことを、購読境界以下として
                // 落ちた累計のログで観測する
                wait_for_log(&mut run_logs, "Video delivery counters: before_boundary=1").await;
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "音声 Object は届いていないこと"
                );
                assert_eq!(
                    peer.await.expect("peer のタスクが panic しないこと"),
                    0,
                    "shutdown は NO_ERROR (0) で接続を閉じること"
                );
            })
            .await;
        }

        /// object モードの映像を受信し、Subgroup の到着順が入れ替わっても復号できること
        ///
        /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping): object モードの
        /// publisher は 1 Object を 1 Subgroup に載せる。Group 内の Subgroup は到着順が
        /// 保証されないため、delta (Object 1) をキーフレーム (Object 0) より先に届け、
        /// 並べ替えて同じ復号器で 2 フレームを復号できることを確認する。catalog の
        /// `packagingMetadata` が `streamMapping=object` を示すため、subscriber は
        /// Group モードではなく object モードとして受信する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_decodes_object_mode_video_with_reordered_subgroups() {
            run_with_timeout(async {
                let mut server = TestPeerServer::start()
                    .await
                    .expect("テスト用サーバーを起動できること");
                let pipeline = RunningPipeline::start(server.local_addr());
                let (keyframe, inter) =
                    super::video_delivery_boundary_tests::encode_vp8_frames();
                let peer = tokio::spawn(async move {
                    let mut peer = server
                        .accept()
                        .await
                        .expect("client の接続を受理できること");
                    peer.establish().await.expect("SETUP を交換できること");

                    // object モードの映像 track だけを持つカタログを fill fetch stream で届ける
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    let catalog_json =
                        br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30,"packagingMetadata":"streamMapping=object"}]}"#
                            .to_vec();
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            catalog_json,
                        )],
                    )
                    .await;

                    let video = accept_subscription(&mut peer, 8, MessageParameters::new()).await;
                    assert_eq!(
                        video.track_name,
                        b"video".to_vec(),
                        "catalog の映像 track を購読すること"
                    );
                    // REQUEST_UPDATE は応答不要である。読んでから Object を送る
                    let update = peer
                        .recv_request_stream_message(video.request_id)
                        .await
                        .expect("映像の REQUEST_UPDATE を読めること");
                    assert!(
                        matches!(update, RequestStreamRead::Message(_)),
                        "映像の request stream に REQUEST_UPDATE が届くこと: {update:?}"
                    );

                    // Group 内の Subgroup を到着順を逆にして送る。delta (Object 1) が先、
                    // キーフレーム (Object 0) が後である
                    send_video_object_subgroup_stream(
                        &mut peer,
                        8,
                        4,
                        1,
                        90_000,
                        false,
                        &inter,
                    )
                    .await;
                    send_video_object_subgroup_stream(
                        &mut peer,
                        8,
                        4,
                        0,
                        0,
                        true,
                        &keyframe,
                    )
                    .await;
                    peer.recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること")
                });

                // 並べ替えの結果、キーフレーム → delta の順に 2 フレームが復号されること
                let first = pipeline.next_video().await;
                assert_eq!(
                    first.timestamp_us,
                    Some(0),
                    "先に復号されるのはキーフレーム (Object 0) であること"
                );
                let second = pipeline.next_video().await;
                assert_eq!(
                    second.timestamp_us,
                    Some(1_000_000),
                    "遅れて届いたキーフレームの後に delta (Object 1) を復号すること"
                );
                pipeline.finish().await.expect("run が正常終了すること");
                assert_eq!(
                    peer.await.expect("peer のタスクが panic しないこと"),
                    0,
                    "shutdown は NO_ERROR (0) で接続を閉じること"
                );
            })
            .await;
        }

        /// `run` が catalog 取得から購読確立、shutdown までを完了すること
        ///
        /// 音声 1 Object の受信経路は既存のテスト用 Opus データ (無音 20 ms フレーム) で
        /// 確認する。shutdown では GOAWAY を送った後に NO_ERROR (0) で接続を閉じる。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_completes_from_catalog_to_shutdown_with_an_audio_object() {
            run_with_timeout(async {
                let mut server = TestPeerServer::start()
                    .await
                    .expect("テスト用サーバーを起動できること");
                let pipeline = RunningPipeline::start(server.local_addr());
                let packet = encode_opus_silence(48_000, 1);
                let peer = tokio::spawn(async move {
                    let mut peer = server
                        .accept()
                        .await
                        .expect("client の接続を受理できること");
                    peer.establish().await.expect("SETUP を交換できること");
                    // catalog を購読させ、fill fetch stream で完全なカタログを届ける
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            audio_catalog_json(),
                        )],
                    )
                    .await;
                    // 音声を購読させ、音声 Object を 1 つ届ける
                    let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                    peer.recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること")
                });
                let frame = pipeline.next_audio().await;
                assert_eq!(
                    frame.pts_us, 0,
                    "音声 Object の TIMESTAMP がフレームの PTS になること"
                );
                assert_eq!(
                    frame.sample_rate, 48_000,
                    "catalog のサンプルレートで復号すること"
                );
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "届いた音声 Object が 1 つだけであること"
                );
                assert_eq!(
                    peer.await.expect("peer のタスクが panic しないこと"),
                    0,
                    "shutdown は NO_ERROR (0) で接続を閉じること"
                );
            })
            .await;
        }

        /// GOAWAY による session 移行の前後で音声が欠落せず、同じ Object が二重に流れないこと
        ///
        /// 旧 session が最後に配送した位置を、移行先の音声購読が Location Filter の
        /// Absolute Start にして取り直す (draft-ietf-moq-transport-23 §3.3.1 / §9.19.9)。
        /// 同じ位置の Object は `AudioDeliveryOrder` が重複として捨て、その次の Object が
        /// live として続く。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_migrates_the_audio_session_without_gaps_or_duplicates() {
            run_with_timeout(async {
                let mut server1 = TestPeerServer::start()
                    .await
                    .expect("移行元のサーバーを起動できること");
                let mut server2 = TestPeerServer::start()
                    .await
                    .expect("移行先のサーバーを起動できること");
                let peer2_uri = new_session_uri(server2.local_addr());
                let pipeline = RunningPipeline::start(server1.local_addr());
                // 移行を始める指示 (旧 session の音声をテストが観測してから送る)
                let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
                // 移行先の peer をテストの終了まで保持する指示
                let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

                let peer2 = tokio::spawn(async move {
                    let mut peer = server2
                        .accept()
                        .await
                        .expect("移行先の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行先で SETUP を交換できること");
                    let packet = encode_opus_silence(48_000, 1);
                    // catalog は FILL_PARAMETERS 付きで張り直される
                    let catalog =
                        accept_subscription(&mut peer, 21, MessageParameters::new()).await;
                    assert!(
                        catalog.parameters.fill_parameters().is_some(),
                        "移行先の catalog 購読に FILL_PARAMETERS が載ること"
                    );
                    // 音声は旧 session の最後の位置から再購読される
                    let audio = accept_subscription(&mut peer, 22, MessageParameters::new()).await;
                    assert_eq!(
                        audio
                            .parameters
                            .location_filter_typed()
                            .expect("音声の LOCATION_FILTER を読めること"),
                        Some(LocationFilter::AbsoluteStart {
                            start: Location {
                                group_id: 0,
                                object_id: 0,
                            },
                        }),
                        "音声の再購読は最後に受信した位置から始めること"
                    );
                    // 移行中に取りこぼした同じ Object と、その次の live の Object を送る
                    send_audio_subgroup_stream(&mut peer, 22, 0, 0, 0, &packet).await;
                    send_audio_subgroup_stream(&mut peer, 22, 1, 0, 960, &packet).await;
                    release_rx.await.expect("テストから終了指示が届くこと");
                });

                let peer1 = tokio::spawn(async move {
                    let mut peer = server1
                        .accept()
                        .await
                        .expect("移行元の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行元で SETUP を交換できること");
                    let packet = encode_opus_silence(48_000, 1);
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            audio_catalog_json(),
                        )],
                    )
                    .await;
                    let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                    proceed_rx
                        .await
                        .expect("テストから GOAWAY の指示が届くこと");
                    peer.send_goaway(peer2_uri, 5000)
                        .await
                        .expect("移行先を指す GOAWAY を送れること");
                    peer.recv_close_code()
                        .await
                        .expect("旧 session の終了コードを観測できること")
                });

                let first = pipeline.next_audio().await;
                assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
                proceed_tx.send(()).expect("GOAWAY を指示できること");
                let migrated = pipeline.next_audio().await;
                assert_eq!(
                    migrated.pts_us, 20_000,
                    "移行中に取りこぼした音声の次の live の音声が続くこと"
                );
                // 旧 session の close は run の移行後処理が行うため、shutdown で打ち切られる前に
                // 待つ。待ってから shutdown することで「旧 session が NO_ERROR で閉じる」ことと
                // 「移行先の音声が届く」ことを競合なく確認できる
                assert_eq!(
                    tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                        .await
                        .expect("旧 session の close が上限時間内に完了すること")
                        .expect("peer1 のタスクが panic しないこと"),
                    0,
                    "旧 session は NO_ERROR (0) で閉じること"
                );
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "同じ Object が二重に流れないこと"
                );
                release_tx.send(()).expect("peer2 を終了できること");
                peer2.await.expect("peer2 のタスクが panic しないこと");
            })
            .await;
        }

        /// request stream 単位の再発行の前後で音声が連続すること
        ///
        /// request stream 上の GOAWAY を受けた moq-sub は、旧購読に STOP_SENDING を送ってから
        /// 同じ session に再購読する (`reissue_request`。draft-ietf-moq-transport-23 §9.2 /
        /// §6.4.2.3)。再購読は最後に受信した位置から始まり、同じ Object は重複として捨てられ、
        /// 次の Object が続く。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_reissues_the_audio_request_stream_without_gaps() {
            run_with_timeout(async {
                let mut server = TestPeerServer::start()
                    .await
                    .expect("テスト用サーバーを起動できること");
                let pipeline = RunningPipeline::start(server.local_addr());
                let packet = encode_opus_silence(48_000, 1);
                let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
                let peer = tokio::spawn(async move {
                    let mut peer = server
                        .accept()
                        .await
                        .expect("client の接続を受理できること");
                    peer.establish().await.expect("SETUP を交換できること");
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            audio_catalog_json(),
                        )],
                    )
                    .await;
                    let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                    proceed_rx.await.expect("テストから再発行の指示が届くこと");
                    // 音声の request stream に GOAWAY を送り、request 単位移行を起こす
                    peer.send_goaway_on_request_stream(audio.request_id, Vec::new(), 5000)
                        .await
                        .expect("request stream に GOAWAY を送れること");
                    // 旧購読は STOP_SENDING で終端される
                    let ended = tokio::time::timeout(
                        EVENT_WAIT_TIMEOUT,
                        peer.recv_request_stream_message(audio.request_id),
                    )
                    .await
                    .expect("旧音声 request stream が上限時間内に終端されること");
                    match ended {
                        Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset {
                            error_code,
                            ..
                        })) => {
                            assert_eq!(
                                error_code,
                                Some(STREAM_CANCELLED),
                                "STOP_SENDING は CANCELLED で終端すること"
                            );
                        }
                        Ok(other) => {
                            panic!("旧音声 request stream が RESET で終端されること: {other:?}")
                        }
                        Err(error) => {
                            panic!("旧音声 request stream を読めること: {error}")
                        }
                    }
                    // 同じ session に最後の位置から再購読される
                    let reissued =
                        accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    assert!(
                        reissued.parameters.fill_parameters().is_none(),
                        "音声の再購読に FILL_PARAMETERS を載せないこと"
                    );
                    assert_eq!(
                        reissued
                            .parameters
                            .location_filter_typed()
                            .expect("音声の LOCATION_FILTER を読めること"),
                        Some(LocationFilter::AbsoluteStart {
                            start: Location {
                                group_id: 0,
                                object_id: 0,
                            },
                        }),
                        "音声の再購読は最後に受信した位置から始めること"
                    );
                    // 境界の位置の Object と、その次の Object を送る
                    send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                    send_audio_subgroup_stream(&mut peer, 9, 1, 0, 960, &packet).await;
                    peer.recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること")
                });
                let first = pipeline.next_audio().await;
                assert_eq!(first.pts_us, 0, "再発行前の音声が届くこと");
                proceed_tx.send(()).expect("再発行を指示できること");
                let reissued = pipeline.next_audio().await;
                assert_eq!(
                    reissued.pts_us, 20_000,
                    "再発行の境界の次の音声が続くこと (同じ Object は二重に流れない)"
                );
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "同じ Object が二重に流れないこと"
                );
                assert_eq!(
                    peer.await.expect("peer のタスクが panic しないこと"),
                    0,
                    "shutdown は NO_ERROR (0) で接続を閉じること"
                );
            })
            .await;
        }

        /// FETCH の request stream GOAWAY で同じ FETCH が移行先の session に再発行されること
        ///
        /// request 単位の移行先が別 URL の場合、moq-sub は専用の side session を確立し、
        /// 元の FETCH と同じ namespace / track name / メッセージパラメータで発行し直す
        /// (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "re-issue that specific request on a
        /// session at the specified URI")。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_reissues_a_fetch_on_the_migration_side_session() {
            run_with_timeout(async {
                let mut server1 = TestPeerServer::start()
                    .await
                    .expect("移行元のサーバーを起動できること");
                let mut server2 = TestPeerServer::start()
                    .await
                    .expect("移行先のサーバーを起動できること");
                let peer2_uri = new_session_uri(server2.local_addr());
                let pipeline = RunningPipeline::start(server1.local_addr());
                let (old_stream_ended_tx, old_stream_ended_rx) =
                    tokio::sync::oneshot::channel::<()>();

                let peer2 = tokio::spawn(async move {
                    let mut peer = server2
                        .accept()
                        .await
                        .expect("移行先の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行先で SETUP を交換できること");
                    peer.recv_request_start()
                        .await
                        .expect("移行先で FETCH を受理できること")
                });
                let peer1 = tokio::spawn(async move {
                    let mut peer = server1
                        .accept()
                        .await
                        .expect("移行元の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行元で SETUP を交換できること");
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            video_and_audio_catalog_json(640, 480),
                        )],
                    )
                    .await;
                    // SUBSCRIBE_OK の LARGEST_OBJECT で映像の FETCH を発行させる
                    let mut video_ok_parameters = MessageParameters::new();
                    video_ok_parameters.set_largest_object(2, 0);
                    let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                    // publisher が Object を publish 済みでない track への FETCH は
                    // INVALID_RANGE で拒否されるため、FETCH を受理させる前に publish 済みの
                    // Location を記録する
                    peer.note_published_object(video.request_id, 2, 0)
                        .expect("映像の publish 済み Location を記録できること");
                    // 映像の REQUEST_UPDATE を読み捨てたあと、FETCH を受理する
                    let _update = peer
                        .recv_request_stream_message(video.request_id)
                        .await
                        .expect("映像の REQUEST_UPDATE を読めること");
                    let message = peer
                        .recv_request_start()
                        .await
                        .expect("映像の FETCH を受理できること");
                    let ControlMessage::Fetch(fetch) = message else {
                        panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                    };
                    let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    // FETCH の request stream に別 URL を指す GOAWAY を送る
                    peer.send_goaway_on_request_stream(fetch.request_id, peer2_uri, 5000)
                        .await
                        .expect("FETCH の request stream に GOAWAY を送れること");
                    // 移行に成功すると main ループが旧 FETCH request stream を
                    // STOP_SENDING で終端する (stop_fetch_request_stream)
                    let ended = tokio::time::timeout(
                        EVENT_WAIT_TIMEOUT,
                        peer.recv_request_stream_message(fetch.request_id),
                    )
                    .await
                    .expect("旧 FETCH request stream が上限時間内に終端されること");
                    match ended {
                        Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset {
                            error_code,
                            ..
                        })) => {
                            assert_eq!(
                                error_code,
                                Some(STREAM_CANCELLED),
                                "旧 request stream は CANCELLED で終端されること"
                            );
                        }
                        Ok(other) => {
                            panic!("旧 FETCH request stream が RESET で終端されること: {other:?}")
                        }
                        Err(error) => panic!("旧 FETCH request stream を読めること: {error}"),
                    }
                    old_stream_ended_tx
                        .send(())
                        .expect("旧 FETCH request stream の終端をテストへ通知できること");
                    let code = peer
                        .recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること");
                    (ControlMessage::Fetch(fetch), code)
                });

                // 移行先の side session が FETCH を受理するまで待つ
                let migrated = tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer2)
                    .await
                    .expect("上限時間内に移行先の session を確立できること")
                    .expect("peer2 のタスクが panic しないこと");
                // 移行元が旧 request stream の終端を観測してから shutdown する。移行の成功と
                // 旧 request stream の終端は main ループの中で前後し得るため、先に shutdown すると
                // 旧 request stream が RESET ではなく接続の終了 (CONNECTION_CLOSE) で閉じ、
                // 移行元が終端の種類を観測できない
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, old_stream_ended_rx)
                    .await
                    .expect("移行元が旧 FETCH request stream の終端を上限時間内に観測すること")
                    .expect("移行元のタスクが旧 FETCH request stream の終端を通知すること");
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "音声 Object は届いていないこと"
                );
                let (original, code) = peer1.await.expect("peer1 のタスクが panic しないこと");
                assert_eq!(code, 0, "shutdown は NO_ERROR (0) で接続を閉じること");
                let ControlMessage::Fetch(original) = original else {
                    panic!("移行元でも FETCH が受理されていること");
                };
                let ControlMessage::Fetch(migrated) = migrated else {
                    panic!("移行先でも FETCH が受理されていること");
                };
                assert_eq!(
                    migrated.track_namespace, original.track_namespace,
                    "移行先の FETCH が同じ namespace を指すこと"
                );
                assert_eq!(
                    migrated.track_name, original.track_name,
                    "移行先の FETCH が同じ track name を指すこと"
                );
                assert_eq!(
                    migrated.parameters, original.parameters,
                    "移行先の FETCH が同じメッセージパラメータ (要求 range) を持つこと"
                );
            })
            .await;
        }

        /// FETCH の移行に失敗した場合は警告して購読を続け、main ループを終了しないこと
        ///
        /// 移行先が MOQT の ALPN を広告しないため接続できない場合を再現する。FETCH は
        /// 欠落した Group を補う補助であり、移行の失敗で live の購読を止めない。移行失敗の
        /// 観測には、警告ログ (文言は run の契約として固定する)、旧 FETCH の RESET 終端、
        /// その後に届く音声 Object の受信を使う。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_continues_the_subscription_after_a_failed_fetch_migration() {
            run_with_timeout(async {
                // 警告ログを待つため、pipeline の起動前に購読を設定する
                let mut run_logs = subscribe_run_logs();
                let mut server = TestPeerServer::start()
                    .await
                    .expect("移行元のサーバーを起動できること");
                // ALPN を広告しないサーバーは client のハンドシェイクを失敗させる。
                // 接続を受理する必要はない (server の background driver がハンドシェイクを
                // 進め、client 側の ALPN 検証が失敗する)。accept を待つと ALPN 不一致が
                // server の accept エラーとして返らずテストが止まるため、待たない
                let failing_server = TestPeerServer::start_with_alpn(&[])
                    .await
                    .expect("ALPN を広告しないサーバーを起動できること");
                let failing_uri = new_session_uri(failing_server.local_addr());
                let pipeline = RunningPipeline::start(server.local_addr());
                let packet = encode_opus_silence(48_000, 1);
                let peer = tokio::spawn(async move {
                    let mut peer = server.accept().await.expect("移行元の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行元で SETUP を交換できること");
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            video_and_audio_catalog_json(640, 480),
                        )],
                    )
                    .await;
                    let mut video_ok_parameters = MessageParameters::new();
                    video_ok_parameters.set_largest_object(2, 0);
                    let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                    // publisher が Object を publish 済みでない track への FETCH は
                    // INVALID_RANGE で拒否されるため、FETCH を受理させる前に publish 済みの
                    // Location を記録する
                    peer.note_published_object(video.request_id, 2, 0)
                        .expect("映像の publish 済み Location を記録できること");
                    let _update = peer
                        .recv_request_stream_message(video.request_id)
                        .await
                        .expect("映像の REQUEST_UPDATE を読めること");
                    let message = peer
                        .recv_request_start()
                        .await
                        .expect("映像の FETCH を受理できること");
                    let ControlMessage::Fetch(fetch) = message else {
                        panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                    };
                    let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    // 移行先は接続できない。期限切れを短くして失敗を確定させる
                    peer.send_goaway_on_request_stream(fetch.request_id, failing_uri, 500)
                        .await
                        .expect("FETCH の request stream に GOAWAY を送れること");
                    let ended = tokio::time::timeout(
                        EVENT_WAIT_TIMEOUT,
                        peer.recv_request_stream_message(fetch.request_id),
                    )
                    .await
                    .expect("FETCH の移行失敗後に旧 request stream が終端されること");
                    match ended {
                        Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset {
                            error_code,
                            ..
                        })) => {
                            assert_eq!(
                                error_code,
                                Some(STREAM_CANCELLED),
                                "旧 request stream は CANCELLED で終端されること"
                            );
                        }
                        Ok(other) => {
                            panic!("旧 FETCH request stream が RESET で終端されること: {other:?}")
                        }
                        Err(error) => panic!("旧 FETCH request stream を読めること: {error}"),
                    }
                    // 購読は続くため、音声 Object を届けて受信できる
                    send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                    peer.recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること")
                });

                // FETCH の移行失敗は警告ログで観測できる。警告文言は run の内部状態の
                // 契約として固定する
                wait_for_log(&mut run_logs, "Failed to migrate the FETCH request").await;
                let frame = pipeline.next_audio().await;
                assert_eq!(
                    frame.pts_us, 0,
                    "FETCH の移行に失敗しても音声の購読が続くこと"
                );
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "届いた音声 Object が 1 つだけであること"
                );
                assert_eq!(
                    peer.await.expect("peer のタスクが panic しないこと"),
                    0,
                    "shutdown は NO_ERROR (0) で接続を閉じること"
                );
            })
            .await;
        }

        /// 別 URL の side session へ音声の request を移行した後、音声 Object が音声チャネルへ
        /// 1 度だけ流れること
        ///
        /// request stream 単位の移行では、移行先の side session が音声だけを購読し直し
        /// (draft-ietf-moq-transport-23 §9.2)、`AudioDeliveryOrder` が境界の位置の Object
        /// (再送) を重複として捨てる。再送と次の Object は同じ subgroup stream に載せ、
        /// Object の到着順に依存せず重複判定を検証する。メイン session は shutdown まで
        /// 維持され、NO_ERROR (0) で閉じる。
        ///
        /// このテストが観測するのは、side session の音声だけが音声チャネルへ 1 度ずつ届くことと、
        /// メイン session が shutdown で NO_ERROR (0) で閉じることである。メイン session の
        /// 受信継続そのものは別の test (session 移行) が観測する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_migrates_the_audio_request_to_a_side_session_without_duplicates() {
            run_with_timeout(async {
                let mut server1 = TestPeerServer::start()
                    .await
                    .expect("移行元のサーバーを起動できること");
                let mut server2 = TestPeerServer::start()
                    .await
                    .expect("移行先のサーバーを起動できること");
                let peer2_uri = new_session_uri(server2.local_addr());
                let pipeline = RunningPipeline::start(server1.local_addr());
                let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
                let (old_stream_ended_tx, old_stream_ended_rx) =
                    tokio::sync::oneshot::channel::<()>();

                let peer2 = tokio::spawn(async move {
                    let mut peer = server2
                        .accept()
                        .await
                        .expect("移行先の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行先で SETUP を交換できること");
                    let packet = encode_opus_silence(48_000, 1);
                    // 音声の購読だけが移行する
                    let audio = accept_subscription(&mut peer, 29, MessageParameters::new()).await;
                    assert!(
                        audio.parameters.fill_parameters().is_none(),
                        "音声の再購読に FILL_PARAMETERS を載せないこと"
                    );
                    assert_eq!(
                        audio
                            .parameters
                            .location_filter_typed()
                            .expect("音声の LOCATION_FILTER を読めること"),
                        Some(LocationFilter::AbsoluteStart {
                            start: Location {
                                group_id: 0,
                                object_id: 0,
                            },
                        }),
                        "音声の再購読は最後に受信した位置から始めること"
                    );
                    // 境界の位置の Object (0,0) の再送と、その次の Object (0,1) を 1 本の
                    // subgroup stream に載せる。Object の到着順を固定し、重複判定を
                    // 無効化する退行 (再送が音声チャネルへ流れる) を確実に検出するためである
                    send_audio_subgroup_objects(
                        &mut peer,
                        29,
                        0,
                        &[(0, 0, packet.clone()), (1, 960, packet)],
                    )
                    .await;
                    release_rx.await.expect("テストから終了指示が届くこと");
                });

                let peer1 = tokio::spawn(async move {
                    let mut peer = server1
                        .accept()
                        .await
                        .expect("移行元の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行元で SETUP を交換できること");
                    let packet = encode_opus_silence(48_000, 1);
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            audio_catalog_json(),
                        )],
                    )
                    .await;
                    let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                    proceed_rx.await.expect("テストから移行の指示が届くこと");
                    peer.send_goaway_on_request_stream(audio.request_id, peer2_uri, 5000)
                        .await
                        .expect("音声の request stream に GOAWAY を送れること");
                    let ended = tokio::time::timeout(
                        EVENT_WAIT_TIMEOUT,
                        peer.recv_request_stream_message(audio.request_id),
                    )
                    .await
                    .expect("旧音声 request stream が上限時間内に終端されること");
                    match ended {
                        Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset {
                            error_code,
                            ..
                        })) => {
                            assert_eq!(
                                error_code,
                                Some(STREAM_CANCELLED),
                                "旧 request stream は CANCELLED で終端されること"
                            );
                        }
                        Ok(other) => {
                            panic!("旧音声 request stream が RESET で終端されること: {other:?}")
                        }
                        Err(error) => panic!("旧音声 request stream を読めること: {error}"),
                    }
                    old_stream_ended_tx
                        .send(())
                        .expect("旧音声 request stream の終端をテストへ通知できること");
                    peer.recv_close_code()
                        .await
                        .expect("メイン session の終了コードを観測できること")
                });

                let first = pipeline.next_audio().await;
                assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
                proceed_tx.send(()).expect("移行を指示できること");
                let migrated = pipeline.next_audio().await;
                assert_eq!(
                    migrated.pts_us, 20_000,
                    "side session の音声が音声チャネルへ 1 度だけ流れること"
                );
                // 移行元が旧 request stream の終端を観測してから shutdown する。移行の成功と
                // 旧 request stream の終端は main ループの中で前後し得るため、先に shutdown すると
                // 旧 request stream が RESET ではなく接続の終了 (CONNECTION_CLOSE) で閉じ、
                // 移行元が終端の種類を観測できない
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, old_stream_ended_rx)
                    .await
                    .expect("移行元が旧音声 request stream の終端を上限時間内に観測すること")
                    .expect("移行元のタスクが旧音声 request stream の終端を通知すること");
                let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
                pipeline.finish().await.expect("run が正常終了すること");
                assert!(
                    drain_audio(&audio_rx).is_empty(),
                    "同じ Object が二重に流れないこと"
                );
                assert_eq!(
                    peer1.await.expect("peer1 のタスクが panic しないこと"),
                    0,
                    "メイン session は NO_ERROR (0) で閉じること"
                );
                release_tx.send(()).expect("peer2 を終了できること");
                peer2.await.expect("peer2 のタスクが panic しないこと");
            })
            .await;
        }

        /// 移行先の catalog / audio の PUBLISH_DONE (TRACK_ENDED) 後も video の受信が続くこと
        ///
        /// GOAWAY で別サーバーの session へ移行し、移行先が catalog と audio の SUBSCRIBE に
        /// PUBLISH_DONE(TRACK_ENDED) を送る (video には送らない)。PUBLISH_DONE は subscription
        /// 単位の終端であり (draft-ietf-moq-transport-23 §9.9)、catalog / audio の終了だけでは
        /// 全 media track が終了したことにならないため pipeline を終えない。その後も video の
        /// Object が復号されて frame_tx へ届くことを確認する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_continues_video_after_audio_publish_done_on_the_migration_destination() {
            run_with_timeout(async {
                let mut server1 = TestPeerServer::start()
                    .await
                    .expect("移行元のサーバーを起動できること");
                let mut server2 = TestPeerServer::start()
                    .await
                    .expect("移行先のサーバーを起動できること");
                let peer2_uri = new_session_uri(server2.local_addr());
                // audio の永続終了が tick で処理されたことをログで観測し、その後に video の
                // Object を送る。PUBLISH_DONE の処理と video stream の到着順に依存せず、
                // 「PUBLISH_DONE の後も pipeline が生きている」ことを確かめるためである
                let mut run_logs = subscribe_run_logs();
                let (video_tx, video_rx) = tokio::sync::oneshot::channel::<()>();
                let pipeline = RunningPipeline::start(server1.local_addr());
                let keyframe = encode_vp8_keyframe(64, 48);

                let peer2 = tokio::spawn(async move {
                    let mut peer = server2
                        .accept()
                        .await
                        .expect("移行先の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行先で SETUP を交換できること");
                    // 移行先での張り直しは catalog → 映像 → 音声の順である
                    let catalog =
                        accept_subscription(&mut peer, 21, MessageParameters::new()).await;
                    assert!(
                        catalog.parameters.fill_parameters().is_some(),
                        "移行先の catalog 購読に FILL_PARAMETERS が載ること"
                    );
                    // catalog の購読だけを PUBLISH_DONE(TRACK_ENDED) で終端しても
                    // video / audio の購読は止まらない
                    peer.send_publish_done(catalog.request_id, PUBLISH_DONE_TRACK_ENDED, 0)
                        .await
                        .expect("catalog の PUBLISH_DONE を送れること");
                    let _video = accept_subscription(&mut peer, 22, MessageParameters::new()).await;
                    let audio = accept_subscription(&mut peer, 23, MessageParameters::new()).await;
                    // audio の購読だけを PUBLISH_DONE(TRACK_ENDED) で終端する
                    peer.send_publish_done(audio.request_id, PUBLISH_DONE_TRACK_ENDED, 0)
                        .await
                        .expect("audio の PUBLISH_DONE を送れること");
                    // audio の終了が処理されたことをテストがログで観測してから、video の
                    // Object を届ける
                    video_rx
                        .await
                        .expect("テストから映像 Object 送信の指示が届くこと");
                    send_video_subgroup_stream(&mut peer, 22, 0, 0, 0, &keyframe).await;
                    peer.recv_close_code()
                        .await
                        .expect("shutdown の CONNECTION_CLOSE を観測できること")
                });

                let peer1 = tokio::spawn(async move {
                    let mut peer = server1
                        .accept()
                        .await
                        .expect("移行元の接続を受理できること");
                    peer.establish()
                        .await
                        .expect("移行元で SETUP を交換できること");
                    let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                    send_catalog_fill_fetch_stream(
                        &mut peer,
                        catalog.request_id,
                        &[(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            video_and_audio_catalog_json(64, 48),
                        )],
                    )
                    .await;
                    let _video = accept_subscription(&mut peer, 8, MessageParameters::new()).await;
                    let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                    peer.send_goaway(peer2_uri, 5000)
                        .await
                        .expect("移行先を指す GOAWAY を送れること");
                    peer.recv_close_code()
                        .await
                        .expect("旧 session の終了コードを観測できること")
                });

                // audio の永続終了が処理されたことを待つ。ログメッセージは run の内部状態の
                // 契約として固定する
                wait_for_log(
                    &mut run_logs,
                    "Track ended permanently by PUBLISH_DONE: kind=Audio",
                )
                .await;
                video_tx
                    .send(())
                    .expect("映像 Object の送信を指示できること");

                // audio の PUBLISH_DONE の後に届いた video Object が復号されて frame_tx へ
                // 流れること。run が audio の終了だけで止まっていればフレームは届かない
                let frame = pipeline.next_video().await;
                assert_eq!(frame.width, 64, "catalog の解像度で映像が復号されること");
                assert_eq!(frame.height, 48, "catalog の解像度で映像が復号されること");
                assert_eq!(
                    frame.timestamp_us,
                    Some(0),
                    "映像 Object の TIMESTAMP がフレームの PTS になること"
                );
                // 旧 session の close は run の移行後処理が行うため、shutdown で打ち切られる前に
                // 待つ
                assert_eq!(
                    tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                        .await
                        .expect("旧 session の close が上限時間内に完了すること")
                        .expect("peer1 のタスクが panic しないこと"),
                    0,
                    "旧 session は NO_ERROR (0) で閉じること"
                );
                pipeline
                    .finish()
                    .await
                    .expect("catalog / audio の PUBLISH_DONE 後も run が正常終了すること");
                assert_eq!(
                    peer2.await.expect("peer2 のタスクが panic しないこと"),
                    0,
                    "移行先の session は NO_ERROR (0) で閉じること"
                );
            })
            .await;
        }

        /// Session が自動拒否した request を `recv_request_start` が Err として返すこと
        ///
        /// publisher が Object を publish していない track への FETCH は Session が
        /// REQUEST_ERROR (INVALID_RANGE) を積み、`Session::recv_request` 自体は Ok を返す
        /// (自動拒否)。拒否された request は Session が応答を送るため、テスト側が応答しては
        /// ならない。ハーネスは Session の追跡表を見て自動拒否を Err として報告する。
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn recv_request_start_reports_an_automatically_rejected_request() {
            run_with_timeout(async {
                let (mut peer, mut client, _acceptor) = connect_pair().await;
                // publisher 役の subscription を作る。Object は publish しない
                let _video = subscribe_with_peer(
                    &mut client,
                    &mut peer,
                    &SubscribeTarget {
                        namespace: test_track_namespace(),
                        track_name: b"video".to_vec(),
                    },
                    video_subscribe_parameters(None),
                    8,
                    MessageParameters::new(),
                )
                .await;
                client
                    .fetch(
                        test_track_namespace(),
                        b"video".to_vec(),
                        fetch_range_parameters(
                            Location {
                                group_id: 0,
                                object_id: 0,
                            },
                            Location {
                                group_id: 2,
                                object_id: 0,
                            },
                        ),
                    )
                    .await
                    .expect("FETCH を発行できること");
                // エラー文言は契約として固定する
                let error = peer
                    .recv_request_start()
                    .await
                    .expect_err("Session の自動拒否を Err として返すこと");
                assert!(
                    error.to_string().contains("rejected by the session"),
                    "自動拒否が分かるエラーであること: {error}"
                );
            })
            .await;
        }
    }
    mod locmaf_delivery_tests {
        use super::super::*;
        use super::*;
        use crate::locmaf::test_support::{
            SAMPLE_DURATION, TEST_CODEC, TIMESCALE, build_init_and_chunks,
            build_init_and_chunks_with_kind, build_track, full_object_payload, locmaf_payloads,
            opus_sample_entry,
        };
        use crate::locmaf::{LocmafGroupReceiver, LocmafUnsupportedTrack};
        use shiguredo_moqt::msf::{MsfInitData, MsfInitDataKind, MsfPackaging};

        /// テスト用の映像 sample データ (キーフレーム)
        const KEYFRAME: &[u8] = b"keyframe";

        /// テスト用: MP4 を読み戻し、(timestamp, payload, sample entry 名) の列を返す
        fn read_mp4_samples(path: &std::path::Path) -> Vec<(u64, Vec<u8>, Option<String>)> {
            let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
            let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
            while let Some(required) = demuxer.required_input() {
                let position = required.position as usize;
                demuxer.handle_input(shiguredo_mp4::demux::Input {
                    position: required.position,
                    data: &bytes[position..],
                });
            }
            let mut samples = Vec::new();
            while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること")
            {
                let start = sample.data_offset as usize;
                samples.push((
                    sample.timestamp,
                    bytes[start..start + sample.data_size].to_vec(),
                    sample.sample_entry.map(|entry| match entry {
                        shiguredo_mp4::boxes::SampleEntry::Vp08(_) => "vp08".to_string(),
                        shiguredo_mp4::boxes::SampleEntry::Vp09(_) => "vp09".to_string(),
                        shiguredo_mp4::boxes::SampleEntry::Mp4a(_) => "mp4a".to_string(),
                        shiguredo_mp4::boxes::SampleEntry::Opus(_) => "Opus".to_string(),
                        other => format!("{other:?}"),
                    }),
                ));
            }
            samples
        }

        /// テスト用の LOCMAF のカタログを作る
        fn locmaf_catalog(init: &[u8]) -> MsfCatalog {
            let mut catalog = MsfCatalog::new();
            catalog.init_data_list.push(MsfInitData {
                id: "init".to_string(),
                kind: MsfInitDataKind::Inline,
                data: Base64::encode_string(init),
            });
            catalog
        }

        /// テスト用の LOCMAF の映像 track を作る
        fn locmaf_video_track() -> MsfTrack {
            let mut track = MsfTrack::new("video".to_string(), MsfPackaging::Locmaf, true);
            track.codec = Some(TEST_CODEC.to_string());
            track.role = Some("video".to_string());
            track.width = Some(64);
            track.height = Some(48);
            track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
            track.init_ref = Some("init".to_string());
            track
        }

        /// loc 以外の packaging では streamMapping を解釈しないこと
        ///
        /// draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata) は「未定義のキーを無視する」を
        /// MUST とする。cmaf / moqlog の track に不正な streamMapping を載せても、
        /// `extract_video_info` は失敗せず group mapping として扱う。
        #[test]
        fn non_loc_packaging_ignores_stream_mapping() {
            for packaging in [MsfPackaging::Cmaf, MsfPackaging::MoqLog] {
                let mut track = MsfTrack::new("video".to_string(), packaging, true);
                track.codec = Some(TEST_CODEC.to_string());
                track.role = Some("video".to_string());
                track.width = Some(64);
                track.height = Some(48);
                track.packaging_metadata = Some("streamMapping=bogus".to_string());
                let info =
                    extract_video_info(&track, &test_namespace("moq-example"), &MsfCatalog::new())
                        .expect("loc 以外では streamMapping を解釈しないこと")
                        .expect("必須のフィールドが揃っていれば購読対象に残ること");
                assert_eq!(
                    info.stream_mapping,
                    StreamMapping::Group,
                    "loc 以外の packaging は group mapping として扱うこと: {packaging:?}"
                );
            }
        }

        /// LOCMAF の track の情報が inline の initDataList から組み立てられること
        ///
        /// draft-einarsson-moq-locmaf-02 §5 / §6: `locmaf` の track は initRef の inline entry から
        /// CMAF Header を得る。LOCMAF は streamMapping を定義しないため、catalog に値があっても
        /// 解釈せず group モードとして扱う。
        #[test]
        fn locmaf_video_info_reads_the_inline_init_segment() {
            let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
            let catalog = locmaf_catalog(&init);
            let mut track = locmaf_video_track();
            // LOCMAF は streamMapping を定義しない (LOCMAF-02 §5)。packaging が loc ではない
            // ため accessor は値を解釈せず None を返す (draft-ietf-moq-msf-02 §5.2.5)
            track.packaging_metadata =
                Some(format!("version={LOCMAF_VERSION};streamMapping=object"));
            assert_eq!(
                track
                    .stream_mapping()
                    .expect("カタログとしては受理されること"),
                None,
                "loc 以外の packaging では streamMapping を解釈しないこと"
            );
            let info = extract_video_info(&track, &test_namespace("moq-example"), &catalog)
                .expect("LOCMAF の情報を取り出せること")
                .expect("initRef が inline なので購読対象に残ること");
            assert_eq!(
                info.locmaf
                    .as_ref()
                    .expect("再構成情報を持つこと")
                    .track_defaults()
                    .timescale,
                TIMESCALE,
                "packagingMetadata は version を保ったままであること"
            );
            let locmaf = info.locmaf.as_ref().expect("再構成情報を持つこと");
            assert_eq!(
                locmaf.track_defaults().timescale,
                TIMESCALE,
                "CMAF Header の timescale を取り出すこと"
            );
            assert_eq!(
                info.stream_mapping,
                StreamMapping::Group,
                "LOCMAF の track は streamMapping を解釈せず group モードにすること"
            );
        }

        /// inline 以外の initRef を指す LOCMAF の track は購読対象から外れること
        #[test]
        fn locmaf_video_info_excludes_a_non_inline_init_data_entry() {
            let mut catalog = MsfCatalog::new();
            catalog.init_data_list.push(MsfInitData {
                id: "init".to_string(),
                kind: MsfInitDataKind::TrackProperty,
                data: "0x01".to_string(),
            });
            let track = locmaf_video_track();
            let info = extract_video_info(&track, &test_namespace("moq-example"), &catalog)
                .expect("inline 以外はエラーにせず除外すること");
            assert!(
                info.is_none(),
                "CMAF Header を取得できない track は購読しないこと"
            );
        }

        /// initRef が initDataList に無い LOCMAF の track は購読対象から外れること
        #[test]
        fn locmaf_video_info_excludes_a_dangling_init_ref() {
            let catalog = MsfCatalog::new();
            let track = locmaf_video_track();
            let info = extract_video_info(&track, &test_namespace("moq-example"), &catalog)
                .expect("initDataList に無い initRef はエラーにせず除外すること");
            assert!(info.is_none());
        }

        /// CMAF Header の前提を満たさない LOCMAF の track は起動を失敗させること
        #[test]
        fn locmaf_video_info_fails_on_a_broken_cmaf_header() {
            // VP8 の sample entry を catalog の codec (vp09) と食い違わせる
            let mut catalog = MsfCatalog::new();
            let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
            catalog.init_data_list.push(MsfInitData {
                id: "init".to_string(),
                kind: MsfInitDataKind::Inline,
                data: Base64::encode_string(&init),
            });
            let mut track = locmaf_video_track();
            track.codec = Some("vp09.00.10.08".to_string());
            let error = extract_video_info(&track, &test_namespace("moq-example"), &catalog)
                .err()
                .expect("codec と sample entry の不一致は起動を失敗させること");
            assert!(error.to_string().contains("does not match"), "{error}");
        }

        /// 対応する version を持たない LOCMAF の track を購読しないこと
        ///
        /// 選別は `select_track` の述語が行い、警告は `receive_catalog` が 1 回だけ出す。
        #[test]
        fn locmaf_tracks_without_a_supported_version_are_not_selected() {
            let mut catalog = MsfCatalog::new();
            let mut unsupported = locmaf_video_track();
            unsupported.packaging_metadata = Some("version=0.3".to_string());
            let mut missing = locmaf_video_track();
            missing.name = "video-missing".to_string();
            missing.packaging_metadata = None;
            catalog.tracks.push(unsupported);
            catalog.tracks.push(missing);
            assert!(
                select_track(
                    &catalog,
                    TrackRole::Video,
                    decoder::is_supported_video_codec
                )
                .is_none(),
                "未対応の version と version の無い track を購読候補にしないこと"
            );
        }

        /// LOCMAF の映像 sample を 1 sample ずつ復号し、実デコーダと実録画器で処理すること
        ///
        /// draft-einarsson-moq-locmaf-02 §16: 表示時刻は DTS を CMAF Header の timescale で
        /// マイクロ秒に換算し、キーフレームは demux した sample の値を使う。録画は sample ごとに
        /// 1 sample として書き、sample entry は CMAF Header のものをそのまま使う。
        #[tokio::test(flavor = "multi_thread")]
        async fn locmaf_video_samples_are_decoded_and_recorded() {
            let (keyframe, inter) = super::video_delivery_boundary_tests::encode_vp8_frames();
            let chunks = [(true, keyframe.as_slice()), (false, inter.as_slice())];
            let (track, _) = build_track(&chunks);
            let payloads = locmaf_payloads(&track, &chunks, &[]);
            let track = std::sync::Arc::new(track);

            let path = std::env::temp_dir()
                .join(format!("moq-sub-locmaf-video-{}.mp4", std::process::id()));
            std::fs::remove_file(&path).ok();
            let recorder = Recorder::start(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: TEST_CODEC.to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: Some(track.sample_entry().clone()),
                    }),
                    audio: None,
                },
            )
            .expect("録画を開始できること");
            let recorder_sender = recorder.sender();

            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order =
                std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
            let last_received_locations =
                std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };
            let delivery = VideoObjectDelivery {
                video_decode_order: &decode_order,
                video_delivery_order: &delivery_order,
                sink: &sink,
                recorder: Some(&recorder_sender),
                last_received_locations: &last_received_locations,
                termination_tx: &termination_tx,
            };
            let unsupported = LocmafUnsupportedTrack::new();
            let mut video_decoder =
                decoder::build_video_decoder(TEST_CODEC).expect("VP8 デコーダを生成できること");
            let mut receiver = LocmafGroupReceiver::new(std::sync::Arc::clone(&track));

            let first = deliver_locmaf_video_object(
                10,
                0,
                None,
                &payloads[0],
                &mut receiver,
                Some(&mut video_decoder),
                &delivery,
                &unsupported,
            )
            .await;
            assert_eq!(
                first,
                VideoDelivery::Delivered(1),
                "full chunk から 1 フレームを復号すること"
            );
            let second = deliver_locmaf_video_object(
                10,
                1,
                None,
                &payloads[1],
                &mut receiver,
                Some(&mut video_decoder),
                &delivery,
                &unsupported,
            )
            .await;
            assert_eq!(
                second,
                VideoDelivery::Delivered(1),
                "delta chunk から 1 フレームを復号すること"
            );
            let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
            assert_eq!(frames.len(), 2, "2 フレームを送出すること");
            assert_eq!(
                frames[0].timestamp_us,
                Some(0),
                "先頭 sample の DTS をマイクロ秒に換算すること"
            );
            assert_eq!(
                frames[1].timestamp_us,
                Some(i64::from(SAMPLE_DURATION) * 1_000_000 / i64::from(TIMESCALE)),
                "delta sample の DTS をマイクロ秒に換算すること"
            );
            assert!(
                frames
                    .iter()
                    .all(|frame| frame.timestamp_kind == TimestampKind::MediaTime),
                "LOCMAF の sample の時刻はメディア時刻であること"
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反としてセッション終了を依頼しないこと"
            );

            recorder.finish().expect("MP4 を finalize できること");
            let samples = read_mp4_samples(&path);
            assert_eq!(samples.len(), 2, "2 sample を録画すること");
            assert_eq!(samples[0].1, keyframe, "キーフレームを録画すること");
            assert_eq!(samples[1].1, inter, "delta を録画すること");
            assert_eq!(
                samples[0].2.as_deref(),
                Some("vp08"),
                "CMAF Header の VP8 sample entry をそのまま使うこと"
            );
            assert_eq!(
                samples[1].0 - samples[0].0,
                i64::from(SAMPLE_DURATION) as u64 * 1_000_000 / u64::from(TIMESCALE),
                "DTS の差をマイクロ秒で書くこと"
            );
            std::fs::remove_file(&path).ok();
        }

        /// 0 でない composition time offset を検出したら映像を放棄し、音声の待ちを解くこと
        ///
        /// draft-einarsson-moq-locmaf-02 §16 の B フレーム (composition time offset) は本実装の
        /// 対応範囲外である。映像 track を放棄したことを録画器へ伝え、映像のキーフレームを
        /// 待っていた音声を録画できるようにする。
        #[tokio::test(flavor = "multi_thread")]
        async fn unsupported_composition_offset_abandons_video_and_unblocks_audio() {
            let chunks = [(true, KEYFRAME)];
            let (track, _) = build_track(&chunks);
            let payload = full_object_payload(&track, KEYFRAME, 0, -1);
            let track = std::sync::Arc::new(track);

            let path = std::env::temp_dir()
                .join(format!("moq-sub-locmaf-abandon-{}.mp4", std::process::id()));
            std::fs::remove_file(&path).ok();
            let recorder = Recorder::start(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: TEST_CODEC.to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: Some(track.sample_entry().clone()),
                    }),
                    audio: Some(AudioSetup {
                        sample_rate: 48_000,
                        channels: 1,
                        codec: "opus".to_string(),
                        sample_entry: None,
                    }),
                },
            )
            .expect("録画を開始できること");
            let recorder_sender = recorder.sender();
            // 映像のキーフレームを待つ音声は破棄される
            recorder_sender.audio(AudioSample {
                timestamp: Some(0),
                timescale: Some(1_000_000),
                config: AudioConfigState::None,
                data: b"audio-before".to_vec(),
            });

            let (frame_tx, _frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order =
                std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
            let last_received_locations =
                std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };
            let delivery = VideoObjectDelivery {
                video_decode_order: &decode_order,
                video_delivery_order: &delivery_order,
                sink: &sink,
                recorder: Some(&recorder_sender),
                last_received_locations: &last_received_locations,
                termination_tx: &termination_tx,
            };
            let unsupported = LocmafUnsupportedTrack::new();
            let mut receiver = LocmafGroupReceiver::new(std::sync::Arc::clone(&track));

            let result = deliver_locmaf_video_object(
                10,
                0,
                None,
                &payload,
                &mut receiver,
                None,
                &delivery,
                &unsupported,
            )
            .await;
            assert_eq!(
                result,
                VideoDelivery::Delivered(0),
                "composition time offset を持つ track は配送しないこと"
            );
            assert!(unsupported.is_marked(), "track を対応外にすること");
            assert!(
                termination_rx.try_recv().is_err(),
                "composition time offset はセッション終了の理由にしないこと"
            );

            // 映像の放棄が伝わり、音声の録画が始まる
            recorder_sender.audio(AudioSample {
                timestamp: Some(20_000),
                timescale: Some(1_000_000),
                config: AudioConfigState::None,
                data: b"audio-after".to_vec(),
            });
            recorder.finish().expect("MP4 を finalize できること");
            let samples = read_mp4_samples(&path);
            assert_eq!(samples.len(), 1, "放棄後の音声だけを録画すること");
            assert_eq!(samples[0].1, b"audio-after");
            std::fs::remove_file(&path).ok();
        }

        /// Prior Object ID Gap を持つ Properties が無ければ 0 として扱うこと
        ///
        /// draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap): LOCMAF の publisher は
        /// Object Properties を載せないため (`has_properties: false`)、欠落の判定は 0 を
        /// 既定値として行う。Object ID の飛びそのものは `LocmafGroupReceiver` が検出する。
        #[test]
        fn missing_prior_object_id_gap_is_zero() {
            assert_eq!(
                prior_object_id_gap_of(None).expect("Properties が無ければ 0 を返すこと"),
                0,
                "Prior Object ID Gap の無い Object は 0 として扱うこと"
            );
        }

        /// LOCMAF の track の datagram は破棄すること
        ///
        /// draft-einarsson-moq-locmaf-02 §3 は LOCMAF の track に Datagram Delivery Mode を
        /// 使うことを禁じている (MUST NOT)。datagram で届いた Object はメディアとして扱わない。
        #[test]
        fn locmaf_datagrams_are_rejected() {
            let raw = super::object_datagram_wire(42, 1, 0, None, b"payload", None);
            let mut track_map = HashMap::new();
            track_map.insert(42, TrackKind::Audio);
            assert!(
                matches!(
                    plan_datagram(&raw, &track_map, false, true),
                    DatagramAction::Locmaf { track_alias: 42 }
                ),
                "LOCMAF の音声 track の datagram を破棄すること"
            );
            // loc packaging の音声 track は従来どおり配送する
            assert!(
                matches!(
                    plan_datagram(&raw, &track_map, false, false),
                    DatagramAction::DeliverAudio { .. }
                ),
                "平文の loc packaging の購読挙動を変えないこと"
            );

            let raw = super::object_datagram_wire(7, 1, 0, None, b"payload", None);
            let mut track_map = HashMap::new();
            track_map.insert(7, TrackKind::Video);
            assert!(
                matches!(
                    plan_datagram(&raw, &track_map, true, false),
                    DatagramAction::Locmaf { track_alias: 7 }
                ),
                "LOCMAF の映像 track の datagram を破棄すること"
            );
        }

        /// LOCMAF の音声 sample を 1 sample ずつ復号すること
        ///
        /// draft-einarsson-moq-locmaf-02 §16: 音声も mdat payload が sample の列であり、
        /// 1 sample ずつデコーダへ渡す。実 Opus エンコーダの出力と実デコーダを使う。
        #[tokio::test]
        async fn locmaf_audio_samples_are_decoded() {
            let opus_frame = super::encode_opus_silence(48_000, 1);
            let chunks = [(true, opus_frame.as_slice())];
            let (init, _) = build_init_and_chunks_with_kind(
                shiguredo_mp4::TrackKind::Audio,
                &opus_sample_entry(),
                &chunks,
            );
            let track = crate::locmaf::decode_init_segment(&init, TrackRole::Audio, "opus")
                .expect("Opus の CMAF Header を解析できること");
            let payloads = locmaf_payloads(&track, &chunks, &[]);
            let track = std::sync::Arc::new(track);

            let (audio_tx, audio_rx) = super::test_audio_channel();
            let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let catch_up = std::sync::Mutex::new(
                shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new(),
            );
            let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
            let delivery = super::test_audio_delivery(
                &audio_tx,
                &audio_config_validated_generation,
                1,
                &termination_tx,
                &catch_up,
                &delivery_order,
                None,
            );
            let mut decoder =
                AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");
            let mut receiver = LocmafGroupReceiver::new(track);
            let samples = match receiver.accept_object(0, &payloads[0]) {
                LocmafObjectOutcome::Samples(samples) => samples,
                other => panic!("LOCMAF の音声 Object から sample を取り出せること: {other:?}"),
            };
            let location = Location {
                group_id: 1,
                object_id: 0,
            };
            let ok = delivery
                .deliver_locmaf_object(location, &samples, TIMESCALE, Some(&mut decoder))
                .await;
            assert!(ok, "音声の配送を継続すること");
            let frame = audio_rx
                .try_recv()
                .expect("1 オブジェクト分の音声フレームを送出すること");
            assert_eq!(frame.pts_us, 0, "DTS をマイクロ秒に換算すること");
            assert_eq!(
                frame.timestamp_kind,
                TimestampKind::MediaTime,
                "LOCMAF の音声の時刻はメディア時刻であること"
            );
            assert!(!frame.pcm.is_empty(), "実デコーダの出力を持つこと");
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反としてセッション終了を依頼しないこと"
            );
        }
    }

    mod protected_locmaf_tests {
        use std::sync::Arc;

        use shiguredo_moqt::msf::{
            CmsfContentProtection, CmsfDrmSystem, CmsfScheme, MsfCatalog, MsfInitData,
            MsfInitDataKind, MsfPackaging, MsfTrack,
        };
        use shiguredo_mp4::TrackKind;
        use shiguredo_mp4::boxes::{SampleEncryptionInfo, SampleEntry};

        use super::super::*;
        use super::*;
        use crate::locmaf::test_support::{
            PLAYREADY_SYSTEM_ID, SAMPLE_DURATION, TEST_CODEC, TEST_KID, TIMESCALE,
            WIDEVINE_SYSTEM_ID, build_init_and_chunks, build_init_and_chunks_with_kind,
            build_protected_track, locmaf_cenc_from_encryption_infos, opus_sample_entry,
            protected_locmaf_payloads, protected_opus_sample_entry, protected_vp8_sample_entry,
            read_fmp4_file, subsample, tenc_box, test_pssh,
        };

        /// テスト用のキーフレームのデータ
        const KEYFRAME: &[u8] = b"keyframe";
        /// テスト用の delta sample のデータ
        const DELTA: &[u8] = b"delta";
        /// テストで使う音声の timescale (48 kHz)
        const AUDIO_TIMESCALE: u32 = 48_000;
        /// テストで使う音声の 1 sample の尺 (20 ms)
        const AUDIO_DURATION: u32 = 960;

        /// テストごとに一意な出力パスを作る
        fn output_path(name: &str) -> std::path::PathBuf {
            std::env::temp_dir().join(format!(
                "moq-sub-protected-{name}-{}.mp4",
                std::process::id()
            ))
        }

        /// テスト用の Config (`--mp4` 指定、再生なし)
        fn test_config_with_mp4(path: &std::path::Path) -> Config {
            Config {
                url: parse_url("moqt://127.0.0.1:4443/")
                    .expect("テスト用の URL をパースできること"),
                transport: Transport::Quic,
                cert: None,
                insecure: true,
                multipath: tokio_moq::multipath::MultipathOptions::default(),
                namespace: test_namespace("moq-example"),
                video_enabled: true,
                audio_enabled: true,
                audio_output_device: crate::cli::AudioOutputDevice::None,
                audio_min_delay_ms: 50,
                mp4: Some(path.to_string_lossy().to_string()),
                no_play: true,
                subscribe_tracks: false,
                rendezvous_timeout_ms: 10_000,
            }
        }

        /// テスト用の Content Protection エントリ
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections): root の配列に置き、track は
        /// `contentProtectionRefIDs` で参照する。
        fn protection_entry(scheme: CmsfScheme, system_id: [u8; 16]) -> CmsfContentProtection {
            CmsfContentProtection {
                ref_id: "drm".to_string(),
                default_kids: vec![uuid_string(&TEST_KID)],
                scheme,
                drm_system: CmsfDrmSystem {
                    system_id: uuid_string(&system_id),
                    la_url: None,
                    cert_url: None,
                    pssh: None,
                },
            }
        }

        /// テスト用のカタログ (inline の initData と Content Protection を持つ)
        fn catalog_with(init: &[u8], protections: Vec<CmsfContentProtection>) -> MsfCatalog {
            let mut catalog = MsfCatalog::new();
            catalog.init_data_list.push(MsfInitData {
                id: "init".to_string(),
                kind: MsfInitDataKind::Inline,
                data: Base64::encode_string(init),
            });
            catalog.content_protections = protections;
            catalog
        }

        /// テスト用の LOCMAF の映像 track を作る
        fn video_track() -> MsfTrack {
            let mut track = MsfTrack::new("video".to_string(), MsfPackaging::Locmaf, true);
            track.codec = Some(TEST_CODEC.to_string());
            track.role = Some("video".to_string());
            track.width = Some(64);
            track.height = Some(48);
            track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
            track.init_ref = Some("init".to_string());
            track
        }

        /// テスト用の LOCMAF の音声 track を作る
        fn audio_track() -> MsfTrack {
            let mut track = MsfTrack::new("audio".to_string(), MsfPackaging::Locmaf, true);
            track.codec = Some("opus".to_string());
            track.role = Some("audio".to_string());
            track.samplerate = Some(48_000);
            track.channel_config = Some("1".to_string());
            track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
            track.init_ref = Some("init".to_string());
            track
        }

        /// テスト用の VideoTrackInfo を作る
        fn video_info(locmaf: Option<Arc<LocmafTrack>>, protected: bool) -> VideoTrackInfo {
            VideoTrackInfo {
                namespace: test_namespace("moq-example"),
                track_name: "video".to_string(),
                codec: TEST_CODEC.to_string(),
                width: 64,
                height: 48,
                fps: 30.0,
                stream_mapping: StreamMapping::Group,
                locmaf,
                protected,
            }
        }

        /// テスト用の AudioTrackInfo を作る
        fn audio_info(locmaf: Option<Arc<LocmafTrack>>, protected: bool) -> AudioTrackInfo {
            AudioTrackInfo {
                namespace: test_namespace("moq-example"),
                track_name: "audio".to_string(),
                codec: "opus".to_string(),
                samplerate: 48_000,
                channel_config: "1".to_string(),
                locmaf,
                protected,
            }
        }

        /// テスト用の暗号化情報 (per-sample IV のみ) を作る
        fn encrypted_info(
            iv: Vec<u8>,
            subsamples: Vec<shiguredo_mp4::boxes::Subsample>,
        ) -> SampleEncryptionInfo {
            SampleEncryptionInfo {
                iv,
                subsamples,
                kid: None,
                constant_iv: None,
            }
        }

        /// 保護された映像の init segment と、その暗号化情報を作る
        fn protected_video_init() -> (Vec<u8>, Vec<SampleEncryptionInfo>) {
            let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(8, None, None));
            let infos = vec![encrypted_info(vec![1; 8], Vec::new())];
            let (init, _) = build_init_and_chunks_with_encryption_for_test(
                TrackKind::Video,
                &entry,
                vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
                &[(true, KEYFRAME)],
                &infos,
            );
            (init, infos)
        }

        /// 保護された音声の init segment を作る
        fn protected_audio_init() -> (Vec<u8>, Vec<SampleEncryptionInfo>) {
            let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
            let infos = vec![encrypted_info(vec![2; 8], Vec::new())];
            let (init, _) = build_init_and_chunks_with_encryption_for_test(
                TrackKind::Audio,
                &entry,
                vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
                &[(true, b"audio")],
                &infos,
            );
            (init, infos)
        }

        /// 保護された fMP4 を組み立てる (test_support の関数の薄い別名)
        fn build_init_and_chunks_with_encryption_for_test(
            kind: TrackKind,
            entry: &SampleEntry,
            pssh_boxes: Vec<shiguredo_mp4::boxes::PsshBox>,
            chunks: &[(bool, &[u8])],
            infos: &[SampleEncryptionInfo],
        ) -> (Vec<u8>, Vec<Vec<u8>>) {
            crate::locmaf::test_support::build_init_and_chunks_with_encryption(
                kind, entry, pssh_boxes, chunks, infos,
            )
        }

        /// 保護された LOCMAF の映像 track を組み立てる
        fn build_protected_video_track()
        -> (Arc<LocmafTrack>, Vec<Vec<u8>>, Vec<SampleEncryptionInfo>) {
            let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(8, None, None));
            let infos = vec![
                encrypted_info(vec![1; 8], vec![subsample(2, 6)]),
                encrypted_info(vec![2; 8], vec![subsample(1, 4)]),
            ];
            let chunks = [(true, KEYFRAME), (false, DELTA)];
            let (track, _, source) = build_protected_track(
                TrackRole::Video,
                TrackKind::Video,
                TEST_CODEC,
                &entry,
                vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
                &chunks,
                &infos,
            );
            let cencs: Vec<Option<shiguredo_moqt::locmaf::LocmafCenc>> = source
                .iter()
                .map(|info| locmaf_cenc_from_encryption_infos(std::slice::from_ref(info)))
                .collect();
            let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
            (Arc::new(track), payloads, source)
        }

        /// カタログの `contentProtectionRefIDs` と CMAF Header の tenc の両方が保護を示す
        /// track だけを購読すること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.2 / §4.2: カタログと init data の片方だけが保護を
        /// 示す track は食い違っているため購読しない。`scheme` と `schm.scheme_type` の
        /// 不一致も購読対象から外す。
        #[test]
        fn protected_locmaf_track_requires_catalog_and_header_protection() {
            let namespace = test_namespace("moq-example");
            // 両方が保護を示す
            let (protected_init, _) = protected_video_init();
            let catalog = catalog_with(
                &protected_init,
                vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
            );
            let mut track = video_track();
            track.content_protection_ref_ids = Some(vec!["drm".to_string()]);
            let info = extract_video_info(&track, &namespace, &catalog)
                .expect("保護された LOCMAF の情報を取り出せること")
                .expect("両方が保護を示す track は購読対象に残ること");
            assert!(info.protected, "保護された track であること");
            assert!(
                info.locmaf
                    .as_ref()
                    .expect("再構成情報を持つこと")
                    .is_protected(),
                "CMAF Header も保護を示すこと"
            );

            // カタログだけが保護を示す (init data は平文)
            let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
            let catalog = catalog_with(
                &plain_init,
                vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
            );
            assert!(
                extract_video_info(&track, &namespace, &catalog)
                    .expect("食い違いは起動の失敗にしないこと")
                    .is_none(),
                "カタログだけが保護を示す track は購読しないこと"
            );

            // CMAF Header だけが保護を示す (カタログに contentProtectionRefIDs が無い)
            let catalog = catalog_with(
                &protected_init,
                vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
            );
            let plain_track = video_track();
            assert!(
                extract_video_info(&plain_track, &namespace, &catalog)
                    .expect("食い違いは起動の失敗にしないこと")
                    .is_none(),
                "CMAF Header だけが保護を示す track は購読しないこと"
            );

            // scheme と schm.scheme_type が一致しない
            let catalog = catalog_with(
                &protected_init,
                vec![protection_entry(CmsfScheme::Cbcs, WIDEVINE_SYSTEM_ID)],
            );
            assert!(
                extract_video_info(&track, &namespace, &catalog)
                    .expect("scheme の不一致は起動の失敗にしないこと")
                    .is_none(),
                "scheme が一致しない track は購読しないこと"
            );

            // どちらも保護を示さない平文の track は従来どおり購読する
            let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
            let catalog = catalog_with(&plain_init, Vec::new());
            let info = extract_video_info(&plain_track, &namespace, &catalog)
                .expect("平文の LOCMAF の情報を取り出せること")
                .expect("平文の track は購読対象に残ること");
            assert!(!info.protected, "平文の track は protected でないこと");
        }

        /// カタログと CMAF Header の食い違いを購読対象から外す理由として返すこと
        ///
        /// `resolve_locmaf_protection` は判定結果につき 1 回だけ警告するため、判定を
        /// ログを出さない `classify_locmaf_protection` として取り出し、購読対象から外す
        /// 条件と理由を直接固定する。
        #[test]
        fn one_sided_protection_is_rejected_with_a_reason() {
            let (protected_init, _) = protected_video_init();
            let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
            let mut protected_track = video_track();
            protected_track.content_protection_ref_ids = Some(vec!["drm".to_string()]);

            // 両方が保護を示す
            let catalog = catalog_with(
                &protected_init,
                vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
            );
            let protected_video =
                crate::locmaf::decode_init_segment(&protected_init, TrackRole::Video, TEST_CODEC)
                    .expect("保護された映像の CMAF Header を解析できること");
            assert_eq!(
                classify_locmaf_protection(&protected_track, &catalog, &protected_video)
                    .expect("両方が保護を示す track は購読対象に残ること"),
                LocmafProtectionFacts::Protected {
                    scheme: "cenc",
                    system_ids: vec![uuid_string(&WIDEVINE_SYSTEM_ID)],
                },
                "カタログの scheme と systemID を取り出すこと"
            );

            // カタログだけが保護を示す (init data は平文)
            let catalog = catalog_with(
                &plain_init,
                vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
            );
            let plain_video =
                crate::locmaf::decode_init_segment(&plain_init, TrackRole::Video, TEST_CODEC)
                    .expect("平文の映像の CMAF Header を解析できること");
            let reason = classify_locmaf_protection(&protected_track, &catalog, &plain_video)
                .expect_err("カタログだけが保護を示す track は購読対象から外すこと");
            assert!(
                reason.contains("not CENC-protected"),
                "食い違いの理由を英語で返すこと: {reason}"
            );

            // CMAF Header だけが保護を示す
            let catalog = catalog_with(
                &protected_init,
                vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
            );
            let plain_track = video_track();
            let reason = classify_locmaf_protection(&plain_track, &catalog, &protected_video)
                .expect_err("CMAF Header だけが保護を示す track は購読対象から外すこと");
            assert!(
                reason.contains("no contentProtectionRefIDs"),
                "食い違いの理由を英語で返すこと: {reason}"
            );

            // scheme と schm.scheme_type が一致しない
            let catalog = catalog_with(
                &protected_init,
                vec![protection_entry(CmsfScheme::Cbcs, WIDEVINE_SYSTEM_ID)],
            );
            let reason = classify_locmaf_protection(&protected_track, &catalog, &protected_video)
                .expect_err("scheme が一致しない track は購読対象から外すこと");
            assert!(
                reason.contains("do not match"),
                "scheme の不一致の理由を英語で返すこと: {reason}"
            );

            // どちらも保護を示さない平文の track
            let catalog = catalog_with(&plain_init, Vec::new());
            assert_eq!(
                classify_locmaf_protection(&plain_track, &catalog, &plain_video)
                    .expect("平文の track は購読対象に残ること"),
                LocmafProtectionFacts::Unprotected,
                "平文の track は保護されていないこと"
            );
        }

        /// 保護された音声の LOCMAF track も購読対象になること
        #[test]
        fn protected_locmaf_audio_track_is_subscribed() {
            let (init, _) = protected_audio_init();
            let catalog = catalog_with(
                &init,
                vec![protection_entry(CmsfScheme::Cenc, PLAYREADY_SYSTEM_ID)],
            );
            let mut track = audio_track();
            track.content_protection_ref_ids = Some(vec!["drm".to_string()]);
            let info = extract_audio_info(&track, &test_namespace("moq-example"), &catalog)
                .expect("保護された音声の情報を取り出せること")
                .expect("保護された音声の track は購読対象に残ること");
            assert!(info.protected, "保護された track であること");
            assert!(
                info.locmaf
                    .as_ref()
                    .expect("再構成情報を持つこと")
                    .pssh_boxes()
                    .first()
                    .is_some_and(|pssh| pssh.system_id == PLAYREADY_SYSTEM_ID),
                "CMAF Header の pssh を保持すること"
            );
        }

        /// loc packaging の AAC-LC の音声を録画対象にすること
        ///
        /// `start_media_recorder` は catalog の codec が `mp4a.40.2` (AAC-LC) のときも
        /// `AudioSetup` を作る。Audio Config (AudioSpecificConfig) を持たない音声でも
        /// catalog の samplerate / channelConfig から ASC を合成して `mp4a` を書く。
        #[test]
        fn start_media_recorder_accepts_loc_aac_lc_audio() {
            let path = output_path("loc-aac");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let (recorder, sender) = start_media_recorder(
                &config,
                false,
                &None,
                &None,
                Some((48_000, 1)),
                Some("mp4a.40.2"),
            )
            .expect("録画を開始できること");
            let recorder = recorder.expect("録画器があること");
            let sender = sender.expect("送り口があること");
            assert!(
                !sender.is_fragmented(),
                "保護が無ければ非 fragmented MP4 の経路を使うこと"
            );
            // 2 件目が届いて先頭サンプルの duration が確定するとファイルが作られる
            for timestamp in [0u64, 20_000] {
                sender.audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(1_000_000),
                    config: AudioConfigState::None,
                    data: vec![0xAA; 16],
                });
            }
            recorder.finish().expect("録画を確定できること");

            let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
            let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
            while let Some(required) = demuxer.required_input() {
                let position = required.position as usize;
                demuxer.handle_input(shiguredo_mp4::demux::Input {
                    position: required.position,
                    data: &bytes[position..],
                });
            }
            let sample = demuxer
                .next_sample()
                .expect("サンプルを読めること")
                .expect("サンプルがあること");
            let Some(SampleEntry::Mp4a(mp4a)) = sample.sample_entry else {
                panic!("AAC-LC の sample entry が書かれること");
            };
            assert_eq!(mp4a.audio.channelcount, 1, "catalog の 1 チャンネル");
            assert_eq!(mp4a.audio.samplerate.integer, 48_000, "catalog の 48 kHz");
            std::fs::remove_file(&path).ok();
        }

        /// 保護された track を含む場合だけ fragmented MP4 で録画すること
        ///
        /// draft-einarsson-moq-locmaf-02 §13: CENC の per-sample 情報は非 fragmented MP4 では
        /// 表現できない。保護が 1 つも含まれない場合は従来の非 fragmented の経路を使う。
        #[test]
        fn fragmented_mp4_is_used_only_when_a_protected_track_is_recorded() {
            // 平文の locmaf の映像と音声だけを録画する
            let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
            let plain_video = Arc::new(
                crate::locmaf::decode_init_segment(&plain_init, TrackRole::Video, TEST_CODEC)
                    .expect("平文の映像の CMAF Header を解析できること"),
            );
            let (plain_audio_init, _) = build_init_and_chunks_with_kind(
                TrackKind::Audio,
                &opus_sample_entry(),
                &[(true, b"audio")],
            );
            let plain_audio = Arc::new(
                crate::locmaf::decode_init_segment(&plain_audio_init, TrackRole::Audio, "opus")
                    .expect("平文の音声の CMAF Header を解析できること"),
            );
            let path = output_path("plain");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let (recorder, sender) = start_media_recorder(
                &config,
                true,
                &Some(video_info(Some(plain_video), false)),
                &Some(audio_info(Some(plain_audio), false)),
                Some((48_000, 1)),
                Some("opus"),
            )
            .expect("録画を開始できること");
            assert!(
                !sender.expect("送り口があること").is_fragmented(),
                "保護が無ければ非 fragmented MP4 の経路を使うこと"
            );
            recorder
                .expect("録画器があること")
                .finish()
                .expect("録画を確定できること");

            // 保護された映像だけを録画する
            let (init, _) = protected_video_init();
            let protected_video = Arc::new(
                crate::locmaf::decode_init_segment(&init, TrackRole::Video, TEST_CODEC)
                    .expect("保護された映像の CMAF Header を解析できること"),
            );
            let path = output_path("protected");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let (recorder, sender) = start_media_recorder(
                &config,
                true,
                &Some(video_info(Some(protected_video), true)),
                &None,
                None,
                None,
            )
            .expect("録画を開始できること");
            assert!(
                sender.expect("送り口があること").is_fragmented(),
                "保護された track を含む場合は fragmented MP4 で書くこと"
            );
            recorder
                .expect("録画器があること")
                .finish()
                .expect("録画を確定できること");

            // 保護された映像と平文の音声 (どちらも locmaf) は両方を fragmented で録画する
            let (plain_audio_init, _) = build_init_and_chunks_with_kind(
                TrackKind::Audio,
                &opus_sample_entry(),
                &[(true, b"audio")],
            );
            let plain_audio = Arc::new(
                crate::locmaf::decode_init_segment(&plain_audio_init, TrackRole::Audio, "opus")
                    .expect("平文の音声の CMAF Header を解析できること"),
            );
            let (init, _) = protected_video_init();
            let protected_video = Arc::new(
                crate::locmaf::decode_init_segment(&init, TrackRole::Video, TEST_CODEC)
                    .expect("保護された映像の CMAF Header を解析できること"),
            );
            let path = output_path("mixed");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let (recorder, sender) = start_media_recorder(
                &config,
                true,
                &Some(video_info(Some(protected_video), true)),
                &Some(audio_info(Some(plain_audio), false)),
                Some((48_000, 1)),
                Some("opus"),
            )
            .expect("録画を開始できること");
            assert!(
                sender.expect("送り口があること").is_fragmented(),
                "保護された track が 1 つでも含まれれば fragmented MP4 で書くこと"
            );
            recorder
                .expect("録画器があること")
                .finish()
                .expect("録画を確定できること");
        }

        /// 保護された音声 track では音声デコーダを作らないこと
        ///
        /// 保護された track は復号できないため再生しない。デコーダの生成を試みないことを
        /// 資源の準備結果で確かめる。
        #[test]
        fn protected_audio_track_does_not_build_an_audio_decoder() {
            let (init, _) = protected_audio_init();
            let protected_audio = Arc::new(
                crate::locmaf::decode_init_segment(&init, TrackRole::Audio, "opus")
                    .expect("保護された音声の CMAF Header を解析できること"),
            );
            let path = output_path("decoder");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let resources = prepare_recorders_and_decoders(RecorderSetup {
                config: &config,
                playback: true,
                recording_requested: true,
                subscribe_video: false,
                video_info: &None,
                audio_info: &Some(audio_info(Some(protected_audio), true)),
                audio_params: Some((48_000, 1)),
                audio_codec: Some("opus"),
            })
            .expect("再生と録画の資源を準備できること");
            assert!(
                resources.audio_decoder.is_none(),
                "保護された track では音声デコーダを作らないこと"
            );
            if let Some(recorder) = resources.recorder {
                recorder.finish().expect("録画を確定できること");
            }
        }

        /// 保護された映像 track では復号しないこと
        ///
        /// draft-einarsson-moq-locmaf-02 §13: 保護された sample は暗号化されており、本実装は
        /// 復号しない。映像の stream task はこの判定でデコーダを作らない。
        #[test]
        fn protected_video_track_skips_decoding() {
            let (track, _, _) = build_protected_video_track();
            assert!(track.is_protected(), "保護された track であること");
            assert!(
                !locmaf_video_decoding_enabled(&track),
                "保護された映像 track は復号しないこと"
            );
        }

        /// fragmented 録画では loc の track を外し、pssh を和集合にすること
        ///
        /// draft-ietf-moq-cmsf-01 §4.1.1.4.5: pssh は init segment に引き継ぐ。録画する
        /// track が複数ある場合は、CMAF Header の pssh を映像、音声の順に和集合にする。
        #[test]
        fn fragmented_recording_excludes_loc_tracks_and_unions_pssh_boxes() {
            let (audio_init, _) = protected_audio_init();
            let protected_audio = Arc::new(
                crate::locmaf::decode_init_segment(&audio_init, TrackRole::Audio, "opus")
                    .expect("保護された音声の CMAF Header を解析できること"),
            );
            // loc packaging の映像は fragmented 経路に載せられないため録画対象から外れる
            let path = output_path("loc-mixed");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let (recorder, sender) = start_media_recorder(
                &config,
                true,
                &Some(video_info(None, false)),
                &Some(audio_info(Some(protected_audio), true)),
                Some((48_000, 1)),
                Some("opus"),
            )
            .expect("録画を開始できること");
            let sender = sender.expect("送り口があること");
            assert!(sender.is_fragmented(), "fragmented MP4 で書くこと");
            sender.fragmented_chunk(
                TrackId::Audio,
                AUDIO_TIMESCALE,
                vec![FragmentedSample {
                    timestamp: 0,
                    duration: AUDIO_DURATION,
                    keyframe: true,
                    data: b"audio".to_vec(),
                    encryption_info: Some(encrypted_info(vec![2; 8], Vec::new())),
                }],
            );
            recorder
                .expect("録画器があること")
                .finish()
                .expect("録画を確定できること");
            let recorded = read_fmp4_file(&path);
            assert_eq!(
                recorded.tracks,
                vec![TrackKind::Audio],
                "loc packaging の映像を録画対象から外すこと"
            );
            assert_eq!(
                recorded.pssh_boxes,
                vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
                "録画する track の pssh を引き継ぐこと"
            );
            std::fs::remove_file(&path).ok();

            // 両方保護で、異なる pssh を持つ track を両方録画する
            let (video_init, _) = protected_video_init();
            let protected_video = Arc::new(
                crate::locmaf::decode_init_segment(&video_init, TrackRole::Video, TEST_CODEC)
                    .expect("保護された映像の CMAF Header を解析できること"),
            );
            let (audio_init, _) = protected_audio_init();
            let protected_audio = Arc::new(
                crate::locmaf::decode_init_segment(&audio_init, TrackRole::Audio, "opus")
                    .expect("保護された音声の CMAF Header を解析できること"),
            );
            let path = output_path("union");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let (recorder, sender) = start_media_recorder(
                &config,
                true,
                &Some(video_info(Some(protected_video), true)),
                &Some(audio_info(Some(protected_audio), true)),
                Some((48_000, 1)),
                Some("opus"),
            )
            .expect("録画を開始できること");
            let sender = sender.expect("送り口があること");
            sender.fragmented_chunk(
                TrackId::Video,
                TIMESCALE,
                vec![FragmentedSample {
                    timestamp: 0,
                    duration: SAMPLE_DURATION,
                    keyframe: true,
                    data: KEYFRAME.to_vec(),
                    encryption_info: Some(encrypted_info(vec![1; 8], Vec::new())),
                }],
            );
            sender.fragmented_chunk(
                TrackId::Audio,
                AUDIO_TIMESCALE,
                vec![FragmentedSample {
                    timestamp: 0,
                    duration: AUDIO_DURATION,
                    keyframe: true,
                    data: b"audio".to_vec(),
                    encryption_info: Some(encrypted_info(vec![2; 8], Vec::new())),
                }],
            );
            recorder
                .expect("録画器があること")
                .finish()
                .expect("録画を確定できること");
            let recorded = read_fmp4_file(&path);
            assert_eq!(
                recorded.tracks,
                vec![TrackKind::Video, TrackKind::Audio],
                "保護された映像と音声の両方を録画すること"
            );
            assert_eq!(
                recorded.pssh_boxes,
                vec![
                    test_pssh(WIDEVINE_SYSTEM_ID, b"widevine"),
                    test_pssh(PLAYREADY_SYSTEM_ID, b"playready"),
                ],
                "pssh を映像、音声の順の和集合にすること"
            );
            // 音声の CMAF Header の sample entry と tenc も引き継ぐ
            let audio = recorded
                .samples
                .iter()
                .find(|sample| sample.kind == TrackKind::Audio)
                .expect("音声の sample を読めること");
            let entry = audio
                .sample_entry
                .as_ref()
                .expect("音声の最初の sample は sample entry を持つこと");
            let SampleEntry::Enca(enca_box) = entry else {
                panic!("保護された音声の sample entry は enca であること: {entry:?}");
            };
            let tenc = enca_box
                .sinf_box
                .schi_box
                .as_ref()
                .and_then(|schi_box| schi_box.tenc_box.as_ref())
                .expect("tenc を持つこと");
            assert_eq!(
                tenc.default_per_sample_iv_size, 8,
                "音声の per-sample IV サイズを引き継ぐこと"
            );
            assert_eq!(tenc.default_kid, TEST_KID, "音声の KID を引き継ぐこと");
            std::fs::remove_file(&path).ok();

            // 同一の pssh を持つ track が複数ある場合は、box の bytes が同じものを重複させない
            let (video_init, _) = protected_video_init();
            let protected_video = Arc::new(
                crate::locmaf::decode_init_segment(&video_init, TrackRole::Video, TEST_CODEC)
                    .expect("保護された映像の CMAF Header を解析できること"),
            );
            let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
            let infos = vec![encrypted_info(vec![2; 8], Vec::new())];
            let (audio_init, _) = build_init_and_chunks_with_encryption_for_test(
                TrackKind::Audio,
                &entry,
                vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
                &[(true, b"audio")],
                &infos,
            );
            let protected_audio = Arc::new(
                crate::locmaf::decode_init_segment(&audio_init, TrackRole::Audio, "opus")
                    .expect("保護された音声の CMAF Header を解析できること"),
            );
            let path = output_path("dedupe");
            std::fs::remove_file(&path).ok();
            let config = test_config_with_mp4(&path);
            let (recorder, sender) = start_media_recorder(
                &config,
                true,
                &Some(video_info(Some(protected_video), true)),
                &Some(audio_info(Some(protected_audio), true)),
                Some((48_000, 1)),
                Some("opus"),
            )
            .expect("録画を開始できること");
            let sender = sender.expect("送り口があること");
            sender.fragmented_chunk(
                TrackId::Video,
                TIMESCALE,
                vec![FragmentedSample {
                    timestamp: 0,
                    duration: SAMPLE_DURATION,
                    keyframe: true,
                    data: KEYFRAME.to_vec(),
                    encryption_info: Some(encrypted_info(vec![1; 8], Vec::new())),
                }],
            );
            sender.fragmented_chunk(
                TrackId::Audio,
                AUDIO_TIMESCALE,
                vec![FragmentedSample {
                    timestamp: 0,
                    duration: AUDIO_DURATION,
                    keyframe: true,
                    data: b"audio".to_vec(),
                    encryption_info: Some(encrypted_info(vec![2; 8], Vec::new())),
                }],
            );
            recorder
                .expect("録画器があること")
                .finish()
                .expect("録画を確定できること");
            let recorded = read_fmp4_file(&path);
            assert_eq!(
                recorded.pssh_boxes,
                vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
                "同一の pssh を重複させないこと"
            );
            std::fs::remove_file(&path).ok();
        }

        /// 保護された LOCMAF の映像を CENC のメタデータ付きで録画すること
        ///
        /// draft-einarsson-moq-locmaf-02 §15.8: 再構成した `senc` / `saiz` / `saio` を demux
        /// した `Sample::encryption_info` をそのまま録画に使う。録画した fMP4 を読み戻し、
        /// IV と sub-sample map、sample entry の `tenc` が入力と同じであることを確かめる。
        #[tokio::test(flavor = "multi_thread")]
        async fn protected_locmaf_video_samples_are_recorded_with_cenc_metadata() {
            let (track, payloads, source) = build_protected_video_track();
            let pssh = test_pssh(WIDEVINE_SYSTEM_ID, b"widevine");
            let path = output_path("video-cenc");
            std::fs::remove_file(&path).ok();
            let recorder = Recorder::start(
                path.clone(),
                Setup {
                    video: Some(VideoSetup {
                        codec: TEST_CODEC.to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: Some(track.sample_entry().clone()),
                    }),
                    audio: None,
                    fragmented: true,
                    pssh_boxes: vec![pssh.clone()],
                },
            )
            .expect("録画を開始できること");
            let recorder_sender = recorder.sender();

            let (frame_tx, frame_rx) = std::sync::mpsc::channel();
            let display_backlog = std::sync::atomic::AtomicI64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let decode_order =
                std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
            let delivery_order =
                std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
            let last_received_locations =
                std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
            let sink = FrameSink {
                frame_tx: &frame_tx,
                display_backlog: &display_backlog,
            };
            let delivery = VideoObjectDelivery {
                video_decode_order: &decode_order,
                video_delivery_order: &delivery_order,
                sink: &sink,
                recorder: Some(&recorder_sender),
                last_received_locations: &last_received_locations,
                termination_tx: &termination_tx,
            };
            let unsupported = crate::locmaf::LocmafUnsupportedTrack::new();
            let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));

            assert!(
                track.is_protected(),
                "この fixture が保護された track であること"
            );
            // 保護された track は復号器を作らず (呼び出し側がデコーダを渡さない)、
            // 復号も frame の送出も行わない。ここでは配送関数に `None` のデコーダを渡して
            // 録画と frame 非送出を固定し、デコーダを作らないこと自体は
            // `protected_video_track_skips_the_decoder` で固定する
            for (index, payload) in payloads.iter().enumerate() {
                let result = deliver_locmaf_video_object(
                    10,
                    index as u64,
                    None,
                    payload,
                    &mut receiver,
                    None,
                    &delivery,
                    &unsupported,
                )
                .await;
                assert_eq!(
                    result,
                    VideoDelivery::Delivered(0),
                    "保護された track はフレームを送出しないこと"
                );
            }
            assert!(
                frame_rx.try_iter().next().is_none(),
                "保護された track のフレームを frame_tx へ送出しないこと"
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反としてセッション終了を依頼しないこと"
            );

            recorder.finish().expect("録画を確定できること");
            let recorded = read_fmp4_file(&path);
            assert_eq!(
                recorded.tracks,
                vec![TrackKind::Video],
                "映像を録画すること"
            );
            assert_eq!(recorded.pssh_boxes, vec![pssh], "pssh を引き継ぐこと");
            assert_eq!(recorded.samples.len(), 2, "2 sample を録画すること");
            assert_eq!(
                recorded.samples[0].encryption_info.as_ref(),
                Some(&source[0]),
                "1 つ目の sample の IV と sub-sample map が入力と同じであること"
            );
            assert_eq!(
                recorded.samples[1].encryption_info.as_ref(),
                Some(&source[1]),
                "2 つ目の sample の IV と sub-sample map が入力と同じであること"
            );
            let entry = recorded.samples[0]
                .sample_entry
                .as_ref()
                .expect("最初の sample は CMAF Header の sample entry を持つこと");
            let SampleEntry::Encv(encv_box) = entry else {
                panic!("保護された映像の sample entry は encv であること: {entry:?}");
            };
            let tenc = encv_box
                .sinf_box
                .schi_box
                .as_ref()
                .and_then(|schi_box| schi_box.tenc_box.as_ref())
                .expect("tenc を持つこと");
            assert_eq!(
                tenc.default_per_sample_iv_size, 8,
                "入力の tenc の per-sample IV サイズを引き継ぐこと"
            );
            assert_eq!(tenc.default_kid, TEST_KID, "入力の KID を引き継ぐこと");
            std::fs::remove_file(&path).ok();
        }

        /// 保護された LOCMAF の音声を CENC のメタデータ付きで録画すること
        #[tokio::test(flavor = "multi_thread")]
        async fn protected_locmaf_audio_samples_are_recorded_with_cenc_metadata() {
            let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
            let infos = vec![encrypted_info(vec![3; 8], Vec::new())];
            let chunks: [(bool, &[u8]); 1] = [(true, b"audio")];
            let (track, _, source) = build_protected_track(
                TrackRole::Audio,
                TrackKind::Audio,
                "opus",
                &entry,
                vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
                &chunks,
                &infos,
            );
            let cencs: Vec<Option<shiguredo_moqt::locmaf::LocmafCenc>> = source
                .iter()
                .map(|info| locmaf_cenc_from_encryption_infos(std::slice::from_ref(info)))
                .collect();
            let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
            let track = Arc::new(track);

            let path = output_path("audio-cenc");
            std::fs::remove_file(&path).ok();
            let recorder = Recorder::start(
                path.clone(),
                Setup {
                    video: None,
                    audio: Some(AudioSetup {
                        sample_rate: 48_000,
                        channels: 1,
                        codec: "opus".to_string(),
                        sample_entry: Some(track.sample_entry().clone()),
                    }),
                    fragmented: true,
                    pssh_boxes: vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
                },
            )
            .expect("録画を開始できること");
            let recorder_sender = recorder.sender();

            let (audio_tx, audio_rx) = super::test_audio_channel();
            let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
            let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
            let catch_up = std::sync::Mutex::new(
                shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new(),
            );
            let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
            let delivery = super::test_audio_delivery(
                &audio_tx,
                &audio_config_validated_generation,
                1,
                &termination_tx,
                &catch_up,
                &delivery_order,
                Some(&recorder_sender),
            );
            let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));
            let samples = match receiver.accept_object(0, &payloads[0]) {
                LocmafObjectOutcome::Samples(samples) => samples,
                other => panic!("LOCMAF の音声 Object から sample を取り出せること: {other:?}"),
            };
            // 保護された track は復号器を持たない。録画だけを行う
            let ok = delivery
                .deliver_locmaf_object(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    &samples,
                    TIMESCALE,
                    None,
                )
                .await;
            assert!(ok, "音声の配送を継続すること");
            assert!(
                audio_rx.try_recv().is_err(),
                "保護された track の音声フレームを送出しないこと"
            );
            assert!(
                termination_rx.try_recv().is_err(),
                "書式違反としてセッション終了を依頼しないこと"
            );

            recorder.finish().expect("録画を確定できること");
            let recorded = read_fmp4_file(&path);
            assert_eq!(
                recorded.tracks,
                vec![TrackKind::Audio],
                "音声を録画すること"
            );
            assert_eq!(
                recorded.samples[0].encryption_info.as_ref(),
                Some(&source[0]),
                "音声の IV が入力と同じであること"
            );
            let entry = recorded.samples[0]
                .sample_entry
                .as_ref()
                .expect("最初の sample は CMAF Header の sample entry を持つこと");
            assert!(
                matches!(entry, SampleEntry::Enca(_)),
                "保護された音声の sample entry は enca であること: {entry:?}"
            );
            std::fs::remove_file(&path).ok();
        }
    }
}
