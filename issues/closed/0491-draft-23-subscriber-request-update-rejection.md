# PUBLISH 起点の subscription で subscriber が REQUEST_ERROR を返せるようにする

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) は、REQUEST_UPDATE の receiver が、その更新が成功したかに応じて REQUEST_UPDATE_OK または REQUEST_UPDATE_ERROR を 1 回だけ返す MUST を定める。失敗した更新を合体して 1 つの REQUEST_UPDATE_ERROR にまとめる場合を除き、受信した REQUEST_UPDATE ごとに応答が必要である。PUBLISH で開始した subscription では publisher も
REQUEST_UPDATE を送ることができ、その receiver は subscriber である。

現行の `Session::send_request_error` は、Established subscription の subscriber 役から呼ぶと `PROTOCOL_VIOLATION` を返してセッションを閉じる。そのため、publisher から届いた REQUEST_UPDATE を subscriber がアプリの判断で拒否できず、更新の失敗に REQUEST_UPDATE_ERROR を返す応答 MUST を満たせない。

## 現状

- `src/session/subscription/dispatch.rs` の `Session::send_err_for_subscription` は Established の subscription で `my_role != TrackRole::Publisher` の場合に `PROTOCOL_VIOLATION` の `SessionError` を返し、セッションを `Closing` に遷移させる。
- `src/session/subscription/dispatch.rs` の `Session::send_subscription_update_rejection` は、subscriber 役の場合は REQUEST_ERROR のみを送出し、PUBLISH_DONE の送出を publisher である peer の責務に委ねる内部経路を持つ。ただしこの経路は自動拒否からしか使われず、公開 API の `send_request_error` からは到達できない。また subscriber 分岐は subscription state を
  `Terminated` に遷移させない。
- `src/session/types.rs` の `Subscription::pending_update_params` は、未応答の REQUEST_UPDATE をグループ単位で保持するキューである。通常の更新は累積して 1 グループに合体し、FILL_PARAMETERS の前後などがグループ境界になる。自動拒否が決まった更新も拒否グループとして積まれる。応答を返すと先頭グループから消費される。
- draft §9.5 は、FILL_PARAMETERS を含む REQUEST_UPDATE を他の REQUEST_UPDATE と合体することを禁止している (§9.19.15 (FILL PARAMETERS Parameter))。FILL_PARAMETERS を含む更新と他の更新を 1 通の REQUEST_ERROR にまとめることは、失敗した更新の合体の例外に該当しない。
- 自動拒否経路の subscriber 分岐は、現在、後続の pending グループを解放して 1 通の REQUEST_ERROR で終わらせる。複数 pending グループがある場合に後続グループを応答なしで破棄する既存挙動を持ち、FILL_PARAMETERS を含む後続グループがある場合は合体禁止の MUST と緊張関係にある。本 issue ではこの既存挙動を変更しない。
- `tests/test_session/subscription/request_update.rs` の `send_request_error_from_subscriber_side_on_established_closes_session` は、REQUEST_UPDATE を受信していない PUBLISH 起点の Established subscriber から `send_request_error` を呼ぶとセッションを閉じることを固定している。
- `tests/test_session/subscription/subscription_limits.rs` の `assert_subscriber_invalid_filter_rejection` は、自側 subscriber の自動拒否後に subscription が `Established` のままであることを期待している。本 issue はこの自動拒否経路の state 遷移を変更しない。
- draft §3.1.2 (Subscription State Management) は、REQUEST_ERROR が「no objects will be delivered」を示し、両 endpoint が関連する状態を直ちに破棄できると定める。

## 設計方針

