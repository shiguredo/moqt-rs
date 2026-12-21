# moq-pub

MoQ リレーへ catalog / audio / video track を PUBLISH する publisher クライアントのサンプル。

音声は Opus / AAC-LC で、映像は VP8 / VP9 / AV1 / H.264 / H.265 でエンコードする。

AAC-LC は macOS の Audio Toolbox、H.264 / H.265 は macOS の Video Toolbox を使うため macOS 限定である。
VP8 / VP9 は libvpx を使う (Windows は x86_64-pc-windows-msvc のみ対応する)。

入力はカメラとマイクのほかに MP4 / fMP4 ファイルに対応し、`--input-mp4` は映像トラックを再エンコードせずに配信し、
`--input-mp4-reencode` は音声 / 映像をデコードして再エンコードして配信し、`--input-cmaf` は fMP4 の映像トラックを、
`--input-cmaf-audio` は fMP4 の音声トラックを LOCMAF packaging で配信する。`--packaging cmaf` は cmaf packaging で配信し、
`--clear-key` で ClearKey 暗号化、`--emsg-scheme-uri` で Event Message box の生成、`--sap-timeline` で SAP Type timeline track の追加ができる。

publisher / subscriber の接続先となる MoQ リレーは別途用意する。
`--url` の URL スキーム、`--transport`、`--namespace`、C4M 認可トークン、TLS 証明書の指定は publisher と subscriber で共通である。規則は [tokio-moq](../tokio-moq/README.md) を参照すること。

moq-pub は video / audio / SAP Type timeline / catalog の PUBLISH の後に `PUBLISH_NAMESPACE` を送り、
namespace を告知する。既定で有効であり、`--no-announce-namespace` で無効にできる。

## 接続中の Track 追加・終了

`pipeline::run` は Track 制御チャネルを受け取り、接続中に動的 Track を追加・終了できる。
固定の video / audio / SAP Type timeline / catalog は従来どおり起動時に PUBLISH し、
動的 Track は `TrackSpec` で指定した Full Track Name、Track Properties、catalog の `MsfTrack`、
配送方式、Object の供給元から追加する。

- 追加時は Track Alias allocator から一意な alias を採番し、PUBLISH を送る。PUBLISH_OK を受けるまで
  registry は Pending で、catalog には追加しない。REQUEST_ERROR の場合は Pending を破棄する。
  PUBLISH_OK より前にアプリが供給した Object は破棄される。アプリは PUBLISH_OK 後に Object を送ること。
- Established になった動的 Track は catalog に追加し、独立した catalog を新しい Group の
  Object ID 0 で再公開する。
- 動的 Track への受信 SUBSCRIBE は受理し、`TrackSpec` の Object を publisher 自身の PUBLISH 購読と
  受信 SUBSCRIBE の両方へ配送する。
- 終了時は open な送信 stream を閉じてから、各購読の Request ID に PUBLISH_DONE(TRACK_ENDED) を送り、
  registry と catalog から削除する。固定 Track の終了コマンドは拒否する。
- control GOAWAY と WebTransport drain の session 移行では、固定 Track は従来どおり新しい session で
  再 PUBLISH する。動的 Track は移行せず、旧 session で PUBLISH_DONE(GOING_AWAY) を送って終了する。
- request 単位 GOAWAY が動的 Track の PUBLISH を指した場合は PUBLISH_DONE(GOING_AWAY) で終了し、
  再発行しない。

動的 Track の Object はアプリが供給する。新しいカメラ・マイク入力やエンコーダの動的生成、
catalog の delta update、動的 Track の session 移行は対象外である。

## QUIC 実装

moq-pub の QUIC の実装は tobi-quic を使う。tobi-quic は Linux / macOS / Windows に対応する。
WebTransport over HTTP/3 の QUIC 層も tobi-quic であり、`--transport wt-h3` で選べる。
Multipath QUIC は Windows では使えない。

```bash
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example
```

## Multipath QUIC

Windows 以外のビルドでは、native QUIC 経路で Multipath QUIC (RFC 10069) を使える。既定は無効であり、`--multipath` を指定したときだけ `initial_max_path_id` を広告する。

- `handover` は最良の 1 本で送り、回線が使えなくなったときに切り替える
- `aggregate` は送信に使えるすべてのパスで同時に送る。tobi-quic の `WeightedRoundRobin` スケジューラーと BBRv3 を組み合わせる
- `backup` は最初のパスで送り続け、使えなくなったときだけ待機パスへ切り替える
- `--multipath-network-monitor-ms` を指定すると、インターフェースの増減に追従してパスを開閉する
- `--multipath-keep-alive-ms` を指定すると、待機パスを keep-alive で維持する

WebTransport、QMux、Windows では使えない。`--transport auto` とは併用できない。接続経路の解決結果が `quic` である必要がある。詳細は [docs/multipath.md](../../docs/multipath.md) を参照すること。

パブリッシャーの送信パスの選択、ACK の返送パス、再送方針、輻輳制御、損失検出の閾値、同時パス検証数、Path ID の上限は、Multipath QUIC を有効にしたうえで個別に指定できる。
データ送信・ACK 返送・再送のスケジューラー、損失検出、明示パスのいずれかを指定すると、接続先との Multipath QUIC のネゴシエーションにも成功する必要がある。
輻輳制御、同時パス検証数、Path ID の上限は単一パスへのフォールバックを拒否しない。`--multipath off` とは併用できない。指定しなかった項目はモードの既定を維持する。複数のパスで同時に送るには `aggregate` を使う。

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
cargo run -p moq-pub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --multipath handover --fake-capture-device

# 複数回線の帯域を集約する
cargo run -p moq-pub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --multipath aggregate --multipath-max-paths 4 --fake-capture-device

# 送信完了時間と、損失検知後の別パス再送を優先する
cargo run -p moq-pub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --transport quic --multipath aggregate --multipath-max-paths 4 \
  --multipath-data-scheduler min-completion-time \
  --multipath-ack-path same-path \
  --multipath-retransmission cross-path-immediate \
  --multipath-congestion-control bbrv2 --fake-capture-device
```

## 実行例

```bash
# QUIC で起動する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --fake-capture-device

# 自己署名証明書を使うローカル relay で試す (開発用。証明書検証をスキップする)
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --insecure --fake-capture-device

