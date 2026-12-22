# moq-sub

MoQ リレーから catalog を SUBSCRIBE して取得し、audio / video を SUBSCRIBE してデコードして再生する subscriber クライアントのサンプル。

購読より前に publish された直近の Group は、映像だけ購読後に FETCH で取得する。

音声は Opus / AAC-LC、映像は VP8 / VP9 / AV1 / H.264 / H.265 に対応する。

音声トラックは subgroup stream と datagram のどちらで届いてもデコードして再生する。

catalog の packaging が `locmaf` の映像 / 音声トラックも購読できる。LOCMAF の track は
`initRef` の inline な `initDataList` entry から CMAF Header を受け取り、Object を CMAF
chunk に戻して sample 単位で再生と `--mp4` 録画に載せる。

catalog の packaging が `cmaf` の映像 / 音声トラックも購読できる。cmaf の track は
`initRef` が inline の entry なら `initDataList` から、track-property の entry なら
SUBSCRIBE_OK の Track Property (video は 0x0D、audio は 0x0F) から CMAF Header を受け取り、
Object を `moof` + `mdat` の組に分割して sample 単位で再生と `--mp4` 録画に載せる。
track-property は購読の確立後に保護判定と解像度の補完を行い、使えない場合は購読を
キャンセルして次の候補へ進む。cmaf の映像 / 音声は `streamMapping` の `group` / `object` を
両方受信し、object では Group 内の Subgroup を Object ID 順に並べ替えて配送する。
cmaf の音声の object mapping では datagram を無視し、group mapping の datagram は互換受信する。
Event Message box (`emsg`) も解析してログに出す。

映像 track を購読すると、その track 名を `depends` に持つ SAP Type timeline track があれば自動で
購読する。SAP Type timeline の record は保持してログに出すが、再生には使わない。

CENC で保護された LOCMAF と cmaf の track も購読できる。`--clear-key` で `tenc.default_KID`
に一致する KID の鍵を渡すと、sample を復号して再生する。ClearKey の判定はカタログの
`contentProtections` の `systemID` が `e2719d58-a985-b3c9-781a-b030af78d30e` であることで行い、
PSSH の Common SystemID `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` では行わない。鍵が無い cmaf は再生も録画も
できないため次の候補へ進み、鍵が無い LOCMAF は再生せず暗号化された sample のまま
fragmented MP4 に録画する。鍵がある場合も録画は暗号化されたままである。保護された track を
含む `--mp4` 録画は fragmented MP4 になり、LOCMAF と cmaf の track を録画する。保護された
cmaf も sample entry (`Encv` / `Enca`)、PSSH、sample の暗号化情報を保持して録画される。
`encryptionScheme` がある track は object-level 暗号化を解除できないため
購読対象から外す (CMSF-02 §5.1)。

catalog の track は packaging と role と codec が一致する候補を順に試し、初期化データや
保護の判定で使えない track は英語の警告を残して次の候補へ進む。通常の per-track 購読経路
では `authInfo` も確認し、利用可能な認可トークンを解決できない track は同じく警告を残して
次の候補へ進む。同じ catalog に `loc` と
`locmaf` など複数の候補がある場合も、使える最初の track を選ぶ。

AAC-LC は macOS の Audio Toolbox、H.264 / H.265 は macOS の Video Toolbox を使うため macOS 限定である。
VP8 / VP9 は libvpx を使う (Windows は x86_64-pc-windows-msvc のみ対応する)。

`--mp4` を指定すると、受信した音声 / 映像を再エンコードせずに MP4 ファイルへ保存する。

publisher / subscriber の接続先となる MoQ リレーは別途用意する。
`--url` の URL スキーム、`--transport`、`--namespace`、C4M 認可トークン、TLS 証明書の指定は publisher と subscriber で共通である。規則は [tokio-moq](../tokio-moq/README.md) を参照すること。

## QUIC 実装

moq-sub の QUIC の実装は tobi-quic を使う。tobi-quic は Linux / macOS / Windows に対応する。
WebTransport over HTTP/3 の QUIC 層も tobi-quic であり、`--transport wt-h3` で選べる。
Multipath QUIC は Windows では使えない。

```bash
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example
```

## Multipath QUIC

Windows 以外のビルドでは、native QUIC 経路で Multipath QUIC (RFC 10069) を使える。既定は無効であり、`--multipath` を指定したときだけ `initial_max_path_id` を広告する。

- `handover` は最良の 1 本で送り、回線が使えなくなったときに切り替える
- `aggregate` は送信に使えるすべてのパスで同時に送る。tobi-quic の `WeightedRoundRobin` スケジューラーと BBRv3 を組み合わせる
- `backup` は最初のパスで送り続け、使えなくなったときだけ待機パスへ切り替える
- `--multipath-network-monitor-ms` を指定すると、インターフェースの増減に追従してパスを開閉する
- `--multipath-keep-alive-ms` を指定すると、待機パスを keep-alive で維持する

WebTransport、QMux、Windows では使えない。`--transport auto` とも併用できず、`--transport quic` を明示する必要がある。詳細は [docs/multipath.md](../../docs/multipath.md) を参照すること。

データ送信のスケジューラー、ACK の返送パス、再送方針、輻輳制御、損失検出の閾値、同時パス検証数、Path ID の上限は、Multipath QUIC を有効にしたうえで個別に指定できる。データ送信・ACK 返送・再送のスケジューラー、損失検出、明示パスのいずれかを指定すると、接続先との Multipath QUIC のネゴシエーションにも成功する必要がある。輻輳制御、同時パス検証数、Path ID の上限は単一パスへのフォールバックを拒否しない。`--multipath off` とは併用できない。指定しなかった項目はモードの既定を維持する。

- `--multipath-data-scheduler` は新規データの送信パスを選ぶ (`min-rtt` / `min-completion-time` / `blest-like` / `round-robin` / `rate-aware` / `weighted-round-robin` / `weighted-round-robin-delivery-rate` / `blest` / `redundant`)。`aggregate` の既定は `weighted-round-robin`
- `--multipath-redundant-paths` は `redundant` のときにデータを複製するパスの最大数を指定する (1〜8、既定 2)。`--multipath-data-scheduler redundant` が必要
- `--multipath-ack-path` は ACK の返送パスを選ぶ (`shortest-path` / `same-path` / `sticky`)。`aggregate` の既定は `same-path`
- `--multipath-retransmission` は STREAM データの再送パスを選ぶ (`same-path-then-cross-path` / `cross-path-immediate` / `earliest-recovery-path` / `selective-duplicate`)
- `--multipath-loss-detection` はパケットを損失と判定する閾値を選ぶ (`tolerant` / `rfc9002`)。既定は `tolerant`
- `--multipath-congestion-control` は輻輳制御を選ぶ (`newreno` / `cubic` / `bbrv2` / `bbrv3` / `cuback` / `balm` / `lia`)。`aggregate` の既定は `bbrv3`
- `--multipath-max-concurrent-validations` は同時に検証する追加パスと migration の上限を指定する (既定 4)
- `--multipath-initial-max-path-id` は相手へ広告する Path ID の上限を指定する (1〜64。省略時は `max(4, --multipath-max-paths - 1 + 明示のパス数)`)

