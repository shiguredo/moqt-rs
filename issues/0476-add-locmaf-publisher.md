# moq-pub の LOCMAF 配信に対応する

- Created: 2026-12-02
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

moq-pub は `loc` packaging の track しか配信できない。そのため、LOCMAF の購読側 (0478) を動かすには、LOCMAF の publisher が別途必要になる。本 issue では、moq-pub が `locmaf` packaging で CMAF chunk を MOQT Object として配信できるようにする。

LOCMAF 対応は複数の issue に分ける。本 issue は平文の CMAF だけを担当し、CENC は 0477 で扱う。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0475 | カタログの `locmaf` packaging と Object codec | 実装済み (closed)。`LocmafObject` / `LocmafGroupState` / `LocmafTrackDefaults` を使う |
| 0471 | moq-pub の cmaf 配信 | open で未実装。本 issue と同じ packaging / init segment の配管を必要とする。本 issue で先に配管を実装し、0471 はそれを再利用する |
| 0476 (本 issue) | moq-pub の LOCMAF 配信 | 平文の CMAF chunk の配信 |
| 0477 | moq-pub の LOCMAF + CENC 配信 | 本 issue の上に CENC を載せる |
| 0478 / 0479 | moq-sub の LOCMAF 購読 / CENC | 本 issue の Object を購読する側 |

## 現状

- `src/msf/catalog_builder.rs` の `build_catalog` は、映像 / 音声とも `MsfPackaging::Loc` を固定で作る。`VideoTrackParams` / `AudioTrackParams` に packaging を選ぶ欄はなく、`build_catalog_json` も packaging を受け取らない。
  - `VideoTrackParams` は `packagingMetadata` に `streamMapping` を必ず載せ、`video_config_in_objects` が真なら type `object-property` の initDataList entry を指す initRef を載せる。
  - `AudioTrackParams` は `audio_config_in_objects` が真なら同じく object-property の initRef を載せる。
  - `MsfTrack::init_ref` は track ごとに 1 つだけである。
- `crates/moq-pub/src/pipeline.rs` の `CatalogContext` は namespace / track 名 / 同期用メタデータ / 映像・音声の値だけを持ち、init segment を持たない。`CatalogVideoTrack` / `CatalogAudioTrack` にも packaging と init segment の欄はない。
- `crates/moq-pub/src/pipeline.rs` の `prepare_inputs` が開く入力は、`--input-mp4` の `Mp4VideoReader` と `--input-mp4-reencode` の `Mp4ReencodeReader` の 2 つだけである。入力タスクが渡す値は `VideoInput::Raw` / `VideoInput::Encoded` / `VideoInput::Reencode` と `AudioInput::Raw` / `AudioInput::Reencode` である。
- `crates/moq-pub/src/mp4.rs` の `Mp4VideoReader` は MP4 ファイルの sample を渡すだけで、moof / mdat は扱わない。CMAF chunk を入力する経路は存在しない。
- Object payload は LOC property 前提である。`build_video_loc_properties` / `build_audio_loc_properties` が LOC property を組み立て、`SubgroupWriter::new` には `has_properties: true` を渡している。
  - `crates/moq-pub/src/catalog.rs` の `publish_catalog_object` は `has_properties: false` を渡すため Properties Length は載らない。
  - `write_object` は空の `LocProperties` を `None` に落とすため、`has_properties: true` のまま空の `LocProperties` を渡すと protocol violation になる。Properties Length 0 のブロックを載せるには、`LocProperties::encode()` の 1 バイトを明示的に渡す必要がある。
