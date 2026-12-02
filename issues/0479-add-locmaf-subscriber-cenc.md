# moq-sub の LOCMAF で CENC のメタデータを扱う

- Created: 2026-12-02
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

LOCMAF は CENC の per-sample メタデータを locmafHeader の field として運び、track の静的な暗号化既定値は CMAF Header の tenc に置く。0478 は平文の LOCMAF だけを扱うため、保護された LOCMAF の track は購読対象から外している。そのため、保護された LOCMAF を `--mp4` で録画できない。

本 issue では、保護された LOCMAF の track を購読し、CENC のメタデータを保持したまま MP4 出力へ引き継げるようにする。復号は範囲外とし、暗号化された sample をそのまま書く。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0470 | CMSF の Content Protection をカタログで扱う | 前提。`contentProtections` / `contentProtectionRefIDs` の型を使う |
| 0475 | カタログの `locmaf` packaging と Object codec | 実装済み (closed)。`LocmafCenc` / `LocmafTencDefaults` と `reconstruct` の senc / saiz / saio を使う |
| 0477 | moq-pub の LOCMAF + CENC 配信 | E2E テストの送信側として前提にする (並行作成中) |
| 0478 | moq-sub の LOCMAF 購読 | 前提。LOCMAF の購読経路と `--mp4` 録画の経路を使う |
| 0479 (本 issue) | 保護された LOCMAF の購読と CENC メタデータの引き継ぎ | 保護 track の判定、`senc` / `saiz` / `saio` と `tenc` の保持、MP4 への書き出し |

## 現状

- 0478 の完了時点で、moq-sub は `locmaf` の track を購読できる。ただし `contentProtectionRefIDs` を持つ track は購読対象から外している。
- 0470 は未完了である。`src/msf.rs` の `MsfCatalog` / `MsfTrack` に `contentProtections` / `contentProtectionRefIDs` に当たるフィールドはまだない。完成すると `MsfTrack::content_protection_ref_ids` で保護 track を判別できる。0470 では対象 packaging を cmaf と locmaf に広げるため、LOCMAF の track でも同じフィールドを使える。
- 0475 で実装した `src/locmaf.rs` は、CENC の per-sample 情報を `LocmafCenc` として保持し、`reconstruct` で `senc` / `saiz` / `saio` を組み立てる。`LocmafTencDefaults` は `default_is_protected` / `default_per_sample_iv_size` / `default_constant_iv` / `default_kid` / `scheme_type` / パターン値を持つ。
- `crates/moq-sub/src/mp4.rs` の `Writer::append_sample` は `Sample` の `encryption_info` に `None` を渡す。`shiguredo_mp4` の `Mp4FileMuxer::append_sample` は `encryption_info` が `Some` の sample を拒否する ("Mp4FileMuxer does not support encrypted samples")。
  - `Mp4FileMuxer` は非 fragmented MP4 を書くため、sample 単位の暗号化情報を格納できない。CENC 付きの MP4 を書くには、`senc` / `saiz` / `saio` / `tenc` を fragmented MP4 として書く必要がある。
- `shiguredo_mp4` (2026.6.0-canary.3) の `Fmp4SegmentMuxer` は CENC に対応している。`Sample.encryption_info` に `boxes_cenc::SampleEncryptionInfo` を載せると、`senc` / `saiz` / `saio` を書き出し、`tenc` を持つ sample entry (`Encv` / `Enca`) と整合することを検査する。`SegmentMuxerOptions::pssh_boxes` で init segment の `pssh` を書ける。
- `Fmp4SegmentDemuxer` は demux した `Sample::encryption_info` に `SampleEncryptionInfo` を返す。init segment の `pssh_boxes()` で `pssh` を取得できる。

## CENC の仕様要点

### LOCMAF (§13)