各設定の意味とモードごとの既定は [docs/multipath.md](../../docs/multipath.md) を参照すること。

```bash
# Multipath QUIC の Handover で接続する
cargo run -p moq-sub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example --multipath handover

# Wi-Fi とモバイル回線を監視し、自動でパスを開閉する
cargo run -p moq-sub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --multipath handover --multipath-network-monitor-ms 1000 \
  --multipath-keep-alive-ms 10000

# 複数回線の帯域を集約し、ACK を同じパスで返す
cargo run -p moq-sub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --transport quic --multipath aggregate --multipath-max-paths 4 \
  --multipath-ack-path same-path --multipath-congestion-control bbrv2
```

## 実行例

```bash
# QUIC で起動する
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example

# 自己署名証明書を使うローカル relay で試す (開発用。証明書検証をスキップする)
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example --insecure

# WebTransport over HTTP/3 で起動する
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example --transport wt-h3

# QMux (TCP+TLS。UDP が使えない環境向け。experimental) で起動する
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example --transport qmux

# 受信した音声 / 映像を MP4 に保存する (再生しない)
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example --mp4 out.mp4 --no-play

# 音声を出力せずに受信とデコードだけを続ける
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example --audio-output-device none

# ClearKey で保護された LOCMAF / cmaf を復号して再生する (開発用。鍵は argv に残る)
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff

# KID の異なる映像と音声を 1 回の起動で復号する (`--clear-key` は繰り返せる)
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example \
  --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff \
  --clear-key fedcba98-7654-3210-fedc-ba9876543210:ffeeddccbbaa99887766554433221100

# MSF fragment から Track Namespace を取る (`--namespace` を省略)
cargo run -p moq-sub -- --url 'moqt://127.0.0.1:4443#msf:moq-example--video'

# publisher の起動を 20 秒待つ (relay が RENDEZVOUS_TIMEOUT に対応している場合)
cargo run -p moq-sub -- --url moqt://127.0.0.1:4443 --namespace moq-example --rendezvous-timeout-ms 20000
```

## CLI オプション

全オプションは `cargo run -p moq-sub -- --help` で確認できる。主なものを以下に挙げる。

| オプション | デフォルト | 説明 |
| --- | --- | --- |
| `--url` | (必須) | 接続先 URL (`moqt://`) |
| `--transport` | (省略時は `--url` の `msf` fragment の `connection`、無ければ `quic`) | 接続経路 (`quic` / `wt-h3` / `wt-h2` / `qmux` / `auto`)。`qmux` は experimental。`auto` は Happy Eyeballs v3 で候補を競争する (詳細は [tokio-moq](../tokio-moq/README.md) を参照する) |
| `--cert` | | TLS CA 証明書パス。省略時は OS のシステムルートストアで検証する |
| `--insecure` | | 証明書検証をスキップする (開発用。接続時に警告ログが出る。`--cert` と同時には指定できない) |
| `--multipath` | `off` | Multipath QUIC のパスの使い方 (`off` / `handover` / `aggregate` / `backup`)。`off` 以外で `initial_max_path_id` を広告する。tobi-quic の native QUIC 経路だけで使える (Windows では使えない) |
| `--multipath-bind` | (リモートに合わせる) | 初期パスのローカルアドレス。`ADDR:PORT` で指定し、ポート 0 は OS が選ぶ |
| `--multipath-data-scheduler` | (モードの既定) | 新規データの送信パスの選択 (`min-rtt` / `min-completion-time` / `blest-like` / `round-robin` / `rate-aware` / `weighted-round-robin` / `weighted-round-robin-delivery-rate` / `blest` / `redundant`) |
| `--multipath-redundant-paths` | `2` | `redundant` のときにデータを複製するパスの最大数 (1〜8) |
| `--multipath-ack-path` | (モードの既定) | ACK を返送するパスの選択 (`shortest-path` / `same-path` / `sticky`) |
| `--multipath-retransmission` | `same-path-then-cross-path` | STREAM データの再送パスの選択 (`same-path-then-cross-path` / `cross-path-immediate` / `earliest-recovery-path` / `selective-duplicate`) |
| `--multipath-loss-detection` | `tolerant` | パケット損失検出の閾値 (`tolerant` / `rfc9002`) |
| `--multipath-congestion-control` | (モードの既定) | 輻輳制御の選択 (`newreno` / `cubic` / `bbrv2` / `bbrv3` / `cuback` / `balm` / `lia`) |
| `--multipath-interface` | (すべて) | 自動でパスを開くインターフェース名のカンマ区切り |
| `--multipath-interface-deny` | | 自動でパスを開かないインターフェース名のカンマ区切り |
| `--multipath-max-paths` | `2` | 初期パスを含む、同時に保持するパスの上限 (1〜64) |
| `--multipath-initial-max-path-id` | (Path 数から算出) | 相手へ広告する Path ID の上限 (1〜64)。省略時は `max(4, --multipath-max-paths - 1 + 明示のパス数)` |
| `--multipath-max-concurrent-validations` | `4` | 同時に検証する追加パスと migration の上限 |
| `--multipath-network-monitor-ms` | (監視しない) | ネットワークインターフェースの増減を監視する間隔 (ms) |
| `--multipath-keep-alive-ms` | (アイドルタイムアウトから算出) | 待機パスに keep-alive を送る間隔 (ms) |
| `--multipath-open-path` | (なし) | 接続後に開く追加パスのカンマ区切り。`LOCAL` または `LOCAL=REMOTE` |
| `--multipath-stats-ms` | (出さない) | パス別の状態と累積統計をログに出す間隔 (ms) |
| `--namespace` | (省略時は `--url` の `msf` fragment) | Track Namespace (§8.8 表現。`-` が namespace フィールドの区切り) |
| `--no-video` | | 映像トラックの購読を無効化する |
| `--no-audio` | | 音声トラックの購読を無効化する |
| `--audio-output-device` | `default` | 音声の出力先。`none` はスピーカーへ出力せず受信とデコードだけを続ける (`default` と `none` のみ対応) |
| `--audio-min-delay-ms` | `50` | 音声の待ち時間の下限 (0〜100 ms)。到着の揺らぎと実出力の先行量から決まる自動予算の下限になる |
| `--mp4` | | 受信した音声 / 映像を MP4 へ保存する (再エンコードせずに mux する。loc の映像は VP8 / VP9 / AV1 / H.264 / H.265、音声は Opus / AAC-LC。locmaf / cmaf は CMAF Header の sample entry を使う。保護 track を含む録画は fragmented MP4 になり、LOCMAF と cmaf の track を録画する。既存ファイルは上書きする) |
| `--clear-key` | | CENC で保護された LOCMAF と cmaf の track を復号する鍵を `KID:KEY` で指定する。繰り返し指定でき、同じ KID の重複はエラーになる。KID は `tenc.default_KID` と照合する。`cenc` だけに対応し、`cbcs` の保護 track は復号しない。鍵はログとエラーメッセージに出さない。開発用途に限る (鍵は argv に残る) |
| `--no-play` | | 再生を行わない (SDL を初期化せず、デコードもしない) |
| `--subscribe-tracks` | | namespace prefix の SUBSCRIBE_TRACKS を送り、catalog から選択した video / audio の PUBLISH を再生・録画に使う。catalog は SUBSCRIBE で取得し、SAP Type timeline は SUBSCRIBE のまま。PUBLISH で受けられない Track は SUBSCRIBE へフォールバックする |
| `--rendezvous-timeout-ms` | `10000` | SUBSCRIBE に載せる `RENDEZVOUS_TIMEOUT` (0〜25000 ms)。publisher がまだ居ない track への購読を relay が保持する時間 (draft-ietf-moq-transport-23 §9.19.6)。0 は待たずに `DOES_NOT_EXIST` を返させる指定であり、既定の 10 秒は publisher の起動が購読より遅れる場合に備える |

