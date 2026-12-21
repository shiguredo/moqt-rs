# moq-pub に SUBSCRIBE_TRACKS の受理と PUBLISH / PUBLISH_SKIPPED の送信を追加する

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0525, 0527

## 目的

relay から届く SUBSCRIBE_TRACKS を moq-pub が受理し、一致する published track ごとに
PUBLISH を返せるようにする。devtools publisher と同じ publisher 側の挙動を moq-pub に
持たせる。

## 現状

- `crates/moq-pub/src/pipeline/peer.rs` の `serve_peer_request` は SUBSCRIBE と FETCH だけを
  処理し、SUBSCRIBE_TRACKS を `REQUEST_NOT_SUPPORTED` で拒否する。
- `crates/moq-pub/src/pipeline/events.rs` の `handle_publisher_session_event` は
  `SubscribeTracksReceived` を処理せず、`_ => Ok(false)` で捨てる。
- `crates/moq-pub/src/pipeline/peer.rs` の `PeerSubscription` は受信 SUBSCRIBE 用で、
  SUBSCRIBE_TRACKS 由来の PUBLISH をデータ配信へ載せる仕組みがない。
- `MoqtClient::publish_track` は `MessageParameters` を取れない。
- `MoqtClient::send_publish_skipped` は存在する。
- `crates/moq-pub/src/pipeline/video.rs` の `send_video_to_peer_subscriptions`、
  `audio.rs` の `send_audio_to_peer_subscriptions`、`catalog.rs`、`sap_timeline.rs` の配信ループは
  `peer_subscriptions` を走査している。

## 設計方針

- `ClientEvent::Request` の `SubscribeTracks` を処理し、prefix が `config.namespace` に一致する
  ときだけ `REQUEST_OK` を返す。不一致は `DOES_NOT_EXIST` で拒否する。
- `SessionEvent::SubscribeTracksReceived` も同じ要求に対して届くため、二重応答しないよう
  `ClientEvent::Request` 側で処理するか、`SubscribeTracksReceived` 側に寄せるかを決め、
  片方だけを処理する。
- 受理した要求の request id、prefix、パラメータを保持する。
- 現在 publish している catalog / video / audio / SAP timeline のうち、prefix に一致する
  Track へ `SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を送る。Track Alias は購読ごとに新しく
  採番する。
- PUBLISH を送信できなかった Track には PUBLISH_SKIPPED を送る。ピアが REQUEST_ERROR で
  拒否した場合は PUBLISH 自体は送信済みなので、PUBLISH_SKIPPED を送らない。
- 同じ SUBSCRIBE_TRACKS へ同じ Track を二重に PUBLISH しないよう、要求ごとに送信済みと
  skipped を記録する。
- 派生 PUBLISH の購読を、既存の受信 SUBSCRIBE と同じ下流購読リストへ載せる。
  `PeerSubscription` を一般化し、video / audio / catalog / timeline の送信ループが既存 SUBSCRIBE
  と派生 PUBLISH の両方へ Object を送れるようにする。
- PUBLISH は応答を待たずに送り、遅い購読者 1 人で他の配信を止めない。PUBLISH_OK /
  REQUEST_ERROR の結果はアプリのイベント処理で受ける。
- 認可トークンは既存の PUBLISH と同じく SETUP のトークンを使う。

## 完了条件

- SUBSCRIBE_TRACKS を受理し、REQUEST_OK を返すこと。
- prefix に一致する published track へ PUBLISH を送り、`SUBSCRIBE_TRACKS_ID` と新しい
  Track Alias が正しいこと。
- 送信できない Track に PUBLISH_SKIPPED を送ること。
- 派生 PUBLISH の alias へ Object が届くこと。
- 既存の受信 SUBSCRIBE の配信が非退行であること。
- 上記の結合テストと doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- 後から追加された Track、Track 終了、SUBSCRIBE_TRACKS の REQUEST_UPDATE や終了への追随。
- PUBLISH_NAMESPACE の送信。
