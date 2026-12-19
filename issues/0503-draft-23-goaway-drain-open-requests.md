# GOAWAY drain の blocker に namespace request と保留中の PUBLISH_DONE を含める

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、control stream の GOAWAY の sender が、指定した Timeout の経過後にまだ open な request がある場合 `GOAWAY_TIMEOUT` でセッションを閉じると定める。§6.6.1 (Graceful Session Migration) は、open な subscription や fetch が残っている場合の扱いを定める。§9.9 (PUBLISH_DONE) は、sender が PUBLISH_DONE
を送るまで subscription state を破棄してはならないと定め、§9.5.1 (Updating Subscriptions) は REQUEST_UPDATE が失敗した場合の PUBLISH_DONE を MUST とする。

現行の `Session::goaway_drain_snapshot` は、subscription、fetch、track status だけを blocker にし、PUBLISH_NAMESPACE、SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS の namespace request を含めない。subscription の blocker も `cleanup_ready()` だけを見るため、`pending_publish_done` がある subscription を blocker
にしない。`GoawayDrainReady` が早く発行され、アプリが open な namespace request や未送信の PUBLISH_DONE を残したまま `NO_ERROR` で閉じる経路が生じる。

## 現状

- `src/session/goaway.rs` の `Session::goaway_drain_snapshot` は、`subscriptions`、`fetches`、`track_status_requests` だけを走査し、`publish_namespaces`、`namespace_subscriptions`、`track_subscriptions` を走査しない。
- 同関数は subscription の blocker を `Subscription::cleanup_ready` で判定する。`Session::subscription_cleanup_ready` は `pending_publish_done` も見るが、drain snapshot はこの API を使っていない。
- `src/session/types.rs` の `GoawayDrainSnapshot` には namespace request の blocker を表すフィールドがない。
- `docs/moqt.md` の GOAWAY drain の説明は「open request が無くなると `GoawayDrainReady` を 1 回発行する」と記載しており、現行の snapshot の対象と一致しない。
- namespace request は `NamespaceRequestState` を持ち、`forget_publish_namespace`、`forget_namespace_subscription`、`forget_track_subscription` で除去できる。drain 完了の判定に使う準備ができている。

## 設計方針

- `Session::goaway_drain_snapshot` に、namespace request の blocker を追加する。PUBLISH_NAMESPACE、SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS の各 entry について、`Terminated` でなく未応答または未完了のものを blocker にする。
- subscription の blocker は、`Session::subscription_cleanup_ready` と同じ判定にして `pending_publish_done` を考慮する。`GoawayDrainSnapshot` の公開フィールドを追加する場合は、既存の利用者に影響する破壊的変更として扱う。
- `GoawayDrainReady` は、すべての namespace request と保留中の PUBLISH_DONE が解消された後に一度だけ発行する。blocker が解消されたときに ready の状態が反転することをテストで固定する。
- `docs/moqt.md` の GOAWAY drain の説明を、namespace request と保留中の PUBLISH_DONE を含む実際の blocker に合わせて更新する。

## 完了条件

- PUBLISH_NAMESPACE、SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS のいずれかが未完了の間は `goaway_drain_ready()` が `false` となり、`GoawayDrainReady` が発行されないこと。
- namespace request が応答終了または forget された後に drain 完了となること。
- `pending_publish_done` がある subscription が残っている間は drain 完了にならず、PUBLISH_DONE の送出後に完了すること。
- 既存の subscription、fetch、track status の blocker の挙動が変わらないこと。
- `GoawayDrainSnapshot` の各ブロッカーと `GoawayDrainReady` のテストがあること。
- `docs/moqt.md` の GOAWAY drain の説明が実際の blocker と一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- GOAWAY の Timeout 満了時の `GOAWAY_TIMEOUT` 送出条件の変更。
- アプリの移行処理の変更。
