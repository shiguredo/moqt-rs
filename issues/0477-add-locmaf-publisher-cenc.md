# moq-pub の LOCMAF で CENC の Content Protection を扱う

- Created: 2026-12-02
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

0476 で moq-pub は平文の CMAF chunk を LOCMAF で配信できるようになる。しかし LOCMAF-02 §13 は、CENC で保護された CMAF chunk の per-sample 情報 (IV と subsample map) を locmafHeader の field で運び、tenc の既定値と保護スキームを CMAF Header に残すことを定めている。
保護された chunk を平文の経路に流すと、`LocmafGroupState::encode_full` が `LocmafError::CencOnUnprotectedTrack` を返すか、CENC 情報を落としたまま配信してしまう。

本 issue では、保護された CMAF chunk を LOCMAF で配信できるようにする。復号は範囲外であり、暗号化された payload をそのまま運ぶ。

前提は 0476 (LOCMAF 配信) と 0470 (カタログの Content Protection) である。どちらも open で、本 issue は 0470 → 0476 → 0477 の順に実装する。0470 は `contentProtections` / `contentProtectionRefIDs` を cmaf と locmaf の共通 scope として設計済みである。0476 は保護された sample entry を英語のエラーで拒否するので、本 issue でその拒否を外し、保護された track の経路を足す。

本 issue が扱うのは 0476 と同じく映像 track (`Encv`、handler `vide`) だけである。音声 (`Enca`) は 0476 が音声を配信しないため、後続 issue に分ける。

## 現状

- 0476 の `--input-cmaf` は平文の CMAF だけを扱い、`LocmafChunk::cenc` を常に `None` にし、`LocmafTrackDefaults::tenc` を常に `None` にする。保護された sample entry (`Encv` / `Enca`) は前提検査で拒否する。
- `shiguredo_mp4` 2026.6.0-canary.3 には次の型がある。
  - `boxes_cenc` の `SencBox` / `SaizBox` / `SaioBox` / `TencBox` / `SinfBox` / `SchmBox` / `PsshBox` と `Subsample`。`SampleEncryptionInfo` は `boxes_cenc` で定義され、`boxes` からも再エクスポートされる。
  - `boxes::SampleEncryptionInfo` は `iv: Vec<u8>` / `subsamples: Vec<Subsample>` / `kid: Option<[u8; 16]>` / `constant_iv: Option<Vec<u8>>` を持つ。`iv` は constant IV を使う sample では空になる。`kid` / `constant_iv` の `Some` は「実効値が tenc の既定値と異なる」ことを表し、同じ値は `None` に正規化される。
  - `demux::Sample::encryption_info: Option<SampleEncryptionInfo>`。`Fmp4SegmentDemuxer` は `senc` / `saiz` / `saio` から復元して詰める。`senc` の IV サイズは tenc から決まるため、init segment に `tenc` がない track では常に `None` になる。保護された track でも、per-sample 補助情報がない chunk では `Some` で全フィールドが空になる。
  - `TencBox` は `default_is_protected: u8` / `default_per_sample_iv_size: u8` / `default_kid: [u8; 16]` / `default_constant_iv: Option<Vec<u8>>` を持つ。
    - `default_crypt_byte_block` / `default_skip_byte_block` は `Option<Uint<u8, 4>>` で、version 1 のときだけ存在する。
    - `default_constant_iv` は `default_is_protected == 1 && default_per_sample_iv_size == 0` のときだけ存在する。
  - `SinfBox` は `frma_box` / `schm_box` / `schi_box` を持ち、`schi_box.tenc_box` に `TencBox` が入る。保護された sample entry は `Encv` / `Enca` である。
  - `Fmp4SegmentMuxer` は `Sample::encryption_info` から `senc` / `saiz` / `saio` を書く。`tenc` は `encryption_info` ではなく、渡した `Encv` の sample entry の `sinf` から init segment に書く。init segment の `pssh` は `SegmentMuxerOptions::pssh_boxes` で指定する。
