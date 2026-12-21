# moq-pub に SUBSCRIBE_TRACKS の受理と PUBLISH / PUBLISH_SKIPPED の送信を追加する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21
- Deps-Closed: 0525, 0527

## 目的

relay から届く SUBSCRIBE_TRACKS を moq-pub が受理し、一致する published track ごとに
PUBLISH を返せるようにする。devtools publisher と同じ publisher 側の挙動を moq-pub に
持たせる。

## 現状

- `crates/moq-pub/src/pipeline/peer.rs` の `serve_peer_request` は SUBSCRIBE と FETCH だけを
  処理し、SUBSCRIBE_TRACKS を `REQUEST_NOT_SUPPORTED` で拒否する。
- `crates/moq-pub/src/pipeline/events.rs` の `handle_publisher_session_event` は
  `SubscribeTracksReceived` を処理せず、`_ => Ok(false)` で捨てる。
- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::next_event` は
  `ClientEvent::Request` を notable イベントより先に返す。`ClientEvent::Request` は
  core が自動拒否した要求でも届くが、`SessionEvent::SubscribeTracksReceived` は
  core が受理した要求にだけ届く。
- `crates/moq-pub/src/pipeline/peer.rs` の `PeerSubscription` は受信 SUBSCRIBE 用で、
  SUBSCRIBE_TRACKS 由来の PUBLISH をデータ配信へ載せる仕組みがない。
- `MoqtClient::publish_track` は `MessageParameters` を取れない。
- `MoqtClient::send_publish_skipped` は存在する。
- 0525 で `send_publish_track` と、`send_publish_track` で送った request id の
  `RequestOkReceived` 配送が追加される。PUBLISH 起点の購読は PUBLISH_OK まで Pending
  であり、`Session::send_subgroup_header` と `Session::send_object_datagram` は
  Established でない購読への送出を拒否する。
- moq-pub の client SETUP は `MAX_FILTER_RANGES` を宣言しないため、TRACK_PROPERTY_FILTER
  付きの SUBSCRIBE_TRACKS は core が `INVALID_FILTER` で拒否する。
- `crates/moq-pub/src/pipeline/video.rs` の `send_video_to_peer_subscriptions`、
  `audio.rs` の `send_audio_to_peer_subscriptions`、`catalog.rs`、`sap_timeline.rs` の配信ループは
  `peer_subscriptions` を走査している。

## 設計方針

- SUBSCRIBE_TRACKS の応答は `SessionEvent::SubscribeTracksReceived` 側で行う。
  `ClientEvent::Request` の `SubscribeTracks` は core が自動拒否した要求にも届くため、
  `serve_peer_request` は `SubscribeTracks` を処理せず、応答もせず `Ok(None)` を返す。
  `handle_publisher_session_event` に `SubscribeTracksReceived` の arm を追加し、
  要求の prefix が `config.namespace` の先頭フィールド列と一致する
  (`config.namespace.fields().starts_with(request_prefix.fields())`) ときだけ
  `REQUEST_OK` を返す。不一致は `DOES_NOT_EXIST` で拒否する。0 フィールドの prefix は
  全 Track の要求として受理する。
- 受理した要求の request id、prefix、パラメータを保持する。
- 現在 publish している catalog / video / audio / SAP timeline のうち、Track の namespace が
  要求 prefix で始まる Track へ `SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を送る。Track Alias は
  購読ごとに新しく採番する。PUBLISH_SKIPPED の Track Namespace Suffix は
  `config.namespace` から要求 prefix のフィールドを除いた残りとする。
- PUBLISH は 0525 の `send_publish_track` で応答を待たずに送り、遅い購読者 1 人で他の配信を
  止めない。PUBLISH の Request ID を購読状態に保持し、`RequestOkReceived`
  (`request_kind == Publish` かつ対象 Request ID) を受けるまで `PeerSubscription` を
  下流購読リストへ追加しない。`RequestErrorReceived` を受けた場合は下流購読へ追加せず、
  既に追加済みなら `ended` にして Object の送出を止める。`PeerSubscription.request_id`
  には派生 PUBLISH の Request ID を入れ、SUBSCRIBE_TRACKS の Request ID は要求ごとの
  記録側で別に持つ。
- PUBLISH_SKIPPED は、0525 の `send_publish_track` が `Session::send_publish` の記録前検証で
  失敗した場合に限って送る (`send_publish_skipped` は SUBSCRIBE_TRACKS が Established で
  あることが必要)。`Session::send_publish` が `sent_published` に記録した後の
  `drain_events` 失敗 (encode 失敗、bidi stream 開設失敗、送信失敗) では、
  `send_publish_skipped` が `sent_published` との衝突で
  `SESSION_PROTOCOL_VIOLATION` を返すため送らない。0525 の `send_publish_track` が記録前
  失敗と記録後失敗を区別できない場合は、0525 の実装で区別する (0525 は Deps-Open であり、
  0528 の実装時に 0525 の範囲で対応する)。
  ピアが REQUEST_ERROR で拒否した場合は PUBLISH 自体は送信済みなので、PUBLISH_SKIPPED を
  送らず、同じ Track を再 PUBLISH しない。現時点で未 publish の Track は 0529 の対象であり、
  PUBLISH_SKIPPED を送らない。
- 同じ SUBSCRIBE_TRACKS へ同じ Track を二重に PUBLISH しないよう、要求ごとに送信済みと
  skipped を記録する。
- 派生 PUBLISH の購読を、既存の受信 SUBSCRIBE と同じ下流購読リストへ載せる。
  `PeerSubscription` を一般化し、video / audio / catalog / timeline の送信ループが既存 SUBSCRIBE
  と派生 PUBLISH の両方へ Object を送れるようにする。
