# SUBSCRIBE_TRACKS の INCLUDE_PROPERTIES=0 で空化された PUBLISH の DYNAMIC_GROUPS を未判明として扱う

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter) は、SUBSCRIBE_TRACKS で INCLUDE_PROPERTIES=0 を指定した場合、resulting PUBLISH の Track Properties は存在するが空にする SHOULD を定める。§9.19.19 (NEW GROUP REQUEST Parameter) は、Track Properties を受信して DYNAMIC_GROUPS が 1 でないと判明した後は NEW_GROUP_REQUEST を送れないと定める。

現行の `DynamicGroupsSupport::from_peer_properties` は、`INCLUDE_PROPERTIES=0` と空の Track Properties を受け取った場合に DYNAMIC_GROUPS の対応状況を `Unknown` とする解釈を採用している。空のリストも「受け取った Track Properties」に含まれるという厳格な読み方とは異なるが、§9.19.22 が空化を SHOULD にとどめ、§9.19.19 が空リストの扱いを明記していないため、実装は空化によって DYNAMIC_GROUPS
が告知されなかった場合を未判明として扱っている。

現行の `Session::handle_peer_publish` は、PUBLISH の Track Properties から `DynamicGroupsSupport::from_peer_properties` を計算するときに、相関する SUBSCRIBE_TRACKS が `INCLUDE_PROPERTIES=0` を指定したかを見ずに `None` を渡す。また、`retain_msf_compression` は INCLUDE_PROPERTIES=0 でも MSF_COMPRESSION と
IMMUTABLE_PROPERTIES を残すため、受信した Track Properties が空にならないことがある。その結果、空化された PUBLISH を「DYNAMIC_GROUPS 非対応」と誤判定し、DYNAMIC_GROUPS に対応した publisher に対して NEW_GROUP_REQUEST を送れない状態になる。

## 現状

- `src/session/subscription/recv.rs` の `Session::handle_peer_publish` は、`DynamicGroupsSupport::from_peer_properties(&publish.track_properties, None)` を呼ぶ。`SUBSCRIBE_TRACKS_ID` から local の `TrackSubscription` を引き、その `parameters.include_properties()` を渡していない。
- 同関数のコメントは「本実装は SUBSCRIBE_TRACKS も実装しないため、受け取った Track Properties は常に判明値として扱う」と、現在の実装と一致しない前提を書いている。
- `src/session/types.rs` の `DynamicGroupsSupport::from_peer_properties` は、`requested_include_properties == Some(0)` かつ `properties.is_empty()` のときだけ `Unknown` を返す。Track Properties が空でない場合は、DYNAMIC_GROUPS が含まれていなくても `Unsupported` を返す。
- `src/session/subscription/send.rs` の `Session::send_publish` は、SUBSCRIBE_TRACKS の `include_properties` に従って Track Properties を空化する処理を持つ。この処理は `src/session/compression.rs` の `retain_msf_compression` を使い、MSF_COMPRESSION と IMMUTABLE_PROPERTIES は残す。MSF draft-02 §12.1.1 が
  MSF_COMPRESSION を残す MUST を定めているため、INCLUDE_PROPERTIES=0 の PUBLISH が空にならないケースがある。
- `DynamicGroupsSupport::from_peer_properties` の doc は、PUBLISH が INCLUDE_PROPERTIES を運ばないため呼び出し側は `None` を渡すとしている。SUBSCRIBE_TRACKS 由来の PUBLISH では相関する要求の値を渡す必要があり、この doc も更新対象になる。
- [0432](closed/0432-add-moq-sub-subscribe-tracks.md) は SUBSCRIBE_TRACKS の送信と受信を実装したが、PUBLISH の空化と DYNAMIC_GROUPS の判定の組み合わせを扱っていない。

## 設計方針

- `Session::handle_peer_publish` は、`SUBSCRIBE_TRACKS_ID` に対応する local の `TrackSubscription` を探し、その `parameters.include_properties()` を `from_peer_properties` に渡す。対応する要求が無い PUBLISH では、既存どおり `None` を渡す。
- INCLUDE_PROPERTIES=0 の場合、DYNAMIC_GROUPS が Track Properties に存在しなければ、他のプロパティ (MSF_COMPRESSION、IMMUTABLE_PROPERTIES など) が残っていても `Unknown` とする。DYNAMIC_GROUPS が存在する場合は、その値をそのまま判定に使う。
- INCLUDE_PROPERTIES=1 または未指定の場合は、受け取った Track Properties から DYNAMIC_GROUPS を判定する。空の PUBLISH を空化の結果とみなすのは INCLUDE_PROPERTIES=0 の場合だけにする。
- 判定を `DynamicGroupsSupport::from_peer_properties` に集約し、SUBSCRIBE 経由の SUBSCRIBE_OK と SUBSCRIBE_TRACKS 経由の PUBLISH で同じ規則を使う。`Some(0)` の解釈が draft の厳格な読み方と異なる点、および空化の SHOULD との関係を doc に明記する。
- 送信側の空化処理と、受信側の DYNAMIC_GROUPS 判定が同じ `include_properties` の情報を使うようにする。

## 完了条件

- INCLUDE_PROPERTIES=0 の SUBSCRIBE_TRACKS から、空の Track Properties を持つ PUBLISH を受信したとき、`DynamicGroupsSupport` が `Unknown` になること。
- INCLUDE_PROPERTIES=0 で、MSF_COMPRESSION だけが残った Track Properties を持つ PUBLISH、または IMMUTABLE_PROPERTIES だけが残った PUBLISH を受信したときも、DYNAMIC_GROUPS が含まれていなければ `Unknown` になること。
- INCLUDE_PROPERTIES=0 でも DYNAMIC_GROUPS が含まれる場合は、その値 (1 なら Supported、0 なら Unsupported) が使われること。
- INCLUDE_PROPERTIES=1 または未指定の PUBLISH では、受け取った Track Properties から従来どおり DYNAMIC_GROUPS を判定すること。
- 相関する SUBSCRIBE_TRACKS が無い PUBLISH の既存挙動が変わらないこと。
- SUBSCRIBE 経由の SUBSCRIBE_OK の DYNAMIC_GROUPS 判定が、同じ規則で非退行であること。
- 上記のテストと、`DynamicGroupsSupport::from_peer_properties` と `handle_peer_publish` の doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- INCLUDE_PROPERTIES の送信値の検証。
- MSF_COMPRESSION と IMMUTABLE_PROPERTIES を INCLUDE_PROPERTIES=0 でも残す既存処理の変更。
