# namespace メッセージの Full Track Name 長さとエラー分類を仕様に合わせる

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure) は、Track Namespace と Full Track Name の最大長を 4,096 バイトとし、超過を受信した場合は `FIELD_LENGTH_EXCEEDED` でセッションを閉じる MUST を定める。32 フィールドを超える (33 フィールド以上の) Track Namespace は `INVALID_TRACK_NAMESPACE` で閉じる。§12.2 (Session Termination Codes)
は、より具体的なコードが複数当てはまる場合の優先規則を定め、長さ超過を優先する。

現行実装は、NAMESPACE、NAMESPACE_DONE、PUBLISH_SKIPPED の prefix と suffix を合成する `combine_namespace` が `TrackNamespace::new` のすべてのエラーを `INVALID_TRACK_NAMESPACE` に変換するため、4,096 バイト超過の `FIELD_LENGTH_EXCEEDED` を失う。さらに PUBLISH_SKIPPED では、合成した namespace に track name を加えた Full Track Name の 4,096 バイト上限を検証していない。

## 現状

- `src/session/namespace.rs` の `combine_namespace` は `TrackNamespace::new` のエラーを一律に `SESSION_INVALID_TRACK_NAMESPACE` へ写す。`TrackNamespace::new` は 4,096 バイト超過に `FieldLengthExceeded`、32 フィールド超と空フィールドに `InvalidTrackNamespace` を返す。
- `Session::handle_peer_namespace`、`Session::handle_peer_namespace_done`、`Session::handle_peer_publish_skipped` は `combine_namespace` を使うため、NAMESPACE と NAMESPACE_DONE の合成 namespace の長さ超過も `INVALID_TRACK_NAMESPACE` になる。
- `Session::handle_peer_publish_skipped` は `msg.track_name` を検証せず、合成 namespace の長さだけを確認する。`Session::send_publish_skipped` も `Session::validate_outgoing_track_name` と `combine_namespace` は呼ぶが、`Session::validate_outgoing_full_track_name` に相当する Full Track Name の長さ検証を行わない。
- `tests/test_session/namespace.rs` の既存テストは、4,096 バイト超過と 33 フィールド超の優先順位を区別していない。

## 設計方針

- `combine_namespace` は `TrackNamespace::new` のエラー種別を保つ。`FieldLengthExceeded` は `SESSION_FIELD_LENGTH_EXCEEDED` に、`InvalidTrackNamespace` は `SESSION_INVALID_TRACK_NAMESPACE` に写す。両方が該当する場合は `TrackNamespace::new` の検証順に従って長さ超過を優先する。
- NAMESPACE、NAMESPACE_DONE、PUBLISH_SKIPPED の受信側と送信側で、合成後の Track Namespace と Full Track Name の長さを検証する。PUBLISH_SKIPPED の Full Track Name は、合成した Track Namespace のバイト長と Track Name のバイト長の合計で判定する。
- 送信 API は検証に失敗した場合、イベントの push と購読状態の更新を行わずにエラーを返す。
- 4,096 バイト超過と 33 フィールド超が同時に当てはまるケースの優先順位をテストで固定する。

## 完了条件

- NAMESPACE と NAMESPACE_DONE で、prefix と suffix の合成結果が 4,096 バイトを超える場合に `FIELD_LENGTH_EXCEEDED` でセッションを閉じること。
- 合成結果が 32 フィールドを超える (33 フィールド以上) 場合に `INVALID_TRACK_NAMESPACE` でセッションを閉じること。
- 32 フィールドを超え、かつ 4,096 バイトを超えるとき、`FIELD_LENGTH_EXCEEDED` を優先すること。
- PUBLISH_SKIPPED で、合成 namespace と track name の合計が 4,096 バイトを超える場合に、送受信の両方で `FIELD_LENGTH_EXCEEDED` とすること。track name が空の場合の検証は別 issue の対象とする。
- 上記の送信 API と受信 API のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Track Name が空の PUBLISH_SKIPPED の検証。Track Name の長さ 0 は §2.4.1 に従う別の検証で扱う。
- SUBSCRIBE、PUBLISH、FETCH など、namespace と track name を 1 つのメッセージで受ける Full Track Name の既存検証。