# WebTransport over HTTP/3 で起動する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --transport wt-h3 --fake-capture-device

# QMux (TCP+TLS。UDP が使えない環境向け。experimental) で起動する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --transport qmux --fake-capture-device

# MP4 ファイルの映像トラックを再エンコードせずに配信する
# 対応する映像コーデックは AV1 / H.264 / H.265
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-mp4 input.mp4

# MP4 ファイルの音声 / 映像を再エンコードして配信する
# 音声は Opus のみ対応する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-mp4-reencode input.mp4

# カメラとマイクの live capture を cmaf packaging (CMSF) で配信する
# 既定の group mapping では 1 sample = 1 CMAF chunk = 1 Object を Subgroup 0 で送り、
# カタログの initDataList に inline の init segment を載せる。
# --stream-mapping object では 1 Object を 1 Subgroup (Subgroup ID = Object ID) で送る。
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --packaging cmaf

# MP4 ファイルの映像トラックを cmaf packaging で配信する (tfdt は入力のメディア時刻)
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-mp4 input.mp4 --packaging cmaf

# live capture を cmaf packaging で ClearKey 暗号化して配信する
# 映像は subsample 暗号化、音声は full-sample 暗号化になる。鍵は開発用途に限る
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --packaging cmaf --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff

# cmaf 映像の SAP Type timeline track を追加して配信する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --packaging cmaf --sap-timeline

# cmaf 映像のキーフレーム Object に Event Message box を載せ、カタログに emsg を宣言する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --packaging cmaf --emsg-scheme-uri urn:example:emsg --emsg-value event-1 --emsg-data-base64 AQIDBA==

# fMP4 (CMAF) ファイルの映像トラックを LOCMAF packaging で配信する
# 1 segment = 1 Group、1 chunk = 1 Object として配信し、音声は配信しない。
# trak が 1 つの映像専用ファイルを受け付ける (音声 track を持つファイルは起動時にエラーになる)。
# LOCMAF の delta header は同じ Group の直前の Object を参照するため、購読と FETCH は
# Group の先頭 Object から開始する必要がある (途中から開始すると復号できない)
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf input-fmp4.mp4

# fMP4 (CMAF) ファイルの音声トラックを LOCMAF packaging で配信する
# 音声だけを配信するため、映像キャプチャと映像エンコーダは開かない。
# trak が 1 つの音声専用ファイルを受け付け、sample entry は平文が Opus か mp4a、保護された track は内側がその 2 つの `enca` に限る。
# 保護された音声 track (`enca`) は復号せず、CENC のメタデータ付きでそのまま配信する。
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf-audio input-audio-fmp4.mp4

# カメラとマイクの live capture を LOCMAF packaging (draft-einarsson-moq-locmaf-02) で配信する
# 1 sample = 1 Object とし、init segment はカタログの inline の initDataList に載せる
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --packaging locmaf

# macOS で H.264 の live capture を ClearKey で暗号化して LOCMAF で配信する
# 開発用途に限る。鍵は argv に残るため、ps やシェル履歴から見える
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --packaging locmaf --video-codec h264 --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff

# 音声だけを ClearKey で暗号化して LOCMAF で配信する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --packaging locmaf --no-video --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff

# ライブ LOCMAF の映像を再エンコードせずに MP4 から配信し、ClearKey で暗号化する
# 入力の映像コーデックは H.264 / H.265 / AV1 であること
# VP9 を暗号化できるのはライブ入力の --video-codec vp9 であり、VP9 の MP4 は読み込み時に拒否する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-mp4 input.mp4 --packaging locmaf --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff

# 保護された音声 fMP4 を Widevine として配信し、ライセンスサーバーの URL をカタログに載せる
# 音声 track は contentProtectionRefIDs から cp-audio- で始まる refID を参照する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf-audio input-audio-cmaf.mp4 --drm-la-url https://example.com/license

# 映像と音声を別々の fMP4 ファイルから 1 つのカタログで配信する
# 1 つの moov に複数の trak を入れられないため、track ごとにファイルを分ける。
# 2 つのファイルは同じ時間原点 (先頭の tfdt) と同じ timescale を持つこと。
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf input-fmp4.mp4 --input-cmaf-audio input-audio-fmp4.mp4

# 保護された fMP4 を ClearKey として配信し、ライセンスサーバーの URL をカタログに載せる
# pssh を省略した入力では --drm-system clearkey が tenc.default_kid から pssh を合成する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf input-cmaf.mp4 --drm-system clearkey --drm-la-url https://example.com/license

# Widevine の pssh を持つ fMP4 を配信する (systemID と pssh は入力から取る)
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf input-cmaf.mp4 --drm-la-url https://example.com/license

# FairPlay の pssh を持つ fMP4 を配信し、証明書サーバーの URL をカタログの certURL に載せる
# --drm-cert-url は --input-cmaf 専用であり、映像 track にだけ適用する
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf input-cmaf.mp4 --drm-cert-url https://example.com/fairplay/cert

# FairPlay の pssh を持たない fMP4 でも、certURL だけで FairPlay を宣言できる
cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --input-cmaf input-cmaf-no-pssh.mp4 --drm-cert-url https://example.com/fairplay/cert

