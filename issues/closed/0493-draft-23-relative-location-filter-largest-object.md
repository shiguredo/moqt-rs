# 相対 LOCATION_FILTER を、それを確定するメッセージの LARGEST_OBJECT で解決する

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter) の Table 6 は、Location Filter Type 0x01 (Relative Start) の start を `{Largest Object.Group + 1 - StartGroup, 0}`、0x05 (Next Object) の start を Next Object と定める。§3.1.4 (Largest Object) の Largest Object は publisher
がそのメッセージを処理する時点で把握している最大の Location を持つ Object である。§3.3.1 (Location Filters) は、フィルタを処理時点の Largest Object で解決する。

相対フィルタは、そのフィルタを確定するメッセージに載る `LARGEST_OBJECT` で両端点が同じ値に解決しなければならない。SUBSCRIBE では SUBSCRIBE_OK、PUBLISH では PUBLISH、REQUEST_UPDATE では publisher が REQUEST_UPDATE を処理して送る REQUEST_UPDATE_OK、PUBLISH_STATE_NOTIFY では通知の `LARGEST_OBJECT` が基準になる。後から Largest Object だけが更新されても、既に解決したフィルタの範囲を動かしてはならない。

本 issue は、相対 LOCATION_FILTER を扱う subscription 経路のうち、Largest Object の基準を publisher 視点で一意に定められる経路を扱う。現行実装は、SUBSCRIBE の初期フィルタを publisher と subscriber で異なる時点・値で解決し、REQUEST_UPDATE の送信側は送信直後に `largest_received_location` で解決し、REQUEST_UPDATE_OK や PUBLISH_STATE_NOTIFY の `LARGEST_OBJECT`
をフィルタ解決に使っていない。`LARGEST_OBJECT` が省略された場合の解決もメッセージごとに統一されていない。

## 現状

- `Session::send_subscribe` は相対 Location Filter を `resolve_location_filter(..., None, ...)` で解決する。subscriber 側の初期フィルタは SUBSCRIBE_OK 受信後も再解決されない。
- `Session::handle_peer_subscribe` は publisher 側で SUBSCRIBE の受信時に `publisher_track_largest` を使って初期フィルタを解決する。一方 `Session::send_subscribe_ok` は応答送信時に改めて Track の Largest Object を計算して `LARGEST_OBJECT` を注入するが、その値でフィルタを再解決しない。SUBSCRIBE 受信から SUBSCRIBE_OK 送信までの間に Largest Object
  が進むと、publisher のフィルタと SUBSCRIBE_OK の `LARGEST_OBJECT` が一致しない。
- `Session::send_publish` は `publisher_track_largest` の値をパラメータへ注入した後、`resolve_location_filter` に `None` を渡して相対フィルタを解決する。`Session::handle_peer_publish` は `resolve_location_filter` に `None` を渡し、その後に PUBLISH の `LARGEST_OBJECT` を `Subscription::largest_location` へ保存する。
- `Session::send_update_for_subscription` は送信直後に `largest_received_location` で相対フィルタを解決し、`Subscription::filter` / `filter_start` / `filter_end` を更新する。送信した REQUEST_UPDATE と REQUEST_UPDATE_OK の対応を保持する構造はなく、`outgoing_request_updates` は件数のみを持つ。REQUEST_UPDATE_OK には Request ID がなく、応答は送信順に対応する。
- `Session::handle_ok_for_subscription` は REQUEST_UPDATE_OK の `LARGEST_OBJECT` を `largest_location` に保存するだけで、フィルタを再解決しない。`Session::send_ok_for_subscription` は受信した要求のフィルタを `largest_received_location` で解決した後に、別途計算した `LARGEST_OBJECT` をパラメータへ注入する。両者が同じ値になる保証がない。
- `Session::send_publish_state_notify` は `largest_received_location` でフィルタを解決した後に、別途計算した `track_largest` を注入する。`Session::handle_peer_publish_state_notify` は通知のフィルタを `largest_received_location` で解決し、`LARGEST_OBJECT` は存在する場合だけ保存する。
- `Session::send_ok_for_subscription` は Pending(Publisher) の PUBLISH_OK と Established の REQUEST_UPDATE_OK を共有し、Established の経路でフィルタを再解決する。`Session::handle_ok_for_subscription` は同じ REQUEST_UPDATE_OK で `largest_location` を保存するが、保存するのは自側が subscriber
  の場合だけである。`send_ok_for_subscription` はフィルタを変更しない REQUEST_UPDATE_OK でも `filter_start` / `filter_end` を再解決する。
