# tokio-moq の PUBLISH に MessageParameters と応答を待たない送信を追加する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21

## 目的

moq-pub が SUBSCRIBE_TRACKS の結果として PUBLISH を送るとき、`SUBSCRIBE_TRACKS_ID` を
載せ、複数の SUBSCRIBE_TRACKS へファンアウトする必要がある。現行の
`MoqtClient::publish_track` は `MessageParameters` を取らず、PUBLISH_OK / REQUEST_ERROR まで
待つため、`SUBSCRIBE_TRACKS_ID` を載せられず、遅い購読者 1 人で他の配信を止めてしまう。

## 現状

- `crates/tokio-moq/src/moqt_client.rs` の `MoqtClient::publish_track` は
  `MessageParameters` を引数に取らず、`with_auth_parameters(MessageParameters::new(),
  &self.auth_tokens)` を `Session::send_publish` に渡す。`with_auth_parameters` の doc は、
  PUBLISH / SUBSCRIBE / FETCH / REQUEST_UPDATE の AUTHORIZATION_TOKEN をこの単一経路で
  付与し、送信経路を追加するときも本関数を通すことを求めている。
  `docs/missing-features.md` の 5.2 に同じ制約が記載されている。
- `src/session/subscription/send.rs` の `Session::send_publish` は任意の
  `MessageParameters` を受け付け、`PUBLISH_ALLOWED_PARAMS` のスコープ検証を行う。
  `SUBSCRIBE_TRACKS_ID` は自動付与しない。対応する自側 Publisher の `TrackSubscription`
  がある場合、`Session::send_publish` は
  `MessageParameters::resulting_publish_parameters` で初期購読パラメータを導出して
  呼び出し側が渡したパラメータへマージし (呼び出し側の明示値が優先)、
  `Session::validate_outgoing_subscribe_tracks_publish` と
  `Session::record_outgoing_subscribe_tracks_publish` で prefix 一致・PUBLISH_SKIPPED 後の
  PUBLISH・重複 PUBLISH・TRACK_PROPERTY_FILTER を検証する。対応要求が無い場合は
  スコープ検証などだけであり、要求の照合はアプリの責務である。
- `MoqtClient::send_publish_skipped` はあるが、PUBLISH を応答待ちなしで送る API がない。
  PUBLISH_OK をアプリが観測する経路もない (`SessionEvent::RequestOkReceived` は
  `is_notable_event` に含まれず、`SessionDriver::drain_events` で配送対象外にされる)。
  REQUEST_ERROR は `SessionEvent::RequestErrorReceived` として `next_event` に配送済みである。
- `MoqtClient::publish_track` は送信後に `wait_subscription_resolved` で応答を待つ。

## 設計方針

- 既存の `MoqtClient::publish_track` は残し、`MessageParameters` を取る
  `publish_track_with_parameters` と、応答を待たずに送る `send_publish_track` を追加する。
  どちらも `MessageParameters` と `TrackProperties` を引数に取る。
- `publish_track_with_parameters` は `Session::send_publish` の後に `drain_events` を呼び、
  `wait_subscription_resolved` で PUBLISH_OK / REQUEST_ERROR を待って request id を返す。
- `send_publish_track` は `pub async fn ... -> Result<u64, SendPublishTrackError>` とし、
  `Session::send_publish` の後に `drain_events().await?` を呼んで PUBLISH の送信を完了させ、
  request id を返す。`wait_subscription_resolved` は呼ばない。
- `SendPublishTrackError` は tokio-moq に追加する専用のエラー型で、
  `Session::send_publish` のエラーを `SendRequest(SendRequestError)` として保持する variant と、
  `drain_events` などの `TransportError` を保持する variant を持つ。これにより
  `SendRequestError::LocalFilterMismatch` を他の記録前失敗と区別できる
  (0536 の TRACK_PROPERTY_FILTER 不通過を PUBLISH_SKIPPED と区別するため)。
  `publish_track_with_parameters` と既存の `publish_track` の戻り値は変えない。
- 2 つの新 API は `publish_track` と同じく
  `with_auth_parameters(parameters, &self.auth_tokens)` を通して AUTHORIZATION_TOKEN を
  付与する。呼び出し側が渡した `SUBSCRIBE_TRACKS_ID` とその他のパラメータは tokio-moq で
  追加・変更せず core に渡す。
- `SUBSCRIBE_TRACKS_ID` は呼び出し側が `MessageParameters` に載せる。core は前記のとおり
  `SUBSCRIBE_TRACKS_ID` を自動付与せず、対応する自側 Publisher の `TrackSubscription` が
  ある場合に初期購読パラメータのマージと検証を行う。対応要求が無い場合の要求の照合は
  アプリの責務である。tokio-moq は core のマージ結果をそのまま送信する。
