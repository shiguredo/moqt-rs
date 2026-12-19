# Object Properties の KVP Length 超過を MALFORMED_KEY_VALUE で閉じる

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、receiver が Type を理解している Key-Value-Pair の Value または Length/Value がその Type の定義と一致しない場合、`MALFORMED_KEY_VALUE` (`0x6`) でセッションを閉じる MUST を定める。§12.2 (Session Termination Codes) に `MALFORMED_KEY_VALUE` の定義がある。

現行実装は、Object Properties の内側にある KVP の宣言 Length がそのブロックの残りバイト数を超えた場合、`varint::checked_len` の `UnexpectedEof` を、`ObjectProperties::decode` ではそのまま返し、`ObjectProperties::decode_exact` では `MalformedObject` に写す。Session のデータプレーンは `decode_exact` を通るため、`MALFORMED_KEY_VALUE` ではなく
  `MALFORMED_OBJECT` でセッションを閉じる。Track Properties では同じ条件を `MalformedKeyValue` に写しており、Object Properties と整合しない。

## 現状

- `src/object_properties.rs` の `decode_kv_pairs` は、奇数 Type の Value Length を `varint::checked_len` で検証する。宣言 Length が内側ブロックの残りを超えると `MessageError::UnexpectedEof` を返す。
- `ObjectProperties::decode` は `Properties Length` で内側ブロックを切り出した後、`decode_kv_pairs` の結果をそのまま返す。内側ブロックの残り不足は `UnexpectedEof` になる。
- `ObjectProperties::decode_exact` は、`ObjectProperties::decode` の `UnexpectedEof` をすべて `MalformedObject` に写す。外側の `Properties Length` がバッファを超える場合と、内側の KVP Length が残りを超える場合を区別しない。
- `ObjectPropertyTracker::observe_object`、`src/stream/decoder.rs`、`src/video_decode_order.rs` も `decode_exact` を使う。`src/session/data.rs` の `decode_object_properties` は Session の subgroup、datagram、FETCH 応答の Object をこの結果で処理する。
- [0238](closed/0238-bug-kvp-length-prefix-error-code.md) は Message Parameters と SETUP Options の、[0365](closed/0365-draft-22-track-properties-kvp-length-error-code.md) は Track Properties の宣言 Length 超過を扱った。Object Properties はそれらの対象外であり、残っている。

## 設計方針

- `decode_kv_pairs` が奇数 Type の Value Length を `varint::checked_len` で検証し、宣言 Length が内側ブロックの残りを超える場合は `MessageError::MalformedKeyValue` を返す。これは `ObjectProperties::decode` と `ObjectProperties::decode_exact` の両方、および `IMMUTABLE_PROPERTIES` の内側に共通する。既知 Type と未知 Type を問わず、宣言 Length
    で残りを超える KVP は同じ分類にする ([0365](closed/0365-draft-22-track-properties-kvp-length-error-code.md) と同じ方針)。
- `Properties Length` で切り出した内側ブロックは、その長さ自体が KVP 列の境界を確定している。宣言 Length がその境界を超える場合は追加データ待ちではなく書式違反であるため、公開 API の `ObjectProperties::decode` でも `MalformedKeyValue` を返す。
- 外側の `Properties Length` がバッファの残りを超える場合、`ObjectProperties::decode` は追加データ待ちの `UnexpectedEof` を維持する。`ObjectProperties::decode_exact` は完全なブロックを受け取る契約なので、この `UnexpectedEof` を `MalformedObject` に写す。`decode_exact` で `Properties Length` が指す範囲を復号した後に余分なバイトが残る場合も `MalformedObject`
    とする。ここで一致を求める相手は、`Properties Length` の直後に続く Object Properties ブロックの実バイト列長であり、Object の payload 長ではない。
