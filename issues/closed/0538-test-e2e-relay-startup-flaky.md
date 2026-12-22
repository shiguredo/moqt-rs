# 実リレー E2E の購読開始時に接続が閉じるフレーキーを直す

- Created: 2026-12-22
- Completed: 2026-12-22
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

実リレーを使う E2E テストで、購読開始時に接続が閉じて失敗するフレーキーが発生した。CI の失敗がテストの不具合によるものか、リレーやネットワークの一時的な接続終了によるものかを切り分けられるようにし、同じ症状の再発を防ぐ。

## 現状

- 2026-12-22、`develop` の `62d0641` に対する E2E Test の初回実行で、`publish_and_subscribe_audio_resubscribe_roundtrip` と `publish_and_subscribe_cmaf_roundtrip` が失敗した。実リレーを使う 20 件のうち 18 件は成功し、続く publisher 再接続のテストは未実行だった。
- どちらも `e2e-tests/tests/roundtrip.rs` の `start_subscriber_inner` が、最初のフレームを待つ間に publisher のパイプラインが終了したと判定し、`subscriber がフレームを受信できないうちに publisher が終了しました: Some(Err(Quic("connection closed")))` で panic した。
- `publish_and_subscribe_audio_resubscribe_roundtrip` は、最初の subscriber の起動が完了する前に失敗しており、再購読の手順には進んでいなかった。
- ログでは、subscriber の接続試行が `Session established` のあと `ConnectionClosed error_code=0x306 kind=Application` で閉じられることを繰り返し、publisher の接続は `ConnectionClosed error_code=0x0 kind=IdleTimeout` で終了していた。0x306 は `SESSION_CLOSED_CONTROL_STREAM` で、peer が制御ストリームを閉じたときの終了コードである。
- `start_subscriber_inner` は 1 回の試行で `ATTEMPT_TIMEOUT` (4 秒) 待ってフレームが届かないと、publisher の終了を確認し、終了していればその結果を添えて panic する。publisher の接続が idle timeout で終了すると `Publisher::is_finished` が真になり、同じ判定でテストが失敗しうる。
- 同じコミットで失敗したジョブを再実行すると、実リレーを使う 20 件と publisher 再接続の 1 件、計 21 件がすべて成功した。当時は再現条件を特定できていなかったが、後述の再現テストで起動時の REQUEST_UPDATE 応答漏れを確認した。
- テストは CI で `--test-threads=1` を付けて直列実行しており、失敗した 2 件は異なる namespace を使う。
- 再現テストで、publisher の `publish_all_tracks` が PUBLISH_NAMESPACE の応答を待つ間に relay から届いた REQUEST_UPDATE へ REQUEST_OK を返さないため、relay が REQUEST_UPDATE の応答を待つと起動が止まることを確認した。

## 原因

- E2E のログでは、relay が publisher の各 PUBLISH のあとに REQUEST_UPDATE を送り、publisher はセットアップ完了後にメインループで初めてそれを処理していた。
- `publish_and_subscribe_audio_resubscribe_roundtrip` の失敗では、publisher が PUBLISH_NAMESPACE の応答を待ったまま応答を処理できず、30 秒後に接続が idle timeout で終了していた。
- `moq-sub` の起動待ちには REQUEST_UPDATE へ応答する処理があるが、`moq-pub` の同期的な起動処理には同じ処理がなかった。追加した単体テストで、relay が REQUEST_UPDATE の応答を待ってから PUBLISH_NAMESPACE へ応答する場合に起動が止まることを再現した。

## 設計方針

- publisher の REQUEST_UPDATE は、PUBLISH の確立後に relay から届くことがある。同期的な応答待ちの間も REQUEST_OK を返せるよう、`MoqtClient` に待機中の自動応答を設定できるようにする。応答済みの更新には acknowledged を付け、アプリが二重に応答しないようにする。
- `moq-pub` は publisher セッションでこの設定を有効にし、アプリ側の更新処理は NEW_GROUP_REQUEST などの副作用を保ちつつ、応答済みなら REQUEST_OK を送らないようにする。
- relay が REQUEST_UPDATE の応答を待ってから PUBLISH_NAMESPACE へ応答する状況を再現する回帰テストを追加する。
- テストの待機時間を延ばすだけの対処はしない。修正後も実リレーで同じ症状が再発する場合は、subscriber の起動タイミングと relay 側のログを追加で確認する。

## 完了条件

- 初回実行で起きた 2 件の失敗について、原因が特定されていること。
- 追加した再購読テストと既存の CMAF テストを含む実リレーの E2E 21 件が、同一コミットで安定して成功すること。
- 起動時の同期待機中に届いた REQUEST_UPDATE へ REQUEST_OK を返し、relay がその応答を待つ場合も PUBLISH_NAMESPACE まで起動できること。
- 上記を再現する単体テストがあり、修正前は失敗して修正後は成功すること。
- 失敗時に、subscriber の接続終了と publisher の終了を切り分けられるログまたは判定になっていること。
- 既存の E2E テストが非退行であること。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` が通ること。

## 解決方法

- `MoqtClient` に `set_acknowledge_request_updates_while_waiting` を追加し、応答待ちの間に届いた REQUEST_UPDATE へ REQUEST_OK を返すようにした。応答済みの更新は `IncomingRequestUpdate::is_acknowledged` で判別できるため、`moq-pub` と `moq-sub` の更新処理は二重応答を避けつつ NEW_GROUP_REQUEST などの副作用を処理する。
- `moq-pub` の `configure_publisher_session` で上記の設定を有効にし、起動中の PUBLISH_NAMESPACE 応答待ちでも REQUEST_UPDATE に応答できるようにした。
- `publish_all_tracks_acks_request_update_while_waiting_for_namespace` を追加し、relay が REQUEST_UPDATE の応答を待ってから PUBLISH_NAMESPACE へ応答する状況でも起動が完了することを固定した。修正前はタイムアウトし、修正後は成功することを確認した。
- 修正コミット `2126c0d` では、実リレーへの接続自体がタイムアウトした初回実行のあと、再実行と追加の手動実行の 2 回で、実リレー 21 件と補助テスト 7 件がすべて成功した。`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、push 時の `cargo test --workspace`、Client CI も成功した。
