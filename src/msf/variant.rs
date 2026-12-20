//! MSF の multi-variant track switching (draft-ietf-moq-msf-02 §4.3 / §6.3)
//!
//! publisher 側は alternate group の packaging を検証し、全 variant が共有する開始 Group ID を
//! 割り当てる (§4.3 Packaging for multi-variant track switching)。subscriber 側は
//! keyframeSpacing と bitrate から初期購読先を選び、switch point で購読先を切り替える
//! (§6.3 Multi-Variant Fast Track Switching)。
//!
//! §4.3 は、alternate group 内で keyframe 間隔の異なる複数 track を配信する場合に、各 MOQT
//! Group がキーフレームで始まること、1 Group に複数のキーフレームを置かないこと、各 track が
//! `keyframeSpacing` を持つこと、開始 Group ID が同一で以降 1 ずつ増えることを MUST とする。
//! §6.3 は、source の keyframeSpacing を S、target を T、alternate group の開始 Group ID を
//! G0 とすると、`(G - G0) * S + N` が T で割り切れるときだけ切り替えられると定める。
//!
//! Sans I/O である。encoder / decoder の再初期化と SUBSCRIBE / UNSUBSCRIBE は呼び出し側が
//! [`SwitchAction`](crate::msf::variant::SwitchAction) に従って行う。複数 variant の encoder と実送信は本実装の範囲外であり、
//! Object 境界の time-alignment は encoder 出力に依存するため検証対象外である。
//! 開始 Group ID は catalog の track object には含まれないため、呼び出し側が
//! [`VariantTrack`](crate::msf::variant::VariantTrack) として渡す (§4.3 は alternate group 内の全 track の開始
//! Group ID が同一であることを MUST とする)。
//!
//! CMSF-02 §3.6 は cmaf の `keyframeSpacing` が Group 内の MOQT Object 数であることと、
//! 各 Group がちょうどその数の Object を持つことを MUST とする。
//! [`validate_multi_variant_packaging`](crate::msf::variant::validate_multi_variant_packaging) は入力メタデータの Group ごとの Object 数でこれを
//! 検証する。altGroup 内の全 Object の media duration の一致は入力メタデータにもカタログにも
//! 現れないため検証しない。

use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::MessageError;
use crate::msf::MsfTrack;

/// alternate group 内の variant 群に割り当てる Group ID
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltGroupGroupIds {
    /// 全 variant が共有する開始 Group ID
    pub start_group_id: u64,
    /// 各 variant の開始 Group ID (すべて `start_group_id` と同一)
    pub variant_start_group_ids: Vec<u64>,
}

impl AltGroupGroupIds {
    /// `group_index` 番目の Group ID を返す
    ///
    /// 開始 Group ID から 1 ずつ増える (§4.3)。variant ごとの Group ID は同一である。
    /// `start_group_id + group_index` が u64 を超える場合は `None` を返す。
    pub fn group_id(&self, group_index: u64) -> Option<u64> {
        self.start_group_id.checked_add(group_index)
    }
}

/// alternate group の variant 群へ、共有する開始 Group ID を割り当てる
///
/// §4.3 の MUST に従い、全 variant の開始 Group ID を同一にする。以降の Group ID は
/// [`AltGroupGroupIds::group_id`] で 1 ずつ増やす。`variant_count` が 0 の場合は空の
/// variant 一覧を返す。
pub fn allocate_alt_group_group_ids(start_group_id: u64, variant_count: usize) -> AltGroupGroupIds {
    AltGroupGroupIds {
        start_group_id,
        variant_start_group_ids: vec![start_group_id; variant_count],
    }
}

/// variant の 1 Object 分のメタデータ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VariantObject {
    /// MOQT の Group ID
    pub group_id: u64,
    /// MOQT の Object ID
    pub object_id: u64,
    /// この Object がキーフレームか
    pub is_keyframe: bool,
}