- `crates/moq-pub/src/stream_writer.rs` の `SubgroupWriter` は、`write_object` が payload と `LocProperties` を受け取り、`has_properties` を SUBGROUP_HEADER の PROPERTIES ビットに使う。Object に Properties Length を載せるかどうかもこの値で決まる。
- `shiguredo_mp4` は 2026.6.0-canary.3 に更新済みである (コミット `10d2431`)。`demux::Fmp4SegmentDemuxer` と `mux::Fmp4SegmentMuxer`、`boxes::MoovBox` / `MoofBox` / `MfhdBox` / `TfhdBox` / `TrunBox` / `TrexBox` / `BoxHeader`、`codec_string::from_sample_entry` が使える。
  - `Fmp4SegmentDemuxer::handle_init_segment` は init segment を解析し、`handle_media_segment` は 1 回の呼び出しで moof + mdat を 1 組だけ処理する。`moof` より前の box は種別を問わず読み飛ばす。
  - `tracks()` が返す `TrackInfo` は track_id / kind / duration / timescale / movie_timescale / edit_list を持つ。kind から handler type の種別、`edit_list` から `elst` の有無は分かるが、trex の既定値は返さない。
  - `handle_media_segment` が返す `Sample` は keyframe / timestamp / duration / data_offset / data_size / composition_time_offset / encryption_info を持つ。mfhd の sequence_number は返さない。
- moq-pub は Base64 の crate を直接依存に持たない。workspace の `Cargo.toml` と `crates/tokio-moq/Cargo.toml` は `base64ct` を既に使っている。
- `--stream-mapping` は既定値 `group` を持ち、明示指定かどうかは `is_explicit` で判定できる。音声は `--audio-subgroup` を指定しない限り datagram 配送である。
- `src/fetch_cache.rs` の `MediaCache` は Object の Properties を常に保持し、`crates/moq-pub/src/pipeline.rs` の `serve_fetch_entries` は `has_properties: true` と保持した Properties で FETCH 応答を組み立てる。LOCMAF の track は Properties を載せないため、この経路の変更が要る。
- `crates/moq-pub/src/mp4.rs` の `max_bitrate_kbps` は、1 秒窓の最大ビットレートを kbps に切り上げて求める。`--input-mp4` のカタログ bitrate はこの値を使っている。

## 仕様の要点

### カタログ (§5)

- packaging 値は `"locmaf"` である。CMSF カタログ専用であり、素の MSF カタログでは使わない。
- `packagingMetadata` に `version` キーが必須である。値は `0.4` であり、`"packagingMetadata": "version=0.4"` となる。
- LOCMAF は `streamMapping` を定義しない。`packagingMetadata` に `streamMapping` を載せない。
- `initRef` は全 role で必須である。CMAF Header (ftyp + moov) を `initDataList` の entry で運び、entry の type は問わない。`inline` が一般的である。
- CMAF Header の moov は単一の trak を持たなければならない (§4.1, §6)。

### Group / Object (§3, §7)

- 1 MOQT group = 1 CMAF segment、1 MOQT Object = 1 CMAF chunk である。Group の境界は random access point に一致させる。
- 1 group の全 Object を単一の subgroup に載せなければならない (MUST)。Datagram Delivery Mode は使ってはならない (MUST NOT)。
- group の最初の moof を持つ Object は full header でなければならない (MUST)。full と delta の区別は header の element_type だけで行う。
- group 内の Object は Object ID が 0 から 1 ずつ増える。MSF-02 §6.2 と同じ規則である。
- 受信側は group 内の Object 欠落を検出したら delta を適用しないため、publisher は同じ group の Object を 1 本の subgroup に順に載せる。

### 正規化再構成 (§15)

- full / delta の encode は `LocmafGroupState::encode_full` / `encode_delta` が行う。呼び出し側は effective 値 (`LocmafChunk`) と CMAF Header から作った `LocmafTrackDefaults` を渡すだけである。
- delta の BMDT は前の chunk の duration の合計から導出される (§12.2)。ずれた chunk は full header で出さなければならない。`encode_delta` はその場合 `LocmafError::ChunkMismatch` を返す。
- `LocmafChunk::reconstruct` は canonical な CMAF chunk を組み立てる。本 issue では publisher 側では使わない。

## 設計方針

