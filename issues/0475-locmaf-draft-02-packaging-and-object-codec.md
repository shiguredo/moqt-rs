# LOCMAF draft-02 の packaging と Object codec を実装する

- Created: 2026-12-02
- Completed: {YYYY-MM-DD}
- Branch: feature/add-locmaf
- Polished: {YYYY-MM-DD}

## 目的

`refs/moq/draft-einarsson-moq-locmaf-02.txt` (LOCMAF-02) は、低遅延 CMAF の chunk を MOQT Object の payload として運ぶ packaging を定める。LOCMAF-02 は 2026-12-01 に投稿された新しい draft であり、CMSF カタログの packaging 値 `locmaf` と `packagingMetadata` の `version` で通知する (§5)。
Intended status は Informational の individual draft であり、MOQ WG の採択 draft ではない。

現行実装は `"locmaf"` を未知の packaging として拒否し、LOCMAF Object の codec も持たない。そのため、LOCMAF の publisher が出すカタログを decode できず、LOCMAF の track を購読できない。

LOCMAF 対応は、CMSF 対応 (0467〜0474) と同じく複数の issue に分ける。本 issue は、ライブラリが LOCMAF のカタログと Object を扱えるようにするところまでを担当する。

| issue | 内容 |
| --- | --- |
| 0475 (本 issue) | カタログの `locmaf` packaging と LOCMAF Object codec |
| 後続 | moq-pub の LOCMAF 配信 |
| 後続 | moq-sub の LOCMAF 購読 |
| 後続 | README / SKILL.md / docs の LOCMAF 対応 |

本 issue の codec は、CMAF Header (ftyp / moov) の解析を呼び出し側に委ねる。コアの `shiguredo_moqt` は ISO BMFF に依存しておらず、`shiguredo_mp4` に依存するのは `crates/moq-pub` / `crates/moq-sub` だけである。CMAF Header から取り出す track_ID / trex / tenc / hdlr / elst は、呼び出し側が構築する型で受け取る。

## 仕様の要点

### カタログ (§5, §6)

- packaging 値は `"locmaf"` である (§5 Table 1)。CMSF カタログ専用であり、素の MSF カタログでは使わない。
- `packagingMetadata` に `version` キーが必須である (§5)。LOCMAF-02 が定める version は `0.4` であり、`"packagingMetadata": "version=0.4"` となる。
- 受信側は、未対応の version、または `version` キーを持たない LOCMAF track を購読してはならない (MUST NOT)。同じ source を別の packaging でも提供している場合、そちらを選んでもよい (MAY)。
- `initRef` は全 role で必須である (§5)。参照先の `initDataList` entry の type は問わない。`inline` が一般的だが、MSF / CMSF が定義する任意の type を使える (§5, §6)。
- LOCMAF は `streamMapping` を定義しない (§5)。LOCMAF track は 1 group の Object を単一の subgroup に載せる (§3)。
- DRM は CMSF の `contentProtections` / `contentProtectionRefIDs` で通知する (§5)。LOCMAF はカタログフィールドを追加しない。
- CMAF Header (ftyp + moov) は cmaf と同じく `initRef` 経由で運ぶ (§6)。moov は単一の trak を持たなければならない (§4.1, §6)。

### Group / Object の対応 (§3)

- 1 MOQT group = 1 CMAF segment、1 MOQT Object = 1 CMAF chunk である。
- 1 group の全 Object を単一の subgroup に載せなければならない (MUST)。Datagram Delivery Mode は使ってはならない (MUST NOT)。
- group の最初の moof を持つ Object は full header でなければならない (MUST)。先頭に置けるのは rawBoxes Object だけである。
- group 内の Object 欠落 (Object ID の飛び、subgroup stream の reset) を検出したら、以降の delta を適用してはならない (MUST NOT)。次の full chunk、次の rawBoxes Object、または次の group から再開する。

### Object の構造 (§7)

moof を持つ Object は、要素の並びと mdat の生 payload からなる。

```text
[ genBox ]*       moof より前の box (再構成順)
locmafHeader      ちょうど 1 個。full または delta の moof header
mdat raw payload  Object 長から上の要素を引いた残り
```

もう 1 つの形は、payload 全体が単一の rawBoxes 要素になる形である (§7.1, §9)。

