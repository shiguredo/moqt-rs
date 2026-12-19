# namespace-scoped request の REDIRECT の Track Name を空として検証する

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT) は、namespace-scoped request (SUBSCRIBE_NAMESPACE、PUBLISH_NAMESPACE、SUBSCRIBE_TRACKS) に対する REDIRECT の Redirect target では Track Name が意味を持たず、空でなければならないと定める。空でない Track Name を含む REDIRECT を受信した場合は `INVALID_FIELD` でセッションを閉じる MUST がある。§12.3
(Request Error Codes) も REDIRECT の適用先を定める。

track-scoped request (SUBSCRIBE、PUBLISH、FETCH、TRACK_STATUS) の Redirect target は §2.4.1 (Track Naming) の Full Track Name であり、Track Name は 1 バイト以上でなければならない。空の Track Name は `PROTOCOL_VIOLATION` でセッションを閉じる MUST がある。§9.4.2.1 は namespace-scoped request の Redirect target について §2.4.1
の一般規則に対する個別規則を定めており、namespace-scoped request では空の Track Name が有効である。

現行実装は request の種類を見ずに Track Name を track-scoped の規則で検証するため、仕様に従った空の Track Name の REDIRECT を `PROTOCOL_VIOLATION` で拒否し、逆に namespace-scoped request に空でない Track Name を含む不正な REDIRECT を受理する。送信側も有効な REDIRECT を送出できない。

## 背景

closed の [0393](closed/0393-moqt-draft-23-nonempty-track-name.md) は track-scoped request の Track Name の非空検証を実装し、namespace-scoped request の REDIRECT の Track Name が空でない場合に `INVALID_FIELD` とする検証は、当時 namespace-scoped request
を送受信する経路が無いため先送りした。[0120](closed/0120-bug-redirect-full-track-name-length.md) も同じ前提を置いていた。その後、closed の [0431](closed/0431-add-draft-23-client-server-low-level-api.md) が namespace-scoped request の送受信 API と状態を実装したため、現在では namespace-scoped request の経路が存在する。本 issue は 0393 で先送りした
namespace-scoped REDIRECT の検証を、現在の request 種別を使って実装する。

closed の [0384](closed/0384-moqt-draft-23-request-error-details.md) が REDIRECT Detail の codec を、[0386](closed/0386-moqt-draft-23-session-error-classification.md) が `ROLE_VIOLATION` の終了コードを整備している。関連する open issue は [0504](0504-draft-23-response-validation.md) である。

## 現状

- `Session::validate_peer_redirect` は `Session::handle_peer_request_error` で `Session::locate_request` より前に呼ばれ、request の種別を受け取らない。Track Name を一律に `message::common::validate_track_name` で検証するため、namespace-scoped request の空の Track Name を拒否する一方、namespace-scoped request の空でない Track
  Name を受理する。この関数のコメントには「本ライブラリが送る request は track-scoped 4 種だけ」という 0431 以前の前提が残っている。また、この関数の doc は `ROLE_VIOLATION` を `PROTOCOL_VIOLATION` で閉じると説明しているが、実装と 0386 の判断は `SESSION_ROLE_VIOLATION` である。
- `Session::send_request_error` は `Session::locate_request` より前に `Session::validate_outgoing_track_name` を呼ぶ。Track Name が空のときは request の種類に関係なく拒否し、namespace-scoped request の空でない Track Name は拒否しない。そのため、namespace-scoped request に対する正当な空の REDIRECT を送出できず、逆に不正な空でない Track Name
  を送出できる。関数のコメントには同じく「本ライブラリが応答する request は track-scoped 4 種だけ」という前提が残っている。
- `src/message.rs` の `Redirect` の doc には、codec が要求種別を知らないため Track Name の空の可否を判定せず Session 層が検証するという説明と、「本ライブラリが送信する request は track-scoped 4 種だけ」という 0431 以前の前提が併記されている。codec の `Redirect::encode_to` / `Redirect::decode_from` は空の Track Name を表現でき、`tests/test_message.rs` の
  `redirect_with_empty_track_name_round_trips` がその round-trip を既に固定している。
