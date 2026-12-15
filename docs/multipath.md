# Multipath QUIC

tobi-quic の Multipath QUIC (RFC 10069) を tokio-moq から使うための設定と、moq-pub / moq-sub での指定方法をまとめる。

Multipath QUIC は 1 つの QUIC 接続に複数のネットワークパスを持たせる拡張である。Wi-Fi とモバイル回線のように複数の回線がある端末で、回線が切れたときの切り替え、複数回線の帯域の集約、待機回線の保持ができる。パスの開設・検証・切り替えは QUIC 層が行うため、MOQT の Session とメッセージはパスを意識しない。どのパスでデータが運ばれても、MOQT のストリームと DATAGRAM は同じように処理される。

## 利用できるビルドと経路

Multipath QUIC を利用できるのは、tobi-quic の native QUIC 経路 (`--transport quic`) だけである。tobi-quic は Windows でも動作するが、Multipath QUIC は Windows では実装されていない。

| 経路 / プラットフォーム | Multipath QUIC |
| --- | --- |
| native QUIC (`--transport quic`、Windows 以外) | 利用できる |
| `wt-h3` / `wt-h2` / `qmux` | 利用できない (Multipath は native QUIC の機能である) |
| Windows ビルド | 利用できない (tobi-quic が Windows で Multipath QUIC を実装していない) |

`--transport auto` は WebTransport / QMux の候補も競争するため、Multipath を指定した場合はエラーになる。`--transport quic` を明示すること。

```bash
# Multipath を使う
cargo run -p moq-sub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example --multipath handover
```

既定は `off` であり、`--multipath` を指定したときだけ Multipath QUIC を広告する。無効の場合は `initial_max_path_id` を広告しないため、ピアが追加パスを開くこともない。

## CLI オプション

moq-pub と moq-sub で同じオプションを使う。

| オプション | デフォルト | 説明 |
| --- | --- | --- |
| `--multipath` | `off` | パスの使い方 (`off` / `handover` / `aggregate` / `backup`)。`off` 以外で Multipath QUIC を広告する |
| `--multipath-bind` | (リモートに合わせる) | 初期パスのローカルアドレス。`ADDR:PORT` で指定し、ポート 0 は OS が選ぶ。リモートとアドレスファミリが異なる場合はエラーになる |
| `--multipath-interface` | (すべて) | 自動でパスを開くインターフェース名のカンマ区切り。`--multipath-interface-deny` とは同時に指定できない |
| `--multipath-interface-deny` | | 自動でパスを開かないインターフェース名のカンマ区切り |
| `--multipath-max-paths` | `2` | 初期パスを含む、同時に保持するパスの上限 (1〜64)。`--multipath-open-path` で開くパスはこの上限では制限しない |
| `--multipath-initial-max-path-id` | (Path 数から算出) | 相手へ広告する Path ID の上限 (1〜64)。省略時は `max(4, --multipath-max-paths - 1 + 明示のパス数)`。指定する場合は `--multipath-max-paths - 1 + 明示のパス数` 以上でなければならない |
| `--multipath-max-concurrent-validations` | `4` | 同時に検証する追加パスと migration の上限 (1 以上) |
| `--multipath-network-monitor-ms` | (監視しない) | ネットワークインターフェースの増減を監視する間隔 (ms)。変化に応じてパスを自動で開閉する |
| `--multipath-keep-alive-ms` | (アイドルタイムアウトから算出) | 待機パスに keep-alive を送る間隔 (ms) |
| `--multipath-open-path` | (なし) | 接続後に開く追加パスのカンマ区切り。`LOCAL` または `LOCAL=REMOTE` で、IPv6 アドレスは `[ADDR]:PORT` と角括弧で囲む。ローカルポート 0 は OS が選ぶ |
| `--multipath-stats-ms` | (出さない) | パス別の状態と累積統計をログに出す間隔 (ms) |
| `--multipath-data-scheduler` | (モードの既定) | 新規データの送信パス (`min-rtt` / `min-completion-time` / `blest-like` / `round-robin` / `rate-aware` / `weighted-round-robin` / `weighted-round-robin-delivery-rate` / `blest` / `redundant`) |
| `--multipath-redundant-paths` | `2` | `redundant` のときにデータを複製するパスの最大数 (1〜8)。`--multipath-data-scheduler redundant` と同時にだけ指定できる |
| `--multipath-ack-path` | (モードの既定) | ACK を返送するパス (`shortest-path` / `same-path` / `sticky`) |
| `--multipath-retransmission` | `same-path-then-cross-path` | STREAM データの再送パス (`same-path-then-cross-path` / `cross-path-immediate` / `earliest-recovery-path` / `selective-duplicate`) |
| `--multipath-loss-detection` | `tolerant` | パケット損失検出の閾値 (`tolerant` / `rfc9002`) |
| `--multipath-congestion-control` | (モードの既定) | 輻輳制御 (`newreno` / `cubic` / `bbrv2` / `bbrv3` / `cuback` / `balm` / `lia`) |

