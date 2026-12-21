# tokio-moq の PUBLISH に MessageParameters と応答を待たない送信を追加する

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

moq-pub が SUBSCRIBE_TRACKS の結果として PUBLISH を送るとき、`SUBSCRIBE_TRACKS_ID` を
載せ、複数の SUBSCRIBE_TRACKS へファンアウトする必要がある。現行の
`MoqtClient::publish_track` は `MessageParameters` を取らず、PUBLISH_OK / REQUEST_ERROR まで
待つため、`SUBSCRIBE_TRACKS_ID` を載せられず、遅い購読者 1 人で他の配信を止めてしまう。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::publish_track` は
  `MessageParameters` を引数に取らず、内部で空の `MessageParameters` を渡す。
  `docs/missing-features.md` の 5.2 に同じ制約が記載されている。
- `src/session/subscription/send.rs` の `Session::send_publish` は任意の
  `MessageParameters` を受け付け、`SUBSCRIBE_TRACKS_ID` の検証も行う。
- `MoqtClient::send_publish_skipped` はあるが、PUBLISH を応答待ちなしで送る API と、
  その PUBLISH_OK / REQUEST_ERROR をアプリが観測する経路がない。
  `SessionEvent::RequestOkReceived` はアプリへ配送されない。
- `MoqtClient::publish_track` は送信後に `wait_subscription_resolved` で応答を待つ。

## 設計方針

- 既存の `MoqtClient::publish_track` は残し、`MessageParameters` を取る
  `publish_track_with_parameters` と、応答を待たずに送る `send_publish_track` を追加する。
- `send_publish_track` は request id を返し、PUBLISH_OK / REQUEST_ERROR をアプリが
  `next_event` で観測できるようにする。他の request の応答と区別できるよう、request id と
  要求種別を持たせるか、専用のイベントを追加する。
- `SUBSCRIBE_TRACKS_ID` の付与と検証は core の `Session::send_publish` に任せる。
  tokio-moq は呼び出し側が渡したパラメータをそのまま渡す。
- 既存の `publish_track` の呼び出し側と挙動は変えない。

## 完了条件

- `publish_track_with_parameters` で `SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を送信し、
  PUBLISH_OK / REQUEST_ERROR を待てること。
- `send_publish_track` で応答を待たずに PUBLISH を送信し、request id を取得できること。
- `send_publish_track` の PUBLISH_OK / REQUEST_ERROR をアプリが観測できること。
- 既存の `publish_track` と `send_publish_skipped` の挙動が非退行であること。
- 上記の単体テストと doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- PUBLISH_NAMESPACE の API 変更。
- SUBSCRIBE_TRACKS の送信 API の変更。
- moq-pub の SUBSCRIBE_TRACKS 対応。
