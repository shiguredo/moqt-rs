# REQUEST_OK / REQUEST_ERROR の重複応答と role 違反を検出する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §3.1 (Subscriptions) は、PUBLISH に対して subscriber が PUBLISH_OK または PUBLISH_ERROR を最初のメッセージとして 1 回だけ送る MUST を定め、1 回を超えて受信した publisher は SHOULD で `UNEXPECTED_MESSAGE` でセッションを閉じると定める。§3.2 (Fetch) は FETCH に対する応答を 1 回の FETCH_OK または FETCH_ERROR に限る。§4.1
(Publishing Namespaces) は、PUBLISH_NAMESPACE の応答の最初のメッセージを 1 回だけの OK または ERROR とし、2 回以上受信した場合は `UNEXPECTED_MESSAGE` で閉じる SHOULD を定める。§4.2 (Subscribing to Namespaces) も、応答の最初のメッセージを 1 回だけの OK または ERROR とする。§9.5 (REQUEST_UPDATE) は、REQUEST_UPDATE を受けた側が、成功したか否かに応じて
REQUEST_UPDATE_OK または REQUEST_UPDATE_ERROR を 1 回だけ返す MUST を定める。失敗した更新を合体して 1 つの REQUEST_UPDATE_ERROR にまとめる場合は例外である。

現行実装は、subscription と FETCH で初回応答を受信した後の REQUEST_OK を、outstanding な REQUEST_UPDATE の有無を確認せずに REQUEST_UPDATE_OK として受理する。namespace request の REQUEST_ERROR ハンドラは、自側の role と応答待ち状態を確認せずに状態を `Terminated` へ変更してイベントを発行する。重複応答や role 違反の REQUEST_ERROR を見逃す。

## 現状

- `src/session/subscription/dispatch.rs` の `Session::handle_ok_for_subscription` は、Established の subscription で REQUEST_OK を受信すると、outstanding な REQUEST_UPDATE との対応付けを検証しないまま REQUEST_UPDATE_OK として処理する。PUBLISH 起点の subscription で PUBLISH_OK (`REQUEST_OK`) の 2 回目が届くと、ここで受理される。
- SUBSCRIBE_OK は REQUEST_OK ではなく別のメッセージ種別であり、`Session::handle_peer_subscribe_ok` が扱う。SUBSCRIBE_OK の 2 回目は既存の state 検証で `UNEXPECTED_MESSAGE` になるため、本 issue の重複受理の対象は PUBLISH_OK と FETCH_OK である。
- `src/session/fetch.rs` の `Session::handle_ok_for_fetch_update` は、初回 FETCH_OK を受信済みの fetch で届いた REQUEST_OK を、outstanding な REQUEST_UPDATE の有無を確認せずに受理する。
- `src/session/namespace.rs` の `Session::handle_err_for_publish_namespace`、`Session::handle_err_for_subscribe_namespace`、`Session::handle_err_for_subscribe_tracks` は、entry の role と状態を検証せずに `NamespaceRequestState::Terminated` を設定する。Established 後の 2 回目の REQUEST_ERROR や、responder
  役の自側で受信した REQUEST_ERROR を受理する。
- subscription の REQUEST_ERROR ハンドラは両方の役割が受信し得る経路であり、FETCH の REQUEST_ERROR ハンドラは role を検証するが状態を検証しない。track status の REQUEST_ERROR ハンドラは role と状態を検証している。namespace request の 3 つは、role と状態の検証を持たない。
- `Session::handle_peer_request_ok` は、subscription と FETCH の初回応答と REQUEST_UPDATE_OK を state と `response_received` で振り分けるが、outstanding な REQUEST_UPDATE の対応付けには使っていない。

## 設計方針

- subscription と FETCH について、request ごとに未応答の REQUEST_UPDATE の数と初回応答の受信状態を管理する。REQUEST_OK は、初回応答待ちのときだけ初回応答として、outstanding な REQUEST_UPDATE があるときだけ REQUEST_UPDATE_OK として受理する。
- PUBLISH_OK や FETCH_OK の 2 回目など、初回応答を既に受信しているのに outstanding な REQUEST_UPDATE がない REQUEST_OK が届いた場合は、`UNEXPECTED_MESSAGE` でセッションを閉じる。§3.1 の SHOULD と §12.2 の `UNEXPECTED_MESSAGE` の定義に従う。
- namespace request の REQUEST_ERROR ハンドラでは、自側が request の initiator (requester) であることと、state が応答待ちであることを検証する。REQUEST_ERROR は responder が requester へ送る応答であり、自側が responder の場合は `ROLE_VIOLATION`、self が requester でも応答待ちでない場合は `UNEXPECTED_MESSAGE` でセッションを閉じる。
- namespace request の role 検証では、PUBLISH_NAMESPACE は publisher、SUBSCRIBE_NAMESPACE と SUBSCRIBE_TRACKS は subscriber が requester であることを使う。request の更新応答の場合は、outstanding な REQUEST_UPDATE があることを状態検証に含める。
- 既存の `response_received` と state による分類を残しつつ、outstanding update の計数を判定に加える。遅延して到着した正当な応答を吸収する既存の経路を壊さない。
- subscription と FETCH の REQUEST_ERROR の重複受理の扱いは、本 issue の対象外とする。既存の検証を維持し、必要なら別 issue で扱う。

## 完了条件

- PUBLISH 起点の subscription で PUBLISH_OK (`REQUEST_OK`) を 2 回受信し、outstanding な REQUEST_UPDATE がない場合に、2 回目を `UNEXPECTED_MESSAGE` で拒否すること。
- FETCH で FETCH_OK を 2 回受信し、outstanding な REQUEST_UPDATE がない場合に、2 回目を `UNEXPECTED_MESSAGE` で拒否すること。
- SUBSCRIBE_OK の 2 回目が既存どおり `UNEXPECTED_MESSAGE` で拒否されることを回帰テストで確認すること。
- outstanding な REQUEST_UPDATE があるときの REQUEST_UPDATE_OK は受理され、対応付けのない REQUEST_OK は拒否されること。
- namespace request で、自側が responder のときに受信した REQUEST_ERROR を `ROLE_VIOLATION` で拒否すること。
- namespace request で、自側が requester であっても応答待ちでない REQUEST_ERROR を `UNEXPECTED_MESSAGE` で拒否すること。
- 正当な namespace の初回 REQUEST_ERROR と、REQUEST_UPDATE に対する REQUEST_ERROR は従来どおり受理されること。
- 上記の各 request 種別のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- subscription と FETCH の REQUEST_ERROR の重複・未応答状態の検証。
- REQUEST_OK / REQUEST_ERROR の Error Detail の内容検証。
- 初回応答のパラメータの値域検証。
