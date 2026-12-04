# README や SKILL.md などの文書に CMSF draft-01 対応を記載する

- Created: 2026-11-23
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-04
- Refreshed: 2026-12-03

## 目的

CMSF 対応 (0467〜0472) が揃ったら、利用者向けの入口になる文書と、対応仕様を名乗る crate doc やモジュール doc に CMSF draft-01 を載せる。0437 (MSF の版表記) や 0420 (C4M の文書) と同じく、CMSF の機能の issue とは分けて最後に更新する。0476 / 0478 は 0471 / 0472 の前提であり、本 issue の開始条件に含める (ともに完了済み)。

開始条件に 0473 (prft による壁時計の同期) は含めない。CMSF-01 は prft を定めておらず、0473 は本実装が CMSF に加える実装上の選択 (moq-pub の prft 付与、moq-codec の時刻変換、moq-sub の読み取り) である。0473 がなくても、CMSF を対応仕様として載せる内容に偽りはない。0473 は、着手前の確認ができなければ pending になり得る。

次の文書は、それぞれの機能の issue が自分の分を更新するので、本 issue の対象外である。

- `docs/msf.md` の CMSF の節 (0467 が新設し、0469〜0473 と 0479 / 0484 / 0485 が追記する。0468 は Catalog の節を直す)。ただし、CMSF の節の外にある冒頭の対応仕様の文は本 issue で直す
- `crates/moq-pub/README.md` (0471 / 0480 / 0481 / 0484 / 0485)
- `crates/moq-sub/README.md` (0472 / 0478 / 0479 / 0483)
- `crates/moq-codec` の crate doc (0473)

## 現状

- `README.md` の「対応仕様」には、MoQT draft-23 / LOC draft-05 / MSF draft-02 / LOCMAF draft-02 / C4M draft-02 の 5 行が ``[表題](URL) `draft-NN` `` の形で載っている。LOCMAF の行は既にある。CMSF は載っていない。LOC の行は、表題 (「Low Overhead Media Container」) を縮めて「Low Overhead Container」にしている。
- `skills/shiguredo-moqt/SKILL.md` は、ライブラリ `shiguredo_moqt` の機能と API のリファレンスである。moq-pub / moq-sub の CLI は扱っていない。CMSF の記載はない。対応仕様に関わる記載は次の 4 か所にある。
  - frontmatter の description の「LOC / MSF / LOCMAF の codec」。スキルが起動する条件にもなる
  - 特徴の箇条の「**対応仕様**: MOQT `draft-23` / LOC `draft-05` / MSF `draft-02` / LOCMAF `draft-02` / C4M `draft-02`」
  - モジュール構成の表の `msf` 行の「MSF Catalog / Timeline / URI」
  - 「## 準拠仕様」の節。MSF の行は「draft-ietf-moq-msf-01 - MOQT Streaming Format」と、その URL のままである。0437 は完了条件で SKILL.md の MSF の版表記と URL を draft-02 にするとしていたが、この節を更新し損ねている
- `skills/shiguredo-moqt/SKILL.md` の MSF の API の記載:
  - 型の一覧は「`MsfCatalog` / `MsfDeltaOperation` / `MsfDeltaUpdate` / `MsfTrack` / `MsfCloneTrack` / `MsfUpdateTrack` / `MsfRemoveTrack` / `MsfInitData` / `MsfBuffers` / `MsfPackaging`」と、定数 `MSF_CATALOG_TRACK_NAME` / `MSF_VERSION` である。
  - `MsfPackaging` の variant には `Cmaf` / `Locmaf` が既に書かれている (`Loc` / `MediaTimeline` / `EventTimeline` / `MoqLog` / `MoqMetrics` / `Catalog` / `Cmaf` / `Locmaf`)。CMSF の型 (`Cmsf*`) と CMSF の節は書かれていない。
  - ライブラリは re-export をしないので、SKILL.md は「型は定義元モジュールから直接 import すること」としている。`msf` モジュールには `src/msf.rs` 本体のほかに、サブモジュール `catalog_builder` / `compression` / `group` / `log` / `metrics` / `receiver` / `selection` / `uri` / `variant` (`src/msf/`) がある。
  - `MsfTrack` のフィールドは「`name` / `namespace` / … などを持つ単一構造体」と書かれている。`MsfCloneTrack` のフィールドの記載はない。
  - `MsfTrack::stream_mapping` と `StreamMapping` の記載はない。
  - `build_catalog_json` のシグネチャは 4 引数のままである。現行は `content_protections: &[CmsfContentProtection]` を第 5 引数に取る 5 引数である。
  - `select_track` の説明は「loc 系列 (loc / locmaf) の packaging」を選ぶと書いている。0472 の完了後は cmaf を含む述語に変わり、保護された cmaf を除外するので、この説明は古くなる。
