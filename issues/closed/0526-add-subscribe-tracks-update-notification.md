# SUBSCRIBE_TRACKS の REQUEST_UPDATE と終了を publisher アプリへ通知する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21

## 目的

moq-pub が active な SUBSCRIBE_TRACKS の prefix / PAUSED / TRACK_PROPERTY_FILTER の変化と
終了に追随できるようにする。core は namespace 系の REQUEST_UPDATE を内部で適用し、
REQUEST_UPDATE_OK を自動送出するが、アプリへ通知しない。そのため、prefix が広がった後に
新しく一致した Track へ PUBLISH を送れず、終了した要求へ PUBLISH を送り続けるおそれがある。

## 現状

- `src/session/subscription/recv.rs` の `Session::handle_peer_request_update` は、
  `RequestTable::TrackSubscription` の更新を `Session::handle_update_for_track_subscription`
  で適用し、`Session::respond_update_for_namespace_request` で REQUEST_UPDATE_OK を自動送出する。
- `src/session/types.rs` の `SessionEvent` に、SUBSCRIBE_TRACKS の更新を表す variant がない。
  終了は既存の `SessionEvent::RequestTerminated { kind: RequestKind::SubscribeTracks, .. }`
  として発行済みだが、tokio-moq が配送しない。
- `TrackSubscription` は適用済みの prefix を `track_namespace`、累積パラメータを
  `parameters` に別々に持つ。`TrackSubscription.parameters` の doc は「適用済みの prefix は
  `track_namespace` を参照する」としている。prefix を含まない REQUEST_UPDATE は
  `parameters` に `TRACK_NAMESPACE_PREFIX` を追加しないが、一度 prefix 更新を受けた後の
  累積 `parameters` には過去の `TRACK_NAMESPACE_PREFIX` が残り得る。
- `Session::track_subscription` は core の `pub fn` であり、tokio-moq の
  `wait_namespace_request_resolved` と `terminate_request_stream_by_stop_sending` が既に
  参照している。アプリが `MoqtClient` 経由で参照する公開 API はない
  (`MoqtClient::track_subscription_state` は `#[cfg(test)]` のみ)。
- `crates/tokio-moq/src/moqt_client.rs` の `is_notable_event` は、`RequestTerminated` のうち
  MalformedTrack だけを配送し、通常の SUBSCRIBE_TRACKS 終了をアプリへ届けない。
- `Session::handle_peer_request_update` が SUBSCRIBE_TRACKS の REQUEST_UPDATE を拒否する
  場合、`Session::reject_request_update` は `Session::send_request_error` を呼び、
  `Session::send_err_for_subscribe_tracks` が `NamespaceRequestState::Terminated` に遷移させる。
  この経路では `RequestTerminated` が peer の FIN を待つ FIN 交換完了まで発行されない。
  `Session::validate_outgoing_subscribe_tracks_publish` は `Terminated` の entry を検査せず、
  `Session::stop_sending` は SUBSCRIBE_TRACKS の状態を `Terminated` にするが
  `RequestTerminated` を発行しない。

## 設計方針

- SUBSCRIBE_TRACKS の REQUEST_UPDATE を適用した後に、request id と累積パラメータを持つ
  イベント `SessionEvent::SubscribeTracksUpdated { request_id, track_namespace, parameters }`
  を発行する。`track_namespace` は適用済みの prefix (`TrackSubscription.track_namespace`)、
  `parameters` は累積パラメータの現在値 (`TrackSubscription.parameters`) とする。
  prefix を運ばない REQUEST_UPDATE でも、イベントの `track_namespace` は現在の prefix に
  なる。`parameters` に `TRACK_NAMESPACE_PREFIX` が残っていても、prefix は `track_namespace`
  を正とする。`parameters` は現在値のスナップショットとして扱い、PAUSED が現れない場合は
  既定値 0 (未設定なら 0)、TRACK_PROPERTY_FILTER が現れない場合はフィルタなしと解釈する。
  PAUSED は REQUEST_UPDATE で省略すると既存値が維持され (draft-ietf-moq-transport-23
  §9.19.18)、TRACK_PROPERTY_FILTER は省略すると既存値が維持され、Length 0 で削除される
  (§3.3.2 / §9.19.14)。`MessageParameters::merge_from` はこの規則で累積値を更新するため、
  削除後の `parameters` にはフィルタが現れない。検証で拒否した REQUEST_UPDATE では
  イベントを発行しない。
