//! publish 済み Object の保持と FETCH 応答の計画 (draft-ietf-moq-transport-23 §3.2)
//!
//! publisher が publish した Object を Group 単位で時間窓だけ保持し、subscriber からの FETCH に
//! 配る Object と End of Unknown Range の位置を決める。evict 済みの範囲は「存在しない」では
//! なく「不明」であるため、End of Unknown Range で示す (§2.1.2 / §10.3)。
//!
//! 保持するのは payload と LOC Properties の両方である。FETCH 応答の Object は Properties
//! フィールドを持ち得るため、Properties は Properties Length varint を含む生バイト列として保持する
//! ([`LocProperties::encode`](crate::loc::LocProperties::encode) の結果をそのまま持つ。空でも長さ 0 を含む。§11.1.2)。
//! LOCMAF のように Properties フィールド自体を載せない packaging の Object は、
//! [`MediaCache::insert_without_properties`](crate::fetch_cache::MediaCache::insert_without_properties)
//! で保持し、`has_properties` を偽にする。
//!
//! Sans I/O である。現在時刻は [`MediaCache::tick`](crate::fetch_cache::MediaCache::tick) で呼び出し側から渡す。

use alloc::collections::{BTreeMap, BinaryHeap};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Reverse;

use bytes::Bytes;
use hashbrown::HashMap;

use crate::error::MessageError;
use crate::loc::LocProperties;
use crate::message::common::Location;
use crate::message::common::TrackNamespace;

/// FETCH の GROUP_ORDER が Descending である値 (draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter))
const GROUP_ORDER_DESCENDING: u8 = 0x02;

/// 保持している 1 件の Object
#[derive(Debug)]
pub struct CachedObject {
    /// この Object の Location
    pub location: Location,
    /// Object が Properties フィールドを運ぶか
    ///
    /// LOC packaging の Object は Properties Length varint を含むブロックを運ぶため真になる。
    /// LOCMAF packaging の Object は Properties フィールドを運ばないため偽になる
    /// (draft-einarsson-moq-locmaf-02 §7: Object payload は genBox / locmafHeader / mdat だけである)。
    pub has_properties: bool,
    /// Properties Length varint を含む LOC Properties の生バイト列
    ///
    /// `has_properties` が偽のときは空である。
    pub properties_data: Vec<u8>,
    /// Object のペイロード
    ///
    /// 入力の `Bytes` をそのまま保持する。大きな受信バッファのスライスを渡すと、
    /// 保持している間は元の割り当て全体が残る。
    pub payload: Bytes,
}