- element_type は 1 = genBox、2 = locmafFullHeader、3 = locmafDeltaHeader、4 = rawBoxes である (§7.1 Table 2)。
- moof を持つ Object には header 要素がちょうど 1 個あり、mdat の直前の最後の要素でなければならない (§7.1)。header の後に genBox が続く Object は malformed である。
- 先頭の element_type が 4 なら rawBoxes であり、それ以外の位置の 4 は malformed である (§7.1, §9.2)。
- 未知の先頭 element_type は malformed として拒否する (§7.1)。要素は自己区切りではないため、読み飛ばしてはならない。
- full と delta の区別は header の element_type だけで行う (§7.1)。Object の位置から推測してはならない。

### header と property block (§7.2〜§7.4, §10)

- header 要素は `element_type | properties_length | property block` である (§7.2)。`properties_length` の後ろから Object の末尾までが mdat である。
- property block は `(field_id, value)` の並びである (§7.3)。field_id は vi64 で、値の符号化は field_id の偶奇で決まる。
  - 偶数 ID: スカラー。full では絶対値の vi64、delta では差分の zigzag vi64。
  - 奇数 ID: 長さ付きバイト列 (`field_id | byte_length | bytes`)。vi64 の list は各要素を連結する。
- zigzag vi64 は §7.4 の写像で符号付き値を符号なし vi64 にする。
- 同じ field ID が 1 つの property block に 2 回現れてはならない (§7.3)。受信側は拒否する (MUST)。
- 未知の field ID は偶奇の規則で値を読み飛ばし、無視しなければならない (§7.3)。
- `tfdtBaseMediaDecodeTime` (10) と `mfhdSequenceNumber` (18) は full header だけに、`mfhdSequenceNumberStep` (20) と `deltaDeletedLocmafIDs` (27) は delta header だけに現れる (§7.3)。違反する header は拒否する。
- field ID と意味は §10 Table 3 のとおりである。sample flags は 32 bit の全体を運ぶ (§10.2)。`trunSampleCount` (14) が各 list の長さを決め、`trunSampleSizes` (1) だけは `trunSampleCount - 1` 個である (§10.3)。CENC のフィールドは header の中にあり、genBox ではない (§10.4)。

### full / delta (§11, §12)

- full header は絶対値を運ぶ。§11.1 の emission rule に従い、effective 値から必要最小限の field を出す。
- sample size は §11.2 の規則で mdat の長さから導出する。`trunSampleSizes` は `n - 1` 個で、最後の 1 個は mdat 長から求める。矛盾する chunk は拒否する。
- delta header は、同じ group の直前の LOCMAF chunk が持つ「表現された field」との差分を運ぶ (§12.1)。effective 値との差分ではない。§12 冒頭の「most recently received full chunk」は、mid-group の full header で re-anchor される逐次 state と読む (§12.1, §15.9)。
- delta の値は、スカラーは zigzag の差分、list は要素ごとの zigzag の差分、raw bytes は上書きである (§12.1)。
- list の長さは effective な `trunSampleCount` で決まる (§12.1.1)。長くなった部分は絶対値、短くなった部分は切り捨てである。
- `tfdtBaseMediaDecodeTime` は delta では前の chunk の effective な sample duration の合計から導出する (§12.2)。ずれが生じる場合は encoder が full header を出す。
- `mfhdSequenceNumber` は delta では前の chunk の値と step から `(previous + step) mod 2^32` で導出する (§12.3)。step は delta header の field 20 で更新し、`-2^31`〜`2^31 - 1` の範囲を外れたら拒否する。
- `deltaDeletedLocmafIDs` (27) は、前の chunk にあって現在の chunk にない field を消す (§12.4)。削除を差分より先に適用する。
- `properties_length == 0` の空 delta は有効である (§12.5)。
- rawBoxes Object は in-group の delta state を reset する (§9.3)。直後の moof を持つ Object は full header でなければならない。
- 参照する full chunk がない delta header は拒否する。

### CENC (§13, §15.8)

- `senc` の per-sample IV と subsample map は header field 9 / 11 / 13 / 15 / 16 で運ぶ (§13.2)。
- `saiz` / `saio` は運ばず、受信側が再構成する (§13.2, §15.8)。
- `tenc` は CMAF Header の中にそのまま入る (§13.2)。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment `pssh`、`subs` は対象外である (§4.1, §13.2)。これらが必要な source は素の CMAF packaging を使う。
- 保護されていない track が CENC の field を持つ chunk は拒否する (§10.4)。
- `aux_size` が 255 を超える chunk は拒否する (§15.8)。

### 正規化再構成 (§15)