## publisher の起動待ち (RENDEZVOUS_TIMEOUT)

moq-sub は catalog / 映像 / 音声の SUBSCRIBE に `RENDEZVOUS_TIMEOUT` (`0x04`) を載せる
(draft-ietf-moq-transport-23 §9.19.6)。publisher がまだ居ない track への購読を relay が
保持する時間であり、publisher の起動が subscriber の接続より遅れても、relay は
`SUBSCRIBE_OK` を返すまで購読を保持できる。既定は 10 秒で、`--rendezvous-timeout-ms` で
0〜25 秒に変更できる。

- 0 は「待たない」であり、relay が publisher 不在を検出した時点で `DOES_NOT_EXIST` を返す
- 制御メッセージの応答待ち (`CONTROL_MESSAGE_TIMEOUT`) は 30 秒であるため、上限を 25 秒にして
  期限の競合を避ける
- セッション移行後の再購読と request stream 単位の再発行でも同じ値を載せる
- `SUBSCRIBE_TRACKS` には載せない。`RENDEZVOUS_TIMEOUT` は単一 Track の SUBSCRIBE にだけ
  意味を持ち、`SUBSCRIBE_TRACKS` には載せられない (§3.6.2 (Parameters on SUBSCRIBE_TRACKS))
- relay が `RENDEZVOUS_TIMEOUT` に対応しない場合も、従来どおり publisher の有無がそのまま
  結果になる (relay は要求より短い待ち時間を使ってよい)

## 注意事項

- `--no-play` と `--mp4` を併用した場合はデコードをスキップし、MP4 への保存だけを行う
- `--no-play` を `--mp4` なしで指定した場合は受信したメディアを破棄する (警告ログが出る)

WebTransport 経路 (`--transport wt-h3` / `--transport wt-h2`) は Extended CONNECT でセッションを確立する。
`wt-h3` は tobi-quic を使うため、すべての対応プラットフォームで選べる。
`wt-h2` は reset を `WT_RESET_STREAM` capsule で行うため、MoQ リレーの capsule 対応に依存する。
詳細は [tokio-moq](../tokio-moq/README.md) を参照すること。

QMux 経路 (`--transport qmux`) は experimental である。QMux は TCP + TLS の上で QUIC version 1 のストリームと DATAGRAM を多重化する経路で、UDP が使えない環境向けである。
音声の datagram は経路での損失を下位の TCP が再送するため起きないが、TCP の再送で遅延が伸びる。QMux は速やかに配送できない DATAGRAM の破棄を許すため、受信側のバッファが溢れると欠落しうる。
詳細は [tokio-moq](../tokio-moq/README.md) を参照すること。

## SUBSCRIBE_TRACKS (namespace 単位の購読)

`--subscribe-tracks` を指定すると、catalog を SUBSCRIBE で取得したあとに、`--namespace` の
Track Namespace Prefix で SUBSCRIBE_TRACKS (`0x51`) を送る
(draft-ietf-moq-transport-23 §3.6 / §9.17)。既定では送らない。

- catalog は従来どおり SUBSCRIBE で取得し、SAP Type timeline も SUBSCRIBE で取得する。
  video / audio は SUBSCRIBE を送らず、選択した Full Track Name の PUBLISH で受ける
- publisher は prefix に一致する track を `SUBSCRIBE_TRACKS_ID` (`0x36`) 付きの PUBLISH で返す。
  moq-sub は選択した video / audio の Full Track Name に一致する PUBLISH を PUBLISH_OK で受理し、
  PUBLISH の Track Properties から cmaf の initRef と Video / Audio Config を解決して
  復号器・録画器を初期化する。`LARGEST_OBJECT` を購読境界に使う
- 選択していない Track、catalog、SAP Type timeline、異なる Full Track Name の PUBLISH は
  PUBLISH_OK で受理して Object を読み捨てる。同じ Full Track Name の新しい PUBLISH は
  旧 PUBLISH の drain 完了後に同じ役割へ引き継ぐ。PUBLISH の Track Alias が既存の購読と
  衝突する場合は、data stream を alias だけで区別できないため `UNINTERESTED` で拒否する
- SUBSCRIBE_TRACKS の REQUEST_ERROR や送信失敗、選択した Track の PUBLISH_SKIPPED、
  `--namespace` 外の Track、PUBLISH のタイムアウトでは、その Track を SUBSCRIBE へフォールバックする。
  フォールバック後に同じ役割へ届いた PUBLISH は読み捨てる
- PUBLISH 起点の PUBLISH_DONE は役割の恒久終了にせず、同じ Full Track Name の新しい
  PUBLISH を待つ。新しい PUBLISH は旧 PUBLISH の drain 完了後に同じ役割へ引き継ぎ、
  映像は次のキーフレーム、音声は旧 PUBLISH の最後の Location より後の Object から再生する。
  初期化データが変わった場合は復号器と録画器を再初期化する。Subgroup stream と datagram は
  待機中に保持し、旧 drain 完了後に配送する
- `--subscribe-tracks` 有効時は catalog の `isComplete=true`、または選択した PUBLISH 由来
  media Track すべての `isLive=false` でパイプラインを終了する。`trackDuration` は終了の
  判定に使わず、`isLive=false` を受けた時点で終了する。PUBLISH_DONE の status code
  だけでは終了しない