# MSF fragment から Track Namespace を取る (`--namespace` を省略)
cargo run -p moq-pub -- --url 'moqt://127.0.0.1:4443#msf:moq-example--video' --fake-capture-device
```

## CLI オプション

全オプションは `cargo run -p moq-pub -- --help` で確認できる。主なものを以下に挙げる。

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
| `--device-id` | | カメラデバイス ID |
| `--width` | `1280` | 映像幅 (px) |
| `--height` | `720` | 映像高さ (px) |
| `--fps` | `30` | フレームレート |
| `--bitrate` | `2000` | 映像ターゲットビットレート (kbps) |
| `--gop-duration` | `2000` | 映像のキーフレーム間隔 (= Group 長) (ms)。Group はキーフレームで始まるため、キーフレーム間隔がそのまま Group 長になる。入力フレームの Timestamp の差分がこの値に達したらキーフレームを強制し、新しい Group を開始する。Group 長は境界のフレームやカデンスのずれで 1 フレーム前後する。カタログの `maxGopDuration` / `maxGroupDuration` にはこの値 + 1 フレーム分を載せ、入力のゆらぎ・フレーム落ち・エンコーダ出力の遅延があると実測はこれを超え得る |
| `--namespace` | (省略時は `--url` の `msf` fragment) | Track Namespace (§8.8 表現。`-` が namespace フィールドの区切り) |
| `--no-announce-namespace` | | `PUBLISH_NAMESPACE` による namespace 告知を無効化する。既定は有効 |
| `--track-name` | `video` | 映像 track の Track Name。音声 track を配信するときの `audio`、`catalog`、`--sap-timeline` 有効時の `sap-timeline` は指定できない |
| `--fake-capture-device` | | 実デバイスの代わりに 440 Hz サイン波音声と raden 生成の疑似映像を使う |
| `--input-mp4` | | MP4 ファイルの映像トラックを再エンコードせずに配信する (AV1 / H.264 / H.265。VP9 / VP8 の MP4 は読み込み時に拒否する。音声は配信せず、B フレームを含む MP4 は拒否する) |
| `--input-mp4-reencode` | | MP4 ファイルの音声 / 映像をデコードして再エンコード配信する (音声は Opus のみ、映像は AV1 / H.264 / H.265。解像度 / フレームレートは MP4 から自動検出する) |
| `--input-cmaf` | | fMP4 (CMAF) ファイルの映像トラックを LOCMAF packaging で配信する (1 segment = 1 Group、1 chunk = 1 Object。音声は配信せず、CMAF Header をカタログの inline の initDataList entry で運ぶ) |
| `--input-cmaf-audio` | | fMP4 (CMAF) ファイルの音声トラックを LOCMAF packaging で配信する (1 segment = 1 Group、1 chunk = 1 Object、常に subgroup 配送。単独で指定すると音声だけを配信し、`--input-cmaf` と併用すると映像と音声を 1 つのカタログで配信する)。保護された音声 track (`enca`) は復号せず、カタログに `contentProtections` と `contentProtectionRefIDs` を載せる |
| `--packaging` | `loc` | 配信する packaging (`loc` / `cmaf` / `locmaf`)。`cmaf` は 1 sample = 1 CMAF chunk = 1 Object とし、映像 track で `--stream-mapping` を選べる。`locmaf` はライブ入力から 1 sample = 1 Object を組み立て、`--input-cmaf` / `--input-cmaf-audio` / `--stream-mapping` の明示はエラーにする |
| `--stream-mapping` | `group` | 映像 track の Object を Subgroup へ割り当てるモード (`group` / `object`)。`loc` と `cmaf` で指定でき、カタログの `packagingMetadata` に `streamMapping` として載せる。`cmaf` の音声 track は常に group で、`locmaf` と `--input-cmaf` 系では指定できない |
| `--drm-system` | | 入力 CMAF の DRM システム (`clearkey` / `widevine`)。`--input-cmaf` または `--input-cmaf-audio` が必須であり、`--clear-key` とは併用できない。Widevine は入力の `pssh` を必須とする |
| `--drm-la-url` | | カタログの `drmSystem.laURL` に載せるライセンスサーバーの URL。`--input-cmaf` / `--input-cmaf-audio` / `--clear-key` のいずれかが必須である。値は全購読者に配信されるため、認証トークンなどを含む URL は指定しないこと。ログとエラーには値を出さない。ClearKey と Widevine の entry にだけ載せ、適用先のシステムが 1 つに決まらない入力では `--drm-system` で 1 つを選ぶ (FairPlay は適用先にせず、システム数にも数えない) |
| `--drm-cert-url` | | カタログの FairPlay の `drmSystem.certURL` に載せる証明書サーバーの URL。`--input-cmaf` が必須である (`--input-cmaf-audio` 単独では指定できない)。入力の FairPlay の `pssh` があればその Base64 を残し、無ければ `pssh` を持たない entry を作る。値は全購読者に配信されるため、認証トークンなどを含む URL は指定しないこと。ログとエラーメッセージには値を出さない |
| `--clear-key` | | ClearKey で LOCMAF / cmaf を暗号化する `KID:KEY`。`--packaging locmaf` または `cmaf` が必須で、`--input-cmaf` 系と `--drm-system` / `--drm-cert-url` とは併用不可、`--drm-la-url` とは併用可。cmaf は ClearKey 限定、映像は VP8 を除く H.264 / H.265 / AV1 / VP9、音声は full-sample。鍵はログとエラーに出さない (argv には残る) |
| `--emsg-scheme-uri` | | cmaf 映像のキーフレーム Object に Event Message box (`emsg`) を 1 つ載せ、カタログの映像 track に `emsg` を宣言する URI。`--packaging cmaf` と映像有効が必須で、`--input-cmaf` / `--input-cmaf-audio` とは併用できない |
| `--emsg-value` | (空文字列) | `emsg` の `value`。`--emsg-scheme-uri` が必須。省略時は box の `value` を空にし、カタログの `emsg` は `value` を省略して任意の値に一致する宣言にする |
| `--emsg-data-base64` | (空) | `emsg` の `message_data` を Base64 で指定する。`--emsg-scheme-uri` が必須。省略時は空 |
| `--sap-timeline` | | cmaf 映像の各 Object に対応する SAP Type timeline track (`sap-timeline`) を追加して配信する。`--packaging cmaf` と映像有効が必須で、`--input-cmaf` / `--input-cmaf-audio`、loc / locmaf、`--no-video` ではエラーになる |
| `--video-codec` | `av1` | 映像コーデック (vp8 / vp9 / av1 / h264 / h265。h264 / h265 は macOS 限定) |
| `--no-video` | | 映像トラックの送信を無効化する |
| `--no-audio` | | 音声トラックの送信を無効化する |
| `--audio-device-id` | | 音声入力デバイス ID |
| `--audio-codec` | `opus` | 音声コーデック (opus / aac。aac は macOS 限定で AAC-LC のみ) |
| `--audio-bitrate` | `64` | 音声ターゲットビットレート (kbps) |
| `--audio-subgroup` | | 音声トラックを datagram ではなく subgroup stream で配信する。既定は datagram である (draft-ietf-moq-loc-05 §4.1 は 1 audio frame = 1 Object = 1 Group と定める)。catalog と映像は常に subgroup stream である (§4.2) |
| `--datagram-max-size` | `1160` | MOQT の object datagram (ヘッダ + Properties + payload) の上限サイズ (bytes)。上限を超える object は送信せず、実サイズと対処を示すエラーで終了する。既定は RFC 9000 §14 が定める経路の最小 datagram サイズ 1200 から QUIC のパケットヘッダと DATAGRAM frame のヘッダ分を引いた保守的な値である |
| `--target-latency` | `200` | MSF カタログの `targetLatency` (ms)。受信側は符号化時刻からこの値ぶん遅らせて表示する (draft-ietf-moq-msf-02 §5.2.9)。音声と映像には同じ値を載せ、同じ `renderGroup` で同時に再生させる (同 §5.2.12) |
| `--cache-duration` | `5000` | 映像 / 音声の Object を保持して FETCH で配る時間の上限 (ms)。同じ値を `MAX_CACHE_DURATION` (draft-ietf-moq-transport-23 §10.3) として PUBLISH と SUBSCRIBE_OK で告知する。保持は Group 単位で、最初の Object を保持した時刻から窓を過ぎた Group を捨てる。後続の Object は自身の保持から窓を過ぎる前に捨てられることがある。`0` を指定すると保持せず、FETCH には常に不明として応答する |

## fMP4 (CMAF) 入力の前提

`--input-cmaf` / `--input-cmaf-audio` が読み込む fMP4 は、次の前提を満たすこと。満たさない入力は英語のエラーで起動に失敗する。

- 先頭に `ftyp` と、単一の `trak` を持つ `moov` を置く。`trak` の handler type は `--input-cmaf` が `vide`、`--input-cmaf-audio` が `soun` である
- `mvex` に track_ID が一致する `trex` を 1 つ持つ
- `stsd` の entry は 1 つだけである。`--input-cmaf` が扱う保護された sample entry (`encv`) は `sinf` の `schm` と `schi.tenc` を持ち、保護スキームは `cenc` / `cbcs` であること
- `--input-cmaf-audio` は Opus (`Opus`) か mp4a (`mp4a`)、および内側のコーデック (`sinf.frma`) がその 2 つである保護された sample entry (`enca`) を受け付ける。`enca` は `schm` と `schi.tenc` を持ち、`tenc.default_is_protected` が 1 であること
- 音声の sample entry は samplerate と channelcount が 0 でないこと。Opus は `dOps` の出力チャンネル数と `channelcount` が一致すること
- `styp` で CMAF segment を区切る。`styp` が無い場合は `moov` の直後から末尾までを 1 segment とする
- 各 segment の先頭 chunk の先頭 sample がキーフレームであること
- init segment の後に `ftyp` / `moov` を置かないこと
- `--input-cmaf` と `--input-cmaf-audio` を併用するときは、2 つのファイルが同じ時間原点 (先頭の tfdt) と同じ timescale を持ち、同じ周回長で先頭へ戻ること。先頭の tfdt の差が 1 秒以上ある場合は警告ログが出る

## DRM (Content Protection)

保護された入力 CMAF (LOCMAF / cmaf) の映像 track (`encv`) と音声 track (`enca`) は、CMAF Header の `pssh` と `tenc` から
`contentProtections` を組み立ててカタログに載せ、track の `contentProtectionRefIDs` から参照する
(draft-ietf-moq-cmsf-02 §5.2.1 / §5.2.2)。`--clear-key` で配信側が暗号化する場合も、同じ形式の
`contentProtections` と `contentProtectionRefIDs` を組み立てる。`authzURL` と `robustness` はカタログ型では扱うが、
moq-pub は設定しない。

ClearKey のカタログ `drmSystem.systemID` は DASH-IF Clear Key の `e2719d58-a985-b3c9-781a-b030af78d30e`、
PSSH box の system ID は Common SystemID `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` である
(draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4)。入力 PSSH の system ID が Common SystemID のときは、
カタログの `systemID` を ClearKey の値に正規化する。

`--input-cmaf` / `--input-cmaf-audio` のパススルー経路は、入力の暗号化をそのまま配信し、暗号化も復号も行わない。`--packaging locmaf` または `--packaging cmaf` と `--clear-key` を指定した入力は、この節の後半で述べるように配信側で CENC 暗号化する。映像の `refID` は `cp-{index}`、音声は `cp-audio-{index}` であり、1 つのカタログに並べても衝突しない。

- `pssh` は `moov` 内に置かれたものだけを使う。media segment のトップレベルや `moof` / `traf` 内の `pssh` は対象外であり、入力に含まれる場合は起動時にエラーになる
- `pssh` ごとに 1 つの entry を作り、正規化後の system ID が同じ `pssh` が複数ある場合は先頭だけを使う
- `--drm-cert-url` は FairPlay の entry を作る。FairPlay の `certURL` は REQUIRED であり (draft-ietf-moq-cmsf-02 §5.2.1.4.3)、入力の FairPlay の `pssh` は再エンコードして Base64 にした値を `pssh` に載せ、`pssh` が無ければ `pssh` を持たない entry にする (§5.2.1.4.5)
  - `systemID` は FairPlay の値 (`94ce86fb-07ff-4f43-adb8-93d2fa968ca2`)、`defaultKID` は `tenc.default_kid`、`scheme` は `schm.scheme_type` を写す
  - `--drm-cert-url` は `--input-cmaf` 専用であり、映像 track にだけ適用する。`--input-cmaf-audio` 単独と、`--input-mp4` / `--input-mp4-reencode` / カメラ入力との併用は英語のエラーになる
  - `--drm-cert-url` を指定せずに FairPlay の `pssh` を持つ入力は英語のエラーになる。`--drm-cert-url` の指定を案内するメッセージを出す
- FairPlay は `--drm-system` の値にしない (`--drm-cert-url` で宣言する)。`certURL` は FairPlay の entry にだけ載せ、FairPlay 以外の entry には載せない
- `--drm-system` は入力の DRM システムを明示する (`clearkey` / `widevine`)。入力に `pssh` がある場合は、指定したシステムの `pssh` が無ければエラーになる
- `pssh` を持たない保護 track は `--drm-system clearkey` のときだけ ClearKey として扱い、`tenc.default_kid` から
  version 1、Common SystemID `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` の PSSH box を合成する。カタログの
  `drmSystem.systemID` は `e2719d58-a985-b3c9-781a-b030af78d30e` とする。`--drm-system widevine` のとき、または
  `--drm-system` も `--drm-cert-url` も指定しないときはエラーになる (未指定でも `--drm-cert-url` があれば
  FairPlay の entry を作る)
- `--drm-la-url` はカタログの `drmSystem.laURL` に載せる URL である。JSON は `url` だけを持ち、`type` は載せない
  - 値は全購読者に配信される。認証トークンなどを含む URL は指定しないこと
  - 値はログとエラーメッセージに出さない
  - ClearKey と Widevine の entry にだけ載せる。`--drm-system` を指定しない場合は、映像と音声を通して ClearKey / Widevine のシステムが 1 つに決まるときだけ載せ、決まらないときはエラーになる。FairPlay は `--drm-la-url` の適用先にせず、適用先のシステム数にも数えない
- 音声 track も映像と同じ規則で Content Protection を組み立てる。1 つの音声 track が複数の `pssh` を持つ場合はシステムごとに要素を作り、`contentProtectionRefIDs` は全要素の `refID` を並べる
- `--input-cmaf` と `--input-cmaf-audio` を併用して映像と音声の両方が保護されている場合、root の `contentProtections` は両方の entry を連結したものになる。各 track は自分の entry だけを参照する
  - 同じ DRM システムなら、entry が複数並んでも `--drm-la-url` を両方に載せられる
  - `--drm-system` を指定せず `--drm-la-url` を指定した場合、映像と音声の ClearKey / Widevine のシステムが異なるとエラーになる。1 つの URL を 2 つのシステムに割り当てないためである
- 映像と音声のどちらも保護されていない入力に DRM のオプション (`--drm-system` / `--drm-la-url` / `--drm-cert-url`) を指定した場合は、警告を 1 回出して無視する。暗号化されていない track に `contentProtectionRefIDs` を載せてはならないためである (draft-ietf-moq-cmsf-02 §5.2.2)
- `--drm-cert-url` は映像 track にだけ適用する。映像 track が保護されていない場合は、音声 track が保護されていても証明書 URL を使う先が無いため、警告を出して無視する

## ClearKey による LOCMAF / cmaf の暗号化

`--packaging locmaf` または `--packaging cmaf` と `--clear-key` を指定すると、live capture、`--input-mp4`、`--input-mp4-reencode` のサンプルを配送直前に CENC で暗号化する。暗号化は `crates/moq-cenc` が担う。`--input-cmaf` / `--input-cmaf-audio` は入力が既にパッケージ済みのため、`--clear-key` では再暗号化しない。

- 保護方式は `cenc` (AES-128-CTR、8 バイトの per-sample IV) である。`cbcs` は実装していない
- 映像はコーデックごとの単位で subsample 暗号化する。H.264 / H.265 は NAL 長プレフィックス付きサンプルを扱い、NAL の長さプレフィックスと NAL 先頭 32 バイトを clear にし、残りを protected にする
- AV1 は OBU ヘッダを clear にし、タイルデータのうち 16 バイト境界に揃えた範囲を protected にする。VP9 は uncompressed header を clear にし、16 バイト境界に揃えたフレームの範囲を protected にする
- 音声は Opus / AAC-LC の 1 フレーム全体を protected にする (subsample を使わない)
- sample entry は `encv` / `enca` に置き換え、`sinf` に `cenc` と `tenc` を入れる
- カタログには ClearKey の `contentProtections` を載せ、`drmSystem.systemID` は `e2719d58-a985-b3c9-781a-b030af78d30e` とする。映像は `cp-`、音声は `cp-audio-` で始まる `refID` を `contentProtectionRefIDs` から参照する
- init segment には ClearKey の version 1 `pssh` (Common SystemID `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) を入れ、カタログの inline の `initDataList` に載せる
- cmaf では 1 sample を 1 CMAF chunk として送る。暗号化した sample を `mdat` に置き、`moof` の `traf` に `senc` / `saiz` / `saio` を出力する。live capture の chunk は `moof` の前に `prft` を付ける。`--stream-mapping group` / `object` の両方で動作する
- cmaf の暗号化は ClearKey 限定である。映像は VP8 を除く H.264 / H.265 / AV1 / VP9、音声は Opus / AAC-LC の full-sample 暗号化に対応する
- `--drm-la-url` を併用すると、ClearKey の entry の `laURL` にその URL を載せる
- 鍵はログとエラーメッセージに出さない。ただし argv には残るため、開発用途に限る

