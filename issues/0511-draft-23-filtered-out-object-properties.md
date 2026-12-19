# フィルタで除外する Object の Object Properties も KVP として検証する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Closed: 0496

## 目的

draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、receiver が Type を理解している Key-Value-Pair の Value または Length/Value が定義と一致しない場合、`MALFORMED_KEY_VALUE` でセッションを閉じる MUST を定める。この MUST は、subscriber のフィルタを通過するかどうかで条件が変わらない。

現行実装は、Location Filter や PAUSED などのフィルタを先に評価し、通過候補が無い Object では Object Properties を decode せずに破棄する。フィルタで除外された Object に壊れた KVP が含まれていても、`MALFORMED_KEY_VALUE` を検出せず、Object を静かに破棄する。

## 現状

- `src/session/subscription/validation.rs` の `object_passes_filters` は、PAUSED と Location Filter を先に評価し、Range Filters がある場合だけ `ObjectProperties::decode` を呼ぶ。decode 失敗は `.ok()` で `None` になり、OBJECT_PROPERTY_FILTER が無ければ不通過と判定されないこともある。PAUSED と Location Filter で除外される Object では decode 自体が行われない。
- `src/session/data.rs` の `Session::recv_subgroup_object` は、`Session::evaluate_candidates` で候補を評価し、どの候補も通過しない場合は `accept_subgroup_object` を呼ばずに `TrackDataAcceptance::FilteredOut` または `TrackDataAcceptance::Discarded` を返す。Object Properties の decode と `decode_object_properties`
  のエラー分類は、通過した Object にだけ行われる。
- `Session::recv_object_datagram` も同じ `evaluate_candidates` と `object_passes_filters` を使うため、datagram のフィルタ除外 Object でも同じ検証が抜ける。
- `Session::accept_subgroup_object` と datagram の受理経路は、通過した Object の Object Properties を `decode_object_properties` で検証し、`UnexpectedEof` などをセッション終了コードに写す。この検証がフィルタ除外 Object に到達しない。
- `src/session/data.rs` の `Session::apply_fetch_entry` は FETCH 応答の Object に対して `decode_object_properties` を先に呼んでいるため、FETCH 応答のフィルタ相当の処理では本 issue の欠落はない。対象は subscription と datagram の候補評価経路である。

## 設計方針

- Object Properties の KVP の構造と値域の検証を、Subscription のフィルタ評価より前に行う。subgroup と datagram で、受信した Object ごとに同じ検証を行う。FETCH 応答は既存の `decode_object_properties` の検証を維持する。
- 検証は少なくとも §8.3 が求める KVP の Length/Value の整合と、Type ごとの定義値の検証を含める。フィルタ評価で decode 済みのプロパティを再利用できる場合は、二重 decode を避ける。
- KVP の宣言 Length 超過の分類は、0496 の完了後は `MALFORMED_KEY_VALUE` への写像に従う。本 issue の該当テストは、`MALFORMED_OBJECT` の現行分類を前提にしない。
- Location Filter や PAUSED で除外される Object でも、壊れた KVP を検出した場合は `MALFORMED_KEY_VALUE` でセッションを閉じる。正常な Object をフィルタで除外する既存の挙動は変えない。
- §8.4 / §12.1 のスコープ違反と多重違反を、フィルタ除外 Object でも Malformed Track として扱うかは、既存の Malformed Track の検出方針と整合させる。少なくとも §8.3 の KVP 検証を落とさない。

## 完了条件

- Location Filter または PAUSED で除外される Object の Object Properties に、KVP の宣言 Length 超過や不正な LOC 値がある場合に、subgroup と datagram の両方で `MALFORMED_KEY_VALUE` を検出すること。
- 正常な Object Properties を持つ Object がフィルタで除外される場合は、従来どおり `FilteredOut` または `Discarded` として破棄され、セッションが閉じないこと。
- 通過する Object の検証結果と、除外される Object の検証結果が同じ KVP 規則を使うこと。
- フィルタなしの購読に影響しないこと。
- 上記の subgroup と datagram のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 送信側の Object Properties の検証。
- RANGE FILTER 評価のための decode の最適化。