- session 移行 (GOAWAY) のあとは移行先で SUBSCRIBE_TRACKS を送り直し、移行先の新しい
  PUBLISH を同じ引き継ぎ経路で再生する。request stream 単位の GOAWAY では PUBLISH 起点の
  購読を再発行しない

SUBSCRIBE_TRACKS に対応しない publisher は `REQUEST_ERROR` を返すため、`--subscribe-tracks` は
その場合も選択した video / audio を SUBSCRIBE へフォールバックして再生を続ける。

## track の選択とフォールバック

catalog の映像 / 音声 track は、packaging と role と codec の条件を満たす候補をカタログ順に
試す。初期化データの取得や CMAF Header の検査に失敗した track は警告を残して次の候補へ
進み、1 本の track の失敗で起動全体を失敗させない。通常の per-track 購読経路では
`authInfo` も確認し、利用可能な認可トークンを解決できない track も警告を残して次の候補へ
進む。

cmaf の track-property initData は、候補選択の時点では CMAF Header を解決できない。購読を
確立して SUBSCRIBE_OK の Track Property を受け取った後に CMAF Header を解析し、保護判定と
catalog に無い解像度の補完を行う。Track Property の欠落・不正、CMAF Header の不正、保護判定や
解像度補完の失敗時は購読をキャンセルし、英語の警告を残して同じ catalog の次の候補へ進む。
`--subscribe-tracks` で PUBLISH から受ける track は、PUBLISH の Track Properties から
同じ初期化データを解決する。

映像 track を選ぶと、その track 名を `depends` に持つ SAP Type timeline track を
`select_sap_type_timeline_track` で探し、namespace を解決して自動で SUBSCRIBE する。
購読や `MSF_COMPRESSION` の解釈に失敗しても警告を残し、SAP timeline なしで映像 / 音声の再生を続ける。

保護された track の扱いは packaging で異なる。LOCMAF は鍵が無くても暗号化されたまま録画
できるため候補に残すが、cmaf は鍵が無いと再生も録画もできないため次の候補へ進む。

LOC の映像は Object Property の Video Config (`0x0D`) を優先し、Object Property に無い場合は
SUBSCRIBE_OK の Track Property で通知された Video Config を使う。Track Property の値は
録画とキーフレーム判定のフォールバックにも使う。

cmaf と locmaf の映像は、catalog が width / height を省略していれば init segment の visual
sample entry の解像度を使う。catalog にも init segment にも width / height が無い track は
使えない候補として次の track へ進む。

音声デコーダを生成できない場合は、映像を購読していれば警告を残して音声なしで映像再生を
続ける。音声だけを購読していて録画もしない場合は従来どおり起動を失敗させる。
音声 track の channelConfig が 1 (mono) / 2 (stereo) 以外の場合も、その音声 track を
候補から外して次の音声 track または映像のみで続ける。

## 再生と遅延

受信した音声 / 映像は catalog の情報を使って再生する。catalog の `targetLatency` はエンコーダーに入った時刻から表示するまでの総遅延の目標として使う (draft-ietf-moq-msf-02 §5.2.9)。

- 音声：復号した PCM を予約前のキューに入れ、取り出した音は予約の計画に従って SDL の出力 FIFO に積む。最初の音の目標時刻に達してから再生を開始し、到着の揺らぎは目標遅延分の先行バッファで吸収する
  - 音声の自動予算は、直近 2 秒の到着の揺らぎ (100 ms を上限) と繰り返す遅着の推定 (約 30 秒分、500 ms を上限) の大きい方に、実出力の先行量の p95 を足し、設定した下限 (既定 50 ms) と表示の遅れの上限 (500 ms) の間に切る。`targetLatency` は総遅延としてこの待ちに加え、基準の遅れを差し引く
  - キューの上限は PCM の長さの合計 160 ms と 64 チャンク。どちらかの上限を超えると、先に入ったチャンクから捨てて新しい音を残す。単体で 160 ms を超えるチャンクは、そのチャンクだけを捨てる
  - 復号完了から単調時計で測った待ち時間が 120 ms を超えた音は、後続が届いていなくても取り出すときに捨てる。このキューの破棄判定に PTS や配信元の時刻は使わない
  - このキューは moq-sub CLI の再生経路専用で、datagram と subgroup stream で共通である。SDL の出力 FIFO に積んだ音や MP4 録画には適用しない
- 音声の隙間：鳴らす時刻の差として生じた隙間は、直前の音の周期による補間か、フェード付きの無音で材料化する（積んだ順に鳴らす出力が、隙間の分だけ早く鳴りすぎないようにする）。時間伸縮は周期単位の伸縮を試し、使えないときは連続した実音の履歴に限り最大 2.5 % の線形補間へ落ちる
- 映像：共通の時間軸が決めた表示時刻を目標に、表示待ちのキューから目標に最も近い 1 枚を選んで表示する。表示できるフレームが無いときだけ 20 ms を上限に遅れて提示する (逃げ道)。描画の実績は再生機器 (`raw_player`) の統計から観測し、表示待ちのフレーム数・投入数・描画数・破棄数を分けてログに出す。選択で提示しなかったフレーム (遅れ、同じ表示周期に重なった分) と、再生機器が破棄したフレーム (キュー上限超過、遅延、復帰時) を分けて数える。描画を観測した時刻は、推定した表示時刻ではなく観測した時刻のまま時間軸へ記録する。
- 購読の境界以下の映像は、再生する場合は復号はするが表示待ちへは積まない (後述の「購読より前の Group の取得 (FETCH)」を参照)
- Group の切り替え：前の Group の Subgroup stream が開いている間は、次の Group の映像 Object を最大 50 ms 保留してから復号する。次の Group のキーフレームを先に復号すると、遅れて届いた前の Group の末尾が古い Group として捨てられ、GOP の末尾が 1〜数枚欠けて 33〜100 ms の停止として見えるためである。
  保留は前の Group の stream の終端 (FIN / RESET_STREAM / STOP_SENDING / 読み取りエラー) か、50 ms の期限で解除する。targetLatency が既定の 200 ms 程度であれば、この 50 ms は総遅延の目標の範囲に収まる。FIN の遅延が 50 ms を超える場合は保留で覆えず、末尾の欠落が残る。
- 映像の表示周期：選択を呼ぶ間隔から表示周期を実測し、目標表示時刻・許容幅・遅れの上限を決める。目標は「今 + 1 周期」、許容幅は「周期 / 2」、遅れの上限は「max(20 ms, 周期) + 1 周期」である。vsync は無効にしているため、表示の量子化はループ周期 (1 ms ループで、実測は 1〜3 ms と推定) になる
- 映像の復帰：`raw_player` は映像のみ再生で描画できない状態が 1 秒続くと最新フレームへ復帰する。moq-sub も 1 秒以上描画が進まず、その間に 2 枚以上を投入している場合は、映像キューと再生時計の基準を捨てて復帰する (古い `raw_player` 向けの保険)。復帰回数はログの `drain_recoveries` と `player_resyncs` に出る

