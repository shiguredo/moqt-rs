# Bytes クレート利用候補の監査

## 目的

`moqt-rs` と workspace の各 crate で、`Vec<u8>` のままにしているバイト列のうち `Bytes` に寄せるべきものを洗い出す。メディア payload の Bytes 化は完了しているため、ここでは残る `Vec<u8>` を役割ごとに分類し、優先度と判断理由を整理する。

## 判断の基準

- 共有・保持する不変のバイト列は `Bytes` にする。
- 構築・変更する作業バッファは `Vec<u8>` または `BytesMut` にする。
- wire エンコードの出力は `Vec<u8>` のままにし、送信 API も `Vec<u8>` を受け取る。tobi-quic の境界では所有権を渡して `Bytes` にする (`Bytes::from(Vec<u8>)` は割り当てを引き継ぐ)。WebTransport over HTTP/2 は容量が実長と一致すれば `Bytes::from`、異なれば `shrink_to_fit` で実長へ寄せ、縮まない場合だけ `Bytes::copy_from_slice`。QMux / Prefetched は `Bytes::copy_from_slice`。
- 小さなメタデータは、共有頻度とサイズを計測してから判断する。`Bytes::clone` は 1 KiB 付近では `Vec<u8>::clone` より遅い。
- transport や暗号処理の API が `Vec<u8>` を要求する場合は、境界で変換する。型の統一のために内側の API まで変えない。

## すでに Bytes になっている範囲

- `DecodeBuffer`、`SubgroupStreamDecoder::try_read_payload`、`FetchStreamDecoder::try_read_payload`
- `LocmafChunk::mdat_payload`、`LocmafGenBox::payload`、`LocmafObject` の payload
- `CachedObject::payload`、`PendingSubgroupBuffer` のチャンク（`CachedObject::properties_data` は `Vec<u8>`）
- `moq-sub` の録画 sample（映像と CMAF / LOCMAF の音声は `Bytes`、LOC 音声は `Vec`）、`AacDecoder` の要求、LOCMAF / CMAF の受信 sample（映像・音声とも `Bytes`）
- `moq-pub` の `EncodedFrame`、`BufferedCmafSample`、`MediaCache` の呼び出し
- `tokio-moq` の `RecvChunk::Data`（QUIC と WebTransport over HTTP/3 は tobi-quic の `Bytes` をそのまま渡し、WebTransport over HTTP/2 は実長ちょうどに寄せる）
- `tokio-moq` の datagram API (`StreamHandle::send_datagram` / `recv_datagrams`)、`moq-sub` の `deferred_datagrams` / `Datagrams`

## 実装して計測した候補

この節の候補は実際に `Bytes` 化して計測し、結果に応じて keep / revert した。詳細は「実装と計測の結果」を参照する。

### 1. `moq-pub` の動的 Track Object

- 対象: `crates/moq-pub/src/pipeline.rs` の `TrackObject::payload`
- 現在: `Vec<u8>`
- 判断: 計測の結果、`Vec<u8>` のままにする。
- 理由: `TrackObject` は `handle_track_object` で 1 Object ごとに `Bytes::from` でゼロコピーに移してから送るため、`SubgroupWriter` は Object ヘッダと payload を別々の `Bytes` のまま vectored send で送れる。`TrackObject::payload` 自体を `Bytes` にしても、この 1 回の変換 (約 5 ns) がなくなるだけである。datagram 組み立ては datagram フレーム全体を 1 つの `Bytes` にする必要があり、payload を内部バッファへコピーする処理は残る。
- 注意: `TrackObject` は `moq-pub` の公開 API であり、`Bytes` にすると利用側の変更範囲が広がる。`SubgroupWriter` は `SendStream::send_chunks` で Object ヘッダと payload を連結せずに送る。

### 2. datagram 経路

- 対象: `crates/tokio-moq/src/transport.rs` の `send_datagram` / `recv_datagrams`、
  `src/stream/datagram.rs` の `ObjectDatagram::properties_data`、
  `src/session/data.rs` の `send_object_datagram` / `recv_datagram`、
  `crates/moq-sub/src/pipeline/datagram.rs` の `deferred_datagrams`、
  `crates/moq-sub/src/pipeline/migration.rs` の `Datagrams`
