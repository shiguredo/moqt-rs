# README / SKILL.md / docs に LOCMAF draft-02 の記載を追加する

- Created: 2026-12-03
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

LOCMAF draft-02 は、低遅延 CMAF の chunk を MOQT Object の payload として運ぶ packaging である。`refs/moq/draft-einarsson-moq-locmaf-02.txt` は 2026-12-01 付の Informational な individual draft であり、CMSF カタログの packaging 値 `locmaf` と `packagingMetadata` の `version` で通知する (§5)。

0475 で `src/locmaf.rs` の Object codec と正規化再構成、`src/msf.rs` の `MsfPackaging::Locmaf` と `MsfTrack::locmaf_version()` を実装した。0475 は実装だけを担当し、README / SKILL.md / docs の LOCMAF 対応を後続 issue に送っている。

しかし現状、利用者向けの文書には LOCMAF の記載がまったくない。利用者は、ライブラリが LOCMAF のどの version に対応しているか、どの API をどの順で使うか、どの仕様のどの節に準拠しているかを、コードを読まずに知ることができない。本 issue は、コードを変えずに README / docs / SKILL.md / サンプルの README と crate doc へ LOCMAF の記載を追加する。0476 / 0477 / 0478 / 0479 / 0480 / 0481 の完了後に着手する。

CMSF の文書は 0474 が担当する。本 issue は CMSF の記載を追加せず、LOCMAF の記載だけを追加する。

## 現状

- `README.md`:
  - 「特徴」の「対応仕様」は、MOQT draft-23 / LOC draft-05 / MSF draft-02 / C4M draft-02 の 4 行を ``[表題](URL) `draft-NN` `` の形で並べている。LOCMAF の行はない。
  - 「使い方」には LOC / MSF / C4M などの節があるが、LOCMAF の節はない。
- `crates/README.md` の冒頭は、サンプルが draft-ietf-moq-transport-23 / loc-05 / msf-02 / c4m-02 に準拠すると書いている。crate doc (`crates/moq-pub/src/lib.rs` / `main.rs`、`crates/moq-sub/src/lib.rs` / `main.rs`) も 3 仕様の「... に準拠。」で、LOCMAF を含まない。moq-pub / moq-sub は LOCMAF 未対応であり、0476〜0481 が open である。
- `docs/msf.md`:
  - MSF-02 の実装状況で、Catalog / CMSF / Log / Metrics payload / Timeline / URI / 未対応などの節を持つ。CMSF の節は 0467 が起こし、0469〜0473 が追記する。冒頭の対応仕様の文は 0474 が直す。LOCMAF の節はない。
  - Catalog 節の `MsfPackaging` の列挙は loc / mediatimeline / eventtimeline / moqlog / moqmetrics / catalog / cmaf で、locmaf がない。
- `docs/loc.md` は LOC-05 の実装状況であり、LOCMAF は扱わない。
- `docs/missing-features.md` は 2026-10-14 調査 / develop の 08f38d2 (2026-11-22) 基準のスナップショットである。対象仕様は MOQT / LOC / MSF / C4M で、LOCMAF はない。LOCMAF の実装 (0475) はこの基準より後である。
- `skills/shiguredo-moqt/SKILL.md`:
  - frontmatter の description は「LOC / MSF の codec」、特徴の「対応仕様」は MOQT / LOC / MSF / C4M である。
  - モジュール構成に `locmaf` の行がない。MSF の Catalog の型一覧は `MsfPackaging` を列挙するだけで variant を書いておらず、`MsfTrack::locmaf_version()` の記載もない。
  - 「準拠仕様」の節に LOCMAF がなく、MSF の行は draft-ietf-moq-msf-01 のままである (MSF の版の修正は 0474 の担当)。
- コード側の根拠 (本 issue では変更しない):
  - `src/lib.rs` は `pub mod locmaf;` と「Low Overhead CMAF の Object codec と正規化再構成」のモジュール doc を持つ。
  - `src/locmaf.rs` は `LOCMAF_VERSION` (`"0.4"`) と element type の 4 定数 (`ELEMENT_TYPE_GEN_BOX` / `ELEMENT_TYPE_FULL_HEADER` / `ELEMENT_TYPE_DELTA_HEADER` / `ELEMENT_TYPE_RAW_BOXES`) を公開する。
  - `src/locmaf.rs` は `LocmafError`、`LocmafGenBox`、`LocmafTrexDefaults`、`LocmafTencDefaults`、`LocmafTrackDefaults`、`LocmafSubsampleMap`、`LocmafCenc`、`LocmafChunk`、`LocmafHeaderKind`、`LocmafObject`、`LocmafGroupState` を公開する。
  - `src/msf.rs` は `MsfPackaging::Locmaf`、`MsfTrack::locmaf_version()`、locmaf の initRef 検証、encode 時の version 検査を持つ。
  - `rg -i locmaf` は README / crates / docs / skills で 0 件であり、src / tests / pbt / fuzz / issues / refs にだけ現れる。