- `docs/msf.md` の「ライブラリが提供する構築と選択」の節は「`msf::selection` が loc / locmaf の packaging…」と書いている。0472 の完了後は cmaf を含む述語に変わるので、この記述は古くなる。
- 対応仕様を名乗る記載が、ほかに次の場所にある。どれも CMSF を含まない。
  - `crates/README.md`: 「draft-ietf-moq-transport-23、draft-ietf-moq-loc-05、draft-ietf-moq-msf-02、draft-ietf-moq-c4m-02 に準拠しています。」と、その次の行の「moq-pub と moq-sub は draft-einarsson-moq-locmaf-02 の LOCMAF packaging にも準拠しています。」
  - crate doc: `crates/moq-pub/src/lib.rs` / `main.rs` と `crates/moq-sub/src/lib.rs` / `main.rs` の「draft-ietf-moq-transport-23、draft-ietf-moq-loc-05、draft-ietf-moq-msf-02、draft-einarsson-moq-locmaf-02 の LOCMAF packaging に準拠する。」(moq-pub/src/main.rs と moq-sub の 2 ファイルは文末が「に準拠。」)
  - モジュール doc: `src/msf.rs` の「draft-ietf-moq-msf-02 に基づく。」と、`src/lib.rs` の `msf` モジュールの「MOQT Streaming Format のカタログとタイムラインのコーデック (draft-ietf-moq-msf-02)」
  - `docs/msf.md` の冒頭: 「[draft-ietf-moq-msf-02](…) の実装状況です。」CMSF の節と LOCMAF の節 (後者は 0482 が追加済み) はあるが、冒頭の文には両方の仕様がない
  - `docs/missing-features.md`: 対象仕様の段落に CMSF がない。0482 は、LOCMAF を足すと調査済みと誤読させるとして、対象仕様の段落に LOCMAF を足さない判断をしている
    - 第 3 節「ライブラリの API 露出と example での未使用」の表は、「`src/` の公開 API のうち `crates/` から呼ばれていないもの、および draft の MAY に対応していないもの」を収録している。
    - その表の「`initDataList` の `inline` / `track-property` 型、`initRef` の読み取り」の行 (`MsfInitDataKind::Inline` / `TrackProperty`、`MsfTrack::init_ref`、MSF §5.1.7 / §5.2.14 / §12.2) は、
      「moq-pub は `object-property` 型の entry と initRef だけを載せる (5.14)。moq-sub は initRef を読まず、in-band の Video Config / Audio Config を使う」と書いている。
    - 0471 は cmaf の track の init segment を initDataList の inline entry に入れて initRef から参照し、0472 はそれを読む。そのため、完了後は cmaf の track で `MsfInitData` (`MsfInitDataKind::Inline`) と initRef が両方の crate から使われる。
    - 一方、`MsfInitDataKind::TrackProperty` の entry は、完了後もどちらの crate からも使われない。
    - loc の track の initRef と `ObjectProperty` の entry は moq-pub が載せる (`src/msf/catalog_builder.rs`。Video Config を Object に載せない VP8 / VP9 の映像 track を除く) が、moq-sub は loc の track の initRef を読まない。LOC 経路を変えないので、loc の track では in-band の Video Config / Audio Config を使うままである。
    - 0471 / 0472 の完了で、ほかにも次の記述が事実と食い違う。
      - 5.12: 「`crates/moq-pub/src/catalog.rs` が設定するのは name / namespace / packaging / role / isLive / codec / width / height / framerate / bitrate / maxGopDuration / maxGroupDuration / targetLatency / renderGroup / samplerate / channelConfig / authInfo である。」
        引用は現行文のままである。実装の実体は `src/msf/catalog_builder.rs` に移っており、loc の track の initRef と root の `object-property` 型の initDataList がすでに加わっているので、現状でも食い違っている。
        0476 / 0478 の locmaf の track、0471 の cmaf の track では initRef と root の `inline` 型の entry が加わる
      - 6.5: 「トラックを選ぶ条件は codec の一致だけで、`packaging` (§5.2.4) と `isLive` (§5.2.8) を判定していない。」現状でも `is_loc_family_packaging` (loc / locmaf) で packaging を見ており、codec だけで選んでいないので食い違っている。0472 で cmaf の track も選ぶようになる
      - 6.13: 0483 が loc / locmaf まで更新済みで、「loc packaging で録画できる codec は映像が VP8 / VP9 / AV1 / H.264 / H.265、音声が Opus / AAC-LC に限る (AAC-LC 以外の `mp4a.*` と、Audio Config を持たない `mp4a` 単独は音声を録画しない)。locmaf packaging は CMAF Header の sample entry をそのまま録画に使うため、この制限は当てはまらない。」と書いている。
        0472 で cmaf の track の録画も同じ経路になるが、この文は cmaf に触れていない
      - 5.14: 「Video Config / Audio Config を Object に載せる track (VP8 / VP9 の映像を除く) に `object-property` 型の entry を指す initRef を載せる」。0476 / 0478 の locmaf と 0471 の cmaf の track は Object に LOC property を付けず、object-property の initRef も載せないので、loc の track に限る記述になる
    - 0467〜0470 で増えた CMSF の公開 API のうち、次は `crates/` から呼ばれない。
      - `MsfTrack` / `MsfCloneTrack` の `max_grp_sap_starting_type` / `max_obj_sap_starting_type`。0471〜0473 は設定も参照もしない
      - SAP Type timeline の型と相互変換。0469 は moq-pub / moq-sub での発行と購読を範囲外にしている
      - `MsfCatalog::content_protections` と `Cmsf*` の Content Protection の型は、0477 / 0479 / 0481 / 0484 / 0485 が `crates/` から使っているため、この行の対象から外す