/// 1 variant の packaging メタデータ
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantPackaging {
    /// カタログの `keyframeSpacing` (§5.2.46)
    ///
    /// cmaf では Group 内の MOQT Object 数であり、フレーム数ではない
    /// (draft-ietf-moq-cmsf-02 §3.6 (Multi-variant track switching))。
    pub keyframe_spacing: Option<u64>,
    /// この variant の開始 Group ID
    pub start_group_id: u64,
    /// 送信する Object のメタデータ (Group の出現順)
    pub objects: Vec<VariantObject>,
}

/// multi-variant publisher の packaging を検証する
///
/// §4.3 の MUST と、cmaf packaging に適用される CMSF-02 §3.6 の MUST のうち、入力の
/// メタデータだけで判定できる次を検証する。
///
/// - 全 variant が 1 以上の `keyframeSpacing` を持つ
/// - 全 variant の開始 Group ID が同一
/// - 各 variant の Group ID が開始 ID から 1 ずつ増える
/// - 各 Group の先頭 Object がキーフレームで、キーフレームは 1 Group に 1 つだけ
/// - 各 Group の Object 数が `keyframeSpacing` と一致する (CMSF-02 §3.6)
///
/// Object 境界の time-alignment は variant ごとの encoder 出力に依存するため検証しない。
/// altGroup 内の全 Object の media duration が同じであること (CMSF-02 §3.6) も検証しない。
/// [`VariantObject`] は media duration を持たず、カタログにも Object ごとの media duration は
/// 現れないためである。また、§4.3 は keyframe 間隔が異なる場合の MUST であり、単一 variant や
/// 共通の catalog 検証には適用しない。catalog の検証では altGroup の存在だけを根拠に
/// `keyframeSpacing` を必須にしない (multi-variant switching を使う publisher かどうかは
/// catalog だけでは判定できない)。
pub fn validate_multi_variant_packaging(variants: &[VariantPackaging]) -> Result<(), MessageError> {
    let Some(first) = variants.first() else {
        return Err(MessageError::InvalidCatalog(
            "multi-variant packaging requires at least one variant".to_string(),
        ));
    };
    for variant in variants {
        if variant.keyframe_spacing.is_none() {
            return Err(MessageError::InvalidCatalog(
                "every variant MUST specify keyframeSpacing".to_string(),
            ));
        }
        if variant.keyframe_spacing == Some(0) {
            return Err(MessageError::InvalidCatalog(
                "keyframeSpacing MUST be greater than 0".to_string(),
            ));
        }
        if variant.start_group_id != first.start_group_id {
            return Err(MessageError::InvalidCatalog(
                "all variants in an alternate group MUST share the same start group ID".to_string(),
            ));
        }
    }

    for variant in variants {
        let spacing = variant
            .keyframe_spacing
            .expect("keyframeSpacing was checked above");
        let mut expected_group_id = variant.start_group_id;
        let mut current_group = None;
        let mut keyframes_in_group = 0_usize;
        let mut objects_in_group = 0_u64;
        for object in &variant.objects {
            if current_group != Some(object.group_id) {
                if let Some(previous) = current_group {
                    if objects_in_group != spacing {
                        return Err(MessageError::InvalidCatalog(format!(
                            "each group MUST contain exactly keyframeSpacing objects \
                             (group={previous}, keyframeSpacing={spacing}, objects={objects_in_group})"
                        )));
                    }
                    // Group ID は u64 の上限で折り返さず、オーバーフローは不正な並びとする。
                    // `previous + 1` は release で 0 へラップして検証を通過し、debug でパニックする
                    if previous.checked_add(1) != Some(object.group_id) {
                        return Err(MessageError::InvalidCatalog(
                            "group IDs in a variant MUST increase by 1".to_string(),
                        ));
                    }
                } else if object.group_id != expected_group_id {
                    return Err(MessageError::InvalidCatalog(
                        "variant MUST start at the shared start group ID".to_string(),
                    ));
                }
                current_group = Some(object.group_id);
                keyframes_in_group = 0;
                objects_in_group = 0;
                if !object.is_keyframe {
                    return Err(MessageError::InvalidCatalog(
                        "the first object of every group MUST be a keyframe".to_string(),
                    ));
                }
            }
            if object.is_keyframe {
                keyframes_in_group += 1;
                if keyframes_in_group > 1 {
                    return Err(MessageError::InvalidCatalog(
                        "a group MUST NOT contain more than one keyframe".to_string(),
                    ));
                }
            }
            objects_in_group += 1;
            expected_group_id = object.group_id;
        }
        if let Some(group) = current_group
            && objects_in_group != spacing
        {
            return Err(MessageError::InvalidCatalog(format!(
                "each group MUST contain exactly keyframeSpacing objects \
                 (group={group}, keyframeSpacing={spacing}, objects={objects_in_group})"
            )));
        }
    }
    Ok(())
}

