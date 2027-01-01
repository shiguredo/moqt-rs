//! publisher 側の MSF カタログ組み立て (draft-ietf-moq-msf-02 §5 (Catalog))
//!
//! 映像 / 音声トラックの情報から `MsfCatalog` を組み立てる。§5.2 の各フィールド
//! (role / codec / 解像度 / ビットレート / targetLatency / renderGroup /
//! packagingMetadata / maxGopDuration / maxGroupDuration) を載せ、Object で初期化データを
//! 送るトラックには initDataList の `object-property` entry を指す initRef を付ける。
//! LOCMAF packaging のトラックには、CMAF Header (ftyp + moov) を `inline` の initDataList
//! entry として運び、`packagingMetadata` に version を載せる
//! (draft-einarsson-moq-locmaf-02 §5 / §6)。
//! CENC で保護されたトラックでは、DRM システムごとの `contentProtections` entry を root に
//! 載せ、track の `contentProtectionRefIDs` から参照する (draft-ietf-moq-cmsf-02 §5.2)。
//!
//! Sans I/O である。送信は行わず、カタログの組み立てと JSON へのエンコードだけを行う。
//! 送信は呼び出し側が担う。

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::error::MessageError;
use crate::loc::{PROP_AUDIO_CONFIG, PROP_VIDEO_CONFIG};
use crate::locmaf::LOCMAF_VERSION;
use crate::msf::{
    CmsfContentProtection, CmsfEmsg, MSF_VERSION, MsfAuthInfo, MsfCatalog, MsfCatalogDocument,
    MsfCompression, MsfDependency, MsfInitData, MsfInitDataKind, MsfPackaging, MsfTrack,
    StreamMapping,
};
use base64ct::{Base64, Encoding};

/// 映像トラックの role (draft-ietf-moq-msf-02 §5.2.7 (Track role) Table 10)
const MSF_ROLE_VIDEO: &str = "video";

/// 音声トラックの role (draft-ietf-moq-msf-02 §5.2.7 (Track role) Table 10)
const MSF_ROLE_AUDIO: &str = "audio";

/// C4M (CAT) の認可 scheme 名 (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) Table 10)
const MSF_AUTH_SCHEME_CAT: &str = "cat";

/// 視聴側の URI の予約 fragment パラメータ `cat` を指す変数参照
///
/// draft-ietf-moq-msf-02 §5.2.43 (Token Delivery via URI) / §5.4 (Variable Substitution)。
/// `authInfo` の値は scheme 固有の JSON 値であるため、JSON 文字列として持つ。
/// moq-pub は未解決の参照を載せたまま送り、受信側が URI fragment で解決する。
const CAT_AUTH_INFO_VALUE: &str = "\"%cat%\"";

/// 映像の Video Config を指す initDataList entry の id
///
/// draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List): id は catalog の中で一意である。
const VIDEO_CONFIG_INIT_DATA_ID: &str = "video-config";

/// 音声の Audio Config を指す initDataList entry の id
const AUDIO_CONFIG_INIT_DATA_ID: &str = "audio-config";

/// 映像の CMAF Header (ftyp + moov) を運ぶ initDataList entry の id
///
/// draft-einarsson-moq-locmaf-02 §6: LOCMAF の CMAF Header は initRef から参照する
/// initDataList entry で運ぶ。id は catalog の中で一意である。
const VIDEO_INIT_DATA_ID: &str = "video-init";

/// 音声の CMAF Header (ftyp + moov) を運ぶ initDataList entry の id
const AUDIO_INIT_DATA_ID: &str = "audio-init";

