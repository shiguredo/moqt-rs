# Object Properties の KVP Length 超過を MALFORMED_KEY_VALUE で閉じる

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、receiver が Type を理解している Key-Value-Pair の Value または Length/Value がその Type の定義と一致しない場合、`MALFORMED_KEY_VALUE` (`0x6`) でセッションを閉じる MUST を定める。§12.2 (Session Termination Codes) に `MALFORMED_KEY_VALUE` の定義がある。

現行実装は、Object Properties の内側にある KVP の宣言 Length が残りバイト数を超えた場合、`varint::checked_len` の `UnexpectedEof` を `ObjectProperties::decode_exact` が `MalformedObject` に写す。Session のデータプレーンはこの経路を通るため、`MALFORMED_KEY_VALUE` ではなく `MALFORMED_OBJECT` でセッションを閉じる。Track Properties では同じ条件を
`MalformedKeyValue` に写しており、Object Properties と整合しない。

## 現状

- `src/object_properties.rs` の `decode_kv_pairs` は、奇数 Type の Value Length を `varint::checked_len` で検証する。宣言 Length が残りバッファを超えると `MessageError::UnexpectedEof` を返す。
- `src/object_properties.rs` の `ObjectProperties::decode_exact` は、`ObjectProperties::decode` の `UnexpectedEof` をすべて `MalformedObject` に写す。プロパティブロック自体が末尾で切れている場合と、ブロック内の KVP Length が残りを超える場合を区別しない。
- `src/session/data.rs` の `decode_object_properties` は `ObjectProperties::decode_exact` を呼び、Session の subgroup、datagram、FETCH 応答の Object はこの結果を使う。
- [0238](closed/0238-bug-kvp-length-prefix-error-code.md) は Message Parameters と SETUP Options の、[0365](closed/0365-draft-22-track-properties-kvp-length-error-code.md) は Track Properties の宣言 Length 超過を扱った。Object Properties はそれらの対象外であり、残っている。

## 設計方針

- 完全な Object Properties ブロックを受け取る `decode_exact` の経路で、内側 KVP の Value Length がブロックの残りを超える場合は `MessageError::MalformedKeyValue` を返す。これにより Session は `MALFORMED_KEY_VALUE` でセッションを閉じる。
- 2^16-1 を超える Length は従来どおり `FieldLengthExceeded` とする。プロパティブロックの Properties Length がオブジェクトのデータ長と一致しない場合は、オブジェクトのフレーミング不整合として `MalformedObject` を維持する。
- `ObjectProperties::decode` のように途中までしか届いていないバッファを受け取れる公開 API では、追加データ待ちの `UnexpectedEof` を維持する。呼び出し側が完全なブロックを受け取ったことを保証できる経路だけで `MalformedKeyValue` に写す。
- Track Properties の既存の写像を壊さず、Object Properties と Track Properties の同じ KVP Length 超過が同じ終了コードになることをテストする。

## 完了条件

- 受信した Object の Object Properties 内で、奇数 Type の Value Length が残りバイト数を超える場合に、subgroup、datagram、FETCH 応答の各経路が `SESSION_MALFORMED_KEY_VALUE` でセッションを閉じること。
- 外側の Properties Length がデータ長と一致しない場合は `MALFORMED_OBJECT` のままであり、内側の KVP Length 超過と区別されること。
- Value Length が 65,535 を超える場合は `FIELD_LENGTH_EXCEEDED` のままであること。
- 部分バッファを渡す `ObjectProperties::decode` が `UnexpectedEof` を返すことを維持すること。
- 上記の decode 単体テストと Session のデータプレーンテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Message Parameters、SETUP Options、Track Properties の既存の KVP Length 検証。
- LOC Properties 固有の値域検証。
