# moq-pub が MAX_FILTER_RANGES を宣言し TRACK_PROPERTY_FILTER を扱う

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21
- Deps-Closed: 0525, 0526, 0528, 0534, 0535

## 目的

moq-pub は client SETUP で `MAX_FILTER_RANGES` を宣言しないため、core は Range を 1 つ以上
持つ TRACK_PROPERTY_FILTER 付きの SUBSCRIBE_TRACKS と REQUEST_UPDATE を `INVALID_FILTER` で
拒否する。draft-ietf-moq-transport-23 §3.3.2 (Range Filters) / §3.6.1 (Filtering
SUBSCRIBE_TRACKS) / §9.1.6 (MAX FILTER RANGES) / §9.19.14 (TRACK_PROPERTY_FILTER) に従い、
`MAX_FILTER_RANGES` を宣言し、TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS を受理して Track を
選別できるようにする。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の接続経路は
  `shiguredo_moqt::parameter::build_client_setup_options` で SETUP オプションを組み立てるが、
  この関数は `MAX_FILTER_RANGES` を追加しない。
- `src/session/core.rs` の `Session::local_max_filter_ranges` は未宣言の値を 0 とし、
  `Session::check_incoming_range_filters` は Range を 1 つ以上持つフィルタを
  `INVALID_FILTER` で拒否する。Range 0 の TRACK_PROPERTY_FILTER は受理される。
- 0528 は TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS の受理と評価を範囲外にしている。
- 0535 は SUBSCRIBE_TRACKS のライフサイクル変化に追随するが、TRACK_PROPERTY_FILTER の
  更新は範囲外にしている。
- `docs/missing-features.md` §5.6 に、`crates/tokio-moq/src/lib.rs` が送る SETUP が
  `MAX_FILTER_RANGES` を宣言しない旨が記載されている。
- moq-pub の `serve_media_fetch` は Range Filter 付き FETCH を `REQUEST_NOT_SUPPORTED` で
  拒否する。一方、catalog FETCH (`serve_peer_request`) と catalog fill fetch
  (`serve_catalog_fill_fetch`) は Range Filter を検査していない。
- `serve_media_fill_fetch` は `has_range_filters` を `MediaCache::plan` へ渡し、Range Filter
  付きでも拒否せず marker 付きで配信している。
- `MAX_FILTER_RANGES` は TRACK_PROPERTY_FILTER 専用ではなく、SUBSCRIBE / FETCH /
  SUBSCRIBE_TRACKS の全 Range Filter の総数上限である (§9.1.6)。

## 設計方針

- `crates/tokio-moq/src/lib.rs` の `ConnectParams` に `max_filter_ranges: Option<u64>` を
  追加し、`connect_resolved` から `establish_quic` / `establish_qmux` / `establish_wt` /
  `establish_wt_h2` を経由して `shiguredo_moqt::parameter::build_client_setup_options` へ渡す。
  `build_client_setup_options` に `max_filter_ranges` 引数を追加する。`None` は SETUP に
  `MAX_FILTER_RANGES` を載せず、既存の未宣言 (既定 0) を保つ。moq-pub は `Some(16)` を設定し、
  moq-sub とテストの既存呼び出しは `None` とする。
- `ConnectParams` の構造体リテラル、`establish_*` の呼び出し、`build_client_setup_options` の
  呼び出しをすべて更新する。`skills/shiguredo-moqt/SKILL.md` の
  `build_client_setup_options` のシグネチャも更新する。
- 値 16 は 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS / FETCH に対する全 Range Filter パラメータの
  Range 総数の上限である。1 フィルタあたりの上限ではない。FILL_PARAMETERS の内側の Range
  Filter も同じ予算を消費する。値を変更する場合は moq-pub の定数で管理し、CLI オプションは
  追加しない。
- moq-pub は TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS とその REQUEST_UPDATE を扱う。
  Track の選別は、SUBSCRIBE_TRACKS の初期受理、Track が Established になったとき (0535)、
  `SubscribeTracksUpdated` の 3 か所で、その要求の現在の累積パラメータを使って
  `MessageParameters::track_property_filter_passes` で判定する。
- TRACK_PROPERTY_FILTER を通過しない Track には PUBLISH も PUBLISH_SKIPPED も送らない。
  Track が通過する場合だけ、0528 / 0535 の手順で PUBLISH を送る。