- CMSF-01 の表題は「CMSF- a CMAF compliant implementation of MOQT Streaming Format」である。

## 設計方針

### 仕様の表記

- 表題の先頭の「CMSF- a」は除き、「CMAF compliant implementation of MOQT Streaming Format」と書く (実装判断)。LOC の行と同じく、表題を読みやすく縮める。
- `README.md` の対応仕様の行は、``[CMAF compliant implementation of MOQT Streaming Format](https://datatracker.ietf.org/doc/html/draft-ietf-moq-cmsf-01) `draft-01` `` とする。MSF の行の次、LOCMAF の行の前に置く。
- 準拠を名乗る文 (`crates/README.md`、crate doc、モジュール doc) には、既存の書き方に合わせて `draft-ietf-moq-cmsf-01` を加える。

### SKILL.md

- 対応仕様に関わる 4 か所を更新する。
  - description: 「LOC / MSF / CMSF / LOCMAF の codec」にする。CMSF についての質問でもスキルが起動するようにするためである。LOCMAF は 0482 が追加済みであり、消さずに残す。
  - 特徴の箇条の対応仕様: MSF の後に CMSF `draft-01` を加える。並びは MOQT / LOC / MSF / CMSF / LOCMAF / C4M になる。
  - モジュール構成の表の `msf` 行: CMSF の型も持つことが分かるように、「MSF / CMSF Catalog / Timeline / URI」にする。
  - 準拠仕様の節: MSF と LOCMAF の間に「draft-ietf-moq-cmsf-01 - CMAF compliant implementation of MOQT Streaming Format」と、`https://datatracker.ietf.org/doc/html/draft-ietf-moq-cmsf-01` を加える。
- 準拠仕様の節の MSF の行を、draft-ietf-moq-msf-02 と、その URL に直す。0437 の取り残しで、CMSF を追記する行のすぐ隣にあるためである。
- API の記載は、機械的な基準で決める。
  - 0467〜0470 で `src/` に追加・削除・変更された pub 項目をすべて記載する。pub 項目には、型、enum の variant、定数、関数、メソッド、フィールドを含み、変更にはシグネチャとフィールドの型の変更を含む。実装した `src/` の差分から拾い、issue の記述からは拾わない。関数名や `scheme` の型、新しい型の置き場所のように、issue の時点では決まっていないものがあるためである。
  - 次の 2 か所は 0467〜0470 の範囲外だが、SKILL.md が現行と食い違っているので現行の姿に合わせる。
    - `select_track`: 0472 の完了後は、`loc` / `locmaf` / `cmaf` の packaging を選び、`contentProtectionRefIDs` を持つ `cmaf` の track を除外する述語になる。保護された `locmaf` の track は候補に残る。
    - `build_catalog_json`: 現行は `content_protections: &[CmsfContentProtection]` を第 5 引数に取る 5 引数である。SKILL.md の 4 引数の例を 5 引数に直す。
  - CMSF の型が `msf` モジュールの外 (新しいモジュールなど) に置かれた場合は、モジュール構成の表に行を加え、`src/lib.rs` のそのモジュールの doc にも `draft-ietf-moq-cmsf-01` を書く。
  - 既存の記載の粒度に合わせて、次のように書く。
    - 型と定数は、型の一覧の行に加える。
    - `MsfTrack` に追加したフィールドは、フィールド一覧に加える。
    - `MsfCloneTrack` に追加したフィールドは、1 行で書く。そのとき、`None` が親からの継承であることを添える。
    - 関数とメソッドは、名前と入出力の型、失敗するときのエラーを 1 行で書く。
    - enum に追加した variant は、型の一覧の enum 名に variant を添えて書く。
    - `MsfCatalog` に追加したフィールドは、1 行で書く。
    - 新しい型のフィールドは、型ごとに 1 行で、フィールド名と必須かどうかを書く。
    - サブモジュール (`msf::uri` など) に置かれた項目には、import のパスを添える。re-export がないためである。
  - 少なくとも次が含まれるはずである。これは基準による拾い漏れを確かめるための目安で、閉じた一覧ではない。
    - 0467: `MsfPackaging::Cmaf`、`MsfTrack` / `MsfCloneTrack` の `max_grp_sap_starting_type` / `max_obj_sap_starting_type`
    - 0468: `MsfTrack::stream_mapping` の戻り値の変更。`Result<Option<StreamMapping>, MessageError>` になり、loc 以外の packaging では `Ok(None)` を返す。SKILL.md には元の記載がないので、`StreamMapping` とともに新しく書き起こす
    - 0469: `CmsfSapTypeRecord`、`CMSF_SAP_TYPE_EVENT_TYPE`、`MsfEventTimeline` と record の列の相互変換 (2 方向)
    - 0470: `CmsfContentProtection`、`CmsfDrmSystem`、`CmsfDrmUrl`、`MsfCatalog::content_protections`、`MsfTrack` / `MsfCloneTrack` の `content_protection_ref_ids`
    - `build_catalog_json`: 第 5 引数 `content_protections: &[CmsfContentProtection]` を加えた 5 引数のシグネチャ
- CLI の記載は加えない。CLI は `crates/moq-pub/README.md` / `crates/moq-sub/README.md` が扱う。

### ほかの文書

- `crates/README.md` の準拠の文は、1 行目の「draft-ietf-moq-transport-23、draft-ietf-moq-loc-05、draft-ietf-moq-msf-02、draft-ietf-moq-c4m-02 に準拠しています。」の `draft-ietf-moq-msf-02` の次に `draft-ietf-moq-cmsf-01` を加える。次の行の LOCMAF は変えない。
- crate doc (`crates/moq-pub/src/lib.rs`、`crates/moq-pub/src/main.rs`、`crates/moq-sub/src/lib.rs`、`crates/moq-sub/src/main.rs`) の準拠の文は、次の完成形にする。文末に `draft-ietf-moq-cmsf-01` を足すだけだと「CMSF-01 の LOCMAF packaging」と読めてしまうため、完成形を固定する。
  - 「draft-ietf-moq-transport-23、draft-ietf-moq-loc-05、draft-ietf-moq-msf-02、draft-ietf-moq-cmsf-01 に準拠し、draft-einarsson-moq-locmaf-02 の LOCMAF packaging にも準拠する。」
  - moq-pub/src/main.rs と moq-sub の 2 ファイルは、文末の「に準拠。」を「に準拠する。」に揃える。
- モジュール doc (`src/msf.rs`、`src/lib.rs` の `msf` モジュール) の準拠の文に、`draft-ietf-moq-cmsf-01` を加える。
- `docs/missing-features.md`:
  - 対象仕様の段落に、CMSF `draft-ietf-moq-cmsf-01` を加える。LOCMAF は加えない (0482 が、LOCMAF の名前だけを足すと調査済みと誤読させるとして見送った方針を維持する)。
  - 「`initDataList` の `inline` / `track-property` 型、`initRef` の読み取り」の行は削除せず、完了後も使われない範囲に絞って書き直す。
    - 完了後も、`MsfInitDataKind::TrackProperty` はどちらの crate からも使われず、loc の track の initRef は moq-pub が載せるが moq-sub は読まないので、表の収録基準に当たり続けるためである (0467 は cmaf の initRef の参照先を inline に限り、0471 / 0472 も cmaf の track では inline だけを使う)。
    - 機能: `track-property` 型の initDataList entry と、loc の track の `initRef` の読み取り
    - API: `MsfInitDataKind::TrackProperty`、`MsfTrack::init_ref` (loc の track の読み取り)
    - 仕様: MSF §5.1.7 / §5.2.14 / §12.2 (現在の列のまま)
    - 影響: moq-pub は loc の track に `object-property` 型の entry を指す initRef を載せる (5.14) が、moq-sub は loc の track では読まず、in-band の Video Config / Audio Config を使う。cmaf と locmaf の track では moq-pub / moq-sub とも inline entry の init segment を使う。`track-property` 型はどちらの crate も使わない
  - 0471 / 0472 の完了で事実と食い違う記述 (現状に挙げた 5.12 / 5.14 / 6.5) を、完了後の挙動に合わせて直す。
    - 5.12: 「`crates/moq-pub/src/catalog.rs` が設定する」という記述を、実装の実体である `src/msf/catalog_builder.rs` が設定する文に直す。設定するフィールドの列は、0471 / 0472 の完了時点の `build_catalog` に合わせて `packagingMetadata` / `initRef` / `contentProtectionRefIDs` と root の `contentProtections` を加える。
    - 5.14: `object-property` 型の entry と initRef を載せる track を loc の track に限る。locmaf と cmaf の track は Object に LOC property を付けず、object-property の initRef も載せない。
    - 6.5: `packaging` を見るようになったことを書き、`loc` / `locmaf` / `cmaf` 以外の track を選ばないことと、`isLive` を判定しないことを残す。
  - 6.13 の cmaf の部分は本 issue が担当する。0483 は loc / locmaf までを更新済みであり、0472 の完了後に cmaf の録画も locmaf と同じくこの制限の対象外になることを 6.13 に追記する。
  - 第 3 節の表に、完了後も `crates/` から呼ばれない CMSF の公開 API (現状に挙げた SAP starting type のフィールド、SAP Type timeline) の行を加える。第 3 節の収録基準 (`crates/` から呼ばれていない公開 API) に当たるためである。仕様の列は CMSF-01 の節番号 (§3.5.2 / §3.6) で書く。
  - 0473 (prft による壁時計の同期) の有無に関わる cmaf の時刻の制約は、第 6 節に書かない (実装判断)。記述が 0473 の完了の有無で変わり、0473 が後から完了したときに誰が消すかの引き継ぎが要るので、0474 の中で閉じないためである。
  - 本 issue で書き直す箇所 (表の initDataList の行、新しく加える行、5.12 / 5.14 / 6.5 / 6.13 の節) の中にある節番号は、すべて MSF-02 / CMSF-01 の番号にする。
- `docs/msf.md` の冒頭の対応仕様の文に、`draft-ietf-moq-cmsf-01` (CMSF の節) と `draft-einarsson-moq-locmaf-02` (LOCMAF の節。0482 が追加済み) を加える。
- `docs/msf.md` の「ライブラリが提供する構築と選択」の節の `msf::selection` の説明を、0472 の完了後の `select_track` (`loc` / `locmaf` / `cmaf` を含む述語、保護された `cmaf` の除外) に合わせる。

## 完了条件

- `README.md` の対応仕様に、設計方針の表記で CMSF draft-01 の行があり、MSF と LOCMAF の間にあること。
- `skills/shiguredo-moqt/SKILL.md`:
  - description、特徴の対応仕様、モジュール構成の表の `msf` 行、準拠仕様の節の 4 か所に CMSF の記載があること。特徴の対応仕様には CMSF `draft-01` が付き、準拠仕様には `draft-ietf-moq-cmsf-01` とその URL があること。description と `msf` 行は「CMSF」とだけ書けばよく、description には LOCMAF も残っていること。
  - 準拠仕様の節の MSF の行が、draft-ietf-moq-msf-02 とその URL になっていること。
  - 0467〜0470 で `src/` に追加・削除・変更された pub 項目 (シグネチャとフィールドの型の変更を含む) が、すべて記載されていること。`MsfCloneTrack` のフィールド、0469 の相互変換、`MsfTrack::stream_mapping` を含む。確かめ方は、`src/` の差分の pub 項目と、SKILL.md の記載を突き合わせることである。
  - `select_track` の説明が、0472 の完了後の述語 (`loc` / `locmaf` / `cmaf` を選び、`contentProtectionRefIDs` を持つ `cmaf` の track を除外する) に合っていること。
  - `build_catalog_json` の例が 5 引数 (`content_protections: &[CmsfContentProtection]` を含む) になっていること。
  - CLI の記載を加えていないこと。
- `crates/README.md`、crate doc、モジュール doc の準拠の文に、`draft-ietf-moq-cmsf-01` があること。crate doc の文が設計方針の完成形になっていること。CMSF の型を `msf` モジュールの外に置いた場合は、SKILL.md のモジュール構成の表にそのモジュールの行があり、`src/lib.rs` のそのモジュールの doc に `draft-ietf-moq-cmsf-01` があること。
- `docs/missing-features.md`:
  - 対象仕様に CMSF があり、LOCMAF がないこと (0482 の方針を維持する)。
  - 「`initDataList` の `inline` / `track-property` 型、`initRef` の読み取り」の行が、`track-property` 型の entry と loc の track の initRef の読み取りに絞られ、仕様の列が MSF §5.1.7 / §5.2.14 / §12.2 であり、moq-pub が loc の track に `object-property` の initRef を載せることと、cmaf の track で inline entry を使うことの両方と食い違っていないこと。
  - 5.12 / 5.14 / 6.5 が、0471 / 0472 の完了後の挙動と食い違っていないこと。5.12 の実装の所在が `src/msf/catalog_builder.rs` になっていること。6.13 が、loc / locmaf に加えて cmaf の録画も制限の対象外であることを書いていること。
  - 第 3 節に、完了後も `crates/` から呼ばれない CMSF の公開 API (SAP starting type のフィールド、SAP Type timeline) の行があること。
  - 本 issue で書き直した箇所の中の節番号が、すべて MSF-02 / CMSF-01 の番号であること。
- `docs/msf.md` の冒頭の対応仕様の文に、`draft-ietf-moq-cmsf-01` と `draft-einarsson-moq-locmaf-02` があること。
- `docs/msf.md` の「ライブラリが提供する構築と選択」の節で、`msf::selection` が `loc` / `locmaf` / `cmaf` を扱い、保護された `cmaf` の track を選ばないことを書いていること。
- 変更した Markdown と Rust のファイルに `prek run --files <変更ファイル>` を実行し、markdownlint-cli2 / trailing-whitespace / end-of-file-fixer が通ること。
- `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

CMSF draft-01 を、利用者向けの入口になる文書と、対応仕様を名乗る crate doc / モジュール doc に載せた。

- `README.md` の対応仕様に CMSF draft-01 の行を、MSF と LOCMAF の間に追加した。
- `skills/shiguredo-moqt/SKILL.md` の description、特徴の対応仕様、モジュール構成の `msf` 行、準拠仕様の 4 か所に CMSF を加えた。準拠仕様の MSF の行を draft-02 とその URL に直した。
  - 0467〜0470 で `src/` に追加された pub 項目を、実際のコミットの差分から拾って記載した。

    `MsfPackaging::Cmaf`、`max_grp_sap_starting_type` / `max_obj_sap_starting_type`、`MsfTrack::stream_mapping` (`Result<Option<StreamMapping>, MessageError>`) と `StreamMapping` である。

    `CmsfSapTypeRecord` と `CMSF_SAP_TYPE_EVENT_TYPE`、`MsfEventTimeline` との相互変換、`CmsfContentProtection` / `CmsfDrmSystem` / `CmsfDrmUrl` / `CmsfScheme`、`MsfCatalog::content_protections`、`content_protection_ref_ids`、`MsfCloneTrack` のフィールドも含む。
  - 0467〜0470 の範囲外で食い違っていた `build_catalog_json` の 5 引数と、0472 後の `select_track` の述語も現行に合わせた。
- `crates/README.md`、crate doc 4 ファイル、`src/msf.rs` / `src/lib.rs` のモジュール doc の準拠の文に `draft-ietf-moq-cmsf-01` を加えた。crate doc は「draft-ietf-moq-transport-23、draft-ietf-moq-loc-05、draft-ietf-moq-msf-02、draft-ietf-moq-cmsf-01 に準拠し、draft-einarsson-moq-locmaf-02 の LOCMAF packaging にも準拠する。」に揃えた。
- `docs/msf.md` の冒頭の対応仕様の文に CMSF と LOCMAF を加え、「ライブラリが提供する構築と選択」の `msf::selection` を `loc` / `locmaf` / `cmaf` と保護された `cmaf` の除外に合わせた。
- `docs/missing-features.md` の対象仕様に CMSF を加え (LOCMAF は 0482 の方針どおり加えない)、initDataList の行を `track-property` 型の entry と loc の track の initRef の読み取りに絞り、5.12 / 5.14 / 6.5 を完了後の挙動に直し、6.13 に cmaf の録画も制限の対象外であることを追記した。第 3 節に、`crates/` から呼ばれない CMSF の公開 API (SAP starting type のフィールド、SAP Type timeline) の行を加えた。
- 変更したファイルに `prek run --files` を実行し、markdownlint-cli2 / trailing-whitespace / end-of-file-fixer と cargo clippy / fmt が通ることを確認した。
