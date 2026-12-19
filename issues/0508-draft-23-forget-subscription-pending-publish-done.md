# 保留中の PUBLISH_DONE がある間は forget_subscription で購読を破棄しない

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) は、sender が PUBLISH_DONE を送るまで subscription state を破棄してはならないと定める。§9.5.1 (Updating Subscriptions) は、REQUEST_UPDATE が失敗した場合に publisher が PUBLISH_DONE を送る MUST を定める。Session の `pending_publish_done` は、open な outgoing stream が閉じるまで送信を保留している PUBLISH_DONE を表す。

現行の `Session::forget_subscription` は `Subscription::cleanup_ready` だけを確認し、`pending_publish_done` が残っていても subscription を除去して保留を破棄する。`Session::subscription_cleanup_ready` は同じ状態を誤って ready とせず、doc も保留中の PUBLISH_DONE がある間は呼ばない契約を説明しているが、API 自体は呼び出しを拒否しない。MUST を利用者の呼び出し順に依存させている。

## 現状

- `src/session/subscription.rs` の `Session::forget_subscription` は、entry の `cleanup_ready()` が true なら entry を除去した後、`subscription.pending_publish_done = None` にする。
- `Session::subscription_cleanup_ready` は `cleanup_ready() && pending_publish_done.is_none()` を返す。`Session::forget_subscription` はこの API を使っていない。
- `Session::forget_subscription` の doc は、保留中の PUBLISH_DONE がある間に呼ぶと §9.9 の MUST を守れないことを明記し、呼び出し順を定めている。一方で、条件を満たさない呼び出しは `None` を返すだけで、状態は変更しないという既存の cleanup API の契約と異なる。
- `tests/test_session/subscription/request_update.rs` の `pending_publish_done_discarded_on_forget_subscription` は、現在の破棄挙動を固定している。
- [0170](closed/0170-change-skill-forget-order-contract.md) はこの順序契約を doc に追加したが、API の検査を追加していない。
- [0201](closed/0201-bug-moqt-client-pending-publish-done.md) はクライアント側の回収を `subscription_cleanup_ready` 経由にしたが、Session の `forget_subscription` は変更していない。
- [0216](closed/0216-bug-moqt-client-concurrent-flush-cleanup-race.md) は、クライアント側の競合修正として `Session::forget_subscription` の契約変更を見送った。見送りの理由は、現在の破棄挙動を固定するテスト、GOAWAY timeout で意図的に保留を破棄する経路、doc と SKILL.md の呼び出し順契約を挙げている。本 issue は、MUST を利用者の呼び出し順に依存させないよう、この契約を再検討する。

## 設計方針

- `Session::forget_subscription` を、`subscription_cleanup_ready` が true の場合だけ entry を除去するように変更する。保留中の PUBLISH_DONE がある場合は `None` を返し、subscription state とイベントを変更しない。
- 現在の `cleanup_ready` と `pending_publish_done` の判定を 1 か所にまとめ、`forget_subscription` と `subscription_cleanup_ready` が同じ条件を使うようにする。
- GOAWAY timeout の `Session::terminate_request_on_goaway_timeout` は、request stream を reset した後に PUBLISH_DONE を送れないため、保留を明示的に破棄する既存動作を維持する。この経路は `forget_subscription` を呼ばずに保留を破棄するため、新しい拒否条件と両立する。`request_stream_goaway_reset_discards_pending_publish_done` の既存テストを維持する。
- `forget_subscription` の doc から「呼ぶと PUBLISH_DONE が失われる」という現在の契約を、呼び出しが拒否される契約に更新する。PUBLISH_DONE を flush した後に再度呼ぶ手順を案内する。`skills/shiguredo-moqt/SKILL.md` の `### forget API` も同じ契約に更新する。
- 呼び出し側が明示的に状態を破棄する必要がある場合のために、PUBLISH_DONE を破棄する API を追加するかどうかは別途判断し、本 issue では追加しない。

## 完了条件

- `pending_publish_done` がある subscription に対して `forget_subscription` を呼ぶと `None` が返り、subscription が残ること。
- PUBLISH_DONE の flush 後、または `pending_publish_done` の保留が解消した後に `forget_subscription` を呼ぶと、従来どおり subscription が除去されること。
- `subscription_cleanup_ready` が `false` を返す状態と `forget_subscription` が拒否する状態が一致すること。
- `pending_publish_done_discarded_on_forget_subscription` を新しい期待値に置き換え、PUBLISH_DONE を失わないことのテストを追加すること。
- GOAWAY timeout の `request_stream_goaway_reset_discards_pending_publish_done` が維持されること。
- `Session::forget_subscription` の doc と `skills/shiguredo-moqt/SKILL.md` の forget API の説明が新しい契約と一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- PUBLISH_DONE を明示的に破棄する API の追加。
- `forget_fetch`、`forget_track_status`、namespace request の forget API の変更。
