# Object Datagram の配送タイムアウト起点に Header 完了時刻を渡せるようにする

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability) は、Object Delivery Mode が Datagram の場合、`SUBGROUP_DELIVERY_TIMEOUT` を `OBJECT_DELIVERY_TIMEOUT` と同じように扱い、両方が非ゼロなら小さい方を使うと定める。配送タイムアウトの計測は、Object Header の最終バイトを受信または publisher アプリケーションが提供した時刻から始まる。

現行の `Session::send_object_datagram` は、Object Header の最終バイトを提供した実際の時刻を受け取らず、送信 API を呼び出したときの `last_tick_ms` をその近似として使う。アプリが Header の提供から送信 API の呼び出しまで時間を空けると、起点が実際より後になり、配送タイムアウトの満了が遅れる。Sans-I/O の Session が Header の完了時刻を正しく知るには、呼び出し側から時刻を渡す必要がある。

## 現状

- `src/session/data.rs` の `Session::send_object_datagram` は、`(request_id, group_id, object_id)` をキーに `timing.datagram_header_complete_ms` へ `timing.last_tick_ms` を記録する。コメントは「sans-I/O の制約により、`send_object_datagram` 呼び出し tick を last header byte 提供時刻の近似とする」と説明する。
- `Session::send_object_datagram` は、記録した `datagram_header_complete_ms` と現在時刻の差を、有効な配送タイムアウトと比較し、超過時に `SendRequestError::LocalDatagramTimeout` を返して datagram を送信しない。ただし初回呼び出しでは起点をその呼び出し時点の `last_tick_ms` として記録するため、Header 提供から API 呼び出しまで遅れていても初回にはドロップされず、同じ Object の再送時に初めて超過が判定される。
- `Session::send_object_datagram` は Header の完了時刻を受け取る引数を持たない。`Session::tick` がまだ呼ばれていない場合は `last_tick_ms` が None で、起点は pending として扱われる。
- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::send_object_datagram` は `Session::send_object_datagram` をそのまま呼び、Header 完了時刻を渡す経路を持たない。`crates/moq-pub/src/datagram_writer.rs` の `DatagramWriter::write_object` も、Header と payload を組み立てた後にこの wrapper を呼ぶ。
- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::send_object_datagram` は、`SendRequestError::LocalFilterMismatch` だけを `ObjectFilterOutcome::Skip` に写し、`SendRequestError::LocalDatagramTimeout` は `TransportError::Internal` にして呼び出し側へ返す。`ObjectFilterOutcome::Skip` の doc は
  `LocalFilterMismatch` と `LocalSubgroupTimeout` だけを述べる。
- `timing.datagram_header_complete_ms` の保持件数には `MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION` があり、上限超過時は最も古い Group の記録を破棄する。この保持と再送の扱いは既存のテストで固定されている。
- `tests/test_session` の datagram の配送タイムアウトのテストは、`tick` と `send_object_datagram` の呼び出し時刻が同じ前提で、Header の提供から送信まで遅れがあるケースを覆っていない。

## 設計方針

- Object Header の最終バイトを提供した時刻 (ミリ秒) を明示的に受け取る Object Datagram の送信 API を追加する。新しい API は、その時刻を `datagram_header_complete_ms` の起点として記録する。
- 既存の `Session::send_object_datagram` は互換性のため残し、`last_tick_ms` を使う近似を維持する。doc とコメントに、Header の完了から送信 API 呼び出しまで遅れがあると、タイムアウトの満了が遅れることを明記する。新しいコードと example は明示的な時刻を渡す API を使う。
- `last_tick_ms` がまだ None の間は、新しい API も既存 API と同じく配送タイムアウトの判定を保留する。新しい API では渡された Header 完了時刻を保持し、最初の tick 以降にその時刻と現在時刻の差で判定する。既存 API は従来どおり最初の tick で起点を確定する。
- 新しい API でも、配送タイムアウトの有効値は `OBJECT_DELIVERY_TIMEOUT` と `SUBGROUP_DELIVERY_TIMEOUT` の小さい方とし、status や Properties の検証、フィルタ評価、MSF_COMPRESSION の検証は既存の送信経路と同じ順序で行う。Header 完了時刻から現在時刻までの経過が有効なタイムアウト以上なら、その送信呼び出しで `SendRequestError::LocalDatagramTimeout` を返し、datagram を送信しない。
- 既存の `datagram_header_complete_ms` の保持上限、最も古い Group の破棄、タイムアウト後の記録を残す挙動は変えない。
- `Session::tick` の時刻と新しい API に渡す時刻が同じ Session の時刻系であることを doc に明記する。呼び出し側が単調増加の時刻を渡す責任を持つ。
- `MoqtClient::send_object_datagram` と `DatagramWriter::write_object` の経路でも、Header の最終バイトを提供した時刻を Session に渡せるようにする。writer が時刻を保持しない場合は、呼び出し元から時刻を受け取るか、Session の tick と共有する単調時計を渡す設計にする。
- `MoqtClient::send_object_datagram` は `SendRequestError::LocalDatagramTimeout` も `ObjectFilterOutcome::Skip` に写し、配送タイムアウトによる drop を publisher の致命的エラーにしない。`ObjectFilterOutcome::Skip` の doc と `DatagramWriter` のログを、フィルタ不通過と配送タイムアウトの両方を表すように更新する。

## 完了条件

- 新しい送信 API に、`send_object_datagram` の呼び出し tick より前の Header 完了時刻を渡した場合に、その時刻から配送タイムアウトを計測し、タイムアウトを経過した送信呼び出しで `LocalDatagramTimeout` になること。
- `Session::tick` を呼ぶ前は、新しい送信 API も配送タイムアウトを理由に datagram を破棄せず、最初の tick 後に Header 完了時刻から経過を判定できること。
- 新しい API でも、有効な配送タイムアウトが `OBJECT_DELIVERY_TIMEOUT` と `SUBGROUP_DELIVERY_TIMEOUT` の小さい方になること。
- 既存の `send_object_datagram` の近似と、その doc の制約が明記されていること。
- 配送タイムアウトのない subscription では、新しい API でも datagram がタイムアウトで破棄されないこと。
- 既存の保持上限、最も古い Group の破棄、同じ datagram の再送の扱いが変わらないこと。
- `MoqtClient::send_object_datagram` と `DatagramWriter::write_object` の経路で、Header 完了時刻が Session まで渡ること。
- `MoqtClient::send_object_datagram` が `LocalDatagramTimeout` を `ObjectFilterOutcome::Skip` として返し、`DatagramWriter::write_object` が送信をスキップして次の Object に進むこと。
- 上記のテストと、既存の datagram 送信のテストの非退行があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Subgroup の配送タイムアウト (FIN 後の all data committed) の扱い。
- `Session::tick` の時刻系の変更。
- Object Delivery Mode の判定や配送タイムアウトの値の自動選択。
