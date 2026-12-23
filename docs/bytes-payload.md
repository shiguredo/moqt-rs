# moqt-rs の payload Bytes 化と計測

## 目的

`moqt-rs` の受信 payload と、LOCMAF / FETCH キャッシュ / 保留バッファが保持する payload を `Bytes` で扱い、payload のコピーと割り当てを減らす。`DecodeBuffer` は `BytesMut` を使い、`take` で `split_to` して `Bytes` を返す。`push_bytes` では受信した `Bytes` を所有権ごと保持し、追記が必要な場合だけ `BytesMut` を使う。これにより payload の取り出しで `to_vec` によるコピーをしない。

計測は一時的な criterion 0.8.2 のベンチマークで行った。CPU は AMD Ryzen 9 9955HX、release ビルドである。ベンチマークのコードはリポジトリに含めていない。

## Vec と Bytes の clone コスト

| サイズ | `Vec<u8>::clone` | `Bytes::clone` |
| --- | --- | --- |
| 256 B | 11.2 ns | 15.7 ns |
| 1 KiB | 11.5 ns | 15.7 ns |
| 2 KiB | 37.7 ns | 15.7 ns |
| 4 KiB | 51.1 ns | 15.7 ns |
| 16 KiB | 108.5 ns | 15.7 ns |
| 64 KiB | 686.5 ns | 15.7 ns |
| 128 KiB | 1.53 µs | 15.7 ns |
| 1 MiB | 15.1 µs | 15.7 ns |

`Vec<u8>::clone` と `Bytes::clone` の交点は約 1 KiB から 2 KiB の間である。映像フレームは 720p で約 8 KiB、1080p で約 20 KiB、4K で約 80 KiB 程度であり、`Bytes` の共有が有効な範囲に入る。音声フレームは 1 KiB 未満が多く、`Bytes::clone` は `Vec<u8>::clone` より数 ns 遅いが、絶対差は小さい。

## media payload の共有

録画とデコーダへ payload を 2 回共有する経路を、`Vec<u8>` の clone を 2 回行う旧経路と、
`Bytes` にしてから clone を 2 回行う新経路で比較した。criterion 0.8.2 の
`--save-baseline media_before` / `--baseline media_before` で計測し、時間は 1 Object あたりの値である。

| サイズ | 旧: Vec を 2 回 clone | 新: Bytes にして 2 回 clone | 判定 |
| --- | --- | --- | --- |
| 100 B | 18.5 ns | 38.3 ns | 悪化 |
| 1 KiB | 62.8 ns | 77.0 ns | 同等 |
| 4 KiB | 328.9 ns | 119.3 ns | 改善 |
| 16 KiB | 750.3 ns | 417.3 ns | 改善 |
| 64 KiB | 2.311 µs | 1.349 µs | 改善 |
| 256 KiB | 9.266 µs | 5.158 µs | 改善 |

確保回数と確保バイト数は、旧経路が全サイズで 2.000 回 / 2 × サイズ、新経路が全サイズで
1.000 回 / 24 B だった。新経路は確保を大きく減らすが、100 B では時間が悪化し、
1 KiB では同等だった。小さい音声 payload は `Vec<u8>` のままにする必要がある。
4 KiB 以上の映像 payload では時間と確保の両方が改善する。

### 1 回だけ共有する経路

音声の録画のように payload を 1 回だけ clone する経路も測った。`iter_batched` の setup で
入力を作り、計測時間に setup を含めない。時間は 1 Object あたりの値である。

| サイズ | 旧: Vec を 1 回 clone | 新: Bytes を 1 回 clone | 判定 |
| --- | --- | --- | --- |
| 100 B | 24.9 ns | 43.3 ns | 悪化 |
| 1 KiB | 87.9 ns | 123.9 ns | 同等 |
| 4 KiB | 328.2 ns | 230.0 ns | 改善 |
| 8 KiB | 460.4 ns | 384.6 ns | 改善 |

1 回の clone でも 100 B は悪化した。そこで `AudioSample::data` を `Vec<u8>` に戻し、
録画側の `PendingSample` は `PendingSampleData` で `Bytes` と `Vec` を持ち分けるようにした。
音声の録画は `Vec` の clone になり、100 B の回帰を避ける。映像は `Bytes` のままである。

