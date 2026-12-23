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
    /// # Errors
    ///
    /// LOC Properties のエンコードに失敗した場合はエラーになる。
    ///
    /// `payload` は `Bytes` をそのまま保持する。大きな受信バッファのスライスを渡すと、
    /// 保持している間は元の割り当て全体が残るため、小さい payload は独立した領域へ写すこと。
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
mod tests {
    use super::*;

    use crate::loc::{LocProperty, LocPropertyValue, PROP_TIMESTAMP};
    use crate::name;

    /// テストで使う映像トラック名
    const TRACK: &[u8] = b"video";

    /// 期限切れの判定を確認するときの時間窓 (ミリ秒)
    ///
    /// 窓を過ぎた Object と窓に収まっている Object を 1 つの保持に同居させるため、
    /// テストは [`MediaCache::tick`](crate::fetch_cache::MediaCache::tick) で時計を窓より先へ進める。
    const SHORT_WINDOW_MS: u64 = 250;

    /// テストで使う namespace
    fn namespace() -> TrackNamespace {
        name::parse_namespace("moq-example").expect("テスト用の namespace をパースできること")
    }

    /// Location を組み立てる
    fn loc(group_id: u64, object_id: u64) -> Location {
        Location {
            group_id,
            object_id,
        }
    }

    /// テストで使う LOC Properties (TIMESTAMP 1 つ)
    fn properties(timestamp: u64) -> LocProperties {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(timestamp),
        });
        props
    }

    /// 期限切れの Group があっても、Properties のエンコード失敗で evict しないこと
    #[test]
    fn insert_encoding_failure_does_not_evict_expired_groups() {
        // TTL 0 では既存 Group が期限切れになる
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(1, 0), b"a");

        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(2),
        });
        assert!(
            cache
                .insert(
                    &namespace(),
                    TRACK,
                    loc(2, 0),
                    &props,
                    Bytes::from_static(b"c")
                )
                .is_err(),
            "不正な Properties はエラーにすること"
        );
        assert_eq!(
            cache.largest(&namespace(), TRACK),
            Some(loc(1, 0)),
            "エラー時は期限切れ Group の evict も行わないこと"
        );
    }

    /// Object を保持する (失敗はテストの失敗として扱う)
    fn insert(cache: &mut MediaCache, location: Location, payload: &[u8]) {
        cache
            .insert(
                &namespace(),
                TRACK,
                location,
                &properties(location.object_id),
                Bytes::copy_from_slice(payload),
            )
            .expect("Object を保持できること");
    }

    /// テスト対象の track の保持中 Group を引く
    fn track_groups<'a>(
        cache: &'a MediaCache,
        namespace: &TrackNamespace,
        track_name: &[u8],
    ) -> Option<&'a BTreeMap<u64, GroupCache>> {
        let track_id = cache.track_id(namespace, track_name)?;
        cache.active_groups.get(&track_id)
    }

    /// テスト対象の track の publish 実績を引く
    fn track_metadata<'a>(
        cache: &'a MediaCache,
        namespace: &TrackNamespace,
        track_name: &[u8],
    ) -> Option<&'a TrackMetadata> {
        let track_id = cache.track_id(namespace, track_name)?;
        cache.metadata.get(&track_id)
    }

    /// `Serve` の内容を取り出す (他の結果はテストの失敗として扱う)
    ///
    /// 返り値は (End of Non-Existent Range, End of Unknown Range, Object の並び) である。
    fn serve_parts<'a>(
        plan: FetchPlan<'a>,
    ) -> (Option<Location>, Option<Location>, Vec<&'a CachedObject>) {
        match plan {
            FetchPlan::Serve {
                leading_non_existent,
                leading_unknown,
                objects,
            } => (leading_non_existent, leading_unknown, objects),
            other => panic!("Serve になること: {other:?}"),
        }
    }

    /// Location の並びを取り出す
    fn locations(objects: &[&CachedObject]) -> Vec<Location> {
        objects.iter().map(|object| object.location).collect()
    }

    /// 一度も cache に入れていない track は NoPublishedObjects として扱うこと
    ///
    /// 呼び出し元は配信中の track だけを `plan` に渡す。その track の Object を 1 件も
    /// cache に入れていなければ、draft-ietf-moq-transport-23 §3.2 (Fetch) の MUST に従い
    /// 呼び出し側が `REQUEST_INVALID_RANGE` で拒否する。
    #[test]
    fn plan_reports_a_track_without_objects_as_no_published_objects() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(1, 0), b"video");

        let plan = cache.plan(&namespace(), b"audio", None, loc(1, 0), loc(1, 0), false);
        assert!(
            matches!(plan, FetchPlan::NoPublishedObjects),
            "一度も cache に入れていない track は NoPublishedObjects として扱うこと: {plan:?}"
        );
    }

    /// Object が無い track では GROUP_ORDER の判定より NoPublishedObjects を優先すること
    ///
    /// draft-ietf-moq-transport-23 §3.2 (Fetch) の INVALID_RANGE は GROUP_ORDER の
    /// 対応可否より先に決まる。Descending の要求でも Object が無ければ
    /// `NoPublishedObjects` を返す。
    #[test]
    fn plan_prefers_no_published_objects_over_a_descending_group_order() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(1, 0), b"video");

        let plan = cache.plan(
            &namespace(),
            b"audio",
            Some(0x02),
            loc(1, 0),
            loc(1, 0),
            false,
        );
        assert!(
            matches!(plan, FetchPlan::NoPublishedObjects),
            "Object が無い track では GROUP_ORDER より NoPublishedObjects を優先すること: {plan:?}"
        );
    }

    /// GROUP_ORDER が Descending の要求は応答しないこと
    ///
    /// draft-ietf-moq-transport-23 §3.2.1 (Fetch) は要求された group order で送る MUST を
    /// 課すため、昇順の保持範囲を返さず `REQUEST_NOT_SUPPORTED` の判断にする。
    #[test]
    fn plan_rejects_a_descending_group_order() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(1, 0), b"video");

        let plan = cache.plan(&namespace(), TRACK, Some(0x02), loc(1, 0), loc(1, 0), false);
        assert!(
            matches!(plan, FetchPlan::UnsupportedGroupOrder),
            "Descending では昇順の保持範囲を返さないこと: {plan:?}"
        );
    }

    /// 保持している Object を要求 range 内だけ Location の昇順で返すこと
    #[test]
    fn plan_returns_the_retained_objects_inside_the_range() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(1, 0), b"a");
        insert(&mut cache, loc(1, 1), b"b");
        insert(&mut cache, loc(2, 0), b"c");

        // 要求 Start は保持の先頭と一致するため End of Unknown Range を置かない
        let plan = cache.plan(&namespace(), TRACK, Some(0x01), loc(1, 1), loc(2, 0), false);
        let (_, leading_unknown, objects) = serve_parts(plan);
        assert_eq!(
            leading_unknown, None,
            "要求 range 内に evict が無ければ End of Unknown Range を置かないこと"
        );
        assert_eq!(
            locations(&objects),
            vec![loc(1, 1), loc(2, 0)],
            "要求 range 内の Object だけを Location の昇順で返すこと"
        );
    }

    /// 保持より前の範囲には evict が無ければ End of Unknown Range を置かないこと
    ///
    /// 要求 Start が最初に返す Object より前でも、その範囲の Object を保持したことが無ければ
    /// 「不明」ではなく既定の「存在しない」として扱う (draft-ietf-moq-transport-23 §3.2.2)。
    #[test]
    fn plan_omits_end_of_unknown_range_without_an_evicted_object() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(5, 0), b"a");

        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(5, 0), false);
        let (_, leading_unknown, objects) = serve_parts(plan);
        assert_eq!(
            leading_unknown, None,
            "保持したことの無い範囲に End of Unknown Range を置かないこと"
        );
        assert_eq!(
            locations(&objects),
            vec![loc(5, 0)],
            "保持 Object を返すこと"
        );
    }

    /// 要求 Start 側が evict 済みなら、最初の Object の前に End of Unknown Range を置くこと
    ///
    /// draft-ietf-moq-transport-23 §11.4.2 (End of Range) の End of Unknown Range は
    /// 「直前に書いた entry の Location から自分の Location までの区間」を表す。最初の entry に
    /// 置く場合は要求 range の先頭から自分の Location までが不明であることを表すため、
    /// Location は要求 range 内で最後に evict した Location にする。
    #[test]
    fn plan_puts_end_of_unknown_range_before_the_first_object() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        // 窓を過ぎた Group (evict される)
        insert(&mut cache, loc(1, 0), b"a");
        insert(&mut cache, loc(1, 1), b"b");
        cache.tick(SHORT_WINDOW_MS + 50);
        // 新しい Group。この保持で古い Group が evict される
        insert(&mut cache, loc(2, 0), b"c");
        insert(&mut cache, loc(2, 1), b"d");

        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(2, 1), false);
        let (_, leading_unknown, objects) = serve_parts(plan);
        assert_eq!(
            leading_unknown,
            Some(loc(1, 1)),
            "要求 range 内で最後に evict した Location を置くこと"
        );
        assert_eq!(
            locations(&objects),
            vec![loc(2, 0), loc(2, 1)],
            "evict 済みの Object は返さないこと"
        );
    }

    /// 要求 Start が保持の先頭と一致する場合は End of Unknown Range を置かないこと
    #[test]
    fn plan_omits_end_of_unknown_range_when_the_start_is_retained() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(1, 0), b"a");
        cache.tick(SHORT_WINDOW_MS + 50);
        insert(&mut cache, loc(2, 0), b"b");

        let plan = cache.plan(&namespace(), TRACK, None, loc(2, 0), loc(2, 0), false);
        let (_, leading_unknown, objects) = serve_parts(plan);
        assert_eq!(
            leading_unknown, None,
            "要求 Start が最初に返す Object と同じなら End of Unknown Range を置かないこと"
        );
        assert_eq!(
            locations(&objects),
            vec![loc(2, 0)],
            "保持 Object を返すこと"
        );
    }

    /// 一度も publish していない範囲だけを要求された場合は空の応答にすること
    ///
    /// 存在しない Object に End of Unknown Range を書かない (draft-ietf-moq-transport-23
    /// §3.2.1 は「要求 range に Object が無い」場合に FETCH_HEADER だけの stream を返すと定める)。
    #[test]
    fn plan_reports_a_range_before_the_first_object_as_empty() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(10, 0), b"a");

        // 最初に publish した Group より前だけを要求する
        let plan = cache.plan(&namespace(), TRACK, None, loc(4, 0), loc(5, 0), false);
        assert!(
            matches!(plan, FetchPlan::EmptyRange),
            "未 publish の範囲は空の応答になること: {plan:?}"
        );
    }

    /// evict の終端が要求範囲より前なら、その後の未公開 gap は空の応答にすること
    ///
    /// `last_evicted` を要求範囲へクランプするとき、下限の判定を落とすと、削除済みの
    /// 範囲より後ろの一度も publish していない範囲まで不明にしてしまう。このテストは
    /// 「クランプだけ」の実装を検出する。
    #[test]
    fn plan_keeps_a_gap_after_the_evicted_range_as_empty() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(10, 1), b"b");
        cache.tick(SHORT_WINDOW_MS + 50);
        // 新しい Group の保持で古い Group が evict される
        insert(&mut cache, loc(12, 0), b"c");

        // last_evicted=(10,1) は要求 Start=(10,2) より前である
        let plan = cache.plan(&namespace(), TRACK, None, loc(10, 2), loc(10, 5), false);
        assert!(
            matches!(plan, FetchPlan::EmptyRange),
            "evict 済みの範囲より後ろの未公開 gap は空の応答にすること: {plan:?}"
        );
    }

    /// 未 publish の範囲と evict 済みの範囲が混在する場合は境界を分けて示すこと
    ///
    /// End of Non-Existent Range は「存在しない範囲と不明な範囲に分割する」用途に限って
    /// 使ってよい (draft-ietf-moq-transport-23 §3.2.2)。分割しないと、存在しない範囲まで
    /// 「不明」と主張してしまう。
    #[test]
    fn plan_splits_non_existent_and_evicted_ranges() {
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(10, 1), b"b");
        insert(&mut cache, loc(11, 0), b"c");

        let plan = cache.plan(&namespace(), TRACK, None, loc(4, 0), loc(11, 0), false);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert!(objects.is_empty(), "保持は無いこと");
        assert_eq!(
            non_existent,
            Some(loc(9, u64::MAX)),
            "未 publish の範囲の境界を示すこと"
        );
        assert_eq!(
            unknown,
            Some(loc(11, 0)),
            "evict 済みの範囲を不明として示すこと"
        );
    }

    /// evict の終端が要求の End より後ろでも、未公開の範囲と不明な範囲を分けること
    ///
    /// `last_evicted` が要求の End より後ろにあると、修正前の `evicted_end` の条件では
    /// `None` になり、`leading_non_existent` を組み立てる前に `EmptyRange` を返して
    /// しまう。削除済みの範囲は不存在ではないため、Non-Existent と Unknown の 2 件を返す。
    #[test]
    fn plan_splits_non_existent_and_an_evicted_range_beyond_the_request() {
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(11, 0), b"b");

        let plan = cache.plan(&namespace(), TRACK, None, loc(4, 0), loc(10, 0), false);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert!(objects.is_empty(), "保持は無いこと");
        assert_eq!(
            non_existent,
            Some(loc(9, u64::MAX)),
            "未 publish の範囲の境界を示すこと"
        );
        assert_eq!(
            unknown,
            Some(loc(10, 0)),
            "evict 済みの範囲を要求の End まで不明として示すこと"
        );
    }

    /// 要求 range 全体が evict 済みである場合は不明として示すこと
    ///
    /// evict 済みは「存在しない」ではなく「不明」である (draft-ietf-moq-transport-23 §2.1.2 /
    /// §10.3)。End of Unknown Range の Location は応答範囲の終端にする。
    #[test]
    fn plan_reports_an_evicted_range_as_unknown() {
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(10, 1), b"b");

        let plan = cache.plan(&namespace(), TRACK, None, loc(10, 0), loc(10, 1), false);
        match plan {
            FetchPlan::AllUnknown { end_location } => {
                assert_eq!(end_location, loc(10, 1), "End Location に置くこと");
            }
            other => panic!("AllUnknown になること: {other:?}"),
        }
    }

    /// 要求の End が最後に evict した位置より手前でも、要求の End まで不明にすること
    ///
    /// 要求範囲の Object をすべて evict 済みで、`last_evicted` が要求の End より後ろに
    /// ある場合、修正前の `last_evicted <= end` の条件では空の応答になってしまう。
    /// 削除済みの範囲は
    /// 不存在ではなく不明であるため、要求の End まで End of Unknown Range を返す
    /// (draft-ietf-moq-transport-23 §2.1.2 / §11.4.2)。
    #[test]
    fn plan_reports_an_evicted_range_ending_after_the_request_as_unknown() {
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(11, 0), b"b");

        for end in [loc(10, 0), loc(10, 5)] {
            let plan = cache.plan(&namespace(), TRACK, None, loc(10, 0), end, false);
            match plan {
                FetchPlan::AllUnknown { end_location } => {
                    assert_eq!(end_location, end, "要求の End までを不明にすること");
                }
                other => panic!("{end:?} までを AllUnknown にすること: {other:?}"),
            }
        }
    }

    /// 要求範囲の外にだけ保持 Object が残っている場合も、削除済みの範囲を不明にすること
    ///
    /// 現在の Group が cache に残っていても、要求範囲に Object が無ければ `objects` は
    /// 空になる。この状態で `last_evicted` が要求の End より後ろにあると、修正前は
    /// `EmptyRange` を返していた。削除済みの範囲は不存在ではないため Unknown を返す。
    #[test]
    fn plan_reports_an_evicted_range_as_unknown_with_only_out_of_range_objects() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(10, 1), b"b");
        cache.tick(SHORT_WINDOW_MS + 50);
        // 古い Group を evict し、新しい Group を保持する
        insert(&mut cache, loc(12, 0), b"c");

        // last_evicted=(10,1) は要求の End=(10,0) より後ろ、保持は (12,0) のみ
        let plan = cache.plan(&namespace(), TRACK, None, loc(10, 0), loc(10, 0), false);
        match plan {
            FetchPlan::AllUnknown { end_location } => {
                assert_eq!(end_location, loc(10, 0), "要求の End までを不明にすること");
            }
            other => panic!("AllUnknown になること: {other:?}"),
        }
    }

    /// 要求の End が evict の終端より後ろなら、evict の終端までを不明にすること
    ///
    /// 要求範囲の外まで削除が進んでいても、不明として示す終端は evict の終端であり、
    /// 要求の End ではない。要求範囲の後半は暗黙の不存在として扱う。
    #[test]
    fn plan_reports_an_evicted_range_beyond_the_request_end_as_unknown() {
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(11, 0), b"b");

        let plan = cache.plan(&namespace(), TRACK, None, loc(10, 0), loc(11, 5), false);
        match plan {
            FetchPlan::AllUnknown { end_location } => {
                assert_eq!(end_location, loc(11, 0), "evict の終端までを不明にすること");
            }
            other => panic!("AllUnknown になること: {other:?}"),
        }
    }

    /// 応答に書く entry の並びを固定すること
    ///
    /// End of Range は「直前に書いた entry の Location から自分の Location までの区間」を
    /// 表す位置依存の表記であるため (draft-ietf-moq-transport-23 §11.4.2)、並びそのものを
    /// 固定する。存在しない範囲 → 不明な範囲 → Object の順になる。
    #[test]
    fn plan_entries_are_written_in_order() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        // 窓を過ぎて evict される Object
        insert(&mut cache, loc(10, 0), b"old");
        cache.tick(SHORT_WINDOW_MS + 50);
        // 保持される Object
        insert(&mut cache, loc(12, 0), b"new");

        let plan = cache.plan(&namespace(), TRACK, None, loc(4, 0), loc(12, 0), false);
        let entries = plan.entries();
        match entries.as_slice() {
            [
                FetchResponseEntry::NonExistent(non_existent),
                FetchResponseEntry::Unknown(unknown),
                FetchResponseEntry::Object(object),
            ] => {
                assert_eq!(*non_existent, loc(9, u64::MAX), "未 publish の範囲の境界");
                assert_eq!(*unknown, loc(10, 0), "evict 済みの範囲");
                assert_eq!(object.location, loc(12, 0), "保持している Object");
            }
            other => panic!("NonExistent → Unknown → Object の順であること: {other:?}"),
        }
    }

    /// 欠落が無い範囲では End of Range を書かないこと
    #[test]
    fn plan_entries_skip_markers_without_gaps() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(10, 0), b"a");
        insert(&mut cache, loc(10, 1), b"b");

        let plan = cache.plan(&namespace(), TRACK, None, loc(10, 0), loc(10, 1), false);
        let entries = plan.entries();
        assert_eq!(entries.len(), 2, "Object 2 件だけであること: {entries:?}");
        for entry in &entries {
            assert!(
                matches!(entry, FetchResponseEntry::Object(_)),
                "End of Range を書かないこと: {entry:?}"
            );
        }
    }

    /// 応答を書かない判断では entry が空であること
    #[test]
    fn plan_entries_are_empty_without_a_response_body() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(10, 0), b"a");

        // 未 publish の範囲 (FETCH_HEADER だけを書く)
        let plan = cache.plan(&namespace(), TRACK, None, loc(4, 0), loc(5, 0), false);
        assert!(
            plan.entries().is_empty(),
            "空の応答では entry を書かないこと"
        );

        // 一度も cache に入れていない track (応答しない)
        let plan = cache.plan(&namespace(), b"audio", None, loc(10, 0), loc(10, 0), false);
        assert!(
            plan.entries().is_empty(),
            "一度も cache に入れていない track では entry を書かないこと"
        );

        // Descending (拒否する)
        let plan = cache.plan(
            &namespace(),
            TRACK,
            Some(0x02),
            loc(10, 0),
            loc(10, 0),
            false,
        );
        assert!(plan.entries().is_empty(), "拒否では entry を書かないこと");
    }

    /// LOC Properties のエンコードに失敗した場合は保持を変えないこと
    ///
    /// `insert` はエンコードしてから期限切れを評価するため、エラー時に保持だけが
    /// 中途半端に変わることはない (`# Errors` の契約)。
    #[test]
    fn insert_rejects_invalid_properties_without_changing_the_cache() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(1, 0), b"a");

        // 同じ prop_id を 2 度積むと encode がエラーになる (draft-ietf-moq-transport-23 §11.1.2)
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(2),
        });
        let result = cache.insert(
            &namespace(),
            TRACK,
            loc(2, 0),
            &props,
            Bytes::from_static(b"c"),
        );
        assert!(result.is_err(), "不正な Properties はエラーにすること");
        assert_eq!(
            cache.largest(&namespace(), TRACK),
            Some(loc(1, 0)),
            "Largest Object は変わらないこと"
        );
        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(2, 0), false);
        let (_, _, objects) = serve_parts(plan);
        assert_eq!(
            locations(&objects),
            vec![loc(1, 0)],
            "保持している Object は変わらないこと"
        );
    }

    /// 期限切れの判定は FETCH 応答の判断時にも行うこと
    ///
    /// 保持への追加時だけ評価すると、窓を過ぎた Object を配り得る。Largest Object は
    /// evict 後も残る (要求 range のクランプに使う)。
    #[test]
    fn plan_evicts_expired_objects() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(1, 0), b"a");
        insert(&mut cache, loc(1, 1), b"b");
        cache.tick(SHORT_WINDOW_MS + 50);

        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(1, 1), false);
        assert!(
            matches!(plan, FetchPlan::AllUnknown { end_location } if end_location == loc(1, 1)),
            "窓を過ぎた Object は配らないこと: {plan:?}"
        );
        assert_eq!(
            cache.largest(&namespace(), TRACK),
            Some(loc(1, 1)),
            "Largest Object は evict 後も保持すること"
        );
    }

    /// 期限切れの判定は保持への追加時にも行うこと
    ///
    /// 追加時に評価しないと、窓を過ぎた Object を保持し続けて告知した `MAX_CACHE_DURATION` と
    /// 実際の保持が食い違う。FETCH の判断を待たずに保持量を抑えていることを、保持の内部状態で
    /// 固定する (時間窓 0 は次の保持で必ず期限切れになるため実時間を待たない)。
    #[test]
    fn insert_evicts_expired_objects() {
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(1, 0), b"a");
        insert(&mut cache, loc(2, 0), b"b");

        let groups = track_groups(&cache, &namespace(), TRACK).expect("保持した track があること");
        assert_eq!(groups.len(), 1, "追加時に窓を過ぎた Group を落とすこと");
        let metadata = track_metadata(&cache, &namespace(), TRACK)
            .expect("保持した track の publish 実績があること");
        assert_eq!(
            metadata.last_evicted,
            Some(loc(1, 0)),
            "evict した Group の最後の Location を覚えること"
        );
        assert_eq!(cache.duration_ms(), 0, "保持する時間窓を返すこと");
    }

    /// Group の保持期限を後続の Object の保持で延ばさないこと
    ///
    /// 最後の Object の保持時刻で期限を延ばすと、Group の先頭の Object が自身の保持から
    /// 時間窓を超えて FETCH で配られる (draft-ietf-moq-transport-23 §10.3 (MAX CACHE
    /// DURATION))。Group の最初の Object を保持した時刻 (0 ms) から窓 (250 ms) が経過した
    /// 時点で Group が evict されることを、保持状態ではなく FETCH の応答で固定する。
    #[test]
    fn insert_does_not_extend_a_group_retention_with_later_objects() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(1, 0), b"a");

        // 窓より短い時刻まで進めてから同じ Group の Object を追加する
        cache.tick(50);
        insert(&mut cache, loc(1, 1), b"b");
        // 最初の Object から窓ちょうどの時刻へ進める。後続の Object (50 ms) を基準に
        // していると、まだ窓に収まってしまい evict されない。
        cache.tick(SHORT_WINDOW_MS);
        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(1, 1), false);
        assert!(
            matches!(plan, FetchPlan::AllUnknown { end_location } if end_location == loc(1, 1)),
            "後続の Object で保持期限を延ばさず最初の Object から窓で evict すること: {plan:?}"
        );
    }

    /// 保持する Properties が Properties Length varint を含む生バイト列であること
    ///
    /// FETCH 応答の Object は Properties フィールドを持つため、Properties Length varint を
    /// 含む完全なブロックとして保持する (draft-ietf-moq-transport-23 §11.1.2 (Object
    /// Properties))。保持したバイト列をそのままデコードできることで、長さの前置が 1 回だけ
    /// であることを固定する。
    #[test]
    fn insert_stores_properties_with_the_length_prefix() {
        let mut cache = MediaCache::new(60_000);
        let props = properties(1_234);
        let payload = Bytes::from_static(b"payload");
        let payload_ptr = payload.as_ptr();
        cache
            .insert(&namespace(), TRACK, loc(1, 0), &props, payload)
            .expect("Object を保持できること");

        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(1, 0), false);
        let (_, _, objects) = serve_parts(plan);
        assert_eq!(
            objects[0].properties_data,
            props
                .encode()
                .expect("LOC Properties をエンコードできること"),
            "Properties Length varint を含むブロックをそのまま保持すること"
        );
        let (decoded, consumed) = LocProperties::decode(&objects[0].properties_data)
            .expect("保持した Properties をデコードできること");
        assert_eq!(
            consumed,
            objects[0].properties_data.len(),
            "保持したバイト列ちょうどを消費すること (余分な前置が無いこと)"
        );
        assert_eq!(decoded, props, "保持した Properties が元の値と一致すること");
        assert_eq!(
            &objects[0].payload[..],
            b"payload".as_slice(),
            "payload も保持すること (FETCH 応答には両方が要る)"
        );
        assert_eq!(
            objects[0].payload.as_ptr(),
            payload_ptr,
            "payload の割り当てをコピーせずに保持すること"
        );
    }

    /// Properties が空でも Properties Length 0 を保持すること
    #[test]
    fn insert_keeps_the_zero_length_prefix_for_empty_properties() {
        let mut cache = MediaCache::new(60_000);
        cache
            .insert(
                &namespace(),
                TRACK,
                loc(1, 0),
                &LocProperties::new(),
                Bytes::from_static(b"payload"),
            )
            .expect("Object を保持できること");

        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(1, 0), false);
        let (_, _, objects) = serve_parts(plan);
        assert_eq!(
            objects[0].properties_data,
            vec![0x00],
            "空の Properties でも長さ 0 を含むこと"
        );
    }

    /// Properties フィールドを持たない Object を保持できること
    ///
    /// LOCMAF packaging の Object は Properties フィールドを運ばないため、保持する
    /// Properties のバイト列も空にし、`has_properties` を偽にする。FETCH 応答はこの値を見て
    /// Properties Length を書かない (draft-einarsson-moq-locmaf-02 §7)。
    #[test]
    fn insert_without_properties_keeps_the_object_without_a_properties_block() {
        let mut cache = MediaCache::new(60_000);
        let payload = Bytes::from_static(b"payload");
        let payload_ptr = payload.as_ptr();
        cache.insert_without_properties(&namespace(), TRACK, loc(1, 0), payload);

        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(1, 0), false);
        let (_, _, objects) = serve_parts(plan);
        assert!(
            !objects[0].has_properties,
            "Properties フィールドを運ばない Object として保持すること"
        );
        assert!(
            objects[0].properties_data.is_empty(),
            "Properties を保持しないこと"
        );
        assert_eq!(
            &objects[0].payload[..],
            b"payload".as_slice(),
            "payload は Properties なしでも保持すること"
        );
        assert_eq!(
            objects[0].payload.as_ptr(),
            payload_ptr,
            "payload の割り当てをコピーせずに保持すること"
        );
        assert_eq!(
            cache.largest(&namespace(), TRACK),
            Some(loc(1, 0)),
            "Largest Object として数えること"
        );
    }

    /// 保持しない時間窓 (0 ミリ秒) でも Largest Object は残ること
    ///
    /// 0 は「保持しない」を意味する。FETCH は受理されて応答できるが、配れる Object は無い。
    #[test]
    fn zero_duration_keeps_only_the_largest_object() {
        let mut cache = MediaCache::new(0);
        insert(&mut cache, loc(1, 0), b"a");
        insert(&mut cache, loc(2, 0), b"b");

        assert_eq!(
            cache.largest(&namespace(), TRACK),
            Some(loc(2, 0)),
            "Largest Object は evict 後も保持すること"
        );
        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(2, 0), false);
        assert!(
            matches!(plan, FetchPlan::AllUnknown { end_location } if end_location == loc(2, 0)),
            "保持しない時間窓では常に不明として返すこと: {plan:?}"
        );
    }
    /// Range Filters が無く Unknown も無い先頭非存在区間は marker を出さない
    #[test]
    fn plan_omits_leading_non_existent_without_filters_or_unknown() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(0, 5), b"a");

        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 0), loc(0, 5), false);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert_eq!(non_existent, None, "未マーク gap として表せること");
        assert_eq!(unknown, None);
        assert_eq!(locations(&objects), vec![loc(0, 5)]);
    }

    /// Range Filters がある場合は Unknown が無くても先頭非存在区間を明示する
    #[test]
    fn plan_emits_leading_non_existent_with_range_filters() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(0, 5), b"a");

        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 0), loc(0, 5), true);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert_eq!(
            non_existent,
            Some(loc(0, 4)),
            "直前の Location を境界にすること"
        );
        assert_eq!(unknown, None);
        assert_eq!(locations(&objects), vec![loc(0, 5)]);
    }

    /// Range Filters ありで全範囲が最初の Object より前なら要求 End まで Non-Existent にする
    #[test]
    fn plan_range_filters_emit_non_existent_for_range_before_first_object() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(0, 5), b"a");

        // Range Filters なしでは空応答
        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 0), loc(0, 4), false);
        assert!(matches!(plan, FetchPlan::EmptyRange));

        // Range Filters ありでは要求 End までの End of Non-Existent Range
        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 0), loc(0, 4), true);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert_eq!(non_existent, Some(loc(0, 4)));
        assert_eq!(unknown, None);
        assert!(objects.is_empty());
    }

    /// 同じ Group の途中から始めても直前の Location を境界にできる
    #[test]
    fn plan_splits_same_group_non_existent_and_evicted_ranges() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(10, 5), b"a");
        cache.tick(SHORT_WINDOW_MS + 50);
        insert(&mut cache, loc(11, 0), b"b");

        let plan = cache.plan(&namespace(), TRACK, None, loc(10, 0), loc(10, 5), false);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert_eq!(
            non_existent,
            Some(loc(10, 4)),
            "同じ Group の直前 Object を境界にすること"
        );
        assert_eq!(
            unknown,
            Some(loc(10, 5)),
            "evict 済みの範囲は Unknown にすること"
        );
        assert!(objects.is_empty());
    }

    /// Group N Object 0 の前は前 Group の末尾を境界にする
    #[test]
    fn plan_boundary_before_group_start_uses_previous_group_end() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(10, 0), b"a");

        let plan = cache.plan(&namespace(), TRACK, None, loc(9, 0), loc(10, 0), true);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert_eq!(non_existent, Some(loc(9, u64::MAX)));
        assert_eq!(unknown, None);
        assert_eq!(locations(&objects), vec![loc(10, 0)]);
    }

    /// Group 0 Object 0 の前には境界を作らない
    #[test]
    fn plan_does_not_create_boundary_before_group_zero_object_zero() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(0, 0), b"a");

        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 0), loc(0, 0), true);
        let (non_existent, unknown, objects) = serve_parts(plan);
        assert_eq!(non_existent, None);
        assert_eq!(unknown, None);
        assert_eq!(locations(&objects), vec![loc(0, 0)]);
    }
    /// Range Filters ありで Non-Existent、Unknown、Object の順に entries を返す
    #[test]
    fn plan_range_filters_entries_are_written_in_order() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(10, 0), b"old");
        cache.tick(SHORT_WINDOW_MS + 50);
        insert(&mut cache, loc(12, 0), b"new");

        let plan = cache.plan(&namespace(), TRACK, None, loc(4, 0), loc(12, 0), true);
        let entries = plan.entries();
        match entries.as_slice() {
            [
                FetchResponseEntry::NonExistent(non_existent),
                FetchResponseEntry::Unknown(unknown),
                FetchResponseEntry::Object(object),
            ] => {
                assert_eq!(*non_existent, loc(9, u64::MAX));
                assert_eq!(*unknown, loc(10, 0));
                assert_eq!(object.location, loc(12, 0));
            }
            other => panic!("NonExistent -> Unknown -> Object の順であること: {other:?}"),
        }
    }

    /// Range Filters ありで全範囲が最初の Object より前なら entries が NonExistent 1 件になる
    #[test]
    fn plan_range_filters_entries_for_range_before_first_object() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(0, 5), b"a");

        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 0), loc(0, 4), true);
        match plan.entries().as_slice() {
            [FetchResponseEntry::NonExistent(location)] => {
                assert_eq!(*location, loc(0, 4));
            }
            other => panic!("NonExistent 1 件が期待される: {other:?}"),
        }
    }

    /// Range Filters ありで境界が無く Unknown 区間だけなら AllUnknown のまま
    #[test]
    fn plan_range_filters_keeps_all_unknown_without_boundary() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(0, 0), b"a");
        cache.tick(SHORT_WINDOW_MS + 50);
        insert(&mut cache, loc(2, 0), b"b");

        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 0), loc(0, 0), true);
        match plan {
            FetchPlan::AllUnknown { end_location } => assert_eq!(end_location, loc(0, 0)),
            other => panic!("AllUnknown が期待される: {other:?}"),
        }
    }

    /// Range Filters ありでも境界が無く保持も Unknown も無ければ EmptyRange にする
    #[test]
    fn plan_range_filters_keeps_empty_range_without_boundary() {
        let mut cache = MediaCache::new(60_000);
        insert(&mut cache, loc(0, 0), b"a");

        let plan = cache.plan(&namespace(), TRACK, None, loc(0, 5), loc(0, 10), true);
        assert!(
            matches!(plan, FetchPlan::EmptyRange),
            "先頭境界が無く保持も Unknown も無い場合は空応答にすること: {plan:?}"
        );
    }

    /// 全 Group を evict した track は保持表から消し、publish 実績だけを残すこと
    ///
    /// Group を 1 つも持たない track を `active_groups` に残すと、期限切れのたびに
    /// 不要な保持が積み上がる。一方で publish 実績 (`metadata`) を消すと、FETCH が
    /// `NoPublishedObjects` になって End of Unknown Range を返せなくなるため、実績は残す。
    #[test]
    fn evict_removes_the_empty_track_but_keeps_publish_metadata() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(1, 0), b"a");
        insert(&mut cache, loc(1, 1), b"b");

        // 窓を過ぎた Group を evict する
        cache.tick(SHORT_WINDOW_MS);

        assert!(
            track_groups(&cache, &namespace(), TRACK).is_none(),
            "Group が 1 つも残らない track は保持表から消すこと"
        );
        let metadata =
            track_metadata(&cache, &namespace(), TRACK).expect("publish 実績は evict 後も残ること");
        assert_eq!(
            metadata.largest,
            Some(loc(1, 1)),
            "Largest Object は evict 後も残ること"
        );
        assert_eq!(
            metadata.last_evicted,
            Some(loc(1, 1)),
            "最後に evict した Location を残すこと"
        );
        assert_eq!(
            cache.largest(&namespace(), TRACK),
            Some(loc(1, 1)),
            "largest は実績から引けること"
        );
        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(1, 1), false);
        assert!(
            matches!(plan, FetchPlan::AllUnknown { end_location } if end_location == loc(1, 1)),
            "evict 後も NoPublishedObjects ではなく不明として応答すること: {plan:?}"
        );
    }

    /// 同じ track に新しい Group を再び保持できること
    ///
    /// 空 track を保持表から消した後も、track ID と publish 実績は残るため、
    /// 同じ track への Object 追加で Group の保持を再開できる。
    #[test]
    fn insert_restarts_retention_after_the_track_becomes_empty() {
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(1, 0), b"a");
        cache.tick(SHORT_WINDOW_MS);
        assert!(
            track_groups(&cache, &namespace(), TRACK).is_none(),
            "Group が空になった時点で保持表から消えること"
        );

        insert(&mut cache, loc(2, 0), b"b");
        let groups =
            track_groups(&cache, &namespace(), TRACK).expect("新しい Group の保持が作られること");
        assert_eq!(groups.len(), 1, "新しい Group だけを保持すること");
        let plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(2, 0), false);
        let (_, leading_unknown, objects) = serve_parts(plan);
        assert_eq!(
            leading_unknown,
            Some(loc(1, 0)),
            "evict 済みの範囲は不明として残ること"
        );
        assert_eq!(
            locations(&objects),
            vec![loc(2, 0)],
            "再開後の Object を返すこと"
        );
    }

    /// 期限切れの判定は track ごとの最初の保持時刻に従い、他の track を巻き込まないこと
    ///
    /// 期限切れの索引が最初の保持時刻の昇順で並んでいるため、古い Group だけを落とし、
    /// まだ窓に収まっている別 track の Group は保持したままにする。
    #[test]
    fn evict_expired_only_removes_groups_past_the_window_across_tracks() {
        const AUDIO: &[u8] = b"audio";
        let mut cache = MediaCache::new(SHORT_WINDOW_MS);
        insert(&mut cache, loc(1, 0), b"video");
        cache.tick(100);
        cache
            .insert(
                &namespace(),
                AUDIO,
                loc(1, 0),
                &properties(0),
                Bytes::from_static(b"audio"),
            )
            .expect("audio track の Object を保持できること");

        // video の最初の保持 (0 ms) からは窓を過ぎ、audio の最初の保持 (100 ms) からは
        // まだ窓に収まっている時刻である。
        cache.tick(SHORT_WINDOW_MS);
        assert!(
            track_groups(&cache, &namespace(), TRACK).is_none(),
            "窓を過ぎた video track の Group は evict されること"
        );
        assert!(
            track_groups(&cache, &namespace(), AUDIO).is_some(),
            "まだ窓に収まっている audio track の Group は残ること"
        );
        let video_plan = cache.plan(&namespace(), TRACK, None, loc(1, 0), loc(1, 0), false);
        assert!(
            matches!(video_plan, FetchPlan::AllUnknown { .. }),
            "evict された video は不明として応答すること: {video_plan:?}"
        );
        let audio_plan = cache.plan(&namespace(), AUDIO, None, loc(1, 0), loc(1, 0), false);
        let (_, _, objects) = serve_parts(audio_plan);
        assert_eq!(
            locations(&objects),
            vec![loc(1, 0)],
            "audio の保持 Object を返すこと"
        );
    }

    /// 要求 range の外にある Group と Object を返さないこと
    ///
    /// 要求 range と交差する Group だけを範囲走査し、端の Group では Object ID の範囲で
    /// 絞る。Group の前後と Object の前後に余分な保持があっても、要求 range 内の Object
    /// だけを Location の昇順で返す。
    #[test]
    fn plan_returns_only_objects_inside_the_range_across_groups() {
        let mut cache = MediaCache::new(60_000);
        for group_id in 1..=5 {
            for object_id in 0..3 {
                insert(&mut cache, loc(group_id, object_id), b"x");
            }
        }

        // 複数 Group にまたがる範囲
        let plan = cache.plan(&namespace(), TRACK, None, loc(2, 1), loc(4, 2), false);
        let (_, leading_unknown, objects) = serve_parts(plan);
        assert_eq!(
            leading_unknown, None,
            "要求 range の先頭に evict が無ければ Unknown を置かないこと"
        );
        assert_eq!(
            locations(&objects),
            vec![
                loc(2, 1),
                loc(2, 2),
                loc(3, 0),
                loc(3, 1),
                loc(3, 2),
                loc(4, 0),
                loc(4, 1),
                loc(4, 2),
            ],
            "要求 range 内の Object だけを Location の昇順で返すこと"
        );

        // 単一 Group 内の 1 件だけの範囲
        let plan = cache.plan(&namespace(), TRACK, None, loc(3, 1), loc(3, 1), false);
        let (_, _, objects) = serve_parts(plan);
        assert_eq!(
            locations(&objects),
            vec![loc(3, 1)],
            "同じ Group 内でも Object ID の範囲で絞ること"
        );
    }
}
