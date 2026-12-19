# PUBLISH の TRACK_PROPERTY_FILTER を評価して通過しない Track を送らない

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §3.3.2 (Range Filters) は、TRACK_PROPERTY_FILTER を満たさない PUBLISH は転送されず、その Object も転送されないと定める。§3.6.1 (Filtering SUBSCRIBE_TRACKS) は、SUBSCRIBE_TRACKS が TRACK_PROPERTY_FILTER を使って namespace 内の Track を選別すると定める。

現行の `Session::send_publish` は、SUBSCRIBE_TRACKS_ID が対応する local の SUBSCRIBE_TRACKS に TRACK_PROPERTY_FILTER があっても、PUBLISH の Track Properties でフィルタを評価せずに送出する。`Session::send_publish` の rustdoc はフィルタ不通過時に `LocalFilterMismatch` を返すと説明しているが、実装に `MessageParameters::track_property_filter_passes` の呼び出しがない。

## 現状

- `src/session/subscription/send.rs` の `Session::send_publish` は、`SUBSCRIBE_TRACKS_ID` を `record_outgoing_subscribe_tracks_publish` で検証するが、`TrackSubscription` が持つ TRACK_PROPERTY_FILTER を使った評価を行わない。
- `Session::send_publish` は Request ID を発行し、`register_subscription` と `insert_alias_holder` を行った後に `record_outgoing_subscribe_tracks_publish` を呼ぶ。この関数は `TrackSubscription::sent_published` を更新する。フィルタ評価をこの位置に追加すると、不通過時にも Request ID、subscription、alias、`sent_published` が残る。
- `record_outgoing_subscribe_tracks_publish` は、自側が `TrackRole::Publisher` の TrackSubscription に限って Track Namespace prefix の一致、PUBLISH_SKIPPED 後の PUBLISH、同じ Track の重複 PUBLISH を検証し、違反時に `SESSION_PROTOCOL_VIOLATION` を返す。自側が `Subscriber` の TrackSubscription は検証対象外として `Ok`
    を返す。フィルタ評価をこの検証より前に置くと、prefix 不一致や重複 PUBLISH の違反が `LocalFilterMismatch` に置き換わる。
- `Session::send_publish` は、対応する SUBSCRIBE_TRACKS が `INCLUDE_PROPERTIES=0` の場合に、メッセージへ載せる Track Properties を `retain_msf_compression` で空化する。TRACK_PROPERTY_FILTER は元の Track Properties を対象にするため、空化後の値で評価してはならない。
- `src/message_parameter.rs` の `MessageParameters::track_property_filter_passes` は実装済みで、単体テストも存在するが、`src/session/` から呼ばれていない。
- `Session::send_publish` の rustdoc は、フィルタ不通過時に `LocalFilterMismatch` を返すとする動作を説明している。実装はその動作をしない。
- 関連する [0432](closed/0432-add-moq-sub-subscribe-tracks.md) は SUBSCRIBE_TRACKS の送信と受信を実装したが、PUBLISH の送信側フィルタ評価を扱っていない。

## 設計方針

- `Session::send_publish` は、`SUBSCRIBE_TRACKS_ID` があり、対応する自側の `TrackSubscription` があり、その `my_role` が `TrackRole::Publisher` である場合だけ、その `TRACK_PROPERTY_FILTER` を Track Properties に対して評価する。`SUBSCRIBE_TRACKS_ID` がない、対応する要求がない、または自側が `Subscriber` の場合は、フィルタ評価を行わず既存どおり通常の PUBLISH
    として扱う。自側が `Subscriber` の TrackSubscription に `LocalFilterMismatch` を返すようにはしない。