- Session 層で namespace-scoped request の Track Name 規則を扱う REDIRECT テストは無い。`tests/test_session/request_stream.rs` の既存 Session 層 REDIRECT テストには、Track Name 規則を確認する
  `redirect_empty_track_name_for_subscribe_closes_session`、`redirect_nonempty_track_name_for_subscribe_accepted`、`redirect_nonempty_track_name_for_fetch_accepted`、`send_request_error_redirect_empty_track_name_rejected` のほか、必須 Detail 欠落の
  `server_receives_redirect_missing_detail_closes_session`、Connect URI role の `server_receives_redirect_nonzero_connect_uri_closes_session` / `server_receives_redirect_zero_connect_uri_accepted` / `client_receives_redirect_nonzero_connect_uri_accepted`、適用外 Detail の
  `server_receives_inapplicable_redirect_detail_accepted`、cancel 後の遅延 REDIRECT の `late_request_error_with_redirect_closes_session` がある。Track Name 規則を確認するテストのコメントには「本ライブラリが送る request は track-scoped 4 種だけ」「track-scoped request には Track Name 制約がない」という誤った前提が残っている。また
  `server_receives_redirect_nonzero_connect_uri_closes_session` の doc は `PROTOCOL_VIOLATION` としているが、assertion は `SESSION_ROLE_VIOLATION` である。`redirect_nonempty_track_name_for_subscribe_accepted` と
  `redirect_nonempty_track_name_for_fetch_accepted` は非空を受理するケースだけを確認している。
- `tests/test_session/goaway/absorb.rs` の `request_stream_goaway_timeout_does_not_absorb_invalid_response_content` は、追跡中の request と `forget` 済みの追跡されていない request の両方で、非ゼロ Connect URI の REDIRECT が `SESSION_ROLE_VIOLATION` になることを既に固定している。

## 設計方針

- 受信側では、`Session::handle_peer_request_error` で `Session::locate_request` を先に呼び、その結果 (`Option<RequestTable>`) を `Session::validate_peer_redirect` に渡す。Track Name の検証は次の順序で行う。
  1. Error Code が REDIRECT でなければ検証しない。
  2. REDIRECT Error Detail が無ければ、request の追跡有無にかかわらず `MALFORMED_MESSAGE` でセッションを閉じる。
  3. 自側が server で Connect URI が空でなければ、request の追跡有無にかかわらず `ROLE_VIOLATION` でセッションを閉じる。
  4. request が追跡されている場合は request 種別に応じて Track Name を検証する。namespace-scoped request では空を受理し、空でない場合は `INVALID_FIELD` でセッションを閉じる。track-scoped request では空を `PROTOCOL_VIOLATION` で拒否し、空でない場合を受理する。
  5. request が追跡されていない場合は Track Name を検証せず、`UNEXPECTED_MESSAGE` でセッションを閉じる。これにより、必須 Detail の欠落と Connect URI の role 違反は `UNEXPECTED_MESSAGE` より先に検証され、追跡されていない request の Track Name は検証されない。
- 送信側では、`Session::send_request_error` で `Session::locate_request` を Track Name 検証より前に呼ぶ。追跡されている request については、namespace-scoped request で空の Track Name を受理し、空でない場合は `SESSION_INVALID_FIELD` を返して拒否する。track-scoped request で空の場合は既存どおり `SESSION_PROTOCOL_VIOLATION`
  を返して拒否し、空でない場合を受理する。拒否は `send_err_for_*` による状態遷移、クレジット回復、イベント発行より前に行い、状態やイベントを残さない。追跡されていない request ID では Track Name を検証せず、既存の `request_id not found for send_request_error` の `PROTOCOL_VIOLATION` を返す。
