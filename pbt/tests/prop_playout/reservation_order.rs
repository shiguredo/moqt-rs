//! reservation_order のプロパティベーステスト
//!
//! moqt-js の `src/playout/audioReservationOrder.prop.ts` の意図と、moqt-rs の FIFO の出力での
//! 使い方を、整数のマイクロ秒で動く [`AudioReservationOrder`] に対して固定する。
//!
//! - 既存の空きは任意の順で回収でき、差し込む位置は元の一定間隔のまま動かない。回収した区間は
//!   再び差し込まず、同じ差し込みを二重に確定できない
//! - FIFO の出力 (書ける位置が直前の予約の終端以降) では差し込みが起きず、末尾へ追記する音の
//!   媒体時刻は戻らない (直前に追記した音より古い音は捨てる)

use pbt::common::test_runner;
use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::playout::reservation_order::{
    AudioReservationOrder, AudioReservationPlacement, AudioReservationRepairError,
    OrderedAudioMedia, OrderedAudioTimestampKind,
};
use shiguredo_moqt::playout::scheduler::AudioPlayoutBasis;

/// 一定間隔の媒体時刻を持つ音を作る (48 kHz モノラル、世代 1)
fn entry(index: i64, duration_us: i64, location: Option<Location>) -> OrderedAudioMedia {
    OrderedAudioMedia {
        kind: OrderedAudioTimestampKind::MediaTime,
        timestamp_us: index * duration_us,
        duration_us,
        sample_rate: 48_000,
        channel_count: 1,
        epoch: 1,
        location,
    }
}

/// `0..count` の並びを任意に入れ替える
fn shuffled(ctx: &mut noprop::TestCaseContext, count: usize) -> Vec<usize> {
    let mut values: Vec<usize> = (0..count).collect();
    for index in (1..count).rev() {
        let other = noprop::sample_usize_in(ctx, 0..=index);
        values.swap(index, other);
    }
    values
}

/// 既存の空きは任意の順で回収でき、元の予約と媒体時刻を動かさないこと
///
/// 先頭の音と末尾の音を先に予約し (末尾が先着しても待たせない)、間の音を任意の順で届ける。
/// 間の音はすべて、開始時刻から元の一定間隔の位置へ差し込まれる。
#[test]
fn open_gaps_are_repaired_in_any_order_at_the_original_positions() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let duration_us = noprop::sample_usize_in(ctx, 3..=40) as i64 * 1_000;
        let first_start_us = 10_000_000i64;
        // 間の音の添字 (1 以上 30 以下、重複なし) を任意の順で届ける
        let count = noprop::sample_usize_in(ctx, 1..=30);
        let arrival: Vec<i64> = shuffled(ctx, 30)
            .into_iter()
            .take(count)
            .map(|index| index as i64 + 1)
            .collect();
        let last_index = arrival.iter().copied().max().expect("1 個以上ある") + 1;

        let mut order = AudioReservationOrder::new();
        order.commit_append(
            Some(&entry(0, duration_us, None)),
            first_start_us,
            duration_us,
            AudioPlayoutBasis::Arrival,
        );
        order.commit_append(
            Some(&entry(last_index, duration_us, None)),
            first_start_us + last_index * duration_us,
            duration_us,
            AudioPlayoutBasis::Arrival,
        );
        for index in &arrival {
            let media = entry(*index, duration_us, None);
            let AudioReservationPlacement::Repair(repair) =
                order.plan(Some(&media), first_start_us, false)
            else {
                panic!("空きへ差し込まなかった: index={index} arrival={arrival:?}");
            };
            assert_eq!(
                repair.start_at_us(),
                first_start_us + index * duration_us,
                "元の一定間隔の位置へ差し込むこと: index={index}"
            );
            assert_eq!(repair.end_at_us(), repair.start_at_us() + duration_us);
            assert_eq!(repair.basis(), AudioPlayoutBasis::Arrival);
            assert_eq!(order.commit_repair(repair), Ok(()));
            assert_eq!(
                order.commit_repair(repair),
                Err(AudioReservationRepairError::GapNotOpen),
                "同じ差し込みを二重に確定しないこと"
            );
        }
        for index in &arrival {
            assert_eq!(
                order.plan(
                    Some(&entry(*index, duration_us, None)),
                    first_start_us,
                    false
                ),
                AudioReservationPlacement::Drop,
                "回収した区間は再び差し込まないこと: index={index}"
            );
        }
        assert_eq!(
            order.plan(
                Some(&entry(last_index + 1, duration_us, None)),
                first_start_us,
                false
            ),
            AudioReservationPlacement::Append
        );
        Ok(())
    })?;
    Ok(())
}

