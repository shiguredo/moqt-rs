# namespace メッセージの Full Track Name 長さとエラー分類を仕様に合わせる

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure) は、Track Namespace と Full Track Name の最大長を 4,096 バイトとし、超過を受信した場合は `FIELD_LENGTH_EXCEEDED` でセッションを閉じる MUST を定める。32 フィールドを超える (33 フィールド以上の) Track Namespace は `INVALID_TRACK_NAMESPACE` で閉じる。§12.2 (Session Termination Codes)
  は、複数のコードが当てはまる場合に `DELTA_ENCODING_OVERFLOW` または `FIELD_LENGTH_EXCEEDED` を他のコードより優先すると定める。

現行実装は、NAMESPACE、NAMESPACE_DONE、PUBLISH_SKIPPED の prefix と suffix を合成する `combine_namespace` が `TrackNamespace::new` のすべてのエラーを `INVALID_TRACK_NAMESPACE` に変換するため、4,096 バイト超過の `FIELD_LENGTH_EXCEEDED` を失う。さらに PUBLISH_SKIPPED では、合成した namespace に track name を加えた Full Track Name の 4,096 バイト上限を検証していない。

## 現状

- `src/session/namespace.rs` の `combine_namespace` は `TrackNamespace::new` のエラーを一律に `SESSION_INVALID_TRACK_NAMESPACE` へ写す。`TrackNamespace::new` は 4,096 バイト超過に `FieldLengthExceeded`、32 フィールド超と空フィールドに `InvalidTrackNamespace` を返す。
- `Session::handle_peer_namespace`、`Session::handle_peer_namespace_done`、`Session::handle_peer_publish_skipped` は `combine_namespace` を使うため、NAMESPACE と NAMESPACE_DONE の合成 namespace の長さ超過も `INVALID_TRACK_NAMESPACE` になる。
- `Session::handle_peer_publish_skipped` は `msg.track_name` の Full Track Name 長を検証せず、合成 namespace の長さだけを確認する。`Session::send_publish_skipped` も `Session::validate_outgoing_track_name` と `combine_namespace` は呼ぶが、Full Track Name の長さ検証を行わない。
- `tests/test_session/namespace.rs` の既存テストは、4,096 バイト超過と 33 フィールド超の優先順位を区別していない。

## 設計方針

- `combine_namespace` は `TrackNamespace::new` のエラー種別を保つ。`FieldLengthExceeded` は `SESSION_FIELD_LENGTH_EXCEEDED` に、`InvalidTrackNamespace` は `SESSION_INVALID_TRACK_NAMESPACE` に写す。NAMESPACE と NAMESPACE_DONE では、合成後の Track Namespace の長さとフィールド数をこの写像で検証する。
- PUBLISH_SKIPPED では、合成後の Track Namespace に加えて Full Track Name の長さを検証する。Track Name が空でないことを既存どおり確認した後、`prefix.byte_length() + suffix.byte_length() + track_name.len()` を、`TrackNamespace::new` によるフィールド数・空フィールド検証より前に判定する。4,096 バイトを超える場合は、33 フィールド以上や空フィールドが同時に当てはまっても
    `FIELD_LENGTH_EXCEEDED` を返す。4,096 バイトちょうどは許容し、長さの計算にフィールド数や長さを表す varint のバイト数は含めない。
