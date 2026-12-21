# moq-pub に PUBLISH_NAMESPACE の送信と再接続時の再告知を追加する

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

moq-pub は現在 PUBLISH_NAMESPACE を送らないため、relay から namespace を告知した publisher
として扱われず、上流の SUBSCRIBE_TRACKS を受ける経路に入れない。devtools publisher は
`announceNamespace` を既定で有効にして PUBLISH_NAMESPACE を送っており、moq-pub も同じ
publisher 側の挙動を持つ必要がある。

## 現状

- `crates/moq-pub/src/pipeline/session.rs` の `publish_all_tracks` は catalog / video /
  audio / SAP timeline を PUBLISH するが、`MoqtClient::publish_namespace` を呼ぶ経路がない。
- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::publish_namespace` は存在し、
  REQUEST_OK / REQUEST_ERROR を待つ。
- `crates/moq-pub/src/pipeline/session.rs` の `establish_publisher_session_with_retry` と
  GOAWAY 移行の再接続処理でも PUBLISH_NAMESPACE を送っていない。
- `crates/moq-pub/src/pipeline.rs` の `PublisherPipelineState` と
  `crates/moq-pub/src/pipeline/session.rs` の `PublisherSession` は namespace 告知の状態を
  持たない。

## 設計方針

- `moq-pub` の設定に namespace 告知の有効 / 無効を追加する。既定は devtools publisher に
  合わせて有効とする。
- 接続確立後、track の PUBLISH の前に `MoqtClient::publish_namespace` で PUBLISH_NAMESPACE を
  送り、REQUEST_OK を待つ。失敗した場合は接続開始の失敗として扱う。devtools publisher も
  確立前の失敗を start の失敗として扱っている。
- GOAWAY 移行後の新しい session でも PUBLISH_NAMESPACE を送り直す。
- 認可トークンは既存の PUBLISH と同じく SETUP のトークンを使う。
- CLI の help、README、docs を更新する。

## 完了条件

- moq-pub が PUBLISH_NAMESPACE を送り、relay から受理されること。
- namespace 告知が失敗した場合に接続開始が失敗すること。
- GOAWAY 移行後の session でも PUBLISH_NAMESPACE が送られること。
- 既存の PUBLISH の挙動が非退行であること。
- 上記のテストと doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の受理。
- SUBSCRIBE_NAMESPACE への対応。
