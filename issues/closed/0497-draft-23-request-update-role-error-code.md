# 権限のない sender からの REQUEST_UPDATE を UNEXPECTED_MESSAGE で閉じる

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) は、request の sender が REQUEST_UPDATE を送れること、および PUBLISH で確立された subscription では subscriber も REQUEST_UPDATE を送れることを定める。そのどちらにも当てはまらない REQUEST_UPDATE を受信した endpoint は `UNEXPECTED_MESSAGE` でセッションを閉じる MUST がある。

現行実装は、SUBSCRIBE 起点の subscription で publisher 側 (responder) から REQUEST_UPDATE を受信した場合と、FETCH の publisher 側 (responder) から REQUEST_UPDATE を受信した場合に、`ROLE_VIOLATION` でセッションを閉じる。これは §9.5 が定める終了コードと一致しない。

## 現状

- `src/session/subscription/recv.rs` の `Session::validate_subscription_request_update` は、SUBSCRIBE 起点の subscription で自側が subscriber (initiator) の場合に `ROLE_VIOLATION` の `SessionError` を返す。このケースは PUBLISH 起点の例外にも当てはまらないため、§9.5 の `UNEXPECTED_MESSAGE` の対象である。
- `src/session/fetch.rs` の `Session::validate_fetch_request_update` も、FETCH の publisher 側 (responder) から REQUEST_UPDATE を受信した場合に `ROLE_VIOLATION` を返す。FETCH には送信者側の拡張も無いため、同じく §9.5 の `UNEXPECTED_MESSAGE` の対象である。
- 既存テストでは、
  SUBSCRIBE 起点の不正送信者を `tests/test_session/subscription/request_update.rs` の `peer_request_update_from_publisher_on_subscribe_closes_session`、

  `tests/test_session/auth_token.rs` の `request_update_from_publisher_with_duplicate_tokens_closes_session` と `locally_terminated_subscription_update_with_duplicate_tokens_closes_session`、

  `tests/test_session/error_codes.rs` の `api_request_update_from_publisher_maps_to_role_violation` が `ROLE_VIOLATION` で確認している。
- FETCH 側は `tests/test_session/fetch/request_update.rs` の `terminated_fetch_rejects_late_request_update` が `ROLE_VIOLATION` を期待している。
  local subscriber が peer publisher から受けるため、
  これは不正送信者の回帰テストである。
  `Terminated` の有効な送信者からの受信による state 検証は `tests/test_session/auth_token.rs` の `request_update_for_terminated_fetch_with_duplicate_tokens_closes_session` が既に `UNEXPECTED_MESSAGE` で確認している。
- SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS、PUBLISH_NAMESPACE の namespace 系 request と TRACK_STATUS は、権限のない sender の REQUEST_UPDATE をすでに `UNEXPECTED_MESSAGE` で拒否している。

## 設計方針

- `validate_subscription_request_update` と `validate_fetch_request_update` の role 判定で、§9.5 の 2 つの許可ケースに当てはまらない受信を `UNEXPECTED_MESSAGE` にする。§12.2 の `ROLE_VIOLATION` は role 上許されないメッセージやフィールド一般に使えるが、§9.5 がこの受信を `UNEXPECTED_MESSAGE` と明示しているため、より具体的なそちらのコードを使う。
- PUBLISH 起点の subscription で publisher (initiator) から届く REQUEST_UPDATE と、subscriber (non-initiator) から届く REQUEST_UPDATE は従来どおり受理する。
- SUBSCRIBE 起点で self が publisher (responder) のときに subscriber (initiator) から届く REQUEST_UPDATE と、FETCH の requester (subscriber) から publisher (responder) に届く REQUEST_UPDATE も従来どおり受理する。
- パラメータの role 制限 (Range Filters を subscriber 以外が送る場合) は、終了コードの根拠が別なので別 issue で扱う。
- `validate_subscription_request_update`、`validate_fetch_request_update` の doc と、既存テストのコメントにある `ROLE_VIOLATION` / `PROTOCOL_VIOLATION` の記述を新しい分類に合わせて更新する。REQUEST_OK の role 違反テストなど、REQUEST_UPDATE 以外のテストは変更しない。

## 完了条件

- SUBSCRIBE 起点の subscription で publisher 側から届いた REQUEST_UPDATE を、`UNEXPECTED_MESSAGE` でセッションを閉じること。
- FETCH が `Established` の状態で、local subscriber が peer publisher から REQUEST_UPDATE を受け取った場合に、`UNEXPECTED_MESSAGE` でセッションを閉じること。`tests/test_session/fetch/request_update.rs` に `established_fetch_rejects_request_update_from_publisher` を追加して確認する。
- FETCH の publisher 側から届いた REQUEST_UPDATE を `UNEXPECTED_MESSAGE` で閉じること。既存の `terminated_fetch_rejects_late_request_update` は role 判定の回帰テストとして `UNEXPECTED_MESSAGE` に更新し、有効な送信者による Terminated の state 検証は `request_update_for_terminated_fetch_with_duplicate_tokens_closes_session` が担う。
- PUBLISH 起点の subscription で publisher と subscriber の双方から届く REQUEST_UPDATE が従来どおり受理されること。
- SUBSCRIBE 起点で subscriber (initiator) から publisher (responder) へ届く REQUEST_UPDATE、および FETCH の requester (subscriber) から publisher (responder) へ届く REQUEST_UPDATE が従来どおり受理されること。
- 上記の不正送信者ケースを確認する既存テストを更新すること。
  少なくとも `peer_request_update_from_publisher_on_subscribe_closes_session`、

  `request_update_from_publisher_with_duplicate_tokens_closes_session`、

  `locally_terminated_subscription_update_with_duplicate_tokens_closes_session`、

  `api_request_update_from_publisher_maps_to_unexpected_message`、

  `terminated_fetch_rejects_late_request_update` を `UNEXPECTED_MESSAGE` に合わせて更新する。
  `tests/test_session/subscription/request_update.rs` の REQUEST_OK の role 違反テストは変更しない。

- 上記のケースを追加または更新したテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Range Filters の送信者制限とその終了コード。
- REQUEST_UPDATE のパラメータ値域の検証。
- SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS、PUBLISH_NAMESPACE、TRACK_STATUS の REQUEST_UPDATE の role 判定。これらは既存の `UNEXPECTED_MESSAGE` を維持し、本 issue では変更しない。
- `Terminated` の FETCH へ遅れて届く REQUEST_UPDATE の state 検証。有効な送信者からの受信は既存の `request_update_for_terminated_fetch_with_duplicate_tokens_closes_session` で確認し、state 検証そのものは変更しない。不正な送信者からの受信は role 判定を先に返す。
