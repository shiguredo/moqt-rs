//! `VideoObjectReorderBuffer` の順序回復の PBT
//!
//! object モード (draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping)) では、
//! 1 Group の Object が Object ごとに別の Subgroup で届く。draft-ietf-moq-transport-23
//! §2.2 (Subgroups) は順序を stream 内だけに保証するため、受信側には到着順の入れ替わりが
//! 起きる。並べ替えはキーフレームと、Prior Object ID Gap (§10.9) で非存在が示された欠けを
//! 待たずに通し、それ以外の欠けは短い期限と容量の範囲でだけ待つ。
//!
//! 検証する性質は次の 2 つである (moqt-js の `groupObjectOrderer.prop.ts` に対応する)。
//!
//! - 期限と容量の範囲内で届いた完全な Group は、到着順によらず Object ID 順にすべて渡す
//!   (非存在が明示された欠けは待たない)
//! - 任意の受信と期限の確定の列で、渡した Object の位置は厳密に増え、すべて実際の復号順の
//!   判定 (`VideoDecodeOrder`) を通る。受信した Object は渡すか捨てるか保留のどれかに
//!   ちょうど 1 回だけ入り、保留は容量を超えず、期限は保留があるときだけ未来にある。
//!   最後の受信の後に入力が無くても、期限で保留をすべて確定できる

use std::cell::Cell;

use pbt::common::test_runner;
use shiguredo_moqt::video_decode_order::{
    VideoDecodeOrder, VideoObjectAdmission, VideoObjectPosition,
};
use shiguredo_moqt::video_object_reorder::{
    VideoObjectReorderBuffer, VideoObjectReorderConfig, VideoObjectReorderResult,
    VideoObjectToReorder,
};

/// 並べ替えへ渡す値。キーフレームかどうかを渡された側で確かめるために持つ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sample {
    /// キーフレームかどうか
    is_key_frame: bool,
}

/// 完全な Group を表す Object の列 (Object ID 順) を作る
///
/// 先頭はキーフレームで、後続の delta は直前の Object との間に 0〜3 個の非存在の Object を
/// 置き、その数を Prior Object ID Gap として持つ。要素は (Object ID, Prior Object ID Gap,
/// キーフレームか) である。
fn sample_complete_group(ctx: &mut noprop::TestCaseContext) -> Vec<(u64, u64, bool)> {
    let delta_count = noprop::sample_usize_in(ctx, 0..=20);
    let mut object_id = 0u64;
    let mut items = vec![(object_id, 0, true)];
    for _ in 0..delta_count {
        let gap = noprop::sample_u64_in(ctx, 0..=3);
        object_id += gap + 1;
        items.push((object_id, gap, false));
    }
    items
}

/// 期限と容量の範囲内の任意の到着順から、非存在が明示された完全な Group をすべて渡すこと
#[test]
fn a_complete_group_is_released_in_order_from_any_arrival_order() -> noprop::TestResult {
    // ゲート: 到着順が入れ替わったケースと、非存在が明示された欠けを含むケースを観測すること
    let reordered = Cell::new(0usize);
    let explicit_gap = Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let items = sample_complete_group(ctx);
        let mut arrival = items.clone();
        // Fisher-Yates で到着順を入れ替える
        for i in (1..arrival.len()).rev() {
            let j = noprop::sample_usize_in(ctx, 0..=i);
            arrival.swap(i, j);
        }
        // すべての Object が期限内に届き、保留の容量も足りる
        let mut buffer = VideoObjectReorderBuffer::with_config(VideoObjectReorderConfig {
            max_wait_us: 32_000,
            ..VideoObjectReorderConfig::default()
        });
        let mut released = Vec::new();
        for (clock, (object_id, gap, is_key_frame)) in arrival.iter().enumerate() {
            let now_us = clock as i64 * 1_000;
            let result = buffer.push(
                VideoObjectToReorder {
                    group_id: 12,
                    object_id: *object_id,
                    is_key_frame: *is_key_frame,
                    prior_object_id_gap: *gap,
                    bytes: 1,
                    received_at_us: now_us,
                    value: (),
                },
                now_us,
            );
            assert!(
                result.dropped.is_empty(),
                "期限内の Object を捨てないこと: arrival={arrival:?}"
            );
            released.extend(result.ready.iter().map(|object| object.object_id));
        }
        let expected: Vec<u64> = items.iter().map(|(object_id, _, _)| *object_id).collect();
        assert_eq!(
            released, expected,
            "すべての Object を Object ID 順に渡すこと: arrival={arrival:?}"
        );
        assert_eq!(buffer.hold_deadline_us(), None, "保留を残さないこと");
        assert_eq!(buffer.pending_len(), 0, "保留を残さないこと");
        if arrival != items {
            reordered.set(reordered.get() + 1);
        }
        if items.iter().any(|(_, gap, _)| *gap > 0) {
            explicit_gap.set(explicit_gap.get() + 1);
        }
        Ok(())
    })?;
    assert!(
        reordered.get() > 0,
        "到着順の入れ替わりが観測されなかった\n{runner}"
    );
    assert!(
        explicit_gap.get() > 0,
        "非存在が明示された欠けが観測されなかった\n{runner}"
    );
    Ok(())
}

