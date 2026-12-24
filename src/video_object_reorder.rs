//! object モードで受信した映像 Object の順序を、短い期限の中で回復する
//!
//! draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) の `object` モードでは、
//! publisher は 1 Object を 1 Subgroup に載せ、Object ごとに別の data stream で送る。
//! draft-ietf-moq-transport-23 §2.2 (Subgroups) が順序を保証するのは stream 内だけである
//! ため、同じ Group でも後続の Object が先に届き得る。
//!
//! 本バッファは、復号へ渡してよい Object を次の規則で選ぶ。
//!
//! - キーフレーム (他のフレームを参照しない Object) は、Object ID によらず届いた時点で
//!   すぐに渡す。先に届いた Object ID は購読開始の根拠にならないため、Group の先頭
//!   (Object ID 0) を待たない
//! - 直前に渡した Object の次の Object ID の delta は、待たずに渡す。間の Object ID が
//!   欠けていても、Prior Object ID Gap (draft-ietf-moq-transport-23 §10.9 (Prior Object ID
//!   Gap)) がその分の非存在を示すときは連続とみなす。§2.1.2 は "A gap in the observed
//!   Object IDs does not by itself convey any information about the skipped Objects" と
//!   するため、示されない欠けは未着として扱う
//! - 未着の Object がある間の delta は保留する。保留は最初に保留した Object の受信から
//!   [`VIDEO_OBJECT_REORDER_MAX_WAIT_US`] までであり、後続の受信で期限を延ばさない。
//!   期限に達するか、保留が [`VIDEO_OBJECT_REORDER_MAX_PENDING`] 個または
//!   [`VIDEO_OBJECT_REORDER_MAX_PENDING_BYTES`] を超える場合は、参照が分からない delta
//!   として保留をすべて捨て、次のキーフレームまで delta を通さない
//! - 新しい Group の Object を受信したら、古い Group の保留を持ち越さずに捨てる。それより
//!   古い Group の Object と、同じ Group で既に渡した Object ID 以前の Object (重複か遅着) は
//!   捨てる
//!
//! 既知の連続区間には待ちを入れない。Object の FIN は Group の完了を示さないため、期限は
//! FIN に依存しない。保留の期限は受信側が Object を受信してからの時間であり、復号や表示
//! までの遅延を保証する値ではない。
//!
//! 時刻は呼び出し側が引数で渡し、時計もタイマーも持たない (sans I/O)。期限は保留中の
//! Object が無くても [`VideoObjectReorderBuffer::expire`] で確定できる。次の
//! [`VideoObjectReorderBuffer::push`] も最初に期限を確かめるため、期限の後に届いた Object で
//! 保留を回復させることは無い。保持する値の型 `T` は呼び出し側が決める。
//!
//! moqt-js の `src/groupObjectOrderer.ts` (`6f70370e`) に対応する。根拠の仕様はドラフトで
//! あり、将来変更される可能性がある。

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::video_decode_order::VideoObjectSkipReason;

/// 欠けた Object を待つ期限 (マイクロ秒)
///
/// 最初に保留した Object の受信から数える。ライブの到着順の入れ替わりを吸収するための
/// 受信側の上限であり、復号や表示までの遅延を保証する値ではない。moqt-js の
/// `GROUP_OBJECT_MAX_WAIT_MS` (20 ms) と同じ値である。
pub const VIDEO_OBJECT_REORDER_MAX_WAIT_US: i64 = 20_000;

/// 保留する Object 数の上限
///
/// moqt-js の `GROUP_OBJECT_MAX_PENDING` と同じ値である。
pub const VIDEO_OBJECT_REORDER_MAX_PENDING: usize = 32;

/// 保留する Object のバイト数の上限
///
/// moqt-js の `GROUP_OBJECT_MAX_PENDING_BYTES` (4 MiB) と同じ値である。
pub const VIDEO_OBJECT_REORDER_MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;

/// 保留の上限の設定
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoObjectReorderConfig {
    /// 欠けた Object を待つ期限 (マイクロ秒)。負の値は 0 として扱う
    pub max_wait_us: i64,
    /// 保留する Object 数の上限
    pub max_objects: usize,
    /// 保留する Object のバイト数の上限
    pub max_bytes: usize,
}