`--multipath-interface` と `--multipath-interface-deny` は、ネットワーク監視を有効にしたときだけ意味を持つ。監視しない場合でも、ピアが開いたパスと `Connection::open_path` で開いたパスは Multipath の対象になる。

インターフェース名を指定しない場合、`lo` などのループバックインターフェースも自動開設の対象になる。ネットワーク監視がループバックのアドレスを選ぶと、リモートへのパス検証に失敗して接続が切れることがある。自動開設を使う場合は `--multipath-interface` で使う物理インターフェースを明示するか、`--multipath-interface-deny lo` を指定する。

`--multipath-max-paths` は初期パスを含む、同時に保持するパスの上限である。明示パスはこの上限では止められないが、アクティブなパス数に数えられる。Path ID の上限は、自動開設に必要な `max_paths - 1` 本と明示パス数の合計を下限とする。

`--multipath-bind` は初期パスのローカルアドレスを固定する。特定の回線を最初のパスにしたいときに使う。ホスト名で接続する場合は Happy Eyeballs が選んだアドレスファミリに合わせる必要があるため、IPv4 に固定したい場合は URL も IPv4 のアドレスを指定する。

### 明示パスを開く

`--multipath-open-path` は、ネットワーク監視やインターフェースフィルタを使わずに、指定したローカルアドレスから追加パスを開く。カンマ区切りで複数指定できる。

```bash
moq-pub --url moqt://127.0.0.1:4443 --namespace moq-example \
  --multipath aggregate \
  --multipath-open-path '192.168.0.240:0=203.0.113.10:443' \
  --multipath-stats-ms 1000
```

`LOCAL` だけを指定した場合は初期パスのリモートアドレスを使う。ローカルポートに 0 を指定すると OS が空いているポートを選ぶ。IPv6 アドレスは `[2001:db8::1]:0` のように角括弧で囲む。リンクローカル IPv6 の scope ID は CLI のソケットアドレス表記では指定できないため、必要な場合は `MultipathOptions::explicit_paths` に scope ID 付きの `SocketAddr` を設定する。

明示パスは `--multipath-max-paths` の自動開設とは独立して開かれるが、開いたパスはアクティブなパス数に数えられる。Path ID の上限は `max(4, --multipath-max-paths - 1 + 明示パス数)` になる。`--multipath-initial-max-path-id` を指定した場合はその値を使い、`--multipath-max-paths - 1 + 明示のパス数` に足りない場合はエラーになる。ポート 0 を指定した場合、`multipath path opened` のログには指定値の 0 が出るが、実際のポートは OS が選んでいる。

### パス別の統計

`--multipath-stats-ms` を指定すると、指定した間隔で全パスの状態と累積統計を `multipath path stats` としてログに出す。Path ID、状態、RTT、輻輳ウィンドウ、送受信バイト数、送受信パケット数、損失数、再送数が分かる。パケットキャプチャやインターフェースのカウンタを使わずに、どのパスがどれだけデータを運んだかを確認できる。

## パスの使い方

`--multipath` の値で、複数のパスをどのように使うかを選ぶ。

| モード | 動作 | 用途 |
| --- | --- | --- |
| `handover` | 最良の 1 本で送り、使えなくなったときやより良いパスが現れたときに切り替える | 回線が切れても接続を維持する |
| `aggregate` | 送信に使えるすべてのパスで同時に送る | 複数回線の帯域を束ねる |
| `backup` | 最初のパスで送り続け、使えなくなったときだけ待機パスへ切り替える。元のパスが回復しても戻らない | 予備の回線を待機させる |

