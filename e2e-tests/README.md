# E2E テスト

実際の MoQ リレーを介した publish / subscribe の往復と、デコード完了までの端末間遅延を
検証する E2E テストです。

`moq-pub` と `moq-sub` の lib API を使い、publisher と subscriber のパイプラインを同一プロセス内で起動します。バイナリを起動してログを照合する方法は取らず、判定はチャネルで受け取るフレームと MP4 の実体で行います。

実際の MoQ リレーを使うテストは次の 21 件です。ほかに、リレーを必要としない補助テストが 7 件あります。

- `publish_and_subscribe_roundtrip`：映像を subgroup stream で配信し、購読側でデコードして MP4 へ保存するまでを検証する
- `publish_and_subscribe_publisher_reconnect_roundtrip`：`--subscribe-tracks` を指定した購読側が、live の映像と音声を配信する publisher の停止・再接続後も新しい PUBLISH へ引き継いで映像と音声を受信し、PTS が単調に進んで MP4 への録画が継続することを検証する
- `publish_and_subscribe_audio_datagram_roundtrip`：音声を datagram で配信し (`moq-pub` の既定 (音声は datagram 配送))、購読側でデコードして MP4 へ保存するまでを検証する
- `publish_and_subscribe_audio_fanout_roundtrip`：途中参加した subscriber と先に参加した subscriber に同じ音声 Object が届き、先に参加した側が離脱しても残った側の受信が続くことを検証する
- `publish_and_subscribe_audio_redundancy_roundtrip`：音声を `--audio-redundancy 2` (同じ Object を 2 回送る) で配信し、購読側が 2 回目を捨てて同じ音を 2 回鳴らさないこと (PTS が厳密に進むこと) を検証する
- `publish_and_subscribe_audio_resubscribe_roundtrip`：唯一の subscriber が離脱したあと、publisher を再起動せずに、別の subscriber が同じ音声を再購読できることを検証する
- `publish_and_subscribe_locmaf_roundtrip`：`--input-cmaf` で LOCMAF packaging の映像を配信し、購読側で LOCMAF Object を CMAF chunk に再構成してデコードし、MP4 へ保存するまでを検証する
- `publish_and_subscribe_protected_locmaf_roundtrip`：CENC で保護された LOCMAF の映像を配信し、購読側で fragmented MP4 へ `senc` / `saiz` / `saio` / `tenc` / `pssh` を引き継いで保存するまでを検証する (保護 track は再生しない)
- `publish_and_subscribe_live_locmaf_clearkey_audio_roundtrip`：ライブ入力の LOCMAF 音声を ClearKey で暗号化して配信し、購読側が `--clear-key` で復号してデコード / 録画できることを検証する。録画した fragmented MP4 が `senc` / `tenc` / `pssh` を持ち、sample が受信した暗号文のままであることを併せて検証する
- `publish_and_subscribe_live_locmaf_clearkey_video_roundtrip`：ライブ入力の LOCMAF 映像を VP9 でエンコードし、ClearKey で暗号化して配信する。購読側が `--clear-key` で復号してデコード / 録画できることを検証する。録画した fragmented MP4 が `senc` / `tenc` / `pssh` を持ち、sample が受信した暗号文のままであることを併せて検証する
- `publish_and_subscribe_locmaf_audio_roundtrip`：`--input-cmaf-audio` で LOCMAF packaging の音声を配信し、購読側でデコードして再生・MP4 へ保存するまでを検証する
- `publish_and_subscribe_protected_locmaf_audio_roundtrip`：CENC で保護された LOCMAF の音声を配信し、購読側で fragmented MP4 へ `senc` / `saiz` / `saio` / `tenc` / `pssh` を引き継いで保存するまでを検証する (保護 track は再生しない)
- `publish_and_subscribe_locmaf_av_roundtrip`：`--input-cmaf` と `--input-cmaf-audio` を併用し、LOCMAF packaging の映像と音声を 1 つのカタログで配信して、購読側で両方を再生・録画できることを検証する
- `publish_and_subscribe_cmaf_roundtrip`：`--packaging cmaf` で cmaf packaging の映像と音声を配信し、購読側で Object の `moof` + `mdat` を分割して復号し、MP4 へ保存するまでを検証する
- `publish_and_subscribe_cmaf_clearkey_roundtrip`：ライブ入力の cmaf 映像 (VP9) と音声 (Opus) を `--packaging cmaf --clear-key` で暗号化して配信し、購読側が `--clear-key` で復号して両方をデコードできること、保護された cmaf が fragmented MP4 に録画され sample entry (`Encv` / `Enca`)、PSSH、sample の暗号化情報を保持することを検証する
- `publish_and_subscribe_cmaf_sap_timeline_roundtrip`：`--packaging cmaf --sap-timeline` で SAP Type timeline 付きの catalog を配信し、購読側が timeline track を自動購読しつつ映像と音声をデコードし MP4 へ保存できることを検証する。timeline track の `packaging=eventtimeline`、`eventType=org.ietf.moq.cmsf.sap`、`depends=[video]`、`isLive=true` を確かめる
- `publish_and_subscribe_clearkey_with_pssh_roundtrip`：ClearKey の `pssh` を持つ保護された LOCMAF の映像を
  `--drm-la-url` 付きで配信し、catalog track を購読して `contentProtections` (カタログの `systemID` は
  `e2719d58-a985-b3c9-781a-b030af78d30e`、入力 PSSH は Common SystemID
  `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) を、録画した MP4 の `schm` / `tenc` を入力と比べる
- `publish_and_subscribe_clearkey_without_pssh_roundtrip`：`pssh` を持たない保護された LOCMAF の映像を `--drm-system clearkey` と `--drm-la-url` 付きで配信し、カタログの `pssh` が Common SystemID `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` で `tenc.default_kid` から合成した version 1 の PSSH box であることを確かめる
- `publish_and_subscribe_widevine_roundtrip`：Widevine の `pssh` を持つ保護された LOCMAF の映像を `--drm-la-url` 付きで配信し、カタログの `pssh` が入力の box を再エンコードした値であることを確かめる
- `publish_and_subscribe_fairplay_with_pssh_roundtrip`：FairPlay の `pssh` を持つ保護された LOCMAF の映像を `--drm-cert-url` 付きで配信し、カタログの FairPlay の entry が `certURL` と入力の `pssh` を持つことを確かめる
- `publish_and_subscribe_fairplay_without_pssh_roundtrip`：FairPlay の `pssh` を持たない保護された LOCMAF の映像を `--drm-cert-url` 付きで配信し、`pssh` を持たない FairPlay の entry ができることを確かめる

基本の往復テストで検証する内容は次の 6 点です。購読者の参加や離脱を扱う 2 件は、
遅延や録画ではなく、[購読者の変化に伴う音声受信の継続](#購読者の変化に伴う音声受信の継続) を検証します。
`publish_and_subscribe_locmaf_roundtrip` / `publish_and_subscribe_locmaf_audio_roundtrip` /
`publish_and_subscribe_live_locmaf_clearkey_audio_roundtrip` /
`publish_and_subscribe_live_locmaf_clearkey_video_roundtrip` /
`publish_and_subscribe_locmaf_av_roundtrip` / `publish_and_subscribe_cmaf_roundtrip` /
`publish_and_subscribe_cmaf_clearkey_roundtrip` / `publish_and_subscribe_cmaf_sap_timeline_roundtrip` /
`publish_and_subscribe_publisher_reconnect_roundtrip` は
端末間遅延の p95 を検証しません (時刻がメディア時刻のテストと、復号・再生の継続だけを確認するテストを含みます)。
CMSF の DRM の 6 テストはこれらに加えて、catalog track を購読して `MsfCatalogDocument` の
`contentProtections` を入力の `pssh` / `tenc` と比べ、録画した MP4 の `sinf` の `schm` と `schi.tenc` が
入力と一致することを検証します。ClearKey のテストでは、カタログの `drmSystem.systemID` が
`e2719d58-a985-b3c9-781a-b030af78d30e` であり、PSSH box の system ID は Common SystemID
`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` であることを区別して検証します。
`publish_and_subscribe_cmaf_clearkey_roundtrip` は映像と音声を復号してデコードできることと、
保護された cmaf が fragmented MP4 に録画されることを検証します。

1. publisher のパイプラインが SETUP と PUBLISH を完了する
2. subscriber のパイプラインが catalog を取得して SUBSCRIBE を完了する (最初のフレームが publisher の生成するパラメータでデコードできること)
3. subscriber がデコード済みのフレームを継続して受け取る (5 秒間で映像は 30 フレーム以上、音声は 50 フレーム以上。配信の終了間際まで届き、音声は PTS が 1 秒以上進むこと。冗長化した音声のテストでは、さらに PTS が厳密に進むこと = 同じ Object を 2 回鳴らさないこと)
4. subscriber がデコードしたフレームの端末間遅延 (publisher の capture からデコード完了まで) の p95 が 1 秒以下である (映像と音声のそれぞれ)
5. subscriber が書き出した MP4 が 0 バイトより大きい (保護された cmaf も fragmented MP4 に録画される)
6. どちらのパイプラインも shutdown で正常終了する

ライブ LOCMAF の ClearKey の 2 テストは 5 に加えて、録画した fragmented MP4 を
`read_recorded_fmp4` で読み戻し、次の点を検証します。

- init segment に ClearKey の `pssh` と `tenc` があり、`pssh` の system ID が Common SystemID `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`、`schm.scheme_type` が `cenc` である
- 各 sample に `senc` の per-sample IV があり、映像は subsample map を、音声は full-sample 暗号化を持つ
- 鍵を渡さない subscriber の録画と、同じ per-sample IV を持つ sample の data が一致する (復号したデータで録画を書き換えていない)

## 購読者の変化に伴う音声受信の継続

音声を datagram で配信したまま、同じ namespace の購読者を増減させます。
購読者の起動や停止を待つ間にチャネルに溜まった音声を数えないよう、各操作の完了後に
publisher が収録した音声だけを、壁時計の PTS で判別します。

- 途中参加後は、2 つの subscriber で位置 (`group_id` / `object_id`) と PTS が一致する Object を 5 秒間に 50 個以上受信することを確認します。片方だけで datagram が欠落する場合があるため、すべての Object の一致は求めません
- 先に参加した側の離脱後と、全員の離脱後に再購読した場合も、5 秒間に新しい Object を 50 個以上受信し、最後の 1 秒間にも届くことを確認します

## 再接続の検証

`publish_and_subscribe_publisher_reconnect_roundtrip` は、publisher を停止して同じ namespace /
track で起動し直したあとも、`--subscribe-tracks` を指定した subscriber が再生と録画を続ける
ことを検証します。実行にはほかの E2E テストと同じく `MOQT_E2E_URL` が必要です。

- publisher 2 の起動は 25 秒の期限で 1 秒ごとに再試行し、publisher 1 の停止と relay の所有解放を
  待ちます。待ちの上限は moq-sub の QUIC の idle timeout (30 秒) より短くしています。
- publisher 1 を停止したあと、2 秒間フレームが届かなくなるまでフレームチャネルを drain し、
  最後の映像 `timestamp_us` と音声 `pts_us` を記録します。
- publisher 2 の起動後、記録した値より大きい映像 `timestamp_us` と音声 `pts_us` のフレームを
  受信し、PTS が巻き戻らず、subscriber のパイプラインが終了していないことを確認します。
- publisher 1 停止時点と publisher 2 のフレーム受信後で MP4 のサイズを比べ、再接続後も録画が
  継続していることを確認します。
- relay が publisher の再接続後に新しい PUBLISH を下流へ送る必要があります。

## 遅延の検証

publisher の capture から subscriber のデコード完了までの端末間遅延を、映像と音声の
それぞれで測ります。p95 が 1 秒以下であることを確認します。

- moq-pub は live capture の Timestamp を壁時計 (Unix epoch マイクロ秒) に換算して
  Object に載せます。moq-sub は映像フレームの Timestamp と種類、音声フレームの復号完了
  時刻と Timestamp を公開します。
- publisher と subscriber は同一プロセスで動くため、同じ壁時計で差を取れます。映像は
  受信側でフレームを受け取った時刻から Timestamp を引いた値、音声は復号完了時刻から
  Timestamp を引いた値です。
- これは publisher の encode から relay を経て subscriber の decode までの遅延です。
  再生側の `targetLatency` (既定 200 ms) と SDL での表示、音声出力は含みません。
  再生の遅延はこのテストでは測れません。
- 購読より前の Object は購読境界で落ちるため、対象は live のフレームだけです。1 フレームだけ
  遅れたフレームで落とさないよう、最大値ではなく p95 で判定します。
- 1 秒は CI の relay とネットワークの揺らぎを見込んだ上限です。遅延の増加傾向は判定しません
  (5 秒間の受信における p95 だけを見ます)。

Track Namespace は実行ごとに一意な値を使うため、同じ MoQ リレーを同時に使う実行とは混ざりません。

## ローカルでの実行

実際の MoQ リレーが必要なため、通常の `cargo test` では実行しません (`#[ignore]` を付けています)。接続先の URL は環境変数で渡します。ホスト名はリポジトリに残さないでください。

```console
$ MOQT_E2E_URL=moqt://<HOST>/ cargo test -p e2e-tests -- --ignored
running 21 tests
test publish_and_subscribe_audio_datagram_roundtrip ... ok
test publish_and_subscribe_audio_fanout_roundtrip ... ok
test publish_and_subscribe_audio_redundancy_roundtrip ... ok
test publish_and_subscribe_audio_resubscribe_roundtrip ... ok
test publish_and_subscribe_cmaf_clearkey_roundtrip ... ok
test publish_and_subscribe_cmaf_roundtrip ... ok
test publish_and_subscribe_cmaf_sap_timeline_roundtrip ... ok
test publish_and_subscribe_clearkey_with_pssh_roundtrip ... ok
test publish_and_subscribe_clearkey_without_pssh_roundtrip ... ok
test publish_and_subscribe_fairplay_with_pssh_roundtrip ... ok
test publish_and_subscribe_fairplay_without_pssh_roundtrip ... ok
test publish_and_subscribe_live_locmaf_clearkey_audio_roundtrip ... ok
test publish_and_subscribe_live_locmaf_clearkey_video_roundtrip ... ok
test publish_and_subscribe_locmaf_audio_roundtrip ... ok
test publish_and_subscribe_locmaf_av_roundtrip ... ok
test publish_and_subscribe_locmaf_roundtrip ... ok
test publish_and_subscribe_protected_locmaf_audio_roundtrip ... ok
test publish_and_subscribe_protected_locmaf_roundtrip ... ok
test publish_and_subscribe_publisher_reconnect_roundtrip ... ok
test publish_and_subscribe_roundtrip ... ok
test publish_and_subscribe_widevine_roundtrip ... ok
```

自己署名証明書を使う relay への接続は、システムルートストアで検証できないため失敗します。
その場合は `MOQT_E2E_INSECURE=1` を設定し、publisher / subscriber に `--insecure` を渡します
(証明書検証をスキップするための開発用の指定です)。公開 CA の証明書を使う relay では設定
しないでください。

```console
$ MOQT_E2E_INSECURE=1 MOQT_E2E_URL=moqt://<HOST>/ cargo test -p e2e-tests -- --ignored
running 21 tests
test publish_and_subscribe_audio_datagram_roundtrip ... ok
test publish_and_subscribe_audio_fanout_roundtrip ... ok
test publish_and_subscribe_audio_redundancy_roundtrip ... ok
test publish_and_subscribe_audio_resubscribe_roundtrip ... ok
test publish_and_subscribe_cmaf_clearkey_roundtrip ... ok
test publish_and_subscribe_cmaf_roundtrip ... ok
test publish_and_subscribe_cmaf_sap_timeline_roundtrip ... ok
test publish_and_subscribe_clearkey_with_pssh_roundtrip ... ok
test publish_and_subscribe_clearkey_without_pssh_roundtrip ... ok
test publish_and_subscribe_fairplay_with_pssh_roundtrip ... ok
test publish_and_subscribe_fairplay_without_pssh_roundtrip ... ok
test publish_and_subscribe_live_locmaf_clearkey_audio_roundtrip ... ok
test publish_and_subscribe_live_locmaf_clearkey_video_roundtrip ... ok
test publish_and_subscribe_locmaf_audio_roundtrip ... ok
test publish_and_subscribe_locmaf_av_roundtrip ... ok
test publish_and_subscribe_locmaf_roundtrip ... ok
test publish_and_subscribe_protected_locmaf_audio_roundtrip ... ok
test publish_and_subscribe_protected_locmaf_roundtrip ... ok
test publish_and_subscribe_publisher_reconnect_roundtrip ... ok
test publish_and_subscribe_roundtrip ... ok
test publish_and_subscribe_widevine_roundtrip ... ok
```

既定のビルドは tobi-quic である。WebTransport over HTTP/3 (`wt-h3`) も同じビルドで試せる。

```console
$ MOQT_E2E_TRANSPORT=wt-h3 MOQT_E2E_URL=moqt://<HOST>/ \
    cargo test -p e2e-tests -- --ignored
```

## 環境変数

| 変数 | 既定 | 内容 |
| --- | --- | --- |
| `MOQT_E2E_URL` | (必須) | 接続先 URL (`moqt://host[:port]/path`) |
| `MOQT_E2E_TRANSPORT` | `quic` | トランスポート (`quic` / `wt-h3` / `wt-h2`)。`wt-h3` は tobi-quic を使うため、すべての対応プラットフォームで選べる |
| `MOQT_E2E_INSECURE` | (未設定) | `1` を指定すると publisher / subscriber に `--insecure` を渡す (relay が自己署名証明書を使う場合だけ設定する) |
| `MOQT_E2E_KEEP` | (未設定) | `1` を指定すると受信した MP4 を残す (残した場所は `--nocapture` を付けたときに表示される) |

`MOQT_E2E_URL` が未設定の場合は、何が必要かを示すメッセージでテストが失敗します。受信した MP4 は一時ディレクトリ (OS の一時ディレクトリ配下の `moqt-e2e-<PID>/subscriber.mp4`) に置き、終了時に削除します。

QMux 経路 (`qmux`) は対象外です。これらのテストは実リレーを介するため、`MOQT_E2E_TRANSPORT` は `quic` / `wt-h3` / `wt-h2` のままにしています。

## CI

`.github/workflows/e2e-test.yml` がこのテストを実行します。接続先は `secrets.TEST_MOQT_URI`、
トランスポートは `vars.TEST_MOQT_TRANSPORT` から渡し、`secrets.TEST_MOQT_URI` が未設定の
場合は relay を必要とする 21 件のテストを実行しません (fork からの PR など)。relay を必要としない
テストと fmt / clippy は secret の有無にかかわらず実行します。relay が自己署名証明書を使う
場合は `vars.TEST_MOQT_INSECURE` に `1` を設定します。公開 CA の証明書を使う場合は設定しません
(未設定のままにします)。

crates 配下の moq-pub / moq-sub は macOS の Video Toolbox / CoreAudio 経路を検証するため、runner は `xcode-27` を使います (ci-client.yml と同じ)。
