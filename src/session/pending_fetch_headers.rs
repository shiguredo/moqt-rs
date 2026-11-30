//! 対応 PUBLISH の受理を待つ fill FETCH_HEADER の保留集合
//!
//! draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §3.4.1 (Opening and Closing Fill Fetch
//! Streams) は、FILL_PARAMETERS 付きの PUBLISH を送る publisher が初回 fill の fill fetch
//! stream を開くと定める。PUBLISH は bidi request stream、fill fetch stream は uni data
//! stream であり両者の到着順序は保証されないため、PUBLISH の処理前に fill の FETCH_HEADER が
//! 届きうる。
//!
//! draft-ietf-moq-transport-23 §11.4.1 (Fetch Header) は未知の Request ID を持つ
//! FETCH_HEADER の扱いを定めていない。このため Session は未知の Request ID をセッション終了
//! にせず再試行可能な結果として返し、呼び出し側が decode 済みヘッダと stream を保留した
//! うえで、対応する PUBLISH の受理後に Session へ再通知する。本モジュールはその保留の
//! 状態管理だけを担う。oneshot の待機、stream の読み取り停止、タイマーは I/O 層に残す。
//!
//! 保留は接続ごとの資源であるため、上限件数と期限を設ける。PUBLISH を送らずに fill だけを
//! 開き続ける peer で保留が無制限に増えないようにするためである。
//!
//! このモジュールは sans I/O である。時刻は呼び出し側の単調増加するミリ秒 (`now_ms`) で受け、
//! 期限切れの判定は [`PendingFetchHeaders::take_expired`] の中だけで行う。呼び出し側は
//! 同じ時計の値で [`PendingFetchHeaders::insert`] と [`PendingFetchHeaders::take_expired`] を
//! 呼ぶこと。
//!
//! 節番号・規則は draft 由来であり、将来の draft 改版で変わる可能性がある。

use crate::session::types::DataStreamId;
use crate::stream::fetch::FetchHeader;
use alloc::vec::Vec;
use hashbrown::HashMap;

/// 対応 PUBLISH の受理待ちで保留した fill FETCH_HEADER 1 件
///
/// 保留のキーは `header.request_id` である。decode 済みのヘッダをそのまま保持するため、
/// 再通知では stream のバイト列ではなくこの値を使える。
#[derive(Debug, Clone, PartialEq)]
pub struct PendingFetchHeader {
    /// fill fetch stream の stream id
    ///
    /// 保留を破棄するときは、呼び出し側がこの stream を Session の会計から解放する。
    pub stream_id: DataStreamId,
    /// decode 済みの FETCH_HEADER
    pub header: FetchHeader,
    /// 保留の期限 (挿入時の `now_ms` + `timeout_ms`)
    ///
    /// 呼び出し側のミリ秒時計での値であり、[`PendingFetchHeaders::take_expired`] が
    /// `deadline_ms <= now_ms` で期限切れを判定する。
    pub deadline_ms: u64,
}

/// 対応 PUBLISH の受理待ちで保留する fill FETCH_HEADER の集合
///
/// Request ID をキーに 1 件だけ保持する。同じ Request ID の fill を 2 本目に受けた場合は、
/// [`Self::insert`] が後着の entry で置き換える。上限件数と期限は [`Self::new`] で指定し、
/// 上限を超える挿入は集合を変えずに `Err` を返す。期限は [`Self::take_expired`] を呼んだ
/// ときだけ判定する。
///
/// 上限・期限を管理するのは本型である。I/O 層は「いつ・どの stream を破棄するか」だけを
/// 決めればよい。
#[derive(Debug)]
pub struct PendingFetchHeaders {
    /// Request ID → 保留エントリ
    entries: HashMap<u64, PendingFetchHeader>,
    /// 同時に保持できる entry の上限件数
    capacity: usize,
    /// 挿入から期限切れまでのミリ秒
    timeout_ms: u64,
}

