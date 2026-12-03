# moq-pub の LOCMAF 音声で CENC の Content Protection を扱う

- Created: 2026-12-03
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

0480 で moq-pub は平文の LOCMAF 音声 track を配信できるようになる。LOCMAF-02 §13 は、CENC で保護された CMAF chunk の per-sample 情報 (IV と subsample map) を locmafHeader の field で運び、tenc の既定値と保護スキームを CMAF Header に残すことを定めている。
保護された音声 chunk を平文の経路に流すと、`LocmafGroupState::encode_full` が `LocmafError::CencOnUnprotectedTrack` を返すか、CENC 情報を落としたまま配信してしまう。

0477 は映像 (`Encv`) だけを扱い、`Enca` は「0476 が音声を配信しないため後続 issue」としている。本 issue はその後続として、保護された音声 track (`Enca`) を CENC のメタデータ付きで LOCMAF 配信できるようにする。復号は範囲外であり、暗号化された payload をそのまま運ぶ。

前提は 0470 / 0476 / 0477 / 0478 / 0479 / 0480 / 0484 である。実装順は 0470 → 0476 → 0477 → (0480 と 0484 は相互に独立) → 0481 とする。E2E は 0478 / 0479 の完了後に実施する。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0470 | CMSF の Content Protection をカタログで扱う | 前提。`CmsfContentProtection` / `CmsfDrmSystem` を使う |
| 0476 | moq-pub の LOCMAF 配信 | 前提。CMAF Header の解析と `LocmafTrackDefaults` の組み立てを使う |
| 0477 | moq-pub の LOCMAF + CENC 配信 (映像) | 前提。tenc の写像、`LocmafCenc` の組み立て、カタログの配管を音声へ広げる |
| 0480 | moq-pub の LOCMAF 音声配信 | 前提。`--input-cmaf-audio` の経路に `Enca` の分岐を足す |
| 0484 | moq-pub の LOCMAF で ClearKey / Widevine | 前提。`--drm-system` / `--drm-la-url` と entry の組み立て関数を音声にも使う |
| 0478 | moq-sub の LOCMAF 購読 | E2E の購読側。音声 track を購読できる |
| 0479 | moq-sub の LOCMAF + CENC 購読と録画 | E2E テストの購読側に使う。音声 (`Enca`) も購読できる |

## 現状

- 0480 の完了時点で `--input-cmaf-audio <PATH>` が音声 track を `locmaf` で配信する。0480 は `--input-cmaf` との併用を認め、映像と音声の 2 track を 1 つのカタログで配信できる。`LocmafTrackDefaults::tenc` は `None`、`LocmafChunk::cenc` は `None` で、保護された sample entry (`Enca`) は前提検査で拒否する。
- 0477 の完了時点で `--input-cmaf` (映像) は保護された `Encv` を扱える。`tenc` から `LocmafTencDefaults` を作る処理と、`Sample::encryption_info` から `LocmafCenc` を作る処理は映像経路にある。
- 0484 の完了時点で `--drm-system <clearkey|widevine>` と `--drm-la-url <URL>` が加わり、entry の組み立ては `crates/moq-pub/src/drm.rs` の関数に集約される。映像経路だけに配線され、音声経路は本 issue で配線する。
- 0470 の完了時点で `MsfCatalog::content_protections` / `MsfTrack::content_protection_ref_ids` と `CmsfContentProtection` / `CmsfDrmSystem` がある。
- 0477 で `VideoTrackParams` / `build_catalog` / `CatalogContext` / `CatalogVideoTrack` に Content Protection の配管が入る。`AudioTrackParams` / `CatalogAudioTrack` の Content Protection の欄は本 issue で足す。
- `src/msf/catalog_builder.rs` の `AudioTrackParams` は現行では track_name / namespace / codec / samplerate / channel_config / bitrate / audio_config_in_objects を持つ。0476 が packaging と init segment の欄を足し、0480 が音声の値を設定する。本 issue は `content_protection_ref_ids` だけを足す。
- `crates/moq-pub/src/pipeline.rs` の `CatalogAudioTrack` も同じく、0476 の packaging / init segment と本 issue の `content_protection_ref_ids` を持つ。`CatalogContext` は 0477 で `content_protections` を持ち、カタログの組み立て時に `build_catalog_json` へ渡す。
- `shiguredo_mp4` 2026.6.0-canary.3 の `EncaBox` は `audio: AudioSampleEntryFields` / `sinf_box` / `unknown_boxes` を持ち、decode は `sinf` を必須とする。
- `codec_string::from_sample_entry` は `Enca` を `sinf.frma` と `unknown_boxes` から解決する。`frma` が `mp4a` なら `esds` を、`Opus` / `fLaC` ならそのままを使う。
- `SinfBox::check_cenc_sample_entry` は `schm` / `schi.tenc` の存在と、`schm.scheme_type` が cenc / cbc1 / cens / cbcs のいずれかであることを要求する。cbc1 / cens も通るため、CMSF-01 §4.1.1.3 の許容値 (cenc / cbcs) の検査は publisher 側で行う。
- `src/locmaf.rs` の `LocmafTencDefaults` / `LocmafTrackDefaults::tenc` / `LocmafChunk::cenc` と、`reconstruct` の senc / saiz / saio の組み立ては scheme-agnostic である。hdlr が `vide` か `soun` かで変わるのは canonical trun の version だけであり、音声用の追加は要らない。
- 0479 は moq-sub で保護された LOCMAF の track を購読して fragmented MP4 に録画できるようにする。0479 の E2E テストは映像 (`Encv`) だけを対象にする。