/// switching 対象の variant track
#[derive(Debug, Clone, Copy)]
pub struct VariantTrack<'a> {
    /// カタログの track
    pub track: &'a MsfTrack,
    /// alternate group の開始 Group ID (§4.3)
    pub start_group_id: u64,
}

/// switch 先の受信開始位置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchTarget {
    /// target track で受信を開始する Group ID
    pub group_id: u64,
    /// target track で受信を開始する Object ID (常に 0)
    pub object_id: u64,
}

/// 切り替え時に呼び出し側が行う操作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchAction {
    /// 購読解除する旧 variant の index
    pub old_index: usize,
    /// 購読を開始する新 variant の index
    pub new_index: usize,
    /// 新 variant の受信開始位置
    pub target: SwitchTarget,
    /// decoder 状態を作り直すか (常に true)
    pub reset_decoder: bool,
}

/// 利用可能帯域と keyframeSpacing から初期購読先を選ぶ
///
/// §6.3: 帯域制約を満たす最も近い switch point を持つ track、すなわち `keyframeSpacing` が
/// 最小の track を選ぶ (SHOULD)。帯域が既知なら `bitrate` が帯域以下の track だけを候補にし、
/// 該当が無ければ `bitrate` が最小の track を選ぶ。`keyframeSpacing` が None または 0 の
/// track は切り替え候補にしない。帯域不明なら `keyframeSpacing` 最小、同値なら `bitrate` 最小。
pub fn select_initial_variant(
    variants: &[VariantTrack<'_>],
    bandwidth: Option<u64>,
) -> Option<usize> {
    let candidates = variants
        .iter()
        .enumerate()
        .filter(|(_, variant)| {
            variant
                .track
                .keyframe_spacing
                .is_some_and(|spacing| spacing > 0)
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return None;
    }

    let within_bandwidth = bandwidth.map(|bandwidth| {
        candidates
            .iter()
            .copied()
            .filter(|(_, variant)| {
                variant
                    .track
                    .bitrate
                    .is_some_and(|bitrate| bitrate <= bandwidth)
            })
            .collect::<Vec<_>>()
    });

    let pool = match within_bandwidth {
        Some(pool) if !pool.is_empty() => pool,
        Some(_) => {
            let min_bitrate = candidates
                .iter()
                .filter_map(|(_, variant)| variant.track.bitrate)
                .min();
            candidates
                .iter()
                .copied()
                .filter(|(_, variant)| variant.track.bitrate == min_bitrate)
                .collect()
        }
        None => candidates,
    };

    pool.into_iter()
        .min_by_key(|(_, variant)| {
            (
                variant.track.keyframe_spacing.unwrap_or(u64::MAX),
                variant.track.bitrate.unwrap_or(u64::MAX),
            )
        })
        .map(|(index, _)| index)
}

/// source の Group / Object が target への valid switch point かを判定する
///
/// §6.3: source の keyframeSpacing を S、target を T、alternate group の開始 Group ID を G0 と
/// すると、`(G - G0) * S + N` が T で割り切れるときだけ切り替えられる。target の Group ID は
/// `G0 + ((G - G0) * S + N) / T` で、Object ID 0 から受信する。開始 Group ID が source と
/// target で異なる場合、S / T が None または 0 の場合は切り替え不可。
pub fn switch_target(
    source: &VariantTrack<'_>,
    target: &VariantTrack<'_>,
    group_id: u64,
    object_id: u64,
) -> Option<SwitchTarget> {
    if source.start_group_id != target.start_group_id {
        return None;
    }
    let source_spacing = source.track.keyframe_spacing.filter(|value| *value > 0)?;
    let target_spacing = target.track.keyframe_spacing.filter(|value| *value > 0)?;
    let group_offset = group_id.checked_sub(source.start_group_id)?;
    let media_offset = group_offset
        .checked_mul(source_spacing)?
        .checked_add(object_id)?;
    if !media_offset.is_multiple_of(target_spacing) {
        return None;
    }
    Some(SwitchTarget {
        group_id: source
            .start_group_id
            .checked_add(media_offset / target_spacing)?,
        object_id: 0,
    })
}

/// 現在の variant と切り替え履歴を保持する購読状態
#[derive(Debug, Clone)]
pub struct TrackSwitchState {
    /// 現在購読している variant の index
    pub current_index: usize,
}

impl TrackSwitchState {
    /// 初期購読先を確定して状態を作る
    pub fn new(initial_index: usize) -> Self {
        Self {
            current_index: initial_index,
        }
    }

    /// valid switch point なら target へ切り替える
    ///
    /// 戻り値は旧購読の解除、新購読の開始位置、decoder 再初期化を含む。invalid なら状態を
    /// 変えず `None` を返す。
    pub fn switch_to(
        &mut self,
        variants: &[VariantTrack<'_>],
        target_index: usize,
        group_id: u64,
        object_id: u64,
    ) -> Option<SwitchAction> {
        if target_index == self.current_index {
            return None;
        }
        let source = variants.get(self.current_index)?;
        let target = variants.get(target_index)?;
        let target = switch_target(source, target, group_id, object_id)?;
        let old_index = self.current_index;
        self.current_index = target_index;
        Some(SwitchAction {
            old_index,
            new_index: target_index,
            target,
            reset_decoder: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msf::MsfPackaging;

    fn object(group_id: u64, object_id: u64, is_keyframe: bool) -> VariantObject {
        VariantObject {
            group_id,
            object_id,
            is_keyframe,
        }
    }

    fn valid_variant(start_group_id: u64) -> VariantPackaging {
        VariantPackaging {
            keyframe_spacing: Some(2),
            start_group_id,
            objects: vec![
                object(start_group_id, 0, true),
                object(start_group_id, 1, false),
                object(start_group_id + 1, 0, true),
                object(start_group_id + 1, 1, false),
            ],
        }
    }

    #[test]
    fn allocates_shared_start_group_ids() {
        let ids = allocate_alt_group_group_ids(100, 3);
        assert_eq!(ids.start_group_id, 100);
        assert_eq!(ids.variant_start_group_ids, vec![100, 100, 100]);
        assert_eq!(ids.group_id(0), Some(100));
        assert_eq!(ids.group_id(2), Some(102));
    }

    /// Group ID の加算が u64 を超える場合は None を返すこと
    ///
    /// オーバーフローをラップさせると、存在しない Group ID を有効な値として扱ってしまう。
    #[test]
    fn group_id_returns_none_on_overflow() {
        let ids = allocate_alt_group_group_ids(u64::MAX - 1, 2);
        assert_eq!(ids.group_id(0), Some(u64::MAX - 1));
        assert_eq!(ids.group_id(1), Some(u64::MAX));
        assert_eq!(
            ids.group_id(2),
            None,
            "u64 を超える Group ID は None であること"
        );

        let ids = allocate_alt_group_group_ids(u64::MAX, 1);
        assert_eq!(ids.group_id(0), Some(u64::MAX));
        assert_eq!(ids.group_id(1), None, "u64::MAX の次は None であること");
    }

    #[test]
    fn accepts_aligned_variants() {
        assert!(
            validate_multi_variant_packaging(&[valid_variant(100), valid_variant(100)]).is_ok()
        );
    }

    #[test]
    fn rejects_missing_keyframe_spacing() {
        let mut variant = valid_variant(100);
        variant.keyframe_spacing = None;
        assert!(validate_multi_variant_packaging(&[variant]).is_err());
    }

    #[test]
    fn rejects_different_start_group_ids() {
        assert!(
            validate_multi_variant_packaging(&[valid_variant(100), valid_variant(101)]).is_err()
        );
    }

    #[test]
    fn rejects_first_object_without_keyframe() {
        let mut variant = valid_variant(100);
        variant.objects[0].is_keyframe = false;
        assert!(validate_multi_variant_packaging(&[variant]).is_err());
    }

    #[test]
    fn rejects_multiple_keyframes_in_group() {
        let mut variant = valid_variant(100);
        variant.objects[1].is_keyframe = true;
        assert!(validate_multi_variant_packaging(&[variant]).is_err());
    }

    #[test]
    fn rejects_group_id_gap() {
        let variant = VariantPackaging {
            keyframe_spacing: Some(1),
            start_group_id: 100,
            objects: vec![object(100, 0, true), object(102, 0, true)],
        };
        assert!(validate_multi_variant_packaging(&[variant]).is_err());
    }

    /// u64::MAX の次の Group ID が 0 へ折り返す並びを拒否すること
    ///
    /// `previous + 1` は debug でパニックし、release で 0 へラップして検証を通過する。
    /// checked_add でどちらのビルドでも同じエラーにすること。
    #[test]
    fn rejects_group_id_wrap_around() {
        let variant = VariantPackaging {
            keyframe_spacing: Some(1),
            start_group_id: u64::MAX,
            objects: vec![object(u64::MAX, 0, true), object(0, 0, true)],
        };
        let error = validate_multi_variant_packaging(&[variant])
            .expect_err("u64::MAX の次に 0 が来る並びはエラーになること");
        assert!(
            error.to_string().contains("increase by 1"),
            "Group ID の増加違反として分かること: {error}"
        );
    }

    /// u64::MAX の Group が 1 つだけで終わる並びは受理すること
    #[test]
    fn accepts_group_id_at_u64_max() {
        let variant = VariantPackaging {
            keyframe_spacing: Some(1),
            start_group_id: u64::MAX,
            objects: vec![object(u64::MAX, 0, true)],
        };
        assert!(
            validate_multi_variant_packaging(&[variant]).is_ok(),
            "u64::MAX の Group は単独なら正当であること"
        );
    }

    #[test]
    fn rejects_group_object_count_mismatch() {
        let mut variant = valid_variant(100);
        variant.keyframe_spacing = Some(3);
        let error = validate_multi_variant_packaging(&[variant])
            .expect_err("Group 内の Object 数が keyframeSpacing と異なること");
        assert!(
            error.to_string().contains("keyframeSpacing"),
            "keyframeSpacing との不一致として分かること: {error}"
        );
    }

    #[test]
    fn rejects_zero_keyframe_spacing() {
        let mut variant = valid_variant(100);
        variant.keyframe_spacing = Some(0);
        assert!(
            validate_multi_variant_packaging(&[variant]).is_err(),
            "keyframeSpacing 0 は Group の Object 数と一致しないこと"
        );
    }

    fn variant<'a>(track: &'a MsfTrack, start_group_id: u64) -> VariantTrack<'a> {
        VariantTrack {
            track,
            start_group_id,
        }
    }

    fn track(name: &str, spacing: Option<u64>, bitrate: Option<u64>) -> MsfTrack {
        let mut track = MsfTrack::new(name.to_string(), MsfPackaging::Loc, true);
        track.keyframe_spacing = spacing;
        track.bitrate = bitrate;
        track
    }

    #[test]
    fn switch_point_formula_uses_nonzero_start_group() {
        let source = track("source", Some(30), Some(1_000));
        let target = track("target", Some(60), Some(2_000));
        let variants = [variant(&source, 100), variant(&target, 100)];
        let result = switch_target(&variants[0], &variants[1], 102, 0)
            .expect("有効な switch point であること");
        assert_eq!(result.group_id, 101);
        assert_eq!(result.object_id, 0);

        // (G - G0) * S + N = 2 * 30 + 1 = 61 は 60 で割り切れない
        assert!(switch_target(&variants[0], &variants[1], 102, 1).is_none());
    }

    #[test]
    fn switch_rejects_different_start_group_ids() {
        let source = track("source", Some(30), Some(1_000));
        let target = track("target", Some(60), Some(2_000));
        assert!(switch_target(&variant(&source, 100), &variant(&target, 101), 100, 0).is_none());
    }

    #[test]
    fn switch_rejects_missing_or_zero_spacing() {
        let source = track("source", None, Some(1_000));
        let target = track("target", Some(60), Some(2_000));
        assert!(switch_target(&variant(&source, 0), &variant(&target, 0), 0, 0).is_none());

        let source = track("source", Some(0), Some(1_000));
        assert!(switch_target(&variant(&source, 0), &variant(&target, 0), 0, 0).is_none());

        let source = track("source", Some(30), Some(1_000));
        let target = track("target", Some(0), Some(2_000));
        assert!(switch_target(&variant(&source, 0), &variant(&target, 0), 0, 0).is_none());
    }

    #[test]
    fn initial_selection_respects_bandwidth_and_spacing() {
        let low = track("low", Some(30), Some(500));
        let high = track("high", Some(60), Some(2_000));
        let variants = [variant(&low, 0), variant(&high, 0)];
        assert_eq!(
            select_initial_variant(&variants, Some(1_000)),
            Some(0),
            "帯域内で keyframeSpacing 最小の track を選ぶこと"
        );
        assert_eq!(
            select_initial_variant(&variants, Some(100)),
            Some(0),
            "帯域内に無ければ bitrate 最小の track を選ぶこと"
        );
        assert_eq!(
            select_initial_variant(&variants, None),
            Some(0),
            "帯域不明なら keyframeSpacing 最小の track を選ぶこと"
        );
    }

    #[test]
    fn initial_selection_excludes_missing_spacing() {
        let unknown = track("unknown", None, Some(100));
        let known = track("known", Some(60), Some(2_000));
        let variants = [variant(&unknown, 0), variant(&known, 0)];
        assert_eq!(select_initial_variant(&variants, None), Some(1));
    }

    #[test]
    fn state_switch_returns_unsubscribe_and_decoder_reset() {
        let source = track("source", Some(30), Some(1_000));
        let target = track("target", Some(60), Some(2_000));
        let variants = [variant(&source, 100), variant(&target, 100)];
        let mut state = TrackSwitchState::new(0);
        let action = state
            .switch_to(&variants, 1, 102, 0)
            .expect("valid switch point で切り替えること");
        assert_eq!(action.old_index, 0);
        assert_eq!(action.new_index, 1);
        assert_eq!(
            action.target,
            SwitchTarget {
                group_id: 101,
                object_id: 0
            }
        );
        assert!(action.reset_decoder, "decoder 状態を作り直すこと");
        assert_eq!(state.current_index, 1);

        let action = state.switch_to(&variants, 0, 102, 1);
        assert!(action.is_none());
        assert_eq!(state.current_index, 1);
    }
}
