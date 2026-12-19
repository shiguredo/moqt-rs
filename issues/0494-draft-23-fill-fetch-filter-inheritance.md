# fill fetch stream のフィルタ評価と gap 判定を購読に合わせる

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §3.4 (Fill Semantics) は、fill fetch stream が購読のパラメータ (subscriber priority、Range Filters、authorization を含む) を継承し、`FILL_PARAMETERS` 内のパラメータがそれを上書きすると定める。§9.19.15 (FILL PARAMETERS Parameter) も、`FILL_PARAMETERS` から省略されたパラメータは購読の値を使うと定める。§3.3.3 (Combining
Filters) は publisher がすべてのフィルタを通過した Object だけを転送する MUST を課す。

現行実装は、fill fetch stream の送信側で Range Filters を評価せず、受信側の gap 判定でも購読の Range Filters と GROUP_ORDER を継承しない。また、`SUBSCRIBE_OK` 到着前に fill fetch stream を受信すると Largest Object が未確定のまま gap 判定の文脈を失う。本 issue は、fill fetch stream の送信側評価、受信側の gap 判定、`SUBSCRIBE_OK` 到着前の順序をまとめて扱う。

## 現状

- `src/session/data.rs` の `Session::send_fetch_object_with_context` は、fill fetch stream の分岐で Location の範囲と MSF_COMPRESSION の競合だけを検証し、Range Filters を評価せずに `Ok(())` を返す。通常の FETCH 応答は同じ関数で Range Filters を評価している。
- `src/session/data.rs` の `OutgoingFetchStream` と `Session::send_fill_fetch_header` は fill range だけを保持し、継承した Range Filters を保持しない。
- `src/session/track_history.rs` の `FillContext::from_parameters` は、`FILL_PARAMETERS` の中にある Range Filter 型だけを置き換え、内側で省略された他の Range Filter 型を購読から継承しない。`Session::fill_gap_context` は内側で Length 0 の削除だけを行った場合に継承したフィルタを無視し、`GROUP_ORDER` も購読の既定値ではなく既定の昇順で解決する。
- `src/session/data.rs` の `Session::recv_fetch_header` と `Session::apply_fetch_entry` は、`SUBSCRIBE_OK` 到着前の fill fetch stream を `Pending` として受理し、Largest Object が未確定の間の gap 文脈を既定値で処理する。後に SUBSCRIBE_OK が到着しても、失った gap 文脈を再評価しない。
- `tests/test_session/fetch/fill.rs` の既存テスト (`fill_without_inner_filter_inherits_subscription_filter`、`fill_inner_range_filter_violation_rejected_with_invalid_filter` など) は、fill の内側フィルタの継承と検証の一部を確認するが、購読からの Object 系 Range Filters と GROUP_ORDER の継承、Object の送信側評価、および `SUBSCRIBE_OK`
  前の fill fetch stream を覆っていない。

## 設計方針

- fill fetch stream の effective な Range Filters を、購読の Range Filters と `FILL_PARAMETERS` 内の上書き・削除から計算する。`FILL_PARAMETERS` で Length 0 を指定されたフィルタ型は削除、非ゼロの指定は置換、指定のない型は購読から継承する。
- 送信側の `Session::send_fetch_object_with_context` は、fill fetch stream でも通常の FETCH と同じく effective な Range Filters を評価し、通過しない Object を `LocalFilterMismatch` で拒否する。評価に必要な Subgroup ID、Publisher Priority、Object Properties を fill stream の文脈へ渡す。
- 受信側の `FillContext` と `fill_gap_context` は、購読の Range Filters と GROUP_ORDER を継承する。`GROUP_ORDER` が購読と `FILL_PARAMETERS` のどちらにもない場合は、購読の既定の publisher group order を使う。
- fill fetch stream が `SUBSCRIBE_OK` より先に到着した場合は、Largest Object が判明するまで gap 判定を保留するか、判明後に再評価できる文脈を保持する。既定値で文脈を破棄しない。
- 送信側と受信側で同じ effective フィルタの計算を使い、テストで両方向の判定が一致することを確認する。

## 完了条件

- 購読に Range Filters があり、`FILL_PARAMETERS` で一部だけ上書きまたは削除した場合に、fill fetch stream の送信側が継承したフィルタを評価すること。
- fill fetch stream の受信側で、未指定の Range Filters と GROUP_ORDER が購読から継承されること。
- `SUBSCRIBE_OK` 到着前に fill fetch stream を受信しても、Largest Object の確定後に gap 判定が正しく行われること。
- 上記の送信側、受信側、到着順序のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 通常の FETCH 応答の Range Filters の実装。既存の実装を維持する。
- fill fetch stream の再接続や再送。