- 現在: transport と `moq-sub` の境界は `Bytes`。`ObjectDatagram::properties_data` と `Session` の datagram 処理は `Vec<u8>` のままである。
- 判断: tobi-quic が datagram を `Bytes` で送受信するようになったため、transport の datagram API と `moq-sub` の待機バッファを `Bytes` にした。
- 理由: tobi-quic の `receive_datagram` は `Bytes` を返し、`send_datagram_wait` は `Bytes` を受け取る。`Vec<u8>` のまま境界で変換すると、受信では `to_vec` のコピーが増え、送信では `Bytes::copy_from_slice` のコピーが残る。`Bytes::from(Vec<u8>)` は割り当てを引き継ぐため、WebTransport / QMux の `Vec` もコピーせずに `Bytes` にできる。
- 注意: `moq-sub` の音声 datagram 配送は、CMAF 音声の互換経路が payload を `Bytes::copy_from_slice` で写し、
  LOC 音声は `deliver_slice` でスライスのまま渡す。`ObjectDatagram::decode` は `&[u8]` のままであるため、
  このコピーは残る。以前の計測では小さい音声 payload で `Bytes::from(Vec<u8>)` と `slice` のオーバーヘッドが
  コピー削減を上回ったが、今回は tobi-quic の API が `Bytes` に変わったことに追従し、transport 境界の
  コピーをなくすことを優先した。

### 3. `tokio-moq` の prefetched prefix

- 対象: `crates/tokio-moq/src/transport.rs` の `RecvStream::Prefetched::prefix`
- 現在: `Vec<u8>`
- 判断: 計測の結果、1 KiB 以下で性能が下がるため revert した。4 KiB 以上では速い。
- 理由: `receive_chunk` が prefix の残りを `Bytes::copy_from_slice` で写している。prefix を `Bytes` にすると、残りを `slice` で共有できる。
- 注意: SETUP 完了前に到着したデータストリームの先頭に限られる経路であり、効果は小さい。

## 計測してから判断する候補

### 認可トークンとキャッシュ

- 対象: `src/message_parameter/authorization_token.rs` の `AuthorizationToken::Register` / `UseValue`、`src/session/auth_token_cache.rs` の `AuthTokenCache`、`src/moqt_uri.rs` の `ServerUrl::cat_tokens`、`src/msf/uri.rs` の `decode_cat_token`、`src/msf.rs` の `MsfAuthInfo::cat_token_value`
- 現在: `Vec<u8>` または `Vec<Vec<u8>>`
- 観察:
  - `crates/tokio-moq/src/moqt_client.rs` の `authorization_parameter` は、要求ごとに `AuthorizationToken` を clone する。
  - `src/session/core.rs` の認可トークン検証は、alias 解決の overlay と `seen` 集合へ token value を clone する。
  - `src/moqt_uri.rs` の `parse_cat_tokens` は、重複除去の `HashSet` へ token を clone する。
  - `src/msf.rs` の `cat_token_value` は Base64 をデコードした `Vec` を返し、`AuthorizationToken::cat_use_value` がさらに `Vec` へコピーする。
- 判断: 計測してから決める。現時点では明確に Bytes にすべきとは言えない。
- 理由: テストベクタの CAT トークンは 110〜287 文字程度で、Base64 で包まれた COSE トークンはデコード後 82〜180 バイト程度だった。このサイズは `Vec<u8>::clone` と `Bytes::clone` の交点 (約 1 KiB から 2 KiB) より小さい。実トークンが DPoP や JWK を含んで大きくなる場合や、`CatToken` の decode を Bytes で共有する場合は、Bytes の方が有利になる。
- 注意: `AuthTokenCache` 自体は本番で clone されていない。Bytes 化の効果は、トークン value の clone 回数と実トークンのサイズ分布で決まる。先に計測すべきである。