- `src/session/subscription/recv.rs` の `handle_update_for_subscription` は、FILL_PARAMETERS を含まない通常の REQUEST_UPDATE を 1 つの `PendingUpdateGroup` に累積する。LOCATION_FILTER は合体の境界になっていない。`tests/test_session/subscription/request_update.rs` の `multiple_request_updates_are_coalesced` は 3 通の
  REQUEST_UPDATE に対して `send_request_ok` を 1 回しか呼んでいない。
- `src/session/types.rs` の `Subscription::filter` は未解決の `LocationFilter` を保持し、`filter_start` / `filter_end` は解決済みの値を保持する。両者は購読側の受信 Object の帰属判定にも使われる。
- `tests/test_session/subscription/largest_location.rs` の `subscribe_establishment_resolves_relative_filter_with_publisher_largest` は publisher が SUBSCRIBE 受信時点で解決する現行挙動を固定している。`tests/test_session/subscription/request_update.rs` の
  `request_update_relative_filter_resolves_with_current_largest` は subscriber が REQUEST_UPDATE 送信直後に `largest_received_location` で解決する現行挙動を固定している。`request_update.rs` の `send_request_update_applies_valid_location_filter` と
  `send_request_update_no_filter_location_filter_removes_filter` は送信直後の `filter` 更新を固定している。
- [0383](closed/0383-moqt-draft-23-fetch-relative-location-filter.md) は FETCH の相対 Location Filter を INVALID_RANGE で拒否する方針を扱った。本 issue は subscription 経路の相対フィルタ解決を扱う。

## 設計方針

### 対象と解決基準

- 対象は、SUBSCRIBE の初期フィルタ、PUBLISH のフィルタ、subscriber が送る REQUEST_UPDATE のフィルタ、PUBLISH_STATE_NOTIFY のフィルタである。これらの経路では、Largest Object の基準を publisher 視点に統一する。PUBLISH 起点で publisher が送る REQUEST_UPDATE の LOCATION_FILTER 更新は、publisher 視点の Largest Object を要求メッセージで伝える手段がなく、subscriber 受信者の
  Largest Object を基準にすると §3.1.4 の publisher 視点と一致しないため、本 issue の対象外とする (範囲外を参照)。
- 送信側と受信側は、相対フィルタを確定するメッセージに載る **最終的な `LARGEST_OBJECT`** を同じ基準に使う。送信 API がアプリ指定値と観測値の max を取る場合を含め、wire に載る最終値で解決する。省略された場合は Largest Object なしとして解決し、別の購読や `largest_received_location` にフォールバックしない (§9.19.17 (LARGEST OBJECT Parameter))。
- SUBSCRIBE の初期フィルタは、publisher も subscriber も SUBSCRIBE_OK の `LARGEST_OBJECT` を基準にする。publisher は `handle_peer_subscribe` でフィルタを確定せず、`send_subscribe_ok` で最終 `LARGEST_OBJECT` を計算してパラメータへ注入し、その値で `filter_start` / `filter_end` を解決してから応答を積む。subscriber は `send_subscribe`
  で解決せず、`handle_peer_subscribe_ok` で OK の `LARGEST_OBJECT` を使って解決する。SUBSCRIBE_OK が `LARGEST_OBJECT` を運ばなければ Largest Object なしで解決する (Next Object は `{0, 0}`)。
