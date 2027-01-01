//! 映像 Group の境界と Group ID の採番 (draft-ietf-moq-transport-23 §9.19.19 / draft-ietf-moq-msf-02 §6.1)
//!
//! 映像は 1 Group = 1 unidirectional stream で送り、Group はキーフレームで始まる
//! (draft-ietf-moq-loc-05 §4.2)。Group 長をフレーム数で指定すると実時間長が fps に依存し、
//! MSF カタログへ宣言する `maxGopDuration` / `maxGroupDuration`
//! (draft-ietf-moq-msf-02 §5.2.25 / §5.2.26) も fps ごとの値になるため、入力フレームの
//! Timestamp の差分でキーフレームを強制する。
//!
//! 購読者からの `NEW_GROUP_REQUEST` (draft-ietf-moq-transport-23 §9.19.19) による Group 開始の
//! 前倒しも扱う。直前の Group が最小長に達するまでは前倒しせず、達した最初の入力フレームで
//! キーフレームを要求する (同節が認める遅延)。
//!
//! Group ID は draft-ietf-moq-msf-02 §6.1 (Group numbering) に従い、配信開始時に Unix epoch
//! ミリ秒から払い出す。再起動したときに以前 publish したどの Group ID よりも大きい値から
//! 始めなければならない (MUST) ため、同一プロセス内でも前回の割当てを必ず上回る値にする。
//!
//! Sans I/O である。壁時計の値と前回の Group ID は呼び出し側が所有し、引数で渡す。

/// `u32::MAX × 1000` は `u64` に収まるため桁あふれしない。
fn gop_duration_us(gop_duration_ms: u32) -> u64 {
    u64::from(gop_duration_ms) * 1_000
}

/// `NEW_GROUP_REQUEST` に応じてキーフレームを要求するときの最小 Group 長 (マイクロ秒)
///
/// draft-ietf-moq-transport-23 §9.19.19 は、Group 長の最小値を実現するなどの実装固有の
/// 理由で `NEW_GROUP_REQUEST` を遅延させてよい (MAY) と定める。連続する要求で
/// キーフレームが乱発しないよう、直前の Group がこの長さに達するまでは要求を保留する。
pub const MIN_GROUP_DURATION_US: u64 = 300_000;

/// `NEW_GROUP_REQUEST` の値を受け付けるかどうかを返す
///
/// draft-ietf-moq-transport-23 §9.19.19 は、値が 0 (購読者が Group の情報を持たない) か、
/// 現在の Group より大きい場合に、現在の Group を終えて新しい Group を開始することを
/// SHOULD とする。`current_group_id` は直前に開始した Group の ID であり、まだ Group を
/// 開始していない場合は `None`。
pub fn accepts_new_group_request(next_group_id: u64, current_group_id: Option<u64>) -> bool {
    match current_group_id {
        None => true,
        Some(current_group_id) => next_group_id == 0 || next_group_id > current_group_id,
    }
}

/// 映像 Group の開始時刻を追跡し、キーフレームを強制する入力フレームを決める
///
/// 基準は「Group を開始した出力フレーム」を観測するたびに更新する。時間ベースの要求で
/// 出たキーフレームだけでなく、エンコーダがフレーム数の上限で自主的に出したキーフレーム
/// でも更新しないと、その直後に時間ベースの要求が重なって 1 フレームの Group ができる
/// (実カデンスが公称 fps より速いと上限の方が先に発火する)。
pub struct GopTracker {
    /// 現在の Group を開始した入力フレームの Timestamp (マイクロ秒)
    ///
    /// まだ 1 つも Group を開始していない場合 (エンコーダの最初の出力を待っている間) は
    /// `None`。
    group_start_us: Option<u64>,
    /// キーフレームを要求済みで、その出力をまだ観測していないかどうか
    ///
    /// 観測するまでの再要求を抑える。
    pending_keyframe: bool,
    /// `NEW_GROUP_REQUEST` により、新しい Group の開始を予約しているかどうか
    ///
    /// 実際の要求は次の入力フレームで行う。直前の Group が最小長に達するまでは保留する。
    new_group_request: bool,
    /// Group 長のしきい値 (マイクロ秒)
    gop_duration_us: u64,
}

impl GopTracker {
    /// Group 長 (ms) から追跡を開始する
    ///
    /// `gop_duration_ms` は 1 以上であること (CLI が 0 を拒否する)。0 を渡すと
    /// 2 フレーム目以降のすべてのフレームでキーフレームを要求する状態になる。
    pub fn new(gop_duration_ms: u32) -> Self {
        Self {
            group_start_us: None,
            pending_keyframe: false,
            new_group_request: false,
            gop_duration_us: gop_duration_us(gop_duration_ms),
        }
    }

