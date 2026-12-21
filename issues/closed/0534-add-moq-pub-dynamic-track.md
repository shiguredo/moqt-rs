# moq-pub に接続中の Track 追加・終了と catalog 更新を追加する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21
- Deps-Closed: 0525, 0528

## 目的

moq-pub は接続確立時に catalog / video / audio / SAP timeline の PUBLISH を固定で送り、
セッション中に Track を追加・終了する経路がない。そのため SUBSCRIBE_TRACKS の
「後から publish された Track へ PUBLISH する」「Track 終了で PUBLISH_DONE を送る」という
挙動を moq-pub で実装・検証できない。draft-ietf-moq-transport-23 §9.8 (PUBLISH) /
§9.9 (PUBLISH_DONE) / §12.4 (Publish Done Codes) に従い、接続中の Track 追加・終了を
扱えるようにする。catalog の更新は独立 catalog の再公開で行う。

## 現状

- `crates/moq-pub/src/pipeline/session.rs` の `publish_all_tracks` は接続確立時と
  session 移行時に 1 回だけ呼ばれ、catalog / video / audio / SAP timeline を固定で
  PUBLISH する。接続中に新しい Track を PUBLISH する経路はない。
- Track 単位の終了もない。入力終了は `handle_video_input` / `handle_audio_input` から
  パイプライン全体の終了になり、`PUBLISH_DONE` はパイプライン終了時
  (`finish_publish_streams` / `finish_peer_subscriptions`) と移行時の旧 PUBLISH 終端で
  送られる。
- `crates/moq-pub/src/cli.rs` の `Config` と `crates/moq-pub/src/pipeline/catalog.rs` の
  catalog は起動時に固定で、接続中の Track 追加・削除を反映する経路がない。
- `crates/moq-pub/src/pipeline.rs` の `pipeline::run` は Track の追加・終了を受け取る
  制御入力を持たない。
- `crates/moq-pub/src/pipeline/peer.rs` の `PublishedTrack` / `published_track` と
  `PeerSubscription` は固定 4 Track 前提で、動的 Track への受信 SUBSCRIBE を扱えない。
- `crates/moq-pub/src/pipeline/migration.rs` の `PublishTrack` は固定 4 Track と Unknown の
  enum で、動的 Track の Request ID を扱えない。
- `docs/missing-features.md` の「アプリ機能として欠けているもの」にある「ライブ中の track
  追加への追随」は moq-sub の購読追随を指しており、moq-pub の動的 Track 追加を扱うものでは
  ない。

## 設計方針

- moq-pub に接続中の Track を管理する registry を置き、Full Track Name、Track Properties、
  PUBLISH の Request ID と Track Alias、状態 (Pending / Established / Ended)、catalog の
  Track 定義を保持する。既存の固定 Track も registry に載せる。
- `pipeline::run` の引数に Track 制御チャネルを追加し、`main.rs` と
  `e2e-tests/tests/roundtrip.rs` の呼び出し側を更新する。CODEBASE.md の「破壊的変更を
  恐れない」方針に従い、互換用の別入口は作らない。
- 制御コマンドは Track の追加 (`TrackSpec`) と Track の終了 (Full Track Name) とする。
  Track の終了は `TrackSpec` で追加した動的 Track だけを対象とし、固定 Track の終了は
  対象外とする。固定 Track は従来どおりパイプライン終了時に終了する。
- `TrackSpec` は config.namespace と同じ namespace、Track Name、Track Properties、
  catalog の Track 定義 (`MsfTrack`)、配送方式 (Subgroup / Datagram)、Object の供給元
  (`tokio::sync::mpsc::Receiver<TrackObject>`) を持つ。`TrackObject` は Group ID、
  Object ID、payload、Object Properties を持つ。Group ID と Object ID はアプリが採番し、
  Subgroup 配送では publisher が Group ごとに Subgroup を開く。新しいカメラ・マイク入力の
  追加やエンコーダの動的生成は範囲外とし、Object はアプリが供給する。
- Track の追加では、session 内の単一の Track Alias allocator から Track Alias を採番し、
  0525 の `send_publish_track` で PUBLISH を送る。`send_publish_track` が Ok で Request ID を
  返したら registry に Pending で登録し、Err の場合は登録しない。`RequestOkReceived`
  (`request_kind == Publish` かつ対象 Request ID) を受けたら Established に更新し、catalog に
  Track を追加する。`RequestErrorReceived` を受けたら Pending の entry を除去し、catalog に
  追加しない。メインループを PUBLISH_OK の待ちで止めない。
