# moq-pub の LOCMAF 配信に対応する

- Created: 2026-12-02
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

moq-pub は `loc` packaging の track しか配信できない。そのため、LOCMAF の購読側 (0478) を動かすには、LOCMAF の publisher が別途必要になる。本 issue では、moq-pub が `locmaf` packaging で CMAF chunk を MOQT Object として配信できるようにする。

LOCMAF 対応は複数の issue に分ける。本 issue は平文の CMAF だけを担当し、CENC は 0477 で扱う。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0475 | カタログの `locmaf` packaging と Object codec | 実装済み (closed)。`LocmafObject` / `LocmafGroupState` / `LocmafTrackDefaults` を使う |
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
- Object payload は LOC property 前提である。`build_video_loc_properties` / `build_audio_loc_properties` が LOC property を組み立て、`SubgroupWriter::new` には `has_properties: true` を渡している。`crates/moq-pub/src/catalog.rs` の `publish_catalog_object` は空の `LocProperties` を渡すが、これも「LOC property を載せない」ではなく「空の LOC property」である。
- `crates/moq-pub/src/stream_writer.rs` の `SubgroupWriter` は、`write_object` が payload と `LocProperties` を受け取り、`has_properties` を SUBGROUP_HEADER の PROPERTIES ビットに使う。Object に Properties Length を載せるかどうかもこの値で決まる。
- `shiguredo_mp4` は 2026.6.0-canary.3 に更新済みである (未コミット差分あり)。`demux::Fmp4SegmentDemuxer` と `mux::Fmp4SegmentMuxer`、`boxes::MoovBox` / `MoofBox` / `MfhdBox` / `TfhdBox` / `TrunBox` / `TrexBox` / `BoxHeader`、`codec_string::from_sample_entry` が使える。
  - `Fmp4SegmentDemuxer::handle_init_segment` は init segment を解析し、`handle_media_segment` は 1 回の呼び出しで moof + mdat を 1 組だけ処理する。`moof` より前の box は種別を問わず読み飛ばす。
  - `tracks()` が返す `TrackInfo` は track_id / kind / duration / timescale だけで、hdlr の handler type と elst の有無、trex の既定値は返さない。
  - `handle_media_segment` が返す `Sample` は keyframe / timestamp / duration / data_offset / data_size / composition_time_offset / encryption_info を持つ。mfhd の sequence_number は返さない。
- moq-pub は Base64 の crate を直接依存に持たない。workspace の `Cargo.toml` と `crates/tokio-moq/Cargo.toml` は `base64ct` を既に使っている。
- `--stream-mapping` は既定値 `group` を持ち、明示指定かどうかは `is_explicit` で判定できる。音声は `--audio-subgroup` を指定しない限り datagram 配送である。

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

### 入力経路 (論点)

候補は 2 つある。実装者の判断でよいが、次の理由で `--input-cmaf <PATH>` を採る。

- `--input-cmaf <init.mp4>:<segment...>` 形式: 1 つのファイルに init segment と media segment が並ぶ fMP4 の形と相性が悪く、`noargs` は同じオプションの繰り返し指定を扱えない。segment の数だけ引数を並べる形も取れない。
- `--input-fmp4 <PATH>` 形式: 1 ファイルを先頭から走査し、先頭の ftyp + moov を init segment、以降の moof + mdat を media segment として順に処理できる。segment の境界判定を publisher 側に置けるので、`Fmp4SegmentDemuxer` をそのまま使える。

そのため `--input-cmaf <PATH>` を追加し、PATH が指す fMP4 ファイルを次のように読む。

- 先頭から `BoxHeader` でトップレベル box を走査する。`ftyp` と `moov` を init segment として取り出す。
- 以降は `moof` を見つけるたびに、その直前までに現れたトップレベル box (`styp` / `prft` / `emsg` / `sidx` など) を genBox 候補として控え、`moof` とそれに続く `mdat` までを 1 つの media segment のスライスとして `Fmp4SegmentDemuxer::handle_media_segment` に渡す。
- `moof` と `mdat` の間に box がある chunk は、LOCMAF §8.4 が rawBoxes で運ぶことを要求する。この場合は `LocmafObject::new_raw_boxes` で chunk 全体を rawBoxes として配信する。moof より前に box を移して genBox にしてはならない。
- `--input-cmaf` は `--input-mp4` / `--input-mp4-reencode` と併用できない。`--video-codec` / `--width` / `--height` / `--fps` / `--bitrate` / `--gop-duration` は入力から決まるため無視して警告する (`--input-mp4` と同じ規則)。`--no-video` はエラーにする。
- 本 issue では 1 track の入力だけを扱う。moov の trak が 1 つで、handler が `vide` であることを要求する。音声は配信しない。映像と音声で init segment が別になるため、2 track の入力は後続 issue にする。