### 入力経路

`--input-cmaf <PATH>` を追加する。PATH は 1 つの fMP4 ファイルで、先頭の `ftyp` + `moov` を init segment、以降の `moof` + `mdat` を media segment として順に読む。init segment と media segment を別ファイルで受け取る形式は採らない。1 ファイルを先頭から走査する方が `Fmp4SegmentDemuxer` をそのまま使え、segment の境界判定を publisher 側に置けるためである。

- 先頭から `BoxHeader` でトップレベル box を走査する。`ftyp` と `moov` を init segment として取り出す。
- init segment の後に別の `ftyp` / `moov` が現れる入力はエラーにする。
- `styp` は CMAF segment の開始を表す。`styp` を見つけたら新しい segment を開始する。`styp` を持たない入力では、init segment の直後から末尾までを 1 つの segment として扱い、init segment の直後から最初の `moof` までの box は、その segment の最初の chunk の genBox として運ぶ。
- `styp` を検出したら、それ以前に集めた genBox 候補を破棄する。前 segment の最後の `mdat` から次の `styp` まで、init segment の直後から最初の `styp` まで、および最後の `mdat` の後に続く box は、どの segment にも属さないので運ばない (LOCMAF-02 §8.4)。
- 1 segment が 1 MOQT group に対応する。segment の先頭 chunk の先頭 sample がキーフレームでなければ、CMAF の前提 (SAP type 1 / 2) に反するので英語のエラーで起動を失敗させる。segment の途中のキーフレームでは group を切らない (1 group = 1 segment を保つ)。
- 各 `moof` について、その直前までに現れたトップレベル box (`prft` / `emsg` / `sidx` など) を genBox 候補として控え、`moof` とそれに続く `mdat` までを 1 つの chunk のスライスとして `Fmp4SegmentDemuxer::handle_media_segment` に渡す。
- `moof` と `mdat` の間に box がある chunk は、LOCMAF-02 §8.4 が rawBoxes で運ぶことを要求する。この場合は chunk 全体を `LocmafObject::new_raw_boxes` で配信する。moof より前に box を移して genBox にしてはならない。rawBoxes を出したら `LocmafGroupState::reset` を呼び、次の moof を持つ Object は full header にする (§8.4 / §9.3)。
- 入力の末尾に達したら `--input-mp4` と同じく先頭へ戻って周回する。周回の境界では新しい segment として扱い、group を切る。
- ファイルは `--input-mp4` と同じく全体をメモリに読み込む。カタログを送る前に init segment と最大ビットレートを確定する必要があるため、先にファイル全体を走査してから chunk を流す。
- `--input-cmaf` は `--input-mp4` / `--input-mp4-reencode` と併用できない。`--video-codec` / `--width` / `--height` / `--fps` は入力から決まるためエラーにする。`--bitrate` / `--gop-duration` は入力から決まるため警告して無視する (`--input-mp4` と同じ規則)。`--no-video` はエラーにする。
- 本 issue では 1 track の入力だけを扱う。moov の trak が 1 つで、handler が `vide` であることを要求する。音声は配信しない。`--audio-subgroup` / `--datagram-max-size` / `--audio-redundancy` / `--audio-bitrate` / `--audio-device-id` は警告して無視する。映像と音声で init segment が別になるため、2 track の入力は後続 issue にする。
- 本 issue では `--packaging` を追加しない。`--input-cmaf` は packaging を `locmaf` に固定する。0471 が `--packaging` を追加した後の関係は 0471 側で決める。

### CMAF Header と `LocmafTrackDefaults`

