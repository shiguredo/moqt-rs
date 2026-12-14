# moq-pub と moq-sub のマルチパス検証機能を追加する

- Created: 2026-12-14
- Completed: 2026-12-14
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

moq-pub と moq-sub で、自動のインターフェース選択に依存せず、特定のアドレスから追加パスを開いて検証できるようにする。あわせて、どのパスがどれだけデータを運んだかを CLI のログだけで確認できるようにする。

実回線の検証では、5G の IPv6 link-local が自動選択されてパス検証に失敗した。また、パスごとの送受信量はインターフェースのカウンタや pcap でしか分からなかった。これらを CLI の機能で扱えるようにする。

## 現状

- `MultipathOptions` にはモード、インターフェースフィルタ、自動開設の間隔、keep-alive、スケジューラー、再送、損失検出しかない。
- 追加パスはネットワーク監視の自動選択でしか開けず、ローカルアドレスを明示できなかった。
- `PathSnapshot` にはパス単位の統計があるが、CLI から定期的に出す手段がなかった。
- 初期パスのローカルアドレスも指定できず、5G を最初のパスにしたくても URL の解決結果と経路に依存していた。

## 設計方針

- `MultipathOptions` に `explicit_paths`、`stats_interval`、`local_bind` を追加する。
- `ExplicitPath` はローカルアドレスと任意のリモートアドレスを持ち、`LOCAL` または `LOCAL=REMOTE` の形式で CLI から解釈する。
- 接続時に `Connection::open_path` で明示パスを開く。検証の完了は待たず、パスイベントと統計で状態を観測する。
- `stats_interval` を指定したときは、接続中に全パスのスナップショットを `tracing::info!` に出す。
- 初期パスのローカルアドレスを `local_bind` で固定できるようにする。リモートとアドレスファミリが異なる場合はエラーにする。
- Path ID の上限は `max(4, 自動で開くパス数 + 明示パス数)` とする。

## 完了条件

- `--multipath-open-path` で明示したパスが接続時に開設され、検証される。
- `--multipath-stats-ms` で Path ID、状態、RTT、送受信バイト数、パケット数、損失数が定期的に出る。
- `--multipath-bind` で初期パスのローカルアドレスを固定できる。
- moq-pub と moq-sub の両方で同じオプションが使える。
- パース、検証、明示パス開設のテストがある。
- `docs/multipath.md` に使い方が書かれている。

## 解決方法

- `crates/tokio-moq/src/multipath.rs` に `ExplicitPath`、`parse_explicit_paths`、`MultipathOptions::explicit_paths`、`MultipathOptions::stats_interval`、`MultipathOptions::local_bind` を追加した。明示パスが `initial_max_path_id` を超える場合と、統計間隔が 0 の場合を拒否する。
- `crates/tokio-moq/src/quic/connection.rs` で、接続時に `NewPath` を使って明示パスを開く。初期パスのソケットは `local_bind` があればそのアドレスにバインドし、アドレスファミリがリモートと異なる場合は `InvalidState` を返す。
- `crates/tokio-moq/src/quic/tobi.rs` に `spawn_path_stats` を追加し、`PathSnapshot` の状態、RTT、輻輳ウィンドウ、送受信量、損失、再送を 1 行で出す。
- `crates/moq-pub/src/cli.rs` と `crates/moq-sub/src/cli.rs` に `--multipath-open-path`、`--multipath-stats-ms`、`--multipath-bind` を追加した。
- `docs/multipath.md` にフラグ、`LOCAL=REMOTE` の書式、IPv6 の角括弧、統計の見方を追記した。
- テストでパース、異常値、CLI への反映、ループバックでの明示パス開設を確認した。公開 relay への IPv4 接続で、明示パスが検証され、統計に path 0 と path 1 の送受信量が出ることも確認した。