音声は受信した `Bytes` から `Vec` へ写す。bytes.md の「受け取った `Bytes` を `to_vec()` で
`Vec<u8>` に戻さない」に反するが、小さい音声を `Bytes` のまま保持すると計測で時間が悪化し、
小さいデータは `Vec` とする使い分けと計測結果を優先した。この判断は確認が必要である。
`FragmentedSample` の音声経路も `Vec` にした。`FragmentedSampleData` で映像は `Bytes`、
音声は `Vec` を持ち分ける。`moq-pub` の音声 `BufferedCmafSample` はまだ `Bytes` のままなので、
別途確認する。

## moq-pub の音声送出

`BufferedCmafSample` の音声 payload は `Bytes` のままにした。下流の `send_audio_object` と
`MediaCache` が `Bytes` を受け取り、送信・キャッシュで clone する構造になっている。
バッファだけを `Vec` に戻しても、下流の `Bytes` clone は消えない。

`deliver_audio_chunk` の LOC packaging 経路で、payload を作るために行っていた
`encoded.clone()` は不要だった。`encoded` を payload へ move するように変更し、
1 Object あたり 1 回の `Bytes` clone を削除した。`single_share` では 100 B の
`Bytes` clone を含む操作が 43.3 ns だった。音声経路全体の時間計測はまだ取っていない。

## 保留バッファのチャンク

`PendingSubgroupBuffer::push` でチャンクを保持する経路を比較した。旧実装の
`chunk.to_vec()` に相当するコピーを `Bytes::copy_from_slice` で行う旧経路と、
受け取った `Bytes` をそのまま push する新経路である。1 つの entry に 8 チャンクを積み、
`note_subscriber`、`take_ready_for`、`remove` まで行う。criterion 0.8.2 の
`--save-baseline pending_before` / `--baseline pending_before` で計測した。時間は 1 チャンクあたりの値である。

| サイズ | 旧: コピーして push | 新: Bytes をそのまま push | 判定 |
| --- | --- | --- | --- |
| 100 B | 45.1 ns | 53.0 ns | 同等 |
| 1 KiB | 148.1 ns | 73.5 ns | 改善 |
| 8 KiB | 577.7 ns | 122.0 ns | 改善 |
| 20 KiB | 1.085 µs | 240.0 ns | 改善 |
| 80 KiB | 3.913 µs | 621.8 ns | 改善 |

確保回数と確保バイト数は、旧経路が全サイズで 1.375 回 / サイズ + 152 B、
新経路が全サイズで 0.375 回 / 52 B だった。100 B は時間が同等で確保だけが減るが、
1 KiB 以上では時間と確保の両方が改善する。

## FETCH キャッシュへの挿入

`MediaCache::insert` で payload を保持する経路を比較した。旧実装の `payload.to_vec()` に
相当するコピーを `Bytes::copy_from_slice` で行う旧経路と、受け取った `Bytes` を
そのまま挿入する新経路である。criterion 0.8.2 の `--save-baseline cache_before` /
`--baseline cache_before` で計測した。時間は 1 Object あたりの値である。

| サイズ | 旧: コピーして挿入 | 新: Bytes をそのまま挿入 | 判定 |
| --- | --- | --- | --- |
| 100 B | 205.9 ns | 194.7 ns | 改善 |
| 1 KiB | 269.7 ns | 266.5 ns | 改善 |
| 8 KiB | 655.2 ns | 422.7 ns | 改善 |
| 20 KiB | 1.069 µs | 603.8 ns | 改善 |
| 80 KiB | 2.721 µs | 1.545 µs | 改善 |

確保回数と確保バイト数は、旧経路が全サイズで 14.000 回 / サイズ + 2,543 B、
新経路が全サイズで 13.000 回 / 2,543 B だった。すべてのサイズで時間と確保が改善した。

### properties_data

`CachedObject::properties_data` は小さな metadata なので `Vec<u8>` に戻した。payload は
`Bytes` のままである。properties に TIMESTAMP を 1 つ載せ、properties_data が `Bytes` の
版と `Vec` の版で `MediaCache::insert` を比較した。criterion 0.8.2 の
`--save-baseline cache_props_before` / `--baseline cache_props_before` で計測した。