## 途中参加の手段

映像の Group はキーフレームから始まる。そのため Group の途中で購読を始めると、次のキーフレームが届くまで映像を表示できない。

途中参加の既定の手段は `NEW_GROUP_REQUEST` であり、次の Group の Location Filter と FILL_PARAMETERS 付き SUBSCRIBE は使わない。

moq-sub は映像トラックの SUBSCRIBE に `NEW_GROUP_REQUEST=0` を載せる (draft-ietf-moq-transport-23 §3.5.1 (Dynamically Starting New Groups) / §9.19.19)。これは「Group の情報を持たないので、次の Group をできるだけ早く始めてほしい」という要求であり、購読者は LARGEST_OBJECT を知る必要が無く、cache 無効の relay でも動く。moq-pub はこれに応じて Group の開始を前倒しするため、Group の途中で参加しても次の周期キーフレームを待たずに映像を見始められる。

購読中でも REQUEST_UPDATE で要求を送れるが、送れるのは相手が `DYNAMIC_GROUPS=1` を告知している Track だけである。moq-pub は映像トラックの PUBLISH と SUBSCRIBE_OK の両方で告知するため、購読の確立経路によらず送れる。

次 Group の Location Filter (`LocationFilter::RelativeGroup { start_group: 0 }`、Type 0x01 Relative Start の StartGroup=0) は使わない。cache 有効時の起動は relay の replay が決めており、フィルタを追加すると replay を捨ててしまうためである。

FILL_PARAMETERS 付き SUBSCRIBE (§3.5 の「現在 Group から参加」) も採用しない。moq-pub の
メディア fill 応答は実装済みだが、moq-sub のメディア fill stream の配送は未実装であり、
購読開始の経路を切り替えるには別途設計が必要である。さらに実測に使った relay は cache
だけを対象にした fill range しか配らず、cache 無効の配備では使えない。将来必要になった
場合は別途設計する。

仕様上の扱いは draft-ietf-moq-transport-23 §9.19.19 (NEW_GROUP_REQUEST) と §10.6 (DYNAMIC_GROUPS) を参照すること。

## 購読より前の Group の扱い (FETCH と relay の replay)

購読を始めた時点より前に publish された Object は SUBSCRIBE では届かない。moq-sub は映像を購読したあと、SUBSCRIBE_OK が告知した Largest Object (draft-ietf-moq-transport-23 §3.1.4 / §9.19.17) を基準に直近 4 Group (Largest Object の Group を含む) を FETCH で要求し (§3.2 / §3.5.1)、映像はその範囲のキーフレームから復号を始められるようにする。FETCH を発行するのは映像だけで、音声の明示 FETCH は発行しない (下記)。

- 要求 range は LOCATION_FILTER の Absolute Range (§9.19.9 Table 6 の Type 0x04) で、`{Largest Object の Group を含む直近 4 Group の先頭, 0}` から Largest Object までを指定する
- 取得した Object は購読で届く Object と同じ経路 (録画 → デコード → 表示) へ流す。起動時の購読では FETCH の range の終端が購読の境界 (SUBSCRIBE_OK の Largest Object) であるため、取得した Object はすべて境界以下になり表示には寄与しない
- 再購読では境界を最後に受信した位置にするため、FETCH の Object が境界より後になることがあり、復号順の判定が先に進んでいなければ表示されうる。録画は live の最初のキーフレームを基準時刻にするため、FETCH の Object が live より先に届いてキーフレームと VIDEO_CONFIG が揃えば録画の基準を早めうる。live の録画が先に始まっていれば、FETCH で遡った Group は基準時刻より前として破棄される
- 映像は `SUBSCRIBE_OK` の Largest Object を購読の境界にする。境界以下 (境界と同じ位置を含む) の映像は購読より前に publish された分であり、再生する場合は復号はするが表示しない。relay が cache から再送する購読前の Object (replay) と、FETCH で遡った Group の Object がこれに当たる
- 境界以降のフレームが境界以下のフレームを参照しうるため、再生する場合は復号を落とさない (moqt-js の CatchUpGate と同じ扱い)。取得した Group が復号中の Group より古い場合は、復号順の判定により復号しない。再生しない指定と、表示待ち超過で復号器を捨てた場合は復号もしない
- 録画は境界の判定より前に行うため、replay が運ぶキーフレームは従来どおり録画の基準になり、録画の先頭には購読前のフレームが残りうる。境界の位置の Object は FETCH の応答に含まれうるほか、replay が同じ位置から再送することもあるが、どちらも境界以下として落ちるため二重に表示されない
- 音声は `SUBSCRIBE_OK` の Largest Object を購読の境界にする。境界以下の音声は購読より前に publish された分であり、Audio Config の検証だけを行い、送出も録画も復号もしない (境界の位置の Object は live と replay の両方で届きうるため、二重送出を防ぐ)。境界より後は Object の位置で遅着を判定し、位置を比較できない場合だけ TIMESTAMP を使う。Object の位置は再生の予約まで引き継ぐため、配送順には前進している音声の TIMESTAMP の補正を、古い音声の遅着と区別できる
- 音声の明示 FETCH は発行しない。実 relay での計測 (起動時・`node.drain_sessions` による session 移行・request stream 単位の再発行の 3 経路) で、音声 FETCH が届ける Object はすべて購読境界で落ちるか、購読側がすでに受け取っており、起動時間・再生・録画のいずれにも寄与しなかった
  - 起動時は `SUBSCRIBE_OK` の Largest Object が境界になるため、FETCH で遡る範囲の Object はすべて境界以下になる
  - session 移行では、relay が GOAWAY の Timeout まで購読を維持して配送を続け、切替時の境界は「切り替え直前に読み直した最後の受信位置」になる。FETCH の range の終端は再購読時の Largest Object であり、移行に時間がかかるほど「最後の受信位置」より前になるため、FETCH の Object はすべて境界以下になる
  - request stream 単位の再発行では、旧購読を閉じてから再購読するまでの音声も途切れなかった (この relay は `STOP_SENDING` の後も購読を維持して配送を続ける)
  - 音声の FETCH 応答経路 (専用の stream 読み取りと配送先の振り分け) も持たない。残る OpusHead の取得は再生に必須でなく、録画は catalog の値で代替できる
  - 音声の購読境界の規則は relay の replay への防御として残す (将来 fill を入れる場合は、fill range が Largest Object を超えず (§3.4)、起動時の購読では fill で届く Object がすべて境界以下になるため、境界の規則を同時に見直す必要がある)