- フィルタの更新では、既に存在する未 PUBLISH の Track も現在のフィルタで再評価し、新たに
  通過する Track に PUBLISH を送る。既に PUBLISH した Track は再 PUBLISH せず、既存の派生
  PUBLISH 購読をフィルタの変更で終了させない。§9.5.2 は prefix 更新について既存購読に影響
  しないと定めるものであり、フィルタ更新で既存購読を終了させないことは本実装の設計判断と
  する。
- TRACK_PROPERTY_FILTER の Length 0 による削除は、以降の選別と再評価をフィルタなしとして
  扱う。
- `MAX_FILTER_RANGES` を宣言すると、core は TRACK_PROPERTY_FILTER 以外の Range Filter も
  受理するようになる。受信 SUBSCRIBE とその REQUEST_UPDATE の Object 系 Range Filter は
  Session が `object_passes_filters` で評価する。moq-pub は Session の送出経路を使って Object
  を送るため、Object 系 Range Filter の評価をアプリ側で重複実装しない。
- FETCH と fill fetch には moq-pub 側で Object を選別する経路がないため、Range Filter を
  次のように拒否する。
  - FETCH に Range Filter がある場合は `REQUEST_NOT_SUPPORTED` で拒否する。media FETCH の
    既存の拒否に加え、catalog FETCH も `FETCH_OK` を送る前に拒否する。
  - fill fetch に Range Filter がある場合は、catalog fill fetch と media fill fetch の
    両方で Object を送る前に拒否する。fill fetch には REQUEST_ERROR が無いため、既存の
    `reject_fill_fetch` と同じく reset で失敗を伝える。media fill fetch の既存の
    `has_range_filters` marker 処理は、この拒否に置き換える。
- 不正なフィルタ (Range 数の上限超過、重複、不正な Property Type) は core の
  `INVALID_FILTER` 検証に従う。拒否された SUBSCRIBE_TRACKS では
  `SubscribeTracksReceived` は発行されないが、`ClientEvent::Request(SubscribeTracks)` は
  アプリへ届く。0528 のとおり `serve_peer_request` では SubscribeTracks を処理も応答もせず、
  moq-pub が REQUEST_ERROR を重ねないようにする。
- `Session::send_publish` が TRACK_PROPERTY_FILTER 不通過で `LocalFilterMismatch` を返した
  場合は、PUBLISH を送っていない記録前失敗として扱い、PUBLISH_SKIPPED を送らない。
  0528 の PUBLISH_SKIPPED 条件に「TRACK_PROPERTY_FILTER 不通過の `LocalFilterMismatch` を
  除く」ことを、0536 の実装で反映する。moq-pub は `LocalFilterMismatch` を受けたら
  PUBLISH も PUBLISH_SKIPPED も送らず、その要求の送信済み / skipped の記録も更新しない。
- `LocalFilterMismatch` を moq-pub が識別できるよう、0525 の `send_publish_track` は
  `Session::send_publish` のエラーを `SendPublishTrackError::SendRequest(SendRequestError)` と
  して区別して返す契約にする (少なくとも `LocalFilterMismatch` を他の記録前失敗と区別
  できる)。0536 の実装でこの契約を反映する。
- `moq-pub` の CLI は変更しない。README、rustdoc、`docs/missing-features.md` を更新する。

## 完了条件

- `build_client_setup_options` の単体テストで、`max_filter_ranges: Some(16)` が
  `SETUP_OPTION_MAX_FILTER_RANGES` を値 16 で載せ、`None` が載せないことが固定されること。
- moq-pub の SETUP に `MAX_FILTER_RANGES=16` が載り、moq-sub の SETUP には載らないこと。
- TRACK_PROPERTY_FILTER 付き SUBSCRIBE_TRACKS が受理され、初期受理・Track の Established・
  フィルタの REQUEST_UPDATE の各時点で、通過する Track にだけ PUBLISH が送られること。
  通過しない Track には PUBLISH も PUBLISH_SKIPPED も送られないこと。
- フィルタの REQUEST_UPDATE で、既存の未 PUBLISH の Track が新たに通過した場合に PUBLISH が
  送られ、既に PUBLISH した Track は再 PUBLISH されず、既存の派生 PUBLISH 購読が維持される
  こと。
- Length 0 のフィルタ削除後に追加された Track と再評価された Track がフィルタなしとして
  扱われること。
