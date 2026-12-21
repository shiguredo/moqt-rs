# moq-pub に接続中の Track 追加・終了と catalog 更新を追加する

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0525, 0527

## 目的

moq-pub は接続確立時に catalog / video / audio / SAP timeline の PUBLISH を固定で送り、
セッション中に Track を追加・終了する経路がない。そのため SUBSCRIBE_TRACKS の
「後から publish された Track へ PUBLISH する」「Track 終了で PUBLISH_DONE を送る」という
挙動を moq-pub で実装・検証できない。draft-ietf-moq-transport-23 §9.8 (PUBLISH) /
§9.9 (PUBLISH_DONE) / §12.4 (Publish Done Codes) と MSF draft-02 §5.1.6 (Delta Update) に
従い、接続中の Track 追加・終了と catalog 更新を扱えるようにする。

## 現状

- `crates/moq-pub/src/pipeline/session.rs` の `publish_all_tracks` は接続確立時と
  GOAWAY の session 移行時に 1 回だけ呼ばれ、catalog / video / audio / SAP timeline を
  固定で PUBLISH する。接続中に新しい Track を PUBLISH する経路はない。
- Track 単位の終了もない。入力終了は `handle_video_input` / `handle_audio_input` から
  パイプライン全体の終了になり、`PUBLISH_DONE` はパイプライン終了時
  (`finish_publish_streams` / `finish_peer_subscriptions`) と移行時の旧 PUBLISH 終端で
  送られる。
- `crates/moq-pub/src/cli.rs` の `Config` と `crates/moq-pub/src/catalog.rs` の catalog は
  起動時に固定で、接続中の Track 追加・削除を反映する経路がない。
- `crates/moq-pub/src/pipeline.rs` の `pipeline::run` は Track の追加・終了を受け取る
  制御入力を持たない。
- `docs/missing-features.md` の「アプリ機能として欠けているもの」に「ライブ中の track
  追加への追随」が未対応として記載されている。

## 設計方針

- moq-pub に接続中の Track を管理する registry を置き、Full Track Name、Track Properties、
  PUBLISH の Request ID と Track Alias、状態 (Pending / Established / Ended)、catalog の
  Track 定義を保持する。既存の固定 Track も registry に載せる。
- `pipeline::run` に Track の追加・終了を受け取る制御チャネルを追加する。既存の呼び出し
  側は制御チャネルを使わない入口から同じ実装を呼べるようにし、API の破壊的変更を避ける。
  制御コマンドは、Track の追加 (`TrackSpec`)、Track の終了 (Full Track Name) とする。
- `TrackSpec` は config.namespace と同じ namespace、Track Name、Track Properties、
  catalog の Track 定義、Object の供給元 (チャネル) を持つ。新しいカメラ・マイク入力の
  追加やエンコーダの動的生成は範囲外とし、Object はアプリが供給する。
- Track の追加では、新しい Request ID と Track Alias を採番して PUBLISH を送り、
  PUBLISH_OK を待つ (§9.8)。PUBLISH_OK を受けたら registry に Established として登録し、
  catalog に Track を追加する (MSF §5.1.6 の add)。PUBLISH が REQUEST_ERROR で拒否された
  場合は registry と catalog に追加しない。
- Track の終了では、その Track の open な outgoing data stream を閉じてから
  `PUBLISH_DONE(TRACK_ENDED = 0x2)` を送る (§9.9 / §12.4)。§9.9 の MUST NOT に従い、
  開くことになる stream をすべて閉じるまで PUBLISH_DONE を送らない。送信後は registry から
  除去し、catalog から Track を削除する (MSF §5.1.6 の remove)。
- session 終了時は従来どおり全 Track に `PUBLISH_DONE(GOING_AWAY = 0x4)` を送る。
  MSF §11.4 の VOD 化・恒久終了の独立 catalog は本 issue の対象外とし、既存の挙動を
  変えない。
- control GOAWAY の session 移行では、新しい session で固定 Track と動的 Track を
  再 PUBLISH し、Request ID と Track Alias を差し替える。catalog も新しい session で
  再構築する。
- catalog の更新は MSF §5.1.6 の delta update (add / remove) を基本とし、必要なら次の
  Group の先頭で独立 catalog を公開する。catalog の Object は新しい Group の先頭に置く。
- Track 追加・終了の操作は、既存の受信 SUBSCRIBE と SUBSCRIBE_TRACKS の派生 PUBLISH の
  両方から参照できるようにする。SUBSCRIBE_TRACKS への追随は別 issue で扱う。
- 認可トークンは既存の PUBLISH と同じく SETUP のトークンを使う。

## 完了条件

- 接続中に Track を追加でき、PUBLISH_OK の後に registry と catalog に登録されること。
- 追加した Track の catalog 更新が購読者へ届き、新しい Track を発見できること。
- 接続中に Track を終了でき、open な outgoing data stream を閉じた後に
  `PUBLISH_DONE(TRACK_ENDED)` が送られ、catalog から Track が削除されること。
- session 終了時は従来どおり `PUBLISH_DONE(GOING_AWAY)` が送られること。
- control GOAWAY の session 移行後に、固定 Track と動的 Track が新しい session で
  再 PUBLISH されること。
- 既存の固定 Track の PUBLISH と配信が非退行であること。
- 上記のテストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に置くこと。
- `crates/moq-pub/README.md` と `docs/missing-features.md` の該当記述を更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の受理と、Track 追加・終了の SUBSCRIBE_TRACKS への追随。
- TRACK_PROPERTY_FILTER の受理と評価。
- 新しいカメラ・マイク入力の追加とエンコーダの動的生成。
- MSF §11.4 の VOD 化と恒久終了の独立 catalog。