## 設計方針

### 対象とする入力

- 0480 の `--input-cmaf-audio` と同じく、moov の trak が 1 つで handler が `soun` の入力だけを扱う。trak / trex の前提検査は 0480 のまま通す。
- 0480 の前提検査のうち、保護された sample entry (`Enca`) を一律に拒否する分岐を、次の保護条件を満たす `Enca` を受理する分岐に変える。
- `--input-cmaf-audio` で `Enca` の sample entry を受け付ける。保護された音声 track では、stsd の entry が `Enca` の 1 つだけで、`sinf` に `schm` と `schi.tenc` があることを要求する。`schm` がない入力、`tenc` がない入力は英語のエラーにする。
- `sinf.frma.data_format` が `Opus` か `mp4a` であることを要求する。0480 の平文の音声 track が受け付けるコーデックと同じにし、それ以外の `Enca` は英語のエラーにする。
- `tenc.default_is_protected == 1` であることを要求する。0 の `tenc` を持つ `Enca` は英語のエラーにする。
- 次の入力は英語のエラーで拒否する。0477 の映像と同じ規則である。
  - moov の stbl の unknown box に `sgpd` / `sbgp` / `subs` がある入力。
  - media segment の moof または traf の unknown box に `sgpd` / `sbgp` / `subs` / `pssh` がある入力。
  - media segment のトップレベルに `pssh` がある入力 (per-fragment `pssh` は LOCMAF-02 §13.2 の対象外)。
  - chunk 内で KID か constant IV が変わる入力。`SampleEncryptionInfo::kid` または `constant_iv` が `Some` なら、実効値が tenc の既定値と異なる。
- 平文の音声 track は 0480 の挙動を変えない。

### CMAF Header から `LocmafTencDefaults` へ

- init segment の `Enca` の `sinf_box.schm_box` と `sinf_box.schi_box.tenc_box` から `LocmafTencDefaults` を作る。0477 の映像の組み立てをそのまま音声に使う。
  - `default_is_protected` は `tenc.default_is_protected == 1` を `bool` にする (`TencBox` の decode が 0 / 1 以外を拒否する)。
  - `default_per_sample_iv_size` は `tenc.default_per_sample_iv_size` を写す。0 / 8 / 16 以外は英語のエラーにする (`TencBox` の decode も拒否する)。
  - `default_constant_iv` は `tenc.default_constant_iv` の `Option<Vec<u8>>` を `Vec<u8>` にし、`None` は空の `Vec` にする。
  - `default_kid` は `tenc.default_kid` を写す。
  - `scheme_type` は `schm.scheme_type` を写す。
  - `default_crypt_byte_block` / `default_skip_byte_block` は `tenc` の `Option<Uint<u8, 4>>` を `u8` にし、`None` は 0 にする。
