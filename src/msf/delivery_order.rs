//! 受信した音声 / 映像 Object の配送順と購読境界の判定
//!
//! 購読の境界 (`SUBSCRIBE_OK` の Largest Object) と送出済みの位置・TIMESTAMP から、
//! Object を再生経路へ送出してよいかを決める。時計も I/O も扱わない。

use alloc::collections::VecDeque;

use crate::message::common::Location;

/// 音声 Object を送出してよいかの判定結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDeliveryAdmission {
    /// 送出してよい
    Deliver,
    /// 送出済みの位置以下か、位置を比較できず TIMESTAMP が古いため送出しない
    Stale,
}

/// 重複の判定のために覚える直近の音声 Object の識別子の数
///
/// datagram は再送されないため (RFC 9221 §3)、損失に備えて publisher が同じ Object を
/// 複数回送ることがある。同じ Object の 2 回目は直後に届くため、これだけ覚えておけば足りる。
pub const AUDIO_RECENT_OBJECT_LOCATIONS_MAX: usize = 256;

/// 音声配送の判定で落とした Object の累計
///
/// 再生経路へ流さなかった Object の内訳を、原因の切り分けに使えるようにする。落下は
/// 正常な動作 (datagram の冗長化・購読前の配信・並び替え) でも起きるため、1 件ごとの
/// debug ログだけでは傾向を掴めない。呼び出し側は累計を 100 ms の tick で比較し、
/// 増えたときだけログに出す。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioDeliveryCounters {
    /// 直近に届いた Object と同じ識別子だったため捨てた Object の累計
    pub duplicate_objects: u64,
    /// 送出済みの位置か TIMESTAMP との比較で古いと判定した Object の累計
    pub stale_objects: u64,
    /// 購読の境界以下だったため捨てた Object の累計
    pub before_boundary_objects: u64,
}

/// 音声 Object を送出してよいかを、購読の境界と送出済みの位置・TIMESTAMP で決める状態機械
///
/// 音声は 1 Object = 1 Group で届き (draft-ietf-moq-loc-05 §4.1 (Application with one audio
/// track))、購読より前に publish された Group は relay の replay で届きうる。購読の境界は
/// `SUBSCRIBE_OK` が運んだ Largest Object であり (draft-ietf-moq-transport-23 §3.1.4
/// (Largest Object) / §9.19.17 (LARGEST OBJECT Parameter))、境界以下は購読より前の配信で
/// ある。音声の明示 FETCH は使わない購読でも、境界の判定は relay の replay への防御として
/// 残す (将来 fill を入れる場合は、fill range が Largest Object を超えず
/// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))、起動時の購読では fill で届く
/// Object がすべて境界以下になるため、境界の規則を同時に見直す必要がある)。
///
/// 判定は 3 段階である。
///
/// - 直近に届いた Object と同じ識別子の 2 回目は捨てる ([`Self::is_duplicate`])。datagram は
///   再送されない (RFC 9221 §3) ため、publisher が同じ Object を n 回送ることがある。
/// - 購読の境界 (`SUBSCRIBE_OK` の Largest Object) 以下は購読より前に publish された分で
///   あり、送出しない ([`Self::is_before_boundary`])。境界の位置の Object は live と replay の
///   両方で届きうるが、どちらも境界以下であるため二重に送出されない。moqt-js の CatchUpGate
///   が `SUBSCRIBE_OK` の `LARGEST_OBJECT` を境界に cache の分を再生しない扱いと同じである。
/// - 境界より後は、送出済みの位置より後の Object を通す ([`Self::admit`])。
///   live の datagram は並び替わって届きうる (draft-ietf-moq-transport-23 §2.2 (Subgroups) /
///   §2.3.1 (Group IDs))。一方、配信時計の補正では、位置が進んでも TIMESTAMP は戻りうる。
///   位置を比較できない場合に限り、送出済みの TIMESTAMP より古い Object を落とす。
///
/// 判定は位置と TIMESTAMP だけで決まり、時計も I/O も扱わない。購読ごとに 1 つ持ち、
/// 音声の配送経路 (datagram / subgroup stream) で共有する。落とした Object の
/// 内訳は累計 ([`Self::counters`]) に残し、原因の切り分けに使う。
#[derive(Debug)]
pub struct AudioDeliveryOrder {
    /// 購読の境界 (`SUBSCRIBE_OK` の Largest Object)。`None` は境界が無く、すべて live として
    /// 扱う (購読の時点で Object が publish されていない場合)
    boundary: Option<Location>,
    /// 送出する判定を通った音声のうち、最後に位置が分かっていた Object の位置
    last_location: Option<Location>,
    /// 送出する判定を通った音声のうち、最後に TIMESTAMP が分かっていた Object の時刻
    last_pts_us: Option<i64>,
    /// 直近に届いた Object の識別子 (古い順)。重複の判定に使う
    ///
    /// `Location` が `Hash` を実装していないため、集合を別に持たず線形に探す。高々
    /// [`AUDIO_RECENT_OBJECT_LOCATIONS_MAX`] 件であり、音声は 1 秒あたり数十件しか届かない。
    recent_locations: VecDeque<Location>,
    /// 重複として捨てた Object の累計 (原因の切り分け用)
    duplicate_objects: u64,
    /// 送出済みの位置か TIMESTAMP との比較で古いと判定した Object の累計
    stale_objects: u64,
    /// 購読の境界以下として捨てた Object の累計 (原因の切り分け用)
    before_boundary_objects: u64,
}

