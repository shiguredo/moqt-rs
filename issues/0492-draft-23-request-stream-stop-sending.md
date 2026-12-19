# namespace request の STOP_SENDING を Session に通知する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) は、request をキャンセルする実装が、まだ開いているストリームの方向を送信側は `RESET_STREAM`、受信側は `STOP_SENDING` で強制終了すると定める。request が SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS、PUBLISH_NAMESPACE のいずれであっても、キャンセルの観測は Session の request state に反映されなければならない。

固定している QUIC、QMux、WebTransport のトランスポートは、STOP_SENDING を受信した時点で送信方向の RESET_STREAM を自動で送る。現行の MOQT 層は、その観測を Session に伝える `MoqtClient::terminate_request_stream_by_stop_sending` の対象判定で namespace request を除外しているため、namespace request の STOP_SENDING が Session に届かず、subscription や FETCH
と違って STOP_SENDING を契機に request が終端されない。peer が送る RESET_STREAM の close 経路を待つ状態になる。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::handle_stop_sending` は、`StopSendingObserved` の stream id から送信中の request id を引き、`MoqtClient::terminate_request_stream_by_stop_sending` を呼ぶ。
- `MoqtClient::terminate_request_stream_by_stop_sending` の `known` 判定は `Session::subscription`、`Session::fetch`、`Session::track_status_request` だけを確認する。`Session::publish_namespace_request`、`Session::namespace_subscription`、`Session::track_subscription` を確認しない。
- `src/session/core.rs` の `Session::recv_request_stream_closed` は、`RequestTable::PublishNamespace`、`RequestTable::NamespaceSubscription`、`RequestTable::TrackSubscription` を含む全 request table の終端処理を持ち、`RequestStreamEnd::Reset` を受け取ると namespace request も `Terminated` にして
  `RequestTerminated` を発行する。STOP_SENDING を受けた時点では I/O 層がこの関数を呼ばないため、namespace request だけが終端されない。peer がその後 RESET_STREAM を送る場合は、bidi close の受信経路で終端されることがある。
- 固定している `tobi-quic`、`shiguredo_qmux`、`shiguredo_http2` は、STOP_SENDING の受信時に送信方向の RESET_STREAM を自動で生成する (RFC 9000 §3.5、QMux の `on_stop_sending`、WebTransport over HTTP/2 の STOP_SENDING capsule)。したがって、MOQT 層に不足しているのは送信方向の reset ではなく、STOP_SENDING の観測を Session の request 終端へ伝える処理である。
- `src/session/core.rs` の `Session::recv_request_stream_closed` は、未知の request id に対する close を `PROTOCOL_VIOLATION` にする。I/O 層の `known` 判定は、回収済みの request への STOP_SENDING でセッションを閉じないための防御でもある。
- `tests/test_session/namespace.rs` の `namespace_request_can_be_cancelled` は自側の `Session::stop_sending` をテストしている。peer から受信した STOP_SENDING を Session に通知する経路と、namespace request の STOP_SENDING の処理をテストするものはない。
- [0308](closed/0308-draft-23-stop-sending-reset-open-streams.md) は subscription と FETCH のデータストリームの自動 reset を扱った。本 issue の対象は namespace request の bidi request stream の終端通知であり、0308 のデータストリームの reset とは別である。

## 設計方針

- `MoqtClient::terminate_request_stream_by_stop_sending` の `known` 判定に、`publish_namespace_request`、`namespace_subscription`、`track_subscription` を追加する。request table ごとの公開 accessor を I/O 層で列挙する代わりに、Session に request の有無と種別を問い合わせる API を追加する場合は、既存の accessor と同じ判定規則を使う。
- STOP_SENDING を受けた namespace request は、`Session::recv_request_stream_closed(request_id, RequestStreamEnd::Reset { .. })` と同じ経路で終端する。Session の namespace request の終端処理は既に存在するため、新しい終端ロジックは増やさない。
- トランスポートが送信方向の RESET_STREAM を自動で送るため、Session から `ResetRequestStream` を追加で発行しない。同じ理由で、`handle_stop_sending` で送信ストリームを再度 reset しない。
- 回収済みまたは未知の request id に対する STOP_SENDING は、既存の `known` 判定と `Session::recv_request_stream_closed` の拒否経路に従う。I/O 層が request を保持していない場合は Session に通知しない。
- RESET_STREAM と STOP_SENDING の両方で同じ request の終端を観測した場合は、既存の `terminated_request_streams` と二重通知ガードで no-op にする。
- 他の request 種別 (SUBSCRIBE、PUBLISH、FETCH、TRACK_STATUS) の STOP_SENDING 処理は変更しない。

## 完了条件

- PUBLISH_NAMESPACE、SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS の bidi request stream で STOP_SENDING を受信したときに、Session の request state が終端され、`SessionEvent::RequestTerminated` が発行されること。
- namespace request の STOP_SENDING でセッションが `Established` のままであり、他の request や data stream が継続すること。
- 同じ request に対して RESET_STREAM と STOP_SENDING の両方を観測しても、二重終了や未知 id の `PROTOCOL_VIOLATION` が起きないこと。
- 回収済みの request への STOP_SENDING がセッションを閉じないこと。
- SUBSCRIBE、PUBLISH、FETCH、TRACK_STATUS、namespace request の既存の STOP_SENDING 処理が非退行であること。
- 上記の namespace request ごとのテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- data stream の STOP_SENDING の処理。既存の実装を維持する。
- トランスポートが STOP_SENDING に対して RESET_STREAM を生成する動作。固定依存のトランスポートが実装済みである。
- request stream 上の GOAWAY による期限切れ reset。
