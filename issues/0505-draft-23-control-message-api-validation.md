# decode 済み ControlMessage の API 経路で NAMESPACE と PUBLISH_SKIPPED を検証する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope) は、メッセージが許可しないパラメータを受信した場合に `INVALID_PARAMETER` でセッションを閉じる MUST を定める。§2.4.1 (Track Naming) は、Track Name が 0 バイトの場合に `PROTOCOL_VIOLATION` でセッションを閉じる MUST を定める。

`Session::recv_stream_message` は、ワイヤから decode 済みの `ControlMessage` を直接受け取れる。ワイヤ decode 経路はメッセージ本体の検証を行うが、`Session::handle_peer_namespace` は NAMESPACE のパラメータスコープを検証せず、`Session::handle_peer_publish_skipped` は Track Name が空でないことを検証しない。decode 済みメッセージを渡す API 経路で MUST の検証が抜ける。

## 現状

- `src/session/namespace.rs` の `Session::handle_peer_namespace` は、`NAMESPACE` の `msg.parameters` を検証せずに `NamespaceReceived` を発行する。送信側の `Session::send_namespace` は `NAMESPACE_ALLOWED_PARAMS` で `validate_scope` を呼んでいる。ワイヤ decode の `Namespace::decode_message_body` も同じ検証を持つ。
- `src/session/namespace.rs` の `Session::handle_peer_publish_skipped` は、`msg.track_name` の非空を検証せずに `PublishSkippedReceived` を発行する。送信側の `Session::send_publish_skipped` は `validate_outgoing_track_name` を呼んでいる。
- `src/session/core.rs` の `Session::validate_peer_track_name` は、受信 Track Name の非空を検証するための共通関数として存在する。
- `tests/test_message.rs` や `tests/test_session/namespace.rs` の既存テストは、ワイヤ decode 経路の検証を中心にし、`recv_stream_message` に手組みの `ControlMessage` を直接渡す経路の NAMESPACE パラメータと PUBLISH_SKIPPED Track Name を覆っていない。

## 設計方針

- `Session::handle_peer_namespace` の先頭で、`NAMESPACE_ALLOWED_PARAMS` に対して `MessageParameters::validate_scope` を呼ぶ。違反は `INVALID_PARAMETER` でセッションを閉じ、イベントを発行しない。
- `Session::handle_peer_publish_skipped` の先頭で、`Session::validate_peer_track_name` で Track Name の非空を検証する。空の場合は `PROTOCOL_VIOLATION` でセッションを閉じ、イベントを発行しない。
- 既存の `PUBLISH_SKIPPED` の重複と PUBLISH との競合の検証、および `NAMESPACE` の namespace 合成と状態検証の順序を保つ。値域や長さの検証は、それぞれの既存の検証箇所と重複させない。
- 送信側 API とワイヤ decode 側の検証と同じ結果になることをテストで確認する。

## 完了条件

- NAMESPACE に許可外のパラメータを含む `ControlMessage` を `Session::recv_stream_message` に渡した場合、`INVALID_PARAMETER` でセッションを閉じ、`NamespaceReceived` を発行しないこと。
- PUBLISH_SKIPPED の Track Name が空の `ControlMessage` を `Session::recv_stream_message` に渡した場合、`PROTOCOL_VIOLATION` でセッションを閉じ、`PublishSkippedReceived` を発行しないこと。
- 既存のワイヤ decode 経路の検証と送信 API の検証が変わらないこと。
- 上記の API 経路のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 他の ControlMessage の API 経路の検証。本 issue は NAMESPACE のパラメータと PUBLISH_SKIPPED の Track Name に限定する。
- decode 層の検証の変更。