/// 映像トラックの catalog 情報
pub struct VideoTrackParams<'a> {
    pub track_name: &'a str,
    pub namespace: &'a str,
    /// このトラックの packaging
    ///
    /// `loc` / `cmaf` / `locmaf` を扱う。それ以外の値はこの publisher が扱わないため
    /// エラーになる。
    pub packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) の生 bytes
    ///
    /// `cmaf` と `locmaf` では必須で、`inline` の initDataList entry として Base64 で運ぶ。
    /// `loc` では使わないため `None` にする。
    pub init_segment: Option<&'a [u8]>,
    /// RFC 6381 形式の codec 文字列 (例: `av01.0.08M.08`)
    pub codec: &'a str,
    pub width: u32,
    pub height: u32,
    /// フレームレート
    ///
    /// `loc` と `cmaf` では `framerate` として載せる (draft-ietf-moq-cmsf-02 §3.7.2
    /// Table 3 は cmaf の video に framerate を要求する)。`locmaf` では載せない
    /// (draft-einarsson-moq-locmaf-02 §5 は cmaf と同じ packaging に従うと定め、
    /// framerate は optional である)。入力から求められない場合は `None`。
    pub fps: Option<u32>,
    /// 単位は kbps。
    pub bitrate: u32,
    /// 映像トラックの最大 Group 長 (ms)
    ///
    /// `maxGopDuration` と `maxGroupDuration` の両方に同じ値を載せる。この publisher は
    /// Group を 1 キーフレーム間隔で進めるため、Group = 1 GOP が成り立つ
    /// (draft-ietf-moq-msf-02 §5.2.25 (Maximum GOP Duration) / §5.2.26 (Maximum Group
    /// Duration))。Group 長を宣言しない経路 (MP4 パススルーは MP4 のキーフレームで
    /// Group が進む) では `None` とし、どちらのフィールドも載せない。
    pub max_group_duration_ms: Option<u64>,
    /// `loc` / `cmaf` packaging の Object を MOQT Stream へ割り当てるモード
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging
    /// metadata) と draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) / §3.7.3 (Packaging
    /// metadata): `packagingMetadata` の `streamMapping` キーで per-track に通知する。
    pub stream_mapping: StreamMapping,
    /// キーフレームの Object に Video Config (VIDEO_CONFIG Object property) を載せるか
    ///
    /// 載せる track には、draft-ietf-moq-msf-02 §12.2 (Initialization properties) の MUST に
    /// 従い、type `object-property` の initDataList entry を指す initRef を載せる。
    pub video_config_in_objects: bool,
    /// このトラックが参照する Content Protection エントリの `refID`
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 保護された track は
    /// root の `contentProtections` の entry を `refID` で参照する。平文の track は `None`。
    pub content_protection_ref_ids: Option<Vec<String>>,
}

/// 音声トラックの catalog 情報
pub struct AudioTrackParams<'a> {
    pub track_name: &'a str,
    pub namespace: &'a str,
    /// このトラックの packaging
    ///
    /// `loc` / `cmaf` / `locmaf` を扱う。それ以外の値はこの publisher が扱わないため
    /// エラーになる。
    pub packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) の生 bytes
    ///
    /// `cmaf` と `locmaf` では必須で、`inline` の initDataList entry として Base64 で運ぶ。
    /// `loc` では使わないため `None` にする。
    pub init_segment: Option<&'a [u8]>,
    /// RFC 6381 形式の codec 文字列 (例: `opus`)
    pub codec: &'a str,
    /// サンプリングレート Hz
    pub samplerate: u32,
    /// MSF の channelConfig (mono = "1" / stereo = "2")
    /// draft-ietf-moq-msf-02 §5.2.30 (Channel configuration)
    pub channel_config: &'a str,
    /// 単位は kbps。
    pub bitrate: u32,
    /// Object に Audio Config (AUDIO_CONFIG Object property) を載せるか
    ///
    /// 載せる track には、draft-ietf-moq-msf-02 §12.2 (Initialization properties) の MUST に
    /// 従い、type `object-property` の initDataList entry を指す initRef を載せる。
    pub audio_config_in_objects: bool,
    /// このトラックが参照する Content Protection エントリの `refID`
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 保護された track は
    /// root の `contentProtections` の entry を `refID` で参照する。平文の track は `None`。
    pub content_protection_ref_ids: Option<Vec<String>>,
}

