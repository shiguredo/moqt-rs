# namespace の prefix 更新を REQUEST_UPDATE_OK の受信後に確定する

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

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
- `Session::send_update_for_namespace_subscription` の doc は REQUEST_UPDATE_OK の前でも新しい prefix に切り替えると明記している。`NamespaceSubscription` と `TrackSubscription` の `track_namespace` と `parameters` の doc にも、送信側で適用済み prefix が確定するタイミングが定義されていない。

## 設計方針

- REQUEST_UPDATE の送信時には、適用済みの prefix と確定待ちの prefix を分けて保持し、`NamespaceSubscription::track_namespace` と `TrackSubscription::track_namespace` は適用済み prefix のままにする。`parameters` は従来どおり送信時に要求したパラメータを反映し、適用済み prefix は `track_namespace` を参照する契約を doc に明記する。REQUEST_UPDATE_OK を受け取るまで、同じ
  request stream 上の NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED は適用済みの prefix で解釈する。
- SUBSCRIBE_TRACKS の PUBLISH は別の bidi stream で送られるため、REQUEST_UPDATE_OK の前後にかかわらず、適用済み prefix、確定待ちの全要素、置換前 prefix の履歴の和集合で照合する。連続更新で確定待ちと履歴が併存する間も和集合を使い、TrackSubscription が Terminated のときは照合対象にしない。履歴は PUBLISH の照合にだけ使い、request が Terminated に遷移したとき (request stream の終端、ローカル
  cancel、forget) に破棄する。既存の [0017](closed/0017-draft-21-send-side-request-update-local-state.md) の確定待ちと [0080](closed/0080-bug-prefix-update-publish-overlap.md) の履歴の考え方を引き継ぐ。
- REQUEST_UPDATE_OK を受信するごとにキューの先頭を 1 件消費し、先頭が prefix 更新なら適用する。SUBSCRIBE_NAMESPACE では新しい prefix に一致しなくなった namespace の暗黙の `NamespaceDoneReceived` をこの時点で一度だけ発行する。SUBSCRIBE_TRACKS では置換前の prefix を履歴へ追加する。prefix を変更しない更新の OK では prefix を変更せず、暗黙の終了通知も発行しない。
- TRACK_NAMESPACE_PREFIX を含む REQUEST_UPDATE は他の更新と合体できない (draft-ietf-moq-transport-23 §9.19.20)。合体された失敗応答は、prefix を変更しない更新の組み合わせに対して返り得る (§9.5)。一方、namespace request の REQUEST_UPDATE が失敗した場合、responder は bidi stream を閉じなければならない (§9.5.1)。そのため REQUEST_UPDATE_ERROR
  を受信した時点で、キュー全体を破棄して確定待ち prefix を適用しない。namespace request の更新失敗では responder が bidi stream を閉じるため、以後の応答を待たずに request を Terminated として扱う。REQUEST_ERROR の受信後に stream 終端が通知された場合も、未適用 prefix による暗黙の NAMESPACE_DONE は発行しない。一方、request stream の終端時に draft-ietf-moq-transport-23 §4.2.2
  に従って広告済み namespace へ `NamespaceDoneReceived` を発行する既存の挙動は維持する。
- REQUEST_UPDATE_OK と REQUEST_ERROR の対応付けは、request stream 上の応答順と、prefix を変更しない更新も含めて送信順に積んだ REQUEST_UPDATE のキューを使って行う。REQUEST_UPDATE_OK は更新ごとに 1 通届くので先頭を 1 件消費し、REQUEST_UPDATE_ERROR はキュー全体を破棄する。
- SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS の requester 側で request が Terminated に遷移したとき (REQUEST_ERROR の受信、request stream の終端、ローカル cancel、forget)、確定待ち prefix と履歴を破棄し、`Session::release_request_update_state` で MAX_REQUEST_UPDATES のクレジット会計も解放する。PUBLISH_NAMESPACE、responder 側の
  REQUEST_ERROR 送信、request stream GOAWAY timeout は本 issue では変更しない。`outstanding_updates` の終端時の扱いも変更しない。
- `Session::send_update_for_namespace_subscription` と `Session::send_update_for_track_subscription` の doc、`NamespaceSubscription::track_namespace` と `TrackSubscription::track_namespace` の doc を、役割と確定タイミングに合わせて更新する。

## 完了条件