- `schm.scheme_type` が `cenc` / `cbcs` 以外 (`cbc1` / `cens`) の入力は英語のエラーにする。CMSF-01 §4.1.1.3 の許容値にないため、カタログの `scheme` にできない。
- 音声の `LocmafTrackDefaults` に `tenc` を入れる。0480 は `None` 固定なので、保護されている場合の分岐を足す。
- 平文の sample entry では `tenc` を `None` にし、0480 の挙動を変えない。

### `SampleEncryptionInfo` から `LocmafCenc` へ

- 0480 の音声リーダーが `Sample::encryption_info` から chunk 単位の `LocmafCenc` を組み立て、`AudioInput::Locmaf` が運ぶ `LocmafChunk.cenc` に載せる。0477 の映像と同じ 3 状態にする。パイプライン側は受け取った `LocmafChunk` を `encode_full` / `encode_delta` にそのまま渡す。
  - `per_sample_iv_size > 0`: `Some(LocmafCenc { per_sample_iv_size, initialization_vectors, subsample_map })`。subsample が 1 つでもあれば map を持ち、なければ `None` にする。
  - `per_sample_iv_size == 0` で、いずれかの sample に subsample がある: `Some(LocmafCenc { per_sample_iv_size: 0, initialization_vectors: Vec::new(), subsample_map: Some(map) })`。
  - `per_sample_iv_size == 0` で、全 sample に subsample がない: `None`。cbcs の full-sample 暗号化 + constant IV がこれに当たる。`validate_chunk` は tenc の既定 IV サイズが 0 の `Some { 0, None }` を冗長な上書きとして拒否するため、`None` で表す。
- `per_sample_iv_size` は `tenc.default_per_sample_iv_size` を正とし、各 sample の `iv` の長さと一致することを確かめる。一致しない入力は英語のエラーにする。per-sample IV が必要な track で `Sample::encryption_info` が `None` の chunk も英語のエラーにする。
- `initialization_vectors` は sample 順に `iv` を連結する。`per_sample_iv_size` が 0 のときは空にする。
- `subsample_map` は、全 sample の `subsamples` が空なら `None` にし、そうでなければ `counts[i]` を `subsamples.len()`、`bytes_of_clear_data` / `bytes_of_protected_data` を sample 順に連結する。
  - `tenc` に subsample 暗号化の有無を示すフィールドはない。`default_crypt_byte_block` / `default_skip_byte_block` は cbcs のパターンであり、subsample 暗号化の有無ではないため判定に使わない。
  - `senc` の flags = 0x000002 で全 sample の subsample_count が 0 の入力は、`SampleEncryptionInfo` から「senc がない」場合と区別できない。どちらも `subsample_map = None` に正規化し、再構成した `senc` の flags が 0 になることを許容する。
- `SampleEncryptionInfo::kid` と `constant_iv` が `Some` なら英語のエラーにし、素の CMAF packaging を使うよう促す (chunk 内で KID か constant IV が変わるため)。
- `senc` の per-sample IV と subsample map は field 9 / 11 / 13 / 15 / 16 で運び、`saiz` / `saio` は運ばない (§13.2)。受信側は `LocmafChunk::reconstruct` が §15.8 に従って 3 box を組み立てる。publisher は `LocmafChunk::cenc` を埋めるだけで、box を直接組み立てない。
- `LocmafChunk` の残りのフィールドの写像は 0480 と変わらない。`encode_full` / `encode_delta` が field 9 / 11 / 13 / 15 / 16 を出すのは `LocmafChunk::cenc` からであり、`src/locmaf.rs` の変更は要らない。

### カタログ

