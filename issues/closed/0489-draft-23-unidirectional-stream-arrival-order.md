# 制御ストリームより先に到着した既知のデータストリームでセッションを閉じない

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §6.3 (Session Initialization) は、Object を含む単方向ストリームが制御ストリームより先に到着し得るとし、実装は制御ストリームと SETUP が完了するまでデータをバッファできる、またはバッファしたくない場合やサポートしないメッセージのストリームを reset できると定める。§6.4.1 (Unidirectional Streams) が `INVALID_STREAM_HEADER` を要求するのは未知のストリーム型の場合である。§11.5.1
(Padding Streams) は、受信側が PADDING ストリームのデータをすべて破棄しなければならず、送受信のどちらの端点もいつでも PADDING ストリームを cancel できると定める。

現行の I/O 層は、最初に受け取った単方向ストリームを無条件に制御ストリームとして読み、`0x2F00` 以外を `Session::recv_control_stream_type` に渡して `INVALID_STREAM_HEADER` でセッションを閉じる。制御ストリームより先に FETCH_HEADER、SUBGROUP、PADDING ストリームが到着すると、正当な通信でありながらセッションが終了する。

closed の [0172](closed/0172-bug-webtransport-control-stream-accept-order.md) は、データストリームが制御ストリームより先に到着した場合の事前バッファリングを未対応の既知の制限として残した。[0288](closed/0288-add-moqt-over-qmux.md) は、QMux でも制御ストリームを peer 起動の最初の単方向ストリームとして扱う制約を明示した。本 issue はその制約を解除し、制御ストリームより前の既知のデータストリームを保持して、セッションを閉じずに SETUP 後にデータプレーンへ渡す。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::establish_quic`、`MoqtClient::establish_qmux`、`MoqtClient::establish_wt`、`MoqtClient::establish_wt_h2` は、最初の単方向受信ストリームを制御ストリームとして `recv_control_stream_type` に渡す。
- `crates/tokio-moq/src/moqt_client.rs` の `ControlStream::read_stream_type` は先頭 varint を peek するだけで消費しない。`recv_control_stream_type` は最初のストリームが `0x2F00` 以外ならセッションを閉じる。データストリームが先に到着した場合、この経路に乗ってしまう。
- `crates/tokio-moq/src/transport.rs` の `StreamAcceptor::accept_recv_stream` は、利用側へ `RecvStream` を返す。利用側は `peek_stream_type` で先頭 varint を読み、`DataPlaneHandle::recv_data_stream_type` に型を登録してからデータプレーンで本体を読む。`DataPlaneHandle::recv_data_stream_type` は `(DataStreamId, stream_type)` を受け取り、ストリーム自体は保持しない。
- `src/session/data.rs` の `Session::recv_data_stream_type` は、SETUP 前のデータストリームを `BeforeSessionEstablished` として扱い、呼び出し側にバッファまたは破棄の判断を委ねている。既知のストリーム型の分類は `src/stream.rs` の `classify_data_stream_type` が持つ。
- `src/session/core.rs` の `Session::recv_control_stream_type` は `0x2F00` 以外を `INVALID_STREAM_HEADER` で拒否する。
- `crates/tokio-moq/src/peer_harness.rs` は QUIC 直接接続と QMux を対象とし、WebTransport over HTTP/3 / HTTP/2 のハーネスは持たない。既存のストリーム型不一致テストの対象は `0x2F01` で、制御ストリームより先に既知のデータストリームが到着するケースは無い。peer_harness は QUIC 経路の peer が受信する STOP_SENDING を観測する API を持たず、QMux でも `TestPeer::new_qmux` が
  `QmuxSession` の `stop_sending_rx` を破棄している。WebTransport のテスト用サーバーも、クライアントから届く STOP_SENDING をテストで観測する API を必要とする。
- `crates/tokio-moq/src/moqt_client.rs` の QMux 確立処理のコメントは、peer の最初の単方向ストリームが制御ストリームであるという 0288 時点の前提を残している。

## 設計方針

- 4 つの `establish_*` は、制御ストリームを受理するまで単方向ストリームの受理を繰り返す。各ストリームの先頭 varint を読み、次のように分類する。
  1. `0x2F00` の場合は制御ストリームとして扱う。読み取った varint を保持したまま `ControlStream` に渡し、従来どおり SETUP の受信へ進む。
  2. 既知のデータストリーム型 (`classify_data_stream_type` が `Fetch` または `Subgroup` を返すもの) の場合は、読み取った varint を保持したストリームを SETUP 完了まで保持する。セッションは閉じない。
  3. PADDING ストリームの場合は保持しない。§11.5.1 に従い、`STREAM_CANCELLED` (0x1) で当該ストリームだけを STOP_SENDING し、制御ストリームの受理を続ける。PADDING を保持してデータを読まないと flow control を消費するためである。
  4. 未知のストリーム型の場合は、既存の `INVALID_STREAM_HEADER` 終了経路でセッションを閉じる。
- §6.3 の reset MAY は採用しない。FETCH_HEADER / SUBGROUP はバッファ SHOULD に従って保持し、PADDING だけを §11.5.1 に従って保持せず cancel する。
- 制御ストリームより前に複数の既知データストリームが到着しても、すべて保持する。保持するストリームの集合は 1 本に限らない。
- 読み取ったストリーム型の varint は失わない。`RecvStream` に、先頭 varint を再供給する再生用の表現を追加し、SETUP 完了後に `StreamAcceptor::accept_recv_stream` が返すストリームから利用側が改めて `peek_stream_type` で型を読めるようにする。`DataPlaneHandle::recv_data_stream_type` の引数契約は変更しない。
- 型判定のために `RecvStream::receive_chunk` から読み取ったチャンクは、varint より後ろの未消費バイトも含めて保持する。再生用表現と `ControlStream` の初期バッファには、型 varint だけでなく、そのチャンクで既に読み取った未消費バイト全体を渡す。FETCH_HEADER / SUBGROUP のヘッダや SETUP 本文が型 varint と同じチャンクに含まれていても失わない。
- 型とストリームを分離した新しい受信 API は追加しない。既存の `StreamAcceptor::accept_recv_stream` の契約を維持し、利用側は型 varint を再読出しして `DataPlaneHandle::recv_data_stream_type` を呼ぶ。
- `StreamAcceptor` が SETUP 前に保持したストリームを所有し、`accept_recv_stream` は通常のトランスポートキューから受ける前に保持分を返す。これにより、最初のストリームを `accept_recv_stream` の利用側が失うことはない。`moq-sub`、`moq-pub`、`e2e-tests` の `accept_recv_stream` 利用側は、型 varint を再読出しできるため変更不要である。
- `RecvStream` と `StreamAcceptor` は公開 enum である。variant や保持状態の追加は公開 API の破壊的変更になるため、CODEBASE.md の「破壊的変更を恐れないこと」に従い、破壊的変更として扱う。リポジトリ内の `accept_recv_stream` 利用側は変更不要だが、公開 enum を直接 match する外部利用者には互換性がない。rustdoc と関連テストを更新し、`CHANGES.md` は CODEBASE.md の規約に従い更新しない。
- 制御ストリームと判定した場合に読み取った varint を戻すため、`ControlStream` に初期バッファを渡す内部 API を追加する。制御ストリームの SETUP 読み取りは既存の `recv_control_stream_type` と `recv_message` の検証を維持する。
- 未知のストリーム型を通知して `INVALID_STREAM_HEADER` でセッションを閉じる `Session` API を追加する。既存の `Session::recv_control_stream_type` の終了処理と終了コードを共通化し、制御ストリームの `0x2F00` 検証の挙動は変えない。
- 実装中に `crates/tokio-moq/src/webtransport_h3.rs` の `WtSession::close` が `WT_CLOSE_SESSION` カプセルを HTTP/3 の DATA フレームで包まず生のカプセルで送っていることが判明した。既知データストリームの先着とは独立した不具合だが、未知のストリーム型で送る `INVALID_STREAM_HEADER` を H3 の peer が観測できないため、`Capsule::encode_as_data_frame` で DATA フレームに包む修正も本 issue に含める。
- QUIC 直接接続、QMux、WebTransport over HTTP/3、WebTransport over HTTP/2 の 4 経路すべてで、同じ分類・保持・拒否の規則を使う。QMux では 0288 が残した「制御ストリームは最初の単方向ストリーム」という制約を解除し、関連コメントを更新する。2 本目以降の制御ストリームの扱いは既存のままとする。
- PADDING 先着時の STOP_SENDING を確認するため、テスト用の peer 側観測基盤を整える。QUIC は `crates/tokio-moq/src/quic/connection.rs` のサーバー接続で STOP_SENDING の観測を開始できるようにし、`crates/tokio-moq/src/peer_harness.rs` の `TestPeer` に待機 API を追加する。QMux は `TestPeer::new_qmux` が `stop_sending_rx` を保持するようにし、同じ待機 API
  を使う。WebTransport over HTTP/3 は既存のテスト用サーバーが `ServerConnection` を直接使うため、サーバー側の QUIC 接続で STOP_SENDING を観測するテスト用 API を追加する。WebTransport over HTTP/2 は既存のテスト用サーバーループで `WtEvent::StopSending` を観測する。既存 API で足りない部分は、各モジュールにテスト用の観測 API を追加する。
- テスト配置:
  - QUIC 直接接続: `crates/tokio-moq/src/peer_harness.rs` に、peer が制御ストリームより先に FETCH_HEADER / SUBGROUP / PADDING を送るテストを追加する。PADDING 先着時の STOP_SENDING は peer_harness に追加する待機 API で観測する。
  - QMux: `crates/tokio-moq/src/qmux.rs` の既存の `MoqtClient::establish_qmux` テストを拡張し、制御ストリームより先に既知データストリームを送る。PADDING 先着時の STOP_SENDING は `TestPeer` が保持する receiver で観測する。
  - WebTransport over HTTP/3: `crates/tokio-moq/src/webtransport_h3.rs` の既存の `MoqtClient::establish_wt` テストを拡張する。
  - WebTransport over HTTP/2: `crates/tokio-moq/src/webtransport_h2.rs` に `MoqtClient::establish_wt_h2` のループバックテストを追加し、制御ストリームより先に既知データストリームを送る。
  - 4 経路のそれぞれで、PADDING 先着、既知データストリームの複数先着、未知ストリーム型の `INVALID_STREAM_HEADER` を確認する。
  - 型 varint と FETCH_HEADER ヘッダ、SUBGROUP ヘッダ、SETUP 本文がそれぞれ同じチャンクで届くケースを追加し、型判定後に後続バイトが欠落しないことを確認する。

## 完了条件

- 最初の単方向ストリームが既知のデータストリーム (FETCH_HEADER、SUBGROUP) であっても、セッションが `INVALID_STREAM_HEADER` で閉じないこと。
- 最初の単方向ストリームが PADDING の場合は保持せず、`STREAM_CANCELLED` で当該ストリームを STOP_SENDING し、セッションを閉じずに制御ストリームの受理を続けること。
- 制御ストリームの到着前に既知のデータストリームが 2 本以上到着しても、すべて保持し、セッションを閉じないこと。
- 制御ストリームが到着して SETUP が完了した後、保持したデータストリームが `StreamAcceptor::accept_recv_stream` から取得でき、利用側が先頭の型 varint を再読出しできること。保持したストリームの所有は `StreamAcceptor` にあり、既存の `accept_recv_stream` 利用側が最初のストリームを見失わないこと。
- 型 varint と FETCH_HEADER ヘッダ、SUBGROUP ヘッダ、SETUP 本文が同じチャンクで到着しても、再生用表現と `ControlStream` の初期バッファに未消費バイト全体が保持され、SETUP 完了後にヘッダとデータを欠落なく処理できること。
- 制御ストリームより前に未知のストリーム型が到着した場合は、既知データストリームの前後を問わず、従来どおり `INVALID_STREAM_HEADER` でセッションを閉じること。
- `DataPlaneHandle::recv_data_stream_type` の引数契約を変更せずに、保持したデータストリームをデータプレーンで処理できること。
- QUIC、QMux、WebTransport over HTTP/3、WebTransport over HTTP/2 の 4 経路それぞれで、制御ストリームより先に既知データストリームが到着するテストがあること。
- WebTransport over HTTP/3 で未知のストリーム型を受信したとき、client が `INVALID_STREAM_HEADER` (0x200) で閉じ、peer がその終了コードを観測できること。`WT_CLOSE_SESSION` は HTTP/3 の DATA フレームとして送る。
- 4 経路それぞれで、PADDING 先着時に STOP_SENDING が `STREAM_CANCELLED` (0x1) で送出されることを観測するテストがあること。QUIC は `crate::quic` のサーバー接続に追加する STOP_SENDING 観測と `peer_harness` の待機 API、QMux は `TestPeer` が保持する receiver、WebTransport over HTTP/3 はテスト用サーバー側の QUIC 接続の STOP_SENDING 観測、WebTransport over HTTP/2
  はテスト用サーバーループの `WtEvent::StopSending` を使う。
- STOP_SENDING 観測のために必要な `crate::quic` のサーバー接続、`peer_harness` の `TestPeer`、WebTransport H3 / H2 のテスト用サーバー側の変更を実装に含めること。
- `RecvStream` / `StreamAcceptor` の公開 API 変更を破壊的変更として扱い、rustdoc と関連テストを更新していること。`CHANGES.md` は更新しないこと。
- `crates/tokio-moq/src/moqt_client.rs` の 0288 時点の「制御ストリームは最初の単方向ストリーム」という前提のコメントと、`peer_harness` の提供機能コメント、関連するテストコメントを現在の挙動に合わせて更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 2 本目以降の制御ストリームの扱い。
- 制御ストリーム以外のストリーム型の追加や変更。
- PADDING ストリームのデータをアプリへ渡すこと。PADDING は §11.5.1 に従って破棄する。

## 解決方法

制御ストリームを受理するまで単方向ストリームを分類し、SETUP 完了まで既知のデータストリームを保持するようにした。

- `crates/tokio-moq/src/moqt_client.rs`: `accept_early_uni_stream` を追加し、QUIC、QMux、WebTransport over HTTP/3、WebTransport over HTTP/2 の 4 つの確立処理で制御ストリームを受理するまで単方向ストリームを繰り返し受理するようにした。`0x2F00` は制御ストリーム、FETCH_HEADER / SUBGROUP は `RecvStream::Prefetched` として保持、PADDING は
  `STREAM_CANCELLED` (0x1) で STOP_SENDING、未知の型は `Session::recv_unknown_unidirectional_stream_type` により `INVALID_STREAM_HEADER` で終了する。制御ストリームは `ControlStream::with_initial_bytes` で読み取ったバイト列を戻す。
- `crates/tokio-moq/src/transport.rs`: 型判定で読み取ったチャンクの未消費バイト全体を再生する `RecvStream::Prefetched` と、保持ストリームを到着順に通常キューより先に返す `StreamAcceptor::Prefetched` を追加した。既存の `accept_recv_stream` 利用側は型 varint を再読出しでき、`DataPlaneHandle::recv_data_stream_type` の引数契約は変えていない。
- `src/session/core.rs`: 未知の単方向ストリーム型を通知して `INVALID_STREAM_HEADER` でセッションを閉じる `Session::recv_unknown_unidirectional_stream_type` を追加した。
- `crates/tokio-moq/src/webtransport_h3.rs`: `WtSession::close` が `WT_CLOSE_SESSION` を `Capsule::encode_as_data_frame` で HTTP/3 の DATA フレームとして送るよう修正した。未知のストリーム型の終了コードを H3 の peer が観測するために必要だった。
- `crates/tokio-moq/src/peer_harness.rs`、`crates/tokio-moq/src/quic/connection.rs`: QUIC のサーバー接続で STOP_SENDING を観測できるようにし、`TestPeer` に `recv_stop_sending` を追加した。QUIC の既知データストリーム先着、複数保持、同一チャンク、PADDING cancel、既知データ後の未知型のテストを追加した。
- `crates/tokio-moq/src/qmux.rs`、`crates/tokio-moq/src/webtransport_h2.rs`、`crates/tokio-moq/src/webtransport_h3.rs`: QMux、H2、H3 のそれぞれで、制御ストリームより前の既知データストリームの保持、PADDING の STOP_SENDING、未知型の `INVALID_STREAM_HEADER` を実トランスポートで確認するテストを追加した。H2 / H3 は既存のテストサーバーまたは新設したループバックサーバーを使う。
- `crates/moq-sub/src/pipeline/tests/peer_harness_integration_tests.rs`: 制御ストリームより前に到着した FETCH_HEADER / SUBGROUP を QUIC で保持し、`stream_reader::peek_stream_type` と `DataPlaneHandle::recv_data_stream_type` を通してデータプレーンで処理できることを確認するテストを追加した。
- `src/session/core.rs`、`crates/tokio-moq/src/moqt_client.rs`、`crates/tokio-moq/src/qmux.rs`、`crates/tokio-moq/src/peer_harness.rs` の関連コメントを現在の挙動に合わせて更新した。
- `RecvStream` / `StreamAcceptor` の公開 enum 変更は破壊的変更として扱い、`CHANGES.md` は更新していない。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通る。
