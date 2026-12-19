# request stream の GOAWAY の sender / receiver を Request ID の偶奇で判定する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、request stream 上の GOAWAY を送れるのは request の receiver だけであり、request の receiver が GOAWAY を受信した場合は `PROTOCOL_VIOLATION` でセッションを閉じる MUST を定める。Request ID は client が偶数、server が奇数を生成し、§6.4.2.1 (Request IDs) で識別される。

現行実装は、追跡中の request がないと receiver を判定できないとみなし、request stream 上の GOAWAY を受理する。しかし request 自身の状態を破棄した後でも、request stream の Request ID の偶奇と自側の role から request の initiator と receiver は決まる。既に拒否済みまたは forget 済みの request に対する不正な GOAWAY を見逃す。

## 現状

- `src/session/core.rs` の `Session::is_request_receiver` は、`subscriptions`、`fetches`、`track_status_requests`、`publish_namespaces`、`namespace_subscriptions`、`track_subscriptions` から request を探し、見つからない場合は `None` を返す。
- `src/session/goaway.rs` の `Session::handle_peer_goaway_on_request_stream` は `is_request_receiver` が `false` または `None` の場合を受理し、`GoawayReceived` を発行する。
- `tests/test_session/goaway/role.rs` の `unknown_request_recv_goaway_is_accepted` は、server が client の Request ID (偶数) の request stream で GOAWAY を受信しても受理することを固定している。このケースでは server は receiver であるため、§9.2 の MUST に照らして `PROTOCOL_VIOLATION` で閉じる必要がある。
- [0392](closed/0392-moqt-draft-23-request-stream-goaway-role.md) は request を特定できない場合を判定不能として受理する設計を記録しているが、Request ID の偶奇と自側 role を使えば判定できる。

## 設計方針

- request stream の Request ID の偶奇と、自側が client か server かから request の initiator を判定する。Request ID の偶奇は client / server の initiator を示し、publisher / subscriber の役割とは独立である。initiator が peer であれば自側が receiver、自側が initiator であれば peer が receiver である。
- request が追跡中かどうかに関係なく、自側が receiver と判定できる場合は、request stream 上の GOAWAY を `PROTOCOL_VIOLATION` で拒否してセッションを閉じる。
- 自側が sender と判定できる場合は GOAWAY を受理し、既存どおり `GoawayReceived { on_request_stream: Some(..) }` を発行する。
- 追跡中の request が存在する場合は、その request の initiator が client / server のどちらかを判定した結果と偶奇が一致することを検証し、既存の request 種別ごとの role 判定も維持する。
- `docs/moqt.md` の request stream の GOAWAY の説明を、Request ID の偶奇と自側の client / server から判定する記述に更新する。

## 完了条件

- 拒否済みまたは forget 済みの request stream に、自側が receiver となる偶奇の Request ID が使われた GOAWAY を受信した場合に `PROTOCOL_VIOLATION` でセッションを閉じること。
- 自側が sender となる偶奇の Request ID の GOAWAY は受理し、`GoawayReceived` を発行すること。
- 追跡中の request に対する既存の role 検証と、request stream 上の 2 回目の GOAWAY の `UNEXPECTED_MESSAGE` 検証が維持されること。
- `tests/test_session/goaway/role.rs` の `unknown_request_recv_goaway_is_accepted` を新しい期待値に置き換え、拒否済みと forget 済みの両方のケースを追加すること。
- `docs/moqt.md` の request stream の GOAWAY の説明が新しい判定と一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- control stream 上の GOAWAY の検証。
- GOAWAY を受けた後の移行処理。
