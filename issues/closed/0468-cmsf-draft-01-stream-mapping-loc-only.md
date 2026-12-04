# MsfTrack::stream_mapping を loc の track に限る

- Created: 2026-11-23
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-04
- Refreshed: 2026-12-03

## 目的

MSF-02 §5.2.5 (Packaging metadata) は「Subscribers MUST ignore any key that is not defined for the current packaging value.」と定めている。`streamMapping` は §4.1.1 / §5.2.5 で `loc` 用に定義された key である。

しかし `MsfTrack::stream_mapping` は、packaging を問わず `streamMapping` を解釈する。そのため、loc 以外の track が `streamMapping` に不正な値を持つと `InvalidCatalog` になる。

現状の moq-sub は、`src/msf/selection.rs` の `select_track` が loc 系 (`loc` と、対応する version の `locmaf`) の track だけを候補にし、さらに `extract_video_info` が `MsfPackaging::Locmaf` のときは `stream_mapping()` を呼ばず `StreamMapping::Group` を使うため、locmaf でこの経路が失敗することはない。

cmaf は `select_track` がまだ候補にしないため現状は到達せず、0472 が完了すると同じ分岐で扱う予定である。いずれも 0468 の完了を前提にしない。

この API の挙動は cmaf に限らず、loc 以外のすべての packaging に当てはまる。そのため、CMSF の機能追加 (add) とは分けて、公開 API の意味論を仕様に合わせる change として扱う。

## 現状

- `src/msf.rs` の `MsfTrack::stream_mapping` は `Result<StreamMapping, MessageError>` を返す。doc には「`streamMapping` は `loc` packaging 向けのキーであり、他の packaging では未知キーとして無視されるが、本メソッドは互換のため値を解釈する。」とある。
- decode / encode 時の値域検証 `validate_loc_stream_mapping` は、`loc` の track に限られる。
- 呼び出し元は次のとおりである。
  - `crates/moq-sub/src/pipeline.rs` の `extract_video_info`。`MsfPackaging::Locmaf` 以外で値を不正なら `catalog video track {:?} has an invalid streamMapping: {e}` で失敗する。結果は `VideoTrackInfo` の `stream_mapping` (`StreamMapping`) に入る。
  - `crates/moq-sub/src/pipeline.rs` のテスト `video_track_info_reads_the_stream_mapping` (`extract_video_info` を経由する間接的な呼び出し)
  - `crates/moq-sub/src/pipeline.rs` のテスト `locmaf_video_info_reads_the_inline_init_segment` (`track.stream_mapping()` を直接呼び、`StreamMapping::Object` を期待している。新しい戻り値では `Ok(None)` を期待するよう更新する)
  - `src/msf/catalog_builder.rs` のテスト `catalog_announces_the_video_stream_mapping`
  - `tests/test_msf/track_fields.rs` の `stream_mapping` のテスト

## 設計方針

- `MsfTrack::stream_mapping` の戻り値を `Result<Option<StreamMapping>, MessageError>` に変える。
  - loc の track では、現状どおり解釈する。key がなければ `Some(Group)`、不正値なら `Err` を返す。
  - loc 以外の track では、`packagingMetadata` の内容によらず `Ok(None)` を返す。
- `extract_video_info` は `None` を `StreamMapping::Group` として `VideoTrackInfo` に入れる。
  - 現在の `MsfPackaging::Locmaf` 限定の分岐は削除し、`stream_mapping()` の `None` を見る 1 本の経路にまとめる。locmaf は `streamMapping` を定義しない (LOCMAF-02 §5) ため `Ok(None)` になり、結果は同じ `Group` になる。
  - MSF-02 §6 は、packaging が定めない限り Object を Subgroup 0 に置く (SHOULD) としている。publisher がこの SHOULD に従う場合、受信は group mapping と同じになる。
  - §6 は SHOULD なので、cmaf など packaging が別段の定めをしないものでは、publisher が 1 Group を複数の Subgroup に分けることは仕様上ありえる。そうした publisher には対応しない。moq-sub の group 経路は stream ごとに復号器を作る (`build_stream_video_decoder`) ため、Subgroup をまたぐ参照が切れる。locmaf は LOCMAF-02 §3 が単一 Subgroup を MUST とするので、この制約は当たらない。
  - この割り切りは既知の制約として扱う。受信の前提と対応しない publisher についての記録は、0472 の「CMSF-01 と MSF-02 / ISO BMFF のずれ」の表と 0478 の設計方針に記載済みである。moq-sub が loc 以外の track を選ぶようになっていても、受信は 0472 / 0478 の自前の分岐で `StreamMapping::Group` として扱う。