### Track Namespace と track name

- 対象: `src/message/common.rs` の `TrackNamespace`、`src/message.rs` の `track_name`、`src/session/types.rs` のイベント、`src/session/core.rs` の subscription map、`src/msf.rs` の `TrackKey`
- 現在: `Vec<Vec<u8>>` または `Vec<u8>`
- 判断: 原則 `Vec<u8>` のままでよい。名前の clone が性能問題になったら、別 issue で `Bytes` の newtype を検討する。
- 理由: 名前は一般に小さく、session のキーやイベントで clone されるが、1 KiB 未満では `Bytes::clone` の方が遅い。公開 API の変更範囲も広い。
- 注意: `TrackNamespace` は `HashMap` / `BTreeSet` のキーとして使われる。`Bytes` は Hash / Ord を実装するため置き換え自体は可能だが、名前のサイズ分布を測ってから判断する。

### property の値

- 対象: `src/loc.rs` の `LocPropertyValue::Bytes`、`src/track_properties.rs` の `TrackPropertyValue::Bytes`、`src/object_properties.rs` の `ObjectPropertyValue::Bytes`
- 現在: `Vec<u8>`
- 判断: 原則 `Vec<u8>` のままでよい。property の clone が性能問題になったら、個別に `Bytes` を検討する。
- 理由: video config、audio config、その他の property はメタデータであり、映像フレームのような大きい payload ではない。`LocProperties` / `TrackProperties` の clone はあるが、encode 時に property 値を wire へ書くコピーは別に残る。
- 注意: `LocPropertyValue::Bytes` を `Bytes` にすると、`LocProperties::decode` を `Bytes` 入力にする必要があり、`LocProperties` を使う多数の API とテストに波及する。

### MSF の生 JSON

- 対象: `src/msf.rs` の `MsfAuthInfo::value_raw`、`MsfEventTimelineEntry::data_raw`
- 現在: `Vec<u8>`
- 判断: 計測してから判断する。カタログやタイムラインの clone が性能問題になる場合だけ Bytes にする。
- 理由: これらは JSON の生バイト列であり、大きな値を含み得る。一方で、MSF の decode / encode は JSON の構築や走査を伴い、Bytes にしてもその処理全体は変わらない。`MsfCatalogDocument` は Clone だが、本番の clone 頻度は未計測である。

### C4M のトークンと COSE

- 対象: `src/c4m/cat.rs` の `CatToken` の `raw` / `protected` / `payload` / `signature` / `signing_input`、`src/c4m/cose.rs` の `CoseSign1` / `CoseMac0`
- 現在: `Vec<u8>`
- 判断: 別 issue で検討する。今回の Bytes 化の対象にはしない。
- 理由: 認証トークンや COSE のバイト列は暗号処理の入力であり、変更にはセキュリティ面の確認が必要である。テストベクタのトークンは小さく、`CatToken` 自体は本番で clone されていない。`AuthorizationToken` を Bytes にして `CatToken::decode_moqt_auth_token` を Bytes 入力にするなら、raw と payload の共有でコピーを減らせる可能性があるが、C4M の API とテストを広く変えることになる。

### 制御メッセージの長さ付きパラメータ

- 対象: `src/message_parameter.rs` の `MessageParameterValue::LengthPrefixed`、`src/parameter.rs` の `SetupOptionValue::Bytes`
- 現在: `Vec<u8>`
- 判断: 原則 `Vec<u8>` のままでよい。大きなパラメータが clone されていると計測で分かった場合だけ Bytes にする。
- 理由: 制御メッセージのパラメータは種類が多く、サイズも小さいものが中心である。`MessageParameters` の clone はあるが、Bytes にしてもエンコード処理は `Vec<u8>` へ書く必要がある。

## Vec のままにするもの