- LOCMAF は scheme-agnostic である。保護スキームは tenc の `default_isProtected` と schm の `scheme_type` で示し、再構成 (§15.8) はスキームに依存しない。
- per-sample IV を使う scheme (cenc / cbc1 / cens) は `sencInitializationVector` (ID 9) を毎 chunk に明示的に運ぶ。LOCMAF は IV の導出や予測規則を定義しない。
- `cbcs` (AES-128-CBC のパターン暗号化) は tenc の `default_constant_IV` とパターン (`default_crypt_byte_block` / `default_skip_byte_block`) を CMAF Header で運ぶ。
- `cbcs` では `senc` に per-sample IV は現れない。`per_sample_IV_size` は 0、`sencInitializationVector` (ID 9) は空、`sencPerSampleIVSize` (ID 16) は 0 か省略である。再構成した `senc` は flags = `0x000002` を立て、subsample map を運ぶ。
- `senc` は field 9 / 11 / 13 / 15 / 16 で運ぶ。`saiz` / `saio` は運ばず、受信側が再構成する。`tenc` は CMAF Header にそのまま入る。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment `pssh`、`subs` は対象外である。KID の変更は fragment 境界に揃わなければならない (§4.1)。
- 保護されていない track が CENC の field を持つ chunk は拒否する (§10.4)。`aux_size` が 255 を超える chunk は拒否する (§15.8)。

### CMSF (§4)

- 保護 track は root の `contentProtections` を `contentProtectionRefIDs` で参照する。`contentProtectionRefIDs` がある track の content は CENC で暗号化されている (§4.1.2)。
- 保護 track の init data は `sinf` / `schm` / `schi` / `tenc` を含まなければならない (§4.2)。そのため、保護された LOCMAF の CMAF Header の sample entry は `Encv` / `Enca` になり、`shiguredo_mp4` の `Fmp4SegmentDemuxer` は sample entry をそのまま返す。

## 設計方針

### 保護 track の判定と購読対象

- カタログの `contentProtectionRefIDs` から保護 track を判別する。0470 の `MsfTrack::content_protection_ref_ids` を使う。
  - 0470 は対象 packaging を cmaf と locmaf に広げるため、LOCMAF の track でも同じフィールドが使える。
  - 0470 の完了前に本 issue を着手しない。前提が満たせない場合は実装を止め、リードに相談する。
- 保護された LOCMAF の track を購読対象に含める。0478 で入れた除外を外す。
  - 判定の根拠は、カタログの `contentProtectionRefIDs` と CMAF Header の tenc の `default_is_protected` の両方とする。片方だけが保護を示す場合は、カタログと init data が食い違っている。その track は購読対象から外し、英語の警告を 1 回だけ出す (CMSF §4.2 の MUST に反する publisher である)。
  - カタログが保護を示し、かつ `contentProtections` の `scheme` が `cenc` / `cbcs` のいずれかであることを確かめる。値域は 0470 が decode で検証しているため、ここでは取り出して使うだけにする。
  - `LocmafTrackDefaults::tenc` を CMAF Header の tenc から組み立てる。0478 では平文の track で `None` にしていた箇所である。
- 保護 track の再生は行わない。復号できないためである。購読は行うが、`frame_tx` へ復号済みフレームを送出しない。映像・音声のどちらも同じ扱いにする。
  - 判定は track 単位で 1 回だけ行い、英語のログで「保護 track のため再生しない (録画のみ)」と警告する。毎 Object で出さない。
  - デコーダは生成しない。復号器を作っても入力が暗号文なので意味がない。`build_stream_video_decoder` と `AudioDecoder::build` を呼ぶ経路に入る前に分岐させる。
  - 復号順の判定 (`VideoDecodeOrder`) と購読境界の判定 (`VideoDeliveryOrder`) は、録画の可否に関わらず既存のとおり行う。録画は 0478 と同じく境界の判定より前に行う。

### `LocmafChunk::cenc` から `SampleEncryptionInfo` への写像