/// cmaf の映像 track に載せる Event Message の宣言
///
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): cmaf の track は `emsg` に
/// `schemeIdUri` と任意の `value` を持つ entry を宣言し、track が運び得る Event Message
/// box の `scheme_id_uri` と `value` を購読者へ示す。この builder は映像 track に 1 entry
/// だけを載せる。
#[derive(Debug, Clone, Copy)]
pub struct CatalogEmsgParams<'a> {
    /// Event Message box の `scheme_id_uri` と照合する `schemeIdUri`
    pub scheme_id_uri: &'a str,
    /// Event Message box の `value` と照合する `value`
    ///
    /// `None` は任意の `value` に一致する entry としてカタログに書かれる。
    pub value: Option<&'a str>,
}

/// イベントタイムライン track の catalog 情報
///
/// draft-ietf-moq-msf-02 §8.3 (Event Timeline Catalog requirements): event timeline track は
/// `packaging` を `eventtimeline` にし、`eventType` で data の構造を宣言する。timeline が
/// media track を参照する場合は `depends` にその track を列挙する。
///
/// draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements): SAP Type timeline
/// track は `eventType` を `CMSF_SAP_TYPE_EVENT_TYPE` にし、`depends` に対象 media track 名
/// ちょうど 1 要素を持たなければならない。この場合は `event_type` に
/// `CMSF_SAP_TYPE_EVENT_TYPE` を、`depends` に `[MsfDependency::TrackName(media_track_name)]`
/// を渡す。
///
/// event timeline track には codec / role / initRef を載せない。`targetLatency` と
/// `renderGroup` もこの構造体からは設定しない。
pub struct EventTimelineTrackParams<'a> {
    /// イベントタイムライン track の名前
    pub track_name: &'a str,
    /// イベントタイムライン track の namespace
    pub namespace: &'a str,
    /// イベントの type と data の構造を示す `eventType`
    pub event_type: &'a str,
    /// timeline が参照する track の依存関係
    ///
    /// SAP Type timeline では対象 media track 名 1 要素だけを渡す。event timeline の
    /// `depends` は media timeline を参照する場合に必要であり (MSF-02 §8.3)、
    /// 参照しない event timeline では空でもよい。
    pub depends: &'a [MsfDependency],
    /// live 配信の track か
    ///
    /// `MsfTrack::is_live` にそのまま使う。SAP Type timeline を VOD 用に作る場合は `false` に
    /// できる。
    pub is_live: bool,
}

/// publisher が音声・映像の両トラックへ共通で載せる同期用のメタデータ
///
/// 音声と映像を同じ時間軸で再生するため、両トラックへ同じ値を載せる。
/// draft-ietf-moq-msf-02 §5.2.9 (Target latency) は同じ render group のトラックに
/// 同一の targetLatency を MUST で求める。
#[derive(Debug, Clone, Copy)]
pub struct CatalogSyncParams {
    /// レンダーグループ
    ///
    /// 同じ値を持つトラックは同時に再生する (draft-ietf-moq-msf-02 §5.2.12)。
    pub render_group: u64,
    /// ターゲットレイテンシ (ms)
    ///
    /// 符号化した時刻から表示するまでのずれ (draft-ietf-moq-msf-02 §5.2.9)。
    pub target_latency_ms: u64,
}

/// SETUP に載せる C4M 認可トークンから、catalog の track に載せる authInfo を決める
///
/// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) / §11.5.1 (Discovering Authorization
/// Requirements): authInfo の存在は「この track の購読には認可トークンが必要」という
/// 視聴側へのシグナルであり、視聴側はこれを見てトークンの提示を決める。
///
/// - C4M トークン (Token Type CAT) が指定されているときだけ `{"cat": "%cat%"}`
/// - 値はトークンそのものではなく、視聴側の URI の fragment の `cat` を指す変数参照にする
///   (§5.2.43)。catalog は全ての視聴者に届き、配信者のトークンは PUBLISH の権限を含むため
/// - トークンが無いときは `None` (authInfo を載せない)
///
/// 本 example は `cat` のトークンを常に Token Type CAT (0x01) として SETUP に載せるため
/// (`tokio_moq::build_setup_options`)、ここでは有無だけを見る。
fn auth_info_for_cat_tokens(cat_tokens: &[Vec<u8>]) -> Option<Vec<MsfAuthInfo>> {
    if cat_tokens.is_empty() {
        return None;
    }
    Some(vec![MsfAuthInfo {
        scheme: MSF_AUTH_SCHEME_CAT.to_string(),
        value_raw: CAT_AUTH_INFO_VALUE.as_bytes().to_vec(),
    }])
}