## 設計方針

### 対象範囲と 0474 / 0476〜0485 との切り分け

- 本 issue が更新するのは `README.md`、`docs/msf.md`、`skills/shiguredo-moqt/SKILL.md`、`crates/README.md`、crate doc 4 ファイル (`crates/moq-pub/src/lib.rs` / `main.rs`、`crates/moq-sub/src/lib.rs` / `main.rs`)、`crates/moq-pub/README.md` の `--input-cmaf` の 1 行である。
- CMSF の記載は 0474 が担当する。本 issue は `docs/msf.md` の冒頭の対応仕様、CMSF の節、`crates/README.md`、crate doc、SKILL.md の CMSF 関連を変更しない。CMSF と LOCMAF が同じ行や同じ節に並ぶ箇所だけ、両方が載る形にする。
- `crates/moq-pub/README.md` は 0471 / 0480 / 0481 / 0484 / 0485、`crates/moq-sub/README.md` は 0472 / 0478 / 0479 / 0483 が担当する。本 issue は、0476 が追加する `--input-cmaf` の説明がどの issue にも含まれていないため、その 1 行だけを追記する。
- `crates/README.md` と crate doc は本 issue で更新する。0476 / 0477 / 0478 / 0479 / 0480 / 0481 の完了後に着手するため、サンプルは LOCMAF に対応済みである。LOCMAF を準拠仕様に足しても、サンプルの対応状態と矛盾しない。
- 追加する文書に issue 番号を書かない。節番号は `refs/moq/draft-einarsson-moq-locmaf-02.txt` の LOCMAF-02 の節番号を使う。

### README.md