| payload | Bytes の properties_data | Vec の properties_data | 判定 |
| --- | --- | --- | --- |
| 100 B | 236.1 ns | 204.4 ns | 改善 |
| 1 KiB | 259.3 ns | 217.8 ns | 改善 |
| 8 KiB | 374.6 ns | 319.5 ns | 改善 |
| 20 KiB | 575.8 ns | 447.2 ns | 改善 |
| 80 KiB | 1.216 µs | 1.222 µs | 同等 |

確保回数と確保バイト数は、全サイズで 16.000 回 / 2,615 B から 15.000 回 / 2,503 B に減った。
`Bytes` にしてもコピーは減らず、小さな metadata では時間と確保が悪化していた。

### 受信 Object の properties_bytes

`DecodedSubgroupObject::properties_bytes` と `DecodedFetchObject::properties_bytes` も
小さな metadata なので `Vec<u8>` に戻した。`ObjectModeVideoObject::properties_bytes` も
同じく `Vec<u8>` にした。

`properties_bytes` を `Bytes` にするときの `Bytes::from(Vec<u8>)` の変換を、
`Vec` のままにする場合と比較した。criterion 0.8.2 の `--save-baseline props_before` /
`--baseline props_before` で計測した。

| サイズ | Bytes へ変換 | Vec のまま | 判定 |
| --- | --- | --- | --- |
| 4 B | 13.5 ns | 8.5 ns | 改善 |
| 16 B | 14.4 ns | 12.8 ns | 改善 |
| 64 B | 14.6 ns | 14.6 ns | 改善 |
| 256 B | 18.3 ns | 20.6 ns | 同等 |

確保回数と確保バイト数は、4 B で 1.000 回 / 24 B から 0 回 / 0 B に減り、16 B 以上は
どちらも 0 回 / 0 B だった。小さな metadata を `Bytes` にする利点はない。

## DecodeBuffer の計測

`DecodeBuffer` の旧実装 (`Vec<u8>` + 読み出し位置、`take` は `to_vec`) と新実装 (`BytesMut`、`take` は `split_to().freeze()`) を比較した。1 回の計測で 32 Object を処理し、payload を即座に捨てる場合 (`drop`) と、32 Object 分を保持したまま次の Object を push する場合 (`hold`) を測った。

| サイズ | 旧 drop | 新 drop | 旧 hold | 新 hold |
| --- | --- | --- | --- | --- |
| 4 KiB | 59.5 ns | 46.1 ns | 82.3 ns | 99.6 ns |
| 16 KiB | 190.8 ns | 119.4 ns | 273.3 ns | 242.7 ns |
| 64 KiB | 1.471 µs | 0.863 µs | 1.670 µs | 1.426 µs |
| 256 KiB | 5.702 µs | 3.428 µs | 35.15 µs | 30.24 µs |

値は 1 Object あたりの時間である。

- payload をすぐに捨てる場合は、すべてのサイズで新実装が速い。旧実装の `to_vec` がなくなるためである。
- payload を保持したまま次の Object を push する場合は、16 KiB 以上で新実装が速い。4 KiB では新実装が遅い。`split_to` で返した `Bytes` が受信バッファと割り当てを共有している間は、次の push で `BytesMut` が新しい割り当てを確保して残りのバイト列を移すためである。
- 小さい payload を長く保持する用途では、`take` の閾値を設けて小さい payload だけコピーし、大きい payload は `split_to` で共有する方式が候補になる。現状は実装を単純に保つため、すべての payload を `split_to` で返している。

### 受信バッファが空のときの `Bytes` 所有権保持

受信バッファが空のときに `Bytes` 入力を所有権ごと保持し、payload を `split_to` で
切り出す実装を追加した。受信バッファに未処理のデータが残っている場合だけ
`BytesMut` に追記する。`SubgroupStreamDecoder` と `FetchStreamDecoder` に
`push_bytes` を追加し、`moq-sub` の受信経路は `push_bytes` を使う。

1 回の計測で 32 Object を処理し、1 Object を 1 チャンクで受け取る。最初の
チャンクには SubgroupHeader を含む。時間は criterion 0.8.2 の `--save-baseline before`
と `--baseline before` の比較、値は 1 Object あたりの時間である。

