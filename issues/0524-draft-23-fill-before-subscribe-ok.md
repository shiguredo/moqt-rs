# SUBSCRIBE_OK / REQUEST_UPDATE_OK 到着前の fill fetch stream を保留して受理する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Closed: 0494

## 目的

draft-ietf-moq-transport-23 §3.4 (Fill Semantics) は、購読者が Largest Object を SUBSCRIBE_OK / PUBLISH / REQUEST_UPDATE_OK の `LARGEST_OBJECT` から知ると定める。publisher は FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE を処理したとき、または FILL_PARAMETERS 付き PUBLISH を送るときに fill fetch stream
  を開く。SUBSCRIBE_OK / REQUEST_UPDATE_OK と fill fetch stream の到着順は保証されないため、購読者が Largest Object と既定 GROUP_ORDER を知る前に fill fetch stream を受信することがある。

0494 で publisher は SUBSCRIBE_OK / REQUEST_UPDATE_OK を送った後に fill fetch stream を開くが、ワイヤ上の到着順は保証されず、受信者には OK より先に fill fetch stream が届き得る。現行実装は、SUBSCRIBE が Pending のまま fill fetch stream を受理し、Largest Object が未確定の `fill_gap_context` を既定値で置き換えて gap 判定を開始する。さらに `recv_fetch_header` は
  fill fetch stream の header 受理時に `fill_contexts` を削除するため、後から SUBSCRIBE_OK / REQUEST_UPDATE_OK が届いても gap 文脈を再評価できない。本 issue は、Largest Object
  と既定 GROUP_ORDER が確定するまで fill fetch stream の受理または gap 判定を保留し、確定後に正しい文脈で処理するための順序規則を扱う。

## 現状

- `src/session/data.rs` の `Session::recv_fetch_header` は、SUBSCRIBE が Pending でも fill fetch stream を受理する。`fill_gap_context` は Largest Object が未確定の間 `None` を返し、呼び出し側が `unwrap_or_default()` で既定の gap 文脈 (`has_range_filters: true`, `start: None`, `group_order: 1`) を作る。
- 同じ `recv_fetch_header` は fill fetch stream の `fill_contexts` を header 受理時に削除する。後から SUBSCRIBE_OK / REQUEST_UPDATE_OK が届いても、fill range と実効フィルタの文脈は復元されない。
- `Session::apply_fetch_entry` は fill fetch stream に `Fetch` 状態がないため、header 時に作った既定の gap 文脈をそのまま使い続ける。SUBSCRIBE_OK 到着前に受信した fill entry 間の暗黙 gap を後から再評価する材料を保持していない。
- SUBSCRIBE_OK は Largest Object に加えて `DEFAULT_PUBLISHER_GROUP_ORDER` を含む Track Properties を運ぶ。この値も SUBSCRIBE_OK 到着前は未確定であり、fill の既定 GROUP_ORDER の解決に必要になる。
- `crates/tokio-moq/src/moqt_client.rs` の pending fill header は、PUBLISH 受理後にしか再通知されない。SUBSCRIBE_OK / REQUEST_UPDATE_OK の受理を契機に保留した fill header を再通知する経路がない。

## 設計方針

- SUBSCRIBE_OK / REQUEST_UPDATE_OK の適用が完了し、Largest Object と既定 GROUP_ORDER が確定するまでは、対応する fill fetch stream を既定の gap 文脈で受理しない。
- 受理を保留する方法は、Session が呼び出し側に「fill 文脈の確定待ちで受理できない」ことを返して header を保持させ、SUBSCRIBE_OK / REQUEST_UPDATE_OK の受理後に再通知する方法を基本とする。既存の `FetchHeaderAcceptance::RequestNotRegistered` を再利用する場合、要求は登録済みだが Largest Object と既定 GROUP_ORDER の文脈が未確定であることを意味するよう doc を更新するか、専用の受理状態を追加する。REQUEST_UPDATE
    起因の fill は REQUEST_UPDATE の Request ID をキーにし、対応する REQUEST_UPDATE_OK の適用後に再通知する。
