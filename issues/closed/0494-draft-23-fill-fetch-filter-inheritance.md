# fill fetch stream の実効フィルタと gap 判定を購読に合わせる

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19
- Deps-Closed: 0493

## 目的

draft-ietf-moq-transport-23 §3.4 (Fill Semantics) は、fill fetch stream が購読のパラメータ (subscriber priority、Range Filters、authorization を含む) を継承し、`FILL_PARAMETERS` 内のパラメータがそれを上書きすると定める。§9.19.15 (FILL PARAMETERS Parameter) も、`FILL_PARAMETERS` から省略されたパラメータは購読の値を使うと定める。§3.3.3 (Combining
  Filters) は publisher がすべてのフィルタを通過した Object だけを転送する MUST を課す。

現行実装は、fill fetch stream の送信側で Range Filters を評価せず、受信側の gap 判定でも購読の Range Filters と GROUP_ORDER を継承しない。また、publisher が fill range を SUBSCRIBE_OK / REQUEST_UPDATE_OK の最終 `LARGEST_OBJECT` より前に確定し、fill 内部の相対 `LOCATION_FILTER` を送受信で別の時点の Largest Object で解決している。本 issue は、確立する購読に対する fill
  fetch stream の実効 Range Filters、解決済み `LOCATION_FILTER`、GROUP_ORDER、fill range、gap 判定を同じスナップショットに揃える。

## 現状

- `src/session/data.rs` の `Session::send_fetch_object_with_context` は、fill fetch stream の分岐で Location の範囲と MSF_COMPRESSION の競合だけを検証し、Range Filters を評価せずに `Ok(())` を返す。通常の FETCH 応答は同じ関数で Range Filters を評価している。
- `src/session/data.rs` の `OutgoingFetchStream` と `Session::send_fill_fetch_header` は fill range だけを保持し、継承した Range Filters を保持しない。
- `src/session/track_history.rs` の `FillContext::from_parameters` は、`FILL_PARAMETERS` の中にある Range Filter 型だけを置き換え、内側で省略された他の Range Filter 型を購読から継承しない。`Session::fill_gap_context` は内側で Length 0 の削除だけを行った場合に継承したフィルタを無視し、`GROUP_ORDER` も購読の既定値ではなく既定の昇順で解決する。
- `Session::handle_peer_subscribe` は SUBSCRIBE 受信時に `maybe_open_fill_stream` を呼び、`send_subscribe_ok` が最終 `LARGEST_OBJECT` を確定する前に fill range を決める。`Session::handle_update_for_subscription` も REQUEST_UPDATE 受信時に fill を開き、`send_ok_for_subscription` が最終 `LARGEST_OBJECT` を確定する前に fill range を決める。
- `Session::fill_gap_context` は fill 内側の相対 `LOCATION_FILTER` と購読から継承した相対 `LOCATION_FILTER` を、fill fetch stream 受信時点の `Subscription::largest_location` で再解決する。購読の相対フィルタは [0493](closed/0493-draft-23-relative-location-filter-largest-object.md) で SUBSCRIBE_OK / REQUEST_UPDATE_OK
    の時点に固定された `filter_start` / `filter_end` を持つが、それが使われていない。
- `FillContext` と `fill_gap_context` は購読の値を持たず、fill fetch stream を受信した時点の `Subscription` から読む。fill を開いた後に REQUEST_UPDATE で購読フィルタが変わると、既存の fill fetch stream の gap 判定にも新しい値が使われる。
- `src/session/data.rs` の `Session::send_fill_fetch_header` は `pending_fill_ranges` の fill range だけを取り出し、送信する fill fetch stream の Range Filters を決める経路がない。
- `tests/test_session/fetch/fill.rs` の既存テストは、fill の内側フィルタの継承と検証の一部を確認するが、購読からの Object 系 Range Filters と GROUP_ORDER の継承、Object の送信側評価、最終 `LARGEST_OBJECT` に基づく fill range、既存 fill fetch stream のスナップショットを覆っていない。

## 設計方針

### 実効 Range Filters と GROUP_ORDER