- `src/msf.rs` の `MsfTrack::stream_mapping` の rustdoc を、loc では `Some(Group)` / `Some(Object)` / `Err`、loc 以外では `Ok(None)` を返すことを明記した内容に直す。
- 既存の呼び出し元とテストを新しい戻り値に追従させる。`locmaf_video_info_reads_the_inline_init_segment` の期待値を `Ok(None)` に更新する。
- loc 以外で `None` になるテストを追加する。`Locmaf` だけを試すと `Locmaf` 限定の実装でも通ってしまうため、`MsfPackaging::Cmaf` と `MsfPackaging::MoqLog` のような非 loc・非 locmaf の track で、`stream_mapping()` が不正な `streamMapping` を持っていても `Ok(None)` になり、`extract_video_info` が `Group` を使うことを固定する。
- `docs/msf.md` の Catalog の節には、Track (`MsfTrack`) の箇条に `streamMapping` の記述 (「`MsfTrack::stream_mapping()` で解釈する (§4.1.1)。キーがない場合は `group`」) がある。ここに、loc 以外では解釈せず `None` を返すことを追記する。

## 完了条件

- loc の track では、`stream_mapping` が現状どおり `Some(Group)` / `Some(Object)` / `Err` を返すこと。
- loc 以外の track では、`streamMapping` の値が不正でも `Ok(None)` を返すこと (テストは `Cmaf` と `MoqLog` で固定する)。
- `extract_video_info` が loc 以外の track で失敗せず、`StreamMapping::Group` を使うこと。
- `extract_video_info` の `Locmaf` 限定の分岐が無くなり、`stream_mapping()` の `None` を見る 1 本の経路になっていること。`locmaf_video_info_reads_the_inline_init_segment` の期待値が `Ok(None)` に更新されていること。
- `src/msf.rs` の `MsfTrack::stream_mapping` の rustdoc が新しい挙動と一致していること。
- `docs/msf.md` の `streamMapping` の記述が新しい挙動に一致していること。
- 上記を `tests/test_msf/track_fields.rs`、moq-sub のテスト、`src/msf/catalog_builder.rs` の unit test で固定し、`cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

`MsfTrack::stream_mapping` の戻り値を `Result<Option<StreamMapping>, MessageError>` に変え、`loc` の track だけ `streamMapping` を解釈するようにした。

- `loc` の track では、キーがない場合は `Some(Group)`、`group` / `object` はその値、それ以外は `InvalidCatalog` を返す。
- `loc` 以外の track では、`packagingMetadata` の内容によらず `Ok(None)` を返す。キーが未定義であることは MSF-02 §5.2.5 の MUST ignore に従う。
- `MsfTrack::stream_mapping` の rustdoc を新しい挙動に合わせた。
- `extract_video_info` の `MsfPackaging::Locmaf` 限定分岐を削除し、`stream_mapping()` の `None` を `StreamMapping::Group` に落とす 1 本の経路にした。locmaf のカタログ挙動は変わらない。
- `tests/test_msf/track_fields.rs` に loc 以外の packaging (cmaf / moqlog / mediatimeline / locmaf) で不正な `streamMapping` を持っても `Ok(None)` になるテストを追加した。
- moq-sub の `pipeline.rs` に、cmaf / moqlog の track で `extract_video_info` が失敗せず `StreamMapping::Group` を使うテストを追加し、`locmaf_video_info_reads_the_inline_init_segment` の期待値を `Ok(None)` に更新した。
- `docs/msf.md` の Catalog の節に、`streamMapping` を `loc` 以外の packaging では解釈しないことを追記した。
