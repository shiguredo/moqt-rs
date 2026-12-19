# request stream の GOAWAY の sender / receiver を Request ID の偶奇で判定する

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、request stream 上の GOAWAY を送れるのは request の receiver だけであり、request の receiver が GOAWAY を受信した場合は `PROTOCOL_VIOLATION` でセッションを閉じる MUST を定める。Request ID は client が偶数、server が奇数を生成し、§6.4.2.1 (Request IDs) で識別される。

現行実装は、追跡中の request がないと receiver を判定できないとみなし、request stream 上の GOAWAY を受理する。しかし request 自身の状態を破棄した後でも、request stream の Request ID の偶奇と自側の role から request の initiator と receiver は決まる。既に拒否済みまたは forget 済みの request に対する不正な GOAWAY を見逃す。

## 現状

- `src/session/core.rs` の `Session::is_request_receiver` は、`subscriptions`、`fetches`、`track_status_requests`、`publish_namespaces`、`namespace_subscriptions`、`track_subscriptions` から request を探し、見つからない場合は `None` を返す。
- `src/session/goaway.rs` の `Session::send_goaway_on_request_stream` は、`is_request_receiver` が `Some(true)` のときだけ送信を許可し、`Some(false)` と `None` を `PROTOCOL_VIOLATION` で拒否する。追跡中の request が必須である。
- `src/session/goaway.rs` の `Session::handle_peer_goaway_on_request_stream` は、`is_request_receiver` が `false` または `None` の場合を受理し、`GoawayReceived` を発行する。`Some(true)` の場合だけ `PROTOCOL_VIOLATION` で閉じる。
- `tests/test_session/goaway/role.rs` の `unknown_request_recv_goaway_is_accepted` は、server が client の Request ID (偶数) の request stream で GOAWAY を受信しても受理することを固定している。このケースでは server は receiver であるため、§9.2 の MUST に照らして `PROTOCOL_VIOLATION` で閉じる必要がある。
- [0392](closed/0392-moqt-draft-23-request-stream-goaway-role.md) は request を特定できない場合を判定不能として受理する設計を記録しているが、Request ID の偶奇と自側 role を使えば判定できる。

## 設計方針

- request の受信側 (`handle_peer_goaway_on_request_stream`) で request stream の GOAWAY を受信した場合は、次のように判定する。
  1. 追跡中の request が存在する場合は、既存の request 種別ごとの role 判定 (`Session::is_request_receiver`) をそのまま使う。
  2. 追跡中の request が存在しない場合は、Request ID の偶奇と自側が client か server かから initiator を判定する。client は偶数、server は奇数が自側 initiator であり、自側が initiator なら自側が sender、peer が initiator なら自側が receiver である。publisher / subscriber の役割は判定に使わない。
  3. 自側が receiver と判定した場合は、request stream 上の GOAWAY を `PROTOCOL_VIOLATION` で拒否してセッションを閉じる。
  4. 自側が sender と判定した場合は GOAWAY を受理し、既存どおり `GoawayReceived { on_request_stream: Some(..) }` を発行する。
- 追跡中の request に対する既存の request 種別ごとの role 検証は維持する。追跡中の request は request 受信時に Request ID の parity を検証され、自側送信 request はローカル採番が parity を満たすため、追跡中の判定結果と偶奇から求めた結果は一致する。両者の食い違いを検出する追加の検証や終了コードは本 issue で導入しない。
- 重複 GOAWAY の `UNEXPECTED_MESSAGE` 検証と New Session URI 検証の順序は現行を維持する。すなわち、2 回目の GOAWAY の `UNEXPECTED_MESSAGE`、URI の role / 長さ検証、その後に receiver 判定を行う。tracked request で receiver が非空 URI の GOAWAY を受信した場合に URI の `ROLE_VIOLATION` を返す既存テストの順序を変えない。
- `Session::send_goaway_on_request_stream` は本 issue で変更しない。追跡中の request が必須である現行の検証を維持し、自側が receiver と偶奇から判定できる未追跡 request であっても送信 API では受理しない。`unknown_request_send_goaway_rejected` は維持する。
- `docs/moqt.md` の request stream の GOAWAY の説明を更新する。受信側は、追跡中の request は既存の role 判定、追跡中でない request は Request ID の偶奇と自側 role で receiver を判定し、receiver なら `PROTOCOL_VIOLATION`、sender なら受理して `GoawayReceived` を発行すると記載する。送信 API が追跡中の request を必須とする記述は維持する。

### テストの扱い