- GOAWAY または transport drain による再購読では、境界を新しい `SUBSCRIBE_OK` の Largest Object にしない。移行中・再発行中に publish された Object を境界以下として捨ててしまうためである。session 移行では切り替え直前に読み直した最後の受信位置、request stream 単位の再発行では再発行前の最後の受信位置を境界にする。映像の境界は後退させない (replay の受信途中でも購読前の Object が表示経路へ戻らないようにするため)
- 応答の End of Range (Non-Existent / Unknown / Timed-Out / Gone) は「取得できなかった範囲」として info ログに残す (draft-ietf-moq-transport-23 §11.4.2 (End of Range))
- SUBSCRIBE_OK が Largest Object を運ばない場合と、FETCH を発行できなかった場合はログを残し、購読はそのまま続ける (example は停止しない)
- Largest Object が告知されない publisher と、映像の FETCH に応答しない publisher では購読より前の Group を取得できない

メディアの fill fetch (§3.4) は使わない。moq-pub はメディアの fill fetch に応答するが、
moq-sub の購読開始は従来どおり `NEW_GROUP_REQUEST` と映像の `FETCH` を使う。

## datagram 配送の音声

音声トラックは subgroup stream と datagram の両方で届きうる。LOC は音声について「1 audio chunk = 1 Object = 1 Group」の datagram 配送を例示しており (draft-ietf-moq-loc-05 §4.1)、moq-pub は既定でこの datagram 配送を使い、`--audio-subgroup` を指定すると subgroup stream 配送になる。moq-sub はその両方を受信できる。

moq-sub は datagram で届いた OBJECT_DATAGRAM を自ら decode し、subgroup stream と同じ経路 (録画 → Audio Config の検証 → デコード → 音声の再生の組み立て) へ流す。

- フィルタを通過しなかった Object とキャンセル済み subscription の Object、Object Status のみの Object は再生しない
- 映像とカタログの datagram には対応しない (LOC の映像は 1 group = 1 unidirectional stream で配送される。同 §4.2)。届いた場合はトラックごとに警告を 1 回出す
- cmaf の音声は group mapping では datagram も受信するが、`streamMapping=object` では Subgroup stream の並べ替えに混ぜないため無視し、alias ごとに警告を 1 回出す
- LOC Properties の書式違反は subgroup stream と同じくセッション終了の対象になる (draft-ietf-moq-transport-23 §8.3)

仕様上の扱いは draft-ietf-moq-transport-23 §2.1 (Objects) と §11.2.1 (Object Datagram) を参照すること。

## LOCMAF packaging

`locmaf` packaging の track は、CMAF chunk の moof を小さな tagged field にした LOCMAF Object で
メディアを運ぶ (draft-einarsson-moq-locmaf-02)。moq-sub は次の規則で購読・再生・録画する。

- `packagingMetadata` の `version` が `0.4` と一致する track だけを購読する。version が無い
  track と一致しない track は購読せず、英語の警告を catalog ごとに 1 回出す
- `contentProtectionRefIDs` を持つ track も購読する。カタログの `scheme` と CMAF Header の
  `schm.scheme_type` が一致することを確かめる。カタログと CMAF Header の片方だけが保護を
  示す track と、scheme が一致しない track は購読対象から外し、英語の警告を 1 回出す
- ClearKey の判定はカタログの `systemID` (`e2719d58-a985-b3c9-781a-b030af78d30e`) で行い、PSSH の Common SystemID (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) では行わない (§5.4)
- 保護された track は、`--clear-key` に `tenc.default_KID` と一致する KID の鍵があるときだけ
  復号して再生する。鍵が無い場合はデコーダを生成せず、フレームも送出せず、購読と `--mp4`
  録画だけを行う。復号する場合も録画は暗号化されたままである
- 復号は `cenc` (AES-128-CTR) だけに対応する。`cbcs` の track は復号せず、鍵があっても
  録画だけを行う
- 映像は H.264 / H.265 / AV1 / VP9 の subsample を復号する。音声は Opus / AAC-LC の
  full-sample を復号する
- 鍵はログとエラーメッセージに出さない。ただし `--clear-key` の値は argv に残るため、
  開発と試験の用途に限る
- `initRef` が inline の `initDataList` entry を指す track だけを購読する。inline 以外を指す
  track は CMAF Header を取得できないため購読対象から外し、英語の警告を 1 回出す
- LOCMAF は `streamMapping` を定義しないため解釈せず、group モードとして受信する
- CMAF Header の moov は単一の trak を持ち、trex の track_ID が一致し、stsd の entry が
  catalog の codec と一致することを起動時に検査する。満たさない場合は英語の警告を残して
  次の候補へ進む。保護された track の sample entry (`Encv` / `Enca`) は内側の codec を `sinf` の
  `frma` から判定する。`frma` が `avc1` / `hvc1` / `hev1` の `Encv` では `avcC` / `hvcC` から
  パラメータセットを取り出して `video_config` に保持する。`avcC` / `hvcC` が無い場合は、
  `hev1` がパラメータセットを in-band のみで運べるため起動を失敗させず、英語の警告を出して
  録画だけを行う。復号して再生するときだけ `avcC` / `hvcC` を要求し、無い track は再生しない
- Object は full / delta の参照状態を group ごとに適用して CMAF chunk に戻し、
  `Fmp4SegmentDemuxer` で sample を取り出す。Object ID の飛びを検出したら参照状態を捨て、
  次の full chunk または rawBoxes Object から再開する
- 表示時刻は sample の DTS を CMAF Header の timescale でマイクロ秒に換算し、メディア時刻として
  扱う。キーフレームは demux した sample の値をそのまま使う
- 音声の OpusHead は CMAF Header の `dOps` から作って catalog の samplerate / channelConfig と
  照合する
- composition time offset (B フレーム) は対応範囲外であり、0 でない sample を検出したらその
  track を対応外にして以後の Object を破棄する。映像の場合は録画器にも映像トラックの放棄を
  伝え、映像のキーフレームを待っていた音声の録画を続ける
- LOCMAF は Datagram Delivery Mode を使わないため、`locmaf` の track の Object が datagram で
  届いた場合は破棄し、英語の警告をトラックごとに 1 回出す

`--mp4` 録画では、再構成した CMAF chunk を demux した sample を書き、CMAF Header の stsd の
sample entry をそのまま使う。そのため locmaf packaging の track は CMAF Header が持つ
codec をそのまま録画できる。loc packaging の track は CMAF Header を持たないため、映像は
Video Config (AV1 / H.264 / H.265) または最初のキーフレームの payload (VP8 / VP9)、音声は
Audio Config (OpusHead / AudioSpecificConfig) または catalog の値から sample entry を
組み立てる。

loc packaging の音声は Opus と AAC-LC (`mp4a.40.2`) を録画する。bare `mp4a` は Audio Config
が AAC-LC と解析できた場合だけ録画し、AAC-LC 以外の `mp4a.*` と Audio Config を持たない
`mp4a` 単独は音声を録画せず英語の警告を出す。

