# namespace-scoped request の REDIRECT の Track Name を空として検証する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT) は、SUBSCRIBE_NAMESPACE、PUBLISH_NAMESPACE、SUBSCRIBE_TRACKS などの namespace-scoped request に対する REDIRECT Error Detail では Track Name が意味を持たず、空でなければならないと定める。空でない Track Name を含む REDIRECT を受信した場合は `INVALID_FIELD` でセッションを閉じる MUST がある。§12.3
(Request Error Codes) も REDIRECT の適用先を定める。

現行実装は request の種類を見ずに Track Name を track-scoped の規則で検証するため、仕様に従った空の Track Name の REDIRECT を `PROTOCOL_VIOLATION` で拒否し、逆に namespace-scoped request に空でない Track Name を含む不正な REDIRECT を受理する。送信側も有効な REDIRECT を送出できない。

## 現状

- `src/session/core.rs` の `Session::validate_peer_redirect` は、REDIRECT の Track Name を一律に `message::common::validate_track_name` へ渡し、空を拒否する。
- `src/session/core.rs` の `Session::send_request_error` は、REDIRECT Error Detail の Track Name が空のとき、request の種類に関係なく `Session::validate_outgoing_track_name` で拒否する。
- `src/message.rs` の REDIRECT のコメントと `Session::validate_peer_redirect` のコメントは、namespace-scoped request の規格を認識しつつ、本ライブラリが track-scoped request の 4 種だけを送るという誤った前提に基づいている。
- `tests/test_session/request_stream.rs` の `redirect_empty_track_name_for_subscribe_closes_session` は track-scoped request の空 Track Name を拒否するテストとしては正しい。`redirect_nonempty_track_name_for_subscribe_accepted` と `redirect_nonempty_track_name_for_fetch_accepted` は track-scoped
  request の受理を固定している。namespace-scoped request の REDIRECT を扱うテストはない。

## 設計方針

- 追跡中の request では、REDIRECT の Track Name を検証する前に request の種類を特定し、namespace-scoped request か track-scoped request かを判定する。
- `Session::validate_peer_redirect` は `Session::handle_peer_request_error` で `Session::locate_request` より前に呼ばれている。追跡されていない request では種別が取れず、Track Name の空・非空を決められない。この場合は (a) REDIRECT の必須 Detail の欠落 (`MALFORMED_MESSAGE`) と Connect URI の role 違反 (`ROLE_VIOLATION`) を検証してから
  `UNEXPECTED_MESSAGE` にする、または (b) すべての REDIRECT 検証をスキップして `UNEXPECTED_MESSAGE` を優先する、のどちらにするかを決める。本 issue は既存の必須 Detail と role の検証順を維持する案 (a) を採用し、Track Name の検証はスキップする。
- namespace-scoped request の REDIRECT では Track Name が空であることを必須とし、空でない場合は `INVALID_FIELD` でセッションを閉じる。track-scoped request の REDIRECT では既存どおり Track Name の非空を検証する。
- `Session::send_request_error` でも request の種類に応じて同じ条件を検証し、不正な REDIRECT を送出できないようにする。
- エラーの `INVALID_FIELD` は §9.4.2.1 の MUST に対応させる。track-scoped request の空 Track Name は §2.4.1 (Track Name) の `PROTOCOL_VIOLATION` のままとし、この区別をテストで固定する。

## 完了条件

- SUBSCRIBE_NAMESPACE、PUBLISH_NAMESPACE、SUBSCRIBE_TRACKS の各 REDIRECT について、空の Track Name を受理し、空でない Track Name を `INVALID_FIELD` で拒否すること。
- SUBSCRIBE、PUBLISH、FETCH、TRACK_STATUS の各 REDIRECT について、空の Track Name を拒否し、空でない Track Name を受理すること。
- 送信側 `Session::send_request_error` が上記と同じ条件を適用し、不正な REDIRECT をイベントとして積まないこと。
- 追跡されていない request への REQUEST_ERROR でも、REDIRECT の必須 Detail の欠落や Connect URI の role 違反が `UNEXPECTED_MESSAGE` より優先して検証されること。
- 追跡されていない request の REDIRECT では Track Name の検証を行わず、必須 Detail と role の検証が通った後に `UNEXPECTED_MESSAGE` となること。
- 上記をワイヤ decode 経由と直接 `Session` API 呼び出しの両方でテストすること。
- `src/message.rs` と `src/session/core.rs` の track-scoped request を前提にした REDIRECT のコメントを、request 種別に応じた検証へ更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- REQUEST_ERROR のその他の Error Detail の検証。REDIRECT の Track Name の規則に限定する。
- アプリが REDIRECT の移動先へ実際に再接続する処理。