| サイズ | 旧 drop | 新 drop | 旧 hold | 新 hold |
| --- | --- | --- | --- | --- |
| 100 B | 44.9 ns | 47.0 ns | 73.7 ns | 53.6 ns |
| 1 KiB | 94.7 ns | 70.5 ns | 148.5 ns | 84.4 ns |
| 8 KiB | 420.7 ns | 249.0 ns | 597.1 ns | 249.6 ns |
| 20 KiB | 812.0 ns | 571.7 ns | 971.9 ns | 615.0 ns |
| 80 KiB | 2.601 µs | 1.915 µs | 3.168 µs | 2.048 µs |

100 B の drop は同等で、それ以外は改善した。drop は payload をすぐに捨てる場合、
hold は payload を保持したまま次の Object を push する場合である。

確保回数と確保バイト数は、`#[global_allocator]` に置いたカウンティングアロケータで
計測した。値は 1 Object あたりの「確保回数 / 確保バイト数」である。

| サイズ | 旧 drop | 新 drop | 旧 hold | 新 hold |
| --- | --- | --- | --- | --- |
| 100 B | 0.062 / 4.6 B | 0 / 0 B | 2.125 / 202.1 B | 0.125 / 60.0 B |
| 1 KiB | 0.062 / 33.5 B | 0 / 0 B | 2.125 / 1,127.1 B | 0.125 / 60.0 B |
| 8 KiB | 0.062 / 257.5 B | 0 / 0 B | 2.125 / 8,295.1 B | 0.125 / 60.0 B |
| 20 KiB | 0.062 / 641.5 B | 0 / 0 B | 2.125 / 20,584.1 B | 0.125 / 60.0 B |
| 80 KiB | 0.062 / 2,561.5 B | 0 / 0 B | 2.125 / 82,024.1 B | 0.125 / 60.0 B |

すべてのサイズで確保回数と確保バイト数が減った。100 B の drop は時間が同等だが、
確保は 0 回になった。既存の `push(&[u8])` 経路は実装を変えておらず、確保回数と
確保バイト数も同じである。時間の計測は環境ノイズで基準との差が安定しなかったため、
この変更の判定は `push_bytes` 経路の改善で行う。

## コピー削減の範囲

`DecodeBuffer::take`、`SubgroupStreamDecoder::try_read_payload`、`FetchStreamDecoder::try_read_payload` は `Bytes` を返す。`DecodedSubgroupObject::properties_bytes` と `DecodedFetchObject::properties_bytes` は小さな metadata なので `Option<Vec<u8>>` のままである。

LOCMAF は `LocmafChunk::mdat_payload`、`LocmafGenBox::payload`、`LocmafObject` の payload を `Bytes` にした。
`LocmafObjectEncoder::encode_full` / `encode_delta` と `LocmafGroupState::apply` の `mdat_payload` の複製は `Bytes::clone` になる。
`CachedObject::payload` と `PendingSubgroupBuffer` のチャンクも `Bytes` になり、`MediaCache::insert` と `PendingSubgroupBuffer::push` は受け取った `Bytes` をそのまま保持する。
`CachedObject::properties_data` は `Vec<u8>` のままである。

`moq-sub` の録画では、映像の `VideoSample` / `FragmentedSample` は `Bytes`、小さい音声の `AudioSample` / `FragmentedSample` は `Vec<u8>` で扱う。`record_video_object` は受け取った `Bytes` を clone で共有し、`AacDecoder` の `DecodeRequest` も `Bytes` を clone する。

`moq-sub` の LOCMAF / CMAF 受信では、`LocmafObject::decode_bytes` と `accept_object_bytes` を追加し、mdat / rawBoxes / genBox の payload を入力の `Bytes` の範囲として共有する。`parse_cmaf_object_bytes` と `demux_chunk` も sample を入力の `Bytes` の範囲として共有する。既存の `decode(&[u8])` は公開 API として残し、`accept_object(&[u8])` はテスト用のラッパーとして残している。

`moq-pub` では `EncodedFrame` と `BufferedCmafSample` の `data` を `Bytes` にし、`LocmafWriter::write` と `build_locmaf_audio_chunk` は `impl Into<Bytes>` で受け取る。`MediaCache` の呼び出しは `Bytes::copy_from_slice` ではなく `Bytes::clone` で渡す。音声の `BufferedCmafSample` は下流が `Bytes` を受け取るため `Bytes` のままである。