- Session 側で header を受理済みにする場合は、Largest Object と既定 GROUP_ORDER が確定するまで fill entry の gap 判定を保留し、確定後に受信済み entry を順序どおり再評価する。既定の gap 文脈で一度処理した entry を後から補正する設計にはしない。
- 保留中の fill fetch stream の FIN は正常完了として扱い、保留した header、受信済み entry、最終的な fill 完了状態を SUBSCRIBE_OK / REQUEST_UPDATE_OK の到着まで保持する。SUBSCRIBE_OK / REQUEST_UPDATE_OK が届いた時点で、保留した fill の Object と gap を正しい文脈で処理する。
- 破棄対象は REQUEST_ERROR、キャンセル、RESET に限定する。セッションを閉じずに遅延 fill として吸収する既存の終端規則と整合させる。
- 保留の上限と期限は、既存の `crates/tokio-moq/src/moqt_client.rs` の pending fill header の上限・期限に合わせる。再通知の契機は SUBSCRIBE_OK と REQUEST_UPDATE_OK の両方とする。REQUEST_UPDATE_OK には Request ID がない (§9.5) ため、送信した REQUEST_UPDATE の Request ID を送信順の FIFO キューで保持し、REQUEST_UPDATE_OK の受信時に先頭から取り出して対応付ける。対応付けた
    Request ID の fill header を保留解除し、その後に OK の `LARGEST_OBJECT` を使って文脈を確定する。
- 0494 で確定する実効 Range Filters、LOCATION_FILTER の解決値、GROUP_ORDER のスナップショットを、保留解除後にそのまま使う。fill range は SUBSCRIBE_OK / REQUEST_UPDATE_OK の最終 `LARGEST_OBJECT` を超えない。
- 0494 の範囲外である pre-OK の処理を本 issue が担う。0494 の実装後に、0494 が導入する fill 文脈の確定処理を再利用する。

## 完了条件

- SUBSCRIBE_OK 到着前に fill fetch stream を受信しても、SUBSCRIBE_OK の LARGEST_OBJECT と既定 GROUP_ORDER が確定した後に gap 判定が行われること。既定の gap 文脈で先に処理されないこと。
- FIN が SUBSCRIBE_OK / REQUEST_UPDATE_OK より先に届き、Object と gap を含む fill が正常完了している場合に、OK 到着後に fill の Object と gap が正しく処理されること。FIN を理由に header や文脈を破棄しないこと。SUBSCRIBE_OK と REQUEST_UPDATE_OK の両方をテストすること。
- REQUEST_UPDATE_OK 到着前に REQUEST_UPDATE 起因の fill fetch stream を受信しても、対応する REQUEST_UPDATE_OK の LARGEST_OBJECT で gap 判定が行われること。同じ subscription に二つ以上の REQUEST_UPDATE を送り、OK を送信順の FIFO キューで先頭に対応付けて、別の REQUEST_UPDATE の OK と取り違えないこと。
- 既定 GROUP_ORDER が Descending の Track で、GROUP_ORDER と FILL 内側 GROUP_ORDER が省略された fill fetch stream が、SUBSCRIBE_OK 到着前に届くケースをテストすること。
- 保留中に fill entry が届いた場合の順序、SUBSCRIBE_OK 到着後の再評価、REQUEST_ERROR / キャンセル / RESET での破棄をテストすること。
- 保留の上限超過と期限超過で、既存の pending fill header と同じ扱いになること。
- 0494 の実効フィルタと fill range のテストと矛盾しないこと。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- fill fetch stream の実効 Range Filters、LOCATION_FILTER の解決、GROUP_ORDER のスナップショット (0494 で扱う)。
- PUBLISH を受信する前に PUBLISH 起点の fill fetch stream が届く場合の扱い。
- fill fetch stream の再接続や再送。
