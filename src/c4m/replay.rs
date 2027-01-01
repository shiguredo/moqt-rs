//! c4m のリプレイキャッシュで共有する期限管理
//!
//! CAT の bearer トークンと DPoP proof のリプレイキャッシュは、保持期限を昇順に並べた
//! 索引から期限切れの記録を解放する同じ構造を持つ。期限の型と解放処理をここに集約し、
//! 期限境界の判定規則を 1 箇所に保つ。

use alloc::collections::BTreeMap;

/// 期限の昇順で比較するための `f64` ラッパー
///
/// 期限は検証済みの有限値だけを格納する。`f64` は `Ord` を実装しないため
/// `total_cmp` で全順序を与え、`BTreeMap` のキーに使う。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Deadline(pub(crate) f64);

impl Eq for Deadline {}

impl Ord for Deadline {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl PartialOrd for Deadline {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// 期限の昇順索引から、参照時刻を過ぎた記録を古い順に取り除く
///
/// `deadlines` は (期限, キー) をキーに持つ昇順索引である。`remove` は対応する本体の
/// 写像からキーを削除する関数として呼び出し側が渡す。参照時刻が保持期限と等しい間は
/// 記録を保持し、`>` のときだけ解放する。
///
/// `BTreeMap` の先頭には最も期限の近い記録があるため、期限を過ぎた記録だけを pop し、
/// 最初にまだ有効な記録に当たったところで止める。
pub(crate) fn evict_expired<K: Ord>(
    deadlines: &mut BTreeMap<(Deadline, K), ()>,
    reference_time_seconds: f64,
    mut remove: impl FnMut(K),
) {
    loop {
        let expired = match deadlines.first_key_value() {
            Some(((deadline, _), _)) => reference_time_seconds > deadline.0,
            None => false,
        };
        if !expired {
            break;
        }
        let Some(((_, expired_key), _)) = deadlines.pop_first() else {
            break;
        };
        remove(expired_key);
    }
}
