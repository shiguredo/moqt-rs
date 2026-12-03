# moq-pub の LOCMAF 音声配信に対応する

- Created: 2026-12-03
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

moq-pub の LOCMAF 配信は映像 track だけを対象にしている。音声 track は LOC packaging のままなので、LOCMAF の音声 track を配信できない。moq-sub の LOCMAF 購読は音声 track を対象にするが、publisher 側に音声の LOCMAF 配信がないため、音声の LOCMAF 経路を E2E で確認できない。

本 issue では、moq-pub が平文の CMAF 音声 track を LOCMAF で配信できるようにする。音声の CENC は後続 issue (0481) で扱う。実装順は 0476 → 0478 → 本 issue とする。E2E の購読側に 0478 が必要なためである。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0475 | カタログの `locmaf` packaging と Object codec | 実装済み (closed)。`MsfPackaging::Locmaf` / `LocmafTrackDefaults` / `LOCMAF_VERSION` を使う |
| 0476 | moq-pub の LOCMAF 配信 (映像) | 未実装の前提。入力の走査、catalog の packaging / init segment、LOCMAF の送出経路を再利用する |
| 0477 | moq-pub の LOCMAF + CENC 配信 (映像) | 本 issue では扱わない |
| 0478 | moq-sub の LOCMAF 購読 | 未実装の前提。E2E の購読側に使う |
| 0479 | moq-sub の LOCMAF + CENC 購読 | 本 issue では扱わない |
| 0480 (本 issue) | moq-pub の LOCMAF 音声配信 | 平文の音声 track の配信 |
| 0481 | moq-pub の LOCMAF + CENC 音声配信 | 後続 issue。本 issue では扱わない |

## 現状

- `crates/moq-pub/src/pipeline.rs` の `prepare_inputs` が開く入力は、`--input-mp4` の `Mp4VideoReader` と `--input-mp4-reencode` の `Mp4ReencodeReader` の 2 つだけである。`Mp4ReencodeReader` は音声をデコードした PCM を渡すため、パイプラインへエンコード済みの音声 sample を直接渡す入力はない。
- `crates/moq-pub/src/pipeline.rs` の `AudioInput` は `Raw` と `Reencode` の 2 つで、エンコード済みの音声 chunk を運ぶ値がない。音声は `send_audio_object` が `config.audio_datagram` で datagram と subgroup を切り替え、1 音声フレーム = 1 Object = 1 Group で送っている。
- `crates/moq-pub/src/pipeline.rs` の `CatalogAudioTrack` は codec / samplerate / channel_config / bitrate / audio_config_in_objects だけを持ち、packaging と init segment を持たない。映像の LOCMAF 配信は同じ欄を `CatalogVideoTrack` に足す。
- `src/msf/catalog_builder.rs` の `build_catalog` は音声 track を常に `MsfPackaging::Loc` で作り、`audio_config_in_objects` が真なら object-property の initRef を載せる。`AudioTrackParams` に packaging と init segment を渡す経路はない。
- `src/locmaf.rs` の `LocmafTrackDefaults` は `handler_type` を持ち、`LocmafChunk::reconstruct` の canonical trun version は、負の composition time offset があれば 1、なければ handler type が `vide` で `has_edit_list` でない場合に 1、それ以外は 0 である。音声 track は `handler_type = soun` で扱える。
- `shiguredo_mp4` 2026.6.0-canary.3 の `codec_string::from_sample_entry` は `Opus` と `mp4a` を扱う。`Opus` は 4CC の `Opus` を返し、`mp4a` は `mp4a.40.2` のような文字列を返す。
- `MoovBox` の `trak_boxes` / `mvex_box.trex_boxes`、`TrakBox` の `tkhd_box` / `mdia_box` / `edts_box`、`StsdBox` の `entries` から、`LocmafTrackDefaults` と sample entry を取れる。
- `crates/moq-pub/src/mp4.rs` の `max_bitrate_kbps` は、1 秒窓の最大ビットレートを kbps に切り上げる。`--input-mp4` のカタログ bitrate はこの値を使っている。
- 映像の LOCMAF 配信は 1 track (handler `vide`) だけを受け付けて音声を配信しない。2 track の入力は後続 issue としている。

## 設計方針

### 入力経路