/// FETCH への応答内容
///
/// 判定の順序は「cache に一度も入っていない track」→「要求の GROUP_ORDER」→「保持内容」である。
/// PUBLISH していない track の FETCH は、呼び出し側が [`MediaCache::plan`] より前に拒否する。Session が
/// 受理した FETCH だけが呼び出し側へ届くため、受理の判定 (publish 実績の有無、空 range、
/// Start Location が Largest Object を上回るか) はここでやり直さない。やり直すと、拒否済みの
/// request に応答して致命終了するか、受理済みの request に無応答になる。
#[derive(Debug)]
pub enum FetchPlan<'a> {
    /// 配信中の track だが、まだ 1 件も Object を cache に入れていない
    ///
    /// 呼び出し側が `REQUEST_INVALID_RANGE` で拒否する (draft-ietf-moq-transport-23 §3.2 は
    /// 「Object が publish されていない」場合に INVALID_RANGE を返す MUST を課す)。
    /// 呼び出し側は配信中の track だけを渡すため、ここに来るのは「配信中だが Object が
    /// 1 件も cache に無い」場合である。要求の GROUP_ORDER より先に判定する。
    NoPublishedObjects,
    /// 要求された GROUP_ORDER では応答しない
    ///
    /// 呼び出し側が `REQUEST_NOT_SUPPORTED` で拒否する。draft-ietf-moq-transport-23 §3.2.1 は
    /// 要求された group order で送る MUST を課すため、昇順の保持範囲を返さない。
    UnsupportedGroupOrder,
    /// 要求 range の Object を 1 つも保持しておらず、その範囲を不明として示す
    ///
    /// End of Unknown Range を 1 件だけ書く。evict 済みは
    /// 「存在しない」ではなく「不明」である (draft-ietf-moq-transport-23 §2.1.2 (Object States) / §10.3)。
    /// 先頭に Non-Existent Range の境界がある場合は、Unknown 区間と分割するため `Serve` を
    /// 返し、この variant は境界が存在しない場合にだけ使う。
    AllUnknown {
        /// End of Unknown Range の Location
        end_location: Location,
    },
    /// 先頭の Non-Existent Range を明示する必要がなく、保持 Object も Unknown 区間も無い
    ///
    /// Object が 1 つも存在しないため、FETCH_OK を返して「FETCH_HEADER だけの stream」を
    /// FIN で閉じる (draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery))。
    /// Range Filters の有無にかかわらず、先頭の Non-Existent Range を marker として
    /// 明示する必要がなく、保持 Object も明示的な Unknown 区間も無い場合はこの variant に
    /// なる。Range Filters がない要求では、要求範囲全体が最初に publish した Object より
    /// 前でも EmptyRange になる。Range Filters がある場合でも、要求範囲全体が最初に
    /// publish した Object より前で、先頭の非存在区間を表す境界が存在すれば `Serve` の
    /// End of Non-Existent Range を返す。
    EmptyRange,
    /// 保持している Object を Location の昇順で返す
    Serve {
        /// 最初の Object より前に置く End of Non-Existent Range
        ///
        /// 最初に publish した Object の直前までの先頭非存在区間を表す marker である。
        /// Range Filters がある場合、または同じ応答に End of Unknown Range を置いて
        /// 先頭の非存在区間と Unknown 区間を分割する必要がある場合に `Some` になる。
        /// Range Filters がなく Unknown 区間も無い場合は、未マーク gap が存在しない
        /// 区間を表すため `None` にする (§3.2.2)。要求範囲全体が最初に publish した
        /// Object より前で Range Filters がある場合は、直前の Location ではなく要求 End を
        /// marker の Location にする。
        leading_non_existent: Option<Location>,
        /// 最初の Object より前に置く End of Unknown Range
        ///
        /// 要求 Start 側が evict 済みのときだけ `Some` になる。draft-ietf-moq-transport-23
        /// §11.4.2 (End of Range) の End of Unknown Range は「直前に書いた entry の Location
        /// から自分の Location までの区間」を表す位置依存の表記であり、最初の entry に置くと
        /// 要求 range の先頭から自分の Location までが不明であることを表す。
        leading_unknown: Option<Location>,
        /// 返す Object (要求 range 内、Location の昇順)
        objects: Vec<&'a CachedObject>,
    },
}

/// 1 つの Group の保持内容
///
/// Group の保持期限は最初の Object を保持した時刻から測るため、その時刻は
/// [`MediaCache::expirations`] の索引が持つ (ここでは重複して保持しない)。
#[derive(Debug)]
struct GroupCache {
    /// Object ID ごとの保持 Object (Object ID の昇順)
    objects: BTreeMap<u64, CachedObject>,
}

/// 1 つの track の publish 実績
///
/// evict で Group が無くなっても、publish 実績 (Largest Object / 最初に publish した
/// Location / 最後に evict した Location) は FETCH 応答の判断に必要であるため保持する。
/// Group の保持内容だけを [`MediaCache::active_groups`] から消す (空 track の削除)。
#[derive(Debug, Default)]
struct TrackMetadata {
    /// publish 済みの Largest Object
    ///
    /// evict 後も保持する。FETCH の End Location の決定と、要求 range 全体が evict 済みの
    /// 場合の判断に使う。
    largest: Option<Location>,
    /// 最初に publish した Object の Location
    ///
    /// これより小さい Location は一度も publish していない (「存在しない」)。
    /// End of Unknown Range が「存在しない」範囲まで「不明」と主張しないための境界である。
    first_published: Option<Location>,
    /// evict した Object のうち最後の (最も大きい) Location
    ///
    /// FETCH 応答で End of Unknown Range を置く位置を決めるために使う。evict する Location は
    /// 単調増加するため、最大値だけを保持すれば「要求 range 内に evict 済みの Object があるか」
    /// を判定できる。
    last_evicted: Option<Location>,
}