`handover` と `backup` では待機させているパスを keep-alive で維持する。`--multipath-keep-alive-ms` を指定しない場合は接続のアイドルタイムアウトから間隔を決めるため、アイドルタイムアウトが無効だと keep-alive は動かない。この実装の transport parameter はアイドルタイムアウトを 30 秒に設定するため、指定しない場合も 22.5 秒間隔で keep-alive を送る。

`aggregate` の既定は、複数のパスへデータを振り分けるために tobi-quic の
`WeightedRoundRobin` スケジューラー (ACK はデータを受信したパスで返す `SamePath`)、
再送は `SamePathThenCrossPath`、輻輳制御は BBRv3 を選ぶ。tobi-quic の既定の `MinRtt` は
最短 RTT の 1 本にだけ新しいデータを載せるため、そのままでは `aggregate` でも複数パスが
使われない。`handover` / `backup` は tobi-quic の既定
(`MinRtt` / `ShortestPath` / `SamePathThenCrossPath` / CUBIC) のままである。

### スケジューラーと輻輳制御

`--multipath-data-scheduler`、`--multipath-ack-path`、`--multipath-retransmission`、
`--multipath-congestion-control` は、モードの既定を項目ごとに上書きする。指定しない項目は
モードの既定のままである。データ送信・ACK 返送・再送のスケジューラー、損失検出、明示パスの
いずれかを指定した接続は、ピアが Multipath QUIC を広告しなければエラーになる。輻輳制御、
同時パス検証数、Path ID の上限は、単一パスへのフォールバックを拒否しない。

| 設定 | 指定できる値 | モードの既定 |
| --- | --- | --- |
| データ送信 (`--multipath-data-scheduler`) | `min-rtt` / `min-completion-time` / `blest-like` / `round-robin` / `rate-aware` / `weighted-round-robin` / `weighted-round-robin-delivery-rate` / `blest` / `redundant` | `aggregate` は `weighted-round-robin`、それ以外は `min-rtt` |
| ACK 返送 (`--multipath-ack-path`) | `shortest-path` / `same-path` / `sticky` | `aggregate` は `same-path`、それ以外は `shortest-path` |
| 再送 (`--multipath-retransmission`) | `same-path-then-cross-path` / `cross-path-immediate` / `earliest-recovery-path` / `selective-duplicate` | `same-path-then-cross-path` |
| 輻輳制御 (`--multipath-congestion-control`) | `newreno` / `cubic` / `bbrv2` / `bbrv3` / `cuback` / `balm` / `lia` | `aggregate` は `bbrv3`、それ以外は `cubic` |

`redundant` は同じ STREAM データを最大 `--multipath-redundant-paths` 本のパスへ複製する。
DATAGRAM は複製しない。tobi-quic が冗長送信に使えるパス数は最大 8 本であり、実際に複製する
パス数は指定値、利用可能なパス数、tobi-quic の上限の最小になる。
`--multipath-redundant-paths` は `--multipath-data-scheduler redundant` と同時にだけ指定できる。
帯域の消費が増えるため、既定の 2 本から増やす場合は利用できる帯域を確認する。

`balm` は tobi-quic 独自のアンカー結合 BBRv3 である。アンカーは配送レートから自動推定し、
推定の頑健化は tobi-quic の既定値を使う。`--multipath-congestion-control` は tobi-quic の
設定をそのまま選ぶものであり、スケジューラーとの組み合わせは利用者が決める。帯域推定に
比例して振り分けるスケジューラーは BBR 系の輻輳制御と組み合わせることを前提にしている。

`--multipath-loss-detection` は、パケットを損失と判定する閾値を選ぶ。

- `tolerant` (既定): tobi-quic の再順序トレランス (パケット番号差 32、時間閾値の下限 250 ms) を維持する
- `rfc9002`: 再順序トレランスを外し、RFC 9002 Section 6.1.1 / 6.1.2 の推奨値を使う。実際の損失を早く検出して回復できる一方、到着順の入れ替わりを損失と誤判定し、不要な再送や輻輳ウィンドウの減少を招くことがある

## ライブラリ API

`tokio_moq::ConnectParams` の `multipath` に `tokio_moq::multipath::MultipathOptions` を設定する。

