# moq-sub が catalog の変数置換を適用する

- Created: 2026-12-22
- Completed: 2026-12-22
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-22

## 目的

draft-ietf-moq-msf-02 §5.2.43 (Token Delivery via URI) と §5.4 (Variable Substitution) は、catalog のフィールド値に含まれる `%name%` を、catalog を取得した URI の fragment のパラメータで置換すると定める。moq-pub は `cat` が指定された配信で `authInfo` に `{"cat":"%cat%"}` を書く。
moq-sub は catalog を decode する前にこの置換を行っていないため、`%cat%` が未解決のまま catalog に残り、認可情報として使えない。

本 issue は moq-sub の catalog 受信経路に `msf::resolve_catalog_variables` を配線し、catalog の文字列値を URI fragment で解決できるようにする。

## 現状

- `crates/moq-sub/src/pipeline/catalog.rs` の `read_catalog_fetch_objects` と `read_catalog_objects` は、受信した catalog Object を `MsfCatalogObject::decode_with_object_properties` で decode する。
- `MsfCatalogObject::decode_with_object_properties` は Object Property と Track Property から圧縮方式を決めて `MsfCatalogObject::decode_with_compression` を呼ぶ。`decode_with_compression` は `MsfCatalogDocument::decode(payload, compression)` を呼ぶだけで、実際の展開は `MsfCatalogDocument::decode` 内の `decompress_payload` が行う。
  変数置換は行わない。
- `msf::resolve_catalog_variables` は `src/msf.rs` に実装済みで、JSON の文字列リテラル内の `%name%` を fragment の `name=value` で置換する。呼び出し層は `#` 以降の fragment 全体 (`msf:` を含む) を渡す契約である。fragment が無い場合は空文字列を渡す。
- moq-sub の catalog は、起動時の fill fetch と購読 (Subgroup) だけでなく、購読確立後に届く独立した catalog と delta update、GOAWAY 移行後の再購読でも受信する。どの経路も同じ decode 処理を通るが、置換はどこでも行われていない。
- `Config.url` は `ServerUrl` を持ち、`ServerUrl.fragment` に `MoqtFragment { fragment_type, value }` がある。起動時は `config.url`、control GOAWAY による full session migration 後は `PipelineState.url` を現在の URL として使う。
  request stream の GOAWAY で catalog 購読を別 URL の side session へ移行する経路では `SideSessionRequest.url` が現在の URL で、`PipelineState.url` は main session の URL のままである。
  `StreamTaskContext` には現在の fragment を渡す経路が無い。
- `docs/missing-features.md` は「MSF の変数置換」と「`authInfo` を参照せず、変数置換もしない」に、moq-sub が置換を通さない現状を記録している。

## 設計方針

- 変数置換は圧縮展開の後、JSON の decode の前に適用する。現在は展開が `MsfCatalogDocument::decode` の内部にあるため、`MsfCatalogObject` 側で展開と置換を担えるよう、展開と JSON decode の境界を整理する。
  `MsfCatalogObject::decode_with_object_properties` と `MsfCatalogObject::decode_with_compression` の両方で fragment を渡せる API とし、置換を通らない decode 経路を残さない。
  `MsfCatalogDocument::decode` の公開シグネチャを変えるか、fragment を受け取る新しい decode API を追加するかは実装時に決める。
- 置換に使う fragment は、その catalog Object を受信した時点の現在の session URL の `#` 以降とする。control GOAWAY の full session migration 後は `PipelineState.url`、request stream GOAWAY の side session では `SideSessionRequest.url` の fragment を使う。
  side session の catalog Object は `catalog_tx` 経由で main loop へ渡されるため、main loop の `PipelineState.url` や `config.url` の fragment を side session に使わない。