- Pending な PUBLISH が PUBLISH_OK / REQUEST_ERROR を受け取らずに peer の FIN / RESET_STREAM /
  STOP_SENDING で終端した場合に備え、メインループの tick で
  `MoqtClient::subscription_cleanup_ready` が対象 Request ID に Some(true) または None を返したら
  Pending の entry と Track Alias を解放する。`None` は Session が既に subscription を回収済みで
  あることを表す。session 終了時は registry 全体を破棄する。
- Track Alias allocator は固定 Track の alias (0〜3)、動的 Track の PUBLISH、受信 SUBSCRIBE の
  `SUBSCRIBE_OK`、0528 の SUBSCRIBE_TRACKS 由来の PUBLISH で共有する。同時に存在する
  異なる Track の alias が重複しないようにする (draft-ietf-moq-transport-23 §3.1.3)。
- 動的 Track への受信 SUBSCRIBE は、0528 が一般化する `PeerSubscription` と配信ループへ
  載せて受理し、`TrackSpec` の Object チャネルから供給された Object を、publisher 自身の
  PUBLISH 購読と受信 SUBSCRIBE の各購読へ送る。`PublishedTrack` は Track registry を参照する
  形に置き換える。
- Track の終了では、その Track へのすべての購読 (publisher 自身の PUBLISH と受信 SUBSCRIBE)
  の open な送信 stream を閉じ、datagram の送信を止めてから、各購読の Request ID に
  `PUBLISH_DONE(TRACK_ENDED = 0x2)` を送る (§9.9 / §12.4)。§9.9 の MUST NOT に従い、
  開くことになる stream と datagram が残っている間は PUBLISH_DONE を送らない。送信後は
  registry から除去し、catalog から Track を削除する。
- catalog の更新は MSF draft-02 §5 に従い、独立 catalog を新しい Group の Object ID 0 に
  公開する。delta update は本 issue の範囲外とする。catalog の Track 定義は
  `CatalogContext` を動的 Track も含む形へ拡張し、`build_catalog_json*` または
  `MsfCatalogDocument` で再構築する。catalog の再公開は既存の `republish_catalog_at_next_group`
  と同じ経路を使う。
- control GOAWAY と WebTransport drain の session 移行では、固定 Track は従来どおり新しい
  session で再 PUBLISH する。動的 Track は移行せず、旧 session で
  `PUBLISH_DONE(GOING_AWAY = 0x4)` を送って終了し、registry から除去する。新しい session で
  再び追加する場合は、呼び出し側が Track 追加コマンドを送り直す。動的 Track の完全な
  session 移行は範囲外とする。
- request 単位の GOAWAY が動的 Track の PUBLISH の Request ID を指した場合は、その Track を
  `PUBLISH_DONE(GOING_AWAY)` で終了し、registry から除去する。再発行しない
  (draft-ietf-moq-transport-23 §9.2 の SHOULD は満たさないことを doc に明記する)。
- session 終了時は従来どおり全 Track に `PUBLISH_DONE(GOING_AWAY = 0x4)` を送る。
  MSF §11.4 の VOD 化・恒久終了の独立 catalog は本 issue の対象外とし、既存の挙動を
  変えない。
- 認可トークンは既存の PUBLISH と同じく SETUP のトークンを使う。

## 完了条件

- 接続中に Track を追加でき、registry に Pending で登録され、PUBLISH_OK の後に Established と
  catalog の Track 追加が反映されること。REQUEST_ERROR の場合は Pending が除去され、
  catalog に追加されないこと。`send_publish_track` が Err の場合は registry に登録されない
  こと。PUBLISH_OK / REQUEST_ERROR を受け取らずに peer FIN / RESET_STREAM / STOP_SENDING で
  終端した場合は、`subscription_cleanup_ready` の Some(true) または None により Pending と
  Track Alias が解放されること。
- 追加した Track の独立 catalog が新しい Group の Object ID 0 に公開され、購読者が新しい
  Track を発見できること。
- 追加した Track への受信 SUBSCRIBE が受理され、`TrackSpec` の Object が publisher 自身の
  PUBLISH 購読と受信 SUBSCRIBE の両方へ届くこと。