- 「特徴」の「対応仕様」で、次の 1 行を追加する。
  `` - [Low Overhead CMAF for Media over QUIC (LOCMAF)](https://datatracker.ietf.org/doc/html/draft-einarsson-moq-locmaf-02) `draft-02` ``
- 追加する行は、MSF の行と同じ 2 スペースのインデントにする。表題は `refs/moq/draft-einarsson-moq-locmaf-02.txt` のヘッダの「Low Overhead CMAF for Media over QUIC (LOCMAF)」をそのまま使う。URL は datatracker の `/doc/html/` 形式の `-02` の URL である。
- 0474 は MSF の次に CMSF の行を入れる。両方が完了したときの並びは MSF / CMSF / LOCMAF にする。
  - 本 issue が先に完了する場合は MSF の次が LOCMAF になり、0474 がその間に CMSF を挿入する。
  - 0474 が先に完了する場合は MSF の次が CMSF になるため、本 issue は CMSF の次に LOCMAF を挿入する。
- 「使い方」に LOCMAF のコード例は追加しない。`LocmafTrackDefaults` の構築には CMAF Header の解析結果が必要であり、ライブラリ単体で完結する短い例にできないためである。API の流れは `docs/msf.md` と SKILL.md に書く。

### docs/msf.md

- `## CMSF` の後、`## Log / Metrics payload` の前に `## LOCMAF` の節を追加する。冒頭に、LOCMAF-02 は Informational な individual draft であり、CMAF chunk を MOQT Object として運ぶ CMSF カタログ用の packaging であることを書く。
- カタログ (§5):
  - `MsfPackaging::Locmaf` (`"locmaf"`) は CMSF カタログ専用の packaging 値であり、素の MSF カタログでは使わない (§5)。Catalog 節の `MsfPackaging` の列挙にも `locmaf` を加える。
  - カタログの track は `"packaging": "locmaf"` と `"packagingMetadata": "version=0.4"` を持つ。`version` キーは全 role で必須であり、LOCMAF-02 の version は `0.4` である。ライブラリの `LOCMAF_VERSION` が `"0.4"` を返す。
  - 受信側は、未対応の version、または `version` キーを持たない locmaf の track を購読してはならない (MUST NOT)。同じ source を別の packaging でも提供している場合は、そちらを選んでもよい (MAY)。
  - `MsfTrack::locmaf_version()` は packaging が locmaf のときだけ `version` を返す。decode は version の有無や値でカタログを拒否せず、encode は完全カタログと delta の add で version キーを持たない locmaf の track を `InvalidCatalog` にする (clone / update の断片では `packaging` と `packagingMetadata` の両方を明示した場合だけ検査する)。購読可否の判定は受信側のアプリケーションの責務である。
  - `initRef` は全 role で必須である (§5)。参照先の type は問わず、`inline` が一般的である (§5, §6)。ライブラリは locmaf の track に initRef を要求し、参照先を検証するが、CMAF Header の中身は検証しない。
  - LOCMAF は `streamMapping` を定義しない (§5)。DRM は CMSF の `contentProtections` / `contentProtectionRefIDs` で通知し、LOCMAF は catalog フィールドを追加しない。
- Group / Object (§3):
  - 1 MOQT group = 1 CMAF segment、1 MOQT Object = 1 CMAF chunk である。
  - 1 group の全 Object を単一の subgroup に載せなければならない (MUST)。Datagram Delivery Mode を使ってはならない (MUST NOT)。
  - group の最初の moof を持つ Object は full header でなければならない (MUST)。その Object より前に置けるのは rawBoxes Object だけである。
  - Object の欠落 (Object ID の飛び、subgroup stream の reset) を検出したら、以降の delta を適用してはならない (MUST NOT)。次の full chunk、次の rawBoxes Object、または次の group から再開する。欠落の検出と state の reset は session / application の責務である。
- Object の形 (§7, §9):
  - moof を持つ形は `genBox* → locmafHeader → mdat raw payload` である。もう 1 つの形は、Object 全体が単一の rawBoxes 要素になる形である。
  - element_type は 1 = genBox、2 = locmafFullHeader、3 = locmafDeltaHeader、4 = rawBoxes である (§7.1 Table 2)。full と delta の区別は element_type だけで行い、Object の位置から推測してはならない。
  - 未知の先頭 element_type は malformed として拒否する。未知の要素は自己区切りではないため読み飛ばせない。rawBoxes が先頭以外に現れる Object と、header の後に genBox が続く Object も拒否する。
  - rawBoxes Object は in-group の delta state を reset する (§9.3)。直後の moof を持つ Object は full header でなければならない。sample を持たない event-only track は `trunSampleCount = 0` と空の mdat payload で表す (§14)。
  - field ID は LOC-05 の Properties ではなく、LOCMAF-02 §10 が独自に定める (§7.3)。偶奇の framing だけを LOC と共有する。未知の field ID は偶奇の framing で読み飛ばし、同じ field ID の重複は拒否する。
- CMAF Header (§6):
  - CMAF Header (ftyp + moov) は initDataList の entry で運び、track の initRef から参照する。moov は単一の trak を持たなければならない (§4.1, §6)。
  - コアの `shiguredo_moqt` は ISO BMFF に依存しないため、CMAF Header の解析は呼び出し側が行い、track_ID / timescale / trex / tenc / hdlr / elst から `LocmafTrackDefaults` を組み立てる。
- CENC (§10.4, §13, §15.8):
  - `senc` の per-sample IV と subsample map は locmafHeader の field 9 / 11 / 13 / 15 / 16 で運ぶ (§13.2)。
  - `saiz` / `saio` は運ばず、受信側が再構成する (§13.2, §15.8)。
  - `tenc` は CMAF Header にそのまま入る (§13.2)。保護スキームは `tenc.default_isProtected` と `schm.scheme_type` で示す (§13.1)。
  - `sgpd` / `sbgp` による KID 変更、per-fragment の `pssh`、`subs` は対象外である (§13.2)。保護されていない track が CENC の field を持つ chunk は拒否し (§10.4)、`aux_size` が 255 を超える chunk も拒否する (§15.8)。
- 正規化再構成 (§15):
  - 同じ effective 値、genBox 列、mdat payload、CMAF Header からは、byte 単位で同一の CMAF chunk を再構成できなければならない (§15)。`LocmafChunk::reconstruct` がこの正規形を返す。
  - 再構成順は genBox* → moof → mdat で、moof の中は mfhd → traf、traf の中は tfhd → tfdt → trun → saiz → saio → senc である (§15.2)。`tfhd` の flag、`trun` の version、`data_offset`、`mdat` のヘッダ、`saio` の offset は §15.4〜§15.8 のとおりに固定する。
  - rawBoxes Object の正規形は運ばれた box の bytes そのものである (§9.4, §15)。再構成した box の ISO BMFF 構造の検証は呼び出し側の責務である (§18)。
- API の使い方:
  - 受信側は `LocmafObject::decode` → `LocmafGroupState::apply` → `LocmafChunk::reconstruct` の順に使う。`LocmafGroupState::reset` は group の開始時と Object 欠落時に呼ぶ。rawBoxes Object は `raw_boxes()` の bytes をそのまま CMAF chunk として使う。
  - 送信側は `LocmafGroupState::encode_full` / `encode_delta` を使う。BMDT の導出と合わない chunk では `encode_delta` が `LocmafError::ChunkMismatch` を返すため、full header に切り替える。rawBoxes は `LocmafObject::new_raw_boxes` で作る。
  - frame interface 用に `LocmafChunk::sample_byte_range` / `sample_duration_at` / `sample_flags_at` / `sample_composition_time_offset` / `sample_initialization_vector` / `sample_subsample_range` がある (§16)。
  - 型は `shiguredo_moqt::locmaf` から import する (`LOCMAF_VERSION` / `LocmafObject` / `LocmafGroupState` / `LocmafChunk` / `LocmafTrackDefaults` / `LocmafError` など)。

### skills/shiguredo-moqt/SKILL.md

- description の「LOC / MSF の codec」を「LOC / MSF / LOCMAF の codec」にする。0474 が CMSF を足す場合は「LOC / MSF / CMSF / LOCMAF の codec」にする。
- 特徴の「対応仕様」に LOCMAF `draft-02` を加える。並びは MOQT / LOC / MSF / LOCMAF / C4M。0474 の CMSF が入る場合は MSF の次に CMSF、その次に LOCMAF を置く。
- モジュール構成の表の `loc` の次に `locmaf` の行を追加し、役割を「LOCMAF の Object codec と正規化再構成」とする。
- MSF の Catalog の型一覧で `MsfPackaging` の variant を書き、`locmaf` を含める。`MsfTrack::locmaf_version()` が packaging の値に応じて `version` を返すことを 1 行で書く。
- MSF の節の後 (multi-variant track switching の後) に ``## LOCMAF (`locmaf`)`` の節を追加する。型、定数、関数を定義元モジュールの import とともに列挙し、受信と送信の呼び出し順、`LocmafError` の扱いを書く。
  - `LOCMAF_VERSION`、element type の 4 定数、`LocmafError`、`LocmafGenBox` / `LocmafTrexDefaults` / `LocmafTencDefaults` / `LocmafTrackDefaults` / `LocmafSubsampleMap` / `LocmafCenc` / `LocmafChunk` / `LocmafHeaderKind` / `LocmafObject` / `LocmafGroupState`。
  - `LocmafObject::decode` / `new_raw_boxes` / `raw_boxes` / `header_kind` / `gen_boxes` / `mdat_payload` / `encode`。
  - `LocmafGroupState::new` / `reset` / `has_reference` / `apply` / `encode_full` / `encode_delta`。
  - `LocmafChunk::reconstruct` と sample accessor の一覧。
- 「準拠仕様」の節に LOCMAF を MSF の次に追加する。表題は「Low Overhead CMAF for Media over QUIC (LOCMAF)」、URL は `https://datatracker.ietf.org/doc/html/draft-einarsson-moq-locmaf-02`。individual draft であることを書く。0474 の CMSF が入る場合は MSF の次を CMSF、その次を LOCMAF にする。
- re-export しない方針に合わせ、型は `shiguredo_moqt::locmaf::...` から import する例を書く。既存の書き方 (型は定義元モジュールから import) に合わせ、ルートからの import 例を書かない。

### docs/missing-features.md

- 更新しない。この文書は 2026-11-22 時点のスナップショットであり、LOCMAF の実装より前の状態を調査したものである。対象仕様に LOCMAF の名前だけを足すと、LOCMAF を調査済みと誤読させる。追加するには LOCMAF の publisher / subscriber の対応状況の調査が必要であり、本 issue の範囲を超える。LOCMAF の差分は、サンプルの LOCMAF 対応が進んだ後にまとめて調査して追加する。

## テスト

- 変更した Markdown に対して、`prek run markdownlint-cli2 --files <変更したファイル>`、`prek run trailing-whitespace --files <変更したファイル>`、`prek run end-of-file-fixer --files <変更したファイル>` が通ること。
- `rg -i locmaf README.md docs/msf.md skills/shiguredo-moqt/SKILL.md crates/README.md crates/moq-pub/src/lib.rs crates/moq-pub/src/main.rs crates/moq-sub/src/lib.rs crates/moq-sub/src/main.rs` が、対応する仕様を書いた箇所すべてに一致すること。
- `git diff --name-only HEAD` が、本 issue が更新するファイル (README.md、docs/msf.md、SKILL.md、crates/README.md、crate doc 4 ファイル、crates/moq-pub/README.md の `--input-cmaf` の行) だけであること。他の issue が先に完了していても、本 issue の変更範囲はこの一覧で確認する。
- 追加した節番号と URL が `refs/moq/draft-einarsson-moq-locmaf-02.txt` の §3 / §5 / §6 / §7.3 / §9 / §10 / §10.4 / §13 / §14 / §15 と一致することを確認する。
- crate doc を変更するため、`cargo doc --workspace` を通す。

## 範囲外

- `docs/missing-features.md` の更新 (スナップショットの基準が LOCMAF 実装より前)。
- `docs/loc.md` の更新 (LOC-05 の文書であり、LOCMAF は独自の field ID 空間を使う)。
- `crates/moq-pub/README.md` の LOCMAF の説明 (`--input-cmaf` の 1 行を除く。0471 / 0480 / 0481 / 0484 / 0485)。
- `crates/moq-sub/README.md` の LOCMAF の説明 (0472 / 0478 / 0479 / 0483)。
- `docs/msf.md` の CMSF の節への受信側の追記 (0472 / 0479)。
- CMSF の記載 (0474)。
- README の「使い方」への LOCMAF のコード例。
- `src/` / `crates/` / `tests/` / `pbt/` / `fuzz/` のコード変更。
- LOCMAF の publisher / subscriber の実装 (0476〜0481)。

## 完了条件

- `README.md` の「特徴」の「対応仕様」に LOCMAF draft-02 の行があり、表題、URL、`draft-02` の表記が既存の行と揃っていること。
- `docs/msf.md`:
  - `## LOCMAF` の節が `## CMSF` の後、`## Log / Metrics payload` の前にあること。
  - 節が §5 (packaging / version / initRef / streamMapping)、§3 (1 group = 1 CMAF segment、単一 subgroup、Datagram 禁止)、§7 / §9 (2 形態と欠落時の再開)、§7.3 / §10 (field ID)、§6 (CMAF Header)、§10.4 / §13 / §15.8 (CENC)、§14 (event-only)、§15 (正規化再構成) を扱っていること。
  - Catalog 節の `MsfPackaging` の列挙に `locmaf` があること。
  - `LocmafObject` / `LocmafGroupState` / `LocmafChunk` / `LocmafTrackDefaults` / `LOCMAF_VERSION` の使い方が書かれていること。
- `skills/shiguredo-moqt/SKILL.md`:
  - description、特徴の「対応仕様」、モジュール構成、「準拠仕様」に LOCMAF があること。
  - `MsfPackaging` の variant に `locmaf` があり、`MsfTrack::locmaf_version()` の記載があること。
  - ``## LOCMAF (`locmaf`)`` の節に、`src/locmaf.rs` の公開型、定数、関数が定義元モジュールからの import とともに列挙されていること。
  - re-export を前提にした import 例がないこと。
- `crates/README.md` と crate doc 4 ファイルの準拠仕様に LOCMAF draft-02 が入っていること。
- `crates/moq-pub/README.md` に `--input-cmaf` の説明が 1 行あること。
- 追加した文書に issue 番号がなく、節番号が LOCMAF-02 の一次資料と一致していること。
- `docs/missing-features.md`、`docs/loc.md`、`crates/moq-pub/README.md` の `--input-cmaf` 以外、`crates/moq-sub/README.md` に、本 issue の変更で LOCMAF の記載を増やしていないこと。
- 変更した Markdown に対して `prek` の markdownlint-cli2 / trailing-whitespace / end-of-file-fixer が通ること。
- コードを変更しないため `cargo test --workspace` は必須としない。crate doc を変更するため `cargo doc --workspace` が通ること。

## 解決方法

LOCMAF-02 の利用者向け文書を追加した。

- `README.md` の「対応仕様」に LOCMAF draft-02 の行を追加した
- `docs/msf.md` に `## LOCMAF` の節を追加した。カタログ (§5)、Group / Object (§3, §7, §9)、CMAF Header (§6)、CENC (§10.4, §13, §15.8)、正規化再構成 (§15)、API の使い方 (§16, §18) を、一次資料の節番号と実装の API に対応させて書いた
- `docs/msf.md` の `msf::selection` の記述を、locmaf の version と `initRef` の判定、`select_track` の規則に合わせた
- `skills/shiguredo-moqt/SKILL.md` の description、対応仕様、モジュール構成、`MsfPackaging` の variant、`MsfTrack::locmaf_version()`、`## LOCMAF (locmaf)` の節、準拠仕様を更新した
- `crates/README.md` と moq-sub の crate doc の準拠仕様に LOCMAF packaging を追加した
- `docs/missing-features.md` と `docs/loc.md` は、調査基準が LOCMAF の実装より前であるため更新していない