impl Default for VideoObjectReorderConfig {
    fn default() -> Self {
        Self {
            max_wait_us: VIDEO_OBJECT_REORDER_MAX_WAIT_US,
            max_objects: VIDEO_OBJECT_REORDER_MAX_PENDING,
            max_bytes: VIDEO_OBJECT_REORDER_MAX_PENDING_BYTES,
        }
    }
}

/// 並べ替えへ渡す映像 Object
///
/// 映像のサンプルを持つ Object だけを渡すこと。payload を持たない Object (Object Status
/// だけの終端の通知など) は、キーフレームの代わりにも欠けの補完にもならない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoObjectToReorder<T> {
    /// Object の Group ID
    pub group_id: u64,
    /// Group 内の Object ID
    pub object_id: u64,
    /// キーフレーム (他のフレームを参照しない) かどうか
    pub is_key_frame: bool,
    /// この Object の直前にあり、存在しない (今後も存在しない) Object の数
    ///
    /// PRIOR_OBJECT_ID_GAP (draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap)) の値。
    /// Property が無い Object は 0 とする
    /// ([`crate::video_decode_order::prior_object_id_gap_of`] で読む)。
    pub prior_object_id_gap: u64,
    /// 保留の上限に数えるバイト数 (payload と Properties の長さの和)
    ///
    /// `value` に保持する payload が `Bytes` のスライスの場合、元の受信バッファの
    /// 割り当て全体は含まない。
    pub bytes: usize,
    /// Object を受信した時刻 (マイクロ秒)。保留の期限はこの時刻から数える
    ///
    /// 受信してから並べ替えへ渡すまでに別の段で待った場合も、待った分を期限から差し引く
    /// ため、渡した時刻ではなく受信した時刻を使う。
    pub received_at_us: i64,
    /// 呼び出し側が保持する値 (payload など)
    pub value: T,
}

/// 復号へ渡してよい Object
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReorderedVideoObject<T> {
    /// Object の Group ID
    pub group_id: u64,
    /// Group 内の Object ID
    pub object_id: u64,
    /// 呼び出し側が保持していた値 (payload など)
    pub value: T,
}

/// 復号へ渡さずに捨てた Object
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedVideoObject<T> {
    /// Object の Group ID
    pub group_id: u64,
    /// Group 内の Object ID
    pub object_id: u64,
    /// キーフレームかどうか
    pub is_key_frame: bool,
    /// 捨てた理由
    ///
    /// [`VideoObjectSkipReason::Stale`] は古い Group の Object、既に渡した Object ID 以前の
    /// Object、保留中の Object と同じ Object ID の重複である。
    /// [`VideoObjectSkipReason::MissingReference`] は参照する Object が期限までに揃わなかった
    /// delta である。
    pub reason: VideoObjectSkipReason,
    /// 呼び出し側が保持していた値
    pub value: T,
}

/// 1 回の操作の結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoObjectReorderResult<T> {
    /// 復号へ渡してよい Object (渡す順)
    pub ready: Vec<ReorderedVideoObject<T>>,
    /// 捨てた Object
    pub dropped: Vec<DroppedVideoObject<T>>,
}

impl<T> VideoObjectReorderResult<T> {
    /// 何も渡さず、何も捨てていない結果を作る
    fn new() -> Self {
        Self {
            ready: Vec::new(),
            dropped: Vec::new(),
        }
    }
}

/// 現在の Group の進み具合
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Group を始めたばかりで、まだ何も渡していない。キーフレームの到着も短く待つ
    Joining,
    /// 直前に渡した Object から連続する delta を通せる
    Ready,
    /// 参照が欠けたため、キーフレームを待つ。欠落を確定した後の delta には同じ待ちを
    /// 繰り返さない
    AwaitKey,
}

/// 保留中の Object
#[derive(Debug)]
struct PendingObject<T> {
    /// Prior Object ID Gap
    prior_object_id_gap: u64,
    /// 保留の上限に数えるバイト数
    bytes: usize,
    /// 呼び出し側が保持する値
    value: T,
}