/// FETCH 応答に書く entry
///
/// 1 本の uni stream に書く順序そのものである。End of Range は「直前に書いた entry の
/// Location から自分の Location までの区間」を表す位置依存の表記であるため
/// (draft-ietf-moq-transport-23 §11.4.2)、順序を純関数として固定する。
#[derive(Debug)]
pub enum FetchResponseEntry<'a> {
    /// End of Non-Existent Range (存在しない範囲)
    NonExistent(Location),
    /// End of Unknown Range (不明な範囲)
    Unknown(Location),
    /// 保持している Object
    Object(&'a CachedObject),
}

impl FetchPlan<'_> {
    /// 応答に書く entry の並びを返す
    ///
    /// `NoPublishedObjects` / `UnsupportedGroupOrder` は応答を書かないため
    /// 空を返す。`EmptyRange` は FETCH_HEADER だけを書くため空を返す (§3.2.1)。
    pub fn entries(&self) -> Vec<FetchResponseEntry<'_>> {
        match self {
            FetchPlan::Serve {
                leading_non_existent,
                leading_unknown,
                objects,
            } => {
                let mut entries = Vec::new();
                if let Some(location) = leading_non_existent {
                    entries.push(FetchResponseEntry::NonExistent(*location));
                }
                if let Some(location) = leading_unknown {
                    entries.push(FetchResponseEntry::Unknown(*location));
                }
                entries.extend(objects.iter().copied().map(FetchResponseEntry::Object));
                entries
            }
            FetchPlan::AllUnknown { end_location } => {
                vec![FetchResponseEntry::Unknown(*end_location)]
            }
            _ => Vec::new(),
        }
    }
}

/// publish 済みメディアの保持
///
/// track ごとに Object を Group 単位で保持し、`--cache-duration` の時間窓を過ぎた Group を
/// evict する。期限切れの評価は保持への追加時と FETCH 応答の判断時の双方で行う
/// ([`MediaCache::insert`] と [`MediaCache::plan`])。
pub struct MediaCache {
    /// 保持する時間窓 (ミリ秒)
    duration_ms: u64,
    /// 呼び出し側から渡された現在時刻 (単調増加ミリ秒)
    now_ms: u64,
    /// namespace / track 名から track ID を引く表
    ///
    /// namespace で分けてから track 名で引く。参照 (`&TrackNamespace` / `&[u8]`) で
    /// 引けるようにするため、`(TrackNamespace, Vec<u8>)` を 1 つのキーにはしない。
    /// track ID は track の作成時に一度だけ払い出し、publish 実績を evict 後も残す間は
    /// 再利用しない。これにより期限切れ索引から track を直接引ける。
    track_ids: HashMap<TrackNamespace, HashMap<Vec<u8>, u64>>,
    /// track ID ごとの publish 実績
    ///
    /// Group をすべて evict した後も FETCH の応答判断 (End of Unknown Range と
    /// NoPublishedObjects の区別) に必要であるため、track 自体は削除しない。
    metadata: HashMap<u64, TrackMetadata>,
    /// track ID ごとの保持中の Group (Group ID の昇順)
    ///
    /// Group が 1 つも残っていない track は表から削除する。期限切れの処理は
    /// [`MediaCache::expirations`] の索引で行うため、全 track を走査しない。
    active_groups: HashMap<u64, BTreeMap<u64, GroupCache>>,
    /// 期限切れを判定するための索引 (`(最初の Object を保持した時刻, track ID, Group ID)`)
    ///
    /// 最小要素が最も古い Group になるよう逆順で積む。Group の保持期限は最初の Object を
    /// 保持した時刻から測るため、期限切れの判定に必要な値はこの 3 つで足りる。
    expirations: BinaryHeap<Reverse<(u64, u64, u64)>>,
    /// 次に払い出す track ID
    next_track_id: u64,
}