- 対象は、Established の subscription で、自側が PUBLISH 起点の subscriber (request の receiver) である場合に限定する。すなわち `my_role == TrackRole::Subscriber` かつ自側が request の initiator ではない場合である。SUBSCRIBE 起点の subscriber (自側が initiator) は publisher から REQUEST_UPDATE を受け取れないため、従来どおり `PROTOCOL_VIOLATION` で拒否する。
- 公開 API `Session::send_request_error` の Established subscriber (PUBLISH 起点) 分岐は、REQUEST_UPDATE への拒否として扱い、REQUEST_ERROR を送出する。subscriber は PUBLISH_DONE を送らない。REQUEST_ERROR の送出後に send 方向を FIN し、subscription state を §3.1.2 に従って `Terminated` に遷移させ、pending な更新と MAX_REQUEST_UPDATES のクレジット会計を解放する。
- 応答待ち状態は既存の `pending_update_params` を使い、新しいカウンタやフィールドは追加しない。`send_request_error` の Established subscriber 分岐を受け付けるのは、`pending_update_params` がちょうど 1 グループで、その先頭が自動拒否グループではない場合に限定する。
  - 通常の更新は複数メッセージが 1 グループに合体するため、1 グループに含まれる複数の REQUEST_UPDATE は、合体可能な失敗更新として 1 通の REQUEST_ERROR にまとめられる (§9.5 の例外)。
  - FILL_PARAMETERS を含む更新は他の更新と合体できないため、前後に別のグループがある場合は受け付けない。複数グループを 1 通の REQUEST_ERROR にまとめると FILL_PARAMETERS の合体禁止に反するためである。
  - 自動拒否グループの先頭は、プロトコル層がすでに拒否を決めている。アプリの REQUEST_ERROR でこれを置き換えると応答順序と拒否理由が変わるため、受け付けない。
  - 上記の条件を満たさない場合は、ローカル API の誤用として `SESSION_PROTOCOL_VIOLATION` を返し、セッション状態・イベント・クレジットを変更しない。セッションを閉じない。
- `send_request_error` が受理される場合、対象の 1 グループに含まれる未応答更新をすべて失敗した更新として扱い、1 通の REQUEST_ERROR にまとめて購読を終端する。これは §9.5 の「失敗した更新を 1 つの REQUEST_UPDATE_ERROR にまとめる」例外に従う。pending なグループが 2 つ以上ある場合は上記のとおり拒否するため、FILL_PARAMETERS を含むグループと他のグループをまとめることはない。
- `Session::send_request_error` の publisher 側 Established 分岐は変更しない。publisher が REQUEST_UPDATE を拒否する場合の REQUEST_ERROR + PUBLISH_DONE(UPDATE_FAILED) は従来どおりである。
- Pending の初回 SUBSCRIBE / PUBLISH 拒否も従来どおり `send_request_error` で行える。outstanding REQUEST_UPDATE の検証は Established subscriber (PUBLISH 起点) の分岐にだけ適用する。
- 自動拒否経路 (`send_subscription_update_rejection`) の subscriber 分岐は本 issue では変更しない。自動拒否では REQUEST_ERROR を送出するが、subscription state の遷移は既存のままにする。この経路の state 遷移と、複数 pending グループがある場合に後続グループを応答なしで破棄する既存挙動も範囲外とする。
- subscriber の REQUEST_ERROR 送出後に peer から到着する PUBLISH_DONE は、既存の `handle_peer_publish_done` が受け入れる `Terminated` かつ `publish_done` 未記録の吸収経路で扱う。終端後の state を復活させず、PUBLISH_DONE を記録してイベントを発行する。終端後の遅延 REQUEST_UPDATE や PUBLISH_STATE_NOTIFY の吸収は本 issue の範囲外とし、既存の state 検証に従う。
- 完了条件に合わせて既存テストを更新する。`subscription_limits.rs` の自動拒否テストは既存の `Established` 期待値を維持する。PUBLISH 起点で publisher が subscriber の REQUEST_ERROR を受けて PUBLISH_DONE(UPDATE_FAILED) を送る向きのテストを追加する。

## 完了条件

