# 相対 LOCATION_FILTER を、適用するメッセージの LARGEST_OBJECT で解決する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter) の Table 6 は、Location Filter Type 0x01 (Relative Start) の start を `{Largest Object.Group + 1 - StartGroup, 0}`、0x05 (Next Object) の start を Next Object と定める。§3.1.4 (Largest Object) の Largest Object は、publisher
がそのメッセージを処理する時点で把握している最大の Location を持つ Object である。§3.3.1 (Location Filters) は、フィルタを処理時点の Largest Object で解決する。

相対フィルタは、そのフィルタが有効になるメッセージが示す Largest Object で解決しなければならない。後から Largest Object だけが更新されても、既に解決したフィルタの範囲を動かしてはならない。現行実装は、PUBLISH と SUBSCRIBE の初期フィルタを Largest Object なしで解決し、SUBSCRIBE で設定した初期フィルタを SUBSCRIBE_OK で解決していない。また、REQUEST_UPDATE で設定・変更した相対フィルタを REQUEST_UPDATE_OK で解決していない。

## 現状

- `src/session/subscription/send.rs` の `Session::send_subscribe` は、相対 Location Filter を `resolve_location_filter(..., None, ...)` で解決する。SUBSCRIBE_OK で LARGEST_OBJECT を受信しても、subscriber 側の初期フィルタを再解決しない。
- 同ファイルの `Session::send_publish` は、`publisher_track_largest` の値を `LARGEST_OBJECT` としてパラメータへ注入した後、`resolve_location_filter` に `None` を渡して相対フィルタを解決する。送信者が把握している Largest Object を使わない。
- `src/session/subscription/recv.rs` の `Session::handle_peer_publish` は、`resolve_location_filter` に `None` を渡してフィルタを解決し、その後に PUBLISH の `LARGEST_OBJECT` を `Subscription::largest_location` へ保存する。解決と保存の順序が逆である。
- `Session::handle_peer_subscribe_ok` は `ok.parameters.largest_object()` を `Subscription::largest_location` に保存するが、SUBSCRIBE で設定した相対 Location Filter を再解決しない。
- `src/session/subscription/send.rs` の `Session::send_update_for_subscription`、`src/session/subscription/dispatch.rs` の `Session::send_ok_for_subscription`、`src/session/subscription/send.rs` の `Session::send_publish_state_notify`、`src/session/subscription/recv.rs` の
  `Session::handle_peer_publish_state_notify` は、相対フィルタを `Subscription::largest_received_location` で解決している。REQUEST_UPDATE_OK や PUBLISH_STATE_NOTIFY が運ぶ `LARGEST_OBJECT` と、そのメッセージで解決すべき値が一致している保証がない。
- `Session::handle_ok_for_subscription` は REQUEST_UPDATE_OK の `LARGEST_OBJECT` を保存するが、その応答で確定した相対フィルタを再解決しない。
- PUBLISH_STATE_NOTIFY が LOCATION_FILTER を含まず LARGEST_OBJECT だけを運ぶ場合は、既存の解決済みフィルタを変更しないのが正しい。現行実装はこの場合に再解決しないため、この挙動は維持する必要がある。
- `src/session/types.rs` の `Subscription::filter_start` と `Subscription::filter_end` は、購読側の受信 Object の帰属判定にも使われる。解決値が publisher の評価とずれると、通過すべき Object の除外や、除外すべき Object の受理が起きる。
- [0383](closed/0383-moqt-draft-23-fetch-relative-location-filter.md) は FETCH の相対 Location Filter を INVALID_RANGE で拒否する方針を扱った。本 issue は subscription 経路の解決を扱う。

## 設計方針

- 相対 Location Filter の最終的な解決は、そのフィルタが有効になる応答またはメッセージを処理する時点で行う。初期購読では SUBSCRIBE_OK、PUBLISH ではその PUBLISH、REQUEST_UPDATE では REQUEST_UPDATE_OK、PUBLISH_STATE_NOTIFY では LOCATION_FILTER を含む通知の `LARGEST_OBJECT` を使う。送信者が先に暫定値を計算する場合は、受信側の確定値と区別する。
- PUBLISH では、送信側は publisher が把握している Largest Object を使い、受信側は PUBLISH の `LARGEST_OBJECT` を先に読んでから相対フィルタを解決する。
- SUBSCRIBE の初期フィルタでは、subscriber 側は SUBSCRIBE_OK の `LARGEST_OBJECT` を受信した時点で初期フィルタを解決する。SUBSCRIBE_OK が `LARGEST_OBJECT` を運ばない場合は、§9.19.17 (LARGEST OBJECT Parameter) に従い、送信側がその Track で Object を publish も受信もしていないとみなし、Largest Object なしとして解決する (Next Object は `{0, 0}`)。別の購読や受信履歴の値を流用しない。
- REQUEST_UPDATE では、publisher 側は要求を処理する時点の Largest Object で解決し、subscriber 側は REQUEST_UPDATE_OK の `LARGEST_OBJECT` で、その更新が設定・変更したフィルタを解決する。更新に Location Filter が含まれず LARGEST_OBJECT だけが変わる場合は、既存の解決値を変更しない。
- PUBLISH_STATE_NOTIFY では、LOCATION_FILTER を含む通知のフィルタを、その通知の `LARGEST_OBJECT` で解決する。LOCATION_FILTER を含まない通知では、LARGEST_OBJECT を保存するだけにして既存のフィルタを動かさない。
- 送信側の `Session::send_update_for_subscription` と `Session::send_publish_state_notify` は、自側が publisher の場合は publisher として把握している Largest Object を使い、自側が subscriber の場合は REQUEST_UPDATE_OK で確定するまでの暫定値として扱う。`Subscription::largest_received_location` を無条件に publisher の Largest Object として使わない。
- 送信 API が要求に LARGEST_OBJECT を補完する場合 (PUBLISH など) は、補完後の値とフィルタ解決に使う値を一致させる。
- FETCH の相対 Location Filter は §3.2 に従い引き続き INVALID_RANGE で拒否し、本 issue の対象外とする。

## 完了条件

- PUBLISH の送信側で、publisher が把握している Largest Object を使って相対 Location Filter が解決されること。
- PUBLISH の受信側で、`LARGEST_OBJECT` を含む PUBLISH の相対 Location Filter がその値で解決されること。
- SUBSCRIBE で相対 Location Filter を指定し、SUBSCRIBE_OK の `LARGEST_OBJECT` を受信した後に、subscriber 側の解決値が publisher の解決値と一致すること。
- SUBSCRIBE で相対 Location Filter を指定し、SUBSCRIBE_OK が `LARGEST_OBJECT` を運ばない場合に、§9.19.17 に従って Largest Object なし (`{0, 0}` 起点) で解決し、別の購読や受信履歴の値を流用しないこと。
- REQUEST_UPDATE で相対 Location Filter を設定・変更した場合に、REQUEST_UPDATE_OK の `LARGEST_OBJECT` を使って subscriber 側の解決値が確定すること。
- PUBLISH_STATE_NOTIFY が LOCATION_FILTER を含む場合に、通知の `LARGEST_OBJECT` で解決されること。LOCATION_FILTER を含まない通知では、既存の解決値が変わらないこと。
- 各ケースで、指定範囲内外の Object の受理と、同じ Track の複数購読への帰属が正しいこと。
- 上記の送信側、受信側、応答経路のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- FETCH の相対 Location Filter のサポート。§3.2 の INVALID_RANGE 拒否を維持する。
- Largest Object の更新元や値の妥当性の検証。
- 解決済みのフィルタを、LARGEST_OBJECT の更新だけを理由に再解決すること。