    /// 次の入力フレームでキーフレームを強制すべきかを判定し、要求したことを記録する
    ///
    /// まだ Group を開始していない場合は要求しない。エンコーダは最初のフレームで必ず
    /// キーフレームを返すため先頭の Group は始まっており、基準が無い状態で要求すると
    /// Group が 1 フレームになる。
    /// `timestamp_us` が基準より小さい場合 (入力の時刻が巻き戻った場合) は経過時間を
    /// 0 として扱い、要求しない。
    ///
    /// [`Self::request_new_group`] で予約された要求は、直前の Group が
    /// [`MIN_GROUP_DURATION_US`] に達した最初の呼び出しで要求になり、達するまでは保留する
    /// (保留した要求は破棄しない)。
    ///
    /// 要求したキーフレームを観測できないままエンコーダがキーフレームを出さなくなった場合、
    /// Group を閉じるのはエンコーダのフレーム数上限だけになり、その実時間長は実際の
    /// フレーム間隔に依存する。キーフレームを返さないエンコーダは異常であり、再要求すると
    /// キーフレームが連続して 1 フレームの Group ができるため、再要求はしない。
    pub fn request_keyframe_if_due(&mut self, timestamp_us: u64) -> bool {
        // エンコーダが要求したフレームの出力を同じ呼び出しで返さない場合 (出力コールバックが
        // 非同期な Video Toolbox など)、出力を観測するまで基準が古いままで、次の入力
        // フレームでも要求を繰り返してしまう。要求が重なるとキーフレームが連続し、
        // 1 フレームの Group ができる
        if self.pending_keyframe {
            return false;
        }
        // NEW_GROUP_REQUEST による要求は、直前の Group が最小長に達するまで保留する。
        // 保留している要求は破棄しない
        let new_group = self.new_group_request && self.min_group_duration_elapsed(timestamp_us);
        if !new_group && !self.is_keyframe_due(timestamp_us) {
            return false;
        }
        self.new_group_request = false;
        self.pending_keyframe = true;
        true
    }

    /// `NEW_GROUP_REQUEST` による新しい Group の開始を予約する
    ///
    /// 実際のキーフレームの要求は、直前の Group が最小長に達した後の最初の入力フレームで
    /// 行う。保留の条件は [`MIN_GROUP_DURATION_US`] を参照すること。
    pub fn request_new_group(&mut self) {
        self.new_group_request = true;
    }

    /// 直前の Group が最小長に達しているかどうか
    ///
    /// まだ Group を開始していない場合は `false` を返す。先頭の Group は最初のキーフレームで
    /// 始まっており、その出力を観測する前に要求すると 1 フレームの Group ができる。
    fn min_group_duration_elapsed(&self, timestamp_us: u64) -> bool {
        self.elapsed_us(timestamp_us)
            .is_some_and(|elapsed_us| elapsed_us >= MIN_GROUP_DURATION_US)
    }

    /// キーフレームの要求が必要かどうかだけを返す (状態は変えない)
    fn is_keyframe_due(&self, timestamp_us: u64) -> bool {
        self.elapsed_us(timestamp_us)
            .is_some_and(|elapsed_us| elapsed_us >= self.gop_duration_us)
    }

    /// 直前の Group の開始からの経過時間 (マイクロ秒)
    ///
    /// まだ Group を開始していない場合は `None`。`timestamp_us` が基準より小さい場合
    /// (入力の時刻が巻き戻った場合) は 0 として扱う。
    fn elapsed_us(&self, timestamp_us: u64) -> Option<u64> {
        self.group_start_us
            .map(|group_start_us| timestamp_us.saturating_sub(group_start_us))
    }

    /// Group を開始した出力フレームを観測し、基準をその Timestamp へ進める
    ///
    /// 戻り値は直前の Group の長さ (マイクロ秒)。最初に観測した Group では `None` になる。
    /// 呼び出し側はカタログへ宣言した値と実測を突き合わせるために使える。
    ///
    /// キーフレームの要求が未観測であれば、ここで観測済みにする。新しい Group が始まった
    /// ため、保留していた `NEW_GROUP_REQUEST` も満たされたものとして消す (残すと、最小長が
    /// 経過した時点で誰も要求していないキーフレームを強制し、短い Group が 1 つ増える)。
    pub fn observe_keyframe(&mut self, timestamp_us: u64) -> Option<u64> {
        let previous_duration_us = self.elapsed_us(timestamp_us);
        self.group_start_us = Some(timestamp_us);
        self.pending_keyframe = false;
        self.new_group_request = false;
        previous_duration_us
    }
}