/// video / audio のパラメータから MSF カタログを構築する
///
/// video / audio のいずれも指定されない場合は、トラックを 1 つも持たないカタログになるため
/// 構築せずにエラーを返す。
/// `auth_info` は track 単位のフィールドのため、載せるときは全ての track に同じ値を載せる
/// (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))。
/// `content_protections` はカタログ全体の値であり、track には `refID` だけを載せる
/// (draft-ietf-moq-cmsf-02 §5.2.1 / §5.2.2)。
/// draft-ietf-moq-msf-02 §5 (Catalog)
fn build_catalog(
    video: Option<&VideoTrackParams<'_>>,
    audio: Option<&AudioTrackParams<'_>>,
    sync: CatalogSyncParams,
    auth_info: Option<&[MsfAuthInfo]>,
    content_protections: &[CmsfContentProtection],
) -> Result<MsfCatalogDocument, MessageError> {
    build_catalog_with_event_timelines_and_emsg(
        video,
        audio,
        &[],
        sync,
        auth_info,
        content_protections,
        None,
    )
}

/// video / audio / event timeline のパラメータから MSF カタログを構築する
///
/// event timeline track は video / audio の後に `tracks` へ追加する。video / audio も
/// event timeline も 1 つも指定されない場合はエラーを返す。
///
/// `auth_info` は track 単位のフィールドのため、event timeline track を含む全ての track に
/// 同じ値を載せる (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))。
/// event timeline track の catalog 要件は MSF-02 §8.3 (Event Timeline Catalog requirements) と
/// CMSF-02 §3.8.2 (SAP Type timeline catalog requirements) が定める。builder は
/// `packaging` を `eventtimeline` にし、codec / role / initRef を載せずに track を組み立て、
/// 最終的な検証は `MsfCatalogDocument::encode` が行う。
/// `emsg` を指定したときは cmaf の映像 track にだけ `emsg` の宣言を載せる。cmaf 以外の
/// 映像 track または映像 track の無いカタログではエラーを返す。
fn build_catalog_with_event_timelines_and_emsg(
    video: Option<&VideoTrackParams<'_>>,
    audio: Option<&AudioTrackParams<'_>>,
    event_timelines: &[EventTimelineTrackParams<'_>],
    sync: CatalogSyncParams,
    auth_info: Option<&[MsfAuthInfo]>,
    content_protections: &[CmsfContentProtection],
    emsg: Option<CatalogEmsgParams<'_>>,
) -> Result<MsfCatalogDocument, MessageError> {
    if emsg.is_some() && video.is_none() {
        return Err(MessageError::InvalidCatalog(
            "emsg requires a video track".to_string(),
        ));
    }
    let mut tracks = Vec::new();
    // draft-ietf-moq-msf-02 §12.2 (Initialization properties): 初期化データを Object property で
    // 送る track は、type `object-property` の initDataList entry を指す initRef を持たなければ
    // ならない (MUST)。この publisher は Video Config / Audio Config を Object property で送り、
    // track の途中で変わり得るものとして扱う (Track property では送らない)
    let mut init_data_list = Vec::new();

    if let Some(v) = video {
        if emsg.is_some() && !matches!(v.packaging, MsfPackaging::Cmaf) {
            return Err(MessageError::InvalidCatalog(format!(
                "track '{}' MUST use packaging 'cmaf' when emsg is declared",
                v.track_name
            )));
        }
        let mut track = MsfTrack::new(v.track_name.to_string(), v.packaging, true);
        track.namespace = Some(v.namespace.to_string());
        // draft-ietf-moq-msf-02 §5.2.7 (Track role) Table 10 の予約 role を載せる。
        // 受信側は codec だけでなく role からも content の種別を判定できる
        track.role = Some(MSF_ROLE_VIDEO.to_string());
        track.codec = Some(v.codec.to_string());
        track.width = Some(v.width as u64);
        track.height = Some(v.height as u64);
        track.bitrate = Some(v.bitrate as u64 * 1000);
        track.target_latency = Some(sync.target_latency_ms);
        track.render_group = Some(sync.render_group);
        track.auth_info = auth_info.map(|infos| infos.to_vec());
        // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 保護された
        // track だけが root の entry を参照する。平文の track では None のままにする。
        track.content_protection_ref_ids = v.content_protection_ref_ids.clone();
        match v.packaging {
            MsfPackaging::Loc => {
                track.framerate = v.fps.map(f64::from);
                // Group 長の宣言。Group = 1 GOP のため maxGopDuration (§5.2.25) と
                // maxGroupDuration (§5.2.26) に同じ値を載せる。購読者はバッファ量の見積もりに使う
                track.max_gop_duration = v.max_group_duration_ms;
                track.max_group_duration = v.max_group_duration_ms;
                // draft-ietf-moq-msf-02 §4.1.1 / §5.2.5: LOC packaging の Object から MOQT Stream
                // への割り当てモードを per-track に通知する。キーが無い場合は `group` と仮定される
                // ため、`group` でも publisher が選んだモードを明示する
                track.packaging_metadata =
                    Some(format!("streamMapping={}", v.stream_mapping.as_str()));
                if v.video_config_in_objects {
                    track.init_ref = Some(VIDEO_CONFIG_INIT_DATA_ID.to_string());
                    init_data_list.push(object_property_init_data(
                        VIDEO_CONFIG_INIT_DATA_ID,
                        PROP_VIDEO_CONFIG,
                    ));
                }
            }
            MsfPackaging::Locmaf => {
                // draft-einarsson-moq-locmaf-02 §5: locmaf の track は packagingMetadata に
                // version キーを MUST で持つ。streamMapping は定義されないため載せない。
                // framerate / maxGopDuration / maxGroupDuration は cmaf と同じく optional であり、
                // この publisher は CMAF Header から framerate を求めないため載せない。
                track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
                // draft-einarsson-moq-locmaf-02 §5 / §6: 全 role で initRef が必須で、
                // 参照先の entry の type は問わない。CMAF Header を inline の entry で運ぶ。
                let init_segment = v.init_segment.ok_or_else(|| {
                    MessageError::InvalidCatalog(format!(
                        "track '{}' with packaging 'locmaf' MUST carry the CMAF Header",
                        v.track_name
                    ))
                })?;
                track.init_ref = Some(VIDEO_INIT_DATA_ID.to_string());
                init_data_list.push(inline_init_data(VIDEO_INIT_DATA_ID, init_segment));
            }
            MsfPackaging::Cmaf => {
                // draft-ietf-moq-cmsf-02 §3.1 (Initialization headers): cmaf の track は
                // initRef を必須とし、参照先の initDataList entry は inline または
                // track-property でなければならない。この publisher は CMAF Header
                // (ftyp + moov) を inline の entry で運ぶ。
                // §3.5 / §3.7.3: packagingMetadata の streamMapping で Object の
                // Subgroup 割り当てを通知する。group のときは省略できるが、loc と同じく
                // 明示する。
                track.framerate = v.fps.map(f64::from);
                track.max_gop_duration = v.max_group_duration_ms;
                track.max_group_duration = v.max_group_duration_ms;
                track.packaging_metadata =
                    Some(format!("streamMapping={}", v.stream_mapping.as_str()));
                let init_segment = v.init_segment.ok_or_else(|| {
                    MessageError::InvalidCatalog(format!(
                        "track '{}' with packaging 'cmaf' MUST carry the CMAF Header",
                        v.track_name
                    ))
                })?;
                track.init_ref = Some(VIDEO_INIT_DATA_ID.to_string());
                init_data_list.push(inline_init_data(VIDEO_INIT_DATA_ID, init_segment));
                if let Some(emsg) = emsg {
                    track.emsg = Some(vec![CmsfEmsg {
                        scheme_id_uri: emsg.scheme_id_uri.to_string(),
                        value: emsg.value.map(str::to_string),
                    }]);
                }
            }
            other => {
                return Err(MessageError::InvalidCatalog(format!(
                    "track '{}' uses packaging '{other:?}' which this catalog builder does not support",
                    v.track_name
                )));
            }
        }
        tracks.push(track);
    }

    if let Some(a) = audio {
        let mut track = MsfTrack::new(a.track_name.to_string(), a.packaging, true);
        track.namespace = Some(a.namespace.to_string());
        // draft-ietf-moq-msf-02 §5.2.7 (Track role) Table 10 の予約 role を載せる。
        // 受信側は codec だけでなく role からも content の種別を判定できる
        track.role = Some(MSF_ROLE_AUDIO.to_string());
        track.codec = Some(a.codec.to_string());
        track.samplerate = Some(a.samplerate as u64);
        track.channel_config = Some(a.channel_config.to_string());
        track.bitrate = Some(a.bitrate as u64 * 1000);
        track.target_latency = Some(sync.target_latency_ms);
        track.render_group = Some(sync.render_group);
        track.auth_info = auth_info.map(|infos| infos.to_vec());
        // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 保護された
        // 音声 track も映像と同じく root の entry を refID で参照する
        track.content_protection_ref_ids = a.content_protection_ref_ids.clone();
        match a.packaging {
            MsfPackaging::Loc => {
                if a.audio_config_in_objects {
                    track.init_ref = Some(AUDIO_CONFIG_INIT_DATA_ID.to_string());
                    init_data_list.push(object_property_init_data(
                        AUDIO_CONFIG_INIT_DATA_ID,
                        PROP_AUDIO_CONFIG,
                    ));
                }
            }
            MsfPackaging::Locmaf => {
                // 映像と同じく、CMAF Header を inline の initDataList entry で運ぶ
                // (draft-einarsson-moq-locmaf-02 §5 / §6)。
                track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
                let init_segment = a.init_segment.ok_or_else(|| {
                    MessageError::InvalidCatalog(format!(
                        "track '{}' with packaging 'locmaf' MUST carry the CMAF Header",
                        a.track_name
                    ))
                })?;
                track.init_ref = Some(AUDIO_INIT_DATA_ID.to_string());
                init_data_list.push(inline_init_data(AUDIO_INIT_DATA_ID, init_segment));
            }
            MsfPackaging::Cmaf => {
                // draft-ietf-moq-cmsf-02 §3.1: 音声の cmaf の track も inline の initDataList
                // entry を initRef から指す。音声 track は常に group の stream mapping で
                // 送るため packagingMetadata は載せない (既定の group)。
                let init_segment = a.init_segment.ok_or_else(|| {
                    MessageError::InvalidCatalog(format!(
                        "track '{}' with packaging 'cmaf' MUST carry the CMAF Header",
                        a.track_name
                    ))
                })?;
                track.init_ref = Some(AUDIO_INIT_DATA_ID.to_string());
                init_data_list.push(inline_init_data(AUDIO_INIT_DATA_ID, init_segment));
            }
            other => {
                return Err(MessageError::InvalidCatalog(format!(
                    "track '{}' uses packaging '{other:?}' which this catalog builder does not support",
                    a.track_name
                )));
            }
        }
        tracks.push(track);
    }

    for event_timeline in event_timelines {
        let mut track = MsfTrack::new(
            event_timeline.track_name.to_string(),
            MsfPackaging::EventTimeline,
            event_timeline.is_live,
        );
        track.namespace = Some(event_timeline.namespace.to_string());
        track.event_type = Some(event_timeline.event_type.to_string());
        track.depends = event_timeline.depends.to_vec();
        track.auth_info = auth_info.map(|infos| infos.to_vec());
        tracks.push(track);
    }

    if tracks.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "catalog must contain at least one track".to_string(),
        ));
    }

    Ok(MsfCatalogDocument::Full(MsfCatalog {
        version: MSF_VERSION.to_string(),
        generated_at: None,
        is_complete: false,
        tracks,
        publish_tracks: Vec::new(),
        removed_tracks: Default::default(),
        init_data_list,
        content_protections: content_protections.to_vec(),
    }))
}

