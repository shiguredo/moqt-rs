# namespace の prefix 更新を REQUEST_UPDATE_OK の受信後に確定する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.5.2 (Updating Namespace Subscriptions) は、prefix の更新が受理された場合に、REQUEST_OK に続くメッセージの Track Namespace suffix が新しい prefix を基準にすると定める。SUBSCRIBE_NAMESPACE では、REQUEST_OK が新しい prefix に一致しなくなった namespace の暗黙の NAMESPACE_DONE を意味する。

現行実装は REQUEST_UPDATE を送信した時点で prefix を切り替えるため、REQUEST_UPDATE_OK より前に到着した旧 prefix の NAMESPACE / NAMESPACE_DONE / PUBLISH を誤って解釈し、有効なメッセージでセッションを終了する。根拠は [draft-ietf-moq-transport-23 §9.5.2](../refs/moq/draft-ietf-moq-transport-23.txt)。

## 現状

- `src/session/namespace.rs` の `Session::send_update_for_namespace_subscription` は、REQUEST_UPDATE を送信する時点で `NamespaceSubscription::track_namespace` を新しいものへ置き換え、新しい prefix に一致しない namespace を `NamespaceDoneReceived` として即座に通知する。REQUEST_UPDATE_OK の受信を待たない。
- `src/session/namespace.rs` の `Session::send_update_for_track_subscription` も同じく送信時点で prefix を切り替える。`Session::validate_incoming_subscribe_tracks_publish` はその新しい prefix で PUBLISH を照合するため、REQUEST_UPDATE を処理する前に peer が送った旧 prefix の PUBLISH を `PROTOCOL_VIOLATION` としてセッション終了にする。
- `Session::handle_peer_publish_skipped` は送信時点で切り替わった `TrackSubscription::track_namespace` と PUBLISH_SKIPPED の suffix を結合する。REQUEST_UPDATE_OK より前に届いた旧 prefix の PUBLISH_SKIPPED も誤った完全な Track Namespace で通知される。
- `Session::handle_ok_for_subscribe_namespace` と `Session::handle_ok_for_subscribe_tracks` には、確定待ちの prefix を REQUEST_UPDATE_OK で確定する処理がない。
- `tests/test_session/namespace.rs` の `request_update_prefix_ends_non_matching_namespace` は送信直後に `NamespaceDoneReceived` が発行されることを期待しており、誤った挙動を固定している。
- [0017](closed/0017-draft-21-send-side-request-update-local-state.md) は送信側の確定待ちを、[0080](closed/0080-bug-prefix-update-publish-overlap.md) は prefix 更新を跨ぐ PUBLISH の履歴を実装した。現行コードには `pending_prefix_updates` と `track_prefix_history` に相当する状態がなく、確定待ちと履歴の実装が失われている。

## 設計方針

- REQUEST_UPDATE の送信時には、適用済みの prefix と確定待ちの prefix を分けて保持する。REQUEST_UPDATE_OK を受け取るまで、同じ request stream 上の NAMESPACE / NAMESPACE_DONE は適用済みの prefix で解釈する。SUBSCRIBE_TRACKS の PUBLISH と PUBLISH_SKIPPED は別の stream で送られるため、適用済み prefix と確定待ち prefix の両方で照合する。
- REQUEST_UPDATE_OK を受信した時点で確定待ちの prefix を適用し、SUBSCRIBE_NAMESPACE では新しい prefix に一致しなくなった namespace の暗黙の `NamespaceDoneReceived` を発行する。REQUEST_ERROR を受信した場合は確定待ちを破棄し、暗黙の終了通知を発行しない。
- SUBSCRIBE_TRACKS では、REQUEST_UPDATE_OK の前後に到着する旧 prefix の PUBLISH と PUBLISH_SKIPPED を、更新前の状態で送信されたものとして処理できるようにする。PUBLISH は別の bidi stream で送られるため、publisher が更新を処理して新 prefix で送った PUBLISH が REQUEST_UPDATE_OK より先に到着することもある。REQUEST_UPDATE_OK を受信するまでは、適用済み prefix と確定待ち prefix の両方で
  PUBLISH と PUBLISH_SKIPPED を照合する。連続更新で置換された複数 prefix の履歴も照合対象に含める。既存の [0017](closed/0017-draft-21-send-side-request-update-local-state.md) の確定待ちと [0080](closed/0080-bug-prefix-update-publish-overlap.md) の履歴の考え方を引き継ぐ。
- 更新中の REQUEST_UPDATE_OK と REQUEST_ERROR の対応付けは、request stream 上の応答順と送信済み REQUEST_UPDATE のキューを使って行う。

## 完了条件

- REQUEST_UPDATE_OK より前に旧 prefix の NAMESPACE と NAMESPACE_DONE を受信してもセッションを終了せず、旧 prefix を基準に解釈すること。
- REQUEST_UPDATE_OK の受信までは暗黙の `NamespaceDoneReceived` を発行せず、受信時点で一度だけ発行すること。
- REQUEST_ERROR の受信で確定待ちの更新を破棄し、暗黙の終了通知を発行しないこと。
- SUBSCRIBE_TRACKS で、REQUEST_UPDATE_OK の前後に到着した旧 prefix の PUBLISH と PUBLISH_SKIPPED を受理し、同じ Track の重複 PUBLISH と PUBLISH_SKIPPED 後の PUBLISH の検出を維持すること。
- SUBSCRIBE_TRACKS で、REQUEST_UPDATE_OK より前に新 prefix で送られた PUBLISH が到着しても受理すること。
- SUBSCRIBE_TRACKS で、REQUEST_UPDATE_OK より前に新 prefix で送られた PUBLISH_SKIPPED が到着しても受理すること。
- 連続する更新で確定待ちの prefix が複数ある間、そのすべての prefix で PUBLISH と PUBLISH_SKIPPED を照合すること。
- `tests/test_session/namespace.rs` の既存テストを新しい確定タイミングに合わせて更新し、上記のケースを追加すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- publisher 側の prefix 更新処理の変更。本 issue は自分が送信した REQUEST_UPDATE の応答を待つ側と、それを受信する側の prefix 解釈を対象にする。
- draft-23 では削除された PREFIX_OVERLAP の再導入。