- `LocmafChunk::reconstruct` が組み立てた chunk を `Fmp4SegmentDemuxer` で demux し、得た `Sample::encryption_info` をそのまま使う経路を第一候補とする。
  - 再構成した `senc` / `saiz` / `saio` を demux 側で解釈するため、LOCMAF の field と CENC box の対応を moq-sub 側で二重に実装しなくて済む。
  - constant IV の sample は `SampleEncryptionInfo::iv` が空になり、`constant_iv` が `None` になる (`tenc` の既定値を使う意味)。`Fmp4SegmentDemuxer` はこの正規化を行う。
- `LocmafChunk::cenc` から直接写像する経路も用意する場合は、次の対応にする。demux を経ない frame interface (0475 の `sample_byte_range` などの accessor) を使うときに必要になる。
  - `LocmafCenc::initialization_vectors` を `per_sample_iv_size` で区切って `iv` にする。`per_sample_iv_size` が 0 のときは空にする。
  - `LocmafCenc::subsample_map` を `SampleEncryptionInfo::subsamples` に写す。`counts[i]` の範囲で `bytes_of_clear_data` / `bytes_of_protected_data` を `Subsample` にする。
  - `kid` は `LocmafTencDefaults::default_kid` と同じ値なら `None` にする。LOCMAF の chunk 内で KID は変わらないため (§4.1)、常に `None` になる。`sgpd` / `sbgp` は書かない。
  - `constant_iv` は `cbcs` の constant IV track でだけ意味を持つ。`LocmafTencDefaults::default_constant_iv` と同じ値なら `None` にする。`shiguredo_mp4` の `Fmp4SegmentMuxer` は、`tenc` の既定値と同じ値を `None` に正規化する。
- 保護されていない track は `Sample.encryption_info` を `None` にする。`Fmp4SegmentMuxer` は保護されていない sample entry に暗号化情報が付くと拒否する。

### `tenc` の既定値

- `LocmafTrackDefaults::tenc` (`LocmafTencDefaults`) は `LocmafChunk::reconstruct` の入力としてだけ使う。0478 で組み立てた `LocmafTrackDefaults` に、CMAF Header の tenc から作った値を入れる。
- 録画に使う sample entry は、CMAF Header の sample entry (`Encv` / `Enca`) をそのまま使う。`LocmafTencDefaults` から `TencBox` を作り直さない。
  - 保護された LOCMAF の sample entry は `Encv` / `Enca` であり、`shiguredo_mp4` の `SampleEntry::Encv(encv_box)` / `SampleEntry::Enca(enca_box)` から `sinf_box.schi_box.tenc_box` を取り出せる。
  - 作り直すと、規則外の値 (将来追加される tenc version など) を落とす危険がある。`tenc` は CMAF Header にそのまま入っているので、元の box を引き継ぐのが正しい。
- `pssh` は CMAF Header の moov にある `pssh` を `Fmp4SegmentMuxer` の init segment に引き継ぐ。`SegmentMuxerOptions::pssh_boxes` に渡す。
  - カタログの `contentProtections` の `pssh` (Base64) も併せて使える。ただし CMSF §4.1.1.4.5 は「SHOULD」であり、publisher によっては無い。CMAF Header の `pssh` を第一とし、カタログの `pssh` は CMAF Header に無い system ID を補う場合だけ使う。
  - この補完を行うかは実装判断とする。行わない場合は、CMAF Header の `pssh` だけを引き継ぐことを決め、その旨をコードコメントと `docs/msf.md` に書く。

### `--mp4` 録画の出力形式