- 同じ effective 値、genBox 列、mdat payload、CMAF Header からは、byte 単位で同一の CMAF chunk を再構成できなければならない (§15)。これが conformance の基準になる。
- 再構成順は genBox* → moof → mdat である (§15.2)。moof の中は mfhd → traf、traf の中は tfhd → tfdt → trun → saiz → saio → senc である (§15.2)。
- tfhd は default-base-is-moof を立て、base-data-offset-present を立てない (§15.4)。trun の version は track の hdlr と elst の有無で決まる (§15.6)。
- sample size の配置は §15.6.1 のとおりである。`data_offset` は moof の大きさ + 8 である (§15.7)。
- `saio` の offset は moof 内の senc の位置から求める (§15.8)。
- mdat のヘッダは `uint32be(8 + len(P)) | 'mdat'` である (§15.7)。32 bit に収まらない payload は拒否する。
- rawBoxes Object の正規形は、運ばれた box の bytes そのものである (§9.4, §15)。
- 汎用 ISO BMFF serializer の出力に依存せず、正規化 pass で各 box を組み立てる (§15.10)。
- 受信側は、再構成した box を media pipeline に渡す前に、list 長、CENC の幅と合計、sample size、sequence number などの bounds と well-formedness を検証する (§18)。

### event-only track (§14)

- sample を持たない track は `trunSampleCount = 0`、空の mdat payload で表現できる (§14)。再構成時の mdat は 8 バイトのヘッダだけになる。
- emsg は genBox として header の前に運ぶ (§14)。

## 現状

- `src/msf.rs` の `MsfPackaging` は `Loc` / `MediaTimeline` / `EventTimeline` / `MoqLog` / `MoqMetrics` / `Catalog` / `Cmaf` しか持たない。`MsfPackaging::from_packaging_str` は `"locmaf"` を `unknown packaging value 'locmaf'` の `MessageError::InvalidCatalog` で拒否し、`as_str` も `"locmaf"` を出力できない。
- `src/msf.rs` の `validate_init_refs` は、`cmaf` の track についてだけ initRef の存在・解決・`inline` を検証する。`locmaf` の規則はない。
- `src/msf.rs` の `MsfTrack::packaging_metadata_value` は `packagingMetadata` の任意の key を返す。`version` を解釈する accessor はない。
- `src/msf.rs` の `MsfTrack::stream_mapping` は `streamMapping` を packaging によらず解釈する。0468 で loc に限る変更が進行中である。LOCMAF は `streamMapping` を定義しない (§5)。
- `src/loc.rs` は LOC-05 §2.3 の LOC Properties の codec である。LOCMAF の field ID は LOC Properties ではなく、LOCMAF-02 が独自に定める namespace である (§7.3, §10)。偶奇の framing の考え方だけを共有し、ID と意味は共有しない。
- コアの `shiguredo_moqt` は Sans I/O かつ no_std であり、ISO BMFF に依存していない。`shiguredo_mp4` に依存するのは `crates/moq-pub` / `crates/moq-sub` だけである。
- `msf::selection::is_loc_packaging` は `MsfPackaging::Loc` だけを真にする。`locmaf` を選べるようにする変更は購読側の後続 issue で扱う。
- `src/locmaf.rs` は存在せず、`tests/` / `pbt/` にも LOCMAF のテストはない。リポジトリ全体で `locmaf` は `refs/` 以外に現れない。
- 0470 (CMSF の Content Protection) は未完了である。LOCMAF は CMSF の `contentProtections` / `contentProtectionRefIDs` を参照するが、LOCMAF 自身はカタログフィールドを追加しない。本 issue は 0470 に依存しない。

## 設計方針

### カタログ (`src/msf.rs`)

- `MsfPackaging::Locmaf` を追加し、`as_str` / `from_packaging_str` の両方向で `"locmaf"` を扱う。doc コメントに LOCMAF-02 §5 Table 1 を引き、CMSF カタログ専用であることを書く。
- `validate_init_refs` に `locmaf` の規則を追加する。
  - `initRef` がなければ `InvalidCatalog` にする (§5: 全 role で必須)。
  - `initRef` が `initDataList` のどの id にも一致しなければ `InvalidCatalog` にする。
  - 参照先の `MsfInitDataKind` は問わない (§5, §6)。cmaf の `inline` 必須 (CMSF-01 §3.1) を locmaf に適用しない。
  - 検証対象は `tracks` と `publishTracks` の両方とし、delta 適用後にも同じ検証をかける (`MsfCatalog::apply_delta` / `validate_after_delta` の既存経路)。