- REQUEST_UPDATE_OK より前に旧 prefix の NAMESPACE と NAMESPACE_DONE を受信してもセッションを終了せず、旧 prefix を基準に解釈すること。
- REQUEST_UPDATE_OK の受信までは暗黙の `NamespaceDoneReceived` を発行せず、受信時点で一度だけ発行すること。
- prefix を変更しない REQUEST_UPDATE の REQUEST_UPDATE_OK では prefix を変更せず、暗黙の終了通知を発行しないこと。
- prefix を変更しない複数の REQUEST_UPDATE を合体した 1 通の REQUEST_UPDATE_ERROR と、別途送信した確定待ち prefix 更新がある状態で、REQUEST_UPDATE_ERROR を受信した場合、request の失敗終端により確定待ちをすべて破棄し、未適用 prefix を適用せず、暗黙の終了通知を発行しないこと。
- REQUEST_ERROR の受信、request stream の終端、ローカル cancel、forget のいずれかで SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS が Terminated になったとき、確定待ち prefix と履歴を破棄し、REQUEST_UPDATE クレジットを解放すること。
- request stream の終端時に draft-ietf-moq-transport-23 §4.2.2 に従って広告済み namespace へ `NamespaceDoneReceived` を発行する既存の挙動を維持すること。
- REQUEST_ERROR の後に request stream の終端が通知された場合も、draft-ietf-moq-transport-23 §4.2.2 に従う既存の `NamespaceDoneReceived` を発行すること。
- SUBSCRIBE_TRACKS で、REQUEST_UPDATE_OK より前に到着した旧 prefix の PUBLISH と PUBLISH_SKIPPED を受理すること。
- SUBSCRIBE_TRACKS で、REQUEST_UPDATE_OK より後に到着した新 prefix の PUBLISH と PUBLISH_SKIPPED、および旧 prefix の PUBLISH を受理すること。
- SUBSCRIBE_TRACKS で、REQUEST_UPDATE_OK より前に新 prefix で送られた PUBLISH が到着しても受理すること。
- 連続する更新で適用済み prefix、確定待ち、履歴が併存する間、そのすべての prefix の PUBLISH を照合すること。
- TrackSubscription が Terminated のときは、遅延して到着した PUBLISH を照合対象にしないこと。
- 同じ Track の重複 PUBLISH と PUBLISH_SKIPPED 後の PUBLISH の検出を維持すること。
- 送信直後は `track_namespace` が旧 prefix、`parameters.track_namespace_prefix()` が送信した要求値、REQUEST_UPDATE_OK 後は `track_namespace` が新 prefix になること。
- `tests/test_session/namespace.rs` の既存テストを新しい確定タイミングに合わせて更新し、上記のケースを `tests/test_session/namespace/prefix_update.rs` に追加すること。requester 側終端時の確定待ち prefix、履歴、REQUEST_UPDATE クレジットの内部状態は `src/session/prefix_update_tests.rs` の単体テストで確認すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- publisher 側の prefix 更新処理の変更。本 issue は自分が送信した REQUEST_UPDATE の応答を待つ側と、それを受信する側の prefix 解釈を対象にする。
- draft-23 では削除された PREFIX_OVERLAP の再導入。
- [0504](0504-draft-23-response-validation.md) が扱う namespace request の REQUEST_ERROR の role / state 検証と、対応付けのない REQUEST_OK の拒否 (遅延して届く REQUEST_UPDATE_OK の分類を含む)。本 issue は確定待ち prefix のキューと、requester 側の終端処理での確定待ち prefix と履歴の破棄だけを追加し、`outstanding_updates` の終端時の扱いと遅延応答の分類は 0504 に委ねる。
- responder の `send_request_error` と request stream GOAWAY timeout における REQUEST_UPDATE クレジット破棄。requester 側の prefix 状態とは独立であり、本 issue では変更しない。
- PUBLISH_NAMESPACE の終端時における REQUEST_UPDATE 状態の扱い。prefix 更新は SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS だけが対象である。

## 解決方法

SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS の requester 側で、REQUEST_UPDATE の prefix を REQUEST_UPDATE_OK の受信後に確定するようにした。

- `src/session/core.rs`: 送信した REQUEST_UPDATE ごとの確定待ち prefix を `pending_prefix_updates` に、SUBSCRIBE_TRACKS で置換前の prefix を `track_prefix_history` に保持し、request の終端で `release_request_update_state` が両方と REQUEST_UPDATE クレジットを解放するようにした。
- `src/session/namespace.rs`: `send_update_for_namespace_subscription` / `send_update_for_track_subscription` は送信時に prefix を適用せず確定待ちへ積むようにした。`handle_ok_for_subscribe_namespace` / `handle_ok_for_subscribe_tracks` は OK ごとに先頭を消費し、prefix 更新のときだけ適用する。SUBSCRIBE_NAMESPACE では適用後に一致しない
  namespace の暗黙の NAMESPACE_DONE を一度だけ発行する。SUBSCRIBE_TRACKS の PUBLISH は適用済み prefix、全確定待ち、履歴の和集合で照合し、Terminated の購読は照合しない。PUBLISH_SKIPPED は適用済み prefix で解釈する。
- テスト: `tests/test_session/namespace/prefix_update.rs` を追加し、旧 prefix の NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED、OK 前後の順序、REQUEST_ERROR と終端経路、履歴照合、重複 PUBLISH を確認した。`src/session/prefix_update_tests.rs` で終端時の内部状態とクレジット解放を確認した。
- 検証: `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通る。
- 本 issue では `outstanding_updates` の終端時の扱い、responder の REQUEST_ERROR 送信と GOAWAY timeout のクレジット破棄、PUBLISH_NAMESPACE の終端時の更新状態は変更していない。