- `crates/moq-pub/src/cli.rs` の静的な検証だけを `--input-cmaf-audio` にも広げる。0484 の「`--input-cmaf` / `--input-cmaf-audio` 以外の入力ではエラー」「未知の `--drm-system`」「空の `--drm-la-url`」を音声にも適用する。
- pssh に依存する検証は 2 つに分ける。
  - 単一入力内の検査 (`--drm-system` と pssh の不一致、1 つの入力に複数の DRM システムがあり `--drm-system` も無い場合の `--drm-la-url`) は、0477 / 0484 の DRM entry の組み立て関数の中で行う。`cli.rs` は入力ファイルを開かないため、pssh を見る検査は置かない。
  - 映像と音声をまたぐ検査 (連結後の `contentProtections` に 2 つ以上のシステムが並ぶ場合) は、後述のカタログ連結時点で行う。
- root の `contentProtections` はカタログ全体の値である。0477 の `CatalogContext::content_protections` に音声 track の entry を足し、`build_catalog_json` へ渡す。保護された track が 1 つもない場合は `contentProtections` を載せない。
- `AudioTrackParams` に `content_protection_ref_ids: Option<Vec<String>>` を足し、`CatalogAudioTrack` に `content_protection_ref_ids` を足す。`CatalogContext::track_params` で `AudioTrackParams` に載せ、`build_catalog` の音声の分岐で `MsfTrack::content_protection_ref_ids` に写す。
- 音声 track について、`pssh` ごとに 1 つの `CmsfContentProtection` を作る。1 つの音声 track が Widevine / PlayReady のような複数 DRM を持つ場合は、システムごとに要素を作り、`contentProtectionRefIDs` は全要素の `refID` を並べる。
  - `ref_id` は配信内で一意にする。音声は `cp-audio-{index}` とし、0477 の映像の entry (`cp-{index}`) と衝突させない。0484 の `crates/moq-pub/src/drm.rs` の組み立て関数に `ref_id_prefix` (映像は `cp-`、音声は `cp-audio-`) を渡す形に拡張する。この拡張を本 issue の変更対象に含める。
  - 同じ音声 track に同じ system ID の `pssh` が複数ある場合は 1 つにまとめる (先頭を使い、英語の警告を出す)。0477 の映像と同じ扱いである。
  - `default_kids` は `tenc.default_kid` を `8-4-4-4-12` の UUID 表記にした 1 要素にする。
  - `scheme` は `schm.scheme_type` が `cenc` なら `cenc`、`cbcs` なら `cbcs` にする。
  - `drm_system.system_id` は `pssh` の `system_id` から作る。`la_url` は、0484 の規則で `--drm-la-url` を載せられるシステム (ClearKey / Widevine) のときだけ、`--drm-la-url` があれば `Some(CmsfDrmUrl { url, kind: None })`、なければ `None` にする。`cert_url` は `None` にする (FairPlay は本 issue の範囲外)。
  - `pssh` は `PsshBox` を再エンコードした box の bytes を Base64 にした値にする。
  - `pssh` を持たない保護 track は、0484 の規則に従う。`--drm-system clearkey` が指定された場合は ClearKey の `pssh` を `tenc.default_kid` から組み立て、それ以外は英語のエラーにする (実在しない UUID を送らない)。
  - FairPlay の `pssh` は英語のエラーにする。0470 が FairPlay の `certURL` を必須とするが、`certURL` を入力から得られないためである。
- `contentProtectionRefIDs` は保護された音声 track にだけ載せる。平文の音声 track では `None` にする。
- `--input-cmaf` と `--input-cmaf-audio` を併用して映像と音声の両方が保護されている場合、root の `contentProtections` は映像と音声の entry を連結したものになる。`tenc.default_kid` は track ごとに異なり得るため、同じ system ID の entry が映像と音声に 1 つずつ並ぶことを許容する。各 track は自分の entry だけを参照する。
- 映像と音声で DRM システムが異なる構成は、0484 と同じく publisher 全体で 1 つの `--drm-system` / `--drm-la-url` しか持たないため対象外とする。
  - `--drm-system` を指定した場合は、保護された各入力にそのシステムの pssh があることを要求する。ただし `--drm-system clearkey` で pssh が無い入力は、`tenc.default_kid` から合成する (0484 の規則)。
  - `--drm-system` 未指定で `--drm-la-url` を指定し、映像と音声を連結した後の `contentProtections` に 2 つ以上のシステムが並ぶ場合は英語のエラーにする。この検査は、映像と音声の両方の init segment を読み終えて `CatalogContext::content_protections` に entry を連結する時点で行う。track 単位の entry 組み立て関数では、もう一方の track のシステムを見られないためである。