### CMAF Header と `LocmafTrackDefaults`

- init segment を `MoovBox::decode` で解析し、単一 trak から `LocmafTrackDefaults` を組み立てる。
  - `track_id` は tkhd、`timescale` は mdhd、`handler_type` は hdlr、`has_edit_list` は edts の有無、`trex` は mvex の trex から作る。
  - 平文の track なので `tenc` は `None` にする。CENC は 0477 の範囲である。
  - 前提を満たさない入力 (trak が複数、handler が `vide` でない、stsd の entry が複数、trex がない) は英語のエラーで起動を失敗させる。
- 同じ init segment の bytes を `Fmp4SegmentDemuxer::handle_init_segment` にも渡し、初期化済みの demuxer を保持する。`tracks()` の track_id と `LocmafTrackDefaults::track_id` が一致することを確かめる。
- カタログの codec 文字列は init segment の sample entry から `codec_string::from_sample_entry` で作る。width / height は sample entry から取り出す。

### カタログの組み立て

- `VideoTrackParams` / `AudioTrackParams` に packaging を選ぶ欄を足し、`CatalogVideoTrack` / `CatalogAudioTrack` にも packaging と init segment を持たせる。`CatalogContext` は packaging と init segment を保持し、`json()` の組み立て時に `build_catalog_json` へ渡す。
- `build_catalog` は packaging で分ける。
  - `loc`: 現状どおり `MsfPackaging::Loc`、`packagingMetadata` に `streamMapping`、`*_config_in_objects` が真の track に object-property の initRef を載せる。
  - `locmaf`: `MsfPackaging::Locmaf`、`packagingMetadata` を `version={LOCMAF_VERSION}` にする (`shiguredo_moqt::locmaf::LOCMAF_VERSION` を使う)、`streamMapping` を載めない、object-property の initRef を載めない、type `inline` の initDataList entry を 1 つ作って track の initRef から指す。
- `framerate` / `bitrate` / `maxGopDuration` / `maxGroupDuration` は locmaf では載せない。LOCMAF-02 と CMSF-01 は locmaf の track にこれらを要求せず、CMAF chunk の入力からは Group 長を事前に決められないためである。`codec` / `width` / `height` / `role` / `renderGroup` / `targetLatency` / `namespace` は載せる。
- inline entry の data は Base64 にする。moq-pub に `base64ct` を依存として加える (`shiguredo-rust` の選定に従う)。Base64 の符号化は `src/msf.rs` の decode 側と同じ標準の alphabet を使う。
- `--stream-mapping` を明示して `--input-cmaf` と併用した場合はエラーにする (LOCMAF は `streamMapping` を定義しない)。`is_explicit` で判定する。
- `--input-cmaf` では音声を配信しないため、`--audio-subgroup` / `--datagram-max-size` / `--audio-redundancy` は警告して無視する。`--input-mp4` の音声と同じ扱いである。

### chunk の組み立てと送出

- media segment を demux して得た `Sample` から `LocmafChunk` を作る。
  - `sample_count` / `sample_sizes` / `sample_durations` / `composition_time_offsets` は demux した sample から作る。sample のデータは segment のスライスから `data_offset` と `data_size` で切り出し、`mdat_payload` に連結する。
  - `base_media_decode_time` は先頭 sample の `timestamp` を使う。demux の timestamp は tfdt の `base_media_decode_time` から始まる。
  - `sequence_number` は `MoofBox::decode` で読んだ mfhd から取る。`Fmp4SegmentDemuxer` は返さないため、publisher 側で moof を decode する。
  - `sample_description_index` は tfhd の値、なければ trex の既定値にする。`sample_flags` は sample ごとの 32 bit 全体とする。tfhd / trun / trex のどこから値を採るかは moof の decode 結果で解決する。
  - `cenc` は `None` にする。
  - `gen_boxes` は moof より前にあったトップレベル box を payload 順に並べる。box header 8 バイトを除いた内容と FourCC を `LocmafGenBox::new` に渡す。