- `LocalFilterMismatch` の場合は PUBLISH_SKIPPED が送られず、送信済み / skipped の記録が
  更新されないこと。`send_publish_track` が `LocalFilterMismatch` を他の記録前失敗と区別して
  返すこと。
- 受信 SUBSCRIBE とその REQUEST_UPDATE の Object 系 Range Filter が Session で評価され、
  フィルタを通過しない Object が送られないこと。
- Range Filter 付きの catalog FETCH、catalog fill fetch、media fill fetch がそれぞれ
  `REQUEST_NOT_SUPPORTED` または reset で拒否され、media FETCH の既存の拒否が非退行で
  あること。既存の media fill fetch の `has_range_filters` marker テストも拒否のテストへ
  更新すること。
- 上限超過や不正なフィルタが core の `INVALID_FILTER` で拒否され、moq-pub が応答を重ねない
  こと。拒否された SUBSCRIBE_TRACKS で `ClientEvent::Request(SubscribeTracks)` が届いても
  moq-pub が処理しないことをテストで確認すること。
- 既存の SUBSCRIBE_TRACKS と PUBLISH が非退行であること。
- 上記のテストを `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` と
  `src/parameter.rs` の単体テストに置くこと。既存の `peer_integration_tests.rs` の
  「SETUP は MAX_FILTER_RANGES を広告しない」コメントも更新すること。
- `docs/missing-features.md` §5.6、`crates/README.md`、`crates/tokio-moq/README.md`、
  `crates/moq-pub/README.md`、`skills/shiguredo-moqt/SKILL.md` を実装に合わせて更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の初期受理と PUBLISH の送信 (0528)。
- 接続中の Track 追加・終了と catalog 更新 (0534)。
- Track の追加・終了、prefix / PAUSED の REQUEST_UPDATE への追随 (0535)。
  TRACK_PROPERTY_FILTER の REQUEST_UPDATE は本 issue で扱う。
- FETCH と fill fetch の Range Filter 評価。本 issue では拒否する。
- SUBSCRIBE とその REQUEST_UPDATE の Object 系 Range Filter の評価。Session が行う。
- 新しいカメラ・マイク入力の追加とエンコーダの動的生成。

## 解決方法

- `ConnectParams` に `max_filter_ranges` を追加し、`build_client_setup_options` まで渡すようにした。
  `Some(n)` は SETUP に `MAX_FILTER_RANGES` を載せ、`None` は未宣言のままにする。moq-pub は 16 を
  宣言し、moq-sub と既存テストの呼び出しは `None` とする。
- moq-pub の派生 PUBLISH 送信で、要求の現在の累積パラメータによる
  `track_property_filter_passes` 判定を行うようにした。SUBSCRIBE_TRACKS の初期受理、動的 Track の
  Established、`SubscribeTracksUpdated` の各経路で判定し、通過しない Track には PUBLISH も
  PUBLISH_SKIPPED も送らない。Length 0 のフィルタ削除はフィルタなしとして扱う。
- フィルタ更新で既存の未 PUBLISH Track を再評価し、新たに通過する Track へ PUBLISH を送る。
  既に PUBLISH した Track は再 PUBLISH せず、既存の派生 PUBLISH 購読を維持する。
- `send_publish_track` が `SendPublishTrackError::SendRequest(SendRequestError::LocalFilterMismatch)` を
  返す契約にし、moq-pub は LocalFilterMismatch で PUBLISH_SKIPPED を送らず、送信済み / skipped の
  記録も更新しない。
- Range Filter 付きの catalog FETCH と media FETCH を `REQUEST_NOT_SUPPORTED` で拒否し、
  catalog fill fetch と media fill fetch は reset で拒否する。media fill fetch の既存 marker 処理を
  この拒否へ置き換えた。
- テストを `src/parameter.rs` と `crates/moq-pub/src/pipeline/tests/peer_integration_tests.rs` に
  追加した。MAX_FILTER_RANGES の SETUP、TRACK_PROPERTY_FILTER の初期受理 / Established / 更新、
  Length 0 削除、LocalFilterMismatch、受信 SUBSCRIBE / REQUEST_UPDATE の Object 系 Range Filter、
  catalog / media FETCH と fill fetch の拒否、INVALID_FILTER の二重応答なしを検証する。
- `docs/missing-features.md` §5.6、`crates/README.md`、`crates/tokio-moq/README.md`、
  `crates/moq-pub/README.md`、`skills/shiguredo-moqt/SKILL.md` を更新した。
