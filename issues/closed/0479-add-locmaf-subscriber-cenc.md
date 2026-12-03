# moq-sub の LOCMAF で CENC のメタデータを扱う

- Created: 2026-12-02
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

LOCMAF は CENC の per-sample メタデータを locmafHeader の field として運び、track の静的な暗号化既定値は CMAF Header の tenc に置く。0478 は平文の LOCMAF だけを扱うため、保護された LOCMAF の track は購読対象から外している。そのため、保護された LOCMAF を `--mp4` で録画できない。

本 issue では、保護された LOCMAF の track を購読し、CENC のメタデータを保持したまま MP4 出力へ引き継げるようにする。復号は範囲外とし、暗号化された sample をそのまま書く。

前提は 0470 / 0476 / 0477 / 0478 である。実装順は 0470 → 0476 → 0477 → 0478 → 0479 とする。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0470 | CMSF の Content Protection をカタログで扱う | 前提。`contentProtections` / `contentProtectionRefIDs` の型を使う。0470 の完了後に着手する |
| 0475 | カタログの `locmaf` packaging と Object codec | 実装済み (closed)。`LocmafCenc` / `LocmafTencDefaults` と `reconstruct` の senc / saiz / saio を使う |
| 0476 | moq-pub の LOCMAF 配信 | 未実装の前提。E2E テストの送信側に使う |
| 0477 | moq-pub の LOCMAF + CENC 配信 | 未実装の前提。E2E テストの送信側に使う。0477 は映像 (`Encv`) だけを配信する |
| 0478 | moq-sub の LOCMAF 購読 | 前提。LOCMAF の購読経路、sample entry の引き回し、`--mp4` 録画の経路を使う |
| 0479 (本 issue) | 保護された LOCMAF の購読と CENC メタデータの引き継ぎ | 保護 track の判定、`senc` / `saiz` / `saio` と `tenc` の保持、fragmented MP4 への書き出し |

## 現状

- 0478 の完了時点で、moq-sub は `locmaf` の track を購読できる。ただし `contentProtectionRefIDs` を持つ track は購読対象から外している。
- 0470 は未実装である。`src/msf.rs` の `MsfCatalog` / `MsfTrack` に `contentProtections` / `contentProtectionRefIDs` に当たるフィールドはまだない。完成すると `MsfTrack::content_protection_ref_ids` で保護 track を判別できる。0470 では対象 packaging を cmaf と locmaf に広げるため、LOCMAF の track でも同じフィールドを使える。
- 0475 で実装した `src/locmaf.rs` は、CENC の per-sample 情報を `LocmafCenc` として保持し、`reconstruct` で `senc` / `saiz` / `saio` を組み立てる。`LocmafTencDefaults` は `default_is_protected` / `default_per_sample_iv_size` / `default_constant_iv` / `default_kid` / `scheme_type` / パターン値を持つ。
- `crates/moq-sub/src/mp4.rs` の `Writer::append_sample` は `Sample` の `encryption_info` に `None` を渡す。`shiguredo_mp4` の `Mp4FileMuxer::append_sample` は `encryption_info` が `Some` の sample を拒否する ("Mp4FileMuxer does not support encrypted samples")。
  - `Mp4FileMuxer` は非 fragmented MP4 を書くため、sample 単位の暗号化情報を格納できない。CENC 付きの MP4 を書くには、`senc` / `saiz` / `saio` / `tenc` を fragmented MP4 として書く必要がある。
- `shiguredo_mp4` (2026.6.0-canary.3) の `Fmp4SegmentMuxer` は CENC に対応している。`Sample.encryption_info` に `boxes::SampleEncryptionInfo` を載せると、`senc` / `saiz` / `saio` を書き出し、`tenc` を持つ sample entry (`Encv` / `Enca`) と整合することを検査する。`SegmentMuxerOptions::pssh_boxes` で init segment の `pssh` を書ける。
- `Fmp4SegmentDemuxer` は demux した `Sample::encryption_info` に `boxes::SampleEncryptionInfo` を返す。init segment の `pssh_boxes()` で `pssh` を取得できる。`Fmp4FileDemuxer` は fragmented MP4 のファイル全体を扱え、`next_sample()` で `Sample::encryption_info` を返す。
- 現行の `Recorder` は `VideoSample` / `AudioSample` をメッセージで受け取り、`Writer` が `Mp4FileMuxer` へ書く。どちらの sample 型にも CENC 情報はなく、chunk / segment の境界情報も持たない。
- 0478 は composition offset (B フレーム) を対応外とし、0 でない sample を検出した track を対応外にして以後の Object を破棄する。0479 もこの規則をそのまま使う。