- PUBLISH では、送信側は `send_publish` で最終 `LARGEST_OBJECT` (アプリ指定値と Track 最大の max、および自動補完を含む) を確定してからフィルタを解決し、同じ値をパラメータへ載せる。受信側は `handle_peer_publish` で `LARGEST_OBJECT` を先に読み、その値 (省略時はなし) で解決する。
- subscriber が送る REQUEST_UPDATE では、受信者である publisher が、要求を処理して REQUEST_UPDATE_OK を送る時点の自身の Largest Object を最終 `LARGEST_OBJECT` として応答に載せ、同じ値で受信した相対フィルタを解決する。送信者である subscriber は要求送信時にフィルタを確定せず、REQUEST_UPDATE_OK の `LARGEST_OBJECT` で、その要求が設定・変更したフィルタを解決する。REQUEST_UPDATE_OK が
  `LARGEST_OBJECT` を運ばなければ Largest Object なしで解決する。
- PUBLISH_STATE_NOTIFY では、送信側は最終 `LARGEST_OBJECT` を確定してから、`LOCATION_FILTER` を含む場合はその値でフィルタを解決して同じ値を通知に載せる。受信側は `LOCATION_FILTER` を含む通知のフィルタを、通知の `LARGEST_OBJECT` (省略時はなし) で解決する。`LOCATION_FILTER` を含まない通知では、`LARGEST_OBJECT` を保存するだけにして既存の解決値 (`filter_start` / `filter_end`) を変更しない。
- `LOCATION_FILTER` を含まない REQUEST_UPDATE_OK でも、フィルタは再解決しない。既存の `filter_start` / `filter_end` を維持し、`LARGEST_OBJECT` の保存だけを行う。更新に `LOCATION_FILTER` が含まれる場合の `Removed` はフィルタ削除、`Set` は新しいフィルタの解決を意味する。
- `LARGEST_OBJECT` の省略は §9.19.17 に従い、その送信端点が Track で Object を publish も受信もしていないことを意味する。SUBSCRIBE_OK、PUBLISH、REQUEST_UPDATE_OK、PUBLISH_STATE_NOTIFY のすべてで、省略時は Largest Object なしの解決を使い、既存の `largest_location` を相対フィルタの基準に流用しない。`largest_location` の既存値を保持する現行挙動
  (`request_ok_without_largest_object_leaves_largest_location`) は維持する。

### 状態と対応付け

- `Subscription::filter` は未解決の `LocationFilter` を保持し、`filter_start` / `filter_end` は解決済みの値を保持する。SUBSCRIBE の初期フィルタは、SUBSCRIBE_OK を受信するまで `filter_start` / `filter_end` を確定しない。publisher 側も SUBSCRIBE_OK を送るまで確定しない。
- subscriber が送信して REQUEST_UPDATE_OK を待っているフィルタ更新を、送信順に保持する `Subscription` の順序付きキューに積む。各 REQUEST_UPDATE の送信時に `LocationFilterUpdate` (`Unchanged` / `Removed` / `Set(LocationFilter)`) を 1 件積み、REQUEST_UPDATE_OK の受信時に先頭から 1 件取り出して適用する。キューは REQUEST_ERROR の受信、request
  の終端、cancel、または購読の破棄で解放する。`outgoing_request_updates` のクレジット会計とは別物とする。
- subscriber は、`LOCATION_FILTER` を含む REQUEST_UPDATE を、未応答の REQUEST_UPDATE が 1 件もない状態でのみ送信できる。この更新が未応答の間は、次の REQUEST_UPDATE を送信できない。条件を満たさない送信要求はローカル API の誤用としてエラーを返す。これは受信側が処理を合体する権利 (§9.5) を行使しても、未応答の LOCATION_FILTER 更新が常に 1 件だけになるようにし、REQUEST_UPDATE_OK の `LARGEST_OBJECT`
  がその更新に対応することを保証するためである。通常の REQUEST_UPDATE (LOCATION_FILTER なし) は複数未応答のままとできる。
