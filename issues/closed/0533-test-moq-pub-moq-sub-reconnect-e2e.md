# moq-pub / moq-sub の publisher 再接続 E2E テストを追加する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21
- Deps-Closed: 0527, 0528, 0531, 0532

## 目的

moq-pub と moq-sub が実 relay を介して publisher 再接続後も再生を継続することを E2E で
固定する。既存の `e2e-tests/tests/roundtrip.rs` は publisher と subscriber を同一プロセスで
起動し、publisher の再接続を扱っていない。`--subscribe-tracks` を有効にした moq-sub が
catalog を SUBSCRIBE で取得し、video / audio を SUBSCRIBE_TRACKS の PUBLISH で受け、
publisher の再接続後に新しい PUBLISH へ再生を引き継ぐことを確認する。

## 現状

- `e2e-tests/tests/roundtrip.rs` は publisher と subscriber を同一プロセスで起動し、
  再接続を扱わない。
- sora-moq 側には moqt-js devtools の publisher 再接続を確認する E2E があるが、
  moq-pub / moq-sub では確認していない。
- moqt-rs の e2e-tests は実 relay を環境変数 `MOQT_E2E_URL` で指定し、`#[ignore]` で実行する。
- 0531 は `--subscribe-tracks` を「SUBSCRIBE_TRACKS で video / audio の PUBLISH を受けて
  再生・録画する」に変更する。0532 は publisher 再接続後の新しい PUBLISH を同じ役割の再生へ
  引き継ぐ。
- draft-ietf-moq-transport-23 §3.6.3 は、publisher 再接続後に relay が新しい PUBLISH を
  下流へ送ることを MAY とする。実 relay が新しい PUBLISH を送らない場合、この E2E は
  成立しない。

## 設計方針

- `e2e-tests/tests/roundtrip.rs` に
  `publish_and_subscribe_publisher_reconnect_roundtrip` を追加する。既存の
  `start_publisher` / `start_subscriber` 系のヘルパーを使い、subscriber には
  `--subscribe-tracks` を渡す。必要なヘルパー引数が足りない場合は、既存テストを壊さない
  範囲でヘルパーを拡張する。`start_publisher` は `--no-audio` を固定で渡しているため、
  音声も配信できるように引数を追加する。`start_subscriber` は `--subscribe-tracks` を
  受け取れるように引数を追加する。
- テストの手順は次のとおりとする。
  1. `MOQT_E2E_URL` の relay に publisher 1 を接続し、live の映像と音声を配信する。
  2. subscriber を `--subscribe-tracks` 付きで起動し、catalog を SUBSCRIBE で取得させ、
     video / audio の PUBLISH を再生・録画させる。
  3. subscriber が映像と音声のフレームを受け取るまで待つ。
  4. publisher 1 を shutdown し、パイプラインの終了を待つ。
  5. 同じ namespace / track で publisher 2 を起動する。
  6. subscriber が publisher 2 の新しい PUBLISH へ引き継ぎ、再接続後も映像と音声の
     フレームを受け取り続けることを確認する。
- publisher 2 の起動は、publisher 1 の終了と relay の所有解放を待ってから行う。
  `Publisher::stop` が待つのはローカルのパイプライン終了だけであり、relay の所有解放は
  別である。所有解放を観測する API はないため、publisher 2 の起動を次の再試行ループで行う。
  - `RECONNECT_READY_TIMEOUT = 25 秒` を期限とし、`RETRY_INTERVAL` (1 秒) ごとに再試行する。
    moq-sub の QUIC は既定で keepalive を有効にせず `max_idle_timeout` が 30 秒のため、
    待ちの上限を idle timeout より短くして subscriber の session が切れないようにする。
  - 起動した publisher 2 の `Publisher::is_finished` が真になったら `take_result` で結果を
    確認し、失敗なら次の試行へ進む。
  - publisher 1 停止後、`RECONNECT_QUIET_PERIOD = 2 秒` の間フレームが届かなくなるまで
    subscriber のフレームチャネルを drain し、その時点の最後の映像 `timestamp_us` と音声
    `pts_us` を記録する。これにより publisher 1 の遅延フレームを publisher 2 の新しい
    フレームと誤認しない。publisher 2 起動後、それより大きい `timestamp_us` / `pts_us` の
    映像 / 音声フレームを受け取ったら成功とする。
  - 期限までに成功しなければテストを失敗させる。
