# moq-pub の LOCMAF で CENC の Content Protection を扱う

- Created: 2026-12-02
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

0476 で moq-pub は平文の CMAF chunk を LOCMAF で配信できるようになる。しかし LOCMAF-02 §13 は、CENC で保護された CMAF chunk の per-sample 情報 (IV と subsample map) を locmafHeader の field で運び、tenc の既定値と保護スキームを CMAF Header に残すことを定めている。
保護された chunk を平文の経路に流すと、`LocmafGroupState::encode_full` が `LocmafError::CencOnUnprotectedTrack` を返すか、CENC 情報を落としたまま配信してしまう。

本 issue では、保護された CMAF chunk を LOCMAF で配信できるようにする。復号は範囲外であり、暗号化された payload をそのまま運ぶ。

前提は 0476 (LOCMAF 配信) と 0470 (カタログの Content Protection) である。0470 は CMSF の `contentProtections` / `contentProtectionRefIDs` を型として扱うが、本作業で locmaf にも scope を広げる。

## 現状

- 0476 の `--input-cmaf` は平文の CMAF だけを扱い、`LocmafChunk::cenc` を常に `None` にし、`LocmafTrackDefaults::tenc` を常に `None` にする。保護された入力を渡すと、demux した `Sample::encryption_info` が `Some` でも捨てられる。
- `shiguredo_mp4` 2026.6.0-canary.3 には次の型がある。
  - `boxes_cenc` の `SencBox` / `SaizBox` / `SaioBox` / `TencBox` / `SinfBox` / `SchmBox` / `PsshBox` と `Subsample`。
  - `boxes::SampleEncryptionInfo` で、`iv: Vec<u8>` / `subsamples: Vec<Subsample>` / `kid: Option<[u8; 16]>` / `constant_iv: Option<Vec<u8>>` を持つ。
  - `demux::Sample::encryption_info: Option<SampleEncryptionInfo>`。`Fmp4SegmentDemuxer` は `senc` / `saiz` / `saio` から復元して詰める。`senc` の IV サイズは tenc から決まるため、init segment に `tenc` がない track では常に `None` になる。
  - `TencBox` は `default_is_protected: u8` / `default_per_sample_iv_size: u8` / `default_kid: [u8; 16]` / `default_constant_iv: Option<Vec<u8>>` / `default_crypt_byte_block: Option<Uint<u8, 4>>` / `default_skip_byte_block: Option<Uint<u8, 4>>` を持つ。
  - `SinfBox` は `frma_box` / `schm_box` / `schi_box` を持ち、`schi_box` の `tenc_box` に `TencBox` が入る。保護された sample entry は `Encv` / `Enca` である。
  - `Fmp4SegmentMuxer` は `Sample::encryption_info` から `senc` / `saiz` / `saio` を書き、`tenc` を init segment に書く。テスト用の保護 chunk の生成に使える。
- `src/locmaf.rs` の `LocmafChunk` は `cenc: Option<LocmafCenc>` を持つ。`LocmafCenc` は `per_sample_iv_size` / `initialization_vectors` / `subsample_map` を持ち、`LocmafSubsampleMap` は `counts` / `bytes_of_clear_data` / `bytes_of_protected_data` を持つ。`LocmafTencDefaults` は `LocmafTrackDefaults::tenc` に入る。
- `src/locmaf.rs` の `validate_chunk` は、保護されていない track の CENC field を `CencOnUnprotectedTrack` で拒否し、保護された track で per-sample IV が必要なのに `cenc` が `None` の chunk を `InvalidCenc` で拒否する。per_sample_iv_size と IV の長さ、subsample map の要素数と合計も検証する。
- 0470 の `MsfCatalog` / `MsfTrack` の `contentProtections` / `contentProtectionRefIDs` は cmaf と locmaf を 1 つの scope として扱う。0476 の `build_catalog` はどちらも載せていない。

## 仕様の要点