- `tests/test_session/goaway/role.rs` の `unknown_request_recv_goaway_is_accepted` は、server が偶数 Request ID の未追跡 request で GOAWAY を受信すると `PROTOCOL_VIOLATION` で閉じるテストに置き換える。
- 未追跡 request で自側が sender となる偶奇 (例: client が偶数 Request ID、または server が奇数 Request ID) の GOAWAY は受理され、`GoawayReceived` が発行されるテストを追加する。同じ request stream への 2 回目の GOAWAY が `UNEXPECTED_MESSAGE` になることも、このテストまたは既存テストで確認する。
- 自側が receiver となる拒否済み request のテストを追加する。ここでの「拒否済み」は、control GOAWAY の後に到着した新規 request を `GOING_AWAY` で拒否し、request テーブルに登録されず `rejected_request_ids` にだけ残った request を指す。`send_request_error` で拒否した request は Terminated のエントリが残り、既存の request 種別ごとの role 検証を通るため、新しい偶奇判定のテストには使わない。
- 自側が receiver となる request を forget した後のテストを追加する。確立済みの request を終端して `forget_subscription` でテーブルから除去した後、sender から同じ Request ID の request stream で GOAWAY を受信すると `PROTOCOL_VIOLATION` で閉じることを確認する。既存の `forgotten_request_accepts_receiver_goaway` は sender 側が forget した後に receiver から
  GOAWAY を受けるケースなので、そのまま維持する。
- 追跡中の request に対する既存の request 種別ごとの role テスト、2 回目の GOAWAY の `UNEXPECTED_MESSAGE`、非空 URI の `ROLE_VIOLATION` の既存テストを維持する。
- `unknown_request_send_goaway_rejected` は送信 API を変更しないため維持する。

## 完了条件

- 拒否済みまたは forget 済みの request stream に、自側が receiver となる偶奇の Request ID が使われた GOAWAY を受信した場合に `PROTOCOL_VIOLATION` でセッションを閉じること。
- 自側が sender となる偶奇の Request ID の GOAWAY は受理し、`GoawayReceived` を発行すること。
- 追跡中の request に対する既存の request 種別ごとの role 検証と、request stream 上の 2 回目の GOAWAY の `UNEXPECTED_MESSAGE` 検証が維持されること。
- 非空 URI の `ROLE_VIOLATION` 検証が receiver 判定より先に実行される既存の順序が維持されること。
- `tests/test_session/goaway/role.rs` の `unknown_request_recv_goaway_is_accepted` を新しい期待値に置き換え、sender 偶奇の未追跡 request の受理、同じ request stream への 2 回目の GOAWAY の `UNEXPECTED_MESSAGE`、拒否済み request の receiver 判定、forget 済み request の receiver 判定を追加すること。既存の
  `unknown_request_send_goaway_rejected` と `forgotten_request_accepts_receiver_goaway` は維持すること。
- `Session::send_goaway_on_request_stream` の追跡中 request 必須の検証が変わっていないこと。
- `docs/moqt.md` の request stream の GOAWAY の説明が新しい受信判定と一致し、送信 API が追跡中 request 必須である記述を維持していること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- control stream 上の GOAWAY の検証。
- GOAWAY を受けた後の移行処理。
- `Session::send_goaway_on_request_stream` の未知 request の扱いの変更。

## 解決方法

request stream 上の GOAWAY を受信したとき、追跡中でない request について Request ID の偶奇と自側 role から receiver を判定するようにした。

- `src/session/goaway.rs`: Request ID の偶奇 (client は偶数、server は奇数) と自側 role から receiver を求める `is_request_receiver_from_parity` を追加した。`handle_peer_goaway_on_request_stream` は、追跡中の request では既存の `Session::is_request_receiver` の結果を使い、追跡中でない request では偶奇から receiver を判定する。自側が receiver
  なら `PROTOCOL_VIOLATION` で閉じ、sender なら `GoawayReceived` を発行して受理する。重複 GOAWAY の `UNEXPECTED_MESSAGE` と URI 検証の順序は変えていない。
- `Session::send_goaway_on_request_stream` の追跡中 request 必須の検証は変更していない。未追跡 request の送信拒否と `unknown_request_send_goaway_rejected` を維持した。
- `tests/test_session/goaway/role.rs`: `unknown_request_recv_goaway_is_accepted` を、追跡中でない request の sender 偶奇の受理 (client 偶数 / server 奇数) と 2 回目の `UNEXPECTED_MESSAGE` を確認するテストへ置き換えた。receiver 偶奇 (client 奇数 / server 偶数) の `PROTOCOL_VIOLATION`、control GOAWAY 後の `GOING_AWAY`
  拒否で未登録になった request の receiver 判定、確立済み request を `PUBLISH_DONE` 後に forget した receiver 判定を追加した。既存の request 種別ごとの role 検証、URI 検証、sender 側 forget の受理、未追跡 request の送信拒否は維持した。
- `docs/moqt.md`: request stream の GOAWAY の受信判定を、追跡中の request は request 種別ごとの role 判定、追跡中でない request は Request ID の偶奇と自側 role から判定する説明に更新した。送信 API が追跡中の request を必須とする記述は維持した。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通る。