- この issue は namespace-scoped request の REQUEST_ERROR に対する role / state 検証を追加しない。0504 が role / state 検証を実装する場合も、`handle_peer_request_error` の既存の位置関係を維持し、REDIRECT の Error Detail 検証 (必須 Detail、Connect URI の role、Track Name) を role / state 検証より先に行う。0504 の role / state テストは、Error
  Detail が有効な REQUEST_ERROR を対象にする。本 issue が追加する namespace-scoped / track-scoped request の Track Name 種別検証の受信テストは、自側が requester で、初回応答待ちまたは outstanding な REQUEST_UPDATE を待っている request を対象とする。0504 が担当するのは namespace request の
  REQUEST_ERROR における requester / responder の role と応答待ち state の検証である。Connect URI の role 違反と、追跡されていない request の `UNEXPECTED_MESSAGE` は本 issue の Error Detail 検証に含まれる。本 issue と 0504 に依存関係はない。
- 既存の `server_receives_redirect_nonzero_connect_uri_closes_session` と `late_request_error_with_redirect_closes_session` は、Track Name 種別検証の受信テストの対象外であり、現行挙動を維持する。
- ワイヤ経由のテストは、`RequestError` を encode して decode したメッセージを Session に渡す形で行う。Track Name の空・非空、Connect URI の role、追跡されていない request の Track Name スキップは decode が受理する入力なので、ワイヤ経由と直接 Session API の両方でテストする。必須 REDIRECT Detail の欠落は decode 自体が `MALFORMED_MESSAGE` として拒否するため、Session の検証順は直接
  Session API でテストし、codec の拒否は既存の codec テストで確認する。
- `src/message.rs` の `Redirect` の doc、`src/session/core.rs` の `Session::validate_peer_redirect` / `Session::send_request_error` のコメントと doc、`tests/test_session/request_stream.rs` の誤った前提を持つテストコメントを、request 種別に応じた検証と現在の利用可能な request 種別に合わせて更新する。`Session::validate_peer_redirect` の
  `ROLE_VIOLATION` の終了コードに関する doc の記述は、実装と 0386 に合わせて `SESSION_ROLE_VIOLATION` とする。
- 送信側の `Session::send_request_error` の rustdoc には、namespace-scoped request では空の Track Name の REDIRECT が有効であることを反映する。`Session::validate_outgoing_track_name` の doc は、track-scoped request の Track Name 検証であることが分かる表現にする。

## 完了条件

- 自側が requester で、初回応答待ちまたは outstanding な REQUEST_UPDATE を待っている SUBSCRIBE_NAMESPACE、PUBLISH_NAMESPACE、SUBSCRIBE_TRACKS の各 request で、空の Track Name の REDIRECT を受理し、空でない Track Name の REDIRECT を `INVALID_FIELD` でセッション終了すること。
- 自側が requester で、初回応答待ちまたは outstanding な REQUEST_UPDATE を待っている SUBSCRIBE、PUBLISH、FETCH、TRACK_STATUS の各 request で、空の Track Name の REDIRECT を `PROTOCOL_VIOLATION` で拒否し、空でない Track Name の REDIRECT を受理すること。
- `Session::send_request_error` が、namespace-scoped request では空の Track Name を受理し、空でない Track Name を `SESSION_INVALID_FIELD` で拒否し、track-scoped request では空の Track Name を `SESSION_PROTOCOL_VIOLATION` で拒否し、空でない Track Name を受理すること。拒否時は request の状態を遷移させず、イベントも積まないこと。
- 追跡されていない request への REDIRECT でも、REDIRECT の必須 Detail の欠落が `MALFORMED_MESSAGE` として、server の非ゼロ Connect URI が `ROLE_VIOLATION` として、`UNEXPECTED_MESSAGE` より先に検証されること。Track Name の検証は行われず、最終的に `UNEXPECTED_MESSAGE` になること。
- 追跡されていない request ID への `Session::send_request_error` は、Track Name を検証せずに既存の `request_id not found for send_request_error` の `PROTOCOL_VIOLATION` を返すこと。
- Track Name の空・非空、Connect URI の role、追跡されていない request の Track Name スキップを、ワイヤ decode 経由と直接 Session API の両方でテストすること。必須 REDIRECT Detail の欠落は直接 Session API でテストし、codec の `MALFORMED_MESSAGE` は既存または追加の codec テストで確認すること。
- `tests/test_message.rs` の `redirect_with_empty_track_name_round_trips` と、既存の Session 層 REDIRECT テスト
  (`redirect_empty_track_name_for_subscribe_closes_session`、`redirect_nonempty_track_name_for_subscribe_accepted`、`redirect_nonempty_track_name_for_fetch_accepted`、`send_request_error_redirect_empty_track_name_rejected`、`server_receives_redirect_missing_detail_closes_session`、
  `server_receives_redirect_nonzero_connect_uri_closes_session`、`server_receives_redirect_zero_connect_uri_accepted`、`client_receives_redirect_nonzero_connect_uri_accepted`、`server_receives_inapplicable_redirect_detail_accepted`、`late_request_error_with_redirect_closes_session`) の挙動を維持すること。