/// Object property で送る初期化データを指す initDataList entry を作る
///
/// draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List) Table 3: type `object-property` の
/// data は Object property type の hex notation である。
fn object_property_init_data(id: &str, property_type: u64) -> MsfInitData {
    MsfInitData {
        id: id.to_string(),
        kind: MsfInitDataKind::ObjectProperty,
        data: format!("0x{property_type:02X}"),
    }
}

/// CMAF Header (ftyp + moov) を運ぶ inline の initDataList entry を作る
///
/// draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List) Table 3: type `inline` の data は
/// Base64 (RFC 4648 §4) である。decode 側 (`src/msf.rs` の `base64_decode`) と同じ標準の
/// alphabet を使う。
fn inline_init_data(id: &str, init_segment: &[u8]) -> MsfInitData {
    MsfInitData {
        id: id.to_string(),
        kind: MsfInitDataKind::Inline,
        data: Base64::encode_string(init_segment),
    }
}

/// MSF カタログの JSON を組み立てる
///
/// track の authInfo は渡した C4M 認可トークンから作るため、GOAWAY 移行で移行先の `cat` が
/// 変わったときは新しいトークンで呼び直す
/// (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) / §5.2.43 (Token Delivery via URI))。
/// `content_protections` はカタログ root に載せる Content Protection であり、保護された
/// track を持つ配信だけが空でない値を持つ (draft-ietf-moq-cmsf-02 §5.2.1)。
/// event timeline track を含めない場合はこの関数を使う。含める場合は
/// [`build_catalog_json_with_event_timelines`] を使う。
/// 送信は行わない (送信は呼び出し側が担う)。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
/// draft-ietf-moq-msf-02 §5 (Catalog)
pub fn build_catalog_json(
    video: Option<&VideoTrackParams<'_>>,
    audio: Option<&AudioTrackParams<'_>>,
    sync: CatalogSyncParams,
    cat_tokens: &[Vec<u8>],
    content_protections: &[CmsfContentProtection],
) -> Result<Vec<u8>, MessageError> {
    let auth_info = auth_info_for_cat_tokens(cat_tokens);
    let catalog = build_catalog(
        video,
        audio,
        sync,
        auth_info.as_deref(),
        content_protections,
    )?;
    catalog.encode(MsfCompression::None)
}