- `src/locmaf.rs` の `LocmafChunk` は `cenc: Option<LocmafCenc>` を持つ。
  - `LocmafCenc` は `per_sample_iv_size: u8` / `initialization_vectors: Vec<u8>` / `subsample_map: Option<LocmafSubsampleMap>` を持つ。
  - `LocmafSubsampleMap` は `counts: Vec<u16>` / `bytes_of_clear_data: Vec<u16>` / `bytes_of_protected_data: Vec<u32>` を持つ。
  - `LocmafTencDefaults` は `default_is_protected: bool` / `default_per_sample_iv_size: u8` / `default_constant_iv: Vec<u8>` / `default_kid: [u8; 16]` / `scheme_type: [u8; 4]` / `default_crypt_byte_block: u8` / `default_skip_byte_block: u8` を持ち、`LocmafTrackDefaults::tenc` に入る。
- `src/locmaf.rs` の `validate_chunk` は、保護されていない track の CENC field を `CencOnUnprotectedTrack` で拒否し、保護された track で per-sample IV が必要なのに `cenc` が `None` の chunk を `InvalidCenc` で拒否する。
  - `cenc = Some { per_sample_iv_size: 0, subsample_map: None }` は、tenc の既定 IV サイズが 0 のとき冗長な上書きとして `InvalidCenc` になる。
  - per_sample_iv_size と IV の長さ、subsample map の要素数と合計も検証する。
- 0470 の `MsfCatalog` / `MsfTrack` の `contentProtections` / `contentProtectionRefIDs` は cmaf と locmaf を 1 つの scope として扱う。0470 は未実装であり、`src/msf.rs` に該当する型はまだない。0476 の `build_catalog` はどちらも載せていない。

## 仕様の要点

### 保護スキーム (§13.1)

- LOCMAF は scheme-agnostic である。保護スキームは `tenc.default_isProtected = 1` と、`schm` の `scheme_type` で示す。どちらも CMAF Header に置く。
- per-sample IV を使う scheme (cenc / cbc1 / cens) は、IV を `sencInitializationVector` (ID 9) で毎 chunk 運ぶ。LOCMAF は IV の導出や予測の規則を持たない。
- cbcs (AES-128-CBC のパターン暗号化) は、constant IV と pattern (`default_crypt_byte_block` / `default_skip_byte_block`) を CMAF Header に置く。`senc` に per-sample IV は現れず、`per_sample_IV_size` は 0、ID 9 は空、ID 16 は 0 か省略である。再構成した `senc` は subsample map があるときだけ flags = 0x000002 を立てる。

### Box の扱い (§13.2)

- `senc` の per-sample IV と subsample map は、locmafHeader の field 9 / 11 / 13 / 15 / 16 で運ぶ。実際に出す field は §11.1 の emission rule に従う (既定値と同じ field は出さない)。
- `saiz` / `saio` は運ばず、受信側が再構成する。publisher も wire に載せない。
- `tenc` は CMAF Header にそのまま入る。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment の `pssh`、`subs` は対象外である。これらが必要な source は素の CMAF packaging を使う (MUST)。

### 再構成の固定 (§15.8)

- `senc` は version 0、flags は subsample map があるときだけ 0x000002 である。
- `saiz` は version 0 / flags 0 で、`aux_info_type` と `aux_info_type_parameter` を省略する。`aux_size[i]` は per_sample_iv_size (subsample ありなら + 2 + 6 × subsample_count[i]) である。255 を超える chunk は受信側が拒否する。
- `saio` は version 0 / flags 0 / entry_count 1 で、offset は moof 内の `senc` の位置 + 16 である。
- 保護された chunk で per-sample 補助情報がない場合 (cbcs の full-sample 暗号化 + constant IV など) は、3 つの box を出さない。

### カタログ (§4, CMSF-01)