impl MediaCache {
    /// 時間窓 `duration_ms` (ミリ秒) の保持を作る
    ///
    /// 0 は「保持しない」を意味する。publish した Object は配信のたびに保持されるが、次の
    /// Object を保持する時点で期限切れになり、FETCH には常に End of Unknown Range を返す。
    /// Largest Object は evict 後も残るため、FETCH 自体は受理されて応答できる。
    pub fn new(duration_ms: u64) -> Self {
        Self {
            duration_ms,
            now_ms: 0,
            track_ids: HashMap::new(),
            metadata: HashMap::new(),
            active_groups: HashMap::new(),
            expirations: BinaryHeap::new(),
            next_track_id: 0,
        }
    }

    /// 保持する時間窓 (ミリ秒) を返す
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// 現在時刻 (単調増加ミリ秒) を設定し、期限切れの Group を evict する
    ///
    /// 呼び出し側は保持への追加と FETCH 応答の判断の前に、同じ時計の現在時刻を渡す。
    /// 時刻を保持しないと「保持から配れる時間」を判定できない (§10.3)。
    pub fn tick(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
        self.evict_expired();
    }

    /// publish した Object を保持する
    ///
    /// 同じ Location を再度保持した場合は置き換える。`properties` は
    /// [`LocProperties::encode`](crate::loc::LocProperties::encode) の結果をそのまま保持する。同メソッドは Properties Length
    /// varint を含む完全なブロックを返すため (空の場合は長さ 0 の 1 バイト)、FETCH 応答の
    /// Object にそのまま渡せる。
    ///
    /// 期限切れの評価はここでも行う。FETCH 応答の判断時だけだと、窓を過ぎた Object を
    /// 保持し続けて告知した `MAX_CACHE_DURATION` と実際の保持が食い違う。
    ///
    /// Group の保持期限は、その Group の最初の Object を保持した時刻から測る。Group の
    /// 途中の Object で期限を延ばすと、Group の先頭の Object が自身の受信から窓を超えて
    /// 配られる (draft-ietf-moq-transport-23 §10.3 (MAX CACHE DURATION))。
    ///
    /// `payload` は `Bytes` をそのまま保持する。大きな受信バッファのスライスを渡すと、
    /// 保持している間は元の割り当て全体が残るため、小さい payload は独立した領域へ写すこと。
    ///
    /// # Errors
    ///
    /// LOC Properties のエンコードに失敗した場合はエラーになる。
    pub fn insert(
        &mut self,
        namespace: &TrackNamespace,
        track_name: &[u8],
        location: Location,
        properties: &LocProperties,
        payload: Bytes,
    ) -> Result<(), MessageError> {
        // Properties Length varint を含む生バイト列 (Properties が空でも長さ 0 を含む)。
        // encode に失敗した場合はキャッシュを変えないよう、evict より先に検証する。
        let properties_data = properties.encode()?;

        self.insert_object(
            namespace,
            track_name,
            location,
            true,
            properties_data,
            payload,
        );
        Ok(())
    }

    /// Properties フィールドを持たない Object を保持する
    ///
    /// LOCMAF packaging の track は Properties を載せない
    /// (draft-einarsson-moq-locmaf-02 §7: Object payload は genBox / locmafHeader / mdat だけである)。
    /// FETCH 応答でも Properties Length を載せないよう、保持する Object の `has_properties` を
    /// 偽にする。Properties のエンコードを行わないため失敗しない。
    ///
    /// `payload` は `Bytes` をそのまま保持する。大きな受信バッファのスライスを渡すと、
    /// 保持している間は元の割り当て全体が残るため、小さい payload は独立した領域へ写すこと。
    pub fn insert_without_properties(
        &mut self,
        namespace: &TrackNamespace,
        track_name: &[u8],
        location: Location,
        payload: Bytes,
    ) {
        self.insert_object(namespace, track_name, location, false, Vec::new(), payload);
    }