次のものは対象外である。

- VP8 の映像暗号化 (VP9 binding が VP8 の clear 範囲を定めておらず、参照実装も subsample 暗号化を行っていない。LOCMAF の平文配信は `--clear-key` 無しで使える)
- `cbcs`
- ブラウザの EME とライセンスサーバーからの鍵取得
- `--input-cmaf` / `--input-cmaf-audio` の保護 track の復号 (パススルー専用)
- `--input-cmaf` / `--input-cmaf-audio` の入力を `--clear-key` で再暗号化する経路
- cmaf の Widevine / FairPlay による暗号化
- LOC から CMAF へのゲートウェイ

## Event Message box (`emsg`)

`--emsg-scheme-uri` を指定すると、cmaf 映像のキーフレーム Object (Group 先頭の Object) に Event Message box を 1 つ生成し、カタログの映像 track の `emsg` に宣言する。Event Message box の codec は `moq_codec::emsg` にある。

- `--emsg-value` は `emsg` の `value` であり、`--emsg-scheme-uri` を指定したときだけ指定できる。省略時は box の `value` を空文字列にし、カタログの `emsg` は `value` を省略して任意の value に一致する宣言にする
- `--emsg-data-base64` は `message_data` を Base64 で指定する。`--emsg-scheme-uri` が必須で、省略時は空になる。Base64 として解釈できない値は値そのものをエラーメッセージに出さずに拒否する
- box は version 1、`presentation_time` はその Object の timestamp を track の timescale で表した絶対時刻、`timescale` は track の timescale、`event_duration` と `flags` は 0 とする。`id` は track 内で 0 から単調増加する
- chunk 内の順序は `emsg` → `prft` (live capture のみ) → `moof` → `mdat` である。`emsg` は `moof` の外側にあり、`trun.data_offset` と暗号化時の `saio` の offset は `emsg` の有無で変わらない
- `--emsg-scheme-uri` は `--packaging cmaf` と映像トラックが有効なときだけ指定できる。`--input-cmaf` / `--input-cmaf-audio`、`loc` / `locmaf`、`--no-video` ではエラーになる。`--emsg-value` と `--emsg-data-base64` は `--emsg-scheme-uri` が無いとエラーになる
- `--emsg-scheme-uri` と `--emsg-value` に NUL バイトは指定できない。`--emsg-scheme-uri` は `--clear-key` や `--stream-mapping group` / `object` と併用できる
- 生成対象は cmaf 映像のキーフレーム Object だけであり、音声 track や任意のタイミングのイベントは生成しない