- PUBLISH 起点の Established subscription で、subscriber 側の `Session::send_request_error` が、未応答の REQUEST_UPDATE がちょうど 1 グループある場合に REQUEST_ERROR を送出し、セッションを閉じないこと。REQUEST_ERROR は FIN 付きで、PUBLISH_DONE を送らないこと。
- 上記の REQUEST_ERROR 送出後、subscription state が `Terminated` になり、`pending_update_params` と `MAX_REQUEST_UPDATES` のクレジット会計が解放されること。REQUEST_ERROR 後に peer から到着する PUBLISH_DONE をセッション終了なく処理できること。
- Established subscriber (PUBLISH 起点) の `send_request_error` が、pending が空の場合、pending が 2 グループ以上の場合、先頭が自動拒否グループの場合に、`SESSION_PROTOCOL_VIOLATION` を返し、セッション状態・イベント・クレジットを変更しないこと。pending が 2 グループ以上になるケース (FILL_PARAMETERS によるグループ境界を含む) をテストすること。
- SUBSCRIBE 起点の subscriber は Established でも従来どおり `send_request_error` を拒否すること。
- publisher 側の失敗応答が従来どおり REQUEST_ERROR と PUBLISH_DONE (UPDATE_FAILED) を送出すること。PUBLISH 起点で publisher が subscriber の REQUEST_ERROR を受信した場合に PUBLISH_DONE(UPDATE_FAILED) を送出する新しい向きのテストを追加すること。
- Pending の初回拒否と、publisher 側 Established の既存 `send_request_error` が従来どおり動作すること。既存の自動拒否経路の subscriber 分岐が `Established` を維持することも回帰確認すること。
- FILL_PARAMETERS を含む REQUEST_UPDATE が pending 1 グループだけの状態で `send_request_error` を呼ぶと、受理されて REQUEST_ERROR が 1 通送出され、`Terminated`、FIN、PUBLISH_DONE なしになることをテストすること。
- 通常の REQUEST_UPDATE が複数受信されて 1 グループに合体している状態で `send_request_error` を呼ぶと、受理されて 1 通の REQUEST_ERROR にまとまることをテストすること。
- 先頭が自動拒否グループである条件は、公開 API からは自動拒否グループが単独で先頭に残る状態を作れないため、条件判定を `Session::has_single_non_rejection_pending_group` に切り出し、`src/session/subscription/dispatch.rs` の単体テストで空・1 通常グループ・2 グループ・単独自動拒否グループを固定すること。
- `tests/test_session/subscription/request_update.rs` の `send_request_error_from_subscriber_side_on_established_closes_session` を、publisher からの REQUEST_UPDATE を受けた subscriber が `send_request_error` で拒否し、publisher が PUBLISH_DONE(UPDATE_FAILED) を送るテストに置き換えること。あわせて、pending
  が空の場合、pending が複数グループの場合、SUBSCRIBE 起点の subscriber、publisher 側の従来動作、遅延 PUBLISH_DONE の吸収を検証すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- subscriber 以外の role からの REQUEST_ERROR の扱い。
- REQUEST_UPDATE のパラメータの内容検証。
- 自動拒否経路 (`send_subscription_update_rejection`) の subscriber 分岐の subscription state 遷移と、複数 pending グループがある場合に後続グループを応答なしで破棄する既存挙動。
- 終端後の遅延 REQUEST_UPDATE と PUBLISH_STATE_NOTIFY の吸収。

## 解決方法

PUBLISH 起点の Established subscriber が、publisher からの REQUEST_UPDATE を REQUEST_ERROR で拒否できるようにした。

- `src/session/subscription/dispatch.rs`: `send_err_for_subscription` の Established subscriber 分岐に、PUBLISH 起点の subscriber (`!is_initiator_self()`) で未応答の REQUEST_UPDATE が 1 グループだけあり、先頭が自動拒否グループでない場合に REQUEST_ERROR を送信して `Terminated` に遷移する経路を追加した。返り値は `Ok(None)` とし、呼出元の
  `send_request_error` が FIN を付けて PUBLISH_DONE を送らない。条件外は `SESSION_PROTOCOL_VIOLATION` を返し、状態・イベント・クレジットを変更しない。SUBSCRIBE 起点の subscriber は従来どおりセッションを閉じ、publisher 側 Established の REQUEST_ERROR + PUBLISH_DONE (UPDATE_FAILED) と、自動拒否経路の subscriber 分岐は変更していない。
- 受理条件の判定を `Session::has_single_non_rejection_pending_group` に切り出し、`src/session/subscription/dispatch.rs` の単体テストで空・1 通常グループ・2 グループ・単独自動拒否グループを固定した。先頭が自動拒否グループの状態は公開 API から作れないため、条件判定を単体テストで検証する。
- `src/session/core.rs`: `send_request_error` の rustdoc に subscriber 経路の条件と PUBLISH_DONE を送らないことを追記した。
- `tests/test_session/subscription/request_update.rs`: `send_request_error_from_subscriber_side_on_established_closes_session` を置き換え、PUBLISH 起点 subscriber の拒否、publisher の PUBLISH_DONE (UPDATE_FAILED) 往復、遅延 PUBLISH_DONE の吸収、未応答なし、単一 FILL_PARAMETERS グループ、合体した複数更新の単一
  REQUEST_ERROR、FILL_PARAMETERS 境界の 2 グループ拒否、SUBSCRIBE 起点 subscriber の拒否を追加した。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通る。