- 保護された音声 track の `codec` は `Enca` から `codec_string::from_sample_entry` で作る。`sinf.frma` が内側のコーデックを示す。0480 と同じく `Opus` の 4CC は登録名 `opus` に正規化し、`mp4a` は `mp4a.40.2` などをそのまま使う。`from_sample_entry` は `mp4a` の AOT 取得に `esds` を読むため、`esds` は `codec` 文字列の生成に必要な範囲で解析する。`dOps` は `channelcount` との整合検査に使う。それ以外のコーデック設定の意味検査はしない。
- `samplerate` / `channelConfig` は `Enca` の `AudioSampleEntryFields` から、0480 の平文の音声 entry と同じ規則で取る。Opus は `unknown_boxes` の `dOps.output_channel_count` と `channelcount` の一致を要求する。テスト用の `Enca` には `esds` (mp4a) / `dOps` (Opus) を `unknown_boxes` に入れる。

### テスト

- `Fmp4SegmentMuxer` で保護された音声の CMAF Header と chunk を組み立て、`--input-cmaf-audio` の経路に入れて LOCMAF の Object を作る (0477 の映像と同じ方法)。
  - `Enca` の sample entry に `sinf` / `schm` / `schi` / `tenc` を組み立てて渡す。内側のコーデックは Opus と AAC-LC (`mp4a`) を固定する (moq-pub の音声はこの 2 つを扱う)。
  - init segment の `pssh` は `SegmentMuxerOptions::pssh_boxes` で渡す。
  - per-sample IV (cenc、8 と 16) と constant IV (cbcs、0) の両方を固定する。subsample map あり / なしの両方を含め、cbcs で subsample map を持つケースも固定する。
  - 複数 `pssh` (Widevine と PlayReady) を持つ入力を固定し、カタログに 2 要素ができて両方が `contentProtectionRefIDs` から参照されることを確かめる。
  - `pssh` を持たない音声入力で `--drm-system clearkey` を指定したとき、`tenc.default_kid` を KID リストに持つ version 1 の `pssh` が entry に入り、配信が成功することを固定する。
  - `--input-cmaf-audio` と `--drm-system` / `--drm-la-url` の静的な組み合わせ (受理、未知のシステム、空の URL) を CLI のテストで固定する。単一入力内の `--drm-system` と pssh の不一致、複数システムで `--drm-system` 未指定の `--drm-la-url` は、DRM entry の組み立ての単体テストで固定する。映像と音声をまたぐシステム数の検査は、カタログ連結のテストで固定する。
  - 音声の entry の `laURL` が `{ "url": <指定値> }` で `type` を持たないことを単体テストで固定する。
