# SETUP 待ちにも制御メッセージ応答タイムアウトを適用する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §15.6 (Timeouts) は、実装が、peer が期待した時間内にデータを送らないことによる資源枯渇を防ぐため、タイムアウトを設けることを勧める。§12.2 (Session Termination Codes) の `CONTROL_MESSAGE_TIMEOUT` は、peer が制御メッセージへの応答に時間がかかりすぎた場合にセッションを閉じるコードを定義する。

現行の Session は、制御メッセージ応答待ちのタイムアウトを `Session::set_control_message_timeout_ms` で設定できる。しかし、期限は request の応答待ちにだけ登録され、セッション開始後に peer の SETUP を待っている状態には適用されない。`Session` は `LocalSetupSent` のまま peer SETUP を待ち続け、設定した制御メッセージ応答タイムアウトが働かない。

## 現状

- `src/session/core.rs` の `Session` は、生成時に自側 SETUP を送るイベントを積み、状態を `SessionState::LocalSetupSent` にする。peer の SETUP は `Session::recv_control` から `Session::handle_peer_setup` へ渡され、そこで状態を `Established` にする。
- `Session::set_control_message_timeout_ms` は `timing.control_message_timeout_ms` を設定するが、`timing.control_message_deadlines` は `request_id` をキーとするマップであり、`Session::start_control_message_deadline` は request の応答待ちにだけ登録される。
- `Session::tick` は `control_message_deadlines` の期限を評価し、満了時に `SESSION_CONTROL_MESSAGE_TIMEOUT` でセッションを閉じる。SETUP 待ちの期限を表す状態は走査されない。
- `Session::control_message_timeout_ms` の doc は「制御メッセージ応答待ちタイムアウト」と説明するが、SETUP 待ちを含むかどうかは明記されていない。
- `tests/test_session` の制御メッセージタイムアウトのテストは request の応答待ちを対象にしており、peer SETUP 未受信の状態で期限を進めるテストはない。

## 設計方針

- `control_message_timeout_ms` が設定されている場合、peer SETUP を受信するまでの期限を、同じ設定値で管理する。SETUP 待ちの期限は request の deadline と同じ tick で評価し、満了時に `SESSION_CONTROL_MESSAGE_TIMEOUT` でセッションを閉じる。
- 期限の起点は、timeout が設定され、かつ Session が `LocalSetupSent` で peer SETUP を受信していない時点で、最初に観測した tick とする。timeout が None の場合は期限を設けない。既存の request の deadline と同じく、設定変更後に既に開始済みの期限は変更しない。
- peer SETUP を受信して `Established` になったら、SETUP 待ちの期限を解除する。
- 既存の request の応答待ちの deadline と、同じ tick で複数の期限が満了した場合の優先順位 (`control → data_stream → goaway`) を維持する。SETUP 待ちは control に含め、request の deadline と同じ `SESSION_CONTROL_MESSAGE_TIMEOUT` を使う。
- `Session::control_message_timeout_ms` と `Session::set_control_message_timeout_ms` の doc に、SETUP 待ちにも適用されることを明記する。
- 既定値は現行どおり None のままにする。アプリが SETUP 待ちの上限を必要とする場合に設定する。

## 完了条件

- `set_control_message_timeout_ms` に値を設定し、peer SETUP を受信せずに tick を進めると、期限満了時に `CloseSession` が `SESSION_CONTROL_MESSAGE_TIMEOUT` で発行されること。
- 期限前に peer SETUP を受信した場合は、その後に tick を進めても SETUP 待ちを理由にセッションが閉じないこと。
- `set_control_message_timeout_ms(None)` の場合は、peer SETUP が未受信でも SETUP 待ちを理由にセッションが閉じないこと。
- 既存の request の応答待ちの制御メッセージタイムアウトと、複数の期限を同じ tick で評価する順序が変わらないこと。
- `Session::control_message_timeout_ms` と `Session::set_control_message_timeout_ms` の doc が SETUP 待ちを含むことを説明していること。
- 上記のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- `control_message_timeout_ms` の既定値を変更すること。
- GOAWAY 後の drain や request stream の GOAWAY の期限の変更。
- トランスポート層の QUIC / TCP 接続確立のタイムアウト。