### 保護スキーム (§13.1)

- LOCMAF は scheme-agnostic である。保護スキームは `tenc.default_isProtected = 1` と、`schm` の `scheme_type` で示す。どちらも CMAF Header に置く。
- per-sample IV を使う scheme (cenc / cbc1 / cens) は、IV を `sencInitializationVector` (ID 9) で毎 chunk 運ぶ。LOCMAF は IV の導出や予測の規則を持たない。
- cbcs (AES-128-CBC のパターン暗号化) は、constant IV と pattern (`default_crypt_byte_block` / `default_skip_byte_block`) を CMAF Header に置く。`senc` に per-sample IV は現れず、`per_sample_IV_size` は 0、ID 9 は空、ID 16 は 0 か省略である。再構成した `senc` は flags = 0x000002 を立て、subsample map を運ぶ。

### Box の扱い (§13.2)

- `senc` の per-sample IV と subsample map は、locmafHeader の field 9 / 11 / 13 / 15 / 16 で運ぶ。
- `saiz` / `saio` は運ばず、受信側が再構成する。publisher も wire に載せない。
- `tenc` は CMAF Header にそのまま入る。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment の `pssh`、`subs` は対象外である。これらが必要な source は素の CMAF packaging を使う (MUST)。

### 再構成の固定 (§15.8)

- `senc` は version 0、flags は subsample map があるときだけ 0x000002 である。
- `saiz` は version 0 / flags 0 で、`aux_info_type` と `aux_info_type_parameter` を省略する。`aux_size[i]` は per_sample_iv_size (subsample ありなら + 2 + 6 × subsample_count[i]) である。255 を超える chunk は受信側が拒否する。
- `saio` は version 0 / flags 0 / entry_count 1 で、offset は moof 内の `senc` の位置 + 16 である。
- 保護された chunk で per-sample 補助情報がない場合 (cbcs の full-sample 暗号化 + constant IV など) は、3 つの box を出さない。

## 設計方針

### CMAF Header から `LocmafTencDefaults` へ

- init segment の単一 trak の sample entry が `Encv` / `Enca` のとき、`sinf_box.schm_box` と `sinf_box.schi_box.tenc_box` から `LocmafTencDefaults` を作る。0476 の `LocmafTrackDefaults` の組み立てに、保護されている場合の分岐を足す。
  - `default_is_protected` は `tenc.default_is_protected == 1` とする。0 か 1 以外は英語のエラーにする。
  - `default_per_sample_iv_size` は `tenc.default_per_sample_iv_size` をそのまま写す。
  - `default_constant_iv` は `tenc.default_constant_iv` をそのまま写す。
  - `default_kid` は `tenc.default_kid` をそのまま写す。
  - `scheme_type` は `schm.scheme_type` を写す。`schm` がない保護 sample entry は英語のエラーにする。
  - `default_crypt_byte_block` / `default_skip_byte_block` は `tenc` の `Option<Uint<u8, 4>>` を `u8` にし、`None` は 0 にする。tenc の version 0 では pattern が現れないためである。
- 平文の sample entry では `tenc` を `None` にし、0476 の挙動を変えない。
- 保護された track では、`init segment` の `pssh` を CMSF の `contentProtections` に載せる材料にする。`Fmp4SegmentDemuxer::pssh_boxes()` は init segment の `pssh` を返す。

### `SampleEncryptionInfo` から `LocmafCenc` へ