- 内側の KVP Length 超過と外側のフレーミング不一致が同時に当てはまる場合は、`Properties Length` が指す内側ブロックの KVP 検証を先に行い、`MalformedKeyValue` を優先する。外側の余分バイトは内側ブロックの復号が成功した後に判定する。外側の `Properties Length` がバッファを超える場合は、内側ブロックを確定できないため外側の `UnexpectedEof` / `MalformedObject` を先に返す。
- 2^16-1 を超える Length は従来どおり `MalformedKeyValue` ではなく `FieldLengthExceeded` とする。`ObjectProperties::encode` では、既存の `validate` の後、`IMMUTABLE_PROPERTIES` の内側 KVP を検証する前に、奇数 Type のトップレベル Bytes の長さ超過を `FieldLengthExceeded` と判定する。偶数 Type に Bytes を指定した場合は、長さではなく型と値の不一致として
    `ProtocolViolation` を維持する。`ObjectProperties::encode` の `IMMUTABLE_PROPERTIES` 内側検証が共有の `decode_kv_pairs` を通るため、壊れた内側 KVP の宣言 Length 超過は `MalformedKeyValue` を返す。これはローカル入力の書式検証であり、Session の終了コードとは独立している。
- 奇数 Type の Length varint 自体が途中で切れる場合、偶数 Type の Value varint が途中で切れる場合、Delta Type varint が途中で切れる場合は、宣言 Length の残り超過とは別として既存の `UnexpectedEof` 分類を維持する。`decode_exact` では従来どおり `MalformedObject` に写る。`decode_kv_pairs` の変更対象は `checked_len` による宣言 Length の残り超過だけに限定する。
- Track Properties の既存の写像を壊さず、Object Properties と Track Properties の同じ KVP Length 超過が同じ終了コードになることをテストする。`decode_exact`、`ObjectProperties::decode`、`ObjectProperties::encode`、`decode_kv_pairs` の doc と `# Errors` を新しい分類に合わせて更新する。

## 完了条件

- `ObjectProperties::decode_exact` で、奇数 Type の Value Length が内側ブロックの残りバイト数を超える場合に `MalformedKeyValue` を返すこと。`IMMUTABLE_PROPERTIES` の内側の KVP Length 超過も同じであること。
- `ObjectProperties::decode` でも、`Properties Length` が指す内側ブロックの KVP Value Length が残りを超える場合に `MalformedKeyValue` を返すこと。外側の `Properties Length` がバッファの残りを超える場合は `UnexpectedEof` を維持すること。
- `ObjectProperties::decode_exact` で、外側の `Properties Length` がバッファの残りを超える場合と、有効な KVP 列の後に余分なバイトが残る場合に `MalformedObject` を返すこと。
- 内側の KVP Length 超過と外側の余分バイトが同時に当てはまるケースで `MalformedKeyValue` を優先すること。外側の `Properties Length` がバッファを超えるケースでは `MalformedObject` を優先すること。この優先順位ケースを `decode_exact` のテストに含めること。
- Value Length が 65,535 を超える場合は `FieldLengthExceeded` のままであること。
- 奇数 Type の Length varint 途中終端、偶数 Type の Value varint 途中終端、Delta Type varint 途中終端は、`decode` の `UnexpectedEof` と `decode_exact` の `MalformedObject` を維持すること。
- Track Properties の `decode` に同じ KVP Length 超過のバイト列を渡すと `MalformedKeyValue` になること。`ObjectProperties::encode` の `IMMUTABLE_PROPERTIES` 内側に同じ不正な宣言 Length を入れると `MalformedKeyValue` になること。
- Session の subgroup、datagram、FETCH 応答の各経路で、受信した Object Properties の内側 KVP Length 超過が `SESSION_MALFORMED_KEY_VALUE` でセッションを閉じること。内側 KVP 検証を通過した後に外側の `Properties Length` と `buf.len()` の不一致が残る場合、および外側の `Properties Length` がバッファを超える場合は `MALFORMED_OBJECT` のままであること。
- `decode_exact` を使う `ObjectPropertyTracker::observe_object`、`src/stream/decoder.rs`、`src/video_decode_order.rs` の既存の外側長・途中終端のテストが退行しないこと。
- 上記の decode 単体テストと Session のデータプレーンテストがあること。既存テストの `tests/test_object_properties.rs` の外側長・偶数 Type 途中終端、`tests/test_stream/decoder.rs` の偶数 Type 途中終端、`tests/test_video_decode_order.rs` の外側長テストは、内側 KVP Length 超過のテストと区別して確認すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Message Parameters、SETUP Options、Track Properties の既存の KVP Length 検証。Object Properties と Track Properties の分類一致は確認するが、Track Properties の実装は変更しない。
- LOC Properties 固有の値域検証。
- 奇数 Type の Length varint や偶数 Type の Value varint の途中終端を `MalformedKeyValue` に分類し直すこと。