## CENC の仕様要点

### LOCMAF (§13)

- LOCMAF は scheme-agnostic である。保護スキームは tenc の `default_isProtected` と schm の `scheme_type` で示し、再構成 (§15.8) はスキームに依存しない。
- per-sample IV を使う scheme (cenc / cbc1 / cens) は `sencInitializationVector` (ID 9) を毎 chunk に明示的に運ぶ。LOCMAF は IV の導出や予測規則を定義しない。
- `cbcs` (AES-128-CBC のパターン暗号化) は tenc の `default_constant_IV` とパターン (`default_crypt_byte_block` / `default_skip_byte_block`) を CMAF Header で運ぶ。
- `cbcs` では `senc` に per-sample IV は現れない。`per_sample_IV_size` は 0、`sencInitializationVector` (ID 9) は空、`sencPerSampleIVSize` (ID 16) は 0 か省略である。
- 再構成した `senc` の flags は、effective な subsample map がある場合だけ `0x000002` になる。map がなく per-sample 補助情報もない場合 (cbcs の full-sample 暗号化 + constant IV) は、`senc` / `saiz` / `saio` の 3 box を出さない (§15.8)。
- `senc` は field 9 / 11 / 13 / 15 / 16 で運ぶ。`saiz` / `saio` は運ばず、受信側が再構成する。`tenc` は CMAF Header にそのまま入る。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment `pssh`、`subs` は対象外である。KID の変更は fragment 境界に揃えなければならない (§4.1)。
- 保護されていない track が CENC の field を持つ chunk は拒否する (§10.4)。`aux_size` が 255 を超える chunk は拒否する (§15.8)。

### CMSF (§4)

- 保護 track は root の `contentProtections` を `contentProtectionRefIDs` で参照する。`contentProtectionRefIDs` がある track の content は CENC で暗号化されている (§4.1.2)。この field が無い track は CENC で保護されていない。
- 保護 track の init data は `sinf` / `schm` / `schi` / `tenc` を含まなければならない (§4.2)。そのため、保護された LOCMAF の CMAF Header の sample entry は `Encv` / `Enca` になり、`shiguredo_mp4` の `Fmp4SegmentDemuxer` は sample entry をそのまま返す。
- `scheme` の許容値は `cenc` / `cbcs` だけである (§4.1.1.3)。
- `pssh` は Optional で、Widevine / PlayReady では SHOULD である (§4.1.1.4.5)。

## 設計方針

### 保護 track の判定と購読対象

- カタログの `contentProtectionRefIDs` から保護 track を判別する。0470 の `MsfTrack::content_protection_ref_ids` を使う。
  - 0470 の完了前に本 issue を着手しない。前提が満たせない場合は実装を止め、リードに相談する。
- 保護された LOCMAF の track を購読対象に含める。0478 で入れた除外のうち、外すのは `contentProtectionRefIDs` を見る条件だけである。version 不一致の除外は LOCMAF-02 §5 の MUST NOT を満たすために残す。
- 保護の判定は、カタログの `contentProtectionRefIDs` と CMAF Header の tenc の `default_is_protected` の両方で行う。片方だけが保護を示す track は、カタログと init data が食い違っているので購読対象から外し、英語の警告を 1 回だけ出す。
  - カタログが保護を示すのに init data が保護を示さない場合、CMSF §4.2 に反する。
  - init data が保護を示すのにカタログが保護を示さない場合、CMSF §4.1.2 に反する。
- `contentProtectionRefIDs` が指す entry の `scheme` と、CMAF Header の `schm.scheme_type` を比べる。一致しなければ購読対象から外し、英語の警告を 1 回だけ出す。複数の entry を参照する場合は、すべての `scheme` が同じで `schm` と一致することを要求する。
- 0478 の CMAF Header の前提検査を保護 track 用に広げる。
  - stsd の許可型に `Encv` / `Enca` を加える。内側の codec は `sinf_box.frma_box` から判定し、catalog の `codec` と照合する。
  - 保護 track は再生しないため、avcC / hvcC のパラメータセット検査は行わない。
  - trak が 1 つ、trex が 1 つで track_ID が一致する検査は平文と同じく行う。