- `version` の扱い:
  - `src/locmaf.rs` に `LOCMAF_VERSION` (`"0.4"`) を定義する。
  - `MsfTrack::locmaf_version()` を追加する。packaging が `Locmaf` のときは `packaging_metadata_value("version")` の値を返し、それ以外は `None` を返す。
  - decode では `version` の有無・値でカタログを拒否しない。未対応 version / version なしは「購読しない」規則 (§5) であり、カタログ自体の malformed ではない。同じカタログの別 packaging の track を選べる余地を残すためである。
  - encode では、完全カタログと delta の add について、`locmaf` の track に `version` キーがなければ `InvalidCatalog` にする (§5 の track に対する MUST)。値は検査しない。将来の version をそのまま転送できるようにするためである。
  - clone / update の断片は `packagingMetadata` を親から継承し得るため、断片単体では `version` の存在を検査しない。
  - `validate_full_track` は decode と encode で共有されている。version の存在検査は `validate_full_track` ではなく、encode 専用の経路 (`validate_full_catalog_for_encode` / `validate_delta_for_encode`) に置く。
- `streamMapping` の扱いは変えない。LOCMAF は `streamMapping` を定義しないため、LOCMAF の track では解釈しない (0468 の完了後は loc 以外で解釈されない)。
- CMSF カタログ専用であることは、カタログの `version` (`"draft-02"`) からは判定できない。検証しないことを doc コメントに明記する。

### Object codec (`src/locmaf.rs`)

- `src/locmaf.rs` を新設する。Sans I/O、no_std、ISO BMFF 非依存とする。CMAF Header の解析は行わない。
- 公開する型と定数の案:
  - `LOCMAF_VERSION`
  - `ELEMENT_TYPE_GEN_BOX` / `ELEMENT_TYPE_FULL_HEADER` / `ELEMENT_TYPE_DELTA_HEADER` / `ELEMENT_TYPE_RAW_BOXES`
  - `LocmafError` (このモジュール専用のエラー。セッション終了コードには写像しない)
  - `LocmafObject` (要素列と mdat payload。decode / encode)
  - `LocmafGroupState` (in-group の参照状態。full / delta の適用、rawBoxes と full による reset)
  - `LocmafChunk` (effective 値。sample ごとの size / duration / flags / composition time offset、CENC の IV と subsample map、BMDT、sequence number)
  - `LocmafTrackDefaults` (CMAF Header から呼び出し側が構築する値。track_ID、timescale、hdlr、elst の有無、trex の既定値、tenc の既定値)
  - `LocmafChunk::reconstruct(&LocmafTrackDefaults) -> Result<Vec<u8>, LocmafError>`
- decode:
  - element_type のループで genBox / header / rawBoxes を解析する (§7.1)。
  - property block は偶奇の framing で読み、未知 ID は読み飛ばす (§7.3)。
  - 同じ field ID の重複、header の位置違反、rawBoxes の位置違反、未知の先頭 element_type を拒否する。
  - full / delta の header kind ごとの field 制約 (§7.3, §10.1) を検証する。
  - `properties_length` / `box_size` / sample count / list 長は、残りの payload 長と checked arithmetic で検証する。payload 長から導けない巨大な確保をしない。
  - genBox の box_size、rawBoxes の box size の合計、CENC の BytesOfClearData / BytesOfProtectedData の幅と合計、saiz の 8 bit 制限など、§18 の bounds と well-formedness を検証する。
- delta state:
  - 参照状態は「表現された field」であり、effective 値ではない (§12.1)。
  - 削除 (`deltaDeletedLocmafIDs`) を差分より先に適用する (§12.4)。
  - full header と rawBoxes Object で参照状態を reset する (§7.1, §9.3)。
  - 参照状態がない delta header を拒否する。
  - BMDT の導出 (§12.2)、sequence number の導出と step の範囲 (§12.3)、list 長の増減 (§12.1.1) を実装する。
  - Object の欠落検出は session / application の責務とする。codec は渡された Object を順に適用するだけにし、欠落時の reset は呼び出し側が行う。
- sample size の導出:
  - §11.2 の分岐 (list / tfhd default / n == 1 / trex default / P == 0 / malformed) を実装する。
  - `sum(listed) > P`、`n * size != P`、`n == 0` かつ `P != 0` を拒否する。
- full / delta の encode:
  - §11.1 の emission rule と §12 の差分規則を実装する。
  - §15.9 の canonical encoding (必要最小限の field、昇順の ID、最短の vi64、削除 marker、step の扱い) を満たす。
  - group 先頭・rawBoxes の後・timeline の不連続で full header を選ぶ判断は、呼び出し側が指定できる API にする。