- init segment を `MoovBox::decode` で解析し、単一 trak から `LocmafTrackDefaults` を組み立てる。
  - `track_id` は tkhd、`timescale` は mdhd、`handler_type` は hdlr から取る。
  - `has_edit_list` は `elst` の有無とする。`edts` の有無ではない (edts があっても elst を持たないことがある)。
  - `trex` は mvex の trex から作る。trex は 1 つだけで、その track_ID が tkhd の track_ID と一致しなければならない。
  - 平文の track なので `tenc` は `None` にする。CENC は 0477 の範囲である。
  - 前提を満たさない入力 (trak が複数、handler が `vide` でない、stsd の entry が複数、trex がない) は英語のエラーで起動を失敗させる。
  - 保護された sample entry (`Encv` / `Enca`) も英語のエラーで拒否する。CENC は 0477 の範囲であり、平文の track として配信すると暗号化された payload を CENC の signaling なしで送出してしまうためである。
- 同じ init segment の bytes を `Fmp4SegmentDemuxer::handle_init_segment` にも渡し、初期化済みの demuxer を保持する。`tracks()` の track_id と `LocmafTrackDefaults::track_id` が一致することを確かめる。
- カタログの codec 文字列は init segment の sample entry から `codec_string::from_sample_entry` で作る。width / height は sample entry から取り出す。
- カタログの bitrate は、入力の全 chunk の sample から `--input-mp4` と同じ 1 秒窓の最大ビットレートを求める (`crates/moq-pub/src/mp4.rs` の `max_bitrate_kbps` を共用する)。

### カタログの組み立て

- `VideoTrackParams` / `AudioTrackParams` に packaging と init segment の生 bytes を渡す欄を足し、`CatalogVideoTrack` / `CatalogAudioTrack` にも packaging と init segment を持たせる。`CatalogContext` は packaging と init segment を保持し、`json()` の組み立て時に `build_catalog_json` へ渡す。0471 は同じ配管を必要とするため、0471 は本 issue の配管を再利用する。
- `build_catalog` は packaging で分ける。
  - `loc`: 現状どおり `MsfPackaging::Loc`、`packagingMetadata` に `streamMapping`、`*_config_in_objects` が真の track に object-property の initRef を載せる。
  - `locmaf`: `MsfPackaging::Locmaf`、`packagingMetadata` を `version={LOCMAF_VERSION}` にする (`shiguredo_moqt::locmaf::LOCMAF_VERSION` を使う)、`streamMapping` を載めない、object-property の initRef を載めない、type `inline` の initDataList entry を 1 つ作って track の initRef から指す。
- `framerate` / `maxGopDuration` / `maxGroupDuration` は locmaf では載せない。LOCMAF-02 と CMSF-01 は locmaf の track にこれらを要求しない (すべて optional) ためである。`VideoTrackParams::fps` は locmaf では使わないので `Option<u32>` にする。
- `bitrate` は MSF-02 §5.2.23 が audio / video track に MUST で要求するため、locmaf でも載せる。値は入力から求めた最大ビットレートを kbps に切り上げて使う。`codec` / `width` / `height` / `role` / `renderGroup` / `targetLatency` / `namespace` も載せる。
- inline entry の data は Base64 にする。Base64 化はルート crate の `build_catalog` で行う (`base64ct` はルート crate が既に依存に持つ)。moq-pub に `base64ct` を追加する必要はない。符号化は `src/msf.rs` の decode 側と同じ標準の alphabet を使う。
- `--stream-mapping` を明示して `--input-cmaf` と併用した場合はエラーにする (LOCMAF は `streamMapping` を定義しない)。`is_explicit` で判定する。
- `--input-cmaf` では音声を配信しないため、音声関係のオプションは警告して無視する (入力経路の節に列挙する)。

### chunk の組み立てと送出