- fill fetch stream の実効 Range Filters は、fill を開いた時点の購読の `Subscription::range_filters` のスナップショットを複製し、`FILL_PARAMETERS` 内の Range Filters を型ごとに上書きして求める。内側で Length 0 の型は削除、非ゼロの型は置換、内側に現れない型は購読から継承する。`apply_range_filter_update` と同じ規則を使い、送信側と受信側で同じ合成結果を使う。
- 実効 GROUP_ORDER は、`FILL_PARAMETERS` 内の GROUP_ORDER、購読の GROUP_ORDER、購読の `default_publisher_group_order`、既定値 Ascending (0x1) の順で解決する。SUBSCRIBE_OK または PUBLISH の Track Properties で `default_publisher_group_order` が確定する購読では、その値を解決後に使う。
- 購読の `default_publisher_group_order` が確定していない購読 (SUBSCRIBE_OK 到着前) の fill fetch stream は、[0524](0524-draft-23-fill-before-subscribe-ok.md) の範囲とする。
- SUBSCRIBE の `INCLUDE_PROPERTIES=0` で Track Properties を空化した購読では、publisher の Track Properties にある既定 GROUP_ORDER を subscriber が受け取れない。明示的な GROUP_ORDER が購読にも FILL 内側にもなく既定値も分からない場合、送信側と受信側で同じ GROUP_ORDER を決められないため、subscriber は暗黙 gap 判定を無効にして誤った不存在記録を避ける。送信側は自身の既定 publisher group order で fill
    fetch stream を開き、イベントに実効 GROUP_ORDER を載せる。
- 実効 Range Filters と GROUP_ORDER は fill fetch stream を開く時点のスナップショットとして保持し、後続の REQUEST_UPDATE や通知で購読の値が変わっても既存の fill fetch stream の判定に使う値を変えない。

### 解決済み LOCATION_FILTER と fill range

- fill range を決める `LOCATION_FILTER` は、内側に明示された相対フィルタなら、そのメッセージを最終的に確定する `LARGEST_OBJECT` (SUBSCRIBE_OK / PUBLISH / REQUEST_UPDATE_OK) を基準に Fetch の規則で 1 度だけ解決し、解決済み Location を保持する。内側が省略なら購読から継承し、[0493](closed/0493-draft-23-relative-location-filter-largest-object.md) が SUBSCRIBE_OK
    / PUBLISH / REQUEST_UPDATE_OK で確定した `filter_start` / `filter_end` をそのまま使う。内側が Location Filter Type 0x00 (None) なら track 全体を対象にする。
- fill range は、上記の解決済み Start / End と最終 `LARGEST_OBJECT` から計算し、Largest Object を超えないようクランプする。内側の相対フィルタを後から別の `LARGEST_OBJECT` で再解決しない。
- publisher は、SUBSCRIBE / REQUEST_UPDATE を受信した時点では fill fetch stream を開かず、対応する SUBSCRIBE_OK / REQUEST_UPDATE_OK を送る時点で、最終 `LARGEST_OBJECT` と確定した購読状態から fill range と実効フィルタを計算して開く。保留中の SUBSCRIBE 要求の状態として FILL_PARAMETERS を OK 送信まで保持し、REQUEST_UPDATE の内側 FILL_PARAMETERS は REQUEST_UPDATE の
    Request ID とともに未応答グループへ保持し、そのグループを適用する OK を送る時点で開く。
- publisher は PUBLISH を送る時点で最終 `LARGEST_OBJECT` が確定しているため、従来どおり PUBLISH 送信時に fill fetch stream を開く。このときも上記の実効フィルタと解決済み Location を使う。
- subscriber は、SUBSCRIBE の場合は SUBSCRIBE_OK を受け取って最終 `LARGEST_OBJECT` と Track Properties を適用した後に、REQUEST_UPDATE の場合は対応する REQUEST_UPDATE_OK を受け取って購読状態を更新した後に、fill fetch stream のスナップショットを確定する。PUBLISH の場合は PUBLISH の `LARGEST_OBJECT` で確定する。
- publisher は、SUBSCRIBE_OK / REQUEST_UPDATE_OK の `SendOnStream` イベントを先に積み、その後に `OpenFillFetchStream` を積む。publisher 自身が OK より先に fill を開く順序を作らない。ワイヤ上で peer が OK より先に fill を受け取る場合は [0524](0524-draft-23-fill-before-subscribe-ok.md) の範囲とする。
- `LARGEST_OBJECT` が省略された場合は Largest Object なしとして解決し、既存の `largest_location` を fill の基準に流用しない。SUBSCRIBE_OK / REQUEST_UPDATE_OK の `LARGEST_OBJECT` が最終値であり、アプリ指定値と Track 最大の max を含む。

