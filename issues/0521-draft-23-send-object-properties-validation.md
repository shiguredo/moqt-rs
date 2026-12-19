# 送信 API の Object Properties 生バイト列の規約と検証を揃える

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、既知の Type の Value が定義と一致しない場合に `MALFORMED_KEY_VALUE` でセッションを閉じる MUST を定める。§8.4 (Track and Object Properties) は、対応する Property が Object の scope 外にある場合や、多重化を許さない Property が複数ある場合に、Track を malformed として扱うよう受信側に求める。送信側が不正な
Object Properties を生成すると、peer が `MALFORMED_KEY_VALUE` でセッションを閉じるか、Track を malformed として cancel する。

現行の Session の送信 API は、Object Properties の生バイト列を受け取るが、Range Filters がある場合を除いて KVP の構造と意味を検証しない。また、`Session::send_fetch_object_with_context` の doc は `properties_bytes` が Properties Length を除くと説明する一方、内部では Properties Length を含む前提の `ObjectProperties::decode` を呼んでいる。API の規約と検証が一致していない。

## 現状

- `src/session/data.rs` の `Session::send_subgroup_object` は `properties_bytes` を「Properties Length varint + データ」と説明し、`object_passes_filters` と MSF_COMPRESSION の判定に使う。Range Filters が空のときは `object_passes_filters` が decode 前に true を返すため、生バイト列の KVP 構造と意味は検証されない。
- `src/session/data.rs` の `Session::send_object_datagram` は `properties_data` を「Properties Length varint + Properties」と説明し、`validate_datagram_properties_blob` で空スライス、Properties Length の欠落、宣言長の不一致、Properties Length = 0 を検証する。この検証は KVP の構造と意味の検証を含まず、Range Filters がある場合だけ
  `ObjectProperties::decode` が呼ばれる。
- `src/session/data.rs` の `Session::send_fetch_object_with_context` の doc は `properties_bytes` を「Properties Length を除くプロパティ本体」と説明するが、`object_passes_filters` と MSF_COMPRESSION の判定は `ObjectProperties::decode` に渡しており、この関数は先頭に Properties Length varint を期待する。doc
  に従って長さを除いたバイト列を渡すと、フィルタと MSF_COMPRESSION の判定が正しく動かない。
- `src/object_properties.rs` の `ObjectProperties::decode` は Properties Length varint を読み、KVP の decode と `ObjectProperties::validate` を行う。KVP の構造、Property の scope、単一インスタンスの重複、Mandatory Track Property の scope 違反を検出する。
- `Session::send_subgroup_object`、`Session::send_object_datagram`、`Session::send_fetch_object_with_context` は、`ObjectProperties::encode` で生成されたバイト列を渡す利用者を想定しているが、生バイト列を直接渡す利用者に対して検証を強制していない。
- 送信 API はローカルの不正入力に対して `SendRequestError` を返し、セッションを閉じない既存の検証 (`MSF_COMPRESSION` の併用、非 Normal status の Properties など) を持つ。Object Properties の検証もこの経路に揃える必要がある。

## 設計方針

- 3 つの送信 API で、Object Properties のバイト列の規約を Properties Length varint を含む形に統一する。`send_fetch_object_with_context` の doc とテストをこの規約に合わせ、`send_fetch_object` から呼ばれる場合も同じ規約を使う。
- 送信 API は、Properties が指定されたとき、フィルタ評価と状態更新より前に `ObjectProperties::decode_exact` で KVP の構造と意味を検証する。Properties Length と実データ長の不一致、宣言長の後ろの余分なデータ、KVP の宣言長超過、scope 違反、単一インスタンスの重複、Mandatory Track Property の scope 違反を検出し、不正な場合は既存のローカル検証と同じ `SendRequestError` で拒否してセッションを Closing にしない。
- Range Filters があるかどうかにかかわらず、Object Properties の検証を行う。検証結果のプロパティをフィルタ評価に再利用できる場合は、二重 decode を避ける。
- `Session::send_object_datagram` の既存の Properties Length の検証 (空スライス、Properties Length = 0、宣言長の不一致) は維持し、その後に KVP の検証を追加する。
- `ObjectProperties::encode` による検証を既に通した利用者にとって、検証が二重になることと、生バイト列を直接渡す利用者に対する安全性のどちらを優先するかを doc に明記する。本 issue は送信 API の入口で検証する方を採る。
- 送信 API のエラーで、フィルタ評価、MSF_COMPRESSION の状態、Track の最大位置、subscription の状態を変更しない。

## 完了条件

- `send_fetch_object_with_context` に Properties Length を含む Object Properties を渡した場合に、OBJECT_PROPERTY_FILTER と MSF_COMPRESSION の判定が正しく行われること。
- 3 つの送信 API のいずれでも、Properties Length の不一致、宣言長の後ろの余分なデータ、KVP の宣言長超過、Property の scope 違反、単一インスタンスの重複を含む Object Properties が、送信前に `SendRequestError` で拒否されること。
- KVP の不整合 (`MALFORMED_KEY_VALUE` の原因) と、scope / 多重性の違反 (Malformed Track の原因) を区別してテストすること。
- Range Filters がない場合でも、上記の不正な Object Properties が拒否されること。
- 正当な Object Properties と、Range Filters を通過する Object が従来どおり送信できること。
- 拒否された呼び出しで、subscription の状態、MSF_COMPRESSION の状態、Track の最大位置、イベントが変化しないこと。
- 3 つの送信 API の byte 規約が doc で一致し、`send_fetch_object_with_context` の Properties Length の扱いが実装と一致すること。
- 上記のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Track Properties の送信 API の検証。既存の `Session::validate_outgoing_track_properties` などで扱う。
- Object Properties のワイヤ encode の変更。
- 受信した Object Properties の検証。別 issue で扱う。
