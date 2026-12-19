# MediaCache で Descending Group Order の FETCH 応答を扱う

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Closed: 0498

## 目的

draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery) は、publisher が要求された Group Order で Group を送る MUST を定める。§9.19.8 (GROUP ORDER Parameter) は、GROUP_ORDER を Ascending (0x1) または Descending (0x2) とし、FETCH の応答順序を規定する。§3.2.2 (Gaps in a Fetch Stream) は、Descending で Start と End が異なる
Group にある場合に、最初に期待される Location を `{End Location.Group, 0}`、最後に期待される Location を `{Start Location.Group, 2^64-1}` とし、Group 間の gap の扱いを定める。これらの Location に Object が存在することは要求しない。

現行の `MediaCache::plan` は、GROUP_ORDER が Descending の FETCH を `FetchPlan::UnsupportedGroupOrder` で拒否する。`crates/moq-pub/src/pipeline/fetch.rs` の `serve_media_fetch` はこれを `REQUEST_NOT_SUPPORTED` の REQUEST_ERROR にし、fill fetch stream は reset する。MediaCache
が保持している範囲を降順で返す実装を持たず、Descending を要求する FETCH に応答できない。

## 現状

- `src/fetch_cache.rs` の `MediaCache::plan` は、GROUP_ORDER が Descending のときに `FetchPlan::UnsupportedGroupOrder` を返す。Object が無い Track では `FetchPlan::NoPublishedObjects` を先に返す。
- `src/fetch_cache.rs` の `FetchPlan::entries` は、`FetchPlan::Serve` の Object と End of Range の entry を昇順の Group / Object ID で列挙する。
- `crates/moq-pub/src/pipeline/fetch.rs` の `serve_media_fetch` は、`FetchPlan::UnsupportedGroupOrder` を `REQUEST_ERROR(REQUEST_NOT_SUPPORTED)` に写す。`serve_media_fill_fetch` は fill fetch stream に REQUEST_ERROR を送れないため、この plan を reset に写す。
- `src/fetch_cache.rs` の `FetchPlan::Serve` は、`leading_non_existent`、`leading_unknown`、`objects` だけを持ち、`entries` は先頭の gap を Object より前に置く。Descending で低い Group 側の evict gap が応答の末尾に来る場合、Group 間の gap、および `AllUnknown` の marker 位置が `{Start.Location.Group, 2^64-1}` 側になる場合を表現できない。
- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::open_fetch_response` と `MoqtClient::open_fill_fetch_response` は、`FetchStreamEncoder::new` で応答 writer を構築し、GROUP_ORDER を渡していない。`src/stream/encoder.rs` には `FetchStreamEncoder::new_with_group_order` があるが、writer の構築経路で使われていない。
- `crates/moq-pub/src/pipeline/fetch.rs` の `serve_media_fill_fetch` は、購読の GROUP_ORDER だけを参照する。`FILL_PARAMETERS` の内側の GROUP_ORDER が fill fetch stream を支配する (§9.19.8) が、`SessionEvent::OpenFillFetchStream` は fill の実効 GROUP_ORDER を運ばない。
- `tests` の `MediaCache` のテストは、Descending を `UnsupportedGroupOrder` として拒否することを固定している。
- [0498](0498-draft-23-fetch-cache-leading-gap-boundary.md) は `MediaCache::plan` の先頭 Non-Existent Range と Range Filters の有無に応じた境界を扱う。Descending の group gap を実装する場合、同じ plan と `FetchPlan::entries` の区間計算を共有する。
- draft の Descending の gap は、Start と End が異なる Group にある場合に、最初に期待される Location を `{End Location.Group, 0}`、最後に期待される Location を `{Start Location.Group, 2^64-1}` とし、Group 間の gap を複数の論理 gap に分けて表す。現行の `MediaCache::plan` はこの順序と gap を生成していない。

## 設計方針

- `MediaCache::plan` で GROUP_ORDER が Descending の場合も、`FetchPlan::Serve` を返す。Group は Group ID の降順で並べ、同じ Group 内の Object は Object ID の昇順で並べる (§3.2.1 の「Within each group, objects are sent in Object ID order」)。
- Descending の Start と End が異なる Group にある場合の最初に期待される Location、最後に期待される Location、および Group 間の gap の区切りを §3.2.2 に従って生成する。端点に Object が無い場合も、gap と End of Range marker で正しく表す。
- `FetchPlan` を、Group Order に応じた応答順の `FetchResponseEntry` (Object / End of Range) を表現できる形に拡張する。先頭、Group 間、末尾の gap と、`AllUnknown` の marker の位置を plan が決め、`entries()` はその順序をそのまま返す。Ascending の既存の entry 列は変えない。
- `EmptyRange` と `AllUnknown` の判定と marker の位置を、Group Order ごとに定義する。要求範囲全体が `first_published` より前の場合の `EmptyRange` は Ascending を前提にしているため、Descending では Start / End と最初に期待される Location の関係から、marker を出すか `EmptyRange` にするかを決める。
- `FetchPlan::UnsupportedGroupOrder` は、Descending を実装した後に不要になる。残す場合は、グループ順序以外の理由で応答できない場合に限り、`REQUEST_NOT_SUPPORTED` の対象を明確にする。
- `serve_media_fetch` は有効な Descending の FETCH を拒否しないようにする。`serve_media_fill_fetch` も Descending の plan を reset せず、同じ順序で配信する。
- `MoqtClient::open_fetch_response` と `MoqtClient::open_fill_fetch_response` を含む応答 writer の構築 API に、その応答で使う GROUP_ORDER を渡せるようにする。writer は `FetchStreamEncoder::new_with_group_order` を使い、Group を降順に移るときの Group ID delta を正しく符号化する。
- `SessionEvent::OpenFillFetchStream` または fill 要求の API に、fill の実効 GROUP_ORDER を載せる。`serve_media_fill_fetch` は購読の GROUP_ORDER ではなく、`FILL_PARAMETERS` を含めて解決した実効 GROUP_ORDER を使う。
- 0498 の Range Filters と先頭 Non-Existent Range の扱いを維持し、Ascending の既存の応答を壊さない。
- `FetchPlan::AllUnknown` や `FetchPlan::EmptyRange` など、既存の plan の分類と応答の扱いは Descending でも矛盾しないようにする。

## 完了条件

- GROUP_ORDER が Descending の FETCH で、複数 Group の Object が Group ID の降順、同じ Group 内の Object ID が昇順で返ること。
- Descending で Start と End が異なる Group にある場合に、最初に期待される Location、最後に期待される Location、Group 間の gap、端点に Object がない場合の marker が §3.2.2 に従って生成されること。
- Descending の fill fetch stream が、FETCH と同じ順序で Object と End of Range を返すこと。
- Descending の `serve_media_fetch` と `serve_media_fill_fetch` が、正しい GROUP_ORDER の writer で応答を書き、Group 降順の応答を `FetchStreamDecoder::new_with_group_order` で decode できること。
- `FILL_PARAMETERS` の内側の GROUP_ORDER が fill fetch stream の plan と writer に反映されること。
- Ascending の既存の FETCH と fill fetch の結果が変わらないこと。
- Descending の `EmptyRange`、`AllUnknown`、および要求範囲全体が `first_published` より前の場合の marker の有無が、Group Order に応じて正しく決まること。
- `MediaCache::plan` の Descending のテストと、`serve_media_fetch` / `serve_media_fill_fetch` の Descending の応答テストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Group Order の購読配信順序の変更。本 issue は FETCH と fill fetch の応答順序だけを扱う。
- Range Filters の評価と `MediaCache` のフィルタ対応。
- 0498 で扱う Ascending の先頭 Non-Existent Range の境界計算の変更。