録画する track に CENC で保護されたものが 1 つも含まれない場合は、非 fragmented MP4 の経路を
そのまま使う。保護された track を含む場合は fragmented MP4 に切り替え、次の CENC の
メタデータを引き継ぐ。

- `senc` / `saiz` / `saio` は、再構成した CMAF chunk を `Fmp4SegmentDemuxer` で demux した
  per-sample の暗号化情報 (`iv` / `subsamples`) をそのまま録画器へ渡し、fragmented MP4 の
  moof に書く
- `tenc` と `Encv` / `Enca` の sample entry は CMAF Header の stsd をそのまま使う
- `pssh` は録画する track の CMAF Header のものを init segment に引き継ぐ。複数 track が
  ある場合は box の bytes が同一のものだけを除いた和集合にする。カタログの `pssh` は
  Base64 文字列であり init segment の box と同一とは限らないため使わない
- fragmented MP4 の録画対象は LOCMAF と cmaf の track である。録画する track に `loc`
  packaging の track が混ざる場合は、その track を録画対象から外して英語の警告を 1 回出す。
  保護された cmaf も LOCMAF と同じ経路で録画される

録画のファイルは、録画する全 track の最初の chunk が届いてから作られる (届かないまま保持した chunk が上限に達した場合は、欠落した track を持つ録画を作らずに失敗する)。A/V の開始時刻は
既存の非 fragmented MP4 の経路と同じ規則で、基準時刻より遅れて始まる track の最初の sample の
尺に開始の差を加えて揃える。

## cmaf packaging

`cmaf` packaging の track は、CMAF でパッケージしたメディアを MSF のカタログ・タイムライン・
ABR の枠組みで運ぶ (draft-ietf-moq-cmsf-02)。moq-sub は次の規則で購読・再生・録画する。

- `initRef` は inline と track-property の両方を購読できる。inline は `initDataList` entry から
  CMAF Header を取り出す。track-property は購読の確立後に SUBSCRIBE_OK の Track Property
  (video は VIDEO_CONFIG 0x0D、audio は AUDIO_CONFIG 0x0F) から CMAF Header を取り出し、
  保護判定 (`contentProtectionRefIDs` / `tenc` / `encryptionScheme`) と catalog に無い解像度の
  補完を行う。Track Property の欠落・不正、CMAF Header の不正、保護判定や解像度補完の失敗時は
  購読をキャンセルし、英語の警告を残して次の候補へ進む。init segment の前提 (moov の trak が
  1 つ、trex が 1 つで track_ID が一致、stsd の entry が 1 つで扱える種類、catalog の codec と
  一致、avcC / hvcC にパラメータセットがある) を満たさない track も英語の警告を残して次の
  候補へ進む。ただし保護された `Encv` の `avcC` / `hvcC` は必須にしない (locmaf packaging と
  同じ扱い)
- `contentProtectionRefIDs` を持つ cmaf の track も購読する。`--clear-key` に
  `tenc.default_KID` と一致する KID の鍵があり、scheme が `cenc` のときだけ sample を復号して
  再生する。鍵が無い、または `cbcs` の track は再生も録画もできないため次の候補へ進む
  (§5.2.2 / §5.3)。鍵があり復号できる場合、保護された cmaf は fragmented MP4 に録画され、
  sample entry (`Encv` / `Enca`)、PSSH、sample の暗号化情報を保持する。ClearKey の判定はカタログの `systemID`
  (`e2719d58-a985-b3c9-781a-b030af78d30e`) で行い、PSSH の Common SystemID では行わない (§5.4)
- cmaf の `streamMapping` は `group` / `object` を解釈し、キーが無ければ group とする (§3.5 / §3.7.3)。
  映像は両方を受信し、object では 1 Object = 1 Subgroup (Subgroup ID = Object ID) として Group 内の到着順を
  並べ替えて 1 つの復号器へ流す。音声も両方を受信し、object では Object ID 順に並べ替えて配送する。
  途中参加で Object 0 が無い場合は 20 ms の期限後に届いている Object を順に流し、Group が切り替わったときは
  旧 Group の保留を先に流す。重複・stale の Object は破棄する
- cmaf の track で `encryptionScheme` がある場合は object-level 暗号化を解除できないため購読対象から外し、英語の警告を 1 回出す。平文として扱うのは `encryptionScheme` と `contentProtectionRefIDs` の両方が無いときだけである (§5.1)
- Object の payload をトップレベルの box の境界で分割し、`moof` + `mdat` の組ごとに
  `Fmp4SegmentDemuxer` で sample を取り出す。1 Object に複数の CMAF Chunk を載せる publisher
  も受理する (§3.3)
- `moof` の `traf` / `tfhd` の track_ID が init segment の media trak と一致することを確かめる
  (§3.3)。一致しない Object は破棄する。traf の数は問わない
- Group の先頭 Object の先頭 sample がキーフレームでなければ、その Object を破棄する (§3.4)
- group mapping で 1 Group を複数の Subgroup に分ける publisher には対応しない。moq-sub の group 経路は
  stream ごとに復号器を作るため、Subgroup をまたぐ参照が切れる。object mapping の映像は
  1 Object = 1 Subgroup として受信する
- 表示時刻は sample の DTS を init segment の `mdhd` の timescale でマイクロ秒に換算し、
  メディア時刻として扱う。キーフレームは demux した sample の値を使う
- composition time offset (B フレーム) は対応範囲外であり、0 でない sample を検出したらその
  track を対応外にして以後の Object を破棄する。session は閉じない
- 音声は group mapping では subgroup stream と datagram の両方を受信し、同じ再生・録画経路へ流す。CMSF-02 §3.5 は
  この版で cmaf Object の datagram 配送を定義しないが、moq-sub は group mapping の cmaf 音声の datagram も互換のために扱う。object mapping の cmaf 音声の datagram は Subgroup stream の並べ替えに混ぜないため無視し、alias ごとに警告を 1 回出す。映像の datagram には対応しない
- cmaf Object の `moof` より前の Event Message box (`emsg`) を `moq_codec::emsg` で解析し、出現順に保持する。
  不正な box は警告して読み飛ばし、media の復号・録画・時刻付けは続ける。実際に配送する Object についてだけ
  `tracing::info!` で英語ログを出し、購読境界以下・重複・stale・復号順で skip した Object では出さない。
  対象は group / object モードの映像、group / object / datagram の音声、映像の FETCH 応答である。
  ログには track、Group ID、Object ID、`scheme_id_uri`、`value`、`timescale`、presentation time の種別と値、
  `id`、`message_data_len` を含め、`message_data` の内容は出さない。公開 API のイベントチャネルは未実装であり、
  受信イベントはログでのみ観測できる。カタログの `emsg` による絞り込みもしない