- root の `contentProtections` は配列で、各要素は単一の DRM システムを表す。1 つの track が複数の DRM システムを持つ場合、システムごとに要素を作り、track の `contentProtectionRefIDs` からすべてを参照する (CMSF-01 §5.2 の例)。
- 各要素は `refID` / `defaultKID` / `scheme` / `drmSystem` を持ち、`drmSystem` は `systemID` と任意の `pssh` を持つ。
- `pssh` は Base64 の PSSH box で、Optional (Widevine / PlayReady では SHOULD) である。

## 設計方針

### 対象とする入力

- 0476 と同じく、moov の trak が 1 つで handler が `vide` の入力だけを扱う。保護された sample entry は `Encv` だけを対象にする。`Enca` は音声 track 用であり、0476 が音声を配信しないため本 issue の経路には現れない。
- 保護された track では、stsd の entry が `Encv` の 1 つだけで、`sinf` に `schm` と `schi.tenc` があることを要求する。`schm` がない入力、`tenc` がない入力は英語のエラーにする。
- `tenc.default_is_protected == 1` であることを要求する。0 の `tenc` を持つ `Encv` は英語のエラーにする。
- 次を持つ入力は英語のエラーで拒否する。
  - moov の stbl の unknown box に `sgpd` / `sbgp` / `subs` がある入力。
  - media segment の moof または traf の unknown box に `sgpd` / `sbgp` / `subs` / `pssh` がある入力。
  - media segment のトップレベルに `pssh` がある入力 (per-fragment pssh は LOCMAF の対象外)。
  - chunk 内で KID か constant IV が変わる入力。`SampleEncryptionInfo::kid` または `constant_iv` が `Some` なら、実効値が tenc の既定値と異なる。
- `sample_entry` の `sinf` の変化による検出は行わない。0476 が stsd の単一 entry を前提にしており、`Sample::sample_entry` は最初の sample 以外では `None` になるためである。
- 平文の track は 0476 の挙動を変えない。

### CMAF Header から `LocmafTencDefaults` へ

- init segment の `Encv` の `sinf_box.schm_box` と `sinf_box.schi_box.tenc_box` から `LocmafTencDefaults` を作る。0476 の `LocmafTrackDefaults` の組み立てに、保護されている場合の分岐を足す。
  - `default_is_protected` は `tenc.default_is_protected == 1` を `bool` にする。`TencBox` の decode が 0 / 1 以外を拒否する。
  - `default_per_sample_iv_size` は `tenc.default_per_sample_iv_size` を写す。0 / 8 / 16 以外は英語のエラーにする。
  - `default_constant_iv` は `tenc.default_constant_iv` の `Option<Vec<u8>>` を `Vec<u8>` にする。`None` は空の `Vec` にする。
  - `default_kid` は `tenc.default_kid` を写す。
  - `scheme_type` は `schm.scheme_type` を写す。
  - `default_crypt_byte_block` / `default_skip_byte_block` は `tenc` の `Option<Uint<u8, 4>>` を `u8` にし、`None` は 0 にする (tenc version 0 では pattern が現れない)。
- 平文の sample entry では `tenc` を `None` にし、0476 の挙動を変えない。

### `SampleEncryptionInfo` から `LocmafCenc` へ

- demux した `Sample::encryption_info` から chunk 単位の `LocmafCenc` を組み立てる。`LocmafChunk::cenc` は次の 3 状態を取る。
  - `per_sample_iv_size > 0`: `Some(LocmafCenc { per_sample_iv_size, initialization_vectors, subsample_map })`。subsample が 1 つでもあれば map を持ち、なければ `None` にする。
  - `per_sample_iv_size == 0` で、いずれかの sample に subsample がある: `Some(LocmafCenc { per_sample_iv_size: 0, initialization_vectors: Vec::new(), subsample_map: Some(map) })`。
  - `per_sample_iv_size == 0` で、全 sample に subsample がない: `None`。`validate_chunk` は tenc の既定 IV サイズが 0 の `Some { 0, None }` を冗長な上書きとして拒否するため、この状態は `None` で表す。