### 送信側の評価と受信側の gap 判定

- `OutgoingFetchStream` に fill fetch stream の実効 Range Filters のスナップショットを保持し、`send_fill_fetch_header` が fill range と実効 Range Filters を対応する stream へ設定する。publisher の `send_fetch_object_with_context` は fill fetch stream でも通常の FETCH と同じ `range_filters_pass` を評価し、通過しない Object を
    `LocalFilterMismatch` で拒否する。Subgroup ID、Publisher Priority、Object Properties を fill stream の文脈へ渡す。
- `FillContext` は、実効 Range Filters、解決済み Location Filter の Start / End、GROUP_ORDER を保持する。`fill_gap_context` は現在の `Subscription` を参照せず、このスナップショットから gap 文脈を作る。Range Filters がある場合は暗黙 gap を不存在として記録せず、GROUP_ORDER と Start / End はスナップショットの値を使う。
- `FillContext` は fill fetch stream の header 受理時に消費し、fill range の判定と Object の gap 記録を同じスナップショットで行う。スナップショットが確定する前に fill fetch stream の header が届いた場合の受理・保留は本 issue では変更せず、既存挙動を維持する。[0524](0524-draft-23-fill-before-subscribe-ok.md) で扱う。
- `SessionEvent::OpenFillFetchStream` に実効 GROUP_ORDER を載せ、アプリが fill fetch stream の並び順に使えるようにする。送信順序そのものの制御は [0522](0522-draft-23-fetch-cache-descending-group-order.md) で扱う。
- 送信側と受信側は同じ実効フィルタ合成と Location 解決の関数を使い、両方向の判定が一致することをテストする。
- subscriber のローカル購読で REQUEST_UPDATE の外側 Range Filters を変更する処理は [0500](0500-draft-23-subscriber-request-update-range-filters.md) の完了後に、PUBLISH 起点の初期購読パラメータは [0502](0502-draft-23-publish-initial-subscription-parameters.md) の完了後に、この実効フィルタ計算へ乗る。本 issue は現行の
    `Subscription::range_filters` を入力として計算し、両 issue の実装と競合しない。

## 完了条件

- SUBSCRIBE に Range Filters があり、`FILL_PARAMETERS` で一部だけ上書きまたは削除した場合に、fill fetch stream の送信側が継承した実効 Range Filters を評価し、通過しない Object を `LocalFilterMismatch` で拒否すること。通過する Object は拒否しないこと。
- fill fetch stream の受信側で、内側に現れない Range Filters と GROUP_ORDER が購読から継承されること。内側で Length 0 を指定した型だけが削除され、他の型は維持されること。
- GROUP_ORDER が購読と `FILL_PARAMETERS` のどちらにもない場合に、SUBSCRIBE_OK または PUBLISH の Track Properties の既定 publisher group order を使うこと。内側の GROUP_ORDER が購読より優先されること。
- SUBSCRIBE の最終 `LARGEST_OBJECT` が SUBSCRIBE_OK 送信までに進む、またはアプリ指定値で大きくなる場合に、publisher の fill range と subscriber の gap 文脈が同じ最終値で一致すること。REQUEST_UPDATE でも要求受信後から REQUEST_UPDATE_OK 送信までに `LARGEST_OBJECT` が変わる場合に、fill range と gap 文脈が OK の最終値で一致すること。
- `FILL_PARAMETERS` 内の相対 `LOCATION_FILTER` が、SUBSCRIBE_OK / PUBLISH / REQUEST_UPDATE_OK の最終 `LARGEST_OBJECT` で 1 度だけ解決されること。内側で省略した場合は購読の解決済み `filter_start` / `filter_end` をそのまま使い、後の `LARGEST_OBJECT` 更新で再解決しないこと。PUBLISH 起点では 0493 が PUBLISH の `LARGEST_OBJECT` で確定した `filter_start`
    / `filter_end` を使うこと。