impl AudioDeliveryOrder {
    /// 購読の境界を指定して作る (`None` は Largest Object が告知されなかった場合)
    pub fn new(boundary: Option<Location>) -> Self {
        Self {
            boundary,
            last_location: None,
            last_pts_us: None,
            recent_locations: VecDeque::new(),
            duplicate_objects: 0,
            stale_objects: 0,
            before_boundary_objects: 0,
        }
    }

    /// 購読の境界を設定する
    ///
    /// `None` は `SUBSCRIBE_OK` が Largest Object を告知しなかった場合であり、すべて live と
    /// して扱う (draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) は Object が
    /// publish されていれば MUST 含むと定めるため、省略は未 publish を意味する)。
    pub fn set_boundary(&mut self, boundary: Option<Location>) {
        self.boundary = boundary;
    }

    /// session 移行のために購読の境界だけを更新する
    ///
    /// 旧 session で最後に受信した Object の Location を新しい境界にする。移行先の購読は
    /// その位置を Location Filter の Absolute Start (0x02) にして張り直すため
    /// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER
    /// Parameter) Table 6。draft 由来の仕様であり将来変更されうる)、境界と同じ位置の
    /// Object だけが再送される。境界を「最後に受信した位置」にすることで、移行中に抜けた
    /// それ以降の音声は live として通り、移行前の音声を再生し直さずに済む。
    ///
    /// 移行先は同じ publisher の続きのため、送出済みの位置と TIMESTAMP、直近の Object の
    /// 記憶を維持する。ここで捨てると、再送された移行前の音声を再生し直すことになる。
    pub fn reset_for_migration(&mut self, boundary: Option<Location>) {
        self.boundary = boundary;
    }

    /// `location` が購読の境界以下かを判定する
    ///
    /// 境界が無い場合と位置が分からない場合は、境界と比べられないため `false` (live 扱い) を
    /// 返す。境界以下だったときは、原因の切り分け用の累計 (`before_boundary_objects`) を
    /// 進める。
    pub fn is_before_boundary(&mut self, location: Option<Location>) -> bool {
        let (Some(boundary), Some(location)) = (self.boundary, location) else {
            return false;
        };
        // `Location` の順序は (group_id, object_id) の辞書順である (§8.2)
        if location <= boundary {
            self.before_boundary_objects += 1;
            return true;
        }
        false
    }