- `send_update_for_subscription` の subscriber 経路は、送信時点では `filter` / `filter_start` / `filter_end` を更新せず、要求されたフィルタ更新を上記キューへ積む。`handle_ok_for_subscription` の Established 経路は、OK の `LARGEST_OBJECT` とともにキューの先頭を適用し、`Set` ならその値で解決、`Removed` なら削除、`Unchanged` なら既存値を維持する。publisher 経路は範囲外のため既存挙動を維持する。
- 受信者 (publisher) が受信した REQUEST_UPDATE のフィルタは、既存の `pending_update_params` に生の `MessageParameters` として保持されているものを、`send_ok_for_subscription` が Established の REQUEST_UPDATE_OK を積む時点で、その応答に載せる最終 `LARGEST_OBJECT` とともに適用する。`PendingUpdateGroup` に Largest Object のスナップショットを追加しない。`PendingUpdateGroup`
  内のフィルタ更新は `Set`、`Removed`、`Unchanged` を区別し、`Unchanged` なら既存の `filter_start` / `filter_end` を維持する。受信者が subscriber となる publisher 発 REQUEST_UPDATE のフィルタは範囲外であり、既存挙動を維持する。
- 受信者が publisher の場合、LOCATION_FILTER を含む REQUEST_UPDATE を `PendingUpdateGroup` の合体境界にする。FILL_PARAMETERS と同様に、その更新の前後でグループを分割し、他の REQUEST_UPDATE と合体しない。通常の更新 (LOCATION_FILTER なし) の合体は維持する。これにより、フィルタ更新の適用が他の更新の合体結果に混ざらない。受信者が subscriber の publisher 発 REQUEST_UPDATE は範囲外であり、既存挙動を維持する。
- §9.5 は、REQUEST_UPDATE の受信者が処理を合体しても、成功した各更新に REQUEST_UPDATE_OK を返す MUST を定める。送信側のキューは 1 更新につき 1 通の OK を前提にする。`multiple_request_updates_are_coalesced` など、複数更新に対して 1 通の OK しか返していない既存テストは、更新数分の OK を返す形に更新する。
- 合体されたグループは、含まれる REQUEST_UPDATE の数を保持する。受信側は最初の OK で累積パラメータを 1 回だけ適用し、残りの OK では再適用しない。グループは含まれる更新数分の OK を返し終えた時点でキューから取り除く。これにより、合体グループの後のグループが前のグループの OK で早く適用されることを防ぎ、1 更新 1 OK とグループ適用の対応を保つ。一部の OK を処理して適用済みになったグループに後続の REQUEST_UPDATE が到着した場合は、そのグループと合体せず新しいグループを開始する。
- `send_ok_for_subscription` の Established REQUEST_UPDATE_OK 経路と `send_subscribe_ok` は、アプリ指定の `LARGEST_OBJECT` と Track 最大の max を取った最終パラメータを先に確定し、その値をパラメータへ注入してから、受信したフィルタの解決と `filter_start` / `filter_end` の更新に同じ値を使う。`send_publish_state_notify` も同様に、最終 `LARGEST_OBJECT`
  を確定してからフィルタを解決し、同じ値を注入する。`send_ok_for_subscription` の Pending(Publisher) の PUBLISH_OK 経路では、LARGEST_OBJECT の注入とフィルタ解決を行わない。
- `handle_ok_for_subscription` の Established 経路は、subscriber が送信した REQUEST_UPDATE の OK で送信キューを適用し、自側が subscriber の場合だけ OK の `LARGEST_OBJECT` を `largest_location` に保存する。publisher initiator が OK を受け取る経路 (PUBLISH 起点で publisher が送った REQUEST_UPDATE) は範囲外であり、既存挙動を維持して `largest_location`
  にもフィルタ解決にも OK の `LARGEST_OBJECT` を使わない。OK の `LARGEST_OBJECT` がないときは既存の `largest_location` を保持する。