```rust
use std::time::Duration;

use tokio_moq::ConnectParams;
use tokio_moq::multipath::{
    AckPathPolicy, CongestionControl, DataScheduler, LossDetection, MultipathMode,
    MultipathOptions, RetransmissionPolicy,
};

let params = ConnectParams {
    url: &url,
    transport: tokio_moq::Transport::Quic,
    // ... ほかのフィールド ...
    multipath: MultipathOptions {
        mode: MultipathMode::Aggregate,
        data_scheduler: Some(DataScheduler::WeightedRoundRobin),
        ack_path: Some(AckPathPolicy::SamePath),
        retransmission: Some(RetransmissionPolicy::CrossPathImmediate),
        loss_detection: Some(LossDetection::Rfc9002),
        congestion_control: Some(CongestionControl::BbrV3),
        max_concurrent_validations: 4,
        network_monitor_interval: Some(Duration::from_secs(1)),
        keep_alive_interval: Some(Duration::from_secs(10)),
        ..MultipathOptions::default()
    },
    happy_eyeballs: happy_eyeballs::Config::default(),
};
```

`MultipathOptions::default()` は `mode: MultipathMode::Off` であり、Multipath を広告しない。`mode` を `Off` 以外にした場合は、接続前に次を検証する。`mode` が `Off` の場合は、Multipath 固有の設定が既定のままであることも検証する。

- tobi-quic の Windows 以外のビルドであること
- `transport` が `Transport::Quic` であること
- `max_paths` が 1〜64、`initial_max_path_id` が 1〜64 であること
- `max_paths - 1 + explicit_paths.len()` が 64 以下で、`initial_max_path_id` がその値以上であること
- `max_concurrent_validations` が 1 以上であること
- `data_scheduler` が `Redundant` のとき、その `max_paths` が 1〜8 であること
- 監視間隔、keep-alive 間隔、統計出力間隔が 0 でないこと
- インターフェース名の一覧が空でないこと
- 明示パスのリモートポートが 0 でないこと

`initial_max_path_id` は接続の生存期間で使い回さない Path ID の上限であり、接続中に開ける追加パスの総数の上限になる。パスを何度も開き直す場合は、接続前に大きくするか、接続後に tobi-quic の `Connection::set_max_path_id` を使う。tokio-moq は接続後の Path ID 上限の変更 API を公開していない。

## パスの観測

Multipath を有効にすると、接続確立後にパスイベントを観測するタスクを 1 本起動する。次のイベントをログに出す。

| イベント | ログレベル | 意味 |
| --- | --- | --- |
| `Opened` | info | パスが作られた。まだ使えない |
| `Validated` | info | パスが使えるようになった |
| `ValidationFailed` | warn | パスの検証に失敗した |
| `StatusChanged` / `PeerStatusChanged` | debug | パスの状態 (送信に使う / 待機) が変わった |
| `Closed` | debug | 自側が廃棄したパスが閉じた |
| `Abandoned` | warn | ピアがパスを廃棄した |
| `Blocked` | debug | ピアが Path ID の上限に達した |
| `ObservedAddress` | debug | Address Discovery で観測した自分のアドレス |

ログには Path ID とローカル / リモートのアドレスが出る。どの回線が使われているか、切り替えが起きたかを追うために使う。

## 制約

- Windows では使えない。tobi-quic は Windows で Multipath QUIC を実装していないため、`--multipath` を指定すると接続前にエラーになる
- WebTransport over HTTP/3 / HTTP/2 と QMux では使えない。native QUIC だけの機能である
- `--transport auto` とは併用できない。`--transport quic` を明示する
- 送信パスを指定する API はない。どのパスで送るかはモードと QUIC 層のスケジューラーが決める
- パスは短い間隔で続けては開けない。tobi-quic の `Connection::open_path` が拒否した場合は間隔を空けて再試行する
- パスの検証には時間がかかる。`open_path` が返った時点ではまだ使えない

## テスト

tokio-moq の `quic::connection` のテストが、ループバックで実際に Multipath をネゴシエーションし、追加パスを開いて `PathState::Active` になることと、その状態でストリームのデータが届くことを検証する。

```bash
cargo test -p tokio-moq multipath
```

moq-pub / moq-sub の CLI テストも同じ既定ビルドで実行する。

```bash
cargo test -p moq-pub -p moq-sub multipath
```