impl PendingFetchHeaders {
    /// 上限件数と期限を指定して空の保留集合を作る
    ///
    /// `capacity` は同時に保持できる entry の上限件数、`timeout_ms` は挿入から期限切れまでの
    /// ミリ秒である。`capacity` が 0 の場合、すべての [`Self::insert`] は `Err` を返す。
    pub fn new(capacity: usize, timeout_ms: u64) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            timeout_ms,
        }
    }

    /// decode 済みの FETCH_HEADER を保留へ挿入する
    ///
    /// 期限は `now_ms + timeout_ms` である (`u64` の範囲へ飽和させる)。`now_ms` は
    /// 呼び出し側の単調増加するミリ秒時計であり、同じ時計の値を
    /// [`Self::take_expired`] にも渡すこと。
    ///
    /// 同じ Request ID の entry が既にある場合は、後着の entry で置き換える。Request ID を
    /// キーに 1 件だけ保持するためである。置き換えられた entry は集合から削除され、呼び出し
    /// 側へは返らない。置き換え前の stream を後始末する必要がある呼び出し側は、置き換えを
    /// 検出できるよう [`Self::resolve`] で先に取り出してから挿入すること。
    ///
    /// 同じ Request ID の entry が無く、保持件数が `capacity` に達している場合は、集合を
    /// 変更せず `Err` で新しく作った entry を返す。呼び出し側は、その entry の `stream_id` の
    /// stream を破棄できる。
    pub fn insert(
        &mut self,
        now_ms: u64,
        stream_id: DataStreamId,
        header: FetchHeader,
    ) -> Result<(), PendingFetchHeader> {
        let deadline_ms = now_ms.saturating_add(self.timeout_ms);
        let entry = PendingFetchHeader {
            stream_id,
            header,
            deadline_ms,
        };
        let request_id = entry.header.request_id;
        // 同じ Request ID は 1 件だけ保持する。置き換えでは件数が増えないため、上限判定より
        // 先に置き換えの有無を確認する
        if self.entries.contains_key(&request_id) {
            self.entries.insert(request_id, entry);
            return Ok(());
        }
        // 新規挿入が上限を超える場合は、作った entry をそのまま返して呼び出し側に stream を
        // 破棄させる。集合には加えない
        if self.entries.len() >= self.capacity {
            return Err(entry);
        }
        self.entries.insert(request_id, entry);
        Ok(())
    }

    /// 指定した Request ID の保留を取り出す
    ///
    /// 対応する PUBLISH の受理時と、同じ Request ID の entry を置き換える前に呼ぶ。取り出した
    /// entry は集合から削除される。未登録の Request ID に対しては `None` を返す。
    pub fn resolve(&mut self, request_id: u64) -> Option<PendingFetchHeader> {
        self.entries.remove(&request_id)
    }

    /// 指定した Request ID の保留を参照する (集合からは取り出さない)
    ///
    /// 期限で待機を打ち切った呼び出し側が、その後に同じ Request ID の entry が置き換えられて
    /// いないかを stream id で確認するために使う。
    pub fn get(&self, request_id: u64) -> Option<&PendingFetchHeader> {
        self.entries.get(&request_id)
    }

    /// 期限切れの保留をすべて取り出す
    ///
    /// `deadline_ms <= now_ms` の entry を取り出して返す。取り出した entry は集合から削除
    /// される。返る順序は保証しない (Request ID ごとの entry をまとめて破棄する用途を想定する)。
    pub fn take_expired(&mut self, now_ms: u64) -> Vec<PendingFetchHeader> {
        // 期限切れのキーを先に集める。走査中に取り除くとイテレータが無効になるため、
        // 一旦キーだけを集めてから取り出す
        let expired: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.deadline_ms <= now_ms)
            .map(|(request_id, _)| *request_id)
            .collect();
        expired
            .into_iter()
            .filter_map(|request_id| self.entries.remove(&request_id))
            .collect()
    }

    /// 保留している entry の件数
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 保留している entry が 1 件も無いか
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テスト用の FETCH_HEADER を作る
    fn fetch_header(request_id: u64) -> FetchHeader {
        FetchHeader { request_id }
    }

    /// 上限件数まで挿入でき、上限を超えた entry は集合を変えずに返ること
    #[test]
    fn insert_respects_capacity() {
        let mut pending = PendingFetchHeaders::new(2, 5_000);
        assert!(
            pending.insert(0, DataStreamId(1), fetch_header(1)).is_ok(),
            "上限未満の挿入は成功すること"
        );
        assert!(
            pending.insert(0, DataStreamId(2), fetch_header(2)).is_ok(),
            "上限ちょうどの挿入は成功すること"
        );
        let rejected = pending
            .insert(10, DataStreamId(3), fetch_header(3))
            .expect_err("上限超過の挿入は Err で返ること");
        assert_eq!(
            rejected.stream_id,
            DataStreamId(3),
            "上限超過で返る entry は挿入しようとした stream を持つこと"
        );
        assert_eq!(
            rejected.header.request_id, 3,
            "上限超過で返る entry は挿入しようとした Request ID を持つこと"
        );
        assert_eq!(
            rejected.deadline_ms, 5_010,
            "上限超過で返る entry の期限は挿入時の now_ms + timeout_ms であること"
        );
        assert_eq!(pending.len(), 2, "上限超過分は集合に加わらないこと");
        assert!(
            pending.resolve(3).is_none(),
            "上限超過分は集合から取り出せないこと"
        );
    }

    /// 期限ちょうどの entry だけが期限切れとして取り出されること
    #[test]
    fn take_expired_removes_only_expired_entries() {
        let mut pending = PendingFetchHeaders::new(4, 100);
        pending
            .insert(0, DataStreamId(1), fetch_header(1))
            .expect("上限未満の挿入は成功すること");
        pending
            .insert(50, DataStreamId(2), fetch_header(2))
            .expect("上限未満の挿入は成功すること");
        assert!(
            pending.take_expired(99).is_empty(),
            "期限前の entry は取り出さないこと"
        );
        let expired = pending.take_expired(100);
        assert_eq!(expired.len(), 1, "期限ちょうどの entry だけを取り出すこと");
        assert_eq!(
            expired[0].header.request_id, 1,
            "先に挿入した entry が期限切れになること"
        );
        assert_eq!(
            expired[0].deadline_ms, 100,
            "取り出した entry の期限が保持されること"
        );
        assert_eq!(pending.len(), 1, "期限切れでない entry は集合に残ること");
        let expired = pending.take_expired(150);
        assert_eq!(
            expired.len(),
            1,
            "後から挿入した entry も期限切れになること"
        );
        assert_eq!(
            expired[0].header.request_id, 2,
            "残った entry が期限切れで取り出されること"
        );
        assert!(pending.is_empty(), "期限切れの取り出しで集合が空になること");
    }

    /// resolve が entry を取り出して集合から削除すること
    #[test]
    fn resolve_returns_entry_and_removes_it() {
        let mut pending = PendingFetchHeaders::new(4, 5_000);
        pending
            .insert(7, DataStreamId(9), fetch_header(11))
            .expect("上限未満の挿入は成功すること");
        let resolved = pending
            .resolve(11)
            .expect("登録済みの Request ID は取り出せること");
        assert_eq!(
            resolved.stream_id,
            DataStreamId(9),
            "取り出した entry は挿入時の stream id を持つこと"
        );
        assert_eq!(
            resolved.header.request_id, 11,
            "取り出した entry は挿入時の FETCH_HEADER を持つこと"
        );
        assert_eq!(
            resolved.deadline_ms, 5_007,
            "取り出した entry の期限は挿入時の now_ms + timeout_ms であること"
        );
        assert!(
            pending.resolve(11).is_none(),
            "同じ Request ID を 2 回取り出すことはできないこと"
        );
        assert!(pending.is_empty(), "取り出した entry は集合に残らないこと");
    }

    /// 同じ Request ID の挿入が後着の entry で置き換わること
    #[test]
    fn insert_replaces_same_request_id() {
        let mut pending = PendingFetchHeaders::new(4, 100);
        pending
            .insert(0, DataStreamId(1), fetch_header(7))
            .expect("上限未満の挿入は成功すること");
        pending
            .insert(10, DataStreamId(2), fetch_header(7))
            .expect("同じ Request ID の置き換えは成功すること");
        assert_eq!(pending.len(), 1, "同じ Request ID は 1 件だけ保持すること");
        let replaced = pending
            .resolve(7)
            .expect("置き換え後の entry を取り出せること");
        assert_eq!(
            replaced.stream_id,
            DataStreamId(2),
            "置き換えでは後着の stream id が残ること"
        );
        assert_eq!(
            replaced.deadline_ms, 110,
            "置き換えでは後着の期限が使われること"
        );
    }
}