## SAP Type timeline (`--sap-timeline`)

`--sap-timeline` を指定すると、cmaf 映像の各 Object に対応する SAP Type timeline track を同じ namespace に追加して配信する。`--packaging cmaf` と映像トラックが有効なときだけ指定でき、`--input-cmaf` / `--input-cmaf-audio`、`loc` / `locmaf`、`--no-video` ではエラーになる。`--input-mp4`、`--input-mp4-reencode`、live capture で使える。

- track 名は `sap-timeline` に固定し、Track Alias 3 を使う。映像 track 名が `sap-timeline` になると衝突するため、`--track-name sap-timeline` は `--sap-timeline` と併用できない
- カタログに `packaging=eventtimeline`、`eventType=org.ietf.moq.cmsf.sap`、`depends=[映像 track 名]`、`isLive=true` の track を追加する。映像・音声・カタログと合わせて 4 track になる (音声無効時は 3 track)。`--emsg-*` と併用する場合は `build_catalog_json_with_event_timelines_and_emsg` で両方を載せる
- cmaf 映像の各 Object と同じ Group ID / Object ID で timeline Object を 1 つ生成する。Object ID 0 は independent timeline (record 1 件)、Object ID 1 以降は incremental update (record 1 件) であり、record は Group 先頭 Object が SAP type 1、それ以降が SAP type 0、`time_ms` は Object の timestamp を track の timescale からミリ秒へ floor 換算した値である
- timeline Object は Subgroup ID 0 の 1 本の stream で送り、PUBLISH、受信 SUBSCRIBE、FETCH、FILL fetch、media_cache、shutdown、PUBLISH_DONE、GOAWAY migration (session / request) の経路に載せる。Track Properties は `MAX_CACHE_DURATION` を告知する
- timeline track は暗号化対象外であり、`--clear-key` は映像・音声の cmaf Object だけを暗号化する。`--stream-mapping group` / `object` と併用できる
- timeline は Group の途中で stream を開き直さない。GOAWAY migration 後は次の Group の先頭から再開する。session 全体の GOAWAY migration の配管はあるが、SAP timeline 固有の session migration の実 stream テストは未追加である (request 単位の GOAWAY migration は実 stream テストで確認している)
- `--sap-timeline` を指定しない場合、既存の映像・音声・カタログの 3 track の挙動は変わらない