- 組み立てた Object を `LocmafObject::decode` → `LocmafGroupState::apply` に通し、得た `LocmafChunk` の `cenc` を入力と比べる。比較は 3 状態で分ける。
- `LocmafChunk::reconstruct` で CMAF chunk を組み立て、`Fmp4SegmentDemuxer::handle_media_segment` に戻して `Sample::encryption_info` が一致することを固定する。音声は負の composition time offset がない限り trun version 0 になり、`elst` の有無では変わらないことも固定する。
- カタログの JSON が root の `contentProtections` と音声 track の `contentProtectionRefIDs` を持ち、`MsfCatalog` の decode / encode で往復できることを固定する。entry の `refID` / `defaultKID` / `scheme` / `systemID` / `pssh` の値も確かめる。
- 映像と音声の両方が保護されているカタログを組み立て、音声の `refID` が映像の `refID` と衝突せず、各 track が自分の entry だけを参照することを固定する。
- 映像を ClearKey、音声を Widevine で保護したカタログを組み立て、`--drm-system` 未指定 + `--drm-la-url` が英語のエラーになることを固定する。両方とも単独では `--drm-la-url` を載せられる組み合わせにして、連結時の検査だけがエラーの理由になるようにする。
- 映像と音声を同じ Widevine で保護したカタログに `--drm-la-url` を指定したとき、両方の entry に同じ `laURL` が載り、成功することを固定する (誤って「entry が 2 つ以上ならエラー」にしないこと)。
- 次の不正が英語のエラーになることを固定する。
  - `schm` がない `Enca`、`tenc` がない `Enca`
  - `tenc.default_is_protected == 0` の `Enca`
  - `scheme_type` が `cenc` / `cbcs` 以外 (`cbc1` / `cens`)
  - `pssh` がなく、`--drm-system clearkey` も指定されていない入力。FairPlay の `pssh`。
  - `sgpd` / `sbgp` / `subs` を持つ init segment
  - media segment のトップレベル / moof / traf の `pssh`
  - chunk 内で KID か constant IV が変わる入力
  - `iv` の長さが sample ごとに違う入力、per-sample IV が必要な chunk で `senc` がない入力
  - 映像と音声の DRM システムが異なるカタログで、`--drm-system` 未指定 + `--drm-la-url` を指定した入力
