# GOAWAY 送信後の namespace request の拒否判定を自側 role に合わせる

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、publisher が GOAWAY を送った後に新しい request を拒否してよい (MAY) と定める。この MAY の対象は、受信した request に対して自側が publisher として応答するものである。

現行の `Session::accept_peer_request` は `is_publisher_request` を受け取るが、namespace request の呼び出し元は、この値を自側の role と逆に渡している。`Session::handle_peer_publish_namespace` は true、`Session::handle_peer_subscribe_namespace` と `Session::handle_peer_subscribe_tracks` は false を渡す。PUBLISH_NAMESPACE
の受信側は subscriber、SUBSCRIBE_NAMESPACE と SUBSCRIBE_TRACKS の受信側は publisher として応答するため、自側が publisher として応答する種別と一致しない。GOAWAY 送信後に、拒否してよい SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS を受け入れ、拒否対象でない PUBLISH_NAMESPACE を拒否する。

## 現状

- `src/session/core.rs` の `Session::accept_peer_request` は、自側が control GOAWAY を送信済み (`goaway.local_sent`) で、かつ `is_publisher_request` が true のときに `REQUEST_ERROR(GOING_AWAY)` を返す。doc コメントは `is_publisher_request` を「受信した request に対して自側が publisher として応答するか」と説明し、SUBSCRIBE / FETCH /
  TRACK_STATUS を true、PUBLISH を false としている。
- `src/session/namespace.rs` の `Session::handle_peer_publish_namespace` は `Session::accept_peer_request` に true を渡す。PUBLISH_NAMESPACE は publisher が namespace の告知を送る request であり、受信側は subscriber である。
- 同ファイルの `Session::handle_peer_subscribe_namespace` と `Session::handle_peer_subscribe_tracks` は `Session::accept_peer_request` に false を渡す。SUBSCRIBE_NAMESPACE は namespace の購読を要求する request、SUBSCRIBE_TRACKS は namespace に一致する Track の購読を要求する request であり、受信側は publisher として `NAMESPACE` や `PUBLISH` を返す。
- [0114](closed/0114-bug-goaway-new-request-rejection-condition.md) は、GOAWAY 送信後の新規 request 拒否を publisher が応答する request に限定し、`Session::accept_peer_request` に request 種別の引数を追加した。当時は SUBSCRIBE / FETCH / TRACK_STATUS / PUBLISH の 4 種だけが対象で、namespace request は追加されていなかった。
- `tests/test_session/goaway.rs` は SUBSCRIBE、FETCH、TRACK_STATUS、PUBLISH の拒否・受理を固定しているが、PUBLISH_NAMESPACE、SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS の GOAWAY 後の拒否判定を覆っていない。

## 設計方針

- namespace request の呼び出し元の `is_publisher_request` を、自側の role に合わせて修正する。PUBLISH_NAMESPACE は false、SUBSCRIBE_NAMESPACE と SUBSCRIBE_TRACKS は true にする。
- 0114 で決めた方針を維持する。自側が control GOAWAY を送信済みで、受信した request に自側が publisher として応答する場合だけ `REQUEST_ERROR(GOING_AWAY)` で拒否する。GOAWAY を受信しただけの場合、request stream 上の GOAWAY を送った場合、request を送っただけの場合は拒否しない。
- 引数名を `is_publisher_request` から、自側が publisher として応答する request かどうかを表す名前 (たとえば `self_responds_as_publisher`) に変更し、namespace request の role の取り違えを再発しにくくする。
- `Session::accept_peer_request` の doc にある request 種別の列挙に、PUBLISH_NAMESPACE、SUBSCRIBE_NAMESPACE、SUBSCRIBE_TRACKS を追加し、それぞれの role を明記する。
- 既存の SUBSCRIBE / FETCH / TRACK_STATUS / PUBLISH の判定と、`REQUEST_ERROR(GOING_AWAY)` の終了コード・FIN の扱いは変えない。
- namespace request についても、GOAWAY 送信後に peer から新規 request が届いたときに `Session::accept_peer_request` を経由することをテストで固定する。

## 完了条件

- 自側が control GOAWAY を送信済みのとき、peer から新規の SUBSCRIBE_NAMESPACE と SUBSCRIBE_TRACKS を受信すると、`REQUEST_ERROR(GOING_AWAY)` を発行して拒否し、セッションが `Established` のままであること。
- 自側が control GOAWAY を送信済みでも、peer から新規の PUBLISH_NAMESPACE を受信した場合は拒否せず受理すること。
- GOAWAY を送信していないとき、request stream 上の GOAWAY だけを送ったとき、および peer から GOAWAY を受信しただけのときは、namespace request を拒否しないこと。
- 既存の SUBSCRIBE、FETCH、TRACK_STATUS、PUBLISH の GOAWAY 後の拒否・受理が変わらないこと。
- 3 種の namespace request について、GOAWAY 送信後の拒否・受理をテストで固定すること。
- `Session::accept_peer_request` の doc が 7 種の request の拒否条件を説明していること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 0114 で採らなかった「GOAWAY を受信した endpoint が新規 request を拒否する MAY」の採用。
- GOING_AWAY の終了コードの変更。
- namespace request のその他の role 検証と状態検証。
