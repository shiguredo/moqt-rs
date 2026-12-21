# moq-pub が SUBSCRIBE_TRACKS のライフサイクル変化に追随する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21
- Deps-Closed: 0526, 0528, 0534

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
  `MAX_FILTER_RANGES` を SETUP で宣言しないため、Range を 1 つ以上持つ TRACK_PROPERTY_FILTER
  付き要求は core が `INVALID_FILTER` で拒否する。Range 0 の TRACK_PROPERTY_FILTER は受理される。

## 設計方針

- 0528 が追加する SUBSCRIBE_TRACKS ごとの状態 (request id、prefix、初期パラメータ、
  送信済み / skipped の Track) と、0534 の Track registry を参照し、Track の追加・終了と
  SUBSCRIBE_TRACKS の更新・終了を結び付ける。
- 0534 の registry で Track が Established になったら、active な SUBSCRIBE_TRACKS のうち
  Track の namespace が要求 prefix で始まる要求へ、`SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を
  送る。要求ごとに既に PUBLISH した Track と PUBLISH_SKIPPED を送った Track を記録し、同じ
  要求へ同じ Track を二重に PUBLISH しない (§9.5.2 / §3.6.3)。Pending の Track へは送らない。
- Track が終了したら、その Track から派生したすべての PUBLISH 購読の open な送信 stream を
  閉じ、datagram の送信を止めてから、各購読の Request ID に
  `PUBLISH_DONE(TRACK_ENDED = 0x2)` を送る (§9.9 / §12.4)。送信後は下流購読リストから
  除去する。PUBLISH_OK を受けていない Pending(Publisher) の派生 PUBLISH 購読も、open な
  送信 stream と datagram が無いことを確認してから `PUBLISH_DONE(TRACK_ENDED)` を送る
  (§3.1 / §9.9 は Pending(Publisher) でも PUBLISH_DONE を送る MUST)。SUBSCRIBE_TRACKS の
  要求自体が終了している場合も、既存の派生 PUBLISH 購読は個別に終了するまで維持する (§3.6)。
- `SubscribeTracksUpdated` を受けたら、累積パラメータを反映する。
  - prefix の更新で新しく一致した Track があれば PUBLISH を送る。これは、要求 prefix が
    config.namespace に一致しない状態で追加された Track が、その後の prefix 更新で一致する
    ようになった場合を含む。既に PUBLISH した Track は再 PUBLISH せず、既存の派生 PUBLISH
    購読を終了させない (§9.5.2)。
  - PAUSED は「prefix に一致する将来の購読が paused になるか」であり、既存の派生 PUBLISH
    購読には影響しない (§9.19.18)。PAUSED=1 の後に追加する Track へ送る PUBLISH には
    累積 PAUSED が初期購読パラメータとして載る (§3.6.2)。moq-pub は既存の派生 PUBLISH
    購読の送出対象を PAUSED の更新で変えない。
  - TRACK_PROPERTY_FILTER の更新は本 issue の範囲外とする。
- `SubscribeTracksTerminated` を受けたら、その要求からの新規 PUBLISH を止め、要求ごとの
  状態を破棄し、`Session::forget_track_subscription` を呼ぶ。既に確立した派生 PUBLISH
  購読と Pending(Publisher) の派生 PUBLISH 購読は維持する (§3.6)。
- `Session::forget_track_subscription` を moq-pub から呼べるよう、tokio-moq に
  `MoqtClient::forget_track_subscription` の公開 API を追加する。`crates/tokio-moq/README.md`
  の API 一覧と rustdoc も更新する。
- control GOAWAY と WebTransport drain の session 移行では、旧 session の SUBSCRIBE_TRACKS
  状態を破棄し、新しい session で受けた SUBSCRIBE_TRACKS を待つ。固定 Track は 0534 の
  再 PUBLISH と catalog 再構築に合わせて新しい要求へ PUBLISH を送る。動的 Track は 0534 の
  規則で旧 session の `PUBLISH_DONE(GOING_AWAY)` により終了するため、新しい session では
  呼び出し側が再追加した Track へ追随する。
- PUBLISH の送信は 0525 の `send_publish_track` を使い、PUBLISH_OK を受けるまで下流購読へ
  追加しない (0528 の設計)。PUBLISH の送信前に失敗した場合の PUBLISH_SKIPPED の条件も
  0528 に従う。ピアの REQUEST_ERROR では PUBLISH_SKIPPED を送らず、同じ Track を
  再 PUBLISH しない。

## 完了条件

- 接続中に追加された Track が Established になったとき、active な SUBSCRIBE_TRACKS の
  prefix が一致すれば `SUBSCRIBE_TRACKS_ID` 付きの PUBLISH が送られること。Pending の
  Track へは送られないこと。
- 同じ SUBSCRIBE_TRACKS へ同じ Track を二重に PUBLISH しないこと。
- Track 終了で、その Track から派生したすべての PUBLISH 購読の open な送信 stream と
  datagram を止めた後に `PUBLISH_DONE(TRACK_ENDED)` が送られ、下流購読リストから除去される
  こと。PUBLISH_OK 前の Pending(Publisher) の派生 PUBLISH 購読にも PUBLISH_DONE が送られる
  こと。
- prefix 更新で新しく一致した Track に PUBLISH が送られ、既に PUBLISH した Track は
  再 PUBLISH されず、既存の派生 PUBLISH 購読が維持されること。要求 prefix が一致しない
  状態で追加された Track が、prefix 更新で一致するようになるテストを含めること。
- PAUSED=1 の後に追加された Track の PUBLISH に PAUSED=1 が載り、既存の派生 PUBLISH
  購読の送出対象が PAUSED の更新で変わらないこと。
- SUBSCRIBE_TRACKS 終了後に、その要求からの新規 PUBLISH を送らないこと。既存の派生
  PUBLISH 購読は維持されること。
- `SubscribeTracksTerminated` を受けたとき、`MoqtClient::forget_track_subscription` で要求の
  状態を破棄できること。
- control GOAWAY の session 移行後に、新しい session の SUBSCRIBE_TRACKS へ追随すること。
  WebTransport drain は control GOAWAY と同じ移行経路を使うため、GOAWAY のテストで確認する。
  動的 Track を再追加した場合は、その Track へも PUBLISH を送ること。
- 既存の受信 SUBSCRIBE と 0528 の初期 PUBLISH が非退行であること。
- 上記のテストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に置くこと。
  既存の SUBSCRIBE_TRACKS request stream への REQUEST_UPDATE 送信と、peer 起点 request の
  FIN / RESET_STREAM をテストできるよう、`crates/tokio-moq/src/peer_harness.rs` の
  `TestPeer::send_opened_request_message`、`TestPeer::finish_request_stream`、peer 起点
  request を RESET_STREAM で終端する `TestPeer::reset_opened_request` を `test-support` で
  公開する。
- `crates/moq-pub/README.md` と `crates/tokio-moq/README.md` を実装に合わせて更新すること。
  `docs/missing-features.md` §5.7 の peer request 拒否方針は 0528 で更新するため、0535 では
  更新しない。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の初期受理と初期 PUBLISH (0528)。
- 接続中の Track 追加・終了と catalog 更新 (0534)。
- TRACK_PROPERTY_FILTER の受理と評価 (0536)。
- SUBSCRIBE_NAMESPACE への対応。

## 解決方法

- 0528 の SUBSCRIBE_TRACKS 状態と 0534 の Track registry を結び付け、Established の固定 Track /
  動的 Track のうち要求 prefix に一致するものを、`SUBSCRIBE_TRACKS_ID` 付きの派生 PUBLISH として
  送るようにした。要求ごとに送信済み Track と PUBLISH_SKIPPED を記録し、二重 PUBLISH を防ぐ。
- 動的 Track が Established になったら active な SUBSCRIBE_TRACKS へ派生 PUBLISH を送る。
  Pending の Track へは送らない。
- `SubscribeTracksUpdated` で累積パラメータと prefix を反映し、新しく一致した Track へ派生 PUBLISH を
  送る。PAUSED は将来の購読に累積し、既存の派生 PUBLISH 購読の送出対象を変えない。
- `SubscribeTracksTerminated` で要求状態を破棄し、`MoqtClient::forget_track_subscription` を呼ぶ。
  既存の派生 PUBLISH 購読は維持する。
- 動的 Track の終了時は、PUBLISH 購読と受信 SUBSCRIBE に加えて SUBSCRIBE_TRACKS 由来の派生
  PUBLISH 購読の open な stream を閉じ、`PUBLISH_DONE(TRACK_ENDED)` を送る。PUBLISH_OK 前の
  Pending(Publisher) の派生 PUBLISH にも PUBLISH_DONE を送る。
- 動的 Track 終了時に SUBSCRIBE_TRACKS の送信済み記録を Session 側でも外し、同じ Full Track Name を
  再追加して再 PUBLISH できるようにした。
- request 単位 GOAWAY が動的 Track の PUBLISH を指した場合も、Pending の派生 PUBLISH を含めて
  `PUBLISH_DONE(GOING_AWAY)` で終了し、catalog を再公開する。
- control GOAWAY の session 移行後は旧 SUBSCRIBE_TRACKS 状態を破棄し、移行先で受けた
  SUBSCRIBE_TRACKS へ追随する。移行後に再追加した動的 Track へも派生 PUBLISH を送る。
- `MoqtClient::forget_track_subscription` を公開し、`TestPeer::finish_request_stream` を test-support で
  公開した。
- テストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に追加した。動的 Track 追加、
  prefix 更新、PAUSED、要求終了、Pending 派生 PUBLISH、確立済み派生 PUBLISH の終了、既存購読の
  維持、GOAWAY 移行、Track Properties の引き継ぎを検証する。
- `crates/moq-pub/README.md` と `crates/tokio-moq/README.md` を更新した。
