# moq-pub が SUBSCRIBE_TRACKS の Track 追加 / 終了 / REQUEST_UPDATE に追随する

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0526, 0528, 0534

## 目的

moq-pub が SUBSCRIBE_TRACKS を受理して初期 Track の PUBLISH を送るだけでは、接続中の
Track 追加・終了、SUBSCRIBE_TRACKS の prefix / PAUSED 更新、要求の終了に追随できない。
draft-ietf-moq-transport-23 §3.6 (Subscribing to Tracks by Prefix) / §3.6.3 (Skipped Tracks) /
§9.5.2 (Updating Namespace Subscriptions) / §9.9 (PUBLISH_DONE) / §9.19.18 (PAUSED Parameter)
に従い、active な SUBSCRIBE_TRACKS ごとの状態を管理して変化に追随する。

## 現状

- 0528 は SUBSCRIBE_TRACKS の初期受理と、受理時点の published Track への PUBLISH を
  扱う。後から追加された Track、Track 終了、REQUEST_UPDATE、要求の終了は範囲外である。
- 0526 は `SessionEvent::SubscribeTracksUpdated` と
  `SessionEvent::SubscribeTracksTerminated` を追加し、tokio-moq の `next_event` で配送する。
- 0534 は接続中の Track 追加・終了と catalog 更新を追加する。
- 0528 は TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS を範囲外にしている。moq-pub は
  `MAX_FILTER_RANGES` を SETUP で宣言しないため、core はフィルタ付き要求を
  `INVALID_FILTER` で拒否する。

## 設計方針

- 0528 が追加する SUBSCRIBE_TRACKS ごとの状態 (request id、prefix、累積パラメータ、
  送信済み / skipped の Track) と、0534 の Track registry を参照し、Track の追加・終了と
  SUBSCRIBE_TRACKS の更新・終了を結び付ける。
- Track が追加されたら、active な SUBSCRIBE_TRACKS のうち Track の namespace が要求 prefix で
  始まる要求へ、`SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を送る。要求ごとに既に PUBLISH した
  Track と PUBLISH_SKIPPED を送った Track を記録し、同じ要求へ同じ Track を二重に
  PUBLISH しない (§9.5.2 / §3.6.3)。
- Track が終了したら、その Track から派生した PUBLISH 購読へ `PUBLISH_DONE(TRACK_ENDED = 0x2)`
  を送る (§9.9 / §12.4)。SUBSCRIBE_TRACKS の要求自体が終了している場合も、既に確立した
  派生 PUBLISH 購読は個別に終了するまで維持する (§3.6)。
- `SubscribeTracksUpdated` を受けたら、累積パラメータを反映する。
  - prefix の更新で新しく一致した Track があれば PUBLISH を送る。既に PUBLISH した Track は
    再 PUBLISH しない (§9.5.2)。
  - PAUSED は「prefix に一致する将来の購読が paused になるか」であり、既存の派生 PUBLISH
    購読には影響しない (§9.19.18)。PAUSED=1 の後に追加する Track へ送る PUBLISH には
    累積 PAUSED が初期購読パラメータとして載る (§3.6.2)。moq-pub は既存の派生 PUBLISH
    購読の送出対象を PAUSED の更新で変えない。
  - TRACK_PROPERTY_FILTER の更新は本 issue の範囲外とする。
- `SubscribeTracksTerminated` を受けたら、その要求からの新規 PUBLISH を止め、要求ごとの
  状態を破棄し、`Session::forget_track_subscription` を呼ぶ。既に確立した派生 PUBLISH
  購読は維持する (§3.6)。
- control GOAWAY の session 移行では、旧 session の SUBSCRIBE_TRACKS 状態を破棄し、新しい
  session で受けた SUBSCRIBE_TRACKS を待つ。0534 の Track 再 PUBLISH と catalog 再構築に
  合わせ、新しい要求へ PUBLISH を送る。
- PUBLISH の送信は 0525 の `send_publish_track` を使い、PUBLISH_OK を受けるまで下流購読へ
  追加しない (0528 の設計)。PUBLISH の送信前に失敗した場合の PUBLISH_SKIPPED の条件も
  0528 に従う。ピアの REQUEST_ERROR では PUBLISH_SKIPPED を送らず、同じ Track を
  再 PUBLISH しない。

## 完了条件

- 接続中に追加された Track に、active な SUBSCRIBE_TRACKS の prefix が一致すれば
  `SUBSCRIBE_TRACKS_ID` 付きの PUBLISH が送られること。
- 同じ SUBSCRIBE_TRACKS へ同じ Track を二重に PUBLISH しないこと。
- Track 終了で、その Track から派生した PUBLISH 購読へ `PUBLISH_DONE(TRACK_ENDED)` が
  送られること。
- prefix 更新で新しく一致した Track に PUBLISH が送られ、既に PUBLISH した Track は
  再 PUBLISH されないこと。
- PAUSED=1 の後に追加された Track の PUBLISH に PAUSED=1 が載り、既存の派生 PUBLISH
  購読の送出対象が PAUSED の更新で変わらないこと。
- SUBSCRIBE_TRACKS 終了後に、その要求からの新規 PUBLISH を送らないこと。既存の派生
  PUBLISH 購読は維持されること。
- control GOAWAY の session 移行後に、新しい session の SUBSCRIBE_TRACKS へ追随すること。
- 既存の受信 SUBSCRIBE と 0528 の初期 PUBLISH が非退行であること。
- 上記のテストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に置くこと。
- `crates/moq-pub/README.md` と `docs/missing-features.md` §5.7 を実装に合わせて更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の初期受理と初期 PUBLISH (0528)。
- 接続中の Track 追加・終了と catalog 更新 (0534)。
- TRACK_PROPERTY_FILTER の受理と評価 (0536)。
- SUBSCRIBE_NAMESPACE への対応。
