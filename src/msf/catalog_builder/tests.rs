//! catalog_builder の単体テスト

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
    let catalog =
        build_catalog(Some(&video), None, TEST_SYNC, None, &[]).expect("カタログを構築できること");
    let encoded = catalog
        .encode(MsfCompression::None)
        .expect("publisher のカタログが encode に成功すること");
    let MsfCatalogDocument::Full(full) = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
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
    let catalog =
        build_catalog(Some(&video), None, TEST_SYNC, None, &[]).expect("カタログを構築できること");
    let encoded = catalog
        .encode(MsfCompression::None)
        .expect("publisher のカタログが encode に成功すること");
    let MsfCatalogDocument::Full(full) = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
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
    let catalog =
        build_catalog(None, Some(&audio), TEST_SYNC, None, &[]).expect("カタログを構築できること");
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
    let video_only =
        build_catalog(Some(&video), None, TEST_SYNC, None, &[]).expect("カタログを構築できること");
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
    let audio_only =
        build_catalog(None, Some(&audio), TEST_SYNC, None, &[]).expect("カタログを構築できること");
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
        build_catalog(Some(&video), None, TEST_SYNC, None, &[]).expect("カタログを構築できること")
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
    let auth_info = auth_info_for_cat_tokens(&[vec![0x01, 0x02]]).expect("authInfo を組み立てる");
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
    let namespace_text =
        crate::msf::serialize_catalog_namespace(&namespace).expect("カタログ形式に変換できること");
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
        0x00, 0x00, 0x00, 0x10, b'f', b't', b'y', b'p', b'c', b'm', b'f', b'c', 0x00, 0x00, 0x00,
        0x00, 0x00,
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
        Base64::decode_vec(&entry.data).expect("inline の data を Base64 としてデコードできること"),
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
