//! Group ID の採番 (I/O 層)
//!
//! 配信開始時の Group ID を Unix epoch ミリ秒から払い出す。単調増加の規則と採番の計算は
//! ライブラリの `shiguredo_moqt::msf::group` が持ち、この module は壁時計の取得と
//! 同一プロセス内のガード (AtomicU64) だけを持つ。

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use shiguredo_moqt::msf::group::{next_group_id as next_group_id_rule, next_initial_group_id};

use crate::error::Error;
use crate::error::Result;

/// 同一プロセス内で最後に払い出した開始 Group ID
///
/// 映像 / 音声 / カタログの 3 トラックで共有する。track をまたいで大きめに倒すのは
/// 安全側であり、ある track の割当てが別の track の単調増加ガードを押し上げても
/// 仕様上の問題はない。
static LAST_INITIAL_GROUP_ID: AtomicU64 = AtomicU64::new(0);

/// 配信開始時の Group ID を払い出す
///
/// draft-ietf-moq-msf-02 §6.1 (Group numbering) の規則は
/// `shiguredo_moqt::msf::group::next_initial_group_id` が持つ。ここでは現在時刻を壁時計から取り、
/// 同一プロセス内の前回値を AtomicU64 で保護する。
///
/// # Errors
///
/// システム時刻が Unix epoch より前、u64 のミリ秒で表現できない場合、または
/// Group ID 空間を使い切った場合はエラーになる。
pub fn allocate_initial_group_id() -> Result<u64> {
    let candidate = wall_clock_ms()?;
    let mut previous = LAST_INITIAL_GROUP_ID.load(Ordering::Relaxed);
    loop {
        // ガードの更新は複製に対して行い、compare_exchange の期待値には読み込んだ値を渡す
        let mut current = previous;
        let next = next_initial_group_id(candidate, &mut current)
            .ok_or_else(|| Error::Other("initial Group ID space is exhausted".to_string()))?;
        match LAST_INITIAL_GROUP_ID.compare_exchange_weak(
            previous,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(next),
            Err(observed) => previous = observed,
        }
    }
}

/// カタログを送り直すときの次の Group ID
///
/// draft-ietf-moq-msf-02 §6.1 (Group numbering) は連続した配信で次の Group ID を 1 進める
/// ことを SHOULD とする。同じ Location を 2 度送ると購読側で重複として扱われるため、
/// 送り直しでは必ず進める。
pub fn next_group_id(current: u64) -> Result<u64> {
    next_group_id_rule(current)
        .ok_or_else(|| Error::Other("Group ID space is exhausted".to_string()))
}

/// 現在時刻を Unix epoch からのミリ秒で返す
fn wall_clock_ms() -> Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Error::Other(format!("system clock is before the Unix epoch: {e}")))?;
    u64::try_from(elapsed.as_millis())
        .map_err(|_| Error::Other("system clock is out of the supported range".to_string()))
}