/// 1 回の操作の結果を確かめる検査器
struct Verifier {
    /// 実際の復号順の判定
    decode_order: VideoDecodeOrder,
    /// 最後に渡した位置
    last_ready: Option<(u64, u64)>,
    /// 受信した Object 数
    received: usize,
    /// 渡したか捨てた Object 数
    resolved: usize,
}

impl Verifier {
    /// 渡した位置の順序、復号順の判定、Object 数の保存、保留の上限と期限を確かめる
    fn verify(
        &mut self,
        result: &VideoObjectReorderResult<Sample>,
        buffer: &VideoObjectReorderBuffer<Sample>,
        now_us: i64,
        config: VideoObjectReorderConfig,
    ) {
        for object in &result.ready {
            let location = (object.group_id, object.object_id);
            if let Some(last_ready) = self.last_ready {
                assert!(
                    last_ready < location,
                    "古い位置や同じ位置を再度渡さないこと: last={last_ready:?} next={location:?}"
                );
            }
            self.last_ready = Some(location);
            assert_eq!(
                self.decode_order.admit(&VideoObjectPosition {
                    group_id: object.group_id,
                    object_id: object.object_id,
                    is_key_frame: object.value.is_key_frame,
                    prior_object_id_gap: 0,
                }),
                VideoObjectAdmission::Decode,
                "実際の復号順の判定を通らない delta を渡さないこと: location={location:?}"
            );
        }
        self.resolved += result.ready.len() + result.dropped.len();
        assert_eq!(
            self.resolved + buffer.pending_len(),
            self.received,
            "Object を失ったり二重に扱ったりしないこと"
        );
        assert!(
            buffer.pending_len() <= config.max_objects,
            "保留の件数が上限を超えないこと"
        );
        assert!(
            buffer.pending_bytes() <= config.max_bytes,
            "保留のバイト数が上限を超えないこと"
        );
        match buffer.hold_deadline_us() {
            None => {
                assert_eq!(buffer.pending_len(), 0, "期限が無いときは保留も無いこと");
                assert_eq!(buffer.pending_bytes(), 0, "期限が無いときは保留も無いこと");
            }
            Some(deadline_us) => {
                assert!(buffer.pending_len() > 0, "期限があるときは保留があること");
                assert!(
                    deadline_us > now_us,
                    "期限を過ぎた保留を残さないこと: deadline={deadline_us} now={now_us}"
                );
            }
        }
    }
}

