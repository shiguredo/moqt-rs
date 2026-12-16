use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::msf::delivery_order::{
    AUDIO_RECENT_OBJECT_LOCATIONS_MAX, AudioDeliveryAdmission, AudioDeliveryOrder,
    VideoDeliveryOrder,
};

/// テスト用の Location を作る
fn loc(group_id: u64, object_id: u64) -> Location {
    Location {
        group_id,
        object_id,
    }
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
        order.last_location(),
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