- フィルタ評価の対象では、Track Namespace prefix の一致、PUBLISH_SKIPPED 後の PUBLISH、同じ Track の重複 PUBLISH を、状態を変更しない検証としてフィルタ評価より先に行う。これらの違反は既存どおり `SESSION_PROTOCOL_VIOLATION` を返し、`LocalFilterMismatch` に置き換えない。検証は `record_outgoing_subscribe_tracks_publish` から状態を変更しない検証を分離し、`sent_published` の更新は従来の位置で行う。
- `Session::send_publish` の検証順序は、既存のパラメータ検証 (スコープ、FILL、Range Filters、GROUP_ORDER、LOCATION_FILTER、PAUSED) → Track Properties 検証 → 接続検証 → TRACK_PROPERTY_FILTER 評価 → Request ID 発行と状態登録とする。不正な PAUSED はフィルタ評価より先に拒否し、Track Properties の不正は接続違反やフィルタ不通過より先に拒否する。
- フィルタ評価は、Track Properties の検証と上記の接続検証が完了し、まだ request ID を発行していない時点で行う。`register_subscription`、alias の登録、`record_outgoing_subscribe_tracks_publish` による `sent_published` の更新より前に置く。評価には、`INCLUDE_PROPERTIES=0` で Track Properties を空化する前のアプリ入力の値を使う。
- フィルタを通過しない場合は、イベントの push、subscription の登録、Request ID の消費、alias と `sent_published` の更新を行わずに `SendRequestError::LocalFilterMismatch` を返す。セッションは閉じない。
- Track Properties の検証とフィルタ評価の順序を、Track Properties の不正とフィルタ不通過が同時に当てはまる場合の結果を含めてテストで固定する。
- rustdoc の説明を実装に合わせて更新する。

## 完了条件

- SUBSCRIBE_TRACKS に TRACK_PROPERTY_FILTER があり、送信する PUBLISH の Track Properties がフィルタを満たさない場合に、PUBLISH が送出されず `LocalFilterMismatch` が返ること。
- フィルタを満たす PUBLISH は従来どおり送出されること。
- フィルタ不通過時、Request ID と subscription の状態が作られないこと。
- フィルタ不通過時に、Track Alias の登録と `TrackSubscription::sent_published` が変更されないこと。
- prefix 不一致、PUBLISH_SKIPPED 後の PUBLISH、同じ Track の重複 PUBLISH とフィルタ不通過が同時に当てはまる場合、既存の `SESSION_PROTOCOL_VIOLATION` が優先され `LocalFilterMismatch` にならないこと。
- 自側が `Subscriber` の TrackSubscription に対する `SUBSCRIBE_TRACKS_ID` 付き PUBLISH は、フィルタを満たさない Track Properties でも通常の PUBLISH として扱われ、`LocalFilterMismatch` を返さないこと。
- Track Properties の検証違反とフィルタ不通過が同時に当てはまる場合は、Track Properties の検証エラーが先に返ること。
- `INCLUDE_PROPERTIES=0` の SUBSCRIBE_TRACKS で、空化前の Track Properties がフィルタを満たせば PUBLISH が送出され、空化後の値で誤って不通過にならないこと。
- `SUBSCRIBE_TRACKS_ID` が無い PUBLISH と、対応する要求が無い PUBLISH の既存挙動が変わらないこと。
- フィルタ通過、不通過、対応要求なし、`INCLUDE_PROPERTIES=0`、接続検証との優先順位、Subscriber の TrackSubscription、Track Properties 検証との優先順位のテストがあること。既存の `subscribe_tracks_rejects_duplicate_publish` と `subscribe_tracks_rejects_publish_after_skipped` は、フィルタ付きで優先順位を確認するケースを追加するか、同等の新規テストを設けること。
- 不正な PAUSED とフィルタ不通過が同時に当てはまる場合に、PAUSED の検証エラーが先に返ること。
  Track Properties 不正と接続違反が同時に当てはまる場合に、Track Properties の検証エラーが先に返ること。
  接続違反の失敗時に PUBLISH の `SendRequest` イベントが発行されず、次の Request ID の subscription が作られず、`sent_published` が変化しないこと、セッションが Closing になることをテストで確認すること。
  接続違反はセッションを閉じるため Track Alias の再利用は公開 API で観測できないが、Request ID 発行と状態登録より前に検証される。
  Track Alias の非作成はフィルタ不通過の再利用テストで確認する。
- 上記のテスト名として、フィルタ通過・不通過・`INCLUDE_PROPERTIES=0`・prefix 不一致優先・重複優先・PUBLISH_SKIPPED 優先・Subscriber 非適用・Track Properties 不正優先を区別できる名前にすること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の受信側で PUBLISH_SKIPPED を送る判断。PUBLISH_SKIPPED はアプリが送る API の対象である。
- TRACK_PROPERTY_FILTER を PUBLISH に直接含めること。
- 自側が `Subscriber` の TrackSubscription への PUBLISH を新たに拒否すること。既存どおり通常の PUBLISH として扱う。