- media segment を demux して得た `Sample` から `LocmafChunk` を作る。
  - `sample_count` / `sample_sizes` / `sample_durations` / `composition_time_offsets` は demux した sample から作る。sample のデータは segment のスライスから `data_offset` と `data_size` で切り出し、`mdat_payload` に連結する。
  - `base_media_decode_time` は先頭 sample の `timestamp` を使う。demux の timestamp は tfdt の `base_media_decode_time` から始まる。
  - `sequence_number` は `MoofBox::decode` で読んだ mfhd から取る。`Fmp4SegmentDemuxer` は返さないため、publisher 側で moof を decode する。
  - `sample_description_index` は tfhd の値、なければ trex の既定値にする。`sample_flags` は sample ごとの 32 bit 全体とし、`trun.first_sample_flags` (先頭 sample のみ) → `trun` の per-sample flags → tfhd の既定値 → trex の既定値の順で解決する。`Fmp4SegmentDemuxer` の解決順と同じにする。
  - `cenc` は `None` にする。
  - `gen_boxes` は moof より前にあったトップレベル box を payload 順に並べる。box header 8 バイトを除いた内容と FourCC を `LocmafGenBox::new` に渡す。
- group の最初の moof を持つ Object は `encode_full`、以降は `encode_delta` で組み立てる。次の場合は `encode_full` に切り替える。
  - `encode_delta` が `ChunkMismatch` を返したとき (§12.2 の導出と合わない chunk は full で出す MUST)
  - rawBoxes Object を出した直後 (§8.4 / §9.3)
- group は CMAF segment から始まる。segment の境界で `LocmafGroupState` を作り直す。Object は 1 つの moof + mdat に対応するため、segment の境界は必ず fragment (moof) の境界に一致し、CMSF-01 §3.4 の「Group の境界は CMAF Fragment の境界に一致する」「CMAF Chunks は Group をまたがない」を満たす。
- Group ID は既存の `group_id::allocate_initial_group_id` / `group_id::next_group_id` で払い出す。Object ID は group 内で 0 から 1 ずつ増やす。
- 送出は既存の経路に載せる。
  - `SubgroupWriter` を group ごとに 1 本開き、`SubgroupIdMode::Zero` と `has_properties: false` を渡す。LOCMAF の Object は LOC property を載せない。
  - `write_object` には空の `LocProperties` を渡す。`has_properties` が偽なので Object に Properties Length は載らない。
  - 組み立てた bytes は、PUBLISH、受信 SUBSCRIBE の購読者、`media_cache` (FETCH 応答) で同じものを使う。経路ごとに組み立てると同じ Location の payload が変わり、MoQT-23 §7.1 の Malformed 条件に触れる。
  - `src/fetch_cache.rs` の `MediaCache` と `crates/moq-pub/src/pipeline.rs` の `serve_fetch_entries` は Properties 付きの Object を前提にしている。LOCMAF の track では Properties Length を載せないため、track の packaging に応じて `has_properties` と保持するバイト列を切り替える。
  - 音声の `deliver_audio_chunk` と、終了時の `flush_audio_fade` は通さない。
- `--input-cmaf` ではエンコーダを使わない。`prepare_video_encoder` / `prepare_audio_encoder` が入力経路で分岐し、`--input-cmaf` のときは映像・音声のエンコーダを作らない。`PublisherLoopState` の chunk 組み立て状態 (track ごとの `LocmafGroupState` と group の writer) は `PublisherSetup::new` で組み立てる。
- 入力の読み出しは `start_input_tasks` の経路に載せる。fMP4 の走査と demux は専用のリーダーに切り出し、`VideoInput::Encoded` ではなく専用の `VideoInput::Locmaf` として、`LocmafChunk` か rawBoxes の bytes のどちらかと、group を開始するかどうかを運ぶ。エンコード済み sample として `VideoInput::Encoded` に載せると、LOC property の組み立てとカタログの initRef の判定が LOC 前提のままになるためである。
- `LocmafGroupState` は `PublisherLoopState` が持ち、full / delta の選択と `encode_full` / `encode_delta` の呼び出しはループ側で行う。`ChunkMismatch` と rawBoxes 直後の full 切り替えもループ側で扱う。
- 配信中の sample entry の変更は扱わない。init segment を差し替えると独立カタログの再送と購読側の再初期化が必要になり、本 issue の範囲を超える。

