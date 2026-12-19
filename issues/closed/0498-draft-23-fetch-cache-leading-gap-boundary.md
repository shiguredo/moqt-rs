# fetch_cache の先頭 Non-Existent Range の境界と出力条件を修正する

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §3.2.2 (Gaps in a Fetch Stream) は、Range Filters が無い FETCH 応答で、未マークの gap が存在しない Object を表すと定める。Range Filters がある場合は未マークの gap が Unknown になる。§11.4.2 (End of Range) は、End of Non-Existent Range の Location までの区間が存在しないことを表す。§12.1 (Malformed Tracks) 条件 10
  は、存在しないと記録した Object が後から届くと Malformed Track になる。§3.2.2 はまた、End of Non-Existent Range を、存在しない区間と Unknown / Gone / timed out の区間を分ける用途以外では使うべきでない (SHOULD NOT) と定める。

`MediaCache::plan` は、要求 start が最初に publish した Object より前の場合に、End of Non-Existent Range の境界を `first_published.group_id - 1` の Group 末尾として計算する。最初に publish した Object が Group 0 にあると、境界が `{0, u64::MAX}` になり、実際には存在する最初の Object より後までを Non-Existent と宣言する。この境界を含む FETCH 応答は、後続の Object と矛盾する。

さらに、最初に publish した Object の直前の Location を使わないため、同じ Group の途中から要求が始まる場合に境界が作れない。境界を作らないまま End of Unknown Range を出すと、存在しない区間まで Unknown に含まれる。加えて、`MediaCache::plan` は Unknown 等と分割する必要がない先頭の非存在区間にも End of Non-Existent Range を付けることがあり、§3.2.2 の SHOULD NOT に反する。

## 現状

- `src/fetch_cache.rs` の `MediaCache::plan` は、`start < first_published` のときに `first_published.group_id.saturating_sub(1)` と `object_id: u64::MAX` で `leading_non_existent` を作る。
- Group 0 の最初の Object が `{0, 5}` の場合、start が `{0, 0}` なら境界が `{0, u64::MAX}` になり、`{0, 5}` 以降も Non-Existent の区間に含まれる。
- 最初の Object が Group N (N > 0) の Object 5 で、start が同じ Group N の Object 0 の場合、境界が `{N-1, u64::MAX}` となって start より前に出るため、Non-Existent の境界を出さない。Range Filters がない要求で evict 済みの区間が続く場合、未マーク gap の既定により非存在区間は表現できるが、Range Filters がある要求では未マーク gap が Unknown になるため、存在しない区間まで Unknown に含まれる。
- `MediaCache::plan` の `first_published` は Object を追加したときに最小 Location を保持し、evict 後も保持する。Group 0 の Object が存在する状態で start がその前になるケースと、同じ Group の途中から要求が始まるケースをテストしていない。
- `MediaCache::plan` は `leading_unknown` の有無に関係なく `leading_non_existent` を作り、`FetchPlan::entries` は `leading_non_existent` があれば常に End of Non-Existent Range の entry を出力する。Range Filters が無い要求では、Unknown と分割しない先頭の非存在区間にこの marker を出す必要がない。
- `SessionEvent::OpenFillFetchStream` と `crates/moq-pub/src/pipeline/fetch.rs` の `FillFetchRequest` は実効 Range Filters の有無を運ばない。fill fetch stream は購読の Range Filters を継承するため、fill 経路でも plan がフィルタの有無を受け取る必要がある。
- `MediaCache::plan` の引数には、FETCH 要求に Range Filters があったかどうかの情報がない。

## 設計方針