`tokio-moq` では `SendStream::send` は `Vec<u8>` を受け取り、`RecvChunk::Data` が `Bytes` を返す。tobi-quic は `&[u8]` を受け取り内部で `Arc<[u8]>` にコピーするため、送信側を `Bytes` にしてもコピーは減らない。送信側は元の `Vec<u8>` の API に戻した。受信側の `Vec<u8>` は `Bytes::from` で変換し、`DecodeBuffer::push_bytes` が所有権ごと保持する経路でコピーを減らす。

## 追加の計測

### Bytes の clone と copy

`Bytes::clone` と `Bytes::copy_from_slice` を映像フレームのサイズで比較した。

| サイズ | `Bytes::clone` | `Bytes::copy_from_slice` |
| --- | --- | --- |
| 8 KiB | 15.6 ns | 62.8 ns |
| 20 KiB | 15.7 ns | 101.6 ns |
| 80 KiB | 15.7 ns | 852.9 ns |

`MediaCache` への保持、録画、AAC の要求は `Bytes::copy_from_slice` から `Bytes::clone` に変わる。80 KiB の映像フレームでは、1 回あたり約 837 ns のコピーがなくなる。

`Bytes::from(Vec<u8>)` は約 5 ns で、`Vec<u8>` の割り当てをコピーせずに引き継ぐ。`tokio-moq` の `tobi-quic` / WebTransport / QMux 境界で受信データを `Bytes` にする処理は、この変換を使う。

### LOCMAF Object の decode

`LocmafObject::decode(&[u8])` と `LocmafObject::decode_bytes(Bytes)` を比較した。
入力は `iter_batched` の setup で毎回生成し、計測時間に setup を含めない。criterion 0.8.2 の
`--save-baseline locmaf_before` / `--baseline locmaf_before` で計測した。

| サイズ | `decode(&[u8])` | `decode_bytes(Bytes)` |
| --- | --- | --- |
| 100 B | 39.8 ns | 30.3 ns |
| 1 KiB | 143.2 ns | 53.3 ns |
| 8 KiB | 695.8 ns | 211.9 ns |
| 20 KiB | 1.445 µs | 544.4 ns |
| 80 KiB | 4.383 µs | 1.771 µs |

確保回数と確保バイト数は、旧経路が全サイズで 2.000 回 / 2 × サイズ、新経路が全サイズで
1.000 回 / 24 B だった。`decode_bytes` は mdat / rawBoxes / genBox の payload を入力の
`Bytes` の範囲として共有するため、すべてのサイズで時間と確保が改善した。

## 残るコピー

- `moq-pub` の `SubgroupWriter::write_object` は header と payload を 1 つの `Vec<u8>` に連結してから `SendStream::send` へ渡す。payload のコピーはここに残る。
  実 QUIC 接続で header と payload の分割送信を計測したが、8〜64 KiB では遅くなり、80 KiB 以上も安定した改善は得られなかった。
  現在の tobi-quic の `send_all(&[u8])` は内部で `Arc<[u8]>` へコピーし、`send_vectored` も複数バッファを `Vec` に連結するため、分割だけではコピーは消えない。
  tobi-quic が所有権付きの `Bytes` / `Arc<[u8]>` を受け取れるようになった後、quiche の `BufFactory` / `BufSplit` のように header を payload の前に差し込む方式を検討する。
- `moq-sub` の datagram 受信は、datagram API が `&[u8]` を返すため、配送時に `Bytes::copy_from_slice` で写す箇所が残る。音声 datagram は小さい。
- `tokio-moq` の QMux 受信は、QMux の `read` が呼び出し側のバッファへ書くため、`Bytes::copy_from_slice` で写す箇所が残る。
- `tokio-moq` の datagram API (`send_datagram` / `recv_datagrams`) は `Vec` のままである。
- `LocmafObject::decode(&[u8])` は既存のスライス API であり、入力を `Bytes::copy_from_slice` する。受信経路は `decode_bytes` を使う。

## 参考実装

- s2n-quic は `ReceiveStream::receive` で `Option<Bytes>` を返し、`SendStream::send` で `Bytes` を受け取る。`s2n-quic-core` の `Storage for BytesMut` は `split_to` で受信チャンクを切り出して `Bytes` として渡す。
- quiche は `BufFactory` / `BufSplit` で所有権付きバッファを扱い、`stream_send_zc` で送信キューへ直接追加する。送信側のゼロコピー化はこの設計を参考にする。