- `LocmafTrackDefaults::tenc` を CMAF Header の `sinf` から組み立てる。0478 では平文の track で `None` にしていた箇所である。変換は 0477 と同じにする。
  - `default_is_protected` は `tenc.default_is_protected == 1` を `bool` にする (`TencBox` の decode が 0 / 1 以外を拒否する)。
  - `default_per_sample_iv_size` はそのまま写し、0 / 8 / 16 以外は英語のエラーにする。
  - `default_constant_iv` は `Option<Vec<u8>>` の `None` を空の `Vec` にする。
  - `default_kid` はそのまま写す。
  - `scheme_type` は `schm_box.scheme_type` から写す。tenc には無い。
  - `default_crypt_byte_block` / `default_skip_byte_block` は `Option<Uint<u8, 4>>` を `u8` にし、`None` は 0 にする。
- 保護されていない track は 0478 と同じく `tenc` を `None` にする。

### 再生しないための分岐

- 保護 track の再生は行わない。復号できないためである。購読は行うが、`frame_tx` へ復号済みフレームを送出しない。映像・音声のどちらも同じ扱いにする。
- デコーダは生成しない。分岐は次の 4 か所に入れる。保護フラグはカタログ解決時の `CatalogResolution` から `StreamTaskContext` と `RecorderSetup` まで運ぶ。
  - `decode_subgroup_video_group_mode` の `build_stream_video_decoder` より前
  - `deliver_video_fetch_response` の `build_stream_video_decoder` より前
  - `prepare_recorders_and_decoders` の `AudioDecoder::build` より前
  - `subscribe_video_track` の `decoder::build_video_decoder` プローブ。保護 track ではプローブを行わず、catalog の codec をそのまま受け入れる
- 再生しない判定は track 単位で 1 回だけ行い、英語のログで「保護 track のため再生しない」と警告する。毎 Object で出さない。
- 復号順の判定 (`VideoDecodeOrder`) と購読境界の判定 (`VideoDeliveryOrder`) は、録画の可否に関わらず既存のとおり行う。録画は既存の LOC 経路と同じく境界の判定より前に行う。

### `SampleEncryptionInfo` の取得

- `LocmafChunk::reconstruct` が組み立てた chunk を `Fmp4SegmentDemuxer` で demux し、得た `Sample::encryption_info` をそのまま録画に使う。直接写像の経路は設けない。
  - 再構成した `senc` / `saiz` / `saio` を demux 側で解釈するため、LOCMAF の field と CENC box の対応を moq-sub 側で二重に実装しなくて済む。
  - cbcs の full-sample 暗号化 + constant IV では、`LocmafChunk::cenc` は `None` になり `reconstruct` は 3 box を出さない。demux は `SampleEncryptionInfo` を `Some` (全フィールド空) で返す。この値をそのまま使う。
  - per-sample IV がある場合は `iv` が入り、subsample map がある場合は `subsamples` が入る。
- 保護されていない track は `Sample.encryption_info` を `None` にする。`Fmp4SegmentMuxer` は保護されていない sample entry に暗号化情報が付くと拒否する。

### `--mp4` 録画

- 録画する track は、購読している track のうち 0478 の対応外の規則で放棄されていないものすべてとする。保護の有無で録画対象を変えない。
  - 映像と音声の両方を購読していて、どちらも LOCMAF なら両方を録画する。片方だけが保護されている場合も両方を録画する (CMSF §5.2 の例と同じ形)。
  - 保護された track は暗号化された sample のまま録画する。再生はしない。
  - 0478 の composition offset の規則で放棄された track は録画しない。放棄は track 単位で 1 回だけ起きる。
- 録画形式は、録画する track に保護されたものが含まれる場合だけ fragmented MP4 にする。保護が 1 つも含まれない場合は、0478 の非 fragmented MP4 の経路をそのまま使う。
- fragmented MP4 の録画対象は LOCMAF の track に限る。録画する track に LOCMAF 以外 (`loc`) の track が混ざる場合、その track は fragmented 経路に載せられないため録画対象から外し、英語の警告を 1 回だけ出す。`select_track` は映像と音声を独立に選ぶため、`loc` の映像と保護された `locmaf` の音声が同時に購読され得る。
- 保護された track を含む録画は、chunk 単位で録画器へ渡す。既存の `VideoSample` / `AudioSample` は 1 sample 単位で chunk の境界を持たないため、次のメッセージを追加する。
  - `Message::FragmentedChunk { kind, timescale, samples: Vec<FragmentedSample> }`
  - `FragmentedSample { timestamp: u64, duration: u32, keyframe: bool, data: Vec<u8>, encryption_info: Option<SampleEncryptionInfo> }`
  - `timestamp` / `duration` / `timescale` はソースの CMAF chunk の値 (mdhd の timescale と trun の値) をそのまま使う。マイクロ秒への換算はしない。
  - `composition_time_offset` は持たない。0478 が 0 でない composition offset の track を対応外にするため、録画する track の値は常に 0 である。