- `MediaCache` は、Location が単調に publish されることを前提にする。`first_published` は現時点の最小 Location であり、将来より小さい Location が publish されないことを利用側が保証する。この前提を覆す Location の追加は本 issue の対象外とする。
- End of Non-Existent Range の境界には、最初に publish した Object の直前の Location を使う。`first_published.object_id > 0` なら `{first_published.group_id, first_published.object_id - 1}`、`object_id == 0` なら `{first_published.group_id - 1, u64::MAX}` とする。Group 0 の Object 0 の前には Location が存在しないため、境界を作らない。
- 上記の境界は、`start < first_published` の範囲で常に `start` 以上になる。したがって境界が start より前になるケースはなく、start を境界に差し替える処理は行わない。`{0, 0}` のときだけ境界が存在しない。
- `MediaCache::plan` に `has_range_filters: bool` 引数を追加する。`FetchPlan::entries` は、Range Filters がある場合は境界があれば End of Non-Existent Range を出力し、Range Filters がない場合は同じ応答で End of Unknown Range を明示して先頭の非存在区間と分割する場合に限って出力する。Unknown 等の区間を伴わない Range Filters なしの先頭非存在区間は未マーク gap として扱う。
- Range Filters がない要求で、要求範囲全体が `first_published` より前の場合は既存どおり `FetchPlan::EmptyRange` とする。Range Filters がある場合、未マーク gap は Unknown になるため、要求開始から要求 End までの End of Non-Existent Range を出力する (`FetchPlan::Serve` で marker だけを返す)。
- 先頭の非存在区間と Unknown 区間が同時に存在する場合は、`AllUnknown` ではなく `Serve` の End of Non-Existent Range + End of Unknown Range を返す。`AllUnknown` は境界が存在しない場合の既存判定として維持する。
- `FetchPlan::Serve` の `leading_non_existent`、`EmptyRange`、`AllUnknown` と `MediaCache::plan` の doc を新しい条件に合わせて更新する。
- `SessionEvent::OpenFillFetchStream` と `FillFetchRequest` に実効 Range Filters の有無 (`has_range_filters: bool`) を追加し、`crates/moq-pub/src/pipeline/fetch.rs` の `serve_media_fill_fetch` から plan に渡す。`serve_media_fetch` は Range Filters 付き FETCH を `REQUEST_ERROR` で拒否してから plan を呼ぶため `false` を渡す。
- 後続の End of Unknown Range と組み合わせたとき、Non-Existent、Unknown、Object の順序が仕様の区間と一致することをテストする。

## 完了条件

- 最初に publish した Object が Group 0 の Object 5 で start が `{0, 0}` のとき、Unknown 等の区間と分割する場合、または Range Filters がある場合に、End of Non-Existent Range の境界が `{0, 4}` になり、最初の Object が Non-Existent に含まれないこと。
- 最初に publish した Object が `{0, 0}` のとき、その前に Non-Existent の境界が作られないこと。
- 最初に publish した Object が Group N の Object 5 で start が `{N, 0}` のとき、境界が `{N, 4}` になること。
- 最初に publish した Object が Group N の Object 0 で start が `{N-1, 0}` のとき、境界が `{N-1, u64::MAX}` になること。
- Range Filters のない要求で、Unknown 等の区間と分割する必要がない先頭の非存在区間に End of Non-Existent Range を出力しないこと。
- Range Filters のある要求で、Unknown 等の区間の有無にかかわらず、先頭の非存在区間を End of Non-Existent Range で明示すること。
- Range Filters のある要求で、要求範囲全体が最初に publish した Object より前にあるとき、要求 End までの End of Non-Existent Range が出力されること。Range Filters のない同じ要求では `EmptyRange` のままであること。
- 先頭の非存在区間と Unknown 区間が同時に存在する場合、`Serve` の End of Non-Existent Range + End of Unknown Range になり、`AllUnknown` にならないこと。
- `MediaCache::plan` が `has_range_filters` を受け取り、`serve_media_fetch` が `false`、`serve_media_fill_fetch` が `OpenFillFetchStream` / `FillFetchRequest` の実効フィルタ有無を渡すこと。
  fill 経路では Session の実効 Range Filters がイベントと要求に伝播し、フィルタあり・内側削除・フィルタなしで `has_range_filters` が `true` / `false` になることをイベントのテストで確認すること。
  `FillFetchRequest` の値が plan に渡る経路もテストすること。
- `src/fetch_cache.rs` の既存 `plan` 呼び出しを更新し、`FetchPlan::Serve` の `leading_non_existent`、`EmptyRange`、`AllUnknown`、`MediaCache::plan` の doc を新しい条件に合わせること。
- 上記の各ケースで `FetchPlan::entries` の順序と Location を検証すること。既存の `plan_splits_non_existent_and_evicted_ranges` と Range Filters なしの `EmptyRange` テストの期待値を新しい境界計算に合わせること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Descending Group Order の FETCH 応答の生成。現行実装は `UnsupportedGroupOrder` で拒否しており、本 issue では扱わない。
- `first_published` の追跡方法の変更。Location が単調に publish される前提を覆す追加への対応。
- Range Filters 付き FETCH の `serve_media_fetch` の応答対応。この経路は既存どおり `REQUEST_ERROR` で拒否する。
- `serve_media_fill_fetch` の Object 通過判定への Range Filters 適用。本 issue は fill の gap の意味を plan に伝えるところまでを扱い、フィルタを通過しない Object を除外する処理は既存の制限として残す。