- demux した `Sample::encryption_info` から chunk 単位の `LocmafCenc` を組み立てる。
  - `per_sample_iv_size` は、sample の `iv` の長さが全 sample で同じならその値 (0 / 8 / 16)、そうでなければ英語のエラーにする。`LocmafCenc::per_sample_iv_size` は `u8` なので 255 以下であることを確かめる。
  - `initialization_vectors` は sample 順に `iv` を連結する。`per_sample_iv_size` が 0 のときは空にする。
  - `subsample_map` は、全 sample の `subsamples` が空で、かつ track の `tenc` が subsample 暗号化を示さない場合は `None` にする。そうでなければ `counts[i]` を `subsamples.len()` にし、`bytes_of_clear_data` / `bytes_of_protected_data` を sample 順に連結する。
  - `SampleEncryptionInfo::kid` と `constant_iv` は、`tenc` の既定値と同じ値が正規化されて `None` になる。`Some` が返った場合は、chunk 内で KID か constant IV が変わっている。LOCMAF §4.1 は chunk 内の KID 変更を禁じ、constant IV の変更も `tenc` に置く前提である。そのため `Some` は英語のエラーにし、素の CMAF packaging を使うよう促す。
- `LocmafChunk` の残りのフィールドの写像は 0476 のままである。CENC で追加の写像が要るのは `cenc` だけである。
  - `sample_description_index` は保護された sample entry の index になる。`Encv` / `Enca` が stsd の 1 つ目にある前提で、0476 と同じく tfhd の値と trex の既定値から解決する。
  - `sample_flags` は sample ごとの 32 bit 全体で、CENC でも値の意味は変わらない。trun / tfhd / trex から 0476 と同じ規則で解決する。
  - `first_sample_flags` は trun の値であり、chunk の先頭 sample の flags として `sample_flags[0]` に入る。`LocmafChunk` に別の欄は要らない。
  - `sample_sizes` は暗号化後の sample の size である。demux した `data_size` をそのまま使う。
- `encode_full` / `encode_delta` は `cenc` を field 9 / 11 / 13 / 15 / 16 として書き出す。per-sample 情報がない保護 chunk (cbcs の constant IV) は、`cenc` を `None` にしたうえで `tenc.default_per_sample_iv_size == 0` を満たす。`validate_chunk` の検証を通ること。

### カタログ

- 0470 の `CmsfContentProtection` / `CmsfDrmSystem` / `CmsfDrmUrl` を root の `contentProtections` に載せ、track の `contentProtectionRefIDs` から指す。0470 で追加する型をそのまま使う。
- 0470 の `build_catalog` への追加は本 issue で行う。0476 の `CatalogVideoTrack` に `content_protections` と `content_protection_ref_ids` の欄を足す。
  - `ref_id` は入力の init segment から一意に決まる値にする。同じ配信で 1 つだけ作るため、固定の文字列でよい (例: `"cenc"`)。
  - `default_kids` は `tenc.default_kid` を `8-4-4-4-12` の UUID 表記にした 1 要素にする。
  - `scheme` は `schm.scheme_type` が `cenc` なら `cenc`、`cbcs` なら `cbcs` にする。それ以外 (`cbc1` / `cens`) は CMSF §4.1.1.3 の許容値にないため、英語のエラーにする。LOCMAF §13.1 は scheme-agnostic だが、カタログで通知できるのは CMSF の 2 値だけである。
  - `drm_system` は `pssh` の `system_id` から作る。`pssh` が複数ある場合は先頭の 1 つを使い、英語の警告を出す。`pssh` がない場合は `system_id` を全ゼロにした 1 要素にする。CMSF §4.1.1.4 は `drmSystem` を必須とするが、`pssh` を持たない保護 track もあり得るため、値の決め方を実装時に確定する。
  - `pssh` は init segment の `pssh` box の bytes を Base64 にした値にする。CMSF §4.1.1.4.5 は Base64 の `pssh` box を要求する。
  - `laURL` / `certURL` は入力から得られないため載せない。`system_id` が FairPlay で `certURL` がない場合、0470 の検証が `InvalidCatalog` にする。FairPlay の入力は本 issue の範囲外とし、英語のエラーで起動を失敗させる。
- `contentProtectionRefIDs` は保護された track にだけ載せる。平文の track では `None` にする。
- 0470 の decode / encode の往復は、本 issue で作ったカタログで確かめる。