- `ServerUrl.fragment` は `MoqtFragment { fragment_type, value }` で `#` を含まないため、`resolve_catalog_variables` へは `fragment_type:value` の形で `#` 以降全体を組み立てて渡す。fragment が無い場合は空文字列を渡す。percent-decode は行わない。
- 初期の `receive_catalog`、継続受信の stream task、control GOAWAY の full session migration 後の再購読、request stream GOAWAY の side session の再発行のすべてに、その session の現在の fragment を渡す。stream task には `StreamTaskContext` に fragment を持たせるなど、session ごとの値を渡す。
- 変数置換のエラーは `MessageError::InvalidCatalog` として既存の catalog decode エラーと同じ経路で扱う。未定義の変数参照は `resolve_catalog_variables` の契約どおり保持する。
- 置換の対象は `authInfo` に限定せず、catalog のすべての文字列値とする (MSF §5.4)。
- `docs/missing-features.md` の変数置換に関する記述を実装に合わせて更新する。公開 API の説明を記載している `docs/msf.md` と `skills/shiguredo-moqt/SKILL.md` も、decode API の変更に合わせて更新する。`authInfo` を参照しない点は本 issue の範囲外として残す。

## 完了条件

- `#msf:...&cat=<Base64 token>` を指定した moq-sub が受信した catalog の `authInfo.cat` が、`%cat%` ではなく fragment の値になること。
- 任意の catalog 文字列値に含まれる `%name%` が、現在の URL fragment の `name` で置換されること。
- 未圧縮の catalog と gzip 圧縮の catalog の両方で、圧縮展開の後に置換されること。
- `MsfCatalogObject::decode_with_object_properties` と `MsfCatalogObject::decode_with_compression` の両方で「展開 → 置換 → JSON decode」の順序が守られること。
- 起動時の fill fetch、購読で届く独立した catalog と delta update、control GOAWAY の full session migration 後の再購読、request stream GOAWAY の side session の再発行の各経路で、その session の URL fragment による置換が適用されること。
- `ServerUrl.fragment` から `fragment_type:value` を組み立て、fragment が無い場合は空文字列を渡すこと。
- fragment が無い場合と未定義の変数参照の場合の挙動が `resolve_catalog_variables` の契約と一致すること。
- 置換エラーが catalog の decode エラーとして扱われること。
- `docs/missing-features.md`、`docs/msf.md`、`skills/shiguredo-moqt/SKILL.md` の記述が実装と一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 解決方法

- `MsfCatalogDocument::decode_with_variables` を追加し、圧縮展開、変数置換、JSON decode の順に処理するよう `decode_json` を共通化した。`MsfCatalogObject::decode_with_object_properties` と `decode_with_compression` に fragment を追加し、どちらの経路も置換を通るようにした。
- `MsfCatalogDocument::decode` は変数置換を行わない既存 API として維持し、公開 API の doc と `docs/msf.md`、`skills/shiguredo-moqt/SKILL.md` を更新した。
- `moq-sub` の `catalog_fragment` で `ServerUrl.fragment` から `fragment_type:value` を組み立て、起動時の `receive_catalog`、継続受信の stream task、control GOAWAY の full session migration、request stream GOAWAY の same-session 再発行と side session のすべてに session の fragment を渡した。
- catalog の MSF_COMPRESSION を移行・再発行の SUBSCRIBE_OK からも更新し、gzip catalog の移行後も展開してから置換できるようにした。
- 変数置換の出力が 16 MiB を超える場合は `InvalidCatalog` とする上限を追加した。`msf:` fragment の先頭要素 (track-identifier) は `=` を含んでも変数ペアとして扱わないよう `parse_fragment_pairs` と `resolve_catalog_variables` を揃えた。
- テスト: fill fetch と Subgroup の catalog と delta、起動時、同一 session 再発行、full migration、side session の変数置換と gzip 圧縮、未サポート圧縮方式、出力上限、`authInfo.cat` の置換を追加した。
- `docs/missing-features.md` の変数置換未対応の記述を削除し、`authInfo` 未参照の記述を更新した。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ることを確認した。