- `iv` の長さが sample ごとに違う入力は、fMP4 の `tenc` と `senc` の構造からは作れない。`SampleEncryptionInfo` を手で組み立てた単体テストで固定する。
- 0480 のテストにある「保護された sample entry (`Enca`) を拒否する」ケースを、保護条件を満たす `Enca` は受理し、条件を満たさない `Enca` は英語のエラーで拒否するケースに置き換える。
- E2E テストを `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加する。0480 の `--input-cmaf-audio` で保護された音声を publish し、0478 / 0479 の moq-sub で `--mp4` に録画する。0479 の E2E は映像だけなので、音声の保護 track の E2E は本 issue が初めてになる。
  - 録画した MP4 を `Fmp4FileDemuxer` で読み、音声 sample entry の `tenc` と `Sample::encryption_info` の `iv` / `subsamples` / `kid` / `constant_iv` が入力と同じであることを確かめる。
  - 0480 の E2E テストが入力 fMP4 の組み立てに使う依存と、0479 の E2E テストが録画 MP4 の読み出しに使う依存とヘルパーを再利用する。

## 完了条件

- `--input-cmaf-audio` で保護された音声 track (`Enca` + `sinf` / `schm` / `schi` / `tenc`) を読み、`locmaf` packaging の音声 track を配信できること。復号は行わないこと。
- `LocmafTencDefaults` が `tenc` の `default_is_protected` / `default_per_sample_iv_size` / `default_kid` / `default_crypt_byte_block` / `default_skip_byte_block` と `schm` の `scheme_type` を写し、`default_constant_iv` の `None` を空の `Vec` にしていること。
- `LocmafChunk::cenc` が `SampleEncryptionInfo` の `iv` / `subsamples` から作られ、per-sample IV あり / subsample のみ / 補助情報なしの 3 状態で正しく一致すること。subsample map の有無と cbcs の constant IV の両方を固定すること。
- カタログが root の `contentProtections` と音声 track の `contentProtectionRefIDs` を持ち、`MsfCatalog` の decode / encode で往復できること。`refID` が一意で規則どおりであり、`defaultKID` / `scheme` / `systemID` / `pssh` が入力と一致すること。
- `--drm-la-url` を指定したとき、音声の entry の `laURL` が `{ "url": <指定値> }` になり、`type` を持たないこと。
- `--input-cmaf-audio` が `--drm-system` / `--drm-la-url` を受け付け、0484 の静的な検証と DRM entry の組み立て時の不一致検査が音声にも適用されること。`pssh` なし + `--drm-system clearkey` が成功し、`pssh` なし + 未指定がエラーになること。
- 映像と音声の両方が保護されていて、両者の DRM システムが異なる場合、`--drm-system` 未指定の `--drm-la-url` は英語のエラーになること。この検査は `CatalogContext::content_protections` の連結時点で行うこと。
- 複数 `pssh` を持つ音声入力で、システムごとに 1 つの `CmsfContentProtection` ができ、音声 track が全 `refID` を参照すること。
- 映像と音声の両方が保護されているカタログで、`refID` が衝突せず、各 track が自分の entry だけを参照すること。
- `Fmp4SegmentMuxer` で作った暗号化音声 chunk を入力し、LOCMAF で配信し、`LocmafObject::decode` / `LocmafGroupState::apply` / `LocmafChunk::reconstruct` で `LocmafChunk` に戻したとき CENC の値が一致すること。constant IV (cbcs) と per-sample IV (cenc、8 と 16) の両方を固定すること。
- 上記の不正入力 (`schm` / `tenc` の欠如、`default_is_protected == 0`、`scheme_type` が `cenc` / `cbcs` 以外、`pssh` なしで `--drm-system clearkey` 未指定、FairPlay、`sgpd` / `sbgp` / `subs`、media segment のトップレベル / moof / traf の `pssh`、KID / constant IV の変更、`iv` の長さの不一致) が英語のエラーになること。
- `pssh` なし + `--drm-system clearkey` は成功し、KID リストを持つ version 1 pssh が組み立てられること。
- 平文の音声 track の挙動が 0480 から変わらないこと。
- 0479 の moq-sub と組み合わせた E2E テストが `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加され、録画した MP4 の `tenc` と `SampleEncryptionInfo` が入力と一致すること。
- `crates/moq-pub/README.md` の `--input-cmaf-audio` の説明に、保護された音声 track (`Enca`) を配信できること、復号は行わないこと、カタログに `contentProtections` / `contentProtectionRefIDs` を載せることを追記すること。
- 設計方針のテスト節に挙げたテストを `crates/moq-pub` の単体テストと CLI のテストに追加し、含めて `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 範囲外

- CENC の復号と DRM のライセンス取得。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment `pssh`、`subs`。LOCMAF-02 §13.2 のとおり対象外であり、これらの source は素の CMAF packaging を使う。
- `cenc` / `cbcs` 以外の scheme (`cbc1` / `cens`)。CMSF-01 §4.1.1.3 の許容値にないため、本 issue では受け付けない。
- moq-sub 側の音声 CENC 購読と録画の実装 (0479)。

## 解決方法

moq-pub が CENC で保護された CMAF 音声 track (`enca`) を LOCMAF packaging で配信できるようにした。復号は行わない。

- `--input-cmaf-audio` で保護された音声 sample entry (`enca`) を受理し、`sinf.frma` が `Opus` / `mp4a` のときだけ通す。`schm` / `schi.tenc` の欠如、`tenc.default_is_protected` が 0、`cenc` / `cbcs` 以外の scheme、不正な per-sample IV サイズ、`dOps` のチャンネル数不一致は英語のエラーで拒否する
- `LocmafTrackDefaults` に `tenc` と `schm.scheme_type` を写し、`LocmafChunk::cenc` を per-sample IV (8 / 16)、subsample map のみ、cbcs の constant IV の 3 状態で組み立てる
- 音声のカタログに root の `contentProtections` と track の `contentProtectionRefIDs` を載せる。`refID` は `cp-audio-{index}` で、映像の `cp-{index}` と衝突しない。`laURL` は映像と同じ規則で組み立て、JSON には `url` だけを入れる
- `--drm-system` / `--drm-la-url` を音声の入力にも配線し、映像と音声で DRM システムが異なる入力に `--drm-la-url` を指定した場合は接続前の入力の準備でエラーにする
- 映像と音声のどちらかが保護されていれば、DRM オプションを無視したという警告を出さない
- 実 fMP4 を使う単体テスト (受理 / 拒否 / 往復 / カタログ JSON) と、moq-sub の保護 LOCMAF 購読・録画を使う `#[ignore]` 付きの E2E テストを追加した