    /// Object の保持内容を共通の手順で追加する
    fn insert_object(
        &mut self,
        namespace: &TrackNamespace,
        track_name: &[u8],
        location: Location,
        has_properties: bool,
        properties_data: Vec<u8>,
        payload: Bytes,
    ) {
        self.evict_expired();

        let now = self.now_ms;
        // track ID は track を初めて保持した時点で払い出す。publish 実績は evict 後も
        // 残すため、track の entry 自体はセッション中ずっと維持する。
        let track_id = match self.track_id(namespace, track_name) {
            Some(track_id) => track_id,
            None => {
                let track_id = self.next_track_id;
                self.next_track_id = self
                    .next_track_id
                    .checked_add(1)
                    .expect("media cache track ID overflowed u64");
                self.track_ids
                    .entry(namespace.clone())
                    .or_default()
                    .insert(track_name.to_vec(), track_id);
                self.metadata.insert(track_id, TrackMetadata::default());
                track_id
            }
        };
        let groups = self.active_groups.entry(track_id).or_default();
        // Group の保持期限は最初に保持した時刻から測る。既存 Group の期限を延ばすと、
        // その Group の先頭の Object が自身の保持期限を超えて配られる。
        let group = match groups.get_mut(&location.group_id) {
            Some(group) => group,
            None => {
                // 新しい Group の保持期限を索引へ積む。既存 Group の期限は延ばさないため、
                // ここで積むのは Group を新規に作るときだけである。
                self.expirations
                    .push(Reverse((now, track_id, location.group_id)));
                groups
                    .entry(location.group_id)
                    .or_insert_with(|| GroupCache {
                        objects: BTreeMap::new(),
                    })
            }
        };
        group.objects.insert(
            location.object_id,
            CachedObject {
                location,
                has_properties,
                properties_data,
                payload,
            },
        );
        let metadata = self
            .metadata
            .get_mut(&track_id)
            .expect("active track metadata must exist");
        metadata.largest = Some(match metadata.largest {
            Some(largest) => largest.max(location),
            None => location,
        });
        metadata.first_published = Some(match metadata.first_published {
            Some(first) => first.min(location),
            None => location,
        });
    }

    /// namespace / track 名に対応する track ID を返す
    fn track_id(&self, namespace: &TrackNamespace, track_name: &[u8]) -> Option<u64> {
        self.track_ids
            .get(namespace)
            .and_then(|tracks| tracks.get(track_name))
            .copied()
    }

    /// publish 済みの Largest Object を返す (1 件も publish していなければ `None`)
    ///
    /// evict 後も保持する。FETCH の要求 range を Largest Object でクランプするために使う。
    pub fn largest(&self, namespace: &TrackNamespace, track_name: &[u8]) -> Option<Location> {
        let track_id = self.track_id(namespace, track_name)?;
        self.metadata.get(&track_id)?.largest
    }