- fragmented MP4 の書き出しは次の順序にする。`Fmp4SegmentMuxer::init_segment_bytes` は 1 回でも `create_media_segment_metadata` を呼ぶまで `EmptyTracks` を返すため、先に media segment の metadata を作る必要がある。
  - 録画する各 track の最初の chunk について `create_media_segment_metadata` を呼び、返った metadata と payload をバッファする。この呼び出しで track と sample entry が muxer に登録される。
  - 録画する全 track の最初の chunk が揃ったら `init_segment_bytes()` を呼び、init segment を書く。その後にバッファした media segment を順に書き、以降は chunk ごとに metadata と payload を書く。
  - 録画する track の最初の chunk が揃わないうちはファイルを書かない。`--mp4` の出力は、録画する全 track の最初の chunk が届いてから作られる。
- A/V の開始時刻は既存の `Mp4FileMuxer` 経路と同じ規則で揃える。
  - 録画する各 track の最初の chunk の先頭 sample の DTS をマイクロ秒に換算し、最小値を基準時刻にする。
  - 基準時刻より遅れて始まる track は、最初の sample の `duration` に「基準時刻との差をその track の timescale に換算した値」を加える。これで `Fmp4SegmentMuxer` が 0 から始める tfdt でも、track 間の相対時刻が保たれる。
  - 換算は u128 で中間計算し、`u32` の範囲を超える差は英語の警告を出して 0 にする (既存の `MAX_TRACK_START_OFFSET_US` と同じ扱い)。
- segment の粒度は 1 chunk = 1 media segment とする。映像と音声は別々の media segment として書く。`create_media_segment_metadata` に渡す `Sample` の `data_offset` は、その segment の mdat payload 先頭からの相対位置であり、`Writer` が持つファイル全体の絶対位置とは違うため、chunk 内で 0 から詰め直す。
- `mux::Sample` は次のように埋める。
  - `track_kind` は映像 / 音声、`timescale` は `FragmentedChunk` の値、`duration` は `FragmentedSample` の値にする。
  - `keyframe` / `composition_time_offset` (常に `None`) / `data_offset` / `data_size` を設定する。
  - `sample_entry` はその track の最初の sample にだけ `Some` で、CMAF Header の sample entry を載せる。
  - `encryption_info` は demux した `Sample::encryption_info` をそのまま載せる。保護された track では全 sample が `Some` になる。
- `pssh` は録画する track の CMAF Header の `pssh` を init segment に引き継ぐ。`MoovBox::pssh_boxes` を `SegmentMuxerOptions::pssh_boxes` に渡す。
  - 録画する track が複数ある場合は、各 CMAF Header の `pssh_boxes` の和集合にする。box の bytes (system_id / kids / data) が同一のものだけ重複を除き、順序は映像、音声の順にする。
  - カタログの `pssh` による補完は範囲外とし、その理由をコードコメントと `docs/msf.md` に書く。カタログの `pssh` は Base64 文字列であり、init segment の box と同一とは限らないため、init segment を正とする。
- 録画の変更対象は次のとおりである。
  - `Message` に `FragmentedChunk` を足し、`FragmentedSample` を追加する。
  - `VideoSample` / `AudioSample` には `encryption_info` を足さない。保護された track は `FragmentedChunk` 経路だけを通す。
  - `Setup` に `pssh_boxes: Vec<PsshBox>` と、fragmented を使うかのフラグを足す。
  - `Writer` に fragmented MP4 の書き出し経路を足す。`append_sample` は非 fragmented 経路専用のままにし、fragmented 経路では `create_media_segment_metadata` を使う。
  - `LOCMAF` の録画経路で、chunk の sample を `FragmentedChunk` に詰め替える。

### ドキュメント

