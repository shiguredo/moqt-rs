# コード修正とは独立したドキュメントの記述ずれを修正する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

MOQT draft-23 への追従と namespace、FETCH、MSF の実装が進んだ結果、`docs/moqt.md` と `docs/missing-features.md` には、現在のコードや仕様と食い違っている記述が残っている。本 issue は、コードの挙動を変える修正や、他の issue の実装に伴うドキュメント更新とは独立した、既存の記述ずれを修正する。

request stream の GOAWAY、GOAWAY drain、End of Group / End of Track、Malformed Track の検出範囲に関するドキュメント更新は、それぞれ
[0490](0490-draft-23-request-stream-goaway-receiver.md)、[0503](0503-draft-23-goaway-drain-open-requests.md)、[0510](0510-draft-23-fetch-end-of-group-track-state.md)、[0514](0514-draft-23-malformed-track-condition-6-7.md) が実装変更と合わせて扱う。本 issue はそれらを含まない。

## 現状

### docs/moqt.md

- Data stream の節は Fetch の End of Range の Group ID / Object ID を「絶対値」と説明する。draft-ietf-moq-transport-23 §11.4.2.1 (ID Decoding) は、FETCH_HEADER 直後の最初の entry だけを絶対値とし、後続の End of Range の Group ID を直前の Group ID に Group ID Delta を加算 (Ascending) または減算 (Descending) した値とし、Group ID Delta が
  0 なら Object ID を直前の Object ID に Object ID Delta + 1 を加えた値、Group ID Delta が非ゼロなら Object ID Delta を新しい Group の絶対 Object ID と定める。実装の `src/stream/decoder.rs` の `FetchStreamDecoder` は仕様に従っている。
- Session の説明は「namespace 発見 / 告知を含まない」と書くが、同じ文書の namespace の節は `PUBLISH_NAMESPACE`、`SUBSCRIBE_NAMESPACE`、`SUBSCRIBE_TRACKS`、`NAMESPACE`、`NAMESPACE_DONE`、`PUBLISH_SKIPPED` を実装済みと説明している。I/O やアプリの責務と、Session が扱うプロトコルメッセージの境界を整理する必要がある。
- GOAWAY の節は control GOAWAY の受信後に `SendRequestError::PeerGoawayReceived` で拒否する新規 request を `SUBSCRIBE`、`PUBLISH`、`FETCH`、`TRACK_STATUS` と列挙するが、`Session::send_publish_namespace`、`Session::send_subscribe_namespace`、`Session::send_subscribe_tracks` も `Session::check_peer_goaway`
  を呼ぶ。namespace request も同じ拒否対象であることを追記する必要がある。

### docs/missing-features.md

- 冒頭の調査日は 2026-10-14、基準は `08f38d2` (2026-11-22) となっており、日付が矛盾している。基準を最新の develop に更新し、古い行番号参照はシンボル名または節参照に置き換える。
- §1 の結論の 2 項目目と §3 の表は FETCH の要求 API が transport 層で削除済みと書くが、`crates/tokio-moq/src/moqt_client.rs` に `MoqtClient::fetch` があり、`crates/moq-sub/src/pipeline/session.rs` に `fetch_recent_video_groups` がある。
- §4.1 は FETCH_OK / TRACK_STATUS_OK の Track Properties を公開していないと書くが、`src/session/types.rs` の `Fetch::track_properties` と `SessionEvent::RequestOkReceived.track_properties` が公開されている。
- §8 は `crates/moq-pub/src/error.rs`、`crates/moq-sub/README.md`、`crates/moq-sub/src/pipeline.rs` のコメントが `--audio-datagram` と案内していると書くが、現在の `crates/moq-pub/src/error.rs` と `crates/moq-sub/README.md` は `--audio-subgroup` を使い、`crates/moq-sub/src/pipeline.rs` にその案内はない。§8 の該当記述を現状に合わせて削除・更新する。
- §5.8 はメディアの FETCH を `DOES_NOT_EXIST` で拒否すると書くが、`crates/moq-pub/src/pipeline/peer.rs` の FETCH 分岐は配信中の Video / Audio / SapTimeline を `crates/moq-pub/src/pipeline/fetch.rs` の `serve_media_fetch` へ渡し、Range Filters 付きの FETCH だけを `REQUEST_NOT_SUPPORTED` で拒否する。§5.8 の記述を現行コードに合わせる。
- §6.1 の見出し「FETCH を使わない」と §9 の優先度の目安の項目 2「メディアの FETCH 不在」は、`MoqtClient::fetch` と `fetch_recent_video_groups` の説明、およびメディア FETCH に対応している現行コードと矛盾している。見出しと優先度項目を実態に合わせて更新する。
- §9 の優先度の目安の項目 1 は、同一移行先 URL を指す複数 request の session 共有と FETCH の request 単位移行が未対応と読めるが、§6.6 は `SUBSCRIBE`、`FETCH`、`PUBLISH` の単一 request 移行と、移行先 URL ごとの side session の共有を対応済みと説明している。項目 1 全体を §6.6 と照合して更新する。
- §9 の項目 9 は Object 側 `IMMUTABLE_PROPERTIES` 内側の Audio Level / Video Frame Marking の `MALFORMED_KEY_VALUE` が未対応と書くが、`src/object_properties.rs` と `src/loc.rs` の検証、および `tests/test_session/data_stream.rs` の Audio Level テストと単体テストで対応している。
- §9 の項目 13 は extension negotiation の API が非公開と書くが、`Session::peer_setup_options` と `MoqtClient::peer_setup_options` が公開されている。

## 設計方針

- ドキュメントの記述を、draft-ietf-moq-transport-23 の該当節と現在のコードのシンボルに合わせる。コードの挙動を変える修正は本 issue に含めず、該当する bug issue に委ねる。
- 行番号による参照は、コードの移動で失われるため、ファイルパスとシンボル名、または節番号に置き換える。すでにシンボル名で説明されている箇所は維持する。
- 他の issue が扱う実装変更に伴うドキュメント更新は、本 issue に含めない。この issue は、現在のコードの挙動と既存ドキュメントの記述の間にあるずれだけを扱う。
- `docs/missing-features.md` は「現在も残る機能差分」と「解消済みの差分」を分け、解消済みの項目を未対応の一覧に残さない。調査基準と日付を統一する。

## 完了条件

- 上記の `docs/moqt.md` の 3 項目が、draft-23 の該当節と実装に一致する記述になっていること。
- 上記の `docs/missing-features.md` の 9 項目が、現在のコードと一致する記述になっていること。
- `docs/missing-features.md` の冒頭の調査日と基準が一致し、古い行番号参照がシンボル名または節参照に置き換わっていること。
- ドキュメント内のリンクと節番号の参照が有効であること。
- コードの挙動を変更しないこと。

## 範囲外

- docs/moqt.md と docs/missing-features.md 以外のドキュメントの全面的な書き直し。
- 実装の修正。該当する実装の issue で扱う。
- [0490](0490-draft-23-request-stream-goaway-receiver.md)、[0503](0503-draft-23-goaway-drain-open-requests.md)、[0510](0510-draft-23-fetch-end-of-group-track-state.md)、[0514](0514-draft-23-malformed-track-condition-6-7.md) が扱う、実装変更に伴うドキュメント更新。
