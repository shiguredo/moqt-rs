//! パイプライン全体で共有する Track Properties と診断

use super::*;

/// 停滞の切り分け用の診断ログを出すかどうか。
///
/// `MOQT_PUBLISH_DIAG=1` を設定したときだけ有効にする。100ms ごとに
/// publish ループの進み具合を出すため、常時有効にすると計測そのものが結果を歪める。
pub(super) fn publish_diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MOQT_PUBLISH_DIAG").is_ok_and(|v| v == "1"))
}

/// `MAX_CACHE_DURATION` を告知する Track Properties を作る
///
/// draft-ietf-moq-transport-23 §10.3 (MAX CACHE DURATION): 保持した Object を配れる時間を
/// ミリ秒で示す。この example は `--cache-duration` の時間窓だけ保持するため、同じ値を
/// 告知する。告知しないと購読者と relay が「いつまで FETCH で配れるか」を知れない。
pub(super) fn cache_duration_properties(cache_duration_ms: u64) -> TrackProperties {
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
pub(super) fn video_track_properties(cache_duration_ms: u64) -> TrackProperties {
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
pub(super) fn video_publish_properties(
    video_passthrough: bool,
    cache_duration_ms: u64,
) -> TrackProperties {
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
pub(super) fn video_passthrough(config: &Config) -> bool {
    config.input_mp4.is_some() || config.input_cmaf.is_some()
}

/// SUBSCRIBE_OK に載せる Track Properties
///
/// 映像トラックには PUBLISH と同じ `DYNAMIC_GROUPS=1` を載せる。購読者はこの値で publisher が
/// 動的 Group に対応しているかを知り (draft-ietf-moq-transport-23 §3.5.1)、REQUEST_UPDATE で
/// `NEW_GROUP_REQUEST` を送れるようになる (§9.19.19 の MUST NOT)。音声トラックには
/// `MAX_CACHE_DURATION` だけを載せ、SAP Type timeline には同じ `MAX_CACHE_DURATION` を、
/// カタログには何も載せない。
pub(super) fn subscribe_ok_properties(
    track: PublishedTrack,
    video_passthrough: bool,
    cache_duration_ms: u64,
) -> TrackProperties {
    match track {
        PublishedTrack::Video => video_publish_properties(video_passthrough, cache_duration_ms),
        PublishedTrack::Audio => cache_duration_properties(cache_duration_ms),
        PublishedTrack::SapTimeline => cache_duration_properties(cache_duration_ms),
        PublishedTrack::Catalog | PublishedTrack::Dynamic => TrackProperties::new(),
    }
}

/// 受信したパラメータから、映像のキーフレーム要求として受け付ける `NEW_GROUP_REQUEST` を取り出す
///
/// `can_force_keyframe` は要求を映像のキーフレーム要求として扱えるかどうかである。映像
/// トラック宛てであっても、キーフレームを強制できない経路 (MP4 / CMAF パススルー) では扱わない。
/// 値が 0 (購読者が Group の情報を持たない) か、現在の Group より大きいときだけ受け付ける
/// (draft-ietf-moq-transport-23 §9.19.19)。受け付けない要求は debug ログに残す。
/// 呼び出し側は購読が成立した後に [`GopTracker::request_new_group`] を呼ぶ。
pub(super) fn accepted_new_group_request(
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
