# Reason Phrase の不正 UTF-8 に使う終了コードを確定する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §8.5 (Reason Phrase Structure) は、Reason Phrase の Value を UTF-8 文字列と定める。一方で、Reason Phrase の値が UTF-8 として不正であった場合に使うセッション終了コードは、§8.5 にも §12.2 にも明示されていない。

現行実装は、Reason Phrase の decode で不正な UTF-8 を `MessageError::ProtocolViolation` に写し、I/O 層の `session_error_code` が `MessageError::session_termination_code` を通じて `SESSION_PROTOCOL_VIOLATION` を返す。ただし `ProtocolViolation` は「より具体的なコードが無い」場合に使う汎用コードであり、制御メッセージを解釈できない場合に使う
`MALFORMED_MESSAGE` との関係が明確でない。Reason Phrase の UTF-8 不正を、どの終了コードで扱うかを決め、コード、テスト、doc を一致させる。

## 現状

- `src/message.rs` の `ReasonPhrase::decode_from` は、Value のバイト列を `str::from_utf8` で検証し、失敗時に `MessageError::ProtocolViolation("reason phrase is not valid UTF-8")` を返す。
- `src/error.rs` の `MessageError::session_termination_code` は `ProtocolViolation` を `SESSION_PROTOCOL_VIOLATION` に写す。`crates/tokio-moq/src/error.rs` の `session_error_code` は、制御メッセージの decode 失敗に対してこの値を使用する。`ReasonPhrase::decode_from` の失敗は `ControlMessage::decode` の段階で起きるため、decode
  済みの `ControlMessage` を受け取る `Session` には不正な Reason Phrase が渡らない。
- Reason Phrase の長さが 1024 バイトを超える場合は `MessageError::ReasonPhraseTooLong` であり、`SESSION_FIELD_LENGTH_EXCEEDED` で閉じる。この終了コードは §8.5 の MUST に基づいている。
- `tests/test_message.rs` の Reason Phrase のテストは、1024 バイトの境界と長さ超過を固定しているが、不正な UTF-8 を decode して終了コードを確認するテストはない。
- `ReasonPhrase::decode_from` は `REQUEST_ERROR` と `PUBLISH_DONE` の Reason Phrase で使われ、複数の制御メッセージに影響する。

## 設計方針

- Reason Phrase の Value が UTF-8 として不正な場合は、制御メッセージを解釈できないものとして `MessageError::MalformedMessage` を使い、I/O 層の `session_error_code` が `SESSION_MALFORMED_MESSAGE` (0x300) を返すようにする。§12.2 の `MALFORMED_MESSAGE` は「制御メッセージを解析できない、または必須要素が欠けている」場合に使うコードであり、不正な UTF-8 の Reason Phrase に該当する。
- 1024 バイトを超える Reason Phrase を `FIELD_LENGTH_EXCEEDED` で閉じる既存の MUST は維持する。
- 既存の `ProtocolViolation` を使う他の制御メッセージの検証は変えない。Reason Phrase の UTF-8 検証だけを対象にする。
- `ReasonPhrase::decode_from` の doc と、`MessageError` からセッション終了コードへの写像のコメントを、新しい分類に合わせる。
- 不正な UTF-8 を含む Reason Phrase を、置換文字に直して受理する方針は採らない。仕様が UTF-8 文字列を求めるため、decode を失敗させる。

## 完了条件

- `REQUEST_ERROR` と `PUBLISH_DONE` の Reason Phrase に不正な UTF-8 を含むメッセージの decode が `MessageError::MalformedMessage` を返し、`MessageError::session_termination_code` と `crates/tokio-moq/src/error.rs` の `session_error_code` が `SESSION_MALFORMED_MESSAGE` (0x300) を返すこと。
- 1024 バイトを超える Reason Phrase が、従来どおり `ReasonPhraseTooLong` と `SESSION_FIELD_LENGTH_EXCEEDED` になること。
- 正当な UTF-8 の Reason Phrase が従来どおり受理されること。
- 不正な UTF-8 の Reason Phrase を扱うテストが、メッセージ decode と I/O 層の終了コードの両方を確認すること。
- Reason Phrase の UTF-8 不正に関する doc とコメントが、新しい分類と一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- `MOQT_IMPLEMENTATION` など、Reason Phrase 以外の UTF-8 文字列の終了コード。
- Reason Phrase の長さ上限の変更。
- Reason Phrase の内容のサニタイズやログ出力の扱い。
