# namespace request の STOP_SENDING を Session に通知する

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) は、request をキャンセルする実装が、まだ開いているストリームの方向を送信側は `RESET_STREAM`、受信側は `STOP_SENDING` で強制終了すると定める。request が SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS、PUBLISH_NAMESPACE のいずれであっても、キャンセルの観測は Session の request state に反映されなければならない。

固定している QUIC、QMux、WebTransport のトランスポートは、STOP_SENDING を受信した時点で送信方向の RESET_STREAM を自動で送る。現行の MOQT 層は、その観測を Session に伝える `SessionDriver::terminate_request_stream_by_stop_sending` の対象判定で namespace request を除外しているため、namespace request の STOP_SENDING が Session に届かず、subscription や FETCH
と違って STOP_SENDING を契機に request が終端されない。peer が送る RESET_STREAM の close 経路を待つ状態になる。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の `SessionDriver::handle_stop_sending` は、`StopSendingObserved` の stream id から送信中の request id を引き、`SessionDriver::terminate_request_stream_by_stop_sending` を呼ぶ。`SessionDriver` は `MoqtClient` の内部ドライバーであり、`MoqtClient` の公開 `stop_sending` (自側 local cancel) とは別である。
- `SessionDriver::terminate_request_stream_by_stop_sending` の `known` 判定は `Session::subscription`、`Session::fetch`、`Session::track_status_request` だけを確認する。`Session::publish_namespace_request`、`Session::namespace_subscription`、`Session::track_subscription` を確認しない。
- `Session::recv_request_stream_closed` は、`RequestTable::PublishNamespace`、`RequestTable::NamespaceSubscription`、`RequestTable::TrackSubscription` を含む全 request table の終端処理を持つ。ただし namespace request の close 関数は state を `Terminated` にするだけで `request_streams` から entry を除去しない。このため
  `terminated_request_streams` による二重通知ガードは、同じ namespace request に RESET_STREAM と STOP_SENDING の両方が届くと機能せず、`RequestTerminated` が二重に発行される。
- 自側が送信方向を FIN した request は `SessionDriver` の `bidi_sends` から外れるため、`request_id_for_outgoing_stream` で引けない。FIN 後に届く STOP_SENDING は本 issue の対象外である (範囲外を参照)。
- 固定している `tobi-quic`、`shiguredo_qmux`、`shiguredo_http2` は、STOP_SENDING の受信時に送信方向の RESET_STREAM を自動で生成する (RFC 9000 §3.5、QMux の `on_stop_sending`、WebTransport over HTTP/2 の STOP_SENDING capsule)。したがって、MOQT 層に不足しているのは送信方向の reset ではなく、STOP_SENDING の観測を Session の request 終端へ伝える処理である。
- `crates/tokio-moq/src/peer_harness.rs` の `TestPeer` は peer が受信した STOP_SENDING の観測 (`recv_stop_sending`) を持つが、client が開いた bidi request stream へ STOP_SENDING を送る helper を持たない。bidi request stream の送信半を RESET_STREAM する helper もない。`tests/test_session` は Session
  層だけで、`SessionDriver::handle_stop_sending` 経路を実行できない。
- `crates/tokio-moq/src/moqt_client.rs` の自由関数 `is_notable_event` と `SessionDriver::drain_events` は、`RequestTerminated` のうち `MalformedTrack` だけを `next_event` に配送する。STOP_SENDING を `recv_request_stream_closed(Reset)` として処理した場合の終端理由は `MalformedTrack` ではないため、I/O テストで `next_event` から
  `RequestTerminated` を観測できない。
- `tests/test_session/namespace.rs` の `namespace_request_can_be_cancelled` は自側の `Session::stop_sending` をテストしている。peer から受信した STOP_SENDING を Session に通知する経路と、namespace request の STOP_SENDING の処理をテストするものはない。
- [0308](closed/0308-draft-23-stop-sending-reset-open-streams.md) は subscription と FETCH のデータストリームの自動 reset を扱った。本 issue の対象は namespace request の bidi request stream の終端通知であり、0308 のデータストリームの reset とは別である。

## 設計方針

- `SessionDriver::terminate_request_stream_by_stop_sending` の `known` 判定に、`publish_namespace_request`、`namespace_subscription`、`track_subscription` を追加する。Session に request の有無と種別を問い合わせる API を追加する場合は、既存の accessor と同じ判定規則を使う。
- namespace request の close 関数 (`close_publish_namespace_on_stream_end`、`close_namespace_subscription_on_stream_end`、`close_track_subscription_on_stream_end`) は、state を `Terminated` にしたうえで `request_streams` から entry を除去し、`peer_fin_received` と `local_fin_sent`
  の記録も除去する。subscription の close 処理と同じ後始末に揃える。これにより `recv_request_stream_closed` の二重通知ガードが namespace request でも機能する。