### テスト

- I/O を持たない関数に切り出し、`shiguredo_mp4` の `Fmp4SegmentMuxer` で組み立てた実際の fMP4 のバイト列を入力にする (モックは使わない)。muxer が生成しない形 (`moof` と `mdat` の間の box、`trun.first_sample_flags`) は、生成したバイト列に手で box を挿入・書き換えて作る。
  - `--input-cmaf` の走査で init segment と media segment (`styp` で区切る) が切り出せること、`styp` を持たない入力が 1 segment になること、init segment の後に `ftyp` / `moov` が現れる入力がエラーになること。
  - `styp` を持たない入力で、init segment の直後から最初の `moof` までの box が最初の chunk の genBox として運ばれること。
  - segment の外にある box (前 segment の最後の `mdat` の後から次の `styp` まで、init segment の直後から最初の `styp` まで、最後の `mdat` の後) が genBox として運ばれないこと。
  - 前提の検査 (trak が複数、handler が `vide` でない、stsd の entry が複数、trex がない、trex の track_id が一致しない、segment 先頭 chunk の先頭 sample がキーフレームでない)。
  - `LocmafTrackDefaults` の組み立て (elst あり / edts あり elst なし / どちらもなし)。
  - `LocmafChunk` の組み立て (BMDT、sequence number、sample_description_index、`first_sample_flags` を含む sample_flags、gen_boxes)。
  - full → delta → … の列、segment の切り替えで full に戻ること、`ChunkMismatch` で full に切り替わること、rawBoxes の直後が full に戻ること。
  - カタログの JSON が `packaging: "locmaf"` / `packagingMetadata: "version=0.4"` / inline の initRef / `bitrate` を持ち、`MsfCatalog` の encode / decode で往復できること。`streamMapping` と object-property の entry を持たないこと。`loc` のカタログが変わらないこと。
- 組み立てた Object を `LocmafObject::decode` → `LocmafGroupState::apply` → `LocmafChunk::reconstruct` → `Fmp4SegmentDemuxer::handle_media_segment` に通し、入力の sample と同じ keyframe / timestamp / duration / size / データになることを固定する。
- `--video-codec` / `--width` / `--height` / `--fps` / `--no-video` がエラーになり、`--bitrate` / `--gop-duration` / 音声関係のオプションが警告されることを CLI のテストで固定する。`--stream-mapping` の明示指定もエラーになることを固定する。
- PUBLISH、受信 SUBSCRIBE、FETCH 応答で同じ bytes が使われること (`media_cache` の `has_properties` を含む) を固定する。
- E2E テストは 0478 の購読側と組で追加する。本 issue では `#[ignore]` 付きの往復テストを追加しない (購読側がないと往復できない)。

## 完了条件