## 注意事項

`--input-mp4` / `--input-mp4-reencode` / `--input-cmaf` / `--input-cmaf-audio` には併用の制約がある。併用できないオプションを指定した場合はエラーになり、無視されるオプションを指定した場合は警告ログが出る。

- `--drm-system` / `--drm-la-url` は `--input-cmaf` または `--input-cmaf-audio` との併用が必須である。他の入力 (入力の指定が無い場合を含む) と指定した場合はエラーになる
- `--drm-cert-url` は `--input-cmaf` との併用が必須である。`--input-cmaf-audio` 単独、`--input-mp4`、`--input-mp4-reencode`、入力の指定が無い場合はエラーになる。`--input-cmaf` と `--input-cmaf-audio` を併用した場合は映像 track にだけ適用する
- `--packaging cmaf` の制約
  - `--input-cmaf` / `--input-cmaf-audio` との併用はエラーになる。両方の入力は LOCMAF packaging に固定される
  - `--stream-mapping` は `group` (既定) / `object` を選べる。`object` では 1 Object = 1 Subgroup (Subgroup ID = Object ID) で送り、映像 track の `packagingMetadata` に `streamMapping=object` を明示する。`group` でも映像 track は `streamMapping=group` を明示し、音声 track は既定の group として省略する
  - `--clear-key` は live capture / `--input-mp4` / `--input-mp4-reencode` で使える。`--input-cmaf` / `--input-cmaf-audio` は入力が既にパッケージ済みでパススルーになるため併用できない。`--drm-system` / `--drm-cert-url` とも併用できず、`--drm-la-url` とは併用できる。ClearKey 限定で、VP8 の映像は指定するとエラーになる
  - `--emsg-scheme-uri` は映像トラックが有効なときだけ使える。`--emsg-value` と `--emsg-data-base64` は `--emsg-scheme-uri` が必須である。`--emsg-scheme-uri` と `--emsg-value` に NUL バイトは指定できない
  - `--sap-timeline` は映像トラックが有効なときだけ使える。`--input-cmaf` / `--input-cmaf-audio` とは併用できない。映像 track 名が `sap-timeline` の場合はエラーになる
  - 音声は `--audio-subgroup` の指定がなくても subgroup で送る。`--datagram-max-size` と `--audio-redundancy` は警告ログを出して無視する
  - 映像は 1 GOP = 1 Group、1 sample = 1 Object であり、Group はキーフレームで始まる。音声は 1 sample = 1 Object = 1 Group である
  - カタログは、配信する track の最初の sample が揃うまで送らない。それまでの sample は保持し、保持量が上限を超えると英語のエラーで終了する
- `--packaging locmaf` のライブ音声は、映像を配信するときは映像の Group 境界 (キーフレーム) に、映像を配信しないときは `--gop-duration` の時間窓に Group の境界を揃える。1 つの Group の Object は単一の subgroup stream に載せ、Group の先頭 Object だけを full LOCMAF chunk、以降を delta LOCMAF chunk にする。capture の時計の揺れで BMDT が数十マイクロ秒ずれる場合は、直前の Object の終端に揃えて decode timeline を連続させる
- `--input-mp4` と併用できないオプション
  - `--video-codec`
  - `--width`
  - `--height`
  - `--fps`
  - `--no-video`
- `--input-mp4-reencode` と併用できないオプション
  - `--input-mp4`
  - `--width`
  - `--height`
  - `--fps`