### 入力と検証

- `--input-cmaf` の入力の前提に、次を加える。
  - moov の trak が 1 つであること (0476 のまま)。
  - 保護された track では、stsd の entry が `Encv` / `Enca` の 1 つだけで、`sinf` に `schm` と `schi.tenc` があること。
  - `tenc.default_is_protected == 1` であること。0 の `tenc` を持つ `Encv` / `Enca` は英語のエラーにする。
  - `sgpd` / `sbgp` を持つ init segment と、chunk 内で KID が変わる入力は拒否する (§4.1, §13.2)。検出は `SampleEncryptionInfo::kid` が `Some` になることと、demux した sample entry の `sinf` の変化で行う。
- 保護された track の Object は、暗号化された mdat payload をそのまま運ぶ。復号は行わない。
- 平文の track は 0476 の挙動を変えない。`tenc` を持たない入力では `LocmafChunk::cenc` を `None` にし、`validate_chunk` の `CencOnUnprotectedTrack` を踏まない。

### テスト

- `Fmp4SegmentMuxer` で保護された CMAF chunk を組み立て、`--input-cmaf` の経路に入れて LOCMAF の Object を作る。muxer は `Sample::encryption_info` から `senc` / `saiz` / `saio` を書き、`tenc` を init segment に書く。
  - per-sample IV (cenc、`default_per_sample_iv_size` が 8 と 16) と constant IV (cbcs、`default_per_sample_iv_size` が 0) の両方を固定する。
  - subsample map あり / なしの両方を固定する。
- 組み立てた Object を `LocmafObject::decode` → `LocmafGroupState::apply` に通し、得た `LocmafChunk` の `cenc` が入力の `SampleEncryptionInfo` と一致することを固定する。`per_sample_iv_size` / `initialization_vectors` / `subsample_map` の 3 つを比べる。
- `LocmafChunk::reconstruct` で CMAF chunk を組み立て、`Fmp4SegmentDemuxer::handle_media_segment` に戻して `Sample::encryption_info` が一致することを固定する。0475 の `reconstruct` が `senc` / `saiz` / `saio` を再構成するため、往復で値が保たれることを確かめられる。
- カタログの JSON が root の `contentProtections` と track の `contentProtectionRefIDs` を持ち、`MsfCatalog` の decode で往復できることを固定する。
- 次の不正が英語のエラーになることを固定する。
  - `schm` がない保護 sample entry
  - `tenc` のない保護 sample entry
  - `scheme_type` が `cenc` / `cbcs` 以外
  - chunk 内で KID が変わる入力
  - `iv` の長さが sample ごとに違う入力

## 完了条件

- 保護された CMAF chunk (`Encv` / `Enca` + `sinf` / `schm` / `schi` / `tenc`) を `--input-cmaf` で読み、LOCMAF で配信できること。
- `LocmafTencDefaults` が `tenc` の `default_is_protected` / `default_per_sample_iv_size` / `default_constant_iv` / `default_kid` / `default_crypt_byte_block` / `default_skip_byte_block` と `schm` の `scheme_type` を写していること。
- `LocmafChunk::cenc` が `SampleEncryptionInfo` の `iv` / `subsamples` から作られ、`per_sample_iv_size` / `initialization_vectors` / `subsample_map` が一致すること。
- カタログが root の `contentProtections` と track の `contentProtectionRefIDs` を持ち、`MsfCatalog` の decode / encode で往復できること。
- `Fmp4SegmentMuxer` で作った暗号化 CMAF chunk を入力し、LOCMAF で配信し、`LocmafObject::decode` / `LocmafGroupState::apply` / `LocmafChunk::reconstruct` で `LocmafChunk` に戻したとき CENC の値が一致すること。constant IV (cbcs) と per-sample IV (cenc、8 と 16 の両方) の両方を固定すること。
- 平文の track の挙動が 0476 から変わらないこと。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。
