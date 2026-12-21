# moq-pub が MAX_FILTER_RANGES を宣言し TRACK_PROPERTY_FILTER を扱う

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0528, 0534

## 目的

moq-pub は client SETUP で `MAX_FILTER_RANGES` を宣言しないため、core は
TRACK_PROPERTY_FILTER 付きの SUBSCRIBE_TRACKS と REQUEST_UPDATE を `INVALID_FILTER` で
拒否する。draft-ietf-moq-transport-23 §3.3.2 (Range Filters) / §3.6.1 (Filtering
SUBSCRIBE_TRACKS) / §9.1.6 (MAX FILTER RANGES) / §9.19.14 (TRACK_PROPERTY_FILTER) に従い、
フィルタ付き SUBSCRIBE_TRACKS を受理して Track を選別できるようにする。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の接続経路は
  `shiguredo_moqt::parameter::build_client_setup_options` で SETUP オプションを組み立てるが、
  この関数は `MAX_FILTER_RANGES` を追加しない。
- `src/session/core.rs` の `Session::local_max_filter_ranges` は未宣言の値を 0 とし、
  `Session::check_incoming_range_filters` は Range を 1 つ以上持つフィルタを
  `INVALID_FILTER` で拒否する。
- 0528 は TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS の受理と評価を範囲外にしている。
- `docs/missing-features.md` §5.6 に、moq-pub が `MAX_FILTER_RANGES` を宣言していない旨が
  記載されている。

## 設計方針

- `crates/tokio-moq/src/lib.rs` の `ConnectParams` と
  `shiguredo_moqt::parameter::build_client_setup_options` に `MAX_FILTER_RANGES` を指定する
  経路を追加する。moq-pub は `MAX_FILTER_RANGES` を 16 で宣言する。値の根拠は、moq-pub が
  扱う Track Property Filter の Range 数を 1 フィルタあたり数個と想定し、複数の
  SetID / Property Type を許す余裕として 16 とする。値を変更する場合は CLI ではなく
  定数で管理し、テストで宣言値を固定する。
- moq-pub は SUBSCRIBE_TRACKS の初期受理と `SubscribeTracksUpdated` で、
  `MessageParameters::track_property_filter_passes` を使って Track がフィルタを通過するかを
  判定する。
- フィルタを通過しない Track には PUBLISH も PUBLISH_SKIPPED も送らない。Track が
  フィルタを通過する場合だけ、0528 / 0535 の手順で PUBLISH を送る。
- フィルタの更新は、その後に追加される Track の選別に反映する。既に PUBLISH した Track を
  再 PUBLISH せず、既存の派生 PUBLISH 購読をフィルタの変更で終了させない (§9.5.2)。
- TRACK_PROPERTY_FILTER の Length 0 による削除は、以降の Track をフィルタなしとして扱う。
- 不正なフィルタ (Range 数の上限超過、重複、不正な Property Type) は core の
  `INVALID_FILTER` 検証に従い、アプリへ渡さない。
- moq-pub の CLI、README、docs を更新する。

## 完了条件

- moq-pub の SETUP に `MAX_FILTER_RANGES=16` が載ること。
- TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS が受理され、フィルタを通過する Track にだけ
  PUBLISH が送られること。通過しない Track には PUBLISH も PUBLISH_SKIPPED も送らないこと。
- フィルタの REQUEST_UPDATE で新しく通過する Track に PUBLISH が送られ、既に PUBLISH した
  Track は再 PUBLISH されないこと。
- Length 0 のフィルタ削除後に追加された Track がフィルタなしとして扱われること。
- 上限超過や不正なフィルタが core の `INVALID_FILTER` で拒否され、moq-pub が応答を重ねない
  こと。
- 既存の SUBSCRIBE_TRACKS と PUBLISH が非退行であること。
- 上記のテストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に置くこと。
- `docs/missing-features.md` §5.6、`crates/README.md`、`crates/tokio-moq/README.md`、
  `crates/moq-pub/README.md` を実装に合わせて更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の初期受理と PUBLISH の送信 (0528)。
- 接続中の Track 追加・終了と catalog 更新 (0534)。
- Track の追加・終了・REQUEST_UPDATE への追随 (0535)。