- `per_sample_iv_size` は `tenc.default_per_sample_iv_size` を正とし、各 sample の `iv` の長さと一致することを確かめる。一致しない入力は英語のエラーにする。
- `initialization_vectors` は sample 順に `iv` を連結する。`per_sample_iv_size` が 0 のときは空にする。
- `subsample_map` は、全 sample の `subsamples` が空なら `None` にする。そうでなければ `counts[i]` を `subsamples.len()` にし、`bytes_of_clear_data` / `bytes_of_protected_data` を sample 順に連結する。
  - `tenc` に subsample 暗号化の有無を示すフィールドはない。`default_crypt_byte_block` / `default_skip_byte_block` は cbcs のパターンであり、subsample 暗号化の有無ではないため判定に使わない。
  - `senc` の flags = 0x000002 で全 sample の subsample_count が 0 の入力は、`SampleEncryptionInfo` から「senc がない」場合と区別できない。どちらも `subsample_map = None` に正規化し、再構成した `senc` の flags が 0 になることを許容する。
- `SampleEncryptionInfo::kid` と `constant_iv` が `Some` なら英語のエラーにし、素の CMAF packaging を使うよう促す。chunk 内で KID か constant IV が変わっているか、`seig` で実効値が tenc の既定値と異なるためである。
- `LocmafChunk` の残りのフィールドの写像は 0476 のままである。CENC で追加の写像が要るのは `cenc` だけである。
  - `sample_description_index` は保護された sample entry の index になる。`Encv` が stsd の 1 つ目にある前提で、0476 と同じく tfhd の値と trex の既定値から解決する。
  - `sample_flags` は sample ごとの 32 bit 全体で、CENC でも値の意味は変わらない。trun / tfhd / trex から 0476 と同じ規則で解決する。
  - `first_sample_flags` は trun の値であり、chunk の先頭 sample の flags として `sample_flags[0]` に入る。`LocmafChunk` に別の欄は要らない。
  - `sample_sizes` は暗号化後の sample の size である。demux した `data_size` をそのまま使う。
- `encode_full` / `encode_delta` は `cenc` を field 9 / 11 / 13 / 15 / 16 として書き出す。どの field を出すかは §11.1 の emission rule と参照状態の差分で決まり、既存の `encode_full` / `encode_delta` に任せる。

### カタログ

- root の `contentProtections` はカタログ全体の値である。`CatalogContext` が保持し、`build_catalog_json` に渡す。track には `contentProtectionRefIDs` だけを載せる (CMSF-01 §4.1.1 は track level への重複を禁じる)。
- 変更対象は次のとおりである。
  - `src/msf/catalog_builder.rs` の `VideoTrackParams` に `content_protection_ref_ids: Option<Vec<String>>` を足し、`build_catalog` / `build_catalog_json` に `content_protections: &[CmsfContentProtection]` を渡す。
  - `crates/moq-pub/src/pipeline.rs` の `CatalogContext` に `content_protections` を、`CatalogVideoTrack` に `content_protection_ref_ids` を足す。
  - `crates/moq-pub/src/catalog.rs` の `CatalogParams` から両方を渡す。
- `pssh` ごとに 1 つの `CmsfContentProtection` を作る。1 つの保護 track が Widevine / PlayReady のような複数 DRM を持つ場合、システムごとに要素を作り、`contentProtectionRefIDs` は全要素の `refID` を並べる。
  - `ref_id` は `cp-{index}` のような配信内で一意な値にする。システム ID を含めてもよいが、同じ system ID の `pssh` が複数ある場合は 1 つにまとめる (先頭を使い、英語の警告を出す)。
  - `default_kids` は `tenc.default_kid` を `8-4-4-4-12` の UUID 表記にした 1 要素にする。
  - `scheme` は `schm.scheme_type` が `cenc` なら `cenc`、`cbcs` なら `cbcs` にする。それ以外 (`cbc1` / `cens`) は CMSF §4.1.1.3 の許容値にないため、英語のエラーにする。
  - `drm_system.system_id` は `pssh` の `system_id` から作る。`la_url` / `cert_url` は入力から得られないため `None` にする。
  - `pssh` は `PsshBox` を再エンコードした box の bytes を Base64 にした値にする。CMSF §4.1.1.4.5 の値は Base64 の PSSH box である。
  - `pssh` を持たない保護 track は英語のエラーにする。`drmSystem.systemID` を通知できないため、実在しない UUID (全ゼロなど) を送らない。
  - FairPlay の `pssh` は英語のエラーにする。0470 は FairPlay の `certURL` を必須とするが、`certURL` を入力から得られないためである。