`--mp4` 録画では、demux した sample を書き、init segment の stsd の sample entry をそのまま
使う。そのため cmaf の track は init segment が持つ sample entry の codec (AV1 / H.264 / H.265 /
VP8 / VP9 / Opus / AAC-LC) をそのまま録画できる。

- 保護 track を含まない cmaf の録画は非 fragmented MP4 になる
- 保護された cmaf や保護された locmaf を含む録画は fragmented MP4 になり、cmaf と locmaf の
  track を録画する。保護された cmaf の track も sample entry (`Encv` / `Enca`)、PSSH、sample の
  暗号化情報を保持して録画される

## SAP Type timeline

moq-sub は、選択した映像 track の名前を `depends` に持つ `eventType=org.ietf.moq.cmsf.sap` の
eventtimeline track を `select_sap_type_timeline_track` で探し、namespace を解決して自動で
SUBSCRIBE する。映像 track を購読しない場合は SAP timeline も購読しない。

- `TrackKind::SapTimeline` として扱い、request id / track alias / active requests / resubscribe /
  PUBLISH_DONE / GOAWAY migration / shutdown の会計に載せる。SAP timeline の終了や移行待ちは
  映像 / 音声の終了判定には含めない
- timeline Object は Subgroup stream で届くものとして扱い、Track Property の `MSF_COMPRESSION` に
  従って `decode_event_timeline` で decode し、`CmsfSapTypeTimeline::apply_object` で適用する。
  Object ID 0 は independent timeline、Object ID 1 以降は incremental update として扱う
- 適用結果は record 列を `SapTimelineState` に保持するが、再生・表示には使わない。公開 API や
  イベントチャネルは追加しておらず、record はログで観測する
- 購読の失敗、`MSF_COMPRESSION` の不正、namespace の解決失敗では英語の警告を残し、SAP timeline
  なしで映像 / 音声の再生を続ける
- session 移行時は record を保持したまま、最後に受信した Location から SAP timeline を再購読して
  incremental を追加する。移行先で購読を張り直せなかった場合も警告を残し、SAP timeline なしで
  再生を続ける
- `MSF_EVENT_TIMELINE_HEADER` Track Property は読まない。SAP timeline の datagram は無視し、明示
  FETCH も発行しない
- 独立 timeline を受け取っていない空状態でも Object ID 1 以上の incremental を適用する
  (ライブラリの既存仕様)。途中参加では購読前の timeline を取得しない
- ログは、購読成功と独立 / incremental timeline の適用が `tracing::info!`、古い Group・重複・逆順が
  `tracing::debug!`、解析・検証失敗が `tracing::warn!` である

## ログ

環境変数 `RUST_LOG` でログレベルを制御できる。未設定の場合の既定は `info` である。

- `Video player:` 行 (1 秒ごと)
  - `enqueued` / `rendered` / `dropped` / `queue`: 再生機器へ投入した数、描画を観測した数、破棄された数、表示待ちの残り
  - `queue_full` / `late` / `resync`: 破棄の内訳 (キュー上限超過、遅延、復帰時)
  - `drain_recoveries` / `player_resyncs`: moq-sub 側の復帰と raw_player 側の復帰の回数
  - `not_shown`: 提示しなかったフレームの数 (遅れ、同じ表示周期に重なった分を含む)
  - `draw_late`: 目標に合うフレームが無く、遅れて提示した回数
  - `enqueue_to_render=(p50=... p95=... max=...)`: 投入から描画を観測するまでの遅れ
  - `presentation_residual=(p50=... p95=... max=...)`: 描画を観測した時刻 − 選択時の表示予定。表示予定がない映像や、表示予定を決めた後に時間軸を取り直した映像は含めない
- `Audio jitter buffer:` 行 (5 秒ごと) と `Audio playout drained:` / `Audio playout stopped:` 行: 音声の予算 (`jitter_ms` / `peak_jitter_ms` / `output_lead_ms` / `target_ms`)、不感帯、詰め・補間・伸長の量、供給不足の回数 (`starvations`)、穴とアンダーラン、理由別に鳴らさなかった音 (`missed_stale_media` は順序が逆転した古い音)、停止時の drain の結果
  - `audio_output_skew`: 最後に提示した映像と、その提示時刻に鳴っていた音声の媒体時刻の差 (音声が先行していれば正、マイクロ秒)。括弧内は照合した音声の位置が実音 (`real`) か欠落中の補間 (`concealed`) か。位置が分からないときは `none`
- `Audio jitter buffer:` / `Audio playout stopped:` 行には予約前のキューの計器も出る
  - `decode_to_schedule=(p50=... p95=... max=...)`: 前回のログ以降に予約処理へ渡した音の、復号完了から引き渡しまでの待ち時間の分布。標本がなければ `none`
  - `decoded_queue_dropped_overflow` / `decoded_queue_dropped_expired`: キューの上限超過 / 待ち時間超過で捨てたチャンク数の累計。予約時の上限超過を数える `missed_backlog` とは別に集計する
  - `decoded_queue_dropped_ms`: 上限超過と待ち時間超過で捨てた PCM の長さの累計 (ms)
- `Received a cmaf event message:` 行: cmaf Object が運んだ Event Message box (`emsg`) の内容。実際に配送する
  Object についてだけ出し、購読境界以下・重複・stale・復号順で skip した Object では出さない。`track`、
  `group_id`、`object_id`、`scheme_id_uri`、`value`、`timescale`、`presentation_time_kind` (`delta` / `absolute`)、
  `presentation_time`、`id`、`message_data_len` を含み、`message_data` の内容は出さない
- SAP Type timeline のログ
  - `Subscribed to the SAP type timeline track:` 行 (`info`): 購読した SAP Type timeline の namespace、track 名、alias、request id、`MSF_COMPRESSION`
  - `Applied the independent SAP type timeline:` / `Applied the incremental SAP type timeline:` 行 (`info`): 適用した timeline Object の `group_id`、`object_id`、保持している record 数
  - `Ignored a SAP type timeline object:` 行 (`debug`): 古い Group・重複・逆順で適用しなかった timeline Object と理由
  - `Ignoring an invalid SAP type timeline object:` 行 (`warn`): 解析・検証に失敗した timeline Object
  - `Failed to subscribe to the SAP type timeline track` / `Not subscribing to the SAP type timeline track` 行 (`warn`): 購読失敗、`MSF_COMPRESSION` 不正、namespace 解決失敗。SAP timeline なしで再生を続ける
- 映像を選ぶ目標は、その提示時刻に鳴る音声の媒体位置 (欠落中の補間の位置を含む) で、表示周期の半分と 20 ms の小さい方まで補正する。catalog の `targetLatency` があるとき、音声と映像の基準を共有していないとき、音声の出力が止まっているときは補正しない
- 映像の分布 (`enqueue_to_render` / `presentation_residual`) は、表示や同期の判定には使わない。計測値としてだけ出す
