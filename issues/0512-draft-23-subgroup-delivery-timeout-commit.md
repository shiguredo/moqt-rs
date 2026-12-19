# SUBGROUP_DELIVERY_TIMEOUT の all data committed を観測する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability) は、Subgroup のすべての Object が publish された時点で SUBGROUP_DELIVERY_TIMEOUT のタイマーを開始し、タイマーが満了する前にトランスポートのストリームが "all data committed" 状態に達した場合はリセットしてはならないと定める。

現行の Session は、アプリから `RequestStreamEnd::Fin` の終端通知を受けた時点でタイマーを開始するが、トランスポートが all data committed に達したことを受け取る API を持たない。tick でタイマーが満了すると、all data committed の状態に関係なく `ResetDataStream` を発行する。Sans-I/O の Session はトランスポートの commit 状態を観測できないため、この MUST を満たせない。

## 現状

- `src/session/data.rs` の `Session::close_outgoing_subgroup_stream` は、`RequestStreamEnd::Fin` を受けたときに `subgroup_delivery_fin_ms` へタイマーを登録する。ストリームは `data_streams.outgoing` から除去される。
- `src/session/subscription/dispatch.rs` の購読タイムアウト処理は、`subgroup_delivery_fin_ms` の時間を比較し、満了したストリームに無条件で `ResetDataStream { error_code: STREAM_DELIVERY_TIMEOUT }` を発行する。
- `SessionEvent` に all data committed を通知するイベントはなく、`Session` に対応する通知 API もない。I/O 層は FIN を送信したことと、トランスポートが全データを commit したことを Session に伝えられない。
- `src/session/data.rs` の `Session::send_data_stream_closed` の doc は終端通知を扱うが、all data committed の状態には触れていない。
- `tests/test_session/` の delivery timeout のテストは、FIN 後に tick を進めた場合の reset を固定している。commit 済みのストリームで reset しないケースを表現できない。

## 設計方針

- Session に、I/O 層がストリームの all data committed を通知する API を追加する。通知は stream id ごとに受け取り、FIN 後のタイマー状態と関連付ける。
- タイマー満了時、all data committed を通知済みのストリームは reset しない。タイマーを解除し、その stream の配信タイムアウト追跡を終了する。all data committed の通知がタイマー満了より後に届いた場合は、既に reset 済みとして no-op にする。
- FIN 後のストリームを `data_streams.outgoing` から除去する既存の構造を維持しつつ、commit の通知を受け取れるよう、タイマーまたは別の追跡構造に必要な stream id を残す。
- 通知 API の doc に、Sans-I/O の Session とトランスポートの責務分担、WebTransport の all data committed に相当する状態をどう写像するかを記す。commit の観測手段を持たないトランスポートでは、既存どおりタイマー満了で reset する契約を明記する。

## 完了条件

- FIN 後に all data committed を通知したストリームが、SUBGROUP_DELIVERY_TIMEOUT の満了で reset されないこと。
- FIN 後に all data committed を通知しないストリームが、タイマー満了で `STREAM_DELIVERY_TIMEOUT` の `ResetDataStream` を発行すること。
- all data committed の通知がタイマー満了より後に届いても、二重の reset や状態の復活を起こさないこと。
- 既存の Object Delivery Timeout と、reset 済みストリームの扱いが変わらないこと。
- 上記のテストと、API の doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- トランスポートごとの all data committed の検出実装。本 issue は Session の契約と API を対象にする。
- SUBGROUP_DELIVERY_TIMEOUT の値の自動選択。