/// FIFO の出力では差し込みが起きず、追記する音の媒体時刻は戻らないこと
///
/// 一定間隔の音が任意の順で、重複も含めて届く。Object の位置は媒体時刻の順に付ける (一部の
/// 音は位置が分からない)。出力は FIFO であり、書ける位置は直前の予約の終端と今から予約できる
/// 最も早い時刻の大きい方である。追記する音は、媒体の隙間がある場合も含め、書ける位置から
/// 予約する (FIFO へ隙間を積んでから音を積む)。このとき次を確かめる。
///
/// - 計画が差し込みにならない (書き込み済みの区間へは差し込めない)
/// - 追記するのは、それまでに追記した音より媒体時刻が新しい音だけであり、それ以外は捨てる
///   (出力の位置が進んでも媒体位置を戻さない)
#[test]
fn fifo_output_never_repairs_and_never_appends_older_media() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let duration_us = 20_000i64;
        let count = noprop::sample_usize_in(ctx, 1..=30);
        // 届く順: 入れ替えに加えて、同じ音の重複を混ぜる
        let mut deliveries: Vec<i64> = shuffled(ctx, count)
            .into_iter()
            .map(|index| index as i64)
            .collect();
        for _ in 0..noprop::sample_usize_in(ctx, 0..=5) {
            let duplicate = deliveries[noprop::sample_usize_in(ctx, 0..=deliveries.len() - 1)];
            let position = noprop::sample_usize_in(ctx, 0..=deliveries.len());
            deliveries.insert(position, duplicate);
        }
        let located: Vec<bool> = (0..count).map(|_| noprop::sample_bool(ctx)).collect();

        let mut order = AudioReservationOrder::new();
        let mut now_us = 1_000_000i64;
        let mut queued_end_us = now_us;
        let mut newest_appended: Option<i64> = None;
        for index in deliveries {
            now_us += noprop::sample_usize_in(ctx, 0..=30_000) as i64;
            let location = located[index as usize].then_some(Location {
                group_id: 1,
                object_id: index as u64,
            });
            let media = entry(index, duration_us, location);
            let writable_from_us = queued_end_us.max(now_us + 10_000);
            let placement = order.plan(Some(&media), writable_from_us, false);
            let expected_append = newest_appended.is_none_or(|newest| index > newest);
            match placement {
                AudioReservationPlacement::Append => {
                    assert!(
                        expected_append,
                        "直前に追記した音より古い音を追記した: index={index} newest={newest_appended:?}"
                    );
                    order.commit_append(
                        Some(&media),
                        writable_from_us,
                        duration_us,
                        AudioPlayoutBasis::Arrival,
                    );
                    queued_end_us = writable_from_us + duration_us;
                    newest_appended = Some(index);
                }
                AudioReservationPlacement::Drop => {
                    assert!(
                        !expected_append,
                        "新しい音を捨てた: index={index} newest={newest_appended:?}"
                    );
                }
                AudioReservationPlacement::Repair(repair) => {
                    panic!("FIFO の書き込み済みの区間へ差し込もうとした: index={index} repair={repair:?}");
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}