- `crates/moq-sub/README.md` に、保護された LOCMAF を録画できること、再生はできないこと、保護 track を録画する場合だけ出力が fragmented MP4 になることを追記する。
- `docs/msf.md` の CMSF の節に、moq-sub の受信側の判断を追記する。保護 track を購読対象に含めること、再生しないこと、`senc` / `saiz` / `saio` と `tenc` をどう引き継ぐか、`pssh` は CMAF Header のものだけを引き継ぐことである。

## テスト

- 入力は `shiguredo_mp4` で組み立てた実際の CMAF Header と保護 chunk を使う (モックは使わない)。
  - カタログの `contentProtectionRefIDs` と tenc の両方が保護を示す track を購読できること。
  - 片方だけが保護を示す track が購読対象から外れ、警告が 1 回だけ出ること。
  - `scheme` と `schm.scheme_type` の不一致が購読対象から外れること。
  - `Encv` の CMAF Header が 0478 の前提検査を通り、内側の codec が `frma` から判定されること。
  - `tenc` の写像 (bool、IV サイズ、constant IV の `None` → 空、KID、scheme、パターン値の `None` → 0)。
- 録画のケースを次に分けて固定する。
  - per-sample IV (cenc、`per_sample_iv_size` が 8 と 16) と、subsample map あり / なし。
  - cbcs の constant IV で subsample map あり (3 box が出る) と、full-sample で map なし (3 box が出ない)。
  - 両方保護で両方を fragmented MP4 に録画するケース。
  - 片方保護 (映像だけ保護) で、どちらも LOCMAF の両方を fragmented MP4 に録画するケース。保護された映像は暗号化 sample のまま、音声は平文で書かれること。
  - 保護されていない track だけを録画する場合は、0478 の非 fragmented MP4 の経路になること。
  - 保護された 1 track だけを購読して録画するケース。
  - 両方保護で、映像と音声の CMAF Header に異なる `pssh` がある場合、init segment に和集合が入り、同一 box は重複しないこと。
  - 録画する track に `loc` の track が混ざる場合、その track が fragmented 録画の対象から外れ、英語の警告が 1 回だけ出ること。
- 録画した MP4 は `Fmp4FileDemuxer` で読み、次を確かめる。
  - `Sample::encryption_info` の `iv` / `subsamples` / `kid` / `constant_iv` が、元の chunk を demux した値と同じであること。補助情報なしのケースは、入力と出力のどちらも `Some` (全フィールド空) になることを確かめる。
  - 平文の track は `encryption_info` が `None` であること。
  - `Sample::sample_entry` の `Encv` / `Enca` の `tenc` が、入力の `tenc` と同じであること。
  - init segment の `pssh_boxes()` が、入力の CMAF Header の `pssh` の和集合と同じであること。
  - `senc` / `saiz` / `saio` の box 単位の一致は求めない。box の順序と `saiz` の表現は muxer と LOCMAF の canonical 形で異なり、`saio` の offset は moof 内の配置に依存するためである。