- `src/stream/encoder.rs`、`src/stream/subgroup.rs`、`src/stream/fetch.rs`、`src/message.rs` の
  `&mut Vec<u8>` と `Result<Vec<u8>, _>`: wire エンコードの構築バッファ。`SendStream::send` は
  `Vec<u8>` を受け取り、QUIC / WebTransport over HTTP/3 の境界で `Bytes::from` により割り当てを
  引き継いで `Bytes` にする。`SubgroupWriter` は Object ヘッダと payload を別々の `Bytes` のまま
  `SendStream::send_chunks` へ渡す。
- `src/stream/subgroup.rs` の `SubgroupObject::decode` と `src/stream/fetch.rs` の `FetchStreamObject::decode` が返す properties の `Option<Vec<u8>>`: 低レベルのワイヤパーサ。上位の `SubgroupStreamDecoder` / `FetchStreamDecoder` も `Option<Vec<u8>>` のまま保持する。
- `crates/moq-pub/src/mp4.rs` の `Mp4VideoReader::data`、`crates/moq-pub/src/mp4/reencode.rs` の `Mp4ReencodeReader::data`、`crates/moq-pub/src/cmaf.rs` の `CmafReader::data`: ファイル全体の入力バッファ。所有権を読者側に持つ。
- `crates/moq-pub/src/mp4.rs` の `VideoSample::data`: ファイルから demux した sample。`EncodedFrame::data` へ移すときに `Vec` から `Bytes` へゼロコピーで変換している。
- `crates/moq-pub/src/mp4/reencode.rs` の `ReencodeSample::data`: 再エンコード用の入力 sample。デコーダへスライスで渡し、clone 共有しないため `Vec` のままにする。
- `crates/moq-sub/src/decoder.rs` と `crates/moq-codec/src/lib.rs` の `y` / `u` / `v`: 復号済みの映像プレーン。デコーダが書き込む可変バッファ。
- `crates/moq-sub/src/pipeline/track.rs` の `decrypt` の戻り値: 復号処理が新しく作る sample データ。復号器へはスライスで渡す。
- `crates/moq-pub/src/pipeline.rs` の `TrackSpec::track_name`、`crates/moq-pub/src/encoder.rs` の `video_config`、`crates/moq-sub/src/mp4.rs` の `VideoSample::config`、`crates/moq-sub/src/locmaf.rs` の `video_config`: 設定や名前のメタデータ。
- `crates/moq-cenc/src/cenc.rs` の `SampleEncryption::iv`、`crates/moq-codec/src/emsg.rs` の `message_data`、`src/locmaf.rs` の `LocmafCenc` の IV 類: 暗号・イベントのメタデータ。
- `crates/tokio-moq/src/webtransport_h2.rs` の内部送信バッファと受信データ、`crates/tokio-moq/src/qmux.rs` の受信バッファ: 下位 transport が `Vec` / `&mut [u8]` を要求する境界。`webtransport_h3.rs` の送受信は tobi-quic の `Bytes` を使うため、`Vec` のままにするのは内部の組み立てバッファだけである。
- `crates/tokio-moq/src/moqt_client.rs` の `send_goaway` の URI、`subscription_track_name`: 制御メッセージのメタデータ。

## 実装と計測の結果

計測は [bytes-payload.md](bytes-payload.md) と同じく criterion 0.8.2、AMD Ryzen 9 9955HX、release ビルドで行った。絶対値は実行環境の負荷で変動するため、同じ計測内の相対比較を見る。

### datagram 経路

transport の `recv_datagrams`、`ObjectDatagram` の payload 配送、`moq-sub` の datagram 配送を `Bytes` に変えて計測した。旧実装は受信した `Vec<u8>` から payload を `Bytes::copy_from_slice` し、新実装は `Vec<u8>` を `Bytes` に移してから `slice` する。

2 回の計測で、100 B の payload は旧実装が 21.8〜26.8 ns、新実装が 33.1〜33.4 ns だった。4 KiB では旧実装が 167.7〜324.0 ns、新実装が 59.2〜88.3 ns だった。200 B から 1 KiB は同等から数 ns の差で、サイズによって有利不利が分かれた。

音声 datagram は 100〜400 B 程度が中心であり、小さい payload ではコピーをなくしても `Bytes::from(Vec<u8>)` と `slice` のオーバーヘッドの方が大きい。このため、datagram 経路の `Bytes` 化は revert し、`Vec<u8>` のままにした。

