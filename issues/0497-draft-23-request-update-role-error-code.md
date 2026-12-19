# 権限のない sender からの REQUEST_UPDATE を UNEXPECTED_MESSAGE で閉じる

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) は、request の sender が REQUEST_UPDATE を送れること、および PUBLISH で確立された subscription では subscriber も REQUEST_UPDATE を送れることを定める。そのどちらにも当てはまらない REQUEST_UPDATE を受信した endpoint は `UNEXPECTED_MESSAGE` でセッションを閉じる MUST がある。

現行実装は、SUBSCRIBE 起点の subscription で publisher 側 (responder) から REQUEST_UPDATE を受信した場合と、FETCH の publisher 側 (responder) から REQUEST_UPDATE を受信した場合に、`ROLE_VIOLATION` でセッションを閉じる。これは §9.5 が定める終了コードと一致しない。

## 現状

- `src/session/subscription/recv.rs` の `Session::validate_subscription_request_update` は、SUBSCRIBE 起点の subscription で自側が subscriber (initiator) の場合に `ROLE_VIOLATION` の `SessionError` を返す。このケースは PUBLISH 起点の例外にも当てはまらないため、§9.5 の `UNEXPECTED_MESSAGE` の対象である。
- `src/session/fetch.rs` の `Session::validate_fetch_request_update` も、FETCH の publisher 側 (responder) から REQUEST_UPDATE を受信した場合に `ROLE_VIOLATION` を返す。FETCH には送信者側の拡張も無いため、同じく §9.5 の `UNEXPECTED_MESSAGE` の対象である。
- `tests/test_session/subscription/request_update.rs` と `tests/test_session/fetch/` の既存テストは、role 違反の終了コードとして `ROLE_VIOLATION` を期待している。

## 設計方針

- `validate_subscription_request_update` と `validate_fetch_request_update` の role 判定で、§9.5 の 2 つの許可ケースに当てはまらない受信を `UNEXPECTED_MESSAGE` にする。§12.2 の `ROLE_VIOLATION` は role 上許されないメッセージやフィールド一般に使えるが、§9.5 がこの受信を `UNEXPECTED_MESSAGE` と明示しているため、より具体的なそちらのコードを使う。
- PUBLISH 起点の subscription で publisher (initiator) から届く REQUEST_UPDATE と、subscriber (non-initiator) から届く REQUEST_UPDATE は従来どおり受理する。
- パラメータの role 制限 (Range Filters を subscriber 以外が送る場合) は、終了コードの根拠が別なので別 issue で扱う。

## 完了条件

- SUBSCRIBE 起点の subscription で publisher 側から届いた REQUEST_UPDATE を、`UNEXPECTED_MESSAGE` でセッションを閉じること。
- FETCH の publisher 側から届いた REQUEST_UPDATE を、`UNEXPECTED_MESSAGE` でセッションを閉じること。
- PUBLISH 起点の subscription で publisher と subscriber の双方から届く REQUEST_UPDATE が従来どおり受理されること。
- 既存テストの期待値を更新し、上記のケースを追加すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Range Filters の送信者制限とその終了コード。
- REQUEST_UPDATE のパラメータ値域の検証。