- 正規化再構成:
  - §15.2〜§15.8 の box 順、flag、version、sample size の配置、`saio` の offset、`mdat` のヘッダを実装する。
  - `trun` の version は `LocmafTrackDefaults` の hdlr と elst の有無で決める (§15.6)。
  - CENC は `senc` / `saiz` / `saio` を再構成する (§15.8)。保護されていない track の CENC field は拒否する (§10.4)。
  - rawBoxes Object は bytes をそのまま返す (§9.4)。
  - event-only track の `trunSampleCount = 0` と空 mdat を扱う (§14)。
- frame interface 用に、`LocmafChunk` から sample ごとの byte range / duration / flags / composition time offset / CENC 情報を取り出せる accessor を用意する (§16)。実際の frame 分割と decoder への供給は購読側の後続 issue で行う。
- コメントと doc コメントは日本語で書く。節番号を添える。

### テスト

- `tests/test_locmaf.rs` と `tests/test_locmaf/` を追加する。
  - element の並び、genBox、rawBoxes、header の位置、未知 element_type、未知 field ID の読み飛ばし、重複 field ID、偶奇の framing、zigzag。
  - full / delta の適用、reset、削除、BMDT と sequence number の導出、list 長の増減、空 delta、sample size の導出。
  - 正規化再構成の golden bytes (手で組み立てた moof / mdat / genBox)。
  - CENC の `senc` / `saiz` / `saio`。
  - event-only track。
  - 不正入力 (長さ超過、field の制約違反、参照なし delta、sample size の矛盾、32 bit 超過)。
- `tests/test_msf/locmaf_packaging.rs` を追加し、`tests/test_msf.rs` から `#[path = ...] mod` で読み込む。
  - `"locmaf"` の decode / encode 往復。
  - `initRef` の欠如・未解決・`inline` 以外 (受理されること)。
  - `version` の accessor、decode が version なしを拒否しないこと、encode が version なしを拒否すること。
  - delta の add / clone / update で `initRef` の検証が適用後のカタログにかかること。
- `pbt/tests/prop_locmaf.rs` を追加する。
  - 生成した有効な Object の decode / encode 往復。
  - decode した chunk の正規化再構成が同じ入力から安定すること。
  - `pbt/tests/prop_msf.rs` の packaging 生成器に `locmaf` を加え、`initRef` と `version` を満たす track を生成する。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 範囲外

- moq-pub の LOCMAF 配信と、moq-sub の LOCMAF 購読 (後続 issue)。
- `msf::selection` で `locmaf` を選ぶ変更 (後続 issue)。
- CMAF Header (ftyp / moov) の解析。呼び出し側が `LocmafTrackDefaults` を構築する。
- CMSF の `contentProtections` / `contentProtectionRefIDs` (0470 の範囲)。
- README / SKILL.md / docs の LOCMAF 対応 (後続 issue)。
- LOCMAF の version 交渉と、未対応 version を購読しない判定 (購読側の後続 issue)。
- Subgroup の順序、Datagram の禁止、Object 欠落の検出 (session / application の責務)。

## 完了条件

- `MsfPackaging::Locmaf` があり、`"locmaf"` を decode / encode の両方向で扱えること。
- `locmaf` の track は `initRef` が必須で、`tracks` / `publishTracks` / delta 適用後のいずれでも、欠如・未解決が `InvalidCatalog` になること。
- `locmaf` の track の `initRef` が `inline` 以外の `initDataList` entry を指しても受理されること。
- `MsfTrack::locmaf_version()` が `version` の値を返し、`version` がなければ `None` を返すこと。
- `version` を持たない `locmaf` の track が、decode では受理され、完全カタログ / delta の add の encode では `InvalidCatalog` になること。
- `LocmafObject::decode` が §7 の要素列を解析し、header の位置違反、rawBoxes の位置違反、未知の先頭 element_type、重複 field ID、header kind の制約違反を拒否すること。
- 未知の field ID が偶奇の framing で読み飛ばされること。
- `LocmafGroupState` が full / delta / 削除を適用し、rawBoxes と full で reset し、参照なし delta を拒否すること。
- §11.2 の sample size 導出と、§12.2 / §12.3 の BMDT / sequence number の導出が実装されていること。
- `LocmafChunk::reconstruct` が §15 の正規化再構成を行い、golden bytes と一致すること。CENC と event-only track を含むこと。
- §18 の bounds と well-formedness の検証 (genBox / rawBoxes の size、CENC の幅と合計、saiz の 8 bit 制限、mdat 長、sequence number と step の範囲) が実装されていること。
- full / delta の encode が §11.1 と §15.9 の canonical encoding を満たすこと。
- 上記を `tests/test_locmaf/` / `tests/test_msf/locmaf_packaging.rs` / `pbt/tests/prop_locmaf.rs` で固定していること。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。