- `send_ok_for_subscription` の Established 経路は、受信した REQUEST_UPDATE に `LOCATION_FILTER` が含まれない場合、フィルタを再解決しない。`handle_ok_for_subscription` も `LOCATION_FILTER` を含まない OK でフィルタを再解決しない。
- SUBSCRIBE の初期フィルタを SUBSCRIBE_OK 到着前に使う必要はない。REQUEST_UPDATE の送信側は、OK 到着までは直前までの `filter` / `filter_start` / `filter_end` を維持する。
- 同一 Track の複数 subscription がある場合でも、LARGEST_OBJECT は Track 全体の値として送信側が応答に載せた最終値を使う。subscription ごとの `largest_received_location` を publisher の Track 最大として流用しない。
- `handle_peer_subscribe_ok`、`handle_peer_publish`、`handle_ok_for_subscription`、`handle_peer_publish_state_notify` の受信側は、同じメッセージの `LARGEST_OBJECT` を読み取ってからフィルタを解決し、フィルタ解決に既存の `largest_location` / `largest_received_location` をフォールバックしない。
- SUBSCRIBE_TRACKS の `LOCATION_FILTER` を結果の PUBLISH へ引き継ぐ処理は [0502](0502-draft-23-publish-initial-subscription-parameters.md) の範囲とし、本 issue は引き継がれた PUBLISH が本 issue の PUBLISH 解決に従うことを前提にする。`FILL_PARAMETERS` 内の相対フィルタは [0494](0494-draft-23-fill-fetch-filter-inheritance.md) に委ね、本 issue の対象外とする。

## 完了条件

- SUBSCRIBE の送信側と受信側で、相対 Location Filter が SUBSCRIBE_OK の `LARGEST_OBJECT` (省略時はなし) で同じ値に解決されること。publisher の Largest Object が SUBSCRIBE 受信から SUBSCRIBE_OK 送信までに進むケースと、SUBSCRIBE_OK が `LARGEST_OBJECT` を運ばないケースをテストすること。
- PUBLISH の送信側と受信側で、最終 `LARGEST_OBJECT` (アプリ指定値と Track 最大の max を含む) を使って同じ値に解決されること。`LARGEST_OBJECT` を運ばない PUBLISH では Largest Object なしで解決すること。
- subscriber が送る REQUEST_UPDATE の送信側は、要求送信時にフィルタを確定せず、REQUEST_UPDATE_OK の `LARGEST_OBJECT` で確定すること。REQUEST_UPDATE_OK が `LARGEST_OBJECT` を運ばない場合は Largest Object なしで解決すること。REQUEST_UPDATE を受信した publisher は、応答に載せる最終 `LARGEST_OBJECT` と同じ値でフィルタを適用すること。
- subscriber が送る REQUEST_UPDATE のうち `LOCATION_FILTER` を含むものは、未応答の REQUEST_UPDATE がない状態でだけ送信でき、その更新が未応答の間は次の REQUEST_UPDATE を送信できないこと。条件外では送信 API がエラーを返し、状態を変更しないこと。これにより、遠隔の受信側が処理を合体しても、未応答の LOCATION_FILTER 更新は 1 件だけになること。
- 受信者が publisher の場合、`LOCATION_FILTER` を含む REQUEST_UPDATE はグループ境界になり、他の REQUEST_UPDATE と合体しないこと。通常の REQUEST_UPDATE は合体でき、REQUEST_UPDATE_OK は更新数分返ること。合体されたグループは、更新数分の OK を受け取るまでキューに残り、パラメータの適用は最初の OK の 1 回だけ行われること。`LOCATION_FILTER` を含まない更新の OK では既存の解決値を変更しないこと。既存の
  `multiple_request_updates_are_coalesced` を含め、REQUEST_UPDATE_OK が更新数分返るようにテストを更新すること。
