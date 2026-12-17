//! reservation_order の単体テスト
//!
//! moqt-js の `src/playout/audioReservationOrder.test.ts` の境界を移植する。空きへの差し込み
//! 位置と任意の順での回収、FIFO の出力で古い媒体を追記しないことは
//! `pbt/tests/prop_playout/reservation_order.rs` で検証する。
//!
//! 出力の時刻と媒体時刻はマイクロ秒である。moqt-js の出力の秒 (例: 1.02 秒) は
//! マイクロ秒 (1_020_000) へ直して渡す。

use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::playout::reservation_order::{
    AudioRecoverySuccessor, AudioReservationOrder, AudioReservationPlacement, OrderedAudioMedia,
    OrderedAudioTimestampKind,
};
use shiguredo_moqt::playout::scheduler::AudioPlayoutBasis;

/// 1 ミリ秒 (マイクロ秒)
const MS: i64 = 1_000;

/// 壁時計の TIMESTAMP の音を作る (48 kHz モノラル、位置なし)
fn media(start_us: i64, duration_us: i64, epoch: u64) -> OrderedAudioMedia {
    OrderedAudioMedia {
        kind: OrderedAudioTimestampKind::WallClock,
        timestamp_us: start_us,
        duration_us,
        sample_rate: 48_000,
        channel_count: 1,
        epoch,
        location: None,
    }
}

/// 20 ms の音を作る (世代 1)
fn block(start_us: i64) -> OrderedAudioMedia {
    media(start_us, 20 * MS, 1)
}

/// Object の位置を持つ 20 ms の音を作る (世代 1)
fn located(start_us: i64, group_id: u64, object_id: u64) -> OrderedAudioMedia {
    OrderedAudioMedia {
        location: Some(Location {
            group_id,
            object_id,
        }),
        ..block(start_us)
    }
}

/// 時間軸の段差を伴わずに配置を計画する
fn plan(
    order: &mut AudioReservationOrder,
    media: OrderedAudioMedia,
    writable_from_us: i64,
) -> AudioReservationPlacement {
    order.plan(Some(&media), writable_from_us, false)
}

/// 配置が差し込みか
fn is_repair(placement: AudioReservationPlacement) -> bool {
    matches!(placement, AudioReservationPlacement::Repair(_))
}