- `--input-cmaf-audio <PATH>` を追加する。PATH は 1 つの fMP4 で、先頭の `ftyp` + `moov` を init segment、以降の `moof` + `mdat` を media segment として読む。走査と segment の区切りは映像の `--input-cmaf` と同じにし、`styp` で区切り、`styp` が無ければ init segment の直後から末尾までを 1 segment として扱い、末尾に達したら先頭へ戻る。
- LOCMAF-02 §4.1 / §6 は moov の trak を 1 つに制限するため、映像と音声を 1 つの moov で運べない。track ごとにファイルを分け、`--input-cmaf` は映像、`--input-cmaf-audio` は音声を受け取る。
- `--input-cmaf-audio` だけを指定したときは音声だけを配信する。`Config::video_enabled` を偽にし、映像キャプチャも映像エンコーダも開かない (`--no-video` は不要)。`--input-cmaf` と併用したときは、別々のファイルから映像と音声を 1 つのカタログで配信する。これが映像の LOCMAF 配信が後続 issue とした 2 track の入力である。
- `--input-cmaf-audio` と `--input-mp4` / `--input-mp4-reencode` は併用できない。`--input-cmaf` との併用は認める。`--no-audio` は `--input-cmaf-audio` と併用できない。`--no-video` は `--input-cmaf` を併用しなければ受理する。
- `0471` の `--packaging` が入った後は、`--input-cmaf-audio` も packaging を `locmaf` に固定する。`--packaging` の明示指定は `--input-cmaf` と同じく英語のエラーにする。0471 の「`--input-cmaf` だけが locmaf を選ぶ」の記述は、`--input-cmaf-audio` を含む形に更新する。
- 0476 が `--input-cmaf` 単独で適用する一律の警告・無視規則は、`--input-cmaf-audio` との併用時には適用しない。代わりに次の個別規則にする。
  - `--audio-subgroup`: 受理するが no-op (LOCMAF の音声は常に subgroup 配送)。
  - `--audio-codec`: 明示指定はエラー (codec は sample entry から決まる)。
  - `--stream-mapping`: 明示指定はエラー (LOCMAF は `streamMapping` を定義しない)。
  - `--audio-bitrate` / `--audio-device-id` / `--audio-redundancy` / `--datagram-max-size` / `--device-id` / `--fake-capture-device`: 警告して無視する。
  - 音声だけを配信するときの映像エンコーダ向けオプション (`--video-codec` / `--width` / `--height` / `--fps` / `--bitrate` / `--gop-duration`): 警告して無視する。
- `--input-cmaf-audio` のときは `Config::audio_datagram` を偽にし、datagram の音声経路を使わない。`--input-cmaf` と併用したときも音声は subgroup 配送にする。
- 映像の LOCMAF 配信が追加するリーダー / `VideoInput::Locmaf` / track ごとの状態の名前と構造は、本 issue の実装時点のコードに合わせる (実装時に確認する)。入力の走査で共通化できる部分は共通化する。

### CMAF Header と `LocmafTrackDefaults`

- init segment の bytes から `BoxHeader` で `moov` を切り出し、`MoovBox::decode` に渡す。同じ bytes を `Fmp4SegmentDemuxer::handle_init_segment` にも渡し、初期化済みの demuxer を保持する。
- 次の前提を確かめる。満たさない入力は英語のエラーで起動を失敗させる。
  - `trak_boxes` が 1 つで、`mdia_box.hdlr_box.handler_type` が `soun` である。
  - `mvex_box.trex_boxes` が 1 つで、`trex_box.track_id` が `tkhd_box.track_id` と一致する。
  - `stsd_box.entries` が 1 つで、`SampleEntry::Opus` か `SampleEntry::Mp4a` である。`Enca` (保護 sample entry) は CENC が範囲外なので拒否する。
- `LocmafTrackDefaults` を組み立てる。`track_id` は `tkhd_box.track_id`、`timescale` は `mdhd_box.timescale`、`handler_type` は `hdlr_box.handler_type`、`has_edit_list` は `edts_box` の `elst_box` の有無 (edts の有無ではない)、`trex` は `mvex_box.trex_boxes`、`tenc` は `None` にする。
- sample entry からカタログ用の値を取る。
  - codec は `codec_string::from_sample_entry` で作り、`Opus` の 4CC は登録名 `opus` に正規化する。`mp4a` は返った `mp4a.40.2` などをそのまま使う。
  - samplerate は sample entry の `AudioSampleEntryFields::samplerate` の整数部、channelConfig は `channelcount` の 10 進表記にする。Opus は sample entry の samplerate が 48000 固定であり、`dOps.output_channel_count` と `channelcount` の一致を要求する (実装判断。`refs/` に Opus-in-ISOBMFF の一次資料がないため、既存の moq-sub の録画と同じ扱いに揃える)。
  - samplerate または channelcount が 0 の入力は英語のエラーにする。
