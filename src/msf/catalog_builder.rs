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
/// `%cat%` の end-to-end な解決は、moq-sub に変数置換の呼び出し経路が無いため本実装の
/// 範囲外である (catalog は未解決の参照を載せたまま送る)。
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
mod tests {
    use super::*;
    use crate::msf::{CmsfDrmSystem, CmsfEmsg, CmsfScheme};
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    /// テストで使う AV1 の codec 文字列
    const TEST_AV1_CATALOG_CODEC_STRING: &str = "av01.0.08M.08";

    /// テストで使う Opus の codec 文字列
    const TEST_OPUS_CATALOG_CODEC_STRING: &str = "opus";

    /// テストで使う HEVC の codec 文字列
    const TEST_HEVC_CATALOG_CODEC_STRING: &str = "hvc1.1.6.L120.B0";

    const TEST_SYNC: CatalogSyncParams = CatalogSyncParams {
        render_group: 1,
        target_latency_ms: 200,
    };

    /// テストで使う AVC の codec 文字列
    ///
    /// カタログの構造だけを検証するテストは codec 文字列の値に依存しないため、
    /// プラットフォーム非依存のテスト用定数として持つ。
    const TEST_AVC_CATALOG_CODEC_STRING: &str = "avc1.640028";

    /// publisher が生成する video / audio の構成のカタログが encode に成功すること
    ///
    /// codec 文字列が audio / video と判定されること自体は、library 側の登録名テストで
    /// `av01.0.08M.08` / `opus` を含めて固定している。
    /// draft-ietf-moq-msf-02 §5.2.19 (Codec) / §5.2.23 (Maximum Bitrate)
    #[test]
    fn publisher_catalog_tracks_encode() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "2",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 128,
        };
        let catalog = build_catalog(Some(&video), Some(&audio), TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        catalog
            .encode(MsfCompression::None)
            .expect("publisher のカタログが encode に成功すること");
    }

    /// 音声と映像の renderGroup / targetLatency が同一値で載り、encode / decode を往復できること
    ///
    /// 受信側は同じ render group のトラックを同時に再生し、targetLatency ぶん遅らせて表示する。
    /// draft-ietf-moq-msf-02 §5.2.9 (Target latency) は同じ render group のトラックに同一の
    /// targetLatency を MUST で求める。§5.2.11 (Render group) は同じ値のトラックを
    /// 同時に再生する SHOULD を定める。
    #[test]
    fn publisher_catalog_sets_sync_metadata_on_both_tracks() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "1",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 64,
        };
        let catalog = build_catalog(Some(&video), Some(&audio), TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("publisher のカタログが encode に成功すること");
        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(full) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(full.tracks.len(), 2, "音声と映像の 2 トラックを持つこと");

        let video_track = &full.tracks[0];
        let audio_track = &full.tracks[1];
        assert_eq!(
            video_track.render_group,
            Some(TEST_SYNC.render_group),
            "映像に renderGroup が載ること"
        );
        assert_eq!(
            audio_track.render_group,
            Some(TEST_SYNC.render_group),
            "音声に renderGroup が載ること"
        );
        assert_eq!(
            video_track.render_group, audio_track.render_group,
            "音声と映像の renderGroup が同一値であること"
        );
        assert_eq!(
            video_track.target_latency,
            Some(TEST_SYNC.target_latency_ms),
            "映像に targetLatency が載ること"
        );
        assert_eq!(
            audio_track.target_latency,
            Some(TEST_SYNC.target_latency_ms),
            "音声に targetLatency が載ること"
        );
        assert_eq!(
            video_track.target_latency, audio_track.target_latency,
            "音声と映像の targetLatency が同一値であること"
        );
    }

    /// 映像トラックの packagingMetadata に選択した streamMapping を載せること
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging
    /// metadata): publisher が選んだモードを per-track に通知する。キーが無い場合は
    /// `group` と仮定されるため、`group` でも明示する。
    #[test]
    fn catalog_announces_the_video_stream_mapping() {
        for (mapping, expected) in [
            (StreamMapping::Group, "streamMapping=group"),
            (StreamMapping::Object, "streamMapping=object"),
        ] {
            let video = VideoTrackParams {
                track_name: "video",
                packaging: MsfPackaging::Loc,
                init_segment: None,
                namespace: "ns",
                codec: TEST_AV1_CATALOG_CODEC_STRING,
                width: 1920,
                height: 1080,
                fps: Some(30),
                bitrate: 5_000,
                max_group_duration_ms: None,
                stream_mapping: mapping,
                video_config_in_objects: true,
                content_protection_ref_ids: None,
            };
            let catalog = build_catalog(Some(&video), None, TEST_SYNC, None, &[])
                .expect("カタログを構築できること");
            let MsfCatalogDocument::Full(full) = catalog else {
                panic!("publisher は Full カタログを送ること");
            };
            let track = &full.tracks[0];
            assert_eq!(
                track.packaging_metadata.as_deref(),
                Some(expected),
                "video track の packagingMetadata に streamMapping を載せること: {mapping:?}"
            );
            assert_eq!(
                track.stream_mapping(),
                Ok(Some(mapping)),
                "載せた値を購読側の accessor で読み戻せること"
            );
        }
    }

    /// 映像トラックに maxGopDuration / maxGroupDuration を載せること
    ///
    /// Group は 1 キーフレーム間隔 = 1 GOP であるため、両方に同じ値を載せる。値は
    /// 時間ベースの判定が境界の 1 フレームぶん遅れ得ることを見込んだ Group 長 + 1 フレーム
    /// (30 fps / 2000 ms なら 2034 ms) である。Group 長を宣言できない経路ではどちらも
    /// 載せない。draft-ietf-moq-msf-02 §5.2.25 (Maximum GOP Duration) /
    /// §5.2.26 (Maximum Group Duration)
    #[test]
    fn publisher_catalog_sets_max_gop_and_group_duration() {
        let mut video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: Some(2_034),
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let catalog = build_catalog(Some(&video), None, TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("publisher のカタログが encode に成功すること");
        let MsfCatalogDocument::Full(full) =
            MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                .expect("encode したカタログを decode できること")
        else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            full.tracks[0].max_gop_duration,
            Some(2_034),
            "maxGopDuration を載せること"
        );
        assert_eq!(
            full.tracks[0].max_group_duration,
            Some(2_034),
            "maxGroupDuration に同じ値を載せること"
        );

        // Group 長を宣言できない経路 (MP4 パススルー) ではどちらも載せない
        video.max_group_duration_ms = None;
        let catalog = build_catalog(Some(&video), None, TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("publisher のカタログが encode に成功すること");
        let MsfCatalogDocument::Full(full) =
            MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                .expect("encode したカタログを decode できること")
        else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            full.tracks[0].max_gop_duration, None,
            "宣言しない場合は maxGopDuration を載せないこと"
        );
        assert_eq!(
            full.tracks[0].max_group_duration, None,
            "宣言しない場合は maxGroupDuration を載せないこと"
        );
    }

    /// `--audio-codec aac` の codec 文字列でも encode に成功すること
    ///
    /// `mp4a.40.2` が audio と判定されることは、library 側の登録名テストで固定している。
    /// AAC-LC の channelConfiguration は MSF の channelConfig と同じ値 (mono = 1 / stereo = 2) である。
    #[test]
    fn publisher_aac_audio_codec_encodes() {
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: "mp4a.40.2",
            samplerate: 48_000,
            channel_config: "1",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 64,
        };
        let catalog = build_catalog(None, Some(&audio), TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        catalog
            .encode(MsfCompression::None)
            .expect("AAC-LC の audio codec でも encode に成功すること");
    }

    /// publisher が載せる role が §5.2.6 Table 4 の予約 role であること
    ///
    /// 受信側は codec だけでなく role からも content の種別を判定できる。
    /// draft-ietf-moq-msf-02 §5.2.7 (Track role)
    #[test]
    fn publisher_catalog_sets_reserved_track_roles() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "2",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 128,
        };
        let catalog = build_catalog(Some(&video), Some(&audio), TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("publisher のカタログが encode に成功すること");
        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(full) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            full.tracks[0].role.as_deref(),
            Some(MSF_ROLE_VIDEO),
            "映像トラックに role 'video' が載ること"
        );
        assert_eq!(
            full.tracks[1].role.as_deref(),
            Some(MSF_ROLE_AUDIO),
            "音声トラックに role 'audio' が載ること"
        );
        // 映像だけ・音声だけのカタログでも role が載ること
        let video_only = build_catalog(Some(&video), None, TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        let MsfCatalogDocument::Full(full) = video_only
            .encode(MsfCompression::None)
            .and_then(|encoded| MsfCatalogDocument::decode(&encoded, MsfCompression::None))
            .expect("encode / decode に成功すること")
        else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            full.tracks[0].role.as_deref(),
            Some(MSF_ROLE_VIDEO),
            "映像のみのカタログにも role が載ること"
        );
        let audio_only = build_catalog(None, Some(&audio), TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        let MsfCatalogDocument::Full(full) = audio_only
            .encode(MsfCompression::None)
            .and_then(|encoded| MsfCatalogDocument::decode(&encoded, MsfCompression::None))
            .expect("encode / decode に成功すること")
        else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            full.tracks[0].role.as_deref(),
            Some(MSF_ROLE_AUDIO),
            "音声のみのカタログにも role が載ること"
        );
    }

    /// `--video-codec h264` / `h265` / `vp8` / `vp9` の codec 文字列でも encode に成功すること
    ///
    /// `avc1.640028` / `hvc1.1.6.L120.B0` / `vp8` / `vp09.00.40.08` が video と判定されることは、
    /// library 側の登録名テストで固定している。
    #[test]
    fn publisher_alternate_video_codecs_encode() {
        for codec in [
            TEST_AVC_CATALOG_CODEC_STRING,
            TEST_HEVC_CATALOG_CODEC_STRING,
            "vp8",
            "vp09.00.40.08",
        ] {
            let video = VideoTrackParams {
                track_name: "video",
                packaging: MsfPackaging::Loc,
                init_segment: None,
                namespace: "ns",
                codec,
                width: 1920,
                height: 1080,
                fps: Some(30),
                bitrate: 5_000,
                max_group_duration_ms: None,
                stream_mapping: StreamMapping::Group,
                video_config_in_objects: true,
                content_protection_ref_ids: None,
            };
            let catalog = build_catalog(Some(&video), None, TEST_SYNC, None, &[])
                .expect("カタログを構築できること");
            catalog
                .encode(MsfCompression::None)
                .expect("代替の video codec でも encode に成功すること");
        }
    }

    /// Video Config / Audio Config を Object に載せる track が、object-property の initRef を持つこと
    ///
    /// draft-ietf-moq-msf-02 §12.2 (Initialization properties): "Tracks which choose to transmit
    /// initialization data using this Object property MUST include an initRef Section 5.2.14
    /// field referencing an Initialization Data List Section 5.1.7 entry with a type of
    /// 'object-property'."
    #[test]
    fn tracks_with_config_in_objects_reference_object_property_init_data() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AVC_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: "opus",
            samplerate: 48_000,
            channel_config: "1",
            bitrate: 64,
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let MsfCatalogDocument::Full(catalog) =
            build_catalog(Some(&video), Some(&audio), TEST_SYNC, None, &[])
                .expect("カタログを構築できること")
        else {
            panic!("独立カタログが期待される");
        };
        assert_eq!(
            catalog.tracks[0].init_ref.as_deref(),
            Some(VIDEO_CONFIG_INIT_DATA_ID),
            "映像 track は Video Config の entry を指すこと"
        );
        assert_eq!(
            catalog.tracks[1].init_ref.as_deref(),
            Some(AUDIO_CONFIG_INIT_DATA_ID),
            "音声 track は Audio Config の entry を指すこと"
        );
        let entries: Vec<(&str, MsfInitDataKind, &str)> = catalog
            .init_data_list
            .iter()
            .map(|entry| (entry.id.as_str(), entry.kind, entry.data.as_str()))
            .collect();
        assert_eq!(
            entries,
            vec![
                (
                    VIDEO_CONFIG_INIT_DATA_ID,
                    MsfInitDataKind::ObjectProperty,
                    "0x0D"
                ),
                (
                    AUDIO_CONFIG_INIT_DATA_ID,
                    MsfInitDataKind::ObjectProperty,
                    "0x0F"
                ),
            ],
            "VIDEO_CONFIG (0x0D) / AUDIO_CONFIG (0x0F) を指す object-property の entry を持つこと"
        );
        // ライブラリの検証 (initRef の参照先の存在、data の hex notation) を通ること
        let encoded = MsfCatalogDocument::Full(catalog)
            .encode(MsfCompression::None)
            .expect("encode できること");
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("自分が出したカタログを decode できること");
    }

    /// Video Config を Object に載せない映像 track (VP8 / VP9) は initRef を持たないこと
    ///
    /// 初期化データを Object property で送らない track には §12.2 の MUST は掛からない。
    /// 送らない property を指す entry を載せると、購読者に誤った手がかりを与える。
    #[test]
    fn video_track_without_config_in_objects_has_no_init_ref() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: "vp8",
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: false,
            content_protection_ref_ids: None,
        };
        let MsfCatalogDocument::Full(catalog) =
            build_catalog(Some(&video), None, TEST_SYNC, None, &[])
                .expect("カタログを構築できること")
        else {
            panic!("独立カタログが期待される");
        };
        assert_eq!(
            catalog.tracks[0].init_ref, None,
            "Video Config を載せない track は initRef を持たないこと"
        );
        assert!(
            catalog.init_data_list.is_empty(),
            "参照されない entry を載せないこと"
        );
    }

    /// cmaf の track が inline の initDataList entry を initRef で指し、video が streamMapping を
    /// 通知すること
    ///
    /// draft-ietf-moq-cmsf-02 §3.1 (Initialization headers) は cmaf の track に initRef を
    /// 必須とし、参照先の entry を inline または track-property に限る。この publisher は
    /// inline を使う。cmaf の Object は LOC property を載せないため、Video Config /
    /// Audio Config を Object property で送る前提の entry も載せない。
    /// §3.5 (Stream mapping) / §3.7.3 (Packaging metadata) は cmaf の packagingMetadata に
    /// streamMapping を定義する。video は設定したモードを明示し、音声 track は既定の
    /// group のまま packagingMetadata を載せない。
    #[test]
    fn cmaf_tracks_reference_inline_init_data_and_video_announces_stream_mapping() {
        let video_init_segment = b"ftypcmfcmoov-video";
        let audio_init_segment = b"ftypcmfsmoov-audio";
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Cmaf,
            init_segment: Some(video_init_segment),
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: Some(2_034),
            stream_mapping: StreamMapping::Object,
            // cmaf では Object に Video Config を載せないため、このフラグが真でも
            // object-property の entry を載せない
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Cmaf,
            init_segment: Some(audio_init_segment),
            namespace: "ns",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "2",
            bitrate: 128,
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let catalog = build_catalog(Some(&video), Some(&audio), TEST_SYNC, None, &[])
            .expect("cmaf のカタログを構築できること");
        let MsfCatalogDocument::Full(full) = catalog else {
            panic!("publisher は Full カタログを送ること");
        };
        for track in &full.tracks {
            assert_eq!(
                track.packaging,
                MsfPackaging::Cmaf,
                "track '{}' の packaging が cmaf であること",
                track.name
            );
        }
        assert_eq!(
            full.tracks[0].packaging_metadata.as_deref(),
            Some("streamMapping=object"),
            "cmaf の映像 track は選択した streamMapping を載せること"
        );
        assert!(
            full.tracks[1].packaging_metadata.is_none(),
            "cmaf の音声 track は既定の group として packagingMetadata を載せないこと"
        );
        assert_eq!(
            full.tracks[0].init_ref.as_deref(),
            Some(VIDEO_INIT_DATA_ID),
            "映像 track は inline の CMAF Header を指すこと"
        );
        assert_eq!(
            full.tracks[1].init_ref.as_deref(),
            Some(AUDIO_INIT_DATA_ID),
            "音声 track は inline の CMAF Header を指すこと"
        );
        let entries: Vec<(&str, MsfInitDataKind, &[u8])> = full
            .init_data_list
            .iter()
            .map(|entry| (entry.id.as_str(), entry.kind, entry.data.as_bytes()))
            .collect();
        assert_eq!(entries.len(), 2, "track ごとに 1 つの entry を持つこと");
        assert_eq!(entries[0].0, VIDEO_INIT_DATA_ID);
        assert_eq!(entries[0].1, MsfInitDataKind::Inline);
        assert_eq!(entries[1].0, AUDIO_INIT_DATA_ID);
        assert_eq!(entries[1].1, MsfInitDataKind::Inline);
        assert!(
            full.init_data_list
                .iter()
                .all(|entry| entry.kind != MsfInitDataKind::ObjectProperty),
            "object-property の entry を載せないこと"
        );
        // ライブラリの検証 (cmaf の initRef が inline を指すこと、Base64 であること、
        // streamMapping が group / object のいずれかであること) を通る
        let encoded = MsfCatalogDocument::Full(full)
            .encode(MsfCompression::None)
            .expect("encode できること");
        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("自分が出した cmaf のカタログを decode できること");
        let MsfCatalogDocument::Full(full) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        let video_entry = full
            .init_data_list
            .iter()
            .find(|entry| entry.id == VIDEO_INIT_DATA_ID)
            .expect("映像の inline entry があること");
        assert_eq!(
            Base64::decode_vec(&video_entry.data).expect("Base64 を decode できること"),
            video_init_segment.to_vec(),
            "映像の init segment が往復すること"
        );
    }

    /// cmaf の track が CMAF Header を持たない場合はカタログを構築しないこと
    ///
    /// draft-ietf-moq-cmsf-02 §3.1 は cmaf の track に initDataList entry を
    /// MUST で要求するため、init segment が無いまま広告しない。
    #[test]
    fn cmaf_track_without_init_segment_is_rejected() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Cmaf,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: false,
            content_protection_ref_ids: None,
        };
        assert!(
            build_catalog(Some(&video), None, TEST_SYNC, None, &[]).is_err(),
            "init segment の無い cmaf の track はエラーになること"
        );
    }

    /// トラックが 1 つも無い場合はカタログを構築しないこと
    #[test]
    fn empty_catalog_is_rejected() {
        assert!(
            build_catalog(None, None, TEST_SYNC, None, &[]).is_err(),
            "トラックが 1 つも無い場合はエラーになること"
        );
    }

    /// C4M トークンがあるときだけ CAT の authInfo を組み立てること
    ///
    /// 値はトークンそのものではなく、視聴側の URI の `cat` を指す変数参照にする
    /// (draft-ietf-moq-msf-02 §5.2.42 / §5.2.43)。
    #[test]
    fn auth_info_is_built_only_for_cat_tokens() {
        assert!(
            auth_info_for_cat_tokens(&[]).is_none(),
            "cat が無ければ authInfo を載せない"
        );
        let auth_info = auth_info_for_cat_tokens(&[vec![0x01, 0x02]])
            .expect("cat があれば authInfo を組み立てられること");
        assert_eq!(auth_info.len(), 1, "CAT の 1 エントリを持つこと");
        assert_eq!(
            auth_info[0].scheme, MSF_AUTH_SCHEME_CAT,
            "scheme は §5.2.42 Table 7 の cat であること"
        );
        assert_eq!(
            auth_info[0].value_raw,
            CAT_AUTH_INFO_VALUE.as_bytes().to_vec(),
            "値は cat を指す変数参照の JSON 文字列であること"
        );
    }

    /// カタログ JSON の組み立てが C4M トークンの有無で authInfo を出し分けること
    ///
    /// 移行先の cat が変わったときに、同じ track 情報から authInfo を載せ替えた JSON を
    /// 組み立てられることを固定する (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))。
    #[test]
    fn build_catalog_json_reflects_cat_tokens() {
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "1",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 64,
        };

        // cat が無ければ authInfo を載せない
        let without_tokens = build_catalog_json(None, Some(&audio), TEST_SYNC, &[], &[])
            .expect("cat 無しでもカタログを組み立てられること");
        let decoded = MsfCatalogDocument::decode(&without_tokens, MsfCompression::None)
            .expect("組み立てたカタログを decode できること");
        let MsfCatalogDocument::Full(full) = decoded else {
            panic!("publisher は Full カタログを組み立てること");
        };
        assert!(
            full.tracks.iter().all(|track| track.auth_info.is_none()),
            "cat が無いときは authInfo を載せないこと"
        );

        // cat があれば authInfo を載せる
        let tokens = vec![b"publisher-token".to_vec()];
        let with_tokens = build_catalog_json(None, Some(&audio), TEST_SYNC, &tokens, &[])
            .expect("cat 有りでもカタログを組み立てられること");
        let decoded = MsfCatalogDocument::decode(&with_tokens, MsfCompression::None)
            .expect("組み立てたカタログを decode できること");
        let MsfCatalogDocument::Full(full) = decoded else {
            panic!("publisher は Full カタログを組み立てること");
        };
        let track_auth_info = full.tracks[0]
            .auth_info
            .as_ref()
            .expect("cat があるときは authInfo を載せること");
        assert_eq!(
            track_auth_info[0].scheme, MSF_AUTH_SCHEME_CAT,
            "authInfo の scheme は §5.2.42 Table 7 の cat であること"
        );

        // 配信者のトークンそのものは JSON に載せず、視聴側の cat を指す変数参照にする
        let text = String::from_utf8(with_tokens).expect("カタログは UTF-8 の JSON であること");
        assert!(
            !text.contains("publisher-token"),
            "C4M トークンの値をカタログへ埋め込まないこと: {text}"
        );
        assert!(
            text.contains(r#""authInfo":{"cat":"%cat%"}"#),
            "authInfo は cat を指す変数参照であること: {text}"
        );
    }

    /// C4M トークンで接続する配信が映像 / 音声の両トラックに authInfo を載せること
    ///
    /// 視聴側は authInfo の存在で track の認可要否を判断する (draft-ietf-moq-msf-02
    /// §5.2.42 / §11.4.1)。authInfo は track 単位のフィールドのため両トラックに載せる。
    #[test]
    fn publisher_catalog_sets_auth_info_on_both_tracks_for_c4m() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "2",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 128,
        };

        // cat が無い場合は authInfo を載せない
        let catalog = build_catalog(Some(&video), Some(&audio), TEST_SYNC, None, &[])
            .expect("カタログを構築できること");
        let MsfCatalogDocument::Full(full) = catalog else {
            panic!("publisher は Full カタログを送ること");
        };
        assert!(
            full.tracks.iter().all(|track| track.auth_info.is_none()),
            "cat が無いときは authInfo を載せない"
        );

        // cat がある場合は両トラックに載せ、encode / decode を往復しても保たれる
        let auth_info =
            auth_info_for_cat_tokens(&[vec![0x01, 0x02]]).expect("authInfo を組み立てる");
        let catalog = build_catalog(
            Some(&video),
            Some(&audio),
            TEST_SYNC,
            Some(auth_info.as_slice()),
            &[],
        )
        .expect("カタログを構築できること");
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("publisher のカタログが encode に成功すること");
        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(full) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(full.tracks.len(), 2, "音声と映像の 2 トラックを持つこと");
        for track in &full.tracks {
            let track_auth_info = track
                .auth_info
                .as_ref()
                .unwrap_or_else(|| panic!("track '{}' に authInfo が載ること", track.name));
            assert_eq!(
                track_auth_info.as_slice(),
                auth_info.as_slice(),
                "track '{}' の authInfo が組み立てた値と一致すること",
                track.name
            );
        }
        // 配信者のトークンそのものではなく、視聴側の `cat` を指す変数参照が JSON に載ること
        let text = String::from_utf8(encoded).expect("カタログは UTF-8 の JSON であること");
        assert!(
            text.contains(r#""authInfo":{"cat":"%cat%"}"#),
            "catalog の JSON に authInfo が載ること: {text}"
        );
    }

    /// カタログの publisher priority が media の既定値 128 より高いこと
    #[test]
    fn catalog_publisher_priority_is_higher_than_media() {
        let priority = CATALOG_PUBLISHER_PRIORITY;
        assert!(
            priority < 128,
            "カタログの priority は media の既定値より小さく (高く) すること"
        );
    }

    /// カタログの namespace を v02 の `/` 区切りで出力すること
    ///
    /// draft-ietf-moq-msf-02 §5.2.2 (Track namespace): publisher は catalog track の
    /// namespace を `/` 区切りで書き、subscriber は同じ Track Namespace に解決する。
    /// moq-sub が使う `parse_catalog_namespace` で往復できることを固定する。
    #[test]
    fn publisher_catalog_writes_v02_namespace() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "customer/livestream/123",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let json = build_catalog_json(Some(&video), None, TEST_SYNC, &[], &[])
            .expect("v02 の namespace でカタログを組み立てられること");
        let text = String::from_utf8(json.clone()).expect("JSON は UTF-8 であること");
        assert!(
            text.contains(r#""namespace":"customer/livestream/123""#),
            "namespace を '/' 区切りで出力すること: {text}"
        );

        let decoded = MsfCatalogDocument::decode(&json, crate::msf::MsfCompression::None)
            .expect("テストフィクスチャの前提条件を満たす");
        let MsfCatalogDocument::Full(catalog) = decoded else {
            panic!("publisher は Full カタログを組み立てること");
        };
        let namespace = crate::msf::parse_catalog_namespace(
            catalog.tracks[0]
                .namespace
                .as_deref()
                .expect("namespace が出力されること"),
        )
        .expect("subscriber 側で解決できること");
        assert_eq!(
            crate::name::serialize_name(&namespace, b"video"),
            "customer-livestream-123--video",
            "subscriber が同じ Full Track Name に解決できること"
        );
    }

    /// カタログで表現できない namespace は encode で拒否すること
    #[test]
    fn publisher_catalog_rejects_unrepresentable_namespace() {
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "a//b",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "1",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 64,
        };
        assert!(
            build_catalog_json(None, Some(&audio), TEST_SYNC, &[], &[]).is_err(),
            "空の field を含む namespace をカタログに書かないこと"
        );
    }

    /// MOQT の Track Namespace から v02 の `/` 区切り表現を作る経路でもカタログを組み立てられること
    ///
    /// publisher の実行経路は `TrackNamespace` を `serialize_catalog_namespace` で変換し、
    /// その文字列を [`VideoTrackParams::namespace`] / [`AudioTrackParams::namespace`] へ渡す。
    /// 変換とカタログ組み立ての組み合わせを固定する。
    #[test]
    fn publisher_catalog_accepts_serialized_track_namespace() {
        let namespace = crate::message::common::TrackNamespace::new(vec![
            "customer".as_bytes().to_vec(),
            "ライブ".as_bytes().to_vec(),
        ])
        .expect("テスト用 namespace を作れること");
        let namespace_text = crate::msf::serialize_catalog_namespace(&namespace)
            .expect("カタログ形式に変換できること");
        assert_eq!(namespace_text, "customer/ライブ");

        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: &namespace_text,
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "1",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 64,
        };
        let json = build_catalog_json(None, Some(&audio), TEST_SYNC, &[], &[])
            .expect("変換した namespace でカタログを組み立てられること");
        let decoded = MsfCatalogDocument::decode(&json, crate::msf::MsfCompression::None)
            .expect("テストフィクスチャの前提条件を満たす");
        let MsfCatalogDocument::Full(catalog) = decoded else {
            panic!("publisher は Full カタログを組み立てること");
        };
        assert_eq!(
            catalog.tracks[0].namespace.as_deref(),
            Some("customer/ライブ"),
            "Track Namespace の各 field が '/' 区切りで載ること"
        );
    }

    /// LOCMAF のカタログが packaging / packagingMetadata / inline の initRef を載せること
    ///
    /// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): locmaf の track は
    /// packagingMetadata に version キーを MUST で持ち、streamMapping を持たない。
    /// §6 (CMAF Header Delivery): CMAF Header (ftyp + moov) を initRef から参照する
    /// initDataList entry で運ぶ。framerate / maxGopDuration / maxGroupDuration は
    /// cmaf と同じく optional であるため載せない。bitrate は MSF が media track に MUST で
    /// 要求するため載せる (draft-ietf-moq-msf-02 §5.2.23)。
    #[test]
    fn locmaf_catalog_carries_packaging_metadata_and_inline_init_data() {
        // CMAF Header は publisher が解析せずバイト列のまま運ぶため、内容は任意でよい。
        // 末尾に 0x00 を含め、Base64 のパディングも含めて往復できることを確かめる
        let init_segment = vec![
            0x00, 0x00, 0x00, 0x10, b'f', b't', b'y', b'p', b'c', b'm', b'f', b'c', 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Locmaf,
            init_segment: Some(&init_segment),
            namespace: "moq-example",
            codec: TEST_AVC_CATALOG_CODEC_STRING,
            width: 1280,
            height: 720,
            fps: None,
            bitrate: 5_000,
            // locmaf では載せないため、指定してもカタログに出ないことを固定する
            max_group_duration_ms: Some(2_000),
            stream_mapping: StreamMapping::Object,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let catalog = build_catalog(Some(&video), None, TEST_SYNC, None, &[])
            .expect("locmaf のカタログを構築できること");
        let MsfCatalogDocument::Full(full) = &catalog else {
            panic!("publisher は Full カタログを送ること");
        };
        let track = &full.tracks[0];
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
            Some(VIDEO_INIT_DATA_ID),
            "initRef が CMAF Header の entry を指すこと"
        );
        assert_eq!(
            track.framerate, None,
            "locmaf では framerate を載せないこと"
        );
        assert_eq!(
            track.max_gop_duration, None,
            "locmaf では maxGopDuration を載せないこと"
        );
        assert_eq!(
            track.max_group_duration, None,
            "locmaf では maxGroupDuration を載せないこと"
        );
        assert_eq!(
            track.bitrate,
            Some(5_000_000),
            "bitrate は kbps から bps へ換算して載せること"
        );
        assert_eq!(
            full.init_data_list.len(),
            1,
            "initDataList の entry は CMAF Header の 1 件だけであること"
        );
        let entry = &full.init_data_list[0];
        assert_eq!(entry.id, VIDEO_INIT_DATA_ID, "entry の id が一致すること");
        assert_eq!(
            entry.kind,
            MsfInitDataKind::Inline,
            "entry の type が inline であること"
        );
        assert_eq!(
            Base64::decode_vec(&entry.data)
                .expect("inline の data を Base64 としてデコードできること"),
            init_segment,
            "entry の data が CMAF Header の Base64 であること"
        );

        // ライブラリの検証を通り、encode / decode を往復できること
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("locmaf のカタログが encode に成功すること");
        let text = String::from_utf8(encoded.clone()).expect("カタログは UTF-8 の JSON であること");
        assert!(
            text.contains(r#""packaging":"locmaf""#),
            "JSON に packaging が載ること: {text}"
        );
        assert!(
            text.contains(r#""packagingMetadata":"version=0.4""#),
            "JSON に packagingMetadata が載ること: {text}"
        );
        assert!(
            text.contains(r#""type":"inline""#),
            "JSON に inline の initDataList entry が載ること: {text}"
        );
        assert!(
            !text.contains("streamMapping"),
            "locmaf は streamMapping を定義しないこと: {text}"
        );
        assert!(
            !text.contains("object-property"),
            "locmaf は object-property の initRef を載せないこと: {text}"
        );

        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode した locmaf のカタログを decode できること");
        let MsfCatalogDocument::Full(decoded) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            decoded.tracks[0].packaging,
            MsfPackaging::Locmaf,
            "往復しても packaging が保たれること"
        );
        assert_eq!(
            decoded.init_data_list[0].kind,
            MsfInitDataKind::Inline,
            "往復しても initDataList entry の type が保たれること"
        );
    }

    /// locmaf の track に CMAF Header が無い場合はカタログを構築しないこと
    ///
    /// draft-einarsson-moq-locmaf-02 §6: locmaf の track は initRef から CMAF Header を
    /// 参照しなければならない。参照先を作れない入力を黙って壊れたカタログにしない。
    #[test]
    fn locmaf_catalog_requires_the_cmaf_header() {
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Locmaf,
            init_segment: None,
            namespace: "moq-example",
            codec: TEST_AVC_CATALOG_CODEC_STRING,
            width: 1280,
            height: 720,
            fps: None,
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        assert!(
            build_catalog(Some(&video), None, TEST_SYNC, None, &[]).is_err(),
            "CMAF Header の無い locmaf の track はエラーになること"
        );
    }

    /// 保護された track のカタログが root の contentProtections と track の
    /// contentProtectionRefIDs を載せ、decode / encode を往復できること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): 各要素は refID / defaultKID /
    /// scheme / drmSystem を持ち、track level への重複は禁止される。§5.2.2 (Content
    /// Protection Reference IDs): track は root の entry を refID で参照する。平文の track は
    /// どちらも持たない。
    #[test]
    fn protected_track_catalog_carries_content_protections() {
        let widevine_pssh = Base64::encode_string(&[0x00, 0x00, 0x00, 0x10]);
        let content_protections = vec![
            CmsfContentProtection {
                ref_id: "cp-0".to_string(),
                default_kids: vec!["11111111-1111-1111-1111-111111111111".to_string()],
                scheme: CmsfScheme::Cenc,
                drm_system: CmsfDrmSystem {
                    system_id: "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed".to_string(),
                    la_url: None,
                    cert_url: None,
                    authz_url: None,
                    pssh: Some(widevine_pssh.clone()),
                    robustness: None,
                },
            },
            CmsfContentProtection {
                ref_id: "cp-1".to_string(),
                default_kids: vec!["22222222-2222-2222-2222-222222222222".to_string()],
                scheme: CmsfScheme::Cbcs,
                drm_system: CmsfDrmSystem {
                    system_id: "9a04f079-9840-4286-ab92-e65be0885f95".to_string(),
                    la_url: None,
                    cert_url: None,
                    authz_url: None,
                    pssh: Some(widevine_pssh.clone()),
                    robustness: None,
                },
            },
        ];
        let init_segment = b"ftypcmfcmoov".to_vec();
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Locmaf,
            init_segment: Some(&init_segment),
            namespace: "moq-example",
            codec: TEST_AVC_CATALOG_CODEC_STRING,
            width: 1280,
            height: 720,
            fps: None,
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: false,
            content_protection_ref_ids: Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
        };
        let catalog = build_catalog(Some(&video), None, TEST_SYNC, None, &content_protections)
            .expect("保護された track のカタログを構築できること");
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("保護された track のカタログが encode に成功すること");
        let text = String::from_utf8(encoded.clone()).expect("カタログは UTF-8 の JSON であること");
        assert!(
            text.contains(r#""contentProtections""#),
            "root に contentProtections が載ること: {text}"
        );
        assert!(
            text.contains(r#""contentProtectionRefIDs":["cp-0","cp-1"]"#),
            "track が全 entry の refID を参照すること: {text}"
        );

        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(full) = &decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            full.content_protections.as_slice(),
            content_protections.as_slice(),
            "root の entry が入力と一致すること"
        );
        assert_eq!(
            full.tracks[0].content_protection_ref_ids.as_deref(),
            Some(["cp-0".to_string(), "cp-1".to_string()].as_slice()),
            "track の contentProtectionRefIDs が往復で保たれること"
        );
        assert_eq!(
            full.content_protections[0].drm_system.pssh.as_deref(),
            Some(widevine_pssh.as_str()),
            "pssh が往復で保たれること"
        );
        // decode したカタログをもう一度 encode できること
        decoded
            .encode(MsfCompression::None)
            .expect("decode したカタログを再び encode できること");

        // 平文の track は contentProtectionRefIDs を持たない
        let plain = VideoTrackParams {
            content_protection_ref_ids: None,
            ..video
        };
        let catalog = build_catalog(Some(&plain), None, TEST_SYNC, None, &[])
            .expect("平文の track のカタログを構築できること");
        let MsfCatalogDocument::Full(full) = catalog else {
            panic!("publisher は Full カタログを送ること");
        };
        assert!(
            full.tracks[0].content_protection_ref_ids.is_none(),
            "平文の track は contentProtectionRefIDs を持たないこと"
        );
        assert!(
            full.content_protections.is_empty(),
            "平文の配信は contentProtections を持たないこと"
        );
    }

    /// 保護された音声 track のカタログが `contentProtectionRefIDs` を載せ、映像と並べても
    /// refID が衝突しないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): `contentProtections` はカタログ
    /// root に 1 つだけ置き、各 track は自分の `refID` だけを参照する。§5.2.1.1 (Reference ID)
    /// は `refID` の一意性を要求するため、映像は `cp-`、音声は `cp-audio-` の prefix を使う。
    #[test]
    fn protected_audio_track_catalog_carries_its_own_content_protection() {
        let pssh = Base64::encode_string(&[0x00, 0x00, 0x00, 0x10]);
        let content_protections = vec![
            CmsfContentProtection {
                ref_id: "cp-0".to_string(),
                default_kids: vec!["11111111-1111-1111-1111-111111111111".to_string()],
                scheme: CmsfScheme::Cenc,
                drm_system: CmsfDrmSystem {
                    system_id: "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed".to_string(),
                    la_url: None,
                    cert_url: None,
                    authz_url: None,
                    pssh: Some(pssh.clone()),
                    robustness: None,
                },
            },
            CmsfContentProtection {
                ref_id: "cp-audio-0".to_string(),
                default_kids: vec!["22222222-2222-2222-2222-222222222222".to_string()],
                scheme: CmsfScheme::Cbcs,
                drm_system: CmsfDrmSystem {
                    system_id: "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed".to_string(),
                    la_url: None,
                    cert_url: None,
                    authz_url: None,
                    pssh: Some(pssh.clone()),
                    robustness: None,
                },
            },
        ];
        let video_init_segment = b"ftypcmfcmoovvideo".to_vec();
        let audio_init_segment = b"ftypcmfcmoovaudio".to_vec();
        let video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Locmaf,
            init_segment: Some(&video_init_segment),
            namespace: "moq-example",
            codec: TEST_AVC_CATALOG_CODEC_STRING,
            width: 1280,
            height: 720,
            fps: None,
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: false,
            content_protection_ref_ids: Some(vec!["cp-0".to_string()]),
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Locmaf,
            init_segment: Some(&audio_init_segment),
            namespace: "moq-example",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "1",
            audio_config_in_objects: false,
            content_protection_ref_ids: Some(vec!["cp-audio-0".to_string()]),
            bitrate: 64,
        };
        let catalog = build_catalog(
            Some(&video),
            Some(&audio),
            TEST_SYNC,
            None,
            &content_protections,
        )
        .expect("保護された音声と映像のカタログを構築できること");
        let encoded = catalog
            .encode(MsfCompression::None)
            .expect("保護された音声と映像のカタログが encode に成功すること");
        let text = String::from_utf8(encoded.clone()).expect("カタログは UTF-8 の JSON であること");
        assert!(
            text.contains(r#""contentProtectionRefIDs":["cp-0"]"#),
            "映像 track が自分の refID だけを参照すること: {text}"
        );
        assert!(
            text.contains(r#""contentProtectionRefIDs":["cp-audio-0"]"#),
            "音声 track が自分の refID だけを参照すること: {text}"
        );

        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(full) = &decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            full.content_protections.as_slice(),
            content_protections.as_slice(),
            "root の entry が映像と音声の両方を持つこと"
        );
        let video_track = full
            .tracks
            .iter()
            .find(|track| track.role.as_deref() == Some(MSF_ROLE_VIDEO))
            .expect("映像 track を持つこと");
        assert_eq!(
            video_track.content_protection_ref_ids.as_deref(),
            Some(&["cp-0".to_string()][..]),
            "映像 track の contentProtectionRefIDs が往復で保たれること"
        );
        let audio_track = full
            .tracks
            .iter()
            .find(|track| track.role.as_deref() == Some(MSF_ROLE_AUDIO))
            .expect("音声 track を持つこと");
        assert_eq!(
            audio_track.content_protection_ref_ids.as_deref(),
            Some(&["cp-audio-0".to_string()][..]),
            "音声 track の contentProtectionRefIDs が往復で保たれること"
        );
        decoded
            .encode(MsfCompression::None)
            .expect("decode したカタログを再び encode できること");
    }

    /// cmaf の映像 track にだけ emsg を宣言すること
    ///
    /// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): `emsg` は cmaf の track が運び得る
    /// Event Message box の `schemeIdUri` と `value` を宣言する。builder は映像 track に
    /// 1 entry だけを載せ、音声 track には載せない。`value` を省略した宣言は任意の value に
    /// 一致する。cmaf 以外の映像 track や映像 track の無いカタログには載せられない。
    #[test]
    fn video_emsg_is_declared_only_for_cmaf() {
        let cmaf_video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Cmaf,
            init_segment: Some(b"cmaf-init"),
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: false,
            content_protection_ref_ids: None,
        };
        let loc_video = VideoTrackParams {
            track_name: "video",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_AV1_CATALOG_CODEC_STRING,
            width: 1920,
            height: 1080,
            fps: Some(30),
            bitrate: 5_000,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        };
        let audio = AudioTrackParams {
            track_name: "audio",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            namespace: "ns",
            codec: TEST_OPUS_CATALOG_CODEC_STRING,
            samplerate: 48_000,
            channel_config: "2",
            audio_config_in_objects: true,
            content_protection_ref_ids: None,
            bitrate: 128,
        };

        // value を指定した emsg が映像 track にだけ載り、音声 track には載らない
        let json = build_catalog_json_with_emsg(
            Some(&cmaf_video),
            Some(&audio),
            TEST_SYNC,
            &[],
            &[],
            Some(CatalogEmsgParams {
                scheme_id_uri: "urn:example:emsg",
                value: Some("event-1"),
            }),
        )
        .expect("cmaf の映像 track に emsg を載せたカタログを構築できること");
        let decoded = MsfCatalogDocument::decode(&json, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            catalog.tracks[0].emsg,
            Some(vec![CmsfEmsg {
                scheme_id_uri: "urn:example:emsg".to_string(),
                value: Some("event-1".to_string()),
            }]),
            "映像 track に emsg の宣言が載ること"
        );
        assert_eq!(
            catalog.tracks[1].emsg, None,
            "音声 track に emsg の宣言を載せないこと"
        );

        // value を省略した宣言は任意の value に一致する entry になる
        let json = build_catalog_json_with_emsg(
            Some(&cmaf_video),
            None,
            TEST_SYNC,
            &[],
            &[],
            Some(CatalogEmsgParams {
                scheme_id_uri: "urn:example:emsg",
                value: None,
            }),
        )
        .expect("value の無い emsg を載せたカタログを構築できること");
        let decoded = MsfCatalogDocument::decode(&json, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            catalog.tracks[0].emsg,
            Some(vec![CmsfEmsg {
                scheme_id_uri: "urn:example:emsg".to_string(),
                value: None,
            }]),
            "value の無い emsg の宣言が往復で保たれること"
        );

        // cmaf 以外の映像 track には emsg を載せられない
        let error = build_catalog_json_with_emsg(
            Some(&loc_video),
            None,
            TEST_SYNC,
            &[],
            &[],
            Some(CatalogEmsgParams {
                scheme_id_uri: "urn:example:emsg",
                value: None,
            }),
        )
        .expect_err("cmaf 以外の映像 track の emsg はエラーになること");
        assert!(
            format!("{error}").contains("emsg"),
            "emsg を載せられない理由が分かること: {error}"
        );

        // 映像 track が無いカタログには emsg を載せられない
        let error = build_catalog_json_with_emsg(
            None,
            Some(&audio),
            TEST_SYNC,
            &[],
            &[],
            Some(CatalogEmsgParams {
                scheme_id_uri: "urn:example:emsg",
                value: None,
            }),
        )
        .expect_err("映像 track の無いカタログの emsg はエラーになること");
        assert!(
            format!("{error}").contains("video track"),
            "映像 track が必要であることが分かること: {error}"
        );
    }
}