/// 任意の受信と期限の確定で、参照を飛ばさず、資源の上限と Object の数を守ること
#[test]
fn any_events_keep_references_limits_and_object_counts() -> noprop::TestResult {
    // ゲート: 期限切れ、容量超過、参照が揃って渡したケースのそれぞれを観測すること
    let expired = Cell::new(0usize);
    let overflowed = Cell::new(0usize);
    let resumed = Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let config = VideoObjectReorderConfig {
            max_wait_us: 10_000,
            max_objects: 3,
            max_bytes: 12,
        };
        let mut buffer = VideoObjectReorderBuffer::with_config(config);
        let mut verifier = Verifier {
            decode_order: VideoDecodeOrder::new(),
            last_ready: None,
            received: 0,
            resolved: 0,
        };
        let mut now_us = 0i64;
        let mut group_id = 0u64;
        // 同じ Group で次に届く見込みの Object ID。ここから 1 つ先を先に送り、飛ばした
        // Object ID を後から送ると、欠けを保留してから揃う到着順になる
        let mut cursor = 0u64;
        let mut skipped: Vec<u64> = Vec::new();
        for _ in 0..noprop::sample_usize_in(ctx, 0..=100) {
            // 期限 (10 ms) の手前、ちょうど、後の進みを混ぜる。同じ時刻のまま届く場合も含める
            let advance_ms = noprop::sample_with_boundaries(
                ctx,
                &[0, 1, 9, 10, 11],
                noprop::Ratio::new(1, 2),
                |ctx| noprop::sample_u64_in(ctx, 0..=25),
            );
            now_us += advance_ms as i64 * 1_000;
            if noprop::sample_ratio(ctx, noprop::Ratio::one_nth(4)) {
                let before = buffer.pending_len();
                let result = buffer.expire(now_us);
                if before > 0 && !result.dropped.is_empty() {
                    expired.set(expired.get() + 1);
                }
                verifier.verify(&result, &buffer, now_us, config);
                continue;
            }
            // 多くは同じ Group の続きを受信し、ときどき前後の Group へ移る
            if noprop::sample_ratio(ctx, noprop::Ratio::new(1, 6)) {
                group_id = noprop::sample_u64_in(ctx, 0..=4);
                cursor = 0;
                skipped.clear();
            }
            let object_id = if !skipped.is_empty() && noprop::sample_bool(ctx) {
                skipped.pop().expect("空でないことを確かめた")
            } else {
                let object_id = noprop::sample_with_boundaries(
                    ctx,
                    &[cursor, cursor + 1],
                    noprop::Ratio::new(3, 4),
                    |ctx| noprop::sample_u64_in(ctx, 0..=14),
                );
                if object_id == cursor + 1 {
                    skipped.push(cursor);
                }
                object_id
            };
            cursor = cursor.max(object_id + 1);
            let is_key_frame = noprop::sample_ratio(ctx, noprop::Ratio::new(1, 4));
            let bytes = noprop::sample_usize_in(ctx, 1..=16);
            let pending_before = buffer.pending_len();
            verifier.received += 1;
            let result = buffer.push(
                VideoObjectToReorder {
                    group_id,
                    object_id,
                    is_key_frame,
                    prior_object_id_gap: 0,
                    bytes,
                    received_at_us: now_us,
                    value: Sample { is_key_frame },
                },
                now_us,
            );
            if pending_before + 1 > config.max_objects || bytes > config.max_bytes {
                overflowed.set(overflowed.get() + 1);
            }
            if pending_before > 0 && result.ready.len() > 1 {
                resumed.set(resumed.get() + 1);
            }
            verifier.verify(&result, &buffer, now_us, config);
        }
        // 最後の受信の後に入力が無くても、期限で保留をすべて確定できる
        if let Some(deadline_us) = buffer.hold_deadline_us() {
            now_us = deadline_us;
            let result = buffer.expire(now_us);
            verifier.verify(&result, &buffer, now_us, config);
            assert_eq!(buffer.hold_deadline_us(), None, "期限で保留を確定すること");
        }
        Ok(())
    })?;
    assert!(expired.get() > 0, "期限切れが観測されなかった\n{runner}");
    assert!(overflowed.get() > 0, "容量超過が観測されなかった\n{runner}");
    assert!(
        resumed.get() > 0,
        "参照が揃って保留を渡したケースが観測されなかった\n{runner}"
    );
    Ok(())
}