- SUBSCRIBE_TRACKS の終了は専用の
  `SessionEvent::SubscribeTracksTerminated { request_id }` で publisher アプリへ通知する。
  既存の `RequestTerminated` の配送方式は変えない。イベントは `TrackSubscription` が
  `NamespaceRequestState::Terminated` に最初に遷移した時点で 1 回だけ発行し、既に
  `Terminated` の entry では再発行しない。
  対象は、peer の REQUEST_ERROR 受信、peer の RESET_STREAM、requester 側の peer FIN、
  GOAWAY timeout、Session が REQUEST_UPDATE を拒否して REQUEST_ERROR を送ったとき、
  とする。イベントは publisher と subscriber の両方の
  `TrackSubscription` に発行する。アプリ自身が起点の `forget_track_subscription`、
  `stop_sending`、`Session::send_request_error` による終了は、アプリが既に知っているため
  通知しない。この規則により、Session が自動拒否した場合も peer FIN を待たずに終了を
  観測できる。
  responder 側の SUBSCRIBE_TRACKS は REQUEST_OK を fin なしで送り、REQUEST_ERROR で
  終える経路は `send_err_for_subscribe_tracks` が先に `Terminated` にするため、
  FIN 交換完了が最初の `Terminated` 遷移になることはない。FIN 交換完了後も再発行しない。
- `SubscribeTracksTerminated` を発行する時点で、Session はその request id を
  `terminated_request_streams` に記録する。アプリはイベントの直後に
  `forget_track_subscription` を呼んでよい。その後で peer の FIN または RESET_STREAM が
  届いても、`Session::recv_request_stream_closed` は既に終端した request として no-op で
  吸収し、セッションを PROTOCOL_VIOLATION で閉じない。既存の `RequestTerminated` は従来
  どおり FIN 交換などの終端で発行され、新しいイベントとは独立して配送される。
  `Session::forget_subscription` が `peer_fin_received` と `local_fin_sent` を削除するのと
  同様に、`forget_track_subscription` はそれらに加えて `rejected_request_ids` も削除する
  (`Session::forget_subscription` 自体は変更しない)。
  `recv_request_stream_closed` の `terminated_request_streams` による no-op 分岐でも
  `rejected_request_ids`、`local_fin_sent`、`peer_fin_received` を削除し、終端した request の
  記録がセッション寿命まで残らないようにする。
- tokio-moq の `next_event` で `SubscribeTracksUpdated` と `SubscribeTracksTerminated` を
  配送し、`is_notable_event` と `drain_events` の網羅性を更新する。
- 既存の REQUEST_UPDATE_OK の自動送出とパラメータ検証は変えない。
- 初期受理は既存の `SessionEvent::SubscribeTracksReceived` と `ClientEvent::Request` で
  観測できる。更新と終了を上記のイベントで運ぶため、`MoqtClient` に SUBSCRIBE_TRACKS の
  状態参照 API は追加しない。
- 本 issue は core と tokio-moq の通知基盤までを対象とし、moq-pub の SUBSCRIBE_TRACKS
  ライフサイクル対応 (0529) は範囲外とする。既存の派生 PUBLISH 購読を維持する判断も
  0529 で行う。

## 完了条件

- SUBSCRIBE_TRACKS の REQUEST_UPDATE で prefix / PAUSED / TRACK_PROPERTY_FILTER を更新すると、
  publisher アプリへ `SubscribeTracksUpdated` が届き、`track_namespace` と累積パラメータを
  読めること。prefix のみ、PAUSED のみ、TRACK_PROPERTY_FILTER のみ、複合の各更新で、
  `track_namespace` が常に現在の prefix であること。
- 拒否された REQUEST_UPDATE では `SubscribeTracksUpdated` が発行されないこと。
- TRACK_PROPERTY_FILTER の Length 0 削除では、`SubscribeTracksUpdated` の
  `parameters` からフィルタが消えていること。
- SUBSCRIBE_TRACKS が peer REQUEST_ERROR 受信、peer RESET_STREAM、requester 側 peer FIN、
  GOAWAY timeout、Session による REQUEST_ERROR 送信で終了したとき、
  `SubscribeTracksTerminated` が 1 回だけ届くこと。publisher と subscriber の両方で
  届くこと。特に Session が REQUEST_UPDATE を拒否した直後、peer FIN を待たずに届くこと。