- `--input-cmaf-audio` の入力検証として、init segment の後に `ftyp` / `moov` が現れないこと、segment 先頭 chunk の先頭 sample がキーフレームであることも確かめる (映像と同じ規則)。

### カタログ

- 0476 が `AudioTrackParams` / `CatalogAudioTrack` に足す packaging と init segment の欄に、音声の値を設定する。本 issue では欄を追加しない。0476 の完了時点で音声側の欄が存在しない場合は、0476 に欄とテストを追加してから本 issue を実装する。`CatalogContext` は音声の packaging と init segment を保持し、`json()` の組み立て時に `build_catalog_json` へ渡す。
- `build_catalog` の locmaf の分岐を音声にも広げる。
  - `MsfTrack::new(..., MsfPackaging::Locmaf, true)` で作り、`packagingMetadata` を `version={LOCMAF_VERSION}` にする。`streamMapping` は載せない。
  - `audio_config_in_objects` は使わず、object-property の initRef を載せない。codec 設定は CMAF Header の sample entry に含まれ、initRef の inline entry で届く。
  - type `inline` の initDataList entry を 1 つ作り、`data` に init segment を Base64 にした値を入れ、track の `initRef` から指す。entry の id は映像の inline entry と重複しない値 (例: `audio-cmaf-header`) にする。
- `codec` / `samplerate` / `channelConfig` / `bitrate` / `role` / `renderGroup` / `targetLatency` / `namespace` / `authInfo` は loc の音声 track と同じく載せる。`framerate` / `maxGopDuration` / `maxGroupDuration` は音声では載せない。
- `bitrate` は入力の全 sample から `max_bitrate_kbps` で 1 秒窓の最大ビットレートを求め、kbps に切り上げた値にする。`--audio-bitrate` は使わない。
- カタログの JSON が `packaging: "locmaf"` / `packagingMetadata: "version=0.4"` / inline の initRef を持ち、`MsfCatalog` の encode / decode で往復できることを固定する。loc の音声カタログが変わらないことも固定する。

### chunk の組み立てと送出

- 映像の LOCMAF 入力の走査を音声でも使う。音声専用のリーダーに切り出し、`AudioInput::Locmaf` を追加して、`LocmafChunk` か rawBoxes の bytes と、group を開始するかを運ぶ。
- 各 chunk の `Sample` から `LocmafChunk` を作る。`sample_count` / `sample_sizes` / `sample_durations` / `composition_time_offsets` / `mdat_payload` は demux した sample から作り、`sample_flags` / `sample_description_index` は trun / tfhd / trex から解決する (映像と同じ規則)。
- `base_media_decode_time` は先頭 sample の DTS、`sequence_number` は `MoofBox::decode` で読んだ mfhd、`cenc` は `None` にする。
- `LocmafGroupState` を音声 track ごとに持ち、group の最初の moof を持つ Object は `encode_full`、以降は `encode_delta` で組み立てる。segment の境界で state を作り直す。`ChunkMismatch` と rawBoxes の直後も full に戻す (映像と同じ規則)。
- Group ID は `group_id::allocate_initial_group_id` / `group_id::next_group_id` で払い出し、Object ID は group 内で 0 から 1 ずつ増やす。
- group ごとに `SubgroupWriter` を 1 本開き、`SubgroupIdMode::Zero` と `has_properties: false` を渡す。`write_object` には空の `LocProperties` を渡す。音声の datagram 経路 (`DatagramWriter` / `send_audio_datagram`) は使わない。
- 音声の `deliver_audio_chunk` / `flush_audio_fade` / `send_audio_object` は通さず、音声エンコーダも作らない。`prepare_audio_encoder` は `--input-cmaf-audio` のときエンコーダを作らない。
- 受信 SUBSCRIBE の音声経路は、現行の `send_audio_to_peer_subscriptions` が Object ごとに writer を開き、LOC property を組み立て直す。LOCMAF ではこれを分岐し、peer ごとに group 単位の `SubgroupWriter` を保持して、group 内の全 Object を同じ subgroup stream に載せる。LOC Properties は組み立てない。1 group の全 Object を単一 subgroup に載せる MUST (LOCMAF-02 §3) を守るためである。
- 組み立てた bytes は、PUBLISH、受信 SUBSCRIBE の購読者、`media_cache` (FETCH 応答) で同じものを使う。LOCMAF の Object は Properties を載せないため、`media_cache` には `has_properties: false` の経路で保持する (映像の変更を音声にも適用する)。
- LOCMAF の Object には LOC property を載せないため、TIMESTAMP / TIMESCALE も載らない。音声 track は `TimestampKind::MediaTime` のトラックとして扱い、sample の DTS は tfdt と trun から求める。publisher は入力の tfdt / trun の値を壁時計へ換算せず、受信側もこの DTS を `TimestampKind::MediaTime` として扱う。