- PUBLISH_STATE_NOTIFY が `LOCATION_FILTER` を含む場合、通知の `LARGEST_OBJECT` (省略時はなし) で解決されること。含まない場合は既存の解決値が変わらないこと。
- アプリ指定の `LARGEST_OBJECT` が観測値より大きい場合に、送信側と受信側の解決値が一致すること。同じ Track の複数 subscription で帰属判定が一致すること。
- 各ケースで、指定範囲内外の Object の受理と、同じ Track の複数購読への帰属が正しいこと。
- 既存テストを更新し、次のテストファイルに送信側・受信側・応答経路・欠落時のテストを追加すること。
  - `tests/test_session/subscription/largest_location.rs`: SUBSCRIBE 初期フィルタ、SUBSCRIBE_OK の値、publisher の解決時点に関するテスト。`subscribe_establishment_resolves_relative_filter_with_publisher_largest` は publisher が `send_subscribe_ok`
  まで確定しない期待値へ更新する。`initiator_publisher_ignores_largest_object_in_request_update_ok` は publisher initiator の既存挙動を回帰確認する。
  - `tests/test_session/subscription/request_update.rs`: REQUEST_UPDATE の送信側、複数通常更新、LOCATION_FILTER 更新の直列化条件、OK 欠落、`LOCATION_FILTER`
  なし、グループ境界に関するテスト。`send_request_update_applies_valid_location_filter`、`send_request_update_no_filter_location_filter_removes_filter`、`request_update_relative_filter_resolves_with_current_largest` は OK
  到着までフィルタを確定しない期待値へ更新する。`recv_request_update_no_filter_clears_on_request_ok`、`recv_request_update_set_after_removed_wins`、`fill_update_is_not_coalesced_with_later_location_filter` は、LOCATION_FILTER の直列化条件とグループ境界に合わせて、remote peer からの `RequestUpdate`
  を直接流し込み、2 グループ・2 回の OK を確認する形へ更新する。`request_ok_without_largest_object_leaves_largest_location` は回帰確認する。
  - `tests/test_session/parameter_rules.rs`: PUBLISH_OK 経路で `LARGEST_OBJECT` を注入せず、フィルタ解決も行わないこと (`publish_ok_does_not_contain_largest_object` など) を回帰確認する。
  - `tests/test_session/subscription/publish_state_notify.rs`: 通知のフィルタ解決と欠落。
  - `tests/test_session/subscription/largest_object_track_aggregate.rs`: 同一 Track の複数購読。
  - PUBLISH の送受信を扱う既存テスト。
  - 複数フィルタ更新を扱う受信側テスト (`recv_request_update_no_filter_clears_on_request_ok`、`recv_request_update_set_after_removed_wins`、`fill_update_is_not_coalesced_with_later_location_filter`) は、ローカル送信 API の直列化条件を回避するために remote からの `RequestUpdate`
    を直接与える方法を必須とする。`multiple_request_updates_are_coalesced` は REQUEST_UPDATE_OK が更新数分返るように更新する。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- FETCH の相対 Location Filter のサポート。§3.2 の INVALID_RANGE 拒否を維持する。
- PUBLISH 起点で publisher が送る REQUEST_UPDATE の LOCATION_FILTER 更新 (相対・絶対とも)。publisher 視点の Largest Object を要求メッセージで伝える手段がなく、送信者と受信者の基準を一致させられないため、既存挙動を変更せず別 issue とする。
- SUBSCRIBE_TRACKS の `LOCATION_FILTER` を PUBLISH へ引き継ぐ処理 (`0502` で扱う)。
- `FILL_PARAMETERS` 内の相対 Location Filter の解決 (`0494` で扱う)。
- Largest Object の更新元や値の妥当性の検証。
- 解決済みのフィルタを、`LARGEST_OBJECT` の更新だけを理由に再解決すること。