- STOP_SENDING を受けた namespace request は、`Session::recv_request_stream_closed(request_id, RequestStreamEnd::Reset { .. })` と終端処理を共有する。新しい終端ロジックは増やさない。I/O 層は known 判定後、同じ `recv_request_stream_closed` 経路で Session に通知する。
- トランスポートが送信方向の RESET_STREAM を自動で送るため、Session から `ResetRequestStream` を追加で発行しない。同じ理由で、`SessionDriver::handle_stop_sending` で送信ストリームを再度 reset しない。
- I/O 層が Session に request を保持していない場合 (未知または回収済みの request) は、既存の known 判定と `Session::recv_request_stream_closed` の拒否経路に従う。namespace request は自動回収の対象ではなく、アプリが forget する経路も本 issue では追加しない。二重通知の吸収は Session の終端済み request ガードで行う。
- RESET_STREAM と STOP_SENDING の両方で同じ request の終端を観測した場合は、request_streams の除去と `terminated_request_streams` の二重通知ガードで no-op にする。
- 既存の `MoqtClient::next_event` のイベント配送方針は変更しない。STOP_SENDING 由来の `RequestTerminated` をアプリへ配送しない方針を維持する。I/O テストで Session への通知結果を観測するため、`MoqtClient` に `#[cfg(test)]` の namespace request 状態参照 helper を追加し、I/O テストではその helper で `Terminated` を確認する。Session 層のテストは `SessionEvent::RequestTerminated` を直接確認する。
- SUBSCRIBE、PUBLISH、FETCH、TRACK_STATUS の STOP_SENDING 処理は変更しない。

## 完了条件

- PUBLISH_NAMESPACE、SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS の bidi request stream で、peer からの STOP_SENDING を受信したときに Session の request state が `Terminated` になり、`SessionEvent::RequestTerminated` が 1 回だけ発行されること。Session は `Established` のままであり、他の request や data stream が継続すること。
- 同じ namespace request に対して RESET_STREAM と STOP_SENDING の両方を、どちらの順でも観測しても、`RequestTerminated` が二重発行されず、未知 id の `PROTOCOL_VIOLATION` が起きないこと。namespace request の close 後に同じ request への 2 回目の close が no-op になること。
- 既に終端済みの namespace request への STOP_SENDING がセッションを閉じないこと。
- SUBSCRIBE、PUBLISH、FETCH、TRACK_STATUS、namespace request の既存の STOP_SENDING 処理が非退行であること。
- Session 層のテスト (`tests/test_session/namespace.rs`) で、namespace request 3 種の close と二重通知ガードを検証すること。
- I/O 層のテストを `crates/tokio-moq/src` の `#[cfg(test)]` テストモジュール (例: `peer_harness.rs` のテストモジュール) に置き、namespace request 3 種の STOP_SENDING が `SessionDriver::handle_stop_sending` から Session に届くことを検証すること。`#[cfg(test)]` helper はクレート内の単体テストでだけ使えるため、`crates/tokio-moq/tests/` の integration
  test には置かない。`TestPeer` に bidi request stream へ STOP_SENDING を送る helper と、必要なら送信半を RESET_STREAM する helper を追加し、`MoqtClient` の `#[cfg(test)]` namespace request
  状態参照 helper で `Terminated` を確認すること。`next_event` で `RequestTerminated` を受け取ることは要求しない。セッションが閉じないことと、既存の `next_event` 配送方針が維持されることも確認すること。テストは QUIC または QMux のいずれか、実際に利用できるハーネスで行う。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- data stream の STOP_SENDING の処理。既存の実装を維持する。
- トランスポートが STOP_SENDING に対して RESET_STREAM を生成する動作。固定依存のトランスポートが実装済みである。
- request stream 上の GOAWAY による期限切れ reset。
- 自側が送信方向を FIN した後に届く STOP_SENDING の処理。送信半を `bidi_sends` から除去している現行構造のため、stream id から request id を引けず、別 issue とする。
- namespace request の自動回収と、回収後に I/O 層が STOP_SENDING を受けるケース。

## 解決方法

namespace request の STOP_SENDING を Session の request 終端に通知し、二重通知ガードを namespace request でも機能させた。

- `src/session/namespace.rs`: `close_publish_namespace_on_stream_end`、`close_namespace_subscription_on_stream_end`、`close_track_subscription_on_stream_end` で state を `Terminated` にした後、`request_streams`、`peer_fin_received`、`local_fin_sent` を除去するようにした。subscription の close
  処理と同じ後始末に揃え、RESET_STREAM と STOP_SENDING が重複しても `terminated_request_streams` のガードで no-op になる。
- `crates/tokio-moq/src/moqt_client.rs`: `SessionDriver::terminate_request_stream_by_stop_sending` の known 判定に `publish_namespace_request`、`namespace_subscription`、`track_subscription` を追加した。テスト用に `#[cfg(test)]` の namespace request 状態参照 helper、`session_state_for_test`、`pump_once_for_test` を追加した。
- `crates/tokio-moq/src/peer_harness.rs`: `TestPeer` に受理済み bidi request stream の受信方向へ STOP_SENDING を送る `stop_sending_accepted_request` と、送信方向を RESET_STREAM する `reset_accepted_request` を追加した。namespace request 3 種について、STOP_SENDING → RESET_STREAM と RESET_STREAM → STOP_SENDING の両順序で
  request が `Terminated`、session が `Established` のままであることを検証するテストを追加した。
- `tests/test_session/namespace.rs`: namespace request 3 種で close を 2 回呼び、`RequestTerminated` が 1 回だけ発行され、2 回目が no-op になり、state が `Terminated`、session が `Established` のままであることを検証するテストを追加した。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通る。
