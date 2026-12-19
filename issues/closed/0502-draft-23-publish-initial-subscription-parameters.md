# SUBSCRIBE_TRACKS 由来の PUBLISH に初期購読パラメータを引き継ぐ

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §3.6.2 (Parameters on SUBSCRIBE_TRACKS) は、AUTHORIZATION_TOKEN と TRACK_PROPERTY_FILTER 以外の SUBSCRIBE_TRACKS のパラメータを、その結果として publisher が送る PUBLISH の初期購読パラメータとして使い、PUBLISH に含めると定める。§5.2 (Delivery Timeouts and Data Reliability) は、publisher が Track
Property、subscriber が Message Parameter で timeout を伝え、両方が非ゼロなら小さい方を使うと定める。§9.8 (PUBLISH) も、SUBSCRIBE_TRACKS 由来の PUBLISH のパラメータを §3.6.2 に従って扱うと定める。

§9.8 の PUBLISH の許可パラメータには Object 系 Range Filter (SUBGROUP_FILTER、OBJECTID_FILTER、PRIORITY_FILTER、OBJECT_PROPERTY_FILTER) が含まれない。§3.6.1 (Filtering SUBSCRIBE_TRACKS) は、resulting Subscription の Object を任意の Range Filter でフィルタできると定める。そのため Range Filters は PUBLISH の wire
には載せず、`SUBSCRIBE_TRACKS_ID` で相関する要求のパラメータから購読のローカル状態へ引き継ぐ。

現行実装は、SUBSCRIBE_TRACKS 由来の PUBLISH を受信して購読を作るときも、publisher 側で PUBLISH を送るときも、SUBSCRIBE_TRACKS の初期購読パラメータを引き継がない。特に OBJECT_DELIVERY_TIMEOUT と SUBGROUP_DELIVERY_TIMEOUT を無視し、Range Filters も空のままにする。そのため、subscriber が指定した filter と timeout が購読のローカル状態に反映されない。

## 現状

- `src/session/subscription/recv.rs` の `Session::handle_peer_publish` は、`subscriber_object_ms` と `subscriber_subgroup_ms` を `None` にし、`range_filters` を `SubscriptionRangeFilters::default()` にする。`SUBSCRIBE_TRACKS_ID` が指す local の `TrackSubscription` から初期パラメータを取得しない。
- `src/session/subscription/send.rs` の `Session::send_publish` は、同様に `subscriber_object_ms` と `subscriber_subgroup_ms` を `None` にし、`range_filters` を空にする。publisher 側の購読は、対応する SUBSCRIBE_TRACKS の subscriber timeout と Range Filters を保持しない。
- `src/session/subscription/send.rs` の `Session::send_publish` のコメントは §5.2 を、`src/session/subscription/recv.rs` の `Session::handle_peer_publish` のコメントは §8 を根拠に、delivery timeout の Parameters を保持しないと説明している。しかし §3.6.2 は、SUBSCRIBE_TRACKS の結果として送る PUBLISH
  にそのパラメータを含めると定めており、`SUBSCRIBE_TRACKS_ID` で相関付けられる購読では初期値として扱う必要がある。
- SUBSCRIBE 起点の購読では、`Session::send_subscribe` と `Session::handle_peer_subscribe` が REQUEST のパラメータから subscriber timeout を既に保持している。SUBSCRIBE_TRACKS 起点の経路だけが欠けている。
- `src/session/types.rs` の `DynamicGroupsSupport::from_peer_properties` は PUBLISH が INCLUDE_PROPERTIES を運ばない前提だが、SUBSCRIBE_TRACKS の INCLUDE_PROPERTIES の扱いは別 issue で扱う。

## 設計方針