/// object モードの映像 Object の順序を、短い期限の中で回復するバッファ
///
/// 購読 (復号経路) ごとに 1 つ持つ。受信した Object を [`VideoObjectReorderBuffer::push`] へ
/// 渡し、戻り値の `ready` の順に復号経路へ流す。購読や配信元を切り替えるときは
/// [`VideoObjectReorderBuffer::reset`] で以前の位置と保留を捨てる。
#[derive(Debug)]
pub struct VideoObjectReorderBuffer<T> {
    /// 保留の上限
    config: VideoObjectReorderConfig,
    /// 現在の Group。まだ何も受信していなければ `None`
    group_id: Option<u64>,
    /// 現在の Group で最後に渡した Object ID。まだ渡していなければ `None`
    last_released_id: Option<u64>,
    /// 現在の Group の進み具合
    phase: Phase,
    /// 保留中の Object (現在の Group のもの、Object ID 順)
    pending: BTreeMap<u64, PendingObject<T>>,
    /// 保留中の Object のバイト数の和
    pending_bytes: usize,
    /// 保留の期限 (マイクロ秒)。保留が無ければ `None`
    ///
    /// 保留を始めたときに決め、後続の受信でも、保留の一部を渡した後でも延ばさない。
    deadline_us: Option<i64>,
}

impl<T> VideoObjectReorderBuffer<T> {
    /// 既定の上限で、何も受信していない状態で作る
    pub fn new() -> Self {
        Self::with_config(VideoObjectReorderConfig::default())
    }

    /// 上限を指定して作る
    ///
    /// 負の期限は 0 として扱う (欠けを待たない)。
    pub fn with_config(mut config: VideoObjectReorderConfig) -> Self {
        config.max_wait_us = config.max_wait_us.max(0);
        Self {
            config,
            group_id: None,
            last_released_id: None,
            phase: Phase::Joining,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            deadline_us: None,
        }
    }

    /// 保留の上限
    pub fn config(&self) -> VideoObjectReorderConfig {
        self.config
    }

    /// 保留の期限 (マイクロ秒)。保留が無ければ `None`
    ///
    /// 呼び出し側は、この時刻に新しい受信が無くても [`VideoObjectReorderBuffer::expire`] を
    /// 呼ぶと、保留を有限の時間で確定できる。
    pub fn hold_deadline_us(&self) -> Option<i64> {
        self.deadline_us
    }

    /// 保留している Object 数
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// 保留している Object のバイト数の和
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// FETCH などで既に順序どおりに復号へ渡した Object を、ライブの起点として記録する
    ///
    /// 渡した Object がキーフレームか、直前の位置から連続している (Prior Object ID Gap が
    /// 欠けを覆う) 場合は、その位置からライブの delta を続けて通す。説明できない欠けが
    /// あれば、ライブはキーフレームを待つ。古い位置の Object は何もしない。
    ///
    /// moqt-js の `observeFill` は保留を扱わない (初回補完の間はライブを別の段で止めて
    /// いるため保留が無い)。本実装はライブと FETCH が並行して届く呼び出し側でも使えるよう、
    /// 最初に `now_us` で期限を確かめ、新しい Group へ移るときは古い Group の保留を捨て、
    /// 起点を進めた後に連続した保留を取り出して返す。保留と同じ位置を記録したときは、
    /// 保留した方を重複として捨てる。
    pub fn observe_fill(
        &mut self,
        group_id: u64,
        object_id: u64,
        is_key_frame: bool,
        prior_object_id_gap: u64,
        now_us: i64,
    ) -> VideoObjectReorderResult<T> {
        // 期限を過ぎた保留を、記録した位置の続きとして回復させない
        let mut result = self.expire(now_us);
        if self.is_stale(group_id, object_id) {
            return result;
        }
        if self.group_id != Some(group_id) {
            self.discard_pending(&mut result);
            self.start_group(group_id);
        }
        if self.pending.contains_key(&object_id) {
            // 同じ位置のライブの Object を保留している。FETCH で渡した方を正とし、保留した方を
            // 重複として捨てる
            if let Some(entry) = self.pending.remove(&object_id) {
                self.pending_bytes = self.pending_bytes.saturating_sub(entry.bytes);
                result.dropped.push(DroppedVideoObject {
                    group_id,
                    object_id,
                    is_key_frame: false,
                    reason: VideoObjectSkipReason::Stale,
                    value: entry.value,
                });
            }
        }
        // 履歴に説明できない飛びがあれば、実際に復号へ渡せる連続区間だけを起点にする
        if is_key_frame || self.is_continuous(object_id, prior_object_id_gap) {
            self.last_released_id = Some(object_id);
            self.phase = Phase::Ready;
            self.drain(group_id, &mut result);
        } else {
            self.phase = Phase::AwaitKey;
        }
        if self.pending.is_empty() {
            self.deadline_us = None;
        }
        result
    }

