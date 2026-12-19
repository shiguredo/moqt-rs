# subscriber が送信した REQUEST_UPDATE の Range Filters をローカル購読へ反映する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §3.3.2 (Range Filters) は、subscriber が REQUEST_UPDATE で Range Filters を追加、変更、削除できると定める。購読側の Session は、自身が送信した Range Filters と同じフィルタで受信 Object の帰属を判定する必要がある。

現行の `Session::send_update_for_subscription` は、LOCATION_FILTER、PAUSED、SUBSCRIBER_PRIORITY、delivery timeout をローカル状態へ反映するが、Range Filters を反映しない。その結果、subscriber 側のローカルフィルタが実際の購読と一致せず、フィルタ通過 Object を除外したり、除外すべき Object を受け入れたりする。

## 現状

- `src/session/subscription/send.rs` の `Session::send_update_for_subscription` は、`parameters.location_filter_update()` を適用するが、`parameters` に含まれる Range Filters を `subscription.range_filters` へ反映しない。
- `src/session/subscription/validation.rs` の `apply_range_filter_update` は、publisher が peer から受けた REQUEST_UPDATE の未応答グループを応答時に適用する `Session::send_ok_for_subscription` で使われている。subscriber 側が自身の送信する REQUEST_UPDATE を反映する経路では使われていない。`Session::handle_peer_request_update` は未応答グループをキューに積むだけで、適用は応答送信時である。
- Range Filters の Length 0 はそのフィルタ型の削除を意味し、非ゼロは置換を意味する。この削除と置換の規則を subscriber 側のローカル状態にも適用する必要がある。

## 設計方針

- subscriber が REQUEST_UPDATE を送信するとき、`send_update_for_subscription` で `apply_range_filter_update` を `subscription.range_filters` に適用する。LOCATION_FILTER や PAUSED の既存の扱いと同様に、送信前に検証が完了した値だけを適用する。
- `REQUEST_UPDATE` の送信に失敗した場合や、パラメータの検証に失敗した場合は、ローカル状態を更新しない。
- 既存の publisher 側 REQUEST_UPDATE 適用経路 (`apply_range_filter_update`) と結果が一致することをテストする。

## 完了条件

- subscriber が REQUEST_UPDATE で Range Filters を追加、変更、削除したとき、`Subscription::range_filters` にその変更が反映されること。
- Length 0 の指定で対象のフィルタ型が削除され、非ゼロの指定で置換されること。
- 上記の subscriber 側フィルタ変更後に、受信 Object の帰属判定が新しいフィルタを使うこと。
- 送信失敗時と検証失敗時にローカル状態が変わらないこと。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- publisher 側の Range Filters 適用経路。既存の実装を維持し、テストで対称性を確認する。
- REQUEST_UPDATE の Range Filters の送信者制限。
- SUBSCRIBE_TRACKS 由来の PUBLISH が運ぶ初期 Range Filters の継承。別 issue で扱う。
