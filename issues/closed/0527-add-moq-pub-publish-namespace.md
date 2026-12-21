# moq-pub に PUBLISH_NAMESPACE の送信と再接続時の再告知を追加する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21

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
- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::publish_namespace` は
  `with_auth_parameters` を通さず、受け取った `MessageParameters` をそのまま
  `Session::send_publish_namespace` に渡す。SETUP と同じ認可トークンを自動付与しない。

## 設計方針

- `moq-pub` の設定に namespace 告知の有効 / 無効を追加する。既定は devtools publisher に
  合わせて有効とする。
- 接続確立後、catalog / video / audio / SAP timeline の PUBLISH をすべて確立した後に
  `MoqtClient::publish_namespace` で PUBLISH_NAMESPACE を送り、REQUEST_OK を待つ。
  devtools publisher と同じ順序であり、relay が PUBLISH_NAMESPACE 受理時に同じ publisher へ
  送る standby SUBSCRIBE と後続の PUBLISH の重複拒否を避ける。
- 初回接続で PUBLISH_NAMESPACE が失敗した場合は、確立済みの PUBLISH と session を閉じて
  接続開始の失敗として扱う。
- control GOAWAY の session 移行 (`establish_publisher_session_with_retry`) では、
  移行先で PUBLISH をすべて張り直した後に PUBLISH_NAMESPACE を送り直す。request 単位の
  GOAWAY (同一 session での再発行と side session への移行の両方) では告知しない
  (side session は peer 要求を拒否する設計であり、告知すると relay が SUBSCRIBE /
  SUBSCRIBE_TRACKS を返すため)。request 単位 GOAWAY が PUBLISH_NAMESPACE の request id を
  指した場合は、既存の `PublishTrack::Unknown` と同じく再発行せず警告ログを残す。移行時の
  PUBLISH_NAMESPACE は既存の PUBLISH と同じ期限・再試行の対象に含め、失敗時は session を
  閉じて既存の移行再試行経路に乗せる。
- `MoqtClient::publish_namespace` を `with_auth_parameters(parameters, &self.auth_tokens)` を
  通すように変更し、SETUP と同じ認可トークンを PUBLISH_NAMESPACE に付与する。MSF
  §11.5.3 は original publisher の PUBLISH と PUBLISH_NAMESPACE への AUTHORIZATION_TOKEN
  付与を MUST としている。この変更は tokio-moq の API 挙動の変更なので、rustdoc、
  `with_auth_parameters` の列挙、`crates/tokio-moq/README.md` のトークン付与一覧、契約テストを
  更新する。
- `PublisherSession` に namespace 告知の request id を保持し、停止時は PUBLISH_DONE より前に
  `MoqtClient::stop_sending` で PUBLISH_NAMESPACE を撤回する。撤回の失敗はログに残し、
  後始末を続ける。devtools publisher も停止時に PUBLISH_DONE より前に撤回している。
  control GOAWAY 移行で旧 session を閉じるときは、既存の PUBLISH_DONE と close に任せ、
  旧 namespace request の明示的な撤回は行わない。
- CLI の help、`crates/moq-pub/README.md`、`crates/README.md` の認可トークン一覧、
  `crates/tokio-moq/README.md`、`with_auth_parameters` の列挙、関連 rustdoc を更新する。
  `docs/missing-features.md` には moq-pub が PUBLISH_NAMESPACE を送らない旨の記述がないため、
  更新しない。

## 完了条件

- moq-pub が PUBLISH_NAMESPACE を送り、relay から受理されること。
- PUBLISH_NAMESPACE が catalog / video / audio / SAP timeline の PUBLISH の後に送られること。
- AUTHORIZATION_TOKEN が付与された PUBLISH_NAMESPACE が送られること。
- 初回接続で namespace 告知が失敗した場合に、確立済み session を閉じて接続開始が失敗すること。
- control GOAWAY の session 移行後の session でも、PUBLISH の後に PUBLISH_NAMESPACE が送られる
  こと。request 単位の GOAWAY の side session では告知しないこと。
- request 単位 GOAWAY が PUBLISH_NAMESPACE の request id を指した場合、同一 session でも
  side session でも再発行されず、既存の警告ログ経路で無視されること。
- 停止時に PUBLISH_DONE より前に PUBLISH_NAMESPACE が撤回されること。
- 既存の PUBLISH の挙動が非退行であること。
- 上記のテストと、`crates/tokio-moq/README.md`、`crates/README.md`、
  `crates/moq-pub/README.md`、CLI help、関連 rustdoc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の受理。
- SUBSCRIBE_NAMESPACE への対応。
- request 単位の GOAWAY による PUBLISH_NAMESPACE の再発行 (同一 session と side session の
  両方)。

## 解決方法

- `Config` に `announce_namespace` を追加し、既定を有効にした。CLI には
  `--no-announce-namespace` を追加した。
- `publish_all_tracks` が video / audio / SAP Type timeline / catalog の PUBLISH をすべて
  確立した後に `MoqtClient::publish_namespace` で PUBLISH_NAMESPACE を送り、REQUEST_OK を待つ
  ようにした。返り値は `PublishedTracks` にまとめ、`PublisherSession` が namespace request id を
  保持する。初回接続で PUBLISH_NAMESPACE が失敗した場合は既存の失敗経路で session を閉じる。
- control GOAWAY の session 移行では `publish_all_tracks` を共通利用して PUBLISH_NAMESPACE を
  再告知し、`replace_with_migrated_session` で namespace request id を新しい session の値に
  差し替える。request 単位の GOAWAY は `PublishTrack::Unknown` として既存の警告ログ経路で無視し、
  side session でも告知しない。
- 停止時は `finish_publish_streams` が PUBLISH_DONE より前に `MoqtClient::stop_sending` で
  PUBLISH_NAMESPACE を撤回する。撤回の失敗はログに残して後始末を続ける。
- `MoqtClient::publish_namespace` を `with_auth_parameters` に通し、SETUP と同じ
  AUTHORIZATION_TOKEN を PUBLISH_NAMESPACE に付与するようにした。`auth_tokens` /
  `establish_*` / `with_auth_parameters` / `stop_sending` の rustdoc、`crates/tokio-moq/README.md`、
  `crates/README.md`、`crates/moq-pub/README.md`、CLI help を更新した。
- `peer_harness::TestPeer::send_request_error` を `test-support` でも使えるようにし、初回の
  PUBLISH_NAMESPACE 拒否による session close を統合テストで確認できるようにした。
- テストを追加した。PUBLISH の後の PUBLISH_NAMESPACE、catalog の PUBLISH_OK 待ち、告知無効、
  AUTHORIZATION_TOKEN の値、初回拒否時の close、control GOAWAY 移行後の再告知と namespace
  request id の差し替え、request 単位 GOAWAY の同一 session / 新 URI / side session、
  namespace request id を指す GOAWAY の無視、停止時の撤回、PUBLISH と PUBLISH_DONE の両方を
  固定した。