- 認可トークンは既存の PUBLISH と同じく SETUP のトークンを使う。

## 完了条件

- SUBSCRIBE_TRACKS を受理し、REQUEST_OK を返すこと。
- 要求 prefix が `config.namespace` の先頭と一致するとき受理し、一致しないときは
  `DOES_NOT_EXIST` で拒否すること。0 フィールドの prefix を受理し、全 published Track へ
  PUBLISH を送ること。
- SUBSCRIBE_TRACKS 1 件につき REQUEST_OK または REQUEST_ERROR をちょうど 1 通送ること。
  core が自動拒否した要求に追加で応答しないこと。
- Track の namespace が要求 prefix で始まる published track へ PUBLISH を送り、
  `SUBSCRIBE_TRACKS_ID` と新しい Track Alias が正しいこと。PUBLISH_SKIPPED の suffix が
  `config.namespace` から prefix を除いた残りであること。
- PUBLISH_OK を受けるまで派生 PUBLISH の購読を下流購読リストへ追加せず、Object を送らない
  こと。PUBLISH_OK 後に派生 PUBLISH の alias へ Object が届くこと。
- ピアの REQUEST_ERROR で PUBLISH が拒否された場合、下流購読へ追加せず、既存の配信を
  止めないこと。
- `Session::send_publish` の記録前検証で失敗した場合だけ PUBLISH_SKIPPED を送り、記録後の
  `drain_events` 失敗では送らないこと。
- 既存の受信 SUBSCRIBE の配信が非退行であること。
- 上記の結合テストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に置くこと。
  REQUEST_ERROR を返すテストのために、`crates/tokio-moq/src/peer_harness.rs` の
  `TestPeer::send_request_error` を `test-support` で公開する。
- `docs/missing-features.md` §5.7 の peer request 拒否方針を SUBSCRIBE_TRACKS を扱う内容へ
  更新し、`crates/moq-pub/README.md` に SUBSCRIBE_TRACKS の受理と派生 PUBLISH の節を
  追加すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- 後から追加された Track、Track 終了、SUBSCRIBE_TRACKS の REQUEST_UPDATE や終了への追随。
- PUBLISH_NAMESPACE の送信。
- TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS の受理と評価。moq-pub は
  `MAX_FILTER_RANGES` を SETUP で宣言していないため、core はフィルタ付き要求を
  `INVALID_FILTER` で拒否する。フィルタ対応は `MAX_FILTER_RANGES` の広告と合わせて別 issue で
  扱う。

## 解決方法

- `handle_publisher_session_event` に `SubscribeTracksReceived` の処理を追加した。要求の prefix が
  `config.namespace` の先頭フィールド列と一致するときだけ `REQUEST_OK` を返し、不一致は
  `DOES_NOT_EXIST` で拒否する。0 フィールドの prefix は全 published track を対象にする。
  `serve_peer_request` の `SubscribeTracks` は応答せず、core が自動拒否した要求に追加応答しない。
- 受理した要求の request id / prefix / parameters を保持し、映像 / 音声 / SAP Type timeline /
  catalog のうち現在 publish している track へ `SUBSCRIBE_TRACKS_ID` と購読ごとの新しい Track
  Alias を載せた PUBLISH を送る。`resulting_publish_parameters` で initial subscription
  parameters を引き継ぎ、要求ごとに送信済み / skipped を記録して二重送信を防ぐ。
- 派生 PUBLISH は `PUBLISH_OK` (`RequestOkReceived` の `RequestKind::Publish`) まで
  `pending_publishes` に置き、`peer_subscriptions` へ追加しない。`REQUEST_ERROR` では pending を
  破棄し、確立済みの購読は writer を閉じて終端する。request stream の FIN / RESET_STREAM による
  `RequestTerminated` でも同様に終端し、配送 timeout の `ResetDataStream` (`Retained`) では購読を
  終端しない。
- `Session::send_publish` の記録前検証で失敗した場合 (`SendPublishTrackError::SendRequest`) だけ
  `PUBLISH_SKIPPED` を送る。Track Namespace Suffix は `config.namespace` から要求 prefix を除いた
  残りとし、記録後の `drain_events` 失敗 (`Transport`) では送らない。
- 派生 catalog 購読は `PUBLISH_OK` を受けた時点で現在のカタログ Object を新しい Group で
  送り直す。session 移行時は pending の派生 PUBLISH に PUBLISH_DONE を送り、要求状態を破棄する。
  通常終了時も pending の派生 PUBLISH に PUBLISH_DONE を送る。
- `tokio-moq` の `next_event` が peer の FIN / RESET_STREAM による SUBSCRIBE / PUBLISH の
  `RequestTerminated` を配送するようにし、moq-pub が購読を終端できるようにした。FETCH と
  自側 cancel の終端は配送しない。`crates/tokio-moq/README.md` を更新した。
- 音声の Audio Config は PUBLISH 側の `audio_config_sent` ではなく購読ごとの
  `audio_config_sent` で制御するようにし、派生音声 PUBLISH の最初の Object にも載せる。
- `docs/missing-features.md` §5.7 と `crates/moq-pub/README.md` に SUBSCRIBE_TRACKS の受理と
  派生 PUBLISH の扱いを追記した。
- テストを追加した。空 prefix の受理、PUBLISH_OK 待ちと PUBLISH_OK 後の映像 / カタログ配信、
  音声の Audio Config、SAP Type timeline、prefix 不一致の拒否、core 自動拒否時の追加応答なし、
  派生 PUBLISH の REQUEST_ERROR、request stream 終端、記録前失敗の PUBLISH_SKIPPED と suffix、
  停止時と移行時の pending PUBLISH_DONE、移行時の namespace request id 差し替えを確認する。
