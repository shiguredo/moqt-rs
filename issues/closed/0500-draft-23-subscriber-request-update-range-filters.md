# subscriber が送信した REQUEST_UPDATE の Range Filters をローカル購読へ反映する

- Created: 2026-12-19
- Completed: 2026-12-19
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-19

## 目的

draft-ietf-moq-transport-23 §3.3.2 (Range Filters) は、subscriber が REQUEST_UPDATE で Range Filters を追加、変更、削除できると定める。購読側の Session は、自身が送信した Range Filters と同じフィルタで受信 Object の帰属を判定する必要がある。

現行の `Session::send_update_for_subscription` は、LOCATION_FILTER、PAUSED、SUBSCRIBER_PRIORITY、delivery timeout をローカル状態へ反映するが、Range Filters を反映しない。その結果、subscriber 側のローカルフィルタが実際の購読と一致せず、フィルタ通過 Object を除外したり、除外すべき Object を受け入れたりする。

## 現状

- `src/session/subscription/send.rs` の `Session::send_update_for_subscription` は、`parameters.location_filter_update()` を適用するが、`parameters` に含まれる Range Filters を `subscription.range_filters` へ反映しない。
- `src/session/subscription/validation.rs` の `apply_range_filter_update` は、publisher が peer から受けた REQUEST_UPDATE の未応答グループを応答時に適用する `Session::send_ok_for_subscription` で使われている。subscriber 側が自身の送信する REQUEST_UPDATE を反映する経路では使われていない。`Session::handle_peer_request_update` は未応答グループをキューに積むだけで、適用は応答送信時である。
- Range Filters の Length 0 はそのフィルタ型の削除を意味し、非ゼロは置換を意味する。この削除と置換の規則を subscriber 側のローカル状態にも適用する必要がある。
- subscriber の LOCATION_FILTER は REQUEST_UPDATE_OK 受信まで `pending_outgoing_update_filters` に保留されるが、PAUSED は送信時に即時更新される。Range Filters の適用タイミングは既存実装で定まっていない。

## 設計方針

- subscriber が REQUEST_UPDATE を送信するとき、`send_update_for_subscription` の状態更新部分で、外側の Range Filters を `apply_range_filter_update` により `subscription.range_filters` に適用する。適用対象は `subscription.my_role == TrackRole::Subscriber` の場合だけであり、publisher 側の subscription には適用しない。
- Range Filters は PAUSED や SUBSCRIBER_PRIORITY と同じく送信時に即時反映する。REQUEST_UPDATE_OK を待たない。subscriber は送った更新を送信順にすべてローカルへ反映するため、peer が複数の REQUEST_UPDATE を合体して最初の OK で累積結果を適用しても、subscriber は最新の累積状態を持つ。REQUEST_UPDATE_OK 前に受信した Object も新しいフィルタで判定する。
- REQUEST_UPDATE_ERROR を受けた場合は購読が終端されるため、ローカル状態のロールバックは行わない。実際のトランスポート書き込み失敗は Session に戻らないため、Session が検出できる失敗は `send_request_update` が返す検証エラーに限る。検証エラー時はこの状態更新部分に到達せず、ローカル状態を変更しない。
- LOCATION_FILTER は既存どおり REQUEST_UPDATE_OK まで保留する。Range Filters と LOCATION_FILTER を同じ REQUEST_UPDATE に載せた場合、OK までは Range Filters だけ新値、LOCATION_FILTER は旧値になる。これはパラメータごとの既存の適用タイミングの差であり、本 issue では変更しない。
- `FILL_PARAMETERS` 内側の Range Filters は fill fetch stream 用であり、購読の `Subscription::range_filters` には適用しない。
  fill fetch stream の実効フィルタは、スナップショットがない経路では開設時点の `Subscription::range_filters` を複製して内側で上書きする。
  subscriber が送る FILL_PARAMETERS 付き REQUEST_UPDATE は、次項の送信時スナップショットを使う。
  REQUEST_UPDATE_OK 前に fill fetch stream が届く場合の扱いは既存の保留課題に従う。