- CENC 付きの MP4 を書くため、保護された LOCMAF の track の録画出力を fragmented MP4 にする。
  - 現行の `Mp4FileMuxer` は非 fragmented MP4 を書き、暗号化 sample を拒否する。`Fmp4SegmentMuxer` は CENC に対応する。
  - `Recorder` に fragmented MP4 の書き出し経路を追加する。init segment (`init_segment_bytes`) を先頭に書き、group または chunk ごとに `create_media_segment_metadata` と mdat payload を書く。
  - 経路の切り替えは、録画対象の track のうち 1 つでも保護されていれば fragmented MP4 にする、という規則にする。同じ出力ファイルに非 fragmented と fragmented を混在させない。
  - この変更は保護 track の録画に必要な最小限に留める。非 fragmented MP4 の既存の経路 (平文の track だけを録画する場合) は変えない。
  - `Fmp4SegmentMuxer` は 1 track = 1 traf = 1 trun を前提とする。同じトラックの sample は `data_offset` の昇順で連続している必要がある。映像と音声を同じセグメントに書くこともできるが、その場合はトラック間で payload の配置を詰める必要がある。
  - 本 issue では、映像と音声を別々のセグメントとして書く。LOCMAF の chunk は track ごとに届くため、そのまま track 単位のセグメントにできる。`create_media_segment_metadata` に渡す `Sample` の `data_offset` は、セグメントの mdat payload 先頭からの相対位置である。既存の `Writer` が持つ「ファイル全体の絶対位置」とは基準が違うため、詰め替える。
- 保護された track の録画の完了条件は、出力した MP4 の `senc` / `saiz` / `saio` と `tenc` が入力と一致することである。`senc` の IV と subsample map、`saiz` の per-sample サイズ、`saio` の offset、`tenc` の既定値 (default_isProtected / per_sample_iv_size / KID / constant IV / パターン値) を demux で読み直して比べる。
- 保護 track は再生しないため、`frame_tx` へフレームを送出しない。録画だけを行う。これに伴い、次の 2 点を決めて実装する。
  - 映像 track が保護されている場合、録画器は映像の最初の keyframe を待ち続ける。復号しないので keyframe の判定に使う再構成済み sample は得られるが、そのままでは音声の待ちが解けない。録画器に映像 track の放棄を伝える経路を用意し、音声の待ちを解く。この経路は 0472 で cmaf の映像 track を対応外にしたときに使うものと同じである。
  - 片方の track だけが保護されている場合は、保護されていない track だけを録画する。片方だけを録画する出力は、再生できない sample を混ぜない分だけ扱いやすい。両方が保護されている場合は両方を録画する。

### ドキュメント

- `crates/moq-sub/README.md` に、保護された LOCMAF を録画できること、再生はできないこと、出力が fragmented MP4 になることを追記する。
- `docs/msf.md` の CMSF の節に、moq-sub の受信側の判断を追記する。保護 track を購読対象に含めること、再生しないこと、`senc` / `saiz` / `saio` と `tenc` をどう引き継ぐか、`pssh` の扱いである。

## 完了条件

- カタログの `contentProtectionRefIDs` と CMAF Header の tenc の両方から保護 track を判定できること。片方だけが保護を示す track を購読対象から外し、英語の警告を 1 回だけ出すこと。
- 保護された LOCMAF の track を購読し、`--mp4` で録画できること。
- 録画した MP4 を demux して、`senc` / `saiz` / `saio` と `tenc` が入力と一致すること。
  - constant IV (cbcs、`per_sample_iv_size` が 0) のケースを固定すること。
  - per-sample IV (cenc、`per_sample_iv_size` が 8 または 16) のケースを固定すること。
  - per-sample IV と subsample map の両方を持つケースと、subsample map を持たないケースを固定すること。
- 保護 track を再生しないこと。`frame_tx` へフレームが送出されず、デコーダが生成されないこと。
- 保護されていない track の録画が、0478 の経路から変わらないこと。
- 0477 の moq-pub で保護された LOCMAF を publish し、moq-sub で subscribe して録画する E2E テストを `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加すること。
- `crates/moq-sub/README.md` と `docs/msf.md` に上記を追記すること。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 範囲外

- CENC の復号と DRM のライセンス取得。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment `pssh`、`subs`。LOCMAF-02 §13.2 のとおり対象外であり、これらの source は素の cmaf packaging を使う。
- `cbcs` 以外のパターン暗号化 (cens) の追加対応。LOCMAF は scheme-agnostic であり、`shiguredo_mp4` が扱う範囲でそのまま通る。