- `contentProtectionRefIDs` は保護された track にだけ載せる。平文の track では `None` にする。
- 0470 の decode / encode の往復は、本 issue で作ったカタログで確かめる。

### テスト

- `Fmp4SegmentMuxer` で保護された CMAF chunk を組み立て、`--input-cmaf` の経路に入れて LOCMAF の Object を作る。
  - `Encv` の sample entry に `sinf` / `schm` / `schi` / `tenc` を組み立てて渡す。`tenc` は `encryption_info` ではなく sample entry から init segment に書かれる。
  - init segment の `pssh` は `SegmentMuxerOptions::pssh_boxes` で渡す。
  - per-sample IV (cenc、`default_per_sample_iv_size` が 8 と 16) と constant IV (cbcs、`default_per_sample_iv_size` が 0) の両方を固定する。
  - subsample map あり / なしの両方を固定する。cbcs で subsample map を持つケースも含める。
  - 複数 `pssh` (Widevine と PlayReady) を持つ入力を固定し、カタログに 2 要素ができて両方が `contentProtectionRefIDs` から参照されることを確かめる。
- 組み立てた Object を `LocmafObject::decode` → `LocmafGroupState::apply` に通し、得た `LocmafChunk` の `cenc` を入力と比べる。比較は 3 状態で分ける。
  - per-sample IV あり: `per_sample_iv_size` / `initialization_vectors` / `subsample_map` の 3 つを比べる。
  - per-sample IV なしで subsample あり: `per_sample_iv_size == 0` と `subsample_map` を比べる。
  - per-sample IV なしで subsample なし: `cenc == None` を確かめる。
- `LocmafChunk::reconstruct` で CMAF chunk を組み立て、`Fmp4SegmentDemuxer::handle_media_segment` に戻して `Sample::encryption_info` が一致することを固定する。0475 の `reconstruct` が `senc` / `saiz` / `saio` を再構成するため、往復で値が保たれることを確かめられる。
- カタログの JSON が root の `contentProtections` と track の `contentProtectionRefIDs` を持ち、`MsfCatalog` の decode / encode で往復できることを固定する。entry の `refID` / `defaultKID` / `scheme` / `systemID` / `pssh` の値も確かめる。
- 次の不正が英語のエラーになることを固定する。
  - `schm` がない保護 sample entry
  - `tenc` がない保護 sample entry
  - `tenc.default_is_protected == 0` の `Encv`
  - `scheme_type` が `cenc` / `cbcs` 以外
  - `pssh` がない入力
  - FairPlay の `pssh`
  - `sgpd` / `sbgp` / `subs` を持つ init segment
  - media segment のトップレベル / moof / traf の `pssh`
  - chunk 内で KID か constant IV が変わる入力
  - `iv` の長さが sample ごとに違う入力
- `iv` の長さが sample ごとに違う入力は、fMP4 の `tenc` と `senc` の構造からは作れない。`SampleEncryptionInfo` を手で組み立てた単体テストで固定する。

## 完了条件

