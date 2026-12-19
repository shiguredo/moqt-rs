# PUBLISH 起点の subscription で subscriber が REQUEST_ERROR を返せるようにする

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) は、REQUEST_UPDATE の receiver が、その更新が成功したかに応じて REQUEST_UPDATE_OK または REQUEST_UPDATE_ERROR を 1 回だけ返す MUST を定める。失敗した更新を合体して 1 つの REQUEST_UPDATE_ERROR にまとめる場合を除き、受信した REQUEST_UPDATE ごとに応答が必要である。PUBLISH で開始した subscription では publisher も
REQUEST_UPDATE を送ることができ、その receiver は subscriber である。

現行の `Session::send_request_error` は、Established subscription の subscriber 役から呼ぶと `PROTOCOL_VIOLATION` を返してセッションを閉じる。そのため、publisher から届いた REQUEST_UPDATE を subscriber がアプリの判断で拒否できず、更新の失敗に `REQUEST_UPDATE_ERROR` を返す応答 MUST を満たせない。

## 現状

- `src/session/subscription/dispatch.rs` の `Session::send_err_for_subscription` は Established の subscription で `my_role != TrackRole::Publisher` の場合に `PROTOCOL_VIOLATION` の `SessionError` を返し、セッションを `Closing` に遷移させる。
- `src/session/subscription/dispatch.rs` の `Session::send_subscription_update_rejection` は、subscriber 役の場合は REQUEST_ERROR のみを送出し、PUBLISH_DONE の送出を publisher である peer の責務に委ねる内部経路を持つ。ただしこの経路は自動拒否からしか使われず、公開 API の `send_request_error` からは到達できない。また subscriber 分岐は subscription state を
  `Terminated` に遷移させない。
- `tests/test_session/subscription/request_update.rs` の `send_request_error_from_subscriber_side_on_established_closes_session` は、subscriber 側からの Established REQUEST_ERROR がセッションを閉じることを固定している。
- draft §3.1.2 (Subscription State Management) は、REQUEST_ERROR が「no objects will be delivered」を示し、両 endpoint が関連する状態を直ちに破棄できると定める。

## 設計方針

- Established subscription の `my_role == TrackRole::Subscriber` に対する `send_request_error` は、REQUEST_UPDATE への拒否として扱い、REQUEST_ERROR を送出する。subscriber は PUBLISH_DONE を送らない。
- subscriber 側の REQUEST_ERROR の送出は、既存の `send_subscription_update_rejection` の subscriber 分岐と整合させる。REQUEST_ERROR の送出後に send 方向を FIN し、subscription state を §3.1.2 に従って終端する。自動拒否経路の subscriber 分岐も同じ終端処理にする。PUBLISH_DONE の送出は publisher である peer に委ねる。
- 失敗応答の対象が REQUEST_UPDATE への応答であることを検証するため、受信した REQUEST_UPDATE の応答待ち状態を保持する。outstanding な REQUEST_UPDATE がない request への REQUEST_ERROR は応答できないため、状態に応じたエラーを返す。
- REQUEST_ERROR 送出後に peer から到着する PUBLISH_DONE や遅延メッセージを、既存の終端済み request の吸収経路で扱う。終端後の state を誤って復活させない。

## 完了条件

- PUBLISH 起点の Established subscription で、subscriber 側の `Session::send_request_error` が REQUEST_ERROR を送出し、セッションを閉じないこと。
- subscriber 側が PUBLISH_DONE を送らないこと。REQUEST_ERROR の後に送信方向が FIN されること。
- subscriber 側の subscription state が §3.1.2 に従って終端され、遅延して到着する PUBLISH_DONE をセッション終了なく処理できること。
- 自動拒否経路の subscriber 分岐でも、REQUEST_ERROR の送出後に subscription state が終端されること。
- publisher 側の失敗応答が従来どおり REQUEST_ERROR と PUBLISH_DONE (UPDATE_FAILED) を送出すること。
- 上記を `tests/test_session/subscription/request_update.rs` に追加し、既存の role 逆転テストの期待値を置き換えること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- subscriber 以外の role からの REQUEST_ERROR の扱い。
- REQUEST_UPDATE のパラメータの内容検証。