- subscriber が送る FILL_PARAMETERS 付き REQUEST_UPDATE では、送信時点の `Subscription::range_filters` を fill Request ID ごとにスナップショットし、REQUEST_UPDATE_OK の `compute_fill_context` にそのスナップショットを渡す。後続の Range Filter 更新が先の fill 文脈に影響しないようにする。
- パラメータに現れないフィルタ型は従来値を維持する。Length 0 はそのフィルタ型を削除し、非ゼロはその型のフィルタを丸ごと置換する。適用には publisher 側と同じ `apply_range_filter_update` を使う。
- 送信前に `send_request_update` で行う Range Filter の MAX_FILTER_RANGES・内部構造検証は既存どおり維持し、検証が完了した値だけを適用する。
- 送信中の累積 MAX_FILTER_RANGES 検証 (既存の実効フィルタと今回の置換後の合計) は本 issue では追加しない。送信検証は従来のメッセージ単位とし、peer が累積超過を REQUEST_ERROR INVALID_FILTER で拒否した場合は購読が終端される。即時適用済みの値は購読終端とともに破棄されるため、ロールバックは行わない。累積検証を追加するかは別 issue で扱う。
- 受信 Object の帰属判定が新しいフィルタを使うことを、`Subscription::range_filters` を直接検査するテストと、datagram Object の帰属判定が更新前後で変わるテストで固定する。

## 完了条件

- subscriber が REQUEST_UPDATE で Range Filters を追加、変更、削除したとき、`Subscription::range_filters` にその変更が送信時に反映されること。
- Length 0 の指定で対象のフィルタ型が削除され、非ゼロの指定で置換され、省略した型は従来値を維持すること。
- 上記の subscriber 側フィルタ変更後に、受信 Object の帰属判定が新しいフィルタを使うこと。更新前後で同じ Object の通過判定が変わるテストを含めること。
- `send_request_update` の検証エラー時 (scope 違反など) に、ローカル状態が変わらないこと。
- 送信した Range Filters が REQUEST_UPDATE_OK を待たずにローカル状態へ反映され、REQUEST_UPDATE_ERROR では購読が終端される既存挙動を壊さないこと。
- publisher 側の subscription では、subscriber 用の即時適用が行われないこと。
- `FILL_PARAMETERS` 内側の Range Filters が `Subscription::range_filters` に混入しないこと。
- FILL_PARAMETERS 付き更新の OK 前に後続の Range Filter 更新を送っても、先の fill 文脈が後続のフィルタに影響されないこと。
- REQUEST_UPDATE_ERROR を受けた場合、即時適用済みのフィルタをロールバックせず購読が終端されること。
- 既存の publisher 側 REQUEST_UPDATE 適用経路と結果が一致すること。
- 上記のテストがあること。テストは `tests/test_session/subscription/request_update.rs`、`tests/test_session/datagram_object_filter.rs`、`tests/test_session/fetch/fill.rs` に追加し、既存のフィルタ・帰属テストと重複しない範囲で確認する。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- publisher 側の Range Filters 適用経路。既存の実装を維持し、テストで対称性を確認する。
- REQUEST_UPDATE の Range Filters の送信者制限。別 issue (0501) で扱う。
- SUBSCRIBE_TRACKS 由来の PUBLISH が運ぶ初期 Range Filters の継承。別 issue (0502) で扱う。
- 送信前の累積 MAX_FILTER_RANGES 検証。本 issue では追加せず、peer の REQUEST_ERROR に委ねる。
- LOCATION_FILTER の適用タイミングを Range Filters に合わせること。LOCATION_FILTER は既存どおり REQUEST_UPDATE_OK まで保留する。
- fill fetch stream が REQUEST_UPDATE_OK より前に届く場合の保留処理。