- `--input-mp4` と同時に指定すると無視されるオプション
  - `--device-id`
  - `--fake-capture-device`
  - `--gop-duration`
    - カタログの `maxGopDuration` / `maxGroupDuration` にも載せない
  - `--bitrate`
  - `--audio-device-id`
  - `--audio-bitrate`
  - `--audio-subgroup`
  - `--datagram-max-size`
- `--input-mp4-reencode` と同時に指定すると無視されるオプション
  - `--device-id`
  - `--fake-capture-device`
  - `--audio-device-id`
- `--input-cmaf` と併用できないオプション
  - `--input-mp4`
  - `--input-mp4-reencode`
  - `--video-codec`
  - `--width`
  - `--height`
  - `--fps`
  - `--no-video`
  - `--clear-key` (入力の暗号化をそのまま配信するため、配信側では暗号化しない)
  - `--emsg-scheme-uri` (入力が既にパッケージされているため、Event Message box を生成しない)
  - `--sap-timeline` (入力が既にパッケージされているため、SAP Type timeline を生成しない)
  - `--stream-mapping` (LOCMAF は `streamMapping` を定義しない)
- `--input-cmaf` と同時に指定すると無視されるオプション
  - `--device-id`
  - `--fake-capture-device`
  - `--gop-duration`
  - `--bitrate`
  - `--audio-device-id`
  - `--audio-bitrate`
  - `--audio-subgroup`
  - `--audio-redundancy`
  - `--datagram-max-size`
- `--input-cmaf-audio` と併用できないオプション
  - `--input-mp4`
  - `--input-mp4-reencode`
  - `--no-audio`
  - `--audio-codec` (codec は CMAF Header の sample entry から決まる)
  - `--clear-key` (入力の暗号化をそのまま配信するため、配信側では暗号化しない)
  - `--emsg-scheme-uri` (入力が既にパッケージされているため、Event Message box を生成しない)
  - `--sap-timeline` (入力が既にパッケージされているため、SAP Type timeline を生成しない)
  - `--stream-mapping` (LOCMAF は `streamMapping` を定義しない)
- `--input-cmaf-audio` と同時に指定すると無視されるオプション
  - `--audio-bitrate`
  - `--audio-device-id`
  - `--audio-redundancy`
  - `--datagram-max-size`
  - `--device-id`
  - `--fake-capture-device`
- `--input-cmaf-audio` だけを指定したときに無視される映像エンコーダ向けのオプション
  - `--video-codec`
  - `--width`
  - `--height`
  - `--fps`
  - `--bitrate`
  - `--gop-duration`
- `--input-cmaf-audio` では、`--audio-subgroup` を指定しても音声は常に subgroup 配送である (受理するが何もしない)

WebTransport 経路 (`--transport wt-h3` / `--transport wt-h2`) は Extended CONNECT でセッションを確立する。
`wt-h3` は tobi-quic を使うため、すべての対応プラットフォームで選べる。
`wt-h2` は reset を `WT_RESET_STREAM` capsule で行うため、MoQ リレーの capsule 対応に依存する。
詳細は [tokio-moq](../tokio-moq/README.md) を参照すること。

QMux 経路 (`--transport qmux`) は experimental である。QMux は TCP + TLS の上で QUIC version 1 のストリームと DATAGRAM を多重化する経路で、UDP が使えない環境向けである。
DATAGRAM は経路での損失を下位の TCP が再送するため起きないが、TCP の再送で遅延が伸びる。QMux は速やかに配送できない DATAGRAM の破棄を許すため、受信側のバッファが溢れると欠落しうる。ピアの `max_datagram_frame_size` か `max_record_size` (QMux は両方と比較する) に `--datagram-max-size` の Object が収まらない場合は接続確立時に警告ログが出る。
詳細は [tokio-moq](../tokio-moq/README.md) を参照すること。

## 購読者からの新しい Group の要求

映像の Group はキーフレームから始まる。そのため Group の途中で視聴を始めた購読者は、次のキーフレームが届くまで映像を表示できない。映像のキーフレーム間隔 (`--gop-duration`) を長くするほど、この待ち時間も長くなる。

購読者は購読を始めるときに、次の Group をできるだけ早く始めるよう要求できる。この要求が `NEW_GROUP_REQUEST` である。moq-pub は要求に応じて `--gop-duration` の境界を待たずにキーフレームを作り、新しい Group を始める。Group の先頭はキーフレームなので、購読者は待たずに映像を見始められる。

moq-pub はこの要求を次のように扱う。

- 映像トラックの PUBLISH と SUBSCRIBE_OK で `DYNAMIC_GROUPS=1` を告知する。これは Group を動的に始められるという意味で、購読者はこれを見て購読中でも REQUEST_UPDATE で要求を送れる
- 要求は SUBSCRIBE と REQUEST_UPDATE のどちらに載っていても受け付ける
- 受け付けるのは映像トラックの購読だけである。値が 0 か、現在の Group より大きい値のときだけ受け付ける。まだ Group を始めていない間は値にかかわらず受け付ける。最初の Group は最初のキーフレームで始まるため、要求はそこで満たされる
- 直前の Group が 300 ms に達するまでは前倒ししない。300 ms に達した後の最初の入力フレームでキーフレームを作る。`--gop-duration` による通常の境界が先に来れば、そこで Group が始まる
- Group ID は publisher が決めるため、要求された値と一致させる必要はない
- `--input-mp4` / `--input-cmaf` のパススルー配信はキーフレームを作れないため、`DYNAMIC_GROUPS` を告知せず、要求も受け付けない

仕様上の扱いは draft-ietf-moq-transport-23 §9.19.19 (NEW_GROUP_REQUEST)、§10.6 (DYNAMIC_GROUPS)、§3.5.1 (Dynamically Starting New Groups) を参照すること。

## 購読者からの FETCH

購読者は、購読より前に publish された Object を FETCH で取得できる。moq-pub は `--cache-duration` の時間窓を上限として映像 / 音声の Object を Group 単位で保持し、FETCH に配る。窓は Group の最初の Object を保持した時刻から測るため、Group の後続の Object は自身の保持から窓を過ぎる前に捨てられることがある (§10.3 は配布できる上限だけを定める)。

moq-pub は FETCH を次のように扱う。

