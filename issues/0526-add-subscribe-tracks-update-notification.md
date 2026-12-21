# SUBSCRIBE_TRACKS の REQUEST_UPDATE と終了を publisher アプリへ通知する

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

moq-pub が active な SUBSCRIBE_TRACKS の prefix / PAUSED / TRACK_PROPERTY_FILTER の変化と
終了に追随できるようにする。core は namespace 系の REQUEST_UPDATE を内部で適用し、
REQUEST_UPDATE_OK を自動送出するが、アプリへ通知しない。そのため、prefix が広がった後に
新しく一致した Track へ PUBLISH を送れず、終了した要求へ PUBLISH を送り続けるおそれがある。

## 現状

- `src/session/subscription/recv.rs` の `Session::handle_peer_request_update` は、
  `RequestTable::TrackSubscription` の更新を `Session::handle_update_for_track_subscription`
  で適用し、`Session::respond_update_for_namespace_request` で REQUEST_UPDATE_OK を自動送出する。
- `src/session/types.rs` の `SessionEvent` に、SUBSCRIBE_TRACKS の更新や終了を表す variant が
  ない。
- `Session::track_subscription` は core にあるが、tokio-moq から参照する公開 API がない。
- `crates/tokio-moq/src/moqt_client.rs` の `is_notable_event` は、`RequestTerminated` のうち
  MalformedTrack だけを配送し、通常の SUBSCRIBE_TRACKS 終了をアプリへ届けない。

## 設計方針

- SUBSCRIBE_TRACKS の REQUEST_UPDATE を適用した後に、request id と累積パラメータを持つ
  イベントを発行する。名前は例として `SessionEvent::SubscribeTracksUpdated` とする。
  累積パラメータには prefix、PAUSED、TRACK_PROPERTY_FILTER を含める。
- SUBSCRIBE_TRACKS の終了 (request stream の終端、取消し、GOAWAY timeout) を publisher
  アプリへ通知する。既存の `RequestTerminated` を SUBSCRIBE_TRACKS について配送するか、
  専用のイベントを追加する。
- tokio-moq の `next_event` でこれらのイベントを配送し、`is_notable_event` と
  `drain_events` の網羅性を更新する。
- 既存の REQUEST_UPDATE_OK の自動送出とパラメータ検証は変えない。
- アプリが現在の SUBSCRIBE_TRACKS の状態を参照する必要がある場合は、`MoqtClient` から
  参照できる API を追加する。イベントだけで足りるなら状態参照 API は追加しない。

## 完了条件

- SUBSCRIBE_TRACKS の REQUEST_UPDATE で prefix / PAUSED / TRACK_PROPERTY_FILTER を更新すると、
  publisher アプリへ通知が届き、累積パラメータを読めること。
- SUBSCRIBE_TRACKS の終了を publisher アプリが観測できること。
- 既存の REQUEST_UPDATE_OK の自動送出とパラメータ検証が非退行であること。
- 上記の単体テストと doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- REQUEST_UPDATE の検証規則の変更。
- PUBLISH の送信 API の変更。