/// 映像 track の cmaf に Event Message の宣言を載せた MSF カタログの JSON を組み立てる
///
/// 既存の [`build_catalog_json`] の引数を変えずに映像 track の `emsg` を設定する入口である。
/// `emsg` を指定するときは `video` が cmaf packaging でなければならず、音声 track には
/// `emsg` を載せない。`value` が `None` の entry は任意の value に一致する宣言として
/// カタログに書かれる。
///
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages)
pub fn build_catalog_json_with_emsg(
    video: Option<&VideoTrackParams<'_>>,
    audio: Option<&AudioTrackParams<'_>>,
    sync: CatalogSyncParams,
    cat_tokens: &[Vec<u8>],
    content_protections: &[CmsfContentProtection],
    emsg: Option<CatalogEmsgParams<'_>>,
) -> Result<Vec<u8>, MessageError> {
    let auth_info = auth_info_for_cat_tokens(cat_tokens);
    let catalog = build_catalog_with_event_timelines_and_emsg(
        video,
        audio,
        &[],
        sync,
        auth_info.as_deref(),
        content_protections,
        emsg,
    )?;
    catalog.encode(MsfCompression::None)
}

/// event timeline track を含む MSF カタログの JSON を組み立てる
///
/// 既存の [`build_catalog_json`] の引数を変えずに event timeline track を追加するための入口で
/// ある。`event_timelines` は video / audio の後に `tracks` へ追加する。SAP Type timeline
/// track を作る場合は、[`EventTimelineTrackParams`] の `event_type` に
/// `CMSF_SAP_TYPE_EVENT_TYPE` を、`depends` に `[MsfDependency::TrackName(media_track_name)]`
/// を渡し、`MsfCatalogDocument::encode` が `validate_cmsf_sap_timeline_track` の要件を検証する。
///
/// track の authInfo は `cat_tokens` から作るため、GOAWAY 移行で移行先の `cat` が変わったときは
/// 新しいトークンで呼び直す (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) /
/// §5.2.43 (Token Delivery via URI))。`content_protections` はカタログ root に載せる
/// Content Protection であり、event timeline track には `contentProtectionRefIDs` を載せない。
/// 送信は行わない (送信は呼び出し側が担う)。
/// draft-ietf-moq-msf-02 §5 (Catalog) / §8.3 (Event Timeline Catalog requirements)、
/// draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements)
pub fn build_catalog_json_with_event_timelines(
    video: Option<&VideoTrackParams<'_>>,
    audio: Option<&AudioTrackParams<'_>>,
    event_timelines: &[EventTimelineTrackParams<'_>],
    sync: CatalogSyncParams,
    cat_tokens: &[Vec<u8>],
    content_protections: &[CmsfContentProtection],
) -> Result<Vec<u8>, MessageError> {
    let auth_info = auth_info_for_cat_tokens(cat_tokens);
    let catalog = build_catalog_with_event_timelines_and_emsg(
        video,
        audio,
        event_timelines,
        sync,
        auth_info.as_deref(),
        content_protections,
        None,
    )?;
    catalog.encode(MsfCompression::None)
}

/// event timeline track と `emsg` の両方を含む MSF カタログの JSON を組み立てる
///
/// 既存の [`build_catalog_json`] / [`build_catalog_json_with_emsg`] /
/// [`build_catalog_json_with_event_timelines`] のシグネチャを変えずに、event timeline
/// track と cmaf 映像 track の `emsg` 宣言を同時に指定する入口である。
///
/// draft-ietf-moq-msf-02 §5 (Catalog) / §8.3 (Event Timeline Catalog requirements)、
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages) / §3.8.2 (SAP Type timeline catalog
/// requirements)
pub fn build_catalog_json_with_event_timelines_and_emsg(
    video: Option<&VideoTrackParams<'_>>,
    audio: Option<&AudioTrackParams<'_>>,
    event_timelines: &[EventTimelineTrackParams<'_>],
    sync: CatalogSyncParams,
    cat_tokens: &[Vec<u8>],
    content_protections: &[CmsfContentProtection],
    emsg: Option<CatalogEmsgParams<'_>>,
) -> Result<Vec<u8>, MessageError> {
    let auth_info = auth_info_for_cat_tokens(cat_tokens);
    let catalog = build_catalog_with_event_timelines_and_emsg(
        video,
        audio,
        event_timelines,
        sync,
        auth_info.as_deref(),
        content_protections,
        emsg,
    )?;
    catalog.encode(MsfCompression::None)
}

/// カタログトラックの publisher priority
///
/// draft-ietf-moq-msf-02 Appendix A.1.3: カタログトラックは記述する track より高い
/// publisher priority を持つこと (SHOULD)。MOQT §5.1 は値が小さいほど優先度が高いため、
/// media の既定値 128 より小さい 64 を使う。カタログの全送信経路がこの定数を参照する。
pub const CATALOG_PUBLISHER_PRIORITY: u8 = 64;

#[cfg(test)]
mod tests;