    /// FETCH への応答内容を決める
    ///
    /// 呼び出し側は、FETCH の Full Track Name がこの example の PUBLISH している track である
    /// ことを検証してから呼ぶ。その track の Object を一度も cache に入れていなければ
    /// `NoPublishedObjects` を返す (Object を入れた後に期限切れで全て evict した track は
    /// 対象外にしない)。要求の GROUP_ORDER が Descending でも、Object が無いことを先に判定する。
    ///
    /// `start` / `end` は要求の LOCATION_FILTER を解決した要求 range で、`end` は publish 済みの
    /// Largest Object でクランプした値である。Session が受理した FETCH の要求 range は空でない
    /// (`start <= end`) ため、ここでは検証しない。
    ///
    /// 期限切れの評価はここでも行う。追加時だけだと、窓を過ぎた Object を配り得る。
    ///
    /// `has_range_filters` は要求に Range Filters があるかどうかである。Range Filters が
    /// ある場合、未マークの gap は Unknown になるため、先頭の非存在区間を End of
    /// Non-Existent Range で明示する。ない場合は、Unknown 区間と分割する必要があるときだけ
    /// 明示する (§3.2.2)。
    pub fn plan(
        &mut self,
        namespace: &TrackNamespace,
        track_name: &[u8],
        group_order: Option<u8>,
        start: Location,
        end: Location,
        has_range_filters: bool,
    ) -> FetchPlan<'_> {
        // 期限切れの評価は track の有無と GROUP_ORDER の判定より先に行う
        self.evict_expired();
        // 呼び出し側は配信中の track だけを渡す。cache に一度も入っていない track は
        // 「Object が publish されていない」ため、GROUP_ORDER より先に INVALID_RANGE の
        // 判断にする (draft-ietf-moq-transport-23 §3.2 (Fetch))。
        let Some(track_id) = self.track_id(namespace, track_name) else {
            return FetchPlan::NoPublishedObjects;
        };
        let Some(metadata) = self.metadata.get(&track_id) else {
            return FetchPlan::NoPublishedObjects;
        };
        let Some(first_published) = metadata.first_published else {
            return FetchPlan::NoPublishedObjects;
        };

        // 要求範囲の判断に使う境界を残す。last_evicted が要求の End より後ろにある場合は、
        // 要求範囲全体が削除済みであるため、要求の End までを不明として示す必要がある。
        // draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter) / §3.2.1 (Fetch):
        // 要求された group order で送る MUST があるため、Descending の要求に昇順の
        // 保持範囲を返さない
        if group_order == Some(GROUP_ORDER_DESCENDING) {
            return FetchPlan::UnsupportedGroupOrder;
        }
        // 最初に publish した Object の直前の Location。object_id が 0 なら前の Group の
        // 末尾になる。Group 0 Object 0 の前には Location が存在しないため境界を作らない。
        let non_existent_boundary = if start < first_published {
            if first_published.object_id > 0 {
                Some(Location {
                    group_id: first_published.group_id,
                    object_id: first_published.object_id - 1,
                })
            } else if first_published.group_id > 0 {
                Some(Location {
                    group_id: first_published.group_id - 1,
                    object_id: u64::MAX,
                })
            } else {
                None
            }
        } else {
            None
        };
        // 要求 range 全体が最初に publish した Object より前の場合、Range Filters が
        // なければ未マーク gap が存在しない区間を表すので EmptyRange のままにする。
        // Range Filters がある場合は未マーク gap が Unknown になるため、要求 End までの
        // End of Non-Existent Range を明示する。
        if end < first_published {
            if has_range_filters && let Some(_) = non_existent_boundary {
                return FetchPlan::Serve {
                    leading_non_existent: Some(end),
                    leading_unknown: None,
                    objects: Vec::new(),
                };
            }
            return FetchPlan::EmptyRange;
        }

        // 要求 range と交差する Group と Object だけを BTreeMap の範囲走査で取り出す。
        // 全 Object を走査すると、保持件数に比例して FETCH のたびに時間がかかる。
        let mut objects = Vec::new();
        if start <= end
            && let Some(groups) = self.active_groups.get(&track_id)
        {
            for (&group_id, group) in groups.range(start.group_id..=end.group_id) {
                // 要求 range の端の Group だけ Object ID で絞る。中間の Group は全件が
                // 要求 range に含まれる。
                let lower = if group_id == start.group_id {
                    start.object_id
                } else {
                    0
                };
                let upper = if group_id == end.group_id {
                    end.object_id
                } else {
                    u64::MAX
                };
                if lower > upper {
                    continue;
                }
                for object in group.objects.range(lower..=upper).map(|(_, object)| object) {
                    objects.push(object);
                }
            }
        }
        // evict 済みの範囲 [max(start, first_published), min(end, last_evicted)] を不明として示す。
        // last_evicted が要求の End より後ろにある場合は、要求範囲の終端までを不明にする。
        // 下限より前の last_evicted は、要求範囲内に evict 済み Object が無いことを意味する
        // ため、その場合は EmptyRange の判定に残す。
        let evicted_lower = start.max(first_published);
        let evicted_end = metadata
            .last_evicted
            .filter(|evicted| *evicted >= evicted_lower)
            .map(|evicted| evicted.min(end));