- `tests/test_session/goaway/absorb.rs` の `request_stream_goaway_timeout_does_not_absorb_invalid_response_content` の既存挙動を維持し、追跡されていない request でも Connect URI の role 検証が Track Name 検証スキップや `UNEXPECTED_MESSAGE` より先に行われることを固定すること。
- `src/message.rs` の `Redirect` の doc、`src/session/core.rs` の `Session::validate_peer_redirect` / `Session::send_request_error` のコメントと doc、`tests/test_session/request_stream.rs` のテストコメントから track-scoped 4 種だけを前提にした記述を除き、request 種別に応じた検証へ更新すること。`Session::validate_peer_redirect` の
  doc と `server_receives_redirect_nonzero_connect_uri_closes_session` のコメントにある `ROLE_VIOLATION` の終了コードの記述も実装と一致させること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- REQUEST_ERROR のその他の Error Detail の検証。REDIRECT の Track Name の規則に限定する。
- アプリが REDIRECT の移動先へ実際に再接続する処理。
- 0504 が扱う namespace request の REQUEST_ERROR の role / state 検証。本 issue は Error Detail の検証だけを追加する。

## 解決方法

REDIRECT の Track Name を request 種別に応じて検証するようにした。

- `src/session/core.rs`: `Session::handle_peer_request_error` で `Session::locate_request` を先に呼び、結果を `Session::validate_peer_redirect` に渡すようにした。REDIRECT の Track Name は namespace-scoped request では空を受理し、空でなければ `SESSION_INVALID_FIELD` で閉じる。track-scoped request では空を
  `SESSION_PROTOCOL_VIOLATION` で拒否し、空でなければ受理する。追跡されていない request では必須 Detail と Connect URI の role を検証したうえで Track Name を検証せず、`UNEXPECTED_MESSAGE` にする。
- `src/session/core.rs`: `Session::send_request_error` も `Session::locate_request` を先に呼び、`Session::validate_outgoing_redirect_track_name` で request 種別に応じて Track Name を検証するようにした。拒否は `send_err_for_*` の状態遷移、クレジット回復、イベント発行より前に行い、未知の request ID では Track Name を検証せず既存の not found エラーを返す。
- `src/message.rs`、`src/session/core.rs`、`tests/test_session/request_stream.rs` の track-scoped 4 種だけを前提にしたコメントを、現在の request 種別と検証内容に合わせて更新した。`validate_peer_redirect` の `ROLE_VIOLATION` の終了コードに関する doc の齟齬も修正した。
- `tests/test_session/redirect.rs` を追加し、全 7 request 種別について初期応答待ちと (REQUEST_UPDATE を受け付ける種別は) Established の更新応答待ち、空・非空の Track Name、ワイヤ decode 経由と直接 API、未追跡 request の Detail / Connect URI role / Track Name スキップ、送信側の受理・拒否と状態・イベント非変更を確認した。既存の REDIRECT テストと codec テストの挙動も維持している。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通る。
