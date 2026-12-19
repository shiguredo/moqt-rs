# 制御ストリームより先に到着した既知のデータストリームでセッションを閉じない

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §6.3 (Session Initialization) は、Object を含む単方向ストリームや request が制御ストリームより先に到着し得るとし、実装は制御ストリームと SETUP が完了するまでデータをバッファできる、またはサポートしないメッセージのストリームを reset できると定める。§6.4.1 (Unidirectional Streams) が `INVALID_STREAM_HEADER` を要求するのは未知のストリーム型の場合である。

現行の I/O 層は、最初に受け取った単方向ストリームを無条件に制御ストリームとして読み、`0x2F00` 以外を `Session::recv_control_stream_type` に渡して `INVALID_STREAM_HEADER` でセッションを閉じる。既知の FETCH_HEADER、PADDING、SUBGROUP ストリームが制御ストリームより先に到着すると、正当な通信でありながらセッションが終了する。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::establish_quic`、`MoqtClient::establish_qmux`、`MoqtClient::establish_wt`、`MoqtClient::establish_wt_h2` は、最初の単方向受信ストリームを制御ストリームとして `recv_control_stream_type` に渡す。
- `src/session/data.rs` の `Session::recv_data_stream_type` は、SETUP 前のデータストリームを `BeforeSessionEstablished` として扱い、呼び出し側にバッファまたは破棄の判断を委ねている。既知のストリーム型の分類は `src/stream.rs` の `classify_data_stream_type` が持つ。
- `src/session/core.rs` の `Session::recv_control_stream_type` は `0x2F00` 以外を `INVALID_STREAM_HEADER` で拒否する。
- 既存の `crates/tokio-moq/src/peer_harness.rs` のテストは未知のストリーム型 `0x2F01` のみを扱い、既知のデータストリームが先に到着するケースを覆っていない。

## 設計方針

- 最初の単方向ストリームの型を読み、`0x2F00` の場合は従来どおり制御ストリームとして扱う。
- 既知のデータストリーム型の場合は、ストリーム型の varint を消費した状態で保持し、SETUP 完了後に `Session::recv_data_stream_type` へ渡す。SETUP 完了前のデータはバッファするか、実装が保持しない場合は当該ストリームだけを reset する。セッションは閉じない。
- 未知のストリーム型は §6.4.1 に従って `INVALID_STREAM_HEADER` でセッションを閉じる。§6.3 が許す reset は、既知のデータストリームをバッファしない場合、またはサポートしない場合に、制御ストリーム確立前にそのストリームを破棄する場合である。
- 先頭の varint を I/O 層が消費したストリームを、SETUP 完了後にデータプレーンへ渡す API を定める。現行の `DataPlaneHandle::recv_data_stream_type` は呼び出し側が先頭 varint を読む契約であるため、I/O 層が型を読む場合は、型を消費したストリームを渡す既存または新設の API が必要になる。型を失わず、ストリームのバッファリングと flow control を継続する。
- QUIC、QMux、WebTransport (HTTP/3)、WebTransport (HTTP/2) の 4 経路すべてで同じ判定を行う。制御ストリームの到着を待つ処理と、最初のデータストリームを読み切らないようバックプレッシャーをかける処理を揃える。
- 2 本目の制御ストリームの扱いは本 issue の範囲外とし、既存の動作を維持する。

## 完了条件

- 最初の単方向ストリームが既知のデータストリーム (FETCH_HEADER、PADDING、SUBGROUP_HEADER) であっても、セッションが `INVALID_STREAM_HEADER` で閉じないこと。
- その後に制御ストリームが到着した場合に SETUP が完了し、バッファしたデータストリームが SETUP 後に処理されること。保持しない場合は当該ストリームだけが reset され、セッションが維持されること。
- 未知のストリーム型は従来どおり `INVALID_STREAM_HEADER` で拒否すること。
- 先頭 varint を消費したデータストリームを、型とストリームの組でデータプレーンへ渡せること。
- 4 つのトランスポート経路それぞれで、最初の単方向ストリームがデータストリームであるケースのテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 2 本目以降の制御ストリームの扱い。
- 制御ストリーム以外のストリーム型の追加や変更。
