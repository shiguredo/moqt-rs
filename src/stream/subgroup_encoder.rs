//! Subgroup 送信の状態機械 (draft-ietf-moq-transport-23 §11.3.1 / §11.3.2)
//!
//! 1 つの Subgroup stream に載せる Object の ID を追跡し、FIRST_OBJECT bit と Object ID Delta を
//! 決め、終端を FIN と RESET_STREAM のどちらにするかを判定する。
//!
//! Sans I/O である。バイト列の書き出しと stream の終端は呼び出し側が行う。

use crate::error::MessageError;
use crate::message::common::Location;
use crate::session::types::DataStreamResetReason;

/// Subgroup Stream の終端方法 (sans I/O)
///
/// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) の MUST に対応する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubgroupTermination {
    /// 配送すべき Object をすべて配送したため FIN で閉じる
    Fin,
    /// 配送すべき Object を配送せずに閉じるため RESET_STREAM で閉じる
    Reset,
}

impl SubgroupTermination {
    /// RESET で閉じる場合の Stream Reset Error Code (FIN の場合は `None`)
    ///
    /// 購読者側のフィルタ不通過 / Start Location や End Group の更新による配送中止のいずれも
    /// 「送信側の都合で配送を中止した」ため CANCELLED を使う
    /// (draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes))。
    pub fn reset_error_code(self) -> Option<u64> {
        match self {
            SubgroupTermination::Fin => None,
            SubgroupTermination::Reset => Some(DataStreamResetReason::Cancelled.error_code()),
        }
    }
}

/// Subgroup の Object ID 追跡とヘッダ送信の状態 (sans I/O)
///
/// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) / §2.2 (Subgroups): FIRST_OBJECT bit は
/// 「その subgroup stream の最初の Object が original publisher により subgroup に公開された
/// 最初の Object である」ことを示す。Object 0 がフィルタ不通過でスキップされた場合は false に
/// する必要があるため、最初の Pass までヘッダ送信を遅延して確定させる。
///
/// 終端方法も併せて追跡する。判定規則は [`SubgroupWriteState::termination`] を参照。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
#[derive(Debug)]
pub struct SubgroupWriteState {
    /// Subgroup の Group ID (省略した Object の Location を組み立てるために使う)
    group_id: u64,
    /// この Subgroup が最初に送る Object の Object ID
    ///
    /// 1 Group を 1 Subgroup に載せる `group` モードでは常に 0 である。1 Object を
    /// 1 Subgroup に載せる `object` モードでは、その Object の Group 内の ID になる。
    /// FIRST_OBJECT bit の判定 (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header)) に使う。
    first_object_id: u64,
    /// 次に送信を試みる Object ID
    next_object_id: u64,
    /// 直前の Pass 済み Object ID (デルタ計算用)
    prev_object_id: Option<u64>,
    /// ワイヤへのヘッダ送信を決めたか
    header_sent: bool,
    /// Subgroup 開始時点の Start Location の snapshot (`None` は Location Filter 無し)
    start_location: Option<Location>,
    /// 省略した Object のうち最後の (最も大きい) Location
    ///
    /// 省略する Object の Location は単調増加するため、最大値だけを保持すれば
    /// 「省略した Object のうち Start Location 以降のものがあるか」を判定できる。
    max_skipped_location: Option<Location>,
}

impl SubgroupWriteState {
    /// 初期状態 (Object ID 0、直前の Pass なし、Skip なし) を返す
    ///
    /// `start_location` には Subgroup 開始時点の購読の Start Location を渡す (判定規則は
    /// [`SubgroupWriteState::termination`] を参照)。
    pub fn new(group_id: u64, first_object_id: u64, start_location: Option<Location>) -> Self {
        Self {
            group_id,
            first_object_id,
            next_object_id: first_object_id,
            prev_object_id: None,
            header_sent: false,
            start_location,
            max_skipped_location: None,
        }
    }

    /// 次に送信を試みる Object ID
    pub fn current_object_id(&self) -> u64 {
        self.next_object_id
    }

    /// Subgroup 開始時点の Start Location を返す (Location Filter が無ければ `None`)
    pub fn start_location(&self) -> Option<Location> {
        self.start_location
    }

    /// 省略した Object のうち最後の Location を返す (省略が無ければ `None`)
    pub fn max_skipped_location(&self) -> Option<Location> {
        self.max_skipped_location
    }