- 再接続後の確認は、映像と音声のフレームが再接続前と同じように届くこと、PTS が再接続前後で
  単調に進むこと、publisher 1 停止時点より MP4 のサイズが増加していること、subscriber の
  パイプラインが終了していないこととする。MP4 のサイズは publisher 1 停止時点と publisher 2
  のフレーム受信後に記録し、再接続後も録画が継続したことを確認する。
- 実 relay が新しい PUBLISH を送ることを前提とする。CI の relay ジョブは新しい PUBLISH を
  送る sora-moq の relay を使う。`--ignored` で常に実行し、relay が新しい PUBLISH を送らない
  場合はテストを失敗させる。環境変数によるスキップは追加しない。
- `#[ignore]` を付け、`MOQT_E2E_URL` を設定した
  `cargo test -p e2e-tests -- --ignored` で実行する。既存の E2E と同じ実行方法とする。
- `e2e-tests/README.md` のテスト一覧とテスト数、必要な環境変数、実行方法を更新する。
- `.github/workflows/e2e-test.yml` の「relay を必要とする 18 テスト」のコメントをテスト数に
  合わせて更新する。

## 完了条件

- publisher を停止・再接続した後も、`--subscribe-tracks` の moq-sub が video / audio を
  受信し、MP4 への録画と PTS の進行を継続する E2E テスト
  `publish_and_subscribe_publisher_reconnect_roundtrip` があること。
- テストが `#[ignore]` 付きで、`MOQT_E2E_URL` を設定した
  `cargo test -p e2e-tests -- --ignored` で実行できること。
- publisher 2 の起動が `RECONNECT_READY_TIMEOUT` と `RETRY_INTERVAL` の再試行ループで行われ、
  relay の所有解放待ちを固定の sleep で代用しないこと。待ちの上限は QUIC の idle timeout
  (30 秒) より短いこと。
- publisher 1 停止後に `RECONNECT_QUIET_PERIOD` の間フレームが届かなくなるまでフレーム
  チャネルを drain し、最後の映像 `timestamp_us` / 音声 `pts_us` を記録すること。publisher 2
  起動後にそれより大きい値のフレームを受信して再接続を判定すること。
- publisher 1 停止時点より MP4 のサイズが増加し、再接続後も録画が継続したことを確認する
  こと。
- 既存の e2e-tests が非退行であること。
- `e2e-tests/README.md` のテスト一覧・テスト数・実行方法・必要な環境変数を更新すること。
- `.github/workflows/e2e-test.yml` のテスト数コメントを更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- sora-moq 側の relay 実装変更。
- moqt-js の devtools の E2E 変更。
- 通常 SUBSCRIBE モードの再接続 E2E。
- 新しい PUBLISH を送らない relay 向けのスキップ条件。

## 解決方法

- `e2e-tests/tests/roundtrip.rs` に `publish_and_subscribe_publisher_reconnect_roundtrip` を
  `#[ignore]` 付きで追加した。
- subscriber には `--subscribe-tracks` を渡し、publisher 1 の停止・drain・publisher 2 の
  再接続後も映像と音声のフレームを受信し、PTS が進み、MP4 のサイズが増加することを確認する。
- publisher 2 は `RECONNECT_READY_TIMEOUT` (25 秒) と `RETRY_INTERVAL` (1 秒) の再試行ループで
  起動する。最後にフレームを受信した時刻から 25 秒を測るため、待ちの上限は QUIC の idle
  timeout (30 秒) より短い。
- publisher 1 停止後は `RECONNECT_QUIET_PERIOD` (2 秒) の間フレームが届かなくなるまで drain し、
  最後の映像 `timestamp_us` と音声 `pts_us` を記録する。publisher 2 起動後にそれより大きい値の
  フレームを受信して再接続と判定する。
- `start_publisher` に音声を配信する引数を追加し、`start_subscriber` / `start_subscriber_inner`
  に `--subscribe-tracks` を受け取る引数を追加した。既存テストは従来と同じ引数で動作する。
- `e2e-tests/README.md` のテスト一覧・テスト数・実行方法を更新し、
  `.github/workflows/e2e-test.yml` のテスト数コメントを 19 に更新した。
- 実 relay が必要なため、`MOQT_E2E_URL` を設定した `--ignored` 実行は環境のある CI で行う。