- 4,096 バイト以下で、合成 namespace が 33 フィールド以上または空フィールドを含む場合は `INVALID_TRACK_NAMESPACE` とする。Full Track Name の長さを判定した後に、`TrackNamespace::new` と `validate_full_track_name` で構造と長さを確定する。
- 受信側の検証は、NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED の対象購読が `Established` であることを確認した後に行う。送信側の検証は、既存のロール・状態・対応 NAMESPACE の確認後に行う。状態・ロール違反の既存エラーは長さ検証より優先し、その挙動は変更しない。
- 検証に失敗した場合、送信 API はイベントの push と `sent_suffixes` / `sent_skipped` の更新を行わずにエラーを返す。受信側も `NamespaceReceived` / `NamespaceDoneReceived` / `PublishSkippedReceived` の発行と `received_namespaces` / `received_skipped` の更新を行わない。
- `send_namespace_done` は、対応する NAMESPACE が送信済みであることを確認してから `combine_namespace` を呼ぶ既存の順序を維持する。対応 NAMESPACE は送信時に検証済みであるため、この経路の長さエラーは防御的な確認であり、送信 API の長さ検証テストは `send_namespace` と `send_publish_skipped` を対象にする。
- 本 issue は、NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED の suffix が単体で `TrackNamespace::new` を通過する受信と、既存の事前条件を満たす送信 API 呼び出しを対象にする。decode 層の suffix 検証や状態・ロール確認の順序は変更しない。それらが長さ検証より先にエラーになるケースは本 issue の対象外とする。
- Track Name が空の PUBLISH_SKIPPED は [0505](0505-draft-23-control-message-api-validation.md) の範囲とする。本 issue の Full Track Name 長の完了条件は Track Name が空でない場合に限る。
- 本 issue では Track Name が空であることの検証を追加しない。受信 API で空 Track Name の PUBLISH_SKIPPED が届いた場合の扱いは 0505 の実装に委ね、本 issue の長さ検証テストの対象外とする。

## 完了条件

- NAMESPACE と NAMESPACE_DONE の受信で、suffix が単体で妥当かつ購読が `Established` のとき、合成結果が 4,096 バイトを超える場合に `FIELD_LENGTH_EXCEEDED` でセッションを閉じること。
- 合成結果が 32 フィールドを超える (33 フィールド以上) 場合に `INVALID_TRACK_NAMESPACE` でセッションを閉じること。
- 32 フィールドを超え、かつ 4,096 バイトを超えるとき、`FIELD_LENGTH_EXCEEDED` を優先すること。
- 合成結果が 4,096 バイトちょうど、かつ 32 フィールド以下のとき受理すること。
- `send_namespace` で合成結果が 4,096 バイトを超える場合は `SESSION_FIELD_LENGTH_EXCEEDED`、33 フィールド以上で 4,096 バイト以下の場合は `SESSION_INVALID_TRACK_NAMESPACE` を返し、`sent_suffixes` と `SendOnStream` を変更しないこと。
- PUBLISH_SKIPPED で、Track Name が空でなく、合成 namespace と Track Name の合計が 4,096 バイトを超える場合に、送受信の両方で `FIELD_LENGTH_EXCEEDED` とすること。33 フィールド以上でも Full Track Name が 4,096 バイトを超える場合は `FIELD_LENGTH_EXCEEDED` を優先し、4,096 バイト以下で 33 フィールド以上の場合は `INVALID_TRACK_NAMESPACE` とすること。
- 送信側 `send_publish_skipped` の長さエラー時に `sent_skipped` と `SendOnStream` が変更されず、受信側 `handle_peer_publish_skipped` の長さエラー時に `received_skipped` と `PublishSkippedReceived` が変更されないこと。
- 上記の送信 API と受信 API のテストがあること。NAMESPACE / NAMESPACE_DONE の送受信、PUBLISH_SKIPPED の送受信、4,096 バイト境界、33 フィールドとの競合、送信失敗時の `sent_suffixes` / `sent_skipped` とイベント非変更、受信失敗時の `received_namespaces` / `received_skipped` とイベント非変更を含めること。`send_namespace_done` の送信側は対応 NAMESPACE の存在確認が優先されるため、長さエラーのテスト対象にしない。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Track Name が空の PUBLISH_SKIPPED の検証。Track Name の長さ 0 は [0505](0505-draft-23-control-message-api-validation.md) で扱う。
- suffix 自体の decode 層の検証順序、および購読の状態・ロール確認より前に合成後の長さ検証を行うこと。decode 層の変更や、`Established` でない購読への NAMESPACE のエラーコードは本 issue で扱わない。
- `send_namespace_done` で対応 NAMESPACE が存在しない場合の長さ検証。既存の対応 NAMESPACE 確認を優先する。
- SUBSCRIBE、PUBLISH、FETCH など、namespace と track name を 1 つのメッセージで受ける Full Track Name の既存検証。