### 映像と音声を併用するときの時間軸

- `--input-cmaf` と `--input-cmaf-audio` は別ファイルである。2 つのファイルは、同じ時間原点 (先頭 tfdt) と同じ timescale を持ち、同じ周回長で先頭へ戻ることを前提にする。満たさない入力の A/V 同期は保証しない。
- 先頭 tfdt の差が 1 秒以上ある場合は、英語の警告を 1 回出す。入力の責任で揃えることを促すためである。
- 映像 + 音声の E2E では、先頭 sample の PTS 差が 1 秒未満であることを確かめる。

## テスト

- 単体テストの入力は `Fmp4SegmentMuxer` で組み立てた実際の fMP4 とし、モックは使わない。Opus と mp4a の両方を用意する。
  - `--input-cmaf-audio` の走査で init segment と media segment が切り出せること、`styp` の有無、周回の境界で group が切れること。
  - `LocmafTrackDefaults` の組み立て (elst あり / edts あり elst なし / どちらもなし)、stsd entry、codec 文字列 (`opus` / `mp4a.40.2`)、samplerate / channelConfig。
  - 負の composition time offset を持つ音声 sample で trun version が 1 になり、そうでなければ `soun` の track は elst の有無にかかわらず 0 になること。
  - segment の分割と group 境界、full → delta の列、`LocmafChunk` の組み立て、`LocmafObject::decode` → `LocmafGroupState::apply` → `LocmafChunk::reconstruct` → `Fmp4SegmentDemuxer` で入力 sample と一致すること。
  - rawBoxes Object と、その直後に full へ戻ること。
  - `encode_delta` が `ChunkMismatch` を返した後の chunk が full header で組まれること。
  - segment 先頭 chunk の先頭 sample が keyframe でない入力、samplerate または channelcount が 0 の入力が英語のエラーになること。
  - カタログの JSON が `locmaf` / `version=0.4` / inline initRef / codec / samplerate / channelConfig / bitrate を持ち、`streamMapping` と object-property entry を持たないこと。`MsfCatalog` の encode / decode で往復できること。
  - 入力の前提違反 (trak が複数、handler が `soun` でない、stsd の entry が複数、trex がない、trex の track_id が一致しない、保護 sample entry、init segment の後の ftyp / moov) が英語のエラーになること。
  - CLI のエラーと警告 (入力経路の節に挙げたもの) を固定する。
  - PUBLISH、受信 SUBSCRIBE、`media_cache` (FETCH) の 3 経路で、同じ Location の bytes が一致し、すべて `has_properties: false` であること。受信 SUBSCRIBE では peer ごとに group 単位の writer が使われること。