- group の先頭 Object は `encode_full`、以降は `encode_delta` で組み立てる。`encode_delta` が `ChunkMismatch` を返したら `encode_full` に切り替える (§12.2 の導出と合わない chunk は full で出す MUST)。
- group はキーフレームの chunk から始める。各 Object が 1 つの moof + mdat に対応するため、chunk の間で group を切れば CMSF-01 §3.4 の「Group の境界は CMAF Fragment の境界に一致する」を満たす。新しい group では `LocmafGroupState` を作り直す。
- Group ID は既存の `group_id::allocate_initial_group_id` / `group_id::next_group_id` で払い出す。Object ID は group 内で 0 から 1 ずつ増やす。
- 送出は既存の経路に載せる。
  - `SubgroupWriter` を group ごとに 1 本開き、`SubgroupIdMode::Zero` と `has_properties: false` を渡す。LOCMAF の Object は LOC property を載せない。
  - `write_object` には空の `LocProperties` を渡す。`has_properties` が偽なので Object に Properties Length は載らない。
  - 組み立てた bytes は、PUBLISH、受信 SUBSCRIBE の購読者、`media_cache` (FETCH 応答) で同じものを使う。経路ごとに組み立てると同じ Location の payload が変わり、MoQT-23 §7.1 の Malformed 条件に触れる。
  - 音声の `deliver_audio_chunk` と、終了時の `flush_audio_fade` は通さない。
- `--input-cmaf` ではエンコーダを使わない。`prepare_video_encoder` / `prepare_audio_encoder` が入力経路で分岐し、`--input-cmaf` のときは映像・音声のエンコーダを作らない。`PublisherLoopState` の chunk 組み立て状態 (track ごとの `LocmafGroupState` と group の writer) は `PublisherSetup::new` で組み立てる。
- 入力の読み出しは `start_input_tasks` の経路に載せる。fMP4 の走査と demux は専用のリーダーに切り出し、`VideoInput::Encoded` ではなく専用の `VideoInput::Locmaf` として chunk と demux 結果を渡す。エンコード済み sample として `VideoInput::Encoded` に載せると、LOC property の組み立てとカタログの initRef の判定が LOC 前提のままになるためである。
- 配信中の sample entry の変更は扱わない。init segment を差し替えると独立カタログの再送と購読側の再初期化が必要になり、本 issue の範囲を超える。

### テスト

- I/O を持たない関数に切り出し、`shiguredo_mp4` の `Fmp4SegmentMuxer` で組み立てた実際の fMP4 のバイト列を入力にする (モックは使わない)。
  - `--input-cmaf` の走査で init segment と media segment が切り出せること、moof と mdat の間の box を持つ chunk が rawBoxes になること。
  - `LocmafTrackDefaults` の組み立てと前提の検査 (trak が複数、handler が `vide` でない、trex がない)。
  - `LocmafChunk` の組み立て (BMDT、sequence number、sample_description_index、gen_boxes)。
  - full → delta → … の列と、group の切り替えで full に戻ること。`encode_delta` の `ChunkMismatch` で full に切り替わること。
  - カタログの JSON が `packaging: "locmaf"` / `packagingMetadata: "version=0.4"` / inline の initRef を持ち、`MsfCatalog` の decode で往復できること。`streamMapping` と object-property の entry を持たないこと。
- 組み立てた Object を `LocmafObject::decode` → `LocmafGroupState::apply` → `LocmafChunk::reconstruct` → `Fmp4SegmentDemuxer::handle_media_segment` に通し、入力の sample と同じ keyframe / timestamp / duration / size / データになることを固定する。
- `--stream-mapping` の明示指定がエラーになることを CLI のテストで固定する。
- E2E テストは 0478 の購読側と組で追加する。本 issue では `#[ignore]` 付きの往復テストを追加しない (購読側がないと往復できない)。

## 完了条件

- `--input-cmaf <PATH>` で平文の fMP4 を読み、`locmaf` packaging の track を配信できること。
- カタログが `packaging: "locmaf"` と `packagingMetadata: "version=0.4"` を持ち、CMAF Header を `inline` の initDataList entry として `initRef` から指すこと。`streamMapping` と object-property の entry を持たないこと。`MsfCatalog` の decode で往復できること。
- 1 group = 1 CMAF segment、1 Object = 1 CMAF chunk として配信され、group の先頭 Object が full header、以降が delta header であること。group が変わったら full header に戻ること。`encode_delta` の `ChunkMismatch` で full header に切り替わること。
- Object が Subgroup 0 に載り、datagram を使わないこと。SUBGROUP_HEADER の PROPERTIES ビットが 0 で、Object に Properties Length が載らないこと。PUBLISH と FETCH 応答で同じ形であること。
- `--input-cmaf` と `--input-mp4` / `--input-mp4-reencode` の併用、`--no-video`、`--stream-mapping` の明示指定がエラーになること。
- 組み立てた Object を `LocmafObject::decode` / `LocmafGroupState::apply` / `LocmafChunk::reconstruct` / `Fmp4SegmentDemuxer` に通して得た sample が、入力の sample と一致すること。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。
