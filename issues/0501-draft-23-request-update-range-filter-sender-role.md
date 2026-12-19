# Range Filters を subscriber 以外の REQUEST_UPDATE に載せない

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) は、subscription のパラメータ一覧に SUBGROUP_FILTER、OBJECTID_FILTER、PRIORITY_FILTER、OBJECT_PROPERTY_FILTER を含めたうえで、"Range Filters are only allowed from the subscriber (see Section 3.3.2)." と明記する。§3.3.2 も Range Filters を subscriber が送るフィルタとして説明する。

現行実装は、PUBLISH 起点の subscription で publisher (initiator) が REQUEST_UPDATE を送るときにも Range Filters を含められ、受信側もそれを受理する。送信者と受信者の役割の制限が実装されていない。

## 現状

- `src/session/subscription/send.rs` の `Session::send_update_for_subscription` は、送信者と購読の役割を確認するが、Range Filters の有無と role の組み合わせを検証しない。PUBLISH 起点の subscription では publisher が initiator として REQUEST_UPDATE を送れるため、publisher が Range Filters を送信できる。
- `src/session/subscription/recv.rs` の `Session::handle_peer_request_update` と `Session::validate_subscription_request_update` は、SUBSCRIBE 起点で responder 側から届く REQUEST_UPDATE を role 検証で拒否するが、PUBLISH 起点で自側が subscriber の経路では、peer が publisher であっても Range Filters を含む REQUEST_UPDATE を受理する。
- `src/message.rs` の `REQUEST_UPDATE_ALLOWED_PARAMS` と関連する検証は、メッセージ種別ごとのパラメータ集合だけを見て、送信者の役割を見ない。

## 設計方針

- 送信側では、自側が publisher である subscription に Range Filters を含む REQUEST_UPDATE を送ろうとした場合、イベントを積む前にエラーで拒否する。自側が subscriber の場合は従来どおり許可する。
- 受信側では、自側が subscriber で peer が publisher である subscription に Range Filters を含む REQUEST_UPDATE を受信した場合、その更新を受理せず、`SESSION_ROLE_VIOLATION` (`0x304`) でセッションを閉じる。§12.2 の `ROLE_VIOLATION` は client / server や publisher / subscriber の role 上許されないメッセージまたはフィールドに使うコードであり、§9.5 の "Range
  Filters are only allowed from the subscriber" に反する受信に対応する。
- 受信側の role 検証は、`Session::check_incoming_range_filters` による MAX_FILTER_RANGES や Range 構造の検証より前に置く。role 違反とフィルタの内容違反が同時に当てはまる場合に、role 違反のセッション終了が `INVALID_FILTER` の REQUEST_ERROR に隠れないようにする。
- 対象は REQUEST_UPDATE のトップレベルにある Object 系 Range Filter 4 種 (SUBGROUP_FILTER、OBJECTID_FILTER、PRIORITY_FILTER、OBJECT_PROPERTY_FILTER) とし、`src/session/subscription/validation.rs` の `extract_range_filters` が扱う集合と一致させる。TRACK_PROPERTY_FILTER (0x29) は SUBSCRIBE_TRACKS の更新専用であり、本 issue の対象外とする。
- 既存の subscriber 送信の REQUEST_UPDATE と、publisher 送信の Range Filters なしの REQUEST_UPDATE は従来どおり動作させる。

## 完了条件

- publisher 側の `Session::send_update_for_subscription` が Range Filters を含む REQUEST_UPDATE を送出しないこと。
- subscriber 側の送信は従来どおり Range Filters を送出できること。
- publisher から届いた Range Filters 付き REQUEST_UPDATE を subscriber 側が `ROLE_VIOLATION` で拒否し、セッションを閉じること。
- role 違反と MAX_FILTER_RANGES 超過などの内容違反が同時に当てはまる場合に、role 違反の終了が優先されること。
- Range Filters なしの REQUEST_UPDATE の既存の受理と拒否が変わらないこと。
- 送信側と受信側の role ごとのテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- Range Filters の値域、MAX_FILTER_RANGES、重複の検証。
- SUBSCRIBE_TRACKS の TRACK_PROPERTY_FILTER の送信者制限。
- FILL_PARAMETERS 内側の Range Filters の送信者制限。§9.5 の制限が内側にも及ぶかは明示されていないため、別途仕様の解釈を整理する。