- `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きの E2E テストを追加する。
  - 音声の入力 fMP4 は、テスト内で `shiguredo_mp4` の `Fmp4SegmentMuxer` と Opus エンコーダで組み立てる。`e2e-tests` の dev-dependencies に `shiguredo_mp4` / `shiguredo_opus` を追加する。
  - `--input-cmaf-audio` と `--no-video` で音声だけを publish し、moq-sub で subscribe して `TimestampKind::MediaTime` の音声フレームが届き、`--mp4` に録画されることを確認する。壁時計の遅延は測らない。
  - `--input-cmaf` と `--input-cmaf-audio` を併用した映像 + 音声の E2E は、映像の E2E の入力生成と組み合わせて追加する。このテストは 0476 / 0478 / 本 issue が実装済みであることを前提にし、先頭 sample の PTS 差が 1 秒未満であることも確かめる。

## 完了条件

- `--input-cmaf-audio <PATH>` で平文の音声 fMP4 を読み、`locmaf` packaging の音声 track を配信できること。`--input-cmaf` と併用したときは映像と音声の 2 track を 1 つのカタログで配信できること。
- 1 group = 1 CMAF segment、1 Object = 1 CMAF chunk として配信され、group の全 Object が単一 subgroup に載り、datagram を使わないこと。group の最初の moof を持つ Object が full header、以降が delta header で、segment が変わったら full に戻ること。
  - segment 先頭 chunk の先頭 sample が keyframe でない入力は英語のエラーになること。
  - `encode_delta` の `ChunkMismatch` の後の chunk は full header になること。
- CMAF Header の前提 (trak 1 つ、handler `soun`、stsd entry 1 つ、trex 1 つで track_ID 一致、elst の有無) を満たさない入力が英語のエラーで拒否されること。`Opus` / `mp4a` を受け付け、`Enca` を拒否すること。samplerate または channelcount が 0 の入力も英語のエラーになること。
- カタログが `packaging: "locmaf"` / `packagingMetadata: "version=0.4"` / inline の initRef / codec / samplerate / channelConfig / bitrate を持ち、`MsfCatalog` の encode / decode で往復できること。`streamMapping` と object-property entry を持たず、`framerate` / `maxGopDuration` / `maxGroupDuration` を持たないこと。
- `audio_config_in_objects` を使わず、Audio Config を Object property で送らないこと。codec 設定は CMAF Header の sample entry から取ること。
- `--input-cmaf-audio` の入力検証 (trak 1 つ、handler `soun`、moov の前提、init segment の後の ftyp / moov、保護 sample entry) が英語のエラーになること。
- `--input-cmaf-audio` と `--input-mp4` / `--input-mp4-reencode` の併用、`--no-audio`、`--audio-codec`、`--stream-mapping` がエラーになること。
- `--audio-bitrate` / `--audio-device-id` / `--audio-redundancy` / `--datagram-max-size` / `--device-id` / `--fake-capture-device` / 映像エンコーダ向けオプションが警告され、`--audio-subgroup` が受理されること。
- `--input-cmaf-audio` 単独では映像キャプチャと映像エンコーダを開かないこと。0471 の `--packaging` がある場合は、`--input-cmaf-audio` と `--packaging` の明示指定がエラーになること。
- 音声の datagram 経路を使わず、`deliver_audio_chunk` / `flush_audio_fade` を通らないこと。音声エンコーダを作らないこと。
- PUBLISH、受信 SUBSCRIBE、FETCH 応答で同じ bytes が使われること。`media_cache` の Properties の有無が LOCMAF に合うこと。受信 SUBSCRIBE の音声も、peer ごとに group 単位の writer で単一 subgroup に載ること。
- テスト節に挙げた単体テストと E2E テストを追加し、含めて `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。
- `crates/moq-pub/README.md` に `--input-cmaf-audio` の説明と入力の前提 (単一 trak、Opus / mp4a、styp ごとの group) を追記すること。

## 範囲外

- 音声の CENC (保護された sample entry `Enca`、`LocmafCenc`、`tenc`)。後続 issue で扱う。
- 映像と音声を 1 つの fMP4 で受け取る入力。LOCMAF-02 §4.1 が moov の trak を 1 つに制限するため、track ごとにファイルを分ける。
- 映像 track の LOCMAF 配信。映像の issue で扱う。
- 音声の再エンコード。`--audio-codec` / `--audio-bitrate` による変換はしない。
- CMAF Header の途中変更 (sample entry の差し替え) と、映像の Group 長と音声の Group 長の一致。後者は LOCMAF-02 §3 が "typically" とするだけで MUST ではない。

## 解決方法

moq-pub が平文の CMAF 音声 track を LOCMAF packaging で配信できるようにした。

- `--input-cmaf-audio <PATH>` を追加し、fMP4 の走査・chunk の組み立て・実時間ペーシングを映像の `--input-cmaf` と共通化した (`CmafKind` で track 種別を切り替える)。音声は handler `soun`、stsd の entry が 1 つ (`Opus` / `mp4a`)、track_ID の一致する trex を要求し、samplerate / channelcount が 0 の入力と保護された sample entry を英語のエラーで拒否する
- 音声のカタログを `packaging: "locmaf"` / `packagingMetadata: "version=0.4"` / inline の initRef / `bitrate` にし、`streamMapping` と object-property の entry を持たない。Audio Config を Object property で送らない
- 1 segment = 1 Group、1 chunk = 1 Object、Subgroup 0、Properties なしで送出し、group の先頭と `ChunkMismatch` の後と rawBoxes の直後は full header にする。PUBLISH、受信 SUBSCRIBE、`media_cache` で同じ bytes を使う
- `--input-cmaf` と併用すると 2 track を 1 つのカタログで配信する。併用時は 2 つの入力の先頭 tfdt の差を検査して警告する
- CLI は `--input-cmaf-audio` 単独のとき映像のキャプチャとエンコーダを開かず、`--input-mp4` / `--input-mp4-reencode` / `--no-audio` / `--audio-codec` / 明示 `--stream-mapping` との併用をエラーにする。入力から決まるオプションは警告して無視する
- 購読者の stream reset では音声の writer と group 状態を手放し、次の group から開き直す。writer の終端失敗は session 終了に伴うものだけを握りつぶす
- 実 fMP4 を使う単体テストと、moq-sub の LOCMAF 購読を購読側に使う `#[ignore]` 付きの E2E テスト (音声のみ / 映像と音声) を追加した