        // Group と Object は ID の昇順に保持しているため、この順で Location の昇順になる
        let Some(first) = objects.first() else {
            // 要求 range の Object を 1 つも保持していない
            let Some(evicted) = evicted_end else {
                // 一度も publish していない範囲しか無い (まだ配信していない側)
                return FetchPlan::EmptyRange;
            };
            // 要求 range の終端と evict 済みの終端の小さい方を不明の終端にする
            let end_location = end.min(evicted);
            return match non_existent_boundary {
                // 未 publish の範囲と evict 済みの範囲が混在する。境界を分けて示す
                Some(non_existent) => FetchPlan::Serve {
                    leading_non_existent: Some(non_existent),
                    leading_unknown: Some(end_location),
                    objects: Vec::new(),
                },
                // evict 済みの範囲だけである
                None => FetchPlan::AllUnknown { end_location },
            };
        };
        // 最初の保持 Object より前の evict 済み範囲だけを不明として示す
        let leading_unknown = evicted_end.filter(|evicted| *evicted < first.location);
        // Range Filters がなければ、Unknown と分割しない先頭非存在区間は未マーク gap として
        // 表す。Range Filters がある場合と Unknown 区間を分割する場合は marker を明示する。
        let leading_non_existent = (has_range_filters || leading_unknown.is_some())
            .then_some(non_existent_boundary)
            .flatten();
        FetchPlan::Serve {
            leading_non_existent,
            leading_unknown,
            objects,
        }
    }

    /// 時間窓を過ぎた Group を track ごとに evict する
    ///
    /// 窓は Group の最初の Object を保持した時刻から測る。古い側から順に、窓を過ぎた
    /// Group だけを落とす。時間窓で evict されるのは古い側だけであるため、期限切れでない
    /// Group に当たった時点で止める (保持範囲の内部に欠落を作らない)。
    fn evict_expired(&mut self) {
        // 索引の最小要素が最も古い Group である。期限切れでない Group に当たった時点で
        // 止める (時間窓で evict されるのは古い側だけであり、保持範囲の内部に欠落を作らない)。
        while let Some(Reverse((first_retained_at_ms, track_id, group_id))) =
            self.expirations.peek().copied()
        {
            // 期限の判定は従来どおり「最初の Object を保持してからの経過時間」で行う。
            // 索引の順序はこの判定と矛盾しない (最初の保持時刻が小さいほど先に期限切れになる)。
            if self.now_ms.saturating_sub(first_retained_at_ms) < self.duration_ms {
                break;
            }
            self.expirations.pop();
            let mut track_empty = false;
            if let Some(groups) = self.active_groups.get_mut(&track_id)
                && let Some(group) = groups.remove(&group_id)
            {
                // evict した Group の最後 (最も大きい) Location を覚える
                if let Some(object_id) = group.objects.keys().next_back().copied()
                    && let Some(metadata) = self.metadata.get_mut(&track_id)
                {
                    let location = Location {
                        group_id,
                        object_id,
                    };
                    metadata.last_evicted = Some(match metadata.last_evicted {
                        Some(evicted) => evicted.max(location),
                        None => location,
                    });
                }
                // Group が 1 つも残らない track は保持表から消す。publish 実績
                // (`metadata`) は FETCH の応答判断に必要なので残す。
                track_empty = groups.is_empty();
            }
            if track_empty {
                self.active_groups.remove(&track_id);
            }
        }
    }
}

#[cfg(test)]
mod tests;