- アプリ自身の `forget_track_subscription`、`stop_sending`、`send_request_error` では
  `SubscribeTracksTerminated` が発行されないこと。
- `SubscribeTracksTerminated` の直後に `forget_track_subscription` を呼び、その後に peer の
  FIN または RESET_STREAM が届いてもセッションが閉じないこと。
- 上記の後始末で、`peer_fin_received`、`local_fin_sent`、`rejected_request_ids` の
  request id が回収されること。`terminated_request_streams` は遅延 close を吸収するため
  保持し、`MAX_TRACKED_REQUEST_IDS` の上限で抑えられること。
- 既存の REQUEST_UPDATE_OK の自動送出とパラメータ検証が非退行であること。
- 既存の `RequestTerminated` の配送 (MalformedTrack のみ) が非退行であること。
- `docs/moqt.md` の namespace 系 §9.5 の記述、`SessionEvent` と新 variant の rustdoc、
  `MoqtClient::next_event` の notable イベント列挙 (`is_notable_event` と全件一致させる。
  既存の MalformedTrack と namespace 系の記載漏れも含む)、`crates/tokio-moq/README.md`、
  `skills/shiguredo-moqt/SKILL.md` の `SessionEvent` の表を実装に合わせて更新すること。
- 上記の単体テストがあること。core のテストは `tests/test_session/namespace.rs` と
  `src/session` の既存テスト、tokio-moq のテストは
  `crates/tokio-moq/src/moqt_client.rs` の既存テストに置く。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- REQUEST_UPDATE の検証規則の変更。
- PUBLISH の送信 API の変更。
- moq-pub の SUBSCRIBE_TRACKS ライフサイクル対応。
- アプリが現在の SUBSCRIBE_TRACKS の状態を参照する `MoqtClient` の公開 API の追加。

## 解決方法

- `SessionEvent::SubscribeTracksUpdated { request_id, track_namespace, parameters }` を追加し、
  SUBSCRIBE_TRACKS の REQUEST_UPDATE を適用した publisher 側で、適用済み prefix と累積パラメータの
  現在値を通知するようにした。prefix / PAUSED / TRACK_PROPERTY_FILTER / 複合の各更新で発行し、
  検証で拒否した更新や `locally_terminated` の request では発行しない。TRACK_PROPERTY_FILTER の
  Length 0 削除では累積パラメータからフィルタが消える。
- `SessionEvent::SubscribeTracksTerminated { request_id }` を追加し、peer の REQUEST_ERROR /
  RESET_STREAM / requester 側 peer FIN / GOAWAY timeout / Session が REQUEST_UPDATE を拒否して
  REQUEST_ERROR を送ったときに、publisher / subscriber の両方の `TrackSubscription` で 1 回だけ
  発行するようにした。アプリ自身の `forget_track_subscription` / `stop_sending` /
  `send_request_error` では発行しない。
- 終了通知は I/O 指示イベントより後に積む。peer FIN では `FinishRequestStream` の後、
  GOAWAY timeout では `ResetRequestStream` の後、自動拒否では REQUEST_ERROR の送信指示の後で、
  `RequestTerminated` より前に届く。peer REQUEST_ERROR では `RequestErrorReceived` より前に届く。
- `forget_track_subscription` と `terminated_request_streams` の no-op close 分岐で
  `peer_fin_received` / `local_fin_sent` / `rejected_request_ids` を回収し、request stream の
  GOAWAY deadline も解除するようにした。`terminated_request_streams` は遅延 close の吸収用に保持する。
  ただし PUBLISH_DONE 受信後に malformed track で終端した subscription は、存続中に遅延 fill
  fetch stream を受理するため `rejected_request_ids` の記録を残す。subscription の破棄後に
  回収する。
- `MoqtClient::next_event` で両イベントを配送するよう `is_notable_event` と `drain_events` を
  更新し、`next_event` の notable 一覧に既存の MalformedTrack と namespace 系の記載漏れも含めて
  揃えた。
- `docs/moqt.md`、`SessionEvent` の rustdoc、`skills/shiguredo-moqt/SKILL.md`、
  `crates/tokio-moq/README.md` を更新した。
- テストを追加した。更新イベントの prefix / PAUSED / TRACK_PROPERTY_FILTER / 複合、拒否時の
  非発行、終了通知の各経路・両ロール・Pending・二重終端抑止・イベント順序、forget 後の遅延
  FIN / RESET_STREAM、内部集合の回収、tokio-moq の notable 判定を固定した。