その後 tobi-quic がストリームと datagram を `Bytes` で送受信する API に変わったため、transport の
`send_datagram` / `recv_datagrams` と `moq-sub` の `deferred_datagrams` / `Datagrams` を `Bytes` にした。
tobi-quic の `receive_datagram` は `Bytes` を返し、`send_datagram_wait` は `Bytes` を受け取るため、
`Vec<u8>` のままだと境界で `to_vec` / `Bytes::copy_from_slice` のコピーが増える。WebTransport / QMux の
`Vec` は `Bytes::from(Vec<u8>)` で割り当てを引き継ぐ。

### prefetched prefix

`RecvStream::Prefetched::prefix` を `Bytes` にし、残りを `slice` で返す実装を計測した。

| サイズ | 旧: `Bytes::copy_from_slice` | 新: `Bytes::from` + `slice` |
| --- | --- | --- |
| 100 B | 24.1 ns | 33.6 ns |
| 1 KiB | 72.1 ns | 78.1 ns |
| 4 KiB | 265.6 ns | 33.1 ns |
| 16 KiB | 727.1 ns | 32.9 ns |

4 KiB 以上では明確に速いが、1 KiB 以下では遅い。early data の prefix が実際にどのサイズになるかを測れていないため、この変更は revert した。大きな prefix が多いと分かった場合は、再度 `Bytes` 化を検討する。

### TrackObject

`moq-pub` の `TrackObject::payload` を `Bytes` にし、送信バッファの header と payload の分割も試した。しかし、送信側の分割で安定した改善は得られず、`TrackObject::payload` も `Vec<u8>` に戻した。

`TrackObject::payload` の `Bytes` 化だけでは、`SubgroupWriter` の送信バッファへのコピーは減らない。送信バッファへのコピーは 8 KiB で 29.5 ns、20 KiB で 67.7 ns、80 KiB で 943.7 ns だった。

### 送信バッファの header / payload 分割

実 QUIC 接続を使い、16 バイトの header と payload を 1 つの `Bytes` に連結して 1 回で送る旧方式と、header と payload を別々に送る新方式を criterion で計測した。送信側は `tokio-moq` の `SendStream::send` をそのまま使っている。

| payload | 旧: 1 回で送る | 新: header と payload を分割 |
| --- | --- | --- |
| 8 KiB | 61.4 µs | 77.1 µs |
| 20 KiB | 133.4 µs | 148.2 µs |
| 32 KiB | 199.1 µs | 214.9 µs |
| 48 KiB | 297.2 µs | 309.1 µs |
| 64 KiB | 395.9 µs | 401.4 µs |
| 80 KiB | 507.4 µs | 501.3 µs |
| 160 KiB | 1.400 ms | 1.393 ms |
| 320 KiB | 2.985 ms | 2.802 ms |
| 1 MiB | 8.948 ms | 8.972 ms |

8 KiB から 64 KiB では、分割すると 5〜16 µs 程度遅くなる。80 KiB 以上は実行ごとに有利不利が入れ替わり、安定した改善は確認できなかった。分割は `SendStream::send` の呼び出しを 1 回増やすため、小さい payload では追加の呼び出しコストがコピー削減を上回る。

アロケーション回数と割当バイト数も、カウンティングアロケータで計測した。8 KiB では旧方式が 1 オブジェクトあたり約 377.7 回、約 314,766 バイト、新方式が約 474.8 回、約 506,372 バイトだった。80 KiB では旧方式が約 3,362.2 回、約 1,768,799 バイト、新方式が約 3,138.9 回、約 1,455,494 バイトだったが、64 KiB から 96 KiB の範囲では実行ごとに大小が入れ替わった。数値には受信側の reader と transport のアロケーションも含まれる。