- `SUBSCRIBE_TRACKS_ID` が存在し、対応する local の `TrackSubscription` がある場合、その要求のパラメータから購読の初期値として引き継ぐべき値を取り出す。送信側では自側が `TrackRole::Publisher`、受信側では自側が `TrackRole::Subscriber` の TrackSubscription だけを対象にする。role が一致しない場合は通常の PUBLISH として扱い、初期値を適用しない。
- SUBSCRIBE_TRACKS のパラメータのうち AUTHORIZATION_TOKEN と TRACK_PROPERTY_FILTER を除く PUBLISH 許可パラメータは、アプリが明示した PUBLISH の値を優先し、PUBLISH で省略されたものを SUBSCRIBE_TRACKS から補って PUBLISH の wire に載せる。
  これには PAUSED、SUBSCRIBER_PRIORITY、LOCATION_FILTER、GROUP_ORDER、timeout、FILL_PARAMETERS が含まれる。
  送受信とも、補完後の PUBLISH パラメータを既存の PUBLISH 処理へ渡す。
- OBJECT_DELIVERY_TIMEOUT と SUBGROUP_DELIVERY_TIMEOUT は、subscriber 側の値として `Subscription` の delivery timeout 状態に保持する。publisher 側は Track Property とその subscriber timeout の小さい方を使う既存の計算に乗せる。
- Range Filters は、PUBLISH 自体には載らないため、SUBSCRIBE_TRACKS のパラメータから抽出して `Subscription::range_filters` の初期値にする。送信側の購読でも同じ値を持ち、Object 送信時の通過判定に使う。
- PUBLISH に同じ種別のパラメータが含まれる場合、draft に矛盾時の優先規則はない。実装方針として、実際の PUBLISH に含まれる値を優先し、PUBLISH に表現できない Range Filters と、PUBLISH で省略された初期値だけを SUBSCRIBE_TRACKS から補う。この優先順位をテストで固定する。
- 対応する SUBSCRIBE_TRACKS が無い PUBLISH の既存挙動は変えない。
- `SUBSCRIBE_TRACKS` の `PAUSED`、`SUBSCRIBER_PRIORITY`、`LOCATION_FILTER`、`GROUP_ORDER` は PUBLISH の明示値があればそちらを優先し、PUBLISH で省略された場合だけ初期値として補う。LOCATION_FILTER は最も最終の LARGEST_OBJECT で解決する。二重適用や上書きの順序をテストで固定する。

## 完了条件

- SUBSCRIBE_TRACKS で OBJECT_DELIVERY_TIMEOUT と SUBGROUP_DELIVERY_TIMEOUT を指定し、その結果の PUBLISH を受信した subscriber の購読に値が保持され、effective timeout が publisher 値との小さい方になること。
- PUBLISH を送る publisher 側の購読にも、対応する SUBSCRIBE_TRACKS の subscriber timeout が保持されること。
- SUBSCRIBE_TRACKS の Range Filters が、PUBLISH から作られる購読の `range_filters` に引き継がれること。
- publisher 側の購読にも、対応する SUBSCRIBE_TRACKS の Range Filters が保持され、Object を送信するときにそのフィルタで通過判定されること。
- PUBLISH の値と SUBSCRIBE_TRACKS の値が異なる場合に、PUBLISH の値が優先されること。
- SUBSCRIBE_TRACKS_ID が無い PUBLISH と、対応する要求が無い PUBLISH の挙動が変わらないこと。
- PUBLISH の wire に、PUBLISH で省略された SUBSCRIBE_TRACKS の初期パラメータ (timeout、LOCATION_FILTER など) が載ること。Range Filters は PUBLISH に載せず、購読のローカル状態にだけ引き継ぐこと。
- 自側が Publisher/Subscriber でない TrackSubscription を指す PUBLISH では、初期パラメータを適用しないこと。
- 上記の送信側と受信側のテストがあること。SUBSCRIBE_TRACKS の Range Filters を満たす Object が通り、満たさない Object が拒否されること、対応する要求がない PUBLISH で timeout と Range Filters が従来どおり空になること、PUBLISH の timeout が SUBSCRIBE_TRACKS より優先されることを含める。
- コメントと doc を新しい扱いに合わせて更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS に含まれない、単独の PUBLISH の delivery timeout パラメータの解釈。§5.2 と §9.8 の関係を整理する別課題とする。
- INCLUDE_PROPERTIES と DYNAMIC_GROUPS の扱い。
- 確立後の REQUEST_UPDATE で送信する Range Filters のローカル状態への反映。別 issue で扱う。
