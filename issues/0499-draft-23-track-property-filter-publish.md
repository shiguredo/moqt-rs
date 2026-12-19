# PUBLISH の TRACK_PROPERTY_FILTER を評価して通過しない Track を送らない

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §3.3.2 (Track Filters) は、TRACK_PROPERTY_FILTER を満たさない PUBLISH を転送してはならないと定める。§3.6.1 (Filtering SUBSCRIBE_TRACKS) は、SUBSCRIBE_TRACKS が TRACK_PROPERTY_FILTER を使って namespace 内の Track を選別すると定める。

現行の `Session::send_publish` は、SUBSCRIBE_TRACKS_ID が対応する local の SUBSCRIBE_TRACKS に TRACK_PROPERTY_FILTER があっても、PUBLISH の Track Properties でフィルタを評価せずに送出する。`Session::send_publish` の rustdoc はフィルタ不通過時に `LocalFilterMismatch` を返すと説明しているが、実装に `MessageParameters::track_property_filter_passes` の呼び出しがない。

## 現状

- `src/session/subscription/send.rs` の `Session::send_publish` は、`SUBSCRIBE_TRACKS_ID` を `record_outgoing_subscribe_tracks_publish` で検証するが、`TrackSubscription` が持つ TRACK_PROPERTY_FILTER を使った評価を行わない。
- `Session::send_publish` は Request ID を発行し、`register_subscription` と `insert_alias_holder` を行った後に `record_outgoing_subscribe_tracks_publish` を呼ぶ。この関数は `TrackSubscription::sent_published` を更新する。フィルタ評価をこの位置に追加すると、不通過時にも Request ID、subscription、alias、`sent_published` が残る。
- `record_outgoing_subscribe_tracks_publish` は、`TrackSubscription::my_role == TrackRole::Publisher` であること、Track Namespace prefix の一致、PUBLISH_SKIPPED 後の PUBLISH、同じ Track の重複 PUBLISH を検証し、違反時に `SESSION_PROTOCOL_VIOLATION` を返す。フィルタ評価をこの検証より前に置くと、prefix 不一致や重複 PUBLISH の違反が `LocalFilterMismatch` に置き換わる。
- `Session::send_publish` は、対応する SUBSCRIBE_TRACKS が `INCLUDE_PROPERTIES=0` の場合に、メッセージへ載せる Track Properties を `retain_msf_compression` で空化する。TRACK_PROPERTY_FILTER は元の Track Properties を対象にするため、空化後の値で評価してはならない。
- `src/message_parameter.rs` の `MessageParameters::track_property_filter_passes` は実装済みで、単体テストも存在するが、`src/session/` から呼ばれていない。
- `src/session/subscription/send.rs` の `Session::send_publish` の rustdoc は、フィルタ不通過時に `LocalFilterMismatch` を返すとする動作を説明している。実装はその動作をしない。
- 関連する [0432](closed/0432-add-moq-sub-subscribe-tracks.md) は SUBSCRIBE_TRACKS の送信と受信を実装したが、PUBLISH の送信側フィルタ評価を扱っていない。

## 設計方針

- `Session::send_publish` は、`SUBSCRIBE_TRACKS_ID` に対応する自側の `TrackSubscription` がある場合、その `TRACK_PROPERTY_FILTER` を `TrackProperties` に対して評価する。
- フィルタ評価の対象は、`record_outgoing_subscribe_tracks_publish` と同じ条件を満たす TrackSubscription に限定する。自側が `TrackRole::Publisher` でない場合はフィルタを使わない。Track Namespace prefix の一致、PUBLISH_SKIPPED 後の PUBLISH、同じ Track の重複 PUBLISH を、状態を変更しない検証としてフィルタ評価より先に行う。これらの違反は既存どおり `SESSION_PROTOCOL_VIOLATION` を返す。
- フィルタ評価は、Track Properties の検証と上記の接続検証が完了し、まだ request ID を発行していない時点で行う。`register_subscription`、alias の登録、`record_outgoing_subscribe_tracks_publish` による `sent_published` の更新より前に置く。評価には、`INCLUDE_PROPERTIES=0` で Track Properties を空化する前のアプリ入力の値を使う。
- フィルタを通過しない場合は、イベントの push、subscription の登録、Request ID の消費、alias と `sent_published` の更新を行わずに `SendRequestError::LocalFilterMismatch` を返す。セッションは閉じない。
- `SUBSCRIBE_TRACKS_ID` が無い PUBLISH と、対応する SUBSCRIBE_TRACKS が無い PUBLISH は、既存どおり通常の PUBLISH として扱う。
- Track Properties の検証とフィルタ評価の順序を定め、フィルタ不通過と Track Properties の不正が同時に当てはまる場合の結果をテストで固定する。
- rustdoc の説明を実装に合わせて更新する。

## 完了条件

- SUBSCRIBE_TRACKS に TRACK_PROPERTY_FILTER があり、送信する PUBLISH の Track Properties がフィルタを満たさない場合に、PUBLISH が送出されず `LocalFilterMismatch` が返ること。
- フィルタを満たす PUBLISH は従来どおり送出されること。
- フィルタ不通過時、Request ID と subscription の状態が作られないこと。
- フィルタ不通過時に、Track Alias の登録と `TrackSubscription::sent_published` が変更されないこと。
- prefix 不一致、PUBLISH_SKIPPED 後の PUBLISH、同じ Track の重複 PUBLISH、自側が Subscriber の TrackSubscription では、既存の `SESSION_PROTOCOL_VIOLATION` と role 判定が `LocalFilterMismatch` に置き換わらないこと。
- `INCLUDE_PROPERTIES=0` の SUBSCRIBE_TRACKS で、空化前の Track Properties がフィルタを満たせば PUBLISH が送出され、空化後の値で誤って不通過にならないこと。
- `SUBSCRIBE_TRACKS_ID` が無い PUBLISH と、対応する要求が無い PUBLISH の既存挙動が変わらないこと。
- フィルタ通過、不通過、対応要求なしのテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の受信側で PUBLISH_SKIPPED を送る判断。PUBLISH_SKIPPED はアプリが送る API の対象である。
- TRACK_PROPERTY_FILTER を PUBLISH に直接含めること。