/// 復号前の順序回復には直前の音の確定済み終端だけを使うこと
#[test]
fn missing_start_uses_only_the_committed_end_of_the_preceding_sound() {
    let mut order = AudioReservationOrder::new();
    let location = Location {
        group_id: 10,
        object_id: 0,
    };
    let successor = AudioRecoverySuccessor {
        kind: OrderedAudioTimestampKind::WallClock,
        timestamp_us: 40 * MS,
        epoch: 1,
    };
    // 未観測の開始時刻を推定して、正常な復号を待たせない
    assert_eq!(order.missing_start_us(location, &successor), None);
    // 媒体長 (20 ms) ではなく、時間圧縮を反映した実際の終端 (18 ms) へつなぐ
    order.commit_append(
        Some(&located(0, 10, 0)),
        1_000 * MS,
        18 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    assert_eq!(
        order.missing_start_us(location, &successor),
        Some(1_018 * MS)
    );
    let other_location = Location {
        group_id: 9,
        object_id: 0,
    };
    assert_eq!(order.missing_start_us(other_location, &successor), None);
    assert_eq!(
        order.missing_start_us(
            location,
            &AudioRecoverySuccessor {
                epoch: 2,
                ..successor
            }
        ),
        None
    );
    assert_eq!(
        order.missing_start_us(
            location,
            &AudioRecoverySuccessor {
                kind: OrderedAudioTimestampKind::MediaTime,
                ..successor
            }
        ),
        None
    );
    // 欠落が 1 音分 (20 ms) 以下、または 2 音分を超える場合は始点を推定しない
    assert_eq!(
        order.missing_start_us(
            location,
            &AudioRecoverySuccessor {
                timestamp_us: 20 * MS,
                ..successor
            }
        ),
        None
    );
    assert_eq!(
        order.missing_start_us(
            location,
            &AudioRecoverySuccessor {
                timestamp_us: 4_000 * MS,
                ..successor
            }
        ),
        None
    );
    // 間に媒体位置不明の音を予約したら、以前の始点を欠落の締切へ流用しない
    order.commit_append(None, 1_018 * MS, 20 * MS, AudioPlayoutBasis::Arrival);
    assert_eq!(order.missing_start_us(location, &successor), None);
}

/// 復号前の順序回復は、欠けた音ではなくその後続を再生できる時刻まで待てること
#[test]
fn successor_start_waits_for_the_next_sound_not_the_missing_one() {
    let mut order = AudioReservationOrder::new();
    let location = Location {
        group_id: 10,
        object_id: 0,
    };
    let successor = AudioRecoverySuccessor {
        kind: OrderedAudioTimestampKind::WallClock,
        timestamp_us: 40 * MS,
        epoch: 1,
    };
    // Group 10 の音は 0〜20 ms。欠けた Group 11 は 20〜40 ms、後続の Group 12 は 40 ms から
    order.commit_append(
        Some(&located(0, 10, 0)),
        1_000 * MS,
        18 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    // 欠けた音の再生位置は 1,018 ms である
    assert_eq!(
        order.missing_start_us(location, &successor),
        Some(1_018 * MS)
    );
    // 後続の再生位置は、欠けた 20 ms の分だけ後ろになる。ここまでは復号を待てる
    assert_eq!(
        order.successor_start_us(location, &successor),
        Some(1_038 * MS)
    );
    // 位置・世代・種類が合わない入力では、どちらの時刻も推定しない
    let other_location = Location {
        group_id: 9,
        object_id: 0,
    };
    assert_eq!(order.successor_start_us(other_location, &successor), None);
    assert_eq!(
        order.successor_start_us(
            location,
            &AudioRecoverySuccessor {
                epoch: 2,
                ..successor
            }
        ),
        None
    );
    assert_eq!(
        order.successor_start_us(
            location,
            &AudioRecoverySuccessor {
                kind: OrderedAudioTimestampKind::MediaTime,
                ..successor
            }
        ),
        None
    );
    assert_eq!(
        order.successor_start_us(
            location,
            &AudioRecoverySuccessor {
                timestamp_us: 4_000 * MS,
                ..successor
            }
        ),
        None
    );
}

/// 締切を過ぎた入力と、出力上の空きを確保できなかった入力を差し込まない
#[test]
fn plan_drops_media_that_cannot_fit_a_writable_gap() {
    let mut order = AudioReservationOrder::new();
    order.commit_append(
        Some(&block(0)),
        1_000 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    order.commit_append(
        Some(&block(40 * MS)),
        1_040 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    // 空きは出力の 1.02〜1.04 秒、媒体の 20〜40 ms
    assert!(
        is_repair(plan(&mut order, block(20 * MS), 1_020 * MS)),
        "開始座標と同じ境界は書けること"
    );
    assert_eq!(
        plan(&mut order, block(20 * MS), 1_020 * MS + 10),
        AudioReservationPlacement::Drop,
        "開始を後ろへ押し直さないこと"
    );
    // 右の境界で一部が重なる入力も、予約済みの音を置き換えない
    assert_eq!(
        plan(&mut order, block(30 * MS), 1_001 * MS),
        AudioReservationPlacement::Drop
    );
    // サンプルレートやチャンネル数が違う音は差し込まない
    let stereo = OrderedAudioMedia {
        channel_count: 2,
        ..block(20 * MS)
    };
    assert_eq!(
        plan(&mut order, stereo, 1_001 * MS),
        AudioReservationPlacement::Drop
    );

    // 出力上に空きが無い (後続を前の音の終端へ詰めた) なら、媒体の隙間があっても差し込まない
    let mut absorbed = AudioReservationOrder::new();
    absorbed.commit_append(
        Some(&block(0)),
        1_000 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    absorbed.commit_append(
        Some(&block(40 * MS)),
        1_020 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    assert_eq!(
        plan(&mut absorbed, block(20 * MS), 1_001 * MS),
        AudioReservationPlacement::Drop
    );
}

/// 同期の世代を取り直したら古い空きを使わず、購読の初期化でだけ順序を忘れる
#[test]
fn plan_ignores_gaps_of_an_old_epoch_and_reset_forgets_the_order() {
    let mut order = AudioReservationOrder::new();
    order.commit_append(
        Some(&block(0)),
        1_000 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    order.commit_append(
        Some(&block(40 * MS)),
        1_040 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    assert_eq!(
        plan(&mut order, media(20 * MS, 20 * MS, 2), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "別の世代の空きへ差し込まないこと"
    );
    assert_eq!(
        plan(&mut order, media(60 * MS, 20 * MS, 2), 1_001 * MS),
        AudioReservationPlacement::Append
    );
    order.reset();
    assert_eq!(
        plan(&mut order, media(20 * MS, 20 * MS, 2), 1_001 * MS),
        AudioReservationPlacement::Append,
        "初期化した後は順序を忘れること"
    );
}

/// 送信側の時計補正で時刻が少し重なっても、前へ進む新しい音は捨てない
#[test]
fn plan_appends_slightly_overlapping_media_that_moves_forward() {
    let mut order = AudioReservationOrder::new();
    order.commit_append(
        Some(&block(0)),
        1_000 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    // 時刻ラベルのわずかな重複は、別の Object の PCM が同じであるという証拠ではない
    assert_eq!(
        plan(&mut order, block(19_950), 1_001 * MS),
        AudioReservationPlacement::Append
    );
    assert_eq!(
        plan(&mut order, media(19 * MS, MS, 1), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "終端が進まない区間は追記しないこと"
    );
}

/// Object の位置が古い音は時刻だけが進んでも追記せず、本当に次の Object の時計補正は許す
#[test]
fn plan_prefers_object_locations_over_timestamps() {
    let mut order = AudioReservationOrder::new();
    order.commit_append(
        Some(&located(0, 10, 0)),
        1_000 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    order.commit_append(
        Some(&located(40 * MS, 10, 2)),
        1_040 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    assert_eq!(
        plan(&mut order, located(60 * MS, 10, 1), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "位置が古い音は時刻が進んでも追記しないこと"
    );
    assert_eq!(
        plan(&mut order, located(60 * MS, 10, 2), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "既に出した位置の音は捨てること"
    );
    assert!(is_repair(plan(
        &mut order,
        located(20 * MS, 10, 1),
        1_001 * MS
    )));

    // 時刻が大きく戻っても、位置が次の Object なら追記する (送信側の時計補正)
    let next = located(-3_000 * MS, 10, 3);
    assert_eq!(
        plan(&mut order, next, 1_001 * MS),
        AudioReservationPlacement::Append
    );
    order.commit_append(Some(&next), 1_060 * MS, 20 * MS, AudioPlayoutBasis::Arrival);
    assert_eq!(
        plan(&mut order, located(20 * MS, 10, 1), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "時刻が切り替わる前の空きは使わないこと"
    );
    // 復号の対応が引けず、位置の分からない音を出した
    order.commit_append(
        Some(&block(-2_980 * MS)),
        1_080 * MS,
        20 * MS,
        AudioPlayoutBasis::Arrival,
    );
    assert_eq!(
        plan(&mut order, located(60 * MS, 10, 1), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "位置の分からない出力で既知の位置を忘れないこと"
    );
}

/// 時刻の基準の初期化は古い時刻と空きを捨てるが、既知の受信位置は戻さない
#[test]
fn reset_timestamp_order_keeps_the_known_location() {
    let mut order = AudioReservationOrder::new();
    order.commit_append(
        Some(&located(3_000 * MS, 4, 1)),
        1_000 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    order.commit_append(
        Some(&located(3_040 * MS, 4, 3)),
        1_040 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    order.reset_timestamp_order();
    assert_eq!(
        plan(&mut order, located(3_020 * MS, 4, 2), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "古い位置を差し込まないこと"
    );
    assert_eq!(
        plan(&mut order, located(3_040 * MS, 4, 3), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "古い位置の重複も捨てること"
    );
    assert_eq!(
        plan(&mut order, media(20 * MS, 20 * MS, 2), 1_001 * MS),
        AudioReservationPlacement::Append,
        "新しい時刻の基準は使えること"
    );
}

/// 直前の音の位置が分からなくても、時間軸の段差で進んだ受信位置から再開できる
#[test]
fn plan_resumes_from_an_advanced_location_after_a_timestamp_discontinuity() {
    let mut order = AudioReservationOrder::new();
    order.commit_append(
        Some(&located(3_000 * MS, 4, 2)),
        1_000 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    // 位置の分からない音を出した後
    order.commit_append(
        Some(&block(3_020 * MS)),
        1_020 * MS,
        20 * MS,
        AudioPlayoutBasis::Timestamp,
    );
    // 段差があっても、既知の位置に対して逆順か位置が不明の音で古い基準を捨てない
    assert_eq!(
        order.plan(Some(&located(20 * MS, 4, 1)), 1_001 * MS, true),
        AudioReservationPlacement::Drop
    );
    assert_eq!(
        order.plan(Some(&block(20 * MS)), 1_001 * MS, true),
        AudioReservationPlacement::Drop
    );
    // 位置が進んでも、段差が無ければ時刻の逆行を信じない
    assert_eq!(
        order.plan(Some(&located(20 * MS, 4, 4)), 1_001 * MS, false),
        AudioReservationPlacement::Drop
    );
    assert_eq!(
        order.plan(Some(&located(20 * MS, 4, 4)), 1_001 * MS, true),
        AudioReservationPlacement::Append
    );
}

/// 開いている空きは 32 個までで、超えたら出力上で古い空きから捨てる
#[test]
fn commit_append_keeps_at_most_32_open_gaps() {
    let mut order = AudioReservationOrder::new();
    // 40 ms ごとに 20 ms の音を 34 個並べ、間の 20 ms を 33 個の空きにする
    for index in 0..34 {
        order.commit_append(
            Some(&block(index * 40 * MS)),
            1_000 * MS + index * 40 * MS,
            20 * MS,
            AudioPlayoutBasis::Timestamp,
        );
    }
    assert_eq!(
        plan(&mut order, block(20 * MS), 1_001 * MS),
        AudioReservationPlacement::Drop,
        "最も古い空きは捨てること"
    );
    assert!(
        is_repair(plan(&mut order, block(60 * MS), 1_001 * MS)),
        "2 番目以降の空きは残すこと"
    );
}