    /// 受信した Object を追加し、復号へ渡してよい Object と捨てた Object を返す
    ///
    /// `now_us` は今の時刻であり、最初に [`VideoObjectReorderBuffer::expire`] と同じ判定を
    /// 行う。期限と同時、または期限の後に届いた Object では、期限を過ぎた保留を回復させない。
    pub fn push(
        &mut self,
        object: VideoObjectToReorder<T>,
        now_us: i64,
    ) -> VideoObjectReorderResult<T> {
        // 期限の確定が遅れて呼ばれても、期限を過ぎた参照で連続性を回復させない
        let mut result = self.expire(now_us);
        let VideoObjectToReorder {
            group_id,
            object_id,
            is_key_frame,
            prior_object_id_gap,
            bytes,
            received_at_us,
            value,
        } = object;
        if self.is_stale(group_id, object_id) {
            result.dropped.push(DroppedVideoObject {
                group_id,
                object_id,
                is_key_frame,
                reason: VideoObjectSkipReason::Stale,
                value,
            });
            return result;
        }
        if self.group_id != Some(group_id) {
            // 新しい Group を優先し、古い Group の保留を持ち越さない
            self.discard_pending(&mut result);
            self.start_group(group_id);
        }
        if self.pending.contains_key(&object_id) {
            // 保留中の Object の重複は最初の 1 つを使う
            result.dropped.push(DroppedVideoObject {
                group_id,
                object_id,
                is_key_frame,
                reason: VideoObjectSkipReason::Stale,
                value,
            });
            return result;
        }
        if is_key_frame || self.is_continuous(object_id, prior_object_id_gap) {
            self.phase = Phase::Ready;
            self.last_released_id = Some(object_id);
            result.ready.push(ReorderedVideoObject {
                group_id,
                object_id,
                value,
            });
            self.drain(group_id, &mut result);
            return result;
        }
        // 別の段で待った Object も、残った欠けの期限は元の受信から数える
        let deadline_us = received_at_us.saturating_add(self.config.max_wait_us);
        if self.phase == Phase::AwaitKey
            || now_us >= deadline_us
            || self.pending.len() >= self.config.max_objects
            || self.pending_bytes.saturating_add(bytes) > self.config.max_bytes
        {
            // 参照が分からない delta は保留ごと捨て、次のキーフレームを待つ
            self.discard_pending(&mut result);
            self.phase = Phase::AwaitKey;
            result.dropped.push(DroppedVideoObject {
                group_id,
                object_id,
                is_key_frame: false,
                reason: VideoObjectSkipReason::MissingReference,
                value,
            });
            return result;
        }
        self.pending.insert(
            object_id,
            PendingObject {
                prior_object_id_gap,
                bytes,
                value,
            },
        );
        self.pending_bytes = self.pending_bytes.saturating_add(bytes);
        self.deadline_us = Some(
            self.deadline_us
                .map_or(deadline_us, |current| current.min(deadline_us)),
        );
        result
    }

    /// 新しい受信が無くても、期限を過ぎた保留を捨てる
    ///
    /// 期限と同時刻 (`now_us == 期限`) も期限切れとする。保留を捨てた後は、次の
    /// キーフレームまで delta を通さない。
    pub fn expire(&mut self, now_us: i64) -> VideoObjectReorderResult<T> {
        let mut result = VideoObjectReorderResult::new();
        if self
            .deadline_us
            .is_some_and(|deadline_us| now_us >= deadline_us)
        {
            self.discard_pending(&mut result);
            self.phase = Phase::AwaitKey;
        }
        result
    }