    /// 次に送信する Object の Object ID Delta を返す
    ///
    /// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header): 最初の Object は絶対 ID を送り、
    /// 以降は直前の Pass 済み Object ID との差から 1 を引いた Object ID Delta を送る
    /// (受信側は前の Object ID に delta + 1 を加算して絶対 ID を復元する)。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn current_object_id_delta(&self) -> u64 {
        match self.prev_object_id {
            None => self.next_object_id,
            Some(prev) => self.next_object_id - prev - 1,
        }
    }

    /// 次に送る Object ID を、アプリが採番した値へ進める
    ///
    /// 動的 Track のようにアプリが Object ID を採番する経路で、連続しない Object ID を
    /// 送るときに使う。欠番の Object はフィルタによる省略ではないため
    /// `max_skipped_location` を更新せず、`object_id` を次の送信位置にする。
    /// `object_id` が現在の送信位置より小さい場合は順序が戻るため拒否する。
    pub fn advance_to(&mut self, object_id: u64) -> Result<(), MessageError> {
        if object_id < self.next_object_id {
            return Err(MessageError::ProtocolViolation(
                "subgroup object ID must not go backwards",
            ));
        }
        self.next_object_id = object_id;
        Ok(())
    }

    /// フィルタ不通過の Object を記録して次の ID へ進める
    ///
    /// 省略の理由 (PAUSED=1 / Location Filter / Range Filter) は区別しない。
    /// 呼び出し側は Object ID の昇順で呼ぶため、保持するのは最後の Location だけでよい。
    pub fn on_skip(&mut self) -> Result<(), MessageError> {
        self.max_skipped_location = Some(Location {
            group_id: self.group_id,
            object_id: self.next_object_id,
        });
        self.next_object_id =
            self.next_object_id
                .checked_add(1)
                .ok_or(MessageError::ProtocolViolation(
                    "subgroup object ID space is exhausted",
                ))?;
        Ok(())
    }

    /// Pass した Object を記録し、最初の Pass なら送信すべき `first_object` を返す
    pub fn on_pass(&mut self) -> Result<Option<bool>, MessageError> {
        let object_id = self.next_object_id;
        let first_object = if self.header_sent {
            None
        } else {
            self.header_sent = true;
            Some(object_id == self.first_object_id)
        };
        self.prev_object_id = Some(object_id);
        self.next_object_id = object_id
            .checked_add(1)
            .ok_or(MessageError::ProtocolViolation(
                "subgroup object ID space is exhausted",
            ))?;
        Ok(first_object)
    }

    /// Subgroup の終端方法を決める
    ///
    /// 次のいずれかに該当すれば RESET、すべて該当しなければ FIN である。
    ///
    /// - ワイヤへ `SUBGROUP_HEADER` を一度も送っていない (最初の Object が Pass しなかった)。
    ///   Subgroup を開始したが配送可能な Object が 1 つも無かった場合であり、購読者へ空の
    ///   Subgroup を通知する意味が無いため RESET で閉じる (RESET_STREAM_AT が使えない制約は
    ///   `SubgroupWriter::finish` を参照)
    /// - 省略した Object が 1 つでも **Subgroup 開始時点の** Start Location 以降の Location を持つ
    /// - 省略した Object が 1 つでも **終端時点の** Start Location 以降の Location を持つ
    /// - Start Location を持たない (unfiltered) 時点がある購読で 1 つでも省略した
    ///
    /// 1 つ目と 2 つ目の条件は §11.3.2 の FIN 条件 ("If a sender has delivered all objects in a
    /// Subgroup to the QUIC stream, except any Objects with Locations smaller than the
    /// subscription's Start Location, it MUST close the stream with a FIN.") を写したものである。
    /// 例外は "smaller than" のみなので、Start Location と同じ Location の Object も配送対象に
    /// 含まれる (省略した Object の Location は昇順なので、最後に省略した Location だけを見る)。
    ///
    /// Start Location は REQUEST_UPDATE で変わりうるため、**開始時点の snapshot** と
    /// **終端時点の現在値** の両方で判定し、省略した Object がどちらかの時点で配送対象だったなら
    /// RESET 側に倒す。比較は Group 込みの絶対 Location (`(group_id, object_id)` の辞書順) で
    /// 行う。前者は §11.3.2 が RESET の例に挙げる Start Location の拡大
    /// ("A REQUEST_UPDATE moving the subscription's End Group to a smaller Group or the Start
    /// Location to a larger Location") を捉え、後者は §9.5.1 (Updating Subscriptions) が想定する
    /// 縮小・フィルタ削除 ("When a subscriber decreases the Start Location of the Location Filter
    /// ... the Start Location can be smaller than the Track's Largest Object") を捉える。
    /// どちらも FIN を送ると Subgroup を完備と誤認させ、欠落分の FETCH が行われなくなる。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn termination(&self, current_start_location: Option<Location>) -> SubgroupTermination {
        if !self.header_sent {
            return SubgroupTermination::Reset;
        }
        let Some(max_skipped) = self.max_skipped_location else {
            return SubgroupTermination::Fin;
        };
        // どちらかの時点で Location Filter が無いなら、省略した Object はすべて配送対象だった
        let (Some(start), Some(current)) = (self.start_location, current_start_location) else {
            return SubgroupTermination::Reset;
        };
        if max_skipped < start.min(current) {
            SubgroupTermination::Fin
        } else {
            SubgroupTermination::Reset
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Group `group_id` / Object ID `object_id` の Location を返す
    fn loc(group_id: u64, object_id: u64) -> Location {
        Location {
            group_id,
            object_id,
        }
    }

    /// Group `group_id` の Subgroup と Start Location の状態を作る
    fn state_in_group(group_id: u64, start_location: Option<Location>) -> SubgroupWriteState {
        SubgroupWriteState::new(group_id, 0, start_location)
    }

    /// Start Location を持たない (unfiltered) 購読の状態を作る
    fn state_unfiltered() -> SubgroupWriteState {
        state_in_group(7, None)
    }

    /// Start Location が `loc(7, object_id)` の状態を作る
    fn state_at(start_object_id: u64) -> SubgroupWriteState {
        state_in_group(7, Some(loc(7, start_object_id)))
    }

    // Object 0 が Pass した場合は FIRST_OBJECT を true で送り、FIN で終端する
    #[test]
    fn first_object_true_when_object_zero_passes() {
        let mut state = state_unfiltered();
        assert_eq!(state.current_object_id(), 0);
        assert_eq!(state.current_object_id_delta(), 0);
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
        assert_eq!(state.termination(None), SubgroupTermination::Fin);
    }

    // Object 0 が Skip されて Object 1 が最初の Pass になった場合は FIRST_OBJECT を false で送る
    #[test]
    fn first_object_false_when_object_zero_is_skipped() {
        let mut state = state_unfiltered();
        state.on_skip().expect("Object ID を進められること");
        assert_eq!(state.current_object_id(), 1);
        // 最初の Pass は絶対 ID が delta になる
        assert_eq!(state.current_object_id_delta(), 1);
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(false)
        );
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
        // Start Location が無い購読では Object 0 も配送対象なので reset 側になる
        assert_eq!(state.termination(None), SubgroupTermination::Reset);
    }

    // 連続して Pass した場合の delta は 0 になる
    #[test]
    fn object_id_delta_is_zero_for_consecutive_passes() {
        let mut state = state_unfiltered();
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        assert_eq!(state.current_object_id_delta(), 0);
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
    }

    // Pass の間に Skip が挟まっても delta は直前の Pass 済み ID 基準になる
    #[test]
    fn object_id_delta_counts_skipped_gap() {
        let mut state = state_unfiltered();
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        state.on_skip().expect("Object ID を進められること");
        assert_eq!(state.current_object_id(), 2);
        assert_eq!(state.current_object_id_delta(), 1);
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
    }

    // 配送可能な Object が 1 つも無かった Writer は reset で終端する
    //
    // 一度も write_object を呼ばなかった場合と、省略だけがあった場合のどちらもこの分岐になる
    #[test]
    fn termination_is_reset_when_no_object_passes() {
        let state = state_unfiltered();
        assert_eq!(state.termination(None), SubgroupTermination::Reset);
        let mut skipped = state_unfiltered();
        skipped.on_skip().expect("Object ID を進められること");
        assert_eq!(skipped.termination(None), SubgroupTermination::Reset);
    }

    // 省略が無ければ FIN で終端する
    #[test]
    fn termination_is_fin_when_nothing_is_skipped() {
        let mut state = state_at(3);
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
        assert_eq!(state.termination(Some(loc(7, 3))), SubgroupTermination::Fin);
    }

    // Start Location より前の Object だけを省略した場合は FIN で終端する
    //
    // draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) の FIN 条件のとおり
    #[test]
    fn termination_is_fin_when_only_objects_before_start_are_skipped() {
        let mut state = state_at(3);
        // Object 0 / 1 / 2 は Start Location (Object 3) より前なので省略してよい
        state.on_skip().expect("Object ID を進められること");
        state.on_skip().expect("Object ID を進められること");
        state.on_skip().expect("Object ID を進められること");
        // 最初の Pass は Object 3 なので FIRST_OBJECT は false
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(false)
        );
        assert_eq!(state.termination(Some(loc(7, 3))), SubgroupTermination::Fin);
    }

    // Start Location と同じ Location の Object を省略した場合は reset で終端する
    //
    // FIN 条件が除外するのは "smaller than" のみであり Start Location 自身は配送対象である
    #[test]
    fn termination_is_reset_when_object_at_start_is_skipped() {
        let mut state = state_at(5);
        // Object 0 を配送してヘッダを送り、Object 1..5 を省略する
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        for _ in 0..4 {
            state.on_skip().expect("Object ID を進められること");
        }
        // 省略した最後の Object は Start Location (Object 5) の 1 つ前なので FIN
        assert_eq!(state.termination(Some(loc(7, 5))), SubgroupTermination::Fin);
        // Object 5 (= Start Location) を省略すると reset 側になる
        state.on_skip().expect("Object ID を進められること");
        assert_eq!(
            state.termination(Some(loc(7, 5))),
            SubgroupTermination::Reset
        );
    }

    // 配送を開始した後に Start Location 以降の Object を省略した場合は reset で終端する
    //
    // PAUSED=1 への更新や Range Filter の不通過で配送されなくなった Object がこれにあたる
    // (この層は省略の理由を区別せず Location だけで判定する)
    #[test]
    fn termination_is_reset_when_object_after_start_is_skipped() {
        let mut state = state_at(3);
        // Object 0 / 1 / 2 を省略し、Object 3 / 4 を配送する
        state.on_skip().expect("Object ID を進められること");
        state.on_skip().expect("Object ID を進められること");
        state.on_skip().expect("Object ID を進められること");
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(false)
        );
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
        // Object 5 を省略すると reset 側になる
        state.on_skip().expect("Object ID を進められること");
        assert_eq!(
            state.termination(Some(loc(7, 3))),
            SubgroupTermination::Reset
        );
    }

    // 配送した後の省略が Start Location より前なら FIN のままにする
    #[test]
    fn termination_is_fin_when_later_skip_is_before_start() {
        let mut state = state_at(10);
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        state.on_skip().expect("Object ID を進められること");
        assert_eq!(
            state.termination(Some(loc(7, 10))),
            SubgroupTermination::Fin
        );
    }

    // Start Location が Subgroup 中に拡大した場合も、配送対象だった Object の省略は reset 側
    //
    // draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) は Start Location の拡大を
    // reset の例に挙げる。省略した時点では配送対象だったため、終端時点の Start Location が
    // その後ろにあっても reset 側に倒す (開始時点の snapshot の寄与)
    #[test]
    fn termination_is_reset_when_start_location_grows_after_skip() {
        let mut state = state_at(0);
        // Object 0..4 を配送し、Object 5..7 を省略する
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        for _ in 0..4 {
            state.on_pass().expect("Object ID を進められること");
        }
        for _ in 0..3 {
            state.on_skip().expect("Object ID を進められること");
        }
        // 終端時点の Start Location は Object 8 まで拡大しており、省略した Object 5..7 は現在の
        // Start Location より前だが、省略した時点では配送対象 (Object 0 以降) だったため reset 側
        assert_eq!(
            state.termination(Some(loc(7, 8))),
            SubgroupTermination::Reset
        );
    }

    // Subgroup 開始時点で Location Filter が無かった場合も、途中で追加された Start Location より
    // 前の Object の省略は reset 側
    //
    // 省略した時点ではすべての Object が配送対象だった (開始時点の snapshot が `None` の寄与)
    #[test]
    fn termination_is_reset_when_filter_is_added_after_skip() {
        let mut state = state_unfiltered();
        // Object 0..4 を配送し、Object 5 / 6 / 7 を省略する
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        for _ in 0..4 {
            state.on_pass().expect("Object ID を進められること");
        }
        for _ in 0..3 {
            state.on_skip().expect("Object ID を進められること");
        }
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
        // 終端時点で Start Location が Object 8 に追加されていても、省略時点では配送対象だった
        assert_eq!(
            state.termination(Some(loc(7, 8))),
            SubgroupTermination::Reset
        );
    }

    // Start Location が Subgroup 中に縮小した場合、縮小前に省略した Object が配送対象に戻るため
    // reset 側
    //
    // draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions) は Start Location の縮小を
    // 想定する。FIN を送ると Subgroup が完備と誤認され、欠落分の FETCH が行われなくなる
    // (終端時点の現在値の寄与)
    #[test]
    fn termination_is_reset_when_start_location_shrinks_after_skip() {
        let mut state = state_at(10);
        // Object 0..9 を省略し、Object 10 から配送する
        for _ in 0..10 {
            state.on_skip().expect("Object ID を進められること");
        }
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(false)
        );
        // 開始時点の Start Location より前の省略だけだったとしても、終端時点で縮小していれば
        // 省略した Object が配送対象に含まれる
        assert_eq!(
            state.termination(Some(loc(7, 5))),
            SubgroupTermination::Reset
        );
    }

    // 終端時点で Location Filter が削除された場合も、省略した Object はすべて配送対象になる
    #[test]
    fn termination_is_reset_when_filter_is_removed_after_skip() {
        let mut state = state_at(10);
        for _ in 0..10 {
            state.on_skip().expect("Object ID を進められること");
        }
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(false)
        );
        assert_eq!(state.termination(None), SubgroupTermination::Reset);
    }

    // 別 Group を Start Location に持つ購読では、Group が小さい Object の省略は FIN のまま
    //
    // Location の比較が (group_id, object_id) の辞書順であることを固定する
    #[test]
    fn termination_is_fin_when_skipped_group_is_before_start() {
        let mut state = state_in_group(5, Some(loc(7, 0)));
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        state.on_skip().expect("Object ID を進められること");
        assert_eq!(state.termination(Some(loc(7, 0))), SubgroupTermination::Fin);
    }

    // object モード (Subgroup ごとに 1 Object) では、最初の Object が Object ID 0 でなくても
    // FIRST_OBJECT を true で送る
    //
    // draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) の FIRST_OBJECT は「この
    // Subgroup の最初の Object が publisher によりその Subgroup に最初に公開された Object」
    // を示す。Subgroup を Object ごとに開くので、Object ID が 0 以外でも true になる
    #[test]
    fn first_object_true_for_a_single_object_subgroup_with_non_zero_object_id() {
        let mut state = SubgroupWriteState::new(7, 3, None);
        assert_eq!(state.current_object_id(), 3);
        assert_eq!(state.current_object_id_delta(), 3);
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        assert_eq!(state.termination(None), SubgroupTermination::Fin);
    }

    // アプリが採番した Object ID の欠番は、フィルタによる省略として記録しない
    //
    // 動的 Track の Object ID はアプリが決めるため、存在しない Object ID を挟んで
    // 次の Object を送れる必要がある。欠番を `on_skip` で埋めると終端が RESET になり、
    // 欠番が配送対象だったと誤認させる
    #[test]
    fn advance_to_skips_missing_object_ids_without_marking_skipped() {
        let mut state = SubgroupWriteState::new(7, 5, None);
        state
            .advance_to(5)
            .expect("現在の Object ID への前進は成功すること");
        assert_eq!(
            state.on_pass().expect("Object ID を進められること"),
            Some(true)
        );
        state
            .advance_to(7)
            .expect("欠番を挟んで次の Object ID へ進めること");
        assert_eq!(state.current_object_id(), 7);
        assert_eq!(state.current_object_id_delta(), 1);
        assert_eq!(state.on_pass().expect("Object ID を進められること"), None);
        assert_eq!(state.termination(None), SubgroupTermination::Fin);
    }

    // 戻る Object ID への前進は拒否すること
    #[test]
    fn advance_to_rejects_backwards_object_id() {
        let mut state = SubgroupWriteState::new(7, 5, None);
        state.on_pass().expect("Object ID を進められること");
        assert!(
            state.advance_to(4).is_err(),
            "現在の送信位置より小さい Object ID は拒否すること"
        );
    }

    // FIN の場合は Stream Reset Error Code を持たず、RESET の場合は CANCELLED を持つ
    #[test]
    fn reset_error_code_is_none_for_fin_and_cancelled_for_reset() {
        assert_eq!(SubgroupTermination::Fin.reset_error_code(), None);
        assert_eq!(
            SubgroupTermination::Reset.reset_error_code(),
            Some(DataStreamResetReason::Cancelled.error_code())
        );
    }
}

/// Object ID の上限では wrap せずエラーにすること
#[test]
fn object_id_exhaustion_is_an_error() {
    let mut skipped = SubgroupWriteState::new(7, u64::MAX, None);
    assert!(
        skipped.on_skip().is_err(),
        "skip の Object ID 加算はエラーにすること"
    );
    let mut passed = SubgroupWriteState::new(7, u64::MAX, None);
    assert!(
        passed.on_pass().is_err(),
        "pass の Object ID 加算はエラーにすること"
    );
}