この計測時点の tobi-quic の `SendStream::send_all(&[u8])` は、内部で `Arc<[u8]>` へデータをコピーしていた。
現在の tobi-quic は `send_all_bytes(Bytes)` に加えて `send_all_bytes_vectored(&[Bytes])` を持ち、
チャンクを連結せずに 1 回の送信で渡せる。`tokio-moq` の `SendStream::send` は `Vec<u8>` を
`Bytes::from` で割り当てごと渡し、`SubgroupWriter` は Object ヘッダと payload を別々の `Bytes` のまま
`SendStream::send_chunks` へ渡すため、header と payload を連結するコピーはなくなった。
1 KiB 未満のチャンクは transport の staging へコピーされ、1 KiB 以上のチャンクは `Bytes` の確保を共有する。
header と payload を 2 回の送信 API 呼び出しに分ける方式は、上記のとおり小さい payload で遅くなるため採用していない。

### `SendStream::send` の型

`SendStream::send` は `Vec<u8>` を受け取るままにし、QUIC と WebTransport over HTTP/3 の内部で
`Bytes::from(data)` により割り当てごと `Bytes` にする。`SubgroupWriter` のように複数の `Bytes` を
連結せずに送る経路は `SendStream::send_chunks` を使い、QUIC と WebTransport over HTTP/3 では
tobi-quic の `send_all_bytes_vectored` へそのまま渡す。WebTransport over HTTP/2 と QMux は下位 API が
単一のスライスを要求するため、チャンク列を 1 つの `Vec<u8>` に連結する。tobi-quic の
`send_all_bytes` / `send_all_bytes_vectored` は入力を複製しないため、transport の送信コピーはなくなった。
受信側の `RecvChunk::Data` も `Bytes` で、tobi-quic の `receive_bytes` が返す `Bytes` をそのまま渡す。
`DecodeBuffer::push_bytes` が所有権ごと保持する経路でコピーを減らす。

### properties_data と properties_bytes

`CachedObject::properties_data` と、`DecodedSubgroupObject::properties_bytes` /
`DecodedFetchObject::properties_bytes` は小さな metadata なので `Vec<u8>` に戻した。
payload は `Bytes` のままである。

properties_data を `Bytes` にしていた版と `Vec` にした版で `MediaCache::insert` を比較すると、
100 B の payload では 236.1 ns から 204.4 ns、1 KiB では 259.3 ns から 217.8 ns に改善した。
確保は全サイズで 16.000 回 / 2,615 B から 15.000 回 / 2,503 B に減った。80 KiB では同等だった。

properties_bytes の `Bytes::from(Vec<u8>)` 変換も、4 B では 13.5 ns から 8.5 ns に改善した。
256 B では同等だった。詳細は [bytes-payload.md](bytes-payload.md) を参照する。

### 小さい音声 payload

media payload の共有を計測したところ、100 B では `Bytes` の clone が `Vec` の clone より遅く、
1 KiB では同等、4 KiB 以上では `Bytes` が速かった。このため、録画側の `AudioSample` は
LOC 音声を `Vec`、CMAF / LOCMAF の 1 Object 内の複数 sample が割り当てを共有する音声を `Bytes` にし、
`FragmentedSample` と `PendingSample` は `Bytes` を持つ。
ただし、これは clone の比較であり、受信した `Bytes` を `Vec` に戻す `to_vec` の計測ではない。
`benches/bytes_to_vec.rs` の計測では、100 B の `Bytes::to_vec` が unique で 7.4 ns、
shared で 27.4 ns、`Bytes::clone` が unique で 26.5 ns、shared で 19.5 ns だった。
実受信経路 (`benches/decode_audio_convert.rs`) でも 1 Object/chunk の 100 B は `to_vec` が
44.7 ns、`Bytes::clone` が 74.4 ns、8 Object/chunk の 100 B は `to_vec` が 62.3 ns、
`Bytes::clone` が 46.3 ns だった。LOC 音声は `Vec`、CMAF / LOCMAF 音声は `Bytes` が速い。
詳細とサイズ別の値は [bytes-payload.md](bytes-payload.md) を参照する。