- 接続中に動的 Track を終了でき、open な送信 stream と datagram を止めた後に、各購読の
  Request ID に `PUBLISH_DONE(TRACK_ENDED)` が送られ、catalog から Track が削除されること。
- 固定 Track の終了コマンドは拒否され、固定 Track の PUBLISH と配信が非退行であること。
- control GOAWAY と WebTransport drain の session 移行で、固定 Track は従来どおり再 PUBLISH
  され、動的 Track は `PUBLISH_DONE(GOING_AWAY)` で終了して registry から除去されること。
- request 単位 GOAWAY が動的 Track の PUBLISH を指した場合、`PUBLISH_DONE(GOING_AWAY)` で
  終了し、再発行されないこと。
- 同時に存在する固定 Track、動的 Track、受信 SUBSCRIBE、SUBSCRIBE_TRACKS 由来の PUBLISH の
  Track Alias が重複しないこと。
- 上記のテストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に置くこと。
- `crates/moq-pub/README.md` と関連 rustdoc を実装に合わせて更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の受理と、Track 追加・終了の SUBSCRIBE_TRACKS への追随 (0535)。
- TRACK_PROPERTY_FILTER の受理と評価 (0536)。
- catalog の delta update 生成。
- 動的 Track の session 移行 (control GOAWAY / WebTransport drain で再 PUBLISH すること)。
- 新しいカメラ・マイク入力の追加とエンコーダの動的生成。
- MSF §11.4 の VOD 化と恒久終了の独立 catalog。

## 解決方法

- `pipeline::run` に Track 制御チャネルを追加し、`TrackSpec` / `TrackObject` / `TrackCommand` /
  `TrackDelivery` を導入した。`main.rs` と `e2e-tests/tests/roundtrip.rs` の呼び出し側を更新した。
- 動的 Track の registry を追加し、Full Track Name、Track Properties、PUBLISH の Request ID、
  Track Alias、状態 (Pending / Established)、catalog の Track 定義、配送方式、Object 転送タスク、
  世代 ID を保持する。Track 追加時は Track Alias allocator で採番し、`send_publish_track` で
  PUBLISH を送る。Err の場合は registry に登録しない。
- PUBLISH_OK で Established にして catalog に Track を追加し、独立 catalog を再公開する。
  REQUEST_ERROR では Pending を除去する。tick で `subscription_cleanup_ready` が Some(true) /
  None の Pending を解放する。PUBLISH_OK 前に供給された Object は破棄することを README に明記した。
- 受信 SUBSCRIBE を動的 Track にも対応させ、`TrackSpec` の Object を publisher 自身の PUBLISH 購読と
  受信 SUBSCRIBE の両方へ配送する。Subgroup 配送は Group 単位で writer を保持し、途中参加の
  受信 SUBSCRIBE では FIRST_OBJECT を false にする。Datagram 配送は実送信し、peer の stream 終端を
  購読単位で処理する。
- 動的 Track の終了では open な writer を閉じ、`PUBLISH_DONE(TRACK_ENDED)` を各購読へ送り、
  registry と catalog から除去する。固定 Track の終了コマンドは拒否する。PUBLISH_DONE 後の
  Track Alias は再利用しない。
- control GOAWAY / WebTransport drain の session 移行では固定 Track を再 PUBLISH し、動的 Track は
  `PUBLISH_DONE(GOING_AWAY)` で終了して registry から除去する。request 単位 GOAWAY でも動的 Track を
  `PUBLISH_DONE(GOING_AWAY)` で終了し、catalog を再公開する。
- catalog の公開 JSON は動的 Track の追加・削除時に現在の設定で再構築する。動的 Track への FETCH は
  `REQUEST_NOT_SUPPORTED` で拒否する。
- TrackSpec の検証 (Track Name、catalog の Track Name、namespace、isLive と trackDuration、
  depends) を追加した。
- テストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に追加した。
  REQUEST_ERROR、send_publish_track Err、Pending 解放、catalog 再公開、受信 SUBSCRIBE と両購読への
  Object 配送、Track 終了、固定 Track 終了拒否、session 移行、request GOAWAY、Track Alias の一意性、
  STOP_SENDING 後の継続を検証する。
- `crates/moq-pub/README.md` と関連 rustdoc を更新した。
