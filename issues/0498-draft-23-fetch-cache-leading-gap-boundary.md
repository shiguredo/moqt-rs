# fetch_cache の先頭 Non-Existent Range の境界と出力条件を修正する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §3.2.2 (Gaps in a Fetch Stream) は、Range Filters が無い FETCH 応答で、未マークの gap が存在しない Object を表すと定める。§11.4.2 (End of Range) は、End of Non-Existent Range の Location までの区間が存在しないことを表す。§12.1 (Malformed Tracks) 条件 10 は、存在しないと記録した Object が後から届くと Malformed Track
になる。§3.2.2 はまた、End of Non-Existent Range を、存在しない区間と Unknown / Gone / timed out の区間を分ける用途以外では使うべきでない (SHOULD NOT) と定める。

`MediaCache::plan` は、要求 start が最初に publish した Object より前の場合に、End of Non-Existent Range の境界を `first_published.group_id - 1` の Group 末尾として計算する。最初に publish した Object が Group 0 にあると、境界が `{0, u64::MAX}` になり、実際には存在する最初の Object より後までを Non-Existent と宣言する。この境界を含む FETCH 応答は、後続の Object と矛盾する。

さらに、最初に publish した Object の直前の Location を使わないため、同じ Group の途中から要求が始まる場合に境界が作れない。境界を作らないまま End of Unknown Range を出すと、存在しない区間まで Unknown に含まれる。加えて、`MediaCache::plan` は Unknown 等と分割する必要がない先頭の非存在区間にも End of Non-Existent Range を付けることがあり、§3.2.2 の SHOULD NOT に反する。

## 現状

- `src/fetch_cache.rs` の `MediaCache::plan` は、`start < first_published` のときに `first_published.group_id.saturating_sub(1)` と `object_id: u64::MAX` で `leading_non_existent` を作る。
- Group 0 の最初の Object が `{0, 5}` の場合、start が `{0, 0}` なら境界が `{0, u64::MAX}` になり、`{0, 5}` 以降も Non-Existent の区間に含まれる。
- 最初の Object が Group N (N > 0) の Object 5 で、start が同じ Group N の Object 0 の場合、境界が `{N-1, u64::MAX}` となって start より前に出るため、Non-Existent の境界を出さない。同じ Group N の先頭付近の Object が evict されていて End of Unknown Range が必要な場合、その Unknown の区間が要求の Start から始まるため、存在しない区間まで Unknown として扱われる。evict
  が無ければ未マーク gap は既定どおり「存在しない」なので、この問題は起きない。
- `MediaCache::plan` の `first_published` は Object を追加したときに最小 Location を保持し、evict 後も保持する。Group 0 の Object が存在する状態で start がその前になるケースと、同じ Group の途中から要求が始まるケースをテストしていない。
- `MediaCache::plan` は `leading_unknown` の有無に関係なく `leading_non_existent` を作り、`FetchPlan::entries` は `leading_non_existent` があれば常に End of Non-Existent Range の entry を出力する。Range Filters が無い要求では、Unknown と分割しない先頭の非存在区間にこの marker を出す必要がない。
- `MediaCache::plan` の引数には、FETCH 要求に Range Filters があったかどうかの情報がない。Range Filters がある場合、未マーク gap は Unknown になる (§3.2.2) ため、非存在区間を示す marker の要否はフィルタの有無に依存する。

## 設計方針

- End of Non-Existent Range の境界には、最初に publish した Object の直前の Location を使う。`first_published.object_id > 0` なら `{first_published.group_id, first_published.object_id - 1}`、`object_id == 0` なら `{first_published.group_id - 1, u64::MAX}` とする。Group 0 の Object 0 の前には Location が存在しないため、境界を作らない。
- 境界が要求 start より前になる場合は、その先頭区間を End of Non-Existent Range で表せないので、後続の End of Unknown Range がその区間を含むかどうかを確認する。含む場合は、要求 Start を境界として Non-Existent の区間を分けるなど、§3.2.2 の gap の状態を満たす方法を採る。
- Range Filters が無い要求では、End of Non-Existent Range を出力するのは、同じ応答で End of Unknown / Gone / TimedOut Range を明示し、その区間と先頭の非存在区間を分ける必要がある場合に限る (§3.2.2 の SHOULD NOT)。Unknown 等の区間を伴わない先頭の非存在区間は、未マーク gap として扱う。
- Range Filters がある要求では、未マーク gap が Unknown になるため、先頭の非存在区間を End of Non-Existent Range で明示する。Unknown 等の区間の有無にかかわらず、最初に publish した Object の直前までの非存在区間を表す。
- `MediaCache::plan` に、要求に Range Filters があったかどうかを表す引数を追加する。`crates/moq-pub/src/pipeline/fetch.rs` の `serve_media_fetch` は、Range Filters 付きの FETCH を `REQUEST_ERROR` で拒否してから plan を呼ぶため、この経路では Range Filters なしとして渡す。fill fetch の要求と `SessionEvent::OpenFillFetchStream` は Range Filters
  の有無を運ばないため、この経路でもなしとして扱い、フィルタ情報を伝播する API の追加は別 issue とする。
- Range Filters がない場合の `FetchPlan::EmptyRange` と `AllUnknown` の既存判定を維持する。Range Filters がある場合で、要求範囲全体が `first_published` より前にあるときは、`EmptyRange` を返して marker を省略するのではなく、要求 End までの End of Non-Existent Range を出力する。これは、Range Filters ありの未マーク gap が Unknown と解釈されるためである。
- 後続の End of Unknown Range と組み合わせたとき、Non-Existent、Unknown、Object の順序が仕様の区間と一致することをテストする。

## 完了条件

- 最初に publish した Object が Group 0 の Object 5 で start が `{0, 0}` のとき、Unknown 等の区間と分割する場合、または Range Filters がある場合に、End of Non-Existent Range の境界が `{0, 4}` になり、最初の Object が Non-Existent に含まれないこと。
- 最初に publish した Object が `{0, 0}` のとき、その前に Non-Existent の境界が作られないこと。
- 最初に publish した Object が Group N の Object 5 で start が `{N, 0}` のとき、evict 済みの区間が続く場合に境界が `{N, 4}` になり、存在しない区間が Unknown に含まれないこと。
- 最初に publish した Object が Group N の Object 0 で start が `{N-1, 0}` のとき、境界が `{N-1, u64::MAX}` になること。
- Range Filters のない要求で、Unknown 等の区間と分割する必要がない先頭の非存在区間に End of Non-Existent Range を出力しないこと。
- Range Filters のある要求で、Unknown 等の区間の有無にかかわらず、先頭の非存在区間を End of Non-Existent Range で明示すること。
- Range Filters のある要求で、要求範囲全体が最初に publish した Object より前にあるとき、要求 End までの End of Non-Existent Range が出力されること。
- `MediaCache::plan` が Range Filters の有無を受け取り、呼び出し側が現在の制約に従ってその値を渡すこと。
- 上記の各ケースで `FetchPlan::entries` の順序と Location を検証すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Descending Group Order の FETCH 応答の生成。現行実装は `UnsupportedGroupOrder` で拒否しており、本 issue では扱わない。
- `first_published` の追跡方法の変更。
- moq-pub の FETCH / fill 要求で Range Filters の情報を伝播する経路と、Range Filters 付き FETCH の応答対応。本 issue は `MediaCache::plan` がフィルタの有無を受け取るところまでを扱う。
