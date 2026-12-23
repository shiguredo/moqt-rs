# moqt-rs のメディア payload を Bytes 化する

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/change-moqt-bytes-payload
- Polished: {YYYY-MM-DD}

## 目的

`moqt-rs` のメディア payload を `Bytes` で扱い、payload のコピーと割り当てを減らす。`moq-sub` や `moq-pub` が受信 payload を共有し、`tobi-quic` の Bytes 対応後はゼロコピーで transport へ渡せる土台にする。

計測では `Vec<u8>::clone` と `Bytes::clone` の交点は約 1 KiB から 2 KiB の間だった。映像フレームは 720p で約 8 KiB、1080p で約 20 KiB、4K で約 80 KiB 程度であり、16 KiB では `Vec<u8>::clone` が約 108 ns、`Bytes::clone` が約 15.7 ns だった。`Bytes` は映像フレームの共有に有効で、音声フレームのような小さい payload では clone の差は数 ns に収まる。

## 現状

- `src/decode_buffer.rs` の `DecodeBuffer::take` は `Vec<u8>` を `to_vec` で取り出しており、payload ごとにコピーする。`SubgroupStreamDecoder::try_read_payload` と `FetchStreamDecoder::try_read_payload` は `Option<Vec<u8>>` を返す。
- `DecodedSubgroupObject::properties_bytes` と `DecodedFetchObject::properties_bytes` は `Option<Vec<u8>>` を返す。
- `src/locmaf.rs` の `LocmafChunk::mdat_payload`、`LocmafGenBox::payload`、`LocmafObject` の `mdat_payload` / rawBoxes は `Vec<u8>` である。`LocmafObjectEncoder::encode_full` / `encode_delta` は `mdat_payload` を clone し、`LocmafGroupState::apply` は `mdat_payload.to_vec()` でコピーする。
- `src/fetch_cache.rs` の `CachedObject::payload` / `properties_data` は `Vec<u8>` で、`MediaCache::insert` は受け取った payload を `to_vec` で保存する。
- `src/pending_subgroup_buffer.rs` の `PendingEntry::chunks` は `Vec<Vec<u8>>` である。
- `moq-sub`、`moq-pub`、examples、tests、PBT、fuzz はこれらの `Vec<u8>` API を使っている。

## 設計方針

- `bytes` を `default-features = false` で追加し、`no_std` + `alloc` を維持する。
- 受信側は s2n-quic を参考にする。`s2n-quic` の `ReceiveStream::receive` は `Option<Bytes>` を返し、`s2n-quic-core` の `Storage for BytesMut` は `split_to` で受信チャンクを切り出して `Bytes` として渡す。
- `moqt-rs` の `DecodeBuffer` も `BytesMut` を使い、`take` で `Bytes` を返す。`try_read_payload` は `Option<Bytes>`、`properties_bytes` は `Option<Bytes>` にする。
- LOCMAF は `LocmafChunk::mdat_payload`、`LocmafGenBox::payload`、`LocmafObject` の payload を `Bytes` にする。`LocmafObjectEncoder` と `LocmafGroupState` は可能な箇所を所有権移動にし、共有が必要な箇所だけ `Bytes::clone` にする。
- `CachedObject` の payload と `properties_data`、`PendingSubgroupBuffer` のチャンクも `Bytes` にし、`MediaCache::insert` と `PendingSubgroupBuffer` の push で不要なコピーをなくす。
- `moq-sub`、`moq-pub`、examples、tests、PBT、fuzz を新しい API に追従させる。`tokio-moq` の transport API はこの issue では `Vec<u8>` のままとし、必要なら境界で `Bytes` に変換する。`tobi-quic` の Bytes 化は `moqt-rs` の完了後に別途進める。
- 送信側は s2n-quic の `SendStream::send(Bytes)` と quiche の `BufFactory` / `BufSplit` / `stream_send_zc` を参考にする。ただし `moqt-rs` は Sans I/O であり、transport のゼロコピー送信バッファと `tobi-quic` の Bytes 化はこの issue の範囲外とする。
- `DecodeBuffer` の `BytesMut` 化は、返却した `Bytes` が残っている間の push でコピーオンライトが増えないか計測する。受信性能が悪化する場合は、チャンクキューなど別のバッファ設計を検討する。
- 公開 API の `Vec<u8>` から `Bytes` への変更は破壊的変更として扱う。`CODEBASE.md` の方針により変更履歴は `CHANGES.md` に残さない。

## 完了条件

- `DecodeBuffer::take` が `to_vec` による payload コピーを行わず、`Bytes` を返すこと。`SubgroupStreamDecoder::try_read_payload` と `FetchStreamDecoder::try_read_payload` が `Option<Bytes>` を返すこと。
- `DecodedSubgroupObject::properties_bytes` と `DecodedFetchObject::properties_bytes` が `Option<Bytes>` を返すこと。
- `LocmafChunk::mdat_payload`、`LocmafGenBox::payload`、`LocmafObject` の payload、`CachedObject::payload` / `properties_data`、`PendingSubgroupBuffer` のチャンクが `Bytes` であること。
- `LocmafObjectEncoder`、`LocmafGroupState`、`MediaCache::insert`、`PendingSubgroupBuffer` から不要な payload コピーがなくなっていること。
- `moq-sub`、`moq-pub`、examples、tests、PBT、fuzz がコンパイルしてテストに通ること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`、`no_std` のビルドが通ること。
- 変更前後のコピー回数または criterion による計測結果を `docs/` に残すこと。

## 範囲外

- control message、track name、property の値型 (`LocPropertyValue::Bytes`、`TrackPropertyValue::Bytes` など)、C4M、MSF、wire エンコード用の出力 `Vec<u8>`。
- `tobi-quic` の Bytes 化と、transport のゼロコピー送信バッファ抽象。`moqt-rs` の完了後に、quiche の `BufFactory` / `BufSplit` と s2n-quic の `SendStream::send(Bytes)` を参考に別 issue で進める。
- `moq-sub` の録画と AAC デコードでの payload 共有。`moqt-rs` の Bytes 化完了後に再開する。