    /// `location` の Object が直近に届いたものと同じかを判定する
    ///
    /// 初めて見る位置なら覚えて `false` を返し、既に覚えている位置なら `true` を返す。
    /// 窓 ([`AUDIO_RECENT_OBJECT_LOCATIONS_MAX`] 件) から溢れた古い位置は忘れる。
    /// 位置が分からない Object (`None`) は判定できないため覚えずに `false` を返す。
    ///
    /// 同じ識別子の Object は copy ごとに中身が同じであるため、2 回目は復号も送出も録画も
    /// しない (捨てないと同じ音を 2 回鳴らし、媒体時刻が実時間より先へ進む)。重複と判定した
    /// ときは、原因の切り分け用の累計 (`duplicate_objects`) を進める。
    pub fn is_duplicate(&mut self, location: Option<Location>) -> bool {
        let Some(location) = location else {
            return false;
        };
        if self.recent_locations.contains(&location) {
            self.duplicate_objects += 1;
            return true;
        }
        self.recent_locations.push_back(location);
        if self.recent_locations.len() > AUDIO_RECENT_OBJECT_LOCATIONS_MAX {
            self.recent_locations.pop_front();
        }
        false
    }

    /// 購読の境界を返す
    pub fn boundary(&self) -> Option<Location> {
        self.boundary
    }

    /// 位置と TIMESTAMP から音声 Object を送出してよいかを判定する
    ///
    /// 位置を比較できる場合は、配信時計の補正で TIMESTAMP が後退しても前進した位置は通す。
    /// 位置の比較ができない場合は TIMESTAMP を使い、どちらも比較できなければ通す。
    /// 通した Object だけが、比較の基準を更新する。
    pub fn admit(
        &mut self,
        location: Option<Location>,
        pts_us: Option<i64>,
    ) -> AudioDeliveryAdmission {
        let stale = match (location, self.last_location) {
            (Some(location), Some(last_location)) => location <= last_location,
            _ => matches!((pts_us, self.last_pts_us), (Some(pts_us), Some(last)) if pts_us < last),
        };
        if stale {
            self.stale_objects += 1;
            return AudioDeliveryAdmission::Stale;
        }
        if location.is_some() {
            self.last_location = location;
        }
        if pts_us.is_some() {
            self.last_pts_us = pts_us;
        }
        AudioDeliveryAdmission::Deliver
    }

    /// 直近に送出した音声の TIMESTAMP (マイクロ秒)。まだ送出していなければ `None`
    pub fn last_pts_us(&self) -> Option<i64> {
        self.last_pts_us
    }

    /// 直近に送出した音声の位置。まだ位置を伴う Object を送出していなければ `None`
    pub fn last_location(&self) -> Option<Location> {
        self.last_location
    }

    /// 落とした Object の累計を返す
    ///
    /// 原因の切り分け用に、呼び出し側が前回のログから増えていれば info で出す用途を想定する。
    pub fn counters(&self) -> AudioDeliveryCounters {
        AudioDeliveryCounters {
            duplicate_objects: self.duplicate_objects,
            stale_objects: self.stale_objects,
            before_boundary_objects: self.before_boundary_objects,
        }
    }
}