- 保護 track を再生しないこと。`frame_tx` へフレームが送出されず、`build_stream_video_decoder` / `AudioDecoder::build` / `decoder::build_video_decoder` プローブが呼ばれないこと。
- 録画する track に保護が 1 つも含まれない場合、保護されていない track の録画が 0478 の経路から変わらないこと。
- 0477 の moq-pub で保護された LOCMAF を publish し、moq-sub で subscribe して録画する E2E テストを `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加する。0477 は映像 (`Encv`) だけを配信するため、E2E で確認できるのは保護された映像だけである。

## 完了条件

- カタログの `contentProtectionRefIDs` と CMAF Header の tenc の両方から保護 track を判定できること。片方だけが保護を示す track、および `scheme` と `schm.scheme_type` が一致しない track を購読対象から外し、英語の警告を 1 回だけ出すこと。
- 0478 の CMAF Header の前提検査が `Encv` / `Enca` を受け入れ、内側の codec を `frma` から判定すること。保護 track では avcC / hvcC のパラメータセット検査を行わないこと。version 不一致の除外は 0478 のまま残ること。
- `LocmafTencDefaults` が `tenc` の `default_is_protected` / `default_per_sample_iv_size` / `default_kid` / `default_crypt_byte_block` / `default_skip_byte_block` と `schm` の `scheme_type` を写し、`default_constant_iv` の `None` を空の `Vec` にしていること。
- 保護された LOCMAF の track を購読し、`--mp4` で録画できること。
- 録画した MP4 を `Fmp4FileDemuxer` で読み、`Sample::encryption_info` の `iv` / `subsamples` / `kid` / `constant_iv` と sample entry の `tenc` が入力と同じであること。
  - constant IV (cbcs、`per_sample_iv_size` が 0) で subsample map あり / なしの両方を固定すること。
  - per-sample IV (cenc、`per_sample_iv_size` が 8 または 16) で subsample map あり / なしの両方を固定すること。
- 録画形式が、録画する track に保護が含まれる場合だけ fragmented MP4 になること。保護が含まれない場合は 0478 の非 fragmented MP4 のままであること。
- 両方保護で両方を録画できること。片方だけ保護されていて、どちらも LOCMAF の場合も両方を録画し、保護された track は暗号化 sample のまま、保護されていない track は平文で書かれること。保護された 1 track だけを購読している場合も録画できること。
- fragmented MP4 の init segment に、録画する track の CMAF Header の `pssh` の和集合が入っていること。同一 box は重複せず、カタログの `pssh` は使わないこと。
- fragmented 録画で `loc` の track が混ざる場合、その track が録画対象から外れること。
- 保護 track を再生しないこと。`frame_tx` へフレームが送出されず、`build_stream_video_decoder` / `AudioDecoder::build` / `decoder::build_video_decoder` プローブが呼ばれないこと。
- 録画する track に保護が 1 つも含まれない場合、保護されていない track の録画が 0478 の経路から変わらないこと。
- 0477 の moq-pub で保護された LOCMAF を publish し、moq-sub で subscribe して録画する E2E テストを `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加すること。
- 上記を単体テストで固定し、`crates/moq-sub/README.md` と `docs/msf.md` に方針を追記すること。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 範囲外

- CENC の復号と DRM のライセンス取得。
- `sgpd` / `sbgp` による chunk 内の KID 変更、per-fragment `pssh`、`subs`。LOCMAF-02 §13.2 のとおり対象外であり、これらの source は素の cmaf packaging を使う。
- `cenc` / `cbcs` 以外の scheme (`cbc1` / `cens`)。CMSF-01 §4.1.1.3 の許容値にないため、カタログの decode の段階で 0470 が拒否する。本 issue では追加対応しない。
- カタログの `pssh` による init segment の補完。CMAF Header の `pssh` を正とする。
- 0 でない composition offset を持つ track。0478 の規則で対応外になり、録画されない。

## 解決方法

moq-sub で保護された LOCMAF の track を購読し、CENC のメタデータを保持したまま fragmented MP4 へ録画できるようにした。復号は行わない。

- `select_track` から `contentProtectionRefIDs` の除外を外し、保護判定を呼び出し側に移した。カタログの `contentProtectionRefIDs` と CMAF Header の `tenc` / `schm` の両方で保護を判定し、片方だけの保護と scheme の不一致は警告つきで購読対象から外す
- `decode_init_segment` で `Encv` / `Enca` を受理し、`frma` から内側の codec を判定してカタログの codec と照合する。`sinf` / `schm` / `schi` / `tenc` から `LocmafTencDefaults` を組み立て、保護された track では avcC / hvcC のパラメータセットを検査しない
- 再構成した CMAF chunk を demux した `Sample::encryption_info` を `LocmafSample` に保持し、録画へ引き継ぐ。`senc` / `saiz` / `saio` の再構成は `LocmafChunk::reconstruct` に任せる
- 保護された track を含む録画だけ fragmented MP4 に切り替え、`Fmp4SegmentMuxer` と `SegmentMuxerOptions::pssh_boxes` で `tenc` 付きの sample entry と `pssh` を書く。全 track の最初の chunk が揃うまでファイルを作らず、待ち続けて上限に達した場合は欠落した track を持つ録画を作らずに失敗させる
- 録画する track の CMAF Header の `pssh` を映像、音声の順に和集合にして init segment へ書く。カタログの `pssh` は使わず、CMAF Header を正とする
- fragmented 録画では `loc` の track を録画対象から外す。保護された track は復号も再生もせず、映像と音声のデコーダを作らない
- 保持した chunk を track ごとに DTS の昇順へ並べ替えてから書き、到着順の逆転で tfdt がソースと逆転しないようにした
- 実 fMP4・実録画器・`Fmp4FileDemuxer` を使う単体テストと、moq-pub の保護 LOCMAF 配信を送信側に使う `#[ignore]` 付きの E2E テストを追加した