- `--input-cmaf <PATH>` で平文の fMP4 を読み、`locmaf` packaging の track を配信できること。
- カタログが `packaging: "locmaf"` と `packagingMetadata: "version=0.4"` を持ち、CMAF Header を `inline` の initDataList entry として `initRef` から指すこと。`streamMapping` と object-property の entry を持たないこと。`bitrate` を持ち、`MsfCatalog` の encode / decode で往復できること。
- `loc` のカタログと送出の挙動が変わらないこと。
- 1 group = 1 CMAF segment、1 Object = 1 CMAF chunk として配信され、group の最初の moof を持つ Object が full header、以降が delta header であること。segment が変わったら full header に戻ること。`encode_delta` の `ChunkMismatch` で full header に切り替わること。
- rawBoxes Object を出したら次の moof を持つ Object が full header になること。`moof` と `mdat` の間の box を持つ chunk が rawBoxes で運ばれること。
- group が CMAF segment の境界で始まり、segment 先頭 chunk の先頭 sample がキーフレームであること。そうでない入力が英語のエラーで拒否されること。
- segment の外にある box (前 segment の最後の `mdat` の後から次の `styp` まで、init segment の直後から最初の `styp` まで、最後の `mdat` の後) が運ばれないこと。
- `styp` を持たない入力で、init segment の直後から最初の `moof` までの box が最初の chunk の genBox として運ばれること。
- trak が複数、handler が `vide` でない、stsd の entry が複数、trex がない、trex の track_id が一致しない、init segment の後に `ftyp` / `moov` が現れる入力、保護された sample entry (`Encv` / `Enca`) が英語のエラーで拒否されること。
- Object が Subgroup 0 に載り、datagram を使わないこと。SUBGROUP_HEADER の PROPERTIES ビットが 0 で、Object に Properties Length が載らないこと。PUBLISH、受信 SUBSCRIBE、FETCH 応答で同じ bytes であること。
- 音声を配信せず、エンコーダを作らず、`deliver_audio_chunk` / `flush_audio_fade` を通さないこと。音声関係のオプションが警告されて無視されること。
- `--input-cmaf` と `--input-mp4` / `--input-mp4-reencode` の併用、`--no-video`、`--video-codec` / `--width` / `--height` / `--fps`、`--stream-mapping` の明示指定がエラーになること。
- 組み立てた Object を `LocmafObject::decode` / `LocmafGroupState::apply` / `LocmafChunk::reconstruct` / `Fmp4SegmentDemuxer` に通して得た sample が、入力の sample と一致すること。
- 設計方針のテスト節に挙げたテストを `crates/moq-pub` の単体テストと CLI のテストに追加し、含めて `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

`--input-cmaf` で fMP4 (CMAF) ファイルの映像トラックを LOCMAF packaging で配信できるようにした。

- `crates/moq-pub/src/cmaf.rs` を追加し、fMP4 の走査 (CMAF Header、`styp` 区切りの segment、chunk、genBox、rawBoxes)、`LocmafTrackDefaults` の組み立て、`LocmafChunk` の組み立て、実時間ペーシングと周回を I/O を持たない関数と `CmafVideoReader` に分けて実装した
- group の先頭 chunk は full header、以降は delta header とし、segment の切り替え・`ChunkMismatch`・rawBoxes の直後は full header に戻す
- `VideoInput::Locmaf` を追加し、`prepare_inputs` / `start_input_tasks` / `PublisherLoopState` に配線した。エンコーダを作らず、音声も配信しない
- `VideoTrackParams` / `AudioTrackParams` と `CatalogVideoTrack` / `CatalogAudioTrack` に packaging と init segment の欄を足し、`build_catalog` を loc / locmaf で分岐した。locmaf は `version=0.4`、inline の initDataList entry を指す initRef、`bitrate` を持ち、`streamMapping` と object-property の entry を持たない
- 送出は group ごとに `SubgroupWriter` を 1 本開き、Subgroup 0 と `has_properties: false` を使う。`MediaCache` を Properties なしで保持できるようにし、`serve_fetch_entries` を保持した Object の `has_properties` で分岐させた
- CLI に `--input-cmaf` を追加し、`--input-mp4` / `--input-mp4-reencode` / `--no-video` / `--video-codec` / `--width` / `--height` / `--fps` / 明示 `--stream-mapping` との併用をエラーにし、`--bitrate` / `--gop-duration` / 音声関係のオプションを警告して無視する
- 入力の前提 (trak が 1 つ、handler が `vide`、stsd の entry が 1 つ、trex の既定値、保護 sample entry、キーフレーム、単調増加するタイムスタンプ、LOCMAF がモデル化しない moof / traf の box、CENC signaling) を英語のエラーで拒否する
- `Fmp4SegmentMuxer` で組み立てた実 fMP4 を使い、走査・chunk の組み立て・full / delta・rawBoxes・周回時の BMDT と tfdt・カタログの往復・CLI・実 QUIC の peer を使った PUBLISH / SUBSCRIBE / FETCH の同一 bytes を単体テストと E2E で固定した