- PUBLISH_OK の配送は、既存の同期 API の `next_event` に `RequestOkReceived` が増えないよう、
  `send_publish_track` で送った request id だけを対象にする。tokio-moq は送信済みの
  request id を保持し、`SessionEvent::RequestOkReceived` のうち対象の request id だけを
  `notable_events` に積む。対象の request id の PUBLISH_OK は、その request id で最初に
  受信した `RequestOkReceived` であり、同じ request id の REQUEST_UPDATE_OK は
  `request_kind` でも区別できないため受信順で判断する。REQUEST_ERROR は既存の
  `RequestErrorReceived` の配送をそのまま使う。
- 既存の `publish_track` の送信内容、戻り値、`next_event` に届くイベントは変えない。
  `send_publish_skipped` も変えない。

## 完了条件

- `publish_track_with_parameters` で `SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を送信し、
  PUBLISH_OK / REQUEST_ERROR を待てること。
- `send_publish_track` で `SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を応答待ちなしで送信し、
  request id を取得できること。`send_publish_track` の戻り直後、PUBLISH_OK を待たずに
  PUBLISH が wire へ出ていること。
- `send_publish_track` の PUBLISH_OK を `next_event` の `RequestOkReceived` で観測でき、
  REQUEST_ERROR を既存の `RequestErrorReceived` で観測できること。
- `send_publish_track` が `Session::send_publish` の記録前失敗を区別して返し、
  `LocalFilterMismatch` を他の記録前失敗と区別できること。
- `send_publish_track` 以外で送った request の `RequestOkReceived` は、従来どおり
  `next_event` に配送されないこと。
- 既存の `publish_track` と `send_publish_skipped` の送信内容・戻り値・イベント列が
  非退行であること。
- `docs/missing-features.md` §5.2、`crates/tokio-moq/README.md` の `MoqtClient` API 一覧、
  `MoqtClient::publish_track` / 新 API / `MoqtClient::next_event` の rustdoc を実装に合わせて
  更新すること (0515 は実装に伴うドキュメント更新を扱わないため、本 issue で更新する)。
- 上記の単体テストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- PUBLISH_NAMESPACE の API 変更。
- SUBSCRIBE_TRACKS の送信 API の変更。
- moq-pub の SUBSCRIBE_TRACKS 対応。

## 解決方法

- `MoqtClient::publish_track_with_parameters` と `MoqtClient::send_publish_track` を追加し、
  呼び出し側の `MessageParameters` を PUBLISH に載せられるようにした。AUTHORIZATION_TOKEN は
  既存の `with_auth_parameters` 経路で付与し、`SUBSCRIBE_TRACKS_ID` などは変更せずに core へ
  渡す。
- `send_publish_track` は PUBLISH_OK を待たずに request id を返し、PUBLISH_OK を
  `SessionEvent::RequestOkReceived` として `next_event` で観測できるようにした。
  配送対象は `send_publish_track` で送った request id の最初の 1 件だけで、REQUEST_ERROR は
  既存の `RequestErrorReceived` で観測できる。request id は PUBLISH_OK / REQUEST_ERROR /
  RequestTerminated / PUBLISH_DONE / close で回収する。
- `SendPublishTrackError` を追加し、`Session::send_publish` が PUBLISH を送出せずに返した
  失敗 (`SendRequest`) と、その後の `drain_events` の transport 失敗 (`Transport`) を区別した。
  `SendRequestError::LocalFilterMismatch` を保持するため、0536 の TRACK_PROPERTY_FILTER 不通過を
  PUBLISH_SKIPPED と区別できる。
- 既存の `publish_track` は `publish_track_with_parameters` へ委譲し、送信内容・戻り値・
  イベント列を維持した。`send_publish_skipped` は変更していない。
- 自側 PUBLISH_DONE 後の遅延 PUBLISH_OK / REQUEST_UPDATE を吸収するため、`Subscription` に
  `local_publish_done_sent` を追加し、`Session::is_local_publish_done_terminated` で判定する
  ようにした。これにより `Pending(Publisher)` から PUBLISH_DONE を送った後でも、遅延した
  PUBLISH_OK / REQUEST_UPDATE でセッションを閉じない。
- テストを追加した。`publish_track_with_parameters` の PUBLISH_OK 待ち・REQUEST_ERROR・
  SUBSCRIBE_TRACKS_ID の透過、`send_publish_track` の応答待ちなし送信・REQUEST_OK 配送・
  REQUEST_ERROR 配送・REQUEST_UPDATE_OK 非配送・GOAWAY 後の `SendRequest`・encode 失敗の
  `Transport`、既存 `publish_track` の RequestOkReceived 非配送、および PUBLISH_DONE 後の遅延
  PUBLISH_OK / REQUEST_UPDATE 吸収を固定した。
- `crates/tokio-moq/README.md`、`docs/missing-features.md` §5.2、`MoqtClient` の rustdoc を
  更新した。