- 保護された CMAF chunk (`Encv` + `sinf` / `schm` / `schi` / `tenc`) を `--input-cmaf` で読み、LOCMAF で配信できること。`Enca` は対象外であること。
- `LocmafTencDefaults` が `tenc` の `default_is_protected` / `default_per_sample_iv_size` / `default_kid` / `default_crypt_byte_block` / `default_skip_byte_block` と `schm` の `scheme_type` を写し、`default_constant_iv` の `None` を空の `Vec` にしていること。
- `LocmafChunk::cenc` が `SampleEncryptionInfo` の `iv` / `subsamples` から作られ、per-sample IV あり / subsample のみ / 補助情報なしの 3 状態で正しく一致すること。
- カタログが root の `contentProtections` と track の `contentProtectionRefIDs` を持ち、`MsfCatalog` の decode / encode で往復できること。`refID` が一意で規則どおりであり、`defaultKID` / `scheme` / `systemID` / `pssh` が入力と一致すること。
- 複数 `pssh` を持つ入力で、システムごとに 1 つの `CmsfContentProtection` ができ、track が全 `refID` を参照すること。
- `Fmp4SegmentMuxer` で作った暗号化 CMAF chunk を入力し、LOCMAF で配信し、`LocmafObject::decode` / `LocmafGroupState::apply` / `LocmafChunk::reconstruct` で `LocmafChunk` に戻したとき CENC の値が一致すること。constant IV (cbcs) と per-sample IV (cenc、8 と 16 の両方) の両方を固定すること。
- 上記の不正入力 (`schm` / `tenc` の欠如、`default_is_protected == 0`、`scheme_type` が `cenc` / `cbcs` 以外、`pssh` なし、FairPlay、`sgpd` / `sbgp` / `subs`、media segment のトップレベル / moof / traf の `pssh`、KID / constant IV の変更、`iv` の長さの不一致) が英語のエラーになること。
- 平文の track の挙動が 0476 から変わらないこと。
- 設計方針のテスト節に挙げたテストを `crates/moq-pub` の単体テストと CLI のテストに追加し、含めて `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

`--input-cmaf` で CENC で保護された CMAF chunk を LOCMAF で配信できるようにした。

- 保護された sample entry (`Encv` + `sinf` / `schm` / `schi` / `tenc`) を受理し、`LocmafTencDefaults` に `tenc` の既定値と `schm.scheme_type` を写す
  - `schm` / `tenc` の欠如、`default_is_protected == 0`、`default_per_sample_iv_size` が 0 / 8 / 16 以外、`scheme_type` が `cenc` / `cbcs` 以外は英語のエラーにする
  - cbcs と per-sample IV の矛盾、cenc と constant IV の矛盾も英語のエラーにする
- `SampleEncryptionInfo` から `LocmafChunk::cenc` を per-sample IV あり / subsample のみ / 補助情報なしの 3 状態で組み立てる。`iv` の長さ不一致、`kid` / `constant_iv` の変更は英語のエラーにする。subsample の合計と size、`saiz` の aux_size の上限は起動時に検証する
- `sgpd` / `sbgp` / `subs` による KID 変更、media segment のトップレベル / moof / traf の `pssh`、保護された chunk の rawBoxes を英語のエラーで拒否する。`sgpd` / `sbgp` の拒否は保護された track だけに適用し、平文の track の受理集合を変えない
- カタログの root に `contentProtections` を、track に `contentProtectionRefIDs` を載せる。`pssh` ごとに 1 entry を作り、`refID` は `cp-{index}`、`defaultKID` は tenc の KID の UUID 表記、`scheme` は cenc / cbcs、`systemID` は pssh の system_id、`pssh` は Base64 の PSSH box にする。同一 system ID は先頭の pssh を使い、pssh なしと FairPlay は英語のエラーにする
- `VideoTrackParams` / `build_catalog_json` に Content Protection の配管を足し、`CatalogContext` / `CatalogVideoTrack` / `CatalogParams` を通す
- `Fmp4SegmentMuxer` で組み立てた保護 CMAF を使い、`LocmafObject::decode` / `LocmafGroupState::apply` / `LocmafChunk::reconstruct` / `Fmp4SegmentDemuxer` の往復で `SampleEncryptionInfo` が一致することを cenc 8 / 16、cbcs、subsample あり / なしの 5 ケースで固定した。カタログは生成値を `MsfCatalogDocument` の decode / encode に通して往復を固定した