/// エンコーダへ渡すキーフレーム間隔のフレーム数上限
///
/// 時間ベースの要求が効かない場合の安全弁であり、`ceil(fps × gop_duration / 1000)` で
/// 求める。公称 fps のカデンスでは、このフレーム数が `gop_duration` 以上の時間幅になる
/// (`keyframe_interval_frames(fps, gop) × 1000 ≥ fps × gop`)。切り下げると、公称 fps でも
/// 安全弁が時間ベースの要求より先に発火し得る。
///
/// 1 フレーム未満にはしない。0 を渡すとエンコーダによって `NonZeroU32` / `NonZeroUsize` が
/// `None` になり、上限を設定せず既定値に委ねるか、上限無しとして扱われる。
pub fn keyframe_interval_frames(fps: u32, gop_duration_ms: u32) -> u32 {
    // `u32::MAX × u32::MAX` でも `u64` に収まるため、この乗算は桁あふれしない
    let frames = (u64::from(fps) * u64::from(gop_duration_ms)).div_ceil(1_000);
    u32::try_from(frames).unwrap_or(u32::MAX).max(1)
}

/// MSF カタログへ宣言する `maxGopDuration` / `maxGroupDuration` (ms)
///
/// 時間ベースの判定は入力フレームの Timestamp の差分で行うため、境界の直後にフレームが
/// 無いと次の入力まで Group が伸びる。宣言は公称 fps のカデンスで生じる最大値に合わせて
/// 1 フレーム分を足す。Group は 1 キーフレーム間隔 = 1 GOP であるため、両方に同じ値を
/// 載せる (draft-ietf-moq-msf-02 §5.2.25 (Maximum GOP Duration) /
/// §5.2.25 (Maximum Group Duration))。
///
/// 入力のゆらぎが 1 フレームの切り上げ分を超える場合や、capture が止まってフレームが
/// 落ちた場合は、実測がこの値を超え得る (宣言は「公称 fps で境界の 1 フレームを見込んだ
/// 値」であり、Group 長の厳密な上限ではない)。
///
/// `fps` はエンコーダが 0 を拒否するため 1 以上になるが、除算を守るために 0 は 1 として
/// 扱う。
pub fn catalog_max_duration_ms(fps: u32, gop_duration_ms: u32) -> u64 {
    u64::from(gop_duration_ms) + 1_000u64.div_ceil(u64::from(fps.max(1)))
}

/// 候補値と前回値から次の開始 Group ID を決める (単調増加ガード)
///
/// draft-ietf-moq-msf-02 §6.1 (Group numbering):
/// "Group IDs for a track MUST be unique and MUST increase monotonically." /
/// "When a publisher restarts (e.g., after connectivity loss or encoder restart), it MUST
/// ensure the new starting Group ID is greater than any previously published Group ID for
/// that track. One approach is to use the current wall clock time in milliseconds since the
/// Unix epoch as the starting Group ID."
///
/// 候補値 (`candidate_ms`) が前回値以下なら前回 + 1 を返す。`u64::MAX` まで使い切った場合は
/// 重複する開始 Group ID を返さず `None` を返す。`last` は呼び出し側が所有し、映像 / 音声 /
/// カタログの 3 トラックで共有する。track をまたいで大きめに倒すのは安全側であり、
/// ある track の割当てが別の track の単調増加ガードを押し上げても仕様上の問題はない。
pub fn next_initial_group_id(candidate_ms: u64, last: &mut u64) -> Option<u64> {
    let incremented = (*last).checked_add(1)?;
    let next = candidate_ms.max(incremented);
    *last = next;
    Some(next)
}

/// カタログを送り直すときの次の Group ID
///
/// draft-ietf-moq-msf-02 §6.1 (Group numbering): "Within a continuous publishing session,
/// each subsequent Group ID SHOULD increase by 1."。また、独立したカタログは新しい Group の
/// 先頭に置かなければならない (§5 (Catalog))。`u64::MAX` では `None` を返す。
pub fn next_group_id(current: u64) -> Option<u64> {
    current.checked_add(1)
}

#[cfg(test)]
mod tests;