    /// 以前の位置と保留をすべて捨てて初期状態に戻す
    ///
    /// 購読や配信元を切り替えるとき (session 移行など) に呼ぶ。旧 session の位置を持ち越すと、
    /// 新しい購読の Object を古いとして捨ててしまう。捨てた保留は返さない。
    pub fn reset(&mut self) {
        self.clear_pending();
        self.group_id = None;
        self.last_released_id = None;
        self.phase = Phase::Joining;
    }

    /// 新しい Group を始める
    fn start_group(&mut self, group_id: u64) {
        self.group_id = Some(group_id);
        self.last_released_id = None;
        self.phase = Phase::Joining;
    }

    /// 古い Group の Object か、現在の Group で既に渡した Object ID 以前の Object か
    fn is_stale(&self, group_id: u64, object_id: u64) -> bool {
        let Some(current_group_id) = self.group_id else {
            return false;
        };
        group_id < current_group_id
            || (group_id == current_group_id
                && self
                    .last_released_id
                    .is_some_and(|last_released_id| object_id <= last_released_id))
    }

    /// 直前に渡した Object から連続しているか
    ///
    /// draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap): Object ID の飛びだけでは
    /// 未着と非存在を区別できない。直前に非存在と明示された範囲が次の期待 ID まで届く
    /// 場合だけ、保留せずに通す。この規則はドラフトの将来の版で変わり得る。
    fn is_continuous(&self, object_id: u64, prior_object_id_gap: u64) -> bool {
        if self.phase != Phase::Ready {
            return false;
        }
        let Some(last_released_id) = self.last_released_id else {
            return false;
        };
        // 既に渡した位置以前は連続ではない (呼び出し側の stale の判定で通常は届かない)。
        // `object_id > last_released_id` のときだけ差を取るため、減算は桁あふれしない
        object_id > last_released_id && object_id - last_released_id - 1 <= prior_object_id_gap
    }

    /// 連続した保留を Object ID 順に取り出す
    ///
    /// 後続のキーフレームから進んだ場合、それ以前に保留していた delta はもう使えないため
    /// 参照不明として捨てる。保留が空になったら期限を消す。
    fn drain(&mut self, group_id: u64, result: &mut VideoObjectReorderResult<T>) {
        while let Some((&object_id, entry)) = self.pending.first_key_value() {
            let prior_object_id_gap = entry.prior_object_id_gap;
            let released_before = self
                .last_released_id
                .is_some_and(|last_released_id| object_id <= last_released_id);
            if !released_before && !self.is_continuous(object_id, prior_object_id_gap) {
                break;
            }
            let Some((_, pending)) = self.pending.pop_first() else {
                break;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(pending.bytes);
            if released_before {
                result.dropped.push(DroppedVideoObject {
                    group_id,
                    object_id,
                    is_key_frame: false,
                    reason: VideoObjectSkipReason::MissingReference,
                    value: pending.value,
                });
            } else {
                self.last_released_id = Some(object_id);
                result.ready.push(ReorderedVideoObject {
                    group_id,
                    object_id,
                    value: pending.value,
                });
            }
        }
        if self.pending.is_empty() {
            self.deadline_us = None;
        }
    }

    /// 保留をすべて参照不明として捨てる
    ///
    /// 保留にはキーフレームが入らない (キーフレームは届いた時点で渡す) ため、捨てた Object は
    /// すべて delta として返す。
    fn discard_pending(&mut self, result: &mut VideoObjectReorderResult<T>) {
        let Some(group_id) = self.group_id else {
            return;
        };
        let pending = core::mem::take(&mut self.pending);
        for (object_id, entry) in pending {
            result.dropped.push(DroppedVideoObject {
                group_id,
                object_id,
                is_key_frame: false,
                reason: VideoObjectSkipReason::MissingReference,
                value: entry.value,
            });
        }
        self.clear_pending();
    }

    /// 保留と期限を消す
    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
        self.deadline_us = None;
    }
}

impl<T> Default for VideoObjectReorderBuffer<T> {
    fn default() -> Self {
        Self::new()
    }
}