- publisher の送信側で、fill を開いた後に REQUEST_UPDATE で購読の Range Filters が変わっても、既存の fill fetch stream の Object 評価が fill を開いた時点のスナップショットを維持すること。subscriber 側の既存 fill fetch stream の gap 判定は、fill を開いた時点で確定した `FillContext` だけを参照し、後続の `Subscription` 変更で値が変わらないこと。受信側の gap テストで実効 Range Filters と
    GROUP_ORDER の継承を確認すること。
- fill の作成が SUBSCRIBE_OK / REQUEST_UPDATE_OK の最終 `LARGEST_OBJECT` 確定後に行われ、SUBSCRIBE / REQUEST_UPDATE 受信時に古い Largest Object で fill が開かれないこと。
- publisher が SUBSCRIBE_OK / REQUEST_UPDATE_OK を送る場合に、OK の `SendOnStream` イベントの後に `OpenFillFetchStream` が積まれること。
- `INCLUDE_PROPERTIES=0` で既定 GROUP_ORDER が購読者に届かない購読で、subscriber が暗黙 gap を不存在として記録しないこと。送信側の `OpenFillFetchStream` には publisher の実効 GROUP_ORDER が載ること。
- 複数の REQUEST_UPDATE を未応答のまま送信し、REQUEST_UPDATE_OK の送信順と subscriber の fill 文脈の対応が取り違えられないこと。REQUEST_UPDATE_OK 後に subscriber の fill gap 判定が確定すること。
- 上記の送信側、受信側、OK と fill 開設のイベント順序のテストがあること。`tests/test_session/fetch/fill.rs` の既存テストを新しい fill 開設時点とスナップショットに合わせて更新し、`tests/test_session/subscription/largest_location.rs` と `publish_state_notify.rs` の相対フィルタのテストと矛盾しないこと。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_OK / REQUEST_UPDATE_OK 到着前に届いた fill fetch stream の受理・保留・再評価。 [0524](0524-draft-23-fill-before-subscribe-ok.md) で扱う。
- PUBLISH 起点の購読の初期 Range Filters を SUBSCRIBE_TRACKS から引き継ぐ処理。 [0502](0502-draft-23-publish-initial-subscription-parameters.md) で扱う。
- PUBLISH を受信する前に PUBLISH 起因の fill fetch stream が届くケース。PUBLISH の受信後に確定する fill 文脈は本 issue の対象外である。
- publisher が送る REQUEST_UPDATE に FILL_PARAMETERS を載せる経路。§3.4.1 で fill fetch stream を開くのは受信した SUBSCRIBE / REQUEST_UPDATE を処理する publisher と PUBLISH を送る publisher であり、publisher 自身が送る REQUEST_UPDATE では fill を開かない。既存 API の受理可否は変更しない。
- SUBSCRIBE_TRACKS の INCLUDE_PROPERTIES=0 で Track Properties が空化された PUBLISH 起点購読の GROUP_ORDER 継承と gap 判定。0502 は INCLUDE_PROPERTIES の扱いを範囲外としているため、別 issue とする。本 issue の INCLUDE_PROPERTIES=0 の規則は SUBSCRIBE 起点の購読に限る。
- subscriber が送信した REQUEST_UPDATE の外側 Range Filters をローカル購読へ反映する処理。 [0500](0500-draft-23-subscriber-request-update-range-filters.md) で扱う。本 issue は REQUEST_UPDATE が外側 Range Filters を変更しない場合を対象にする。
- fill fetch stream の送信順序へ実効 GROUP_ORDER を反映する処理。 [0522](0522-draft-23-fetch-cache-descending-group-order.md) で扱う。本 issue は GROUP_ORDER の解決と受信側 gap 判定を対象にする。
- subscriber priority と authorization の継承。既存の扱いを変更しない。
- 実効 Range Filters の総数に対する `MAX_FILTER_RANGES` の再検証。内側 FILL_PARAMETERS と購読の既存検証を維持する。
- 通常の FETCH 応答の Range Filters の実装。既存の実装を維持する。
- fill fetch stream の再接続や再送。