/// 映像 Object を表示経路へ送出してよいかを購読の境界で決める状態機械
///
/// 音声の [`AudioDeliveryOrder`] と同じく、購読より前に publish された映像 Object (relay の
/// replay や FETCH の応答で届く) は表示しない。購読の境界は `SUBSCRIBE_OK` が運んだ Largest
/// Object であり (draft-ietf-moq-transport-23 §3.1.4 (Largest Object) / §9.19.17 (LARGEST
/// OBJECT Parameter))、境界以下は購読より前の配信である。境界の位置の Object は live と
/// FETCH の両方で届きうるため、どちらも境界以下として落とし二重送出を防ぐ。
///
/// 映像は音声と違い、境界以下でも復号は行う。境界以降のフレームが境界以下のフレームを参照
/// しうるためである (moqt-js の CatchUpGate と同じ扱い)。判定は復号の後、提示経路への
/// 送出前に行う。
///
/// 判定は Location の比較だけで決まり、時計も I/O も扱わない。live の Subgroup stream と
/// FETCH 応答で同じ状態を共有する。`Location` の順序は (group_id, object_id) の辞書順で
/// ある (§8.2 (Location Structure))。Group ID が時間とともに増える track を前提とする
/// (§2.3.1 (Group IDs) は original publisher に SHOULD で求める。比較できない publisher の
/// track では境界判定は意味を持たない)。
///
/// 境界は後退させない ([`Self::advance_boundary`])。再購読では「最後に受信した Location」を
/// 候補にするが、replay の受信途中や映像を 1 つも受信していない間は候補が現在の境界より
/// 前になったり `None` になったりするため、そのまま設定すると購読より前の Object が再送
/// されたときに表示経路へ戻る。進めた境界は「その位置まで受信済み」を意味するため、境界
/// より前で未受信の Object が後から届いても表示しない (out-of-order の取りこぼしは許容する。
/// draft-ietf-moq-transport-23 §2.2 (Subgroups))。
#[derive(Debug)]
pub struct VideoDeliveryOrder {
    /// 購読の境界 (`SUBSCRIBE_OK` の Largest Object、再購読では最後に受信した Location)。
    /// `None` は境界が無く、すべて live として扱う (購読の時点で Object が publish されて
    /// いない場合)
    boundary: Option<Location>,
    /// 購読の境界以下として送出しなかった Object の累計 (原因の切り分け用)
    ///
    /// 境界判定まで到達した Object だけを数える。復号器が無い経路 (再生しない指定、表示待ち
    /// 超過) と、[`crate::video_decode_order::VideoDecodeOrder`] が復号しない Object は
    /// 含まない。累計が 1 種類だけなのは、重複と並び替えの判定を
    /// [`crate::video_decode_order::VideoDecodeOrder`] が担うためである。境界以下を落とすのは
    /// 正常な動作 (relay の replay や FETCH の応答) でも起きるため、1 件ごとの debug ログ
    /// だけでは傾向を掴めない。呼び出し側は累計を 100 ms の tick で比較し、増えたときだけ
    /// ログに出す。
    before_boundary_objects: u64,
}

impl VideoDeliveryOrder {
    /// 購読の境界を指定して作る (`None` は Largest Object が告知されなかった場合)
    ///
    /// 初期化専用である。作成後の境界の更新は [`Self::advance_boundary`] だけを使う
    /// (単調性を迂回して境界を後退させないため)。
    pub fn new(boundary: Option<Location>) -> Self {
        Self {
            boundary,
            before_boundary_objects: 0,
        }
    }

    /// 購読の境界を、現在の境界より後ろの位置にだけ進める
    ///
    /// `candidate` が `None` の場合は何もしない (旧 session で映像 Object を 1 つも受信して
    /// いない場合の `None` は候補が無いことを意味し、既に知っている境界を消す理由にはなら
    /// ない)。後退させない理由は型の doc を参照。
    pub fn advance_boundary(&mut self, candidate: Option<Location>) {
        let Some(candidate) = candidate else {
            return;
        };
        self.boundary = Some(match self.boundary {
            Some(current) => current.max(candidate),
            None => candidate,
        });
    }

    /// `location` が購読の境界以下かを判定する
    ///
    /// 境界が無い場合は比較できないため `false` (live 扱い) を返す。境界以下だったときは、
    /// 原因の切り分け用の累計 (`before_boundary_objects`) を進める。音声と違い位置を
    /// `Option` で受けないのは、映像の配送経路 (live の Subgroup stream と FETCH 応答) が
    /// 常に Location を持つためである。
    pub fn is_before_boundary(&mut self, location: Location) -> bool {
        let Some(boundary) = self.boundary else {
            return false;
        };
        // `Location` の順序は (group_id, object_id) の辞書順である (§8.2)
        if location <= boundary {
            self.before_boundary_objects += 1;
            return true;
        }
        false
    }

    /// 現在の購読の境界を返す
    pub fn boundary(&self) -> Option<Location> {
        self.boundary
    }

    /// 購読の境界以下として送出しなかった Object の累計を返す
    pub fn before_boundary_objects(&self) -> u64 {
        self.before_boundary_objects
    }
}