- 保持している Object を要求 range の分だけ 1 本の応答 stream に載せて返す。要求 range は FETCH の `LOCATION_FILTER` で指定され、省略時は track の先頭から publish 済みの Largest Object までになる
- 要求 range の一部が窓を過ぎて捨てられている場合、その範囲を `End of Unknown Range` として返す。捨てた Object は「存在しない」ではなく「不明」であるため、購読者は必要なら後で取得し直せる
- 要求 range の Object を 1 つも保持していない場合も `End of Unknown Range` だけを返す
- 配信中でも、まだ 1 件も Object を publish していない track への FETCH は `REQUEST_INVALID_RANGE` で拒否する (draft-ietf-moq-transport-23 §3.2)。これは `GROUP_ORDER` の対応可否より優先する
- `--cache-duration` と同じ値を Track Property の `MAX_CACHE_DURATION` として PUBLISH と SUBSCRIBE_OK で告知する
- Object を保持している track で `GROUP_ORDER` が Descending の FETCH は、昇順の保持範囲を返せないため `REQUEST_NOT_SUPPORTED` で拒否する
- catalog の FETCH には、従来どおり最後に publish したカタログ 1 件を返す

保持は Group 単位である。時間窓で捨てられるのは古い側だけなので、保持している範囲の内部に欠落はできない。

仕様上の扱いは draft-ietf-moq-transport-23 §3.2 (Fetch)、§3.2.2 (Gaps in a Fetch Stream)、§9.11 (FETCH)、§10.3 (MAX CACHE DURATION)、§11.4 (Fetch Streams) を参照すること。

## 購読者からの SUBSCRIBE_TRACKS

moq-pub は relay から届く `SUBSCRIBE_TRACKS` を受理し、要求された namespace prefix に一致する現在の published track へ `PUBLISH` を返す。

- 要求の prefix が `config.namespace` の先頭フィールド列と一致するとき `REQUEST_OK` を返し、一致しないときは `DOES_NOT_EXIST` で拒否する。0 フィールドの prefix は全 published track を対象にする
- 応答は core が受理した要求にだけ届く `SubscribeTracksReceived` 側で行う。`ClientEvent::Request` の `SUBSCRIBE_TRACKS` は core が自動拒否した要求にも届くため、そちらでは応答しない
- 映像 / 音声 / SAP Type timeline / catalog のうち現在 publish している track へ、`SUBSCRIBE_TRACKS_ID` と購読ごとに新しく採番した Track Alias を載せた `PUBLISH` を送る。Track Alias は受信 `SUBSCRIBE` と同じ採番を使う
- 派生 `PUBLISH` には `SUBSCRIBE_TRACKS` の Parameters から initial subscription parameters を引き継ぎ、`SUBSCRIBE_TRACKS_ID` を追加する (draft-ietf-moq-transport-23 §3.6.2)
- 派生 `PUBLISH` は `PUBLISH_OK` を受けるまで下流の購読リストへ追加せず、Object を送らない。`REQUEST_ERROR` で拒否された派生 `PUBLISH` は下流へ追加せず、既存の購読の配信を止めない
- peer が派生 `PUBLISH` の request stream を FIN / RESET_STREAM で終端した場合は、当該購読の writer を閉じて送出を止める
- `Session::send_publish` の記録前検証で失敗した場合だけ `PUBLISH_SKIPPED` を送る。Track Namespace Suffix は `config.namespace` から要求 prefix を除いた残りになる
- 同じ要求で同じ track を二重に `PUBLISH` せず、送信済みと skipped を要求ごとに記録する
- 接続中に追加した動的 track が Established になると、active な `SUBSCRIBE_TRACKS` の prefix に一致する要求へ `SUBSCRIBE_TRACKS_ID` 付きの派生 `PUBLISH` を送る。Pending の track へは送らない
- track が終了したら、その track から派生したすべての `PUBLISH` 購読の open な送信 stream と datagram を止め、各購読へ `PUBLISH_DONE(TRACK_ENDED)` を送って下流購読リストから外す。`PUBLISH_OK` 前の Pending(Publisher) の派生購読にも `PUBLISH_DONE` を送る
- `SubscribeTracksUpdated` で累積パラメータと prefix を反映する。prefix 更新で新しく一致した track へ派生 `PUBLISH` を送り、既に `PUBLISH` した track は再送しない。`PAUSED` は既存の派生購読の送出対象を変えず、以後に追加する track の派生 `PUBLISH` に累積値として載せる
- `SubscribeTracksTerminated` で要求状態を破棄し、`MoqtClient::forget_track_subscription` を呼ぶ。既に確立した派生 `PUBLISH` 購読と Pending(Publisher) の派生購読は維持する
- session 移行後は旧 session の `SUBSCRIBE_TRACKS` 状態を破棄し、新しい session の `SUBSCRIBE_TRACKS` を待つ。固定 track は新しい要求へ派生 `PUBLISH` を送り、動的 track は呼び出し側が再追加した track へ追随する
- moq-pub は SETUP で `MAX_FILTER_RANGES=16` を宣言する。TRACK_PROPERTY_FILTER 付きの
  `SUBSCRIBE_TRACKS` とその REQUEST_UPDATE を受理し、通過する Track にだけ派生 PUBLISH を送る。
  通過しない Track には PUBLISH も PUBLISH_SKIPPED も送らない。Length 0 のフィルタ削除は
  フィルタなしとして扱う
- Range Filter 付きの catalog FETCH と media FETCH は `REQUEST_NOT_SUPPORTED` で拒否し、
  catalog / media の fill fetch は reset で拒否する。受信 SUBSCRIBE と REQUEST_UPDATE の
  Object 系 Range Filter は Session が評価する

仕様上の扱いは draft-ietf-moq-transport-23 §9.17 (SUBSCRIBE_TRACKS)、§9.19.21 (SUBSCRIBE_TRACKS_ID Parameter)、§9.8 (PUBLISH)、§9.18 (PUBLISH_SKIPPED) を参照すること。

## ログ

環境変数 `RUST_LOG` でログレベルを制御できる。未設定の場合の既定は `error` である。QMux が experimental である旨などの警告ログを見るには `RUST_LOG=warn` 以上を指定する。

```bash
RUST_LOG=debug cargo run -p moq-pub -- --url moqt://127.0.0.1:4443 --namespace moq-example --fake-capture-device
```