`moq-pub` の音声送出は、`MediaCache` が `Bytes` を受け取るため `Bytes` を維持する。
音声の送信は `send_audio_object` を通るが、writer が payload を `Vec<u8>` へコピーする。
SAP timeline は小さい metadata なので `Vec` で組み立て、writer と購読者へ `Vec` で渡し、
`MediaCache` への挿入時だけ `Bytes` に写す。経路全体の時間計測は未実施である。

`DecodeBuffer` は、小さい payload を独立コピーする 1 KiB / 4 KiB のしきい値を計測したが、
`push_bytes` 経路の小サイズや `push` 経路の 4 KiB drop が悪化したため採用しなかった。
`take` は受信バッファと割り当てを共有する契約とし、長く保持する呼び出し側が独立させる。

`moq-pub` の音声送出では、LOC packaging の旧実装の `Cow::Borrowed` をやめて `encoded` を
payload へ move するようにした。削除した `Bytes` clone はない。`BufferedCmafSample` の音声 payload は
`Bytes` のままで、`deliver_audio_chunk` が `Bytes` を受け取る。送信経路の writer は payload を
`Vec` へコピーする。バッファだけを `Vec` に戻しても `MediaCache` の `Bytes` clone は
消えないため、変更していない。

### 認可トークン、track name、property 値

小さいバイト列の clone コストを計測した。

| サイズ | `Vec<u8>::clone` | `Bytes::clone` |
| --- | --- | --- |
| 16 B | 10.8 ns | 15.7 ns |
| 64 B | 10.9 ns | 15.7 ns |
| 200 B | 11.6 ns | 15.7 ns |
| 400 B | 12.2 ns | 15.7 ns |
| 1 KiB | 11.8 ns | 15.7 ns |
| 2 KiB | 42.6 ns | 15.7 ns |

1 KiB 付近までは `Vec<u8>::clone` の方が速く、2 KiB 以上では `Bytes::clone` の方が速い。テストベクタの CAT トークンは 110〜287 文字程度、Base64 で包まれた COSE トークンはデコード後 82〜180 バイト程度であり、認可トークンを `Bytes` にすると clone が遅くなる可能性が高い。track name と property 値も同様に小さい。

このため、認可トークン、track name、property 値は `Bytes` 化しなかった。実トークンが大きい場合や、C4M の decode を `Bytes` で共有する場合は、別途計測して判断する。

## 計測メモ

- `Vec<u8>::clone` と `Bytes::clone` の交点は約 1 KiB から 2 KiB の間である。
- `Bytes::clone` は約 15.7 ns、1 KiB の `Vec<u8>::clone` は約 11.8 ns だった。
- `Bytes::from(Vec<u8>)` は約 5 ns で、`Vec` の割り当てをコピーせずに引き継ぐ。
- この文書の clone 値は [bytes-payload.md](bytes-payload.md) の表とは別の計測である。重複するサイズの数値が一致しない箇所は、別計測として扱う。

## 推奨する進め方

1. `moq-pub` の `TrackObject::payload` は `Vec<u8>` のままにする。`handle_track_object` が Object ごとに 1 回 `Bytes::from` で移すため、`Bytes` にしても変換 1 回分が減るだけである。
2. datagram 経路は tobi-quic の Bytes 化に追従して `Bytes` にした。prefetched prefix は小さい payload で性能が下がるため `Vec` のままにする。大きな payload が多いと分かった場合だけ再検討する。
3. 認可トークン、track name、property 値、MSF、C4M は、小さいデータでは `Vec` の方が速いため、現時点では `Bytes` にしない。実データのサイズと clone 回数を計測してから個別に判断する。
4. tobi-quic の `send_all_bytes` / `send_all_bytes_vectored` と `receive_bytes` への追従により、transport の送受信コピーはなくなった。`SubgroupWriter` は Object ヘッダと payload を `send_chunks` で別々の `Bytes` のまま渡す。WebTransport over HTTP/2 と QMux は下位 API の都合でチャンク列を連結する。
5. wire エンコード、ファイル入力、復号プレーン、transport の内部バッファは `Vec<u8>` のままにする。
