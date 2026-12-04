# moq-pub で cmaf packaging の配信に対応する

- Created: 2026-11-23
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-04
- Refreshed: 2026-12-03

## 目的

0467 は closed で実装済みであり、ライブラリのカタログは cmaf packaging (CMSF-01) を扱える。本 issue では、moq-pub が CMAF で media を配信できるようにする。0472 の moq-sub と組み合わせれば、CMSF の送受信を example で確かめられる。

前提は 0467 (実装済み) と 0476 (moq-pub の LOCMAF 配信) である。CMSF 対応全体の方針は 0467 を参照すること。0476 が packaging と init segment の配管を先に実装し、本 issue はその配管を再利用する。

配信開始時は [MSF-02 §11.3 (Initiating a broadcast)](../refs/moq/draft-ietf-moq-msf-02.txt) と [CMSF-01 §3.1 (Initialization headers)](../refs/moq/draft-ietf-moq-cmsf-01.txt) に従い、初期化ヘッダーを含む完全カタログを最初の映像・音声 Object より先に公開する。
MSF-02 §11.3 の規範は「メディアの Object より先にカタログ track の Object を publish する」であり、初期化ヘッダーを `initDataList` に載せる要求は CMSF-01 §3.1 が定める。
壁時計の同期 (prft) は 0473 で扱う。それまでは、moq-sub は cmaf の Object を `TimestampKind::MediaTime` として、届いた順に表示する。

## 現状

### moq-pub

- `src/msf/catalog_builder.rs` の `build_catalog` は、track ごとに `packaging` で分岐する。`alt_group` は設定しない。moq-pub は `build_catalog_json` 経由で組み立てる。本 issue はこの分岐に `MsfPackaging::Cmaf` を足す。
  - `MsfPackaging::Loc` は映像に `streamMapping` と `framerate` を載せ、フラグに応じた object-property の initRef を載せる。
  - `MsfPackaging::Locmaf` は `version` の `packagingMetadata` と init segment の inline entry を載せる。それ以外の packaging はエラーにする。
  - `VideoTrackParams::video_config_in_objects` / `AudioTrackParams::audio_config_in_objects` が真の track には、type `object-property` の initDataList entry (`video-config` / `audio-config`、data は `0x0D` / `0x0F`) を指す initRef を載せる (MSF-02 §12.2)。
  - 2 つのフラグは、`pipeline.rs` の `prepare_catalog_tracks` が入力経路と packaging で決める。locmaf は映像・音声とも偽である (init segment を inline entry で送る)。
  - loc では、`--input-mp4` の映像が真、エンコーダの映像が `VideoEncoder::carries_video_config` の値 (AV1 / H.264 / H.265 は真、VP8 / VP9 は偽)、音声エンコーダが真である。値は `CatalogVideoTrack` / `CatalogAudioTrack` を通って `build_catalog` に渡る。
  - `MsfTrack::init_ref` は track ごとに 1 つである。
- `crates/moq-pub/src/pipeline.rs` の `run` は次の順で進む。
  1. 接続し、映像 / 音声 / catalog の PUBLISH を張る
  2. エンコーダを準備する
  3. `prepare_catalog` でカタログを送る
  4. 映像 / 音声の入力を起動する
  5. `run_publisher_loop` に入る
- 入力タスクが渡す映像の値は次の 4 種類、音声の値は次の 3 種類である。
  - `VideoInput::Raw`: キャプチャしたエンコード前のフレーム (live capture)
  - `VideoInput::Encoded`: エンコード済みのサンプル (`--input-mp4` のパススルー)
  - `VideoInput::Reencode`: 入力ファイルを復号したフレームと、そのタイムスタンプ (`--input-mp4-reencode`)
  - `VideoInput::Locmaf`: `--input-cmaf` の fMP4 の chunk を `LocmafInput` として渡す
  - `AudioInput::Raw`: キャプチャした音声フレーム (live capture)
  - `AudioInput::Reencode`: 入力ファイルを復号した PCM フレームと、そのタイムスタンプ (`--input-mp4-reencode`)
  - `AudioInput::Locmaf`: `--input-cmaf-audio` の fMP4 の chunk を `LocmafInput` として渡す
- エンコードと送信は、`run_publisher_loop` の中の `handle_video_input` / `handle_audio_input` で行う。そのための状態 (`gop_tracker` / `video_clock` / `capture_residuals` / writer など) は `PublisherLoopState` が持つ。`PublisherSetup::new` がループに入る直前に、`PreparedCatalog` と一緒に組み立てる。
- `PreparedCatalog` は `handle` / `group_id` / `location` / `context` (`CatalogContext`) / `json` を持つ。
  - `handle` はカタログ専用ではなく、session の stream handle である。
  - `PublisherSetup::pipeline_state` がこれをループに渡し、映像 / 音声の Object の送信 (`publish_sink`) にも使う。
- `prepare_catalog` の動作は次のとおりである。
  - `config` / `&mut ConnectedPublisher` / `CatalogTracks` を受け取る。`CatalogTracks` は `prepare_catalog_tracks` が作る。
  - `group_id::allocate_initial_group_id` で Group ID を払い出し、`CatalogContext` を組み立てる。
  - `catalog::send_catalog` で main session の handle に直接送る。`send_catalog` は Skip をエラーにし、`prepare_catalog` は `?` でエラーを返すので、初回の送出が Pass しないと `run` が終わる。
  - `prepare_catalog_tracks` が借りる入力は、その後 `start_input_tasks` に渡されて消費される。
- `CatalogContext` は、namespace / track 名 / 同期用メタデータ / `CatalogVideoTrack` / `CatalogAudioTrack` / root の `content_protections` を持つ。`CatalogVideoTrack` / `CatalogAudioTrack` はどちらも `packaging` と `init_segment` を持ち、locmaf では既に init segment が設定されている。本 issue は cmaf の track のために、確定時に init segment を設定する。
- FETCH / SUBSCRIBE への応答は、`run_publisher_loop` の中で行う。
  - 経路は `handle_notable_event` → `handle_publisher_request_event` → `serve_peer_request` である。
  - Object のない track への FETCH は、session 層 (`src/session/fetch.rs`) が INVALID_RANGE (`track has no published objects`) で拒否する。これは publisher 役の購読があり、Largest Object をまだ観測していない場合に限る。購読がないときは受理する。
  - session 層が受理した catalog の FETCH への応答は、`catalog::catalog_fetch_response(filter, catalog: Location)` が決める。引数の Location は publish 済みカタログの Location で、必須である。`serve_peer_request` に渡す `CatalogState` も `location: Location` を持つ。
- `republish_catalog_at_next_group` を呼んでカタログを送り直す経路は 5 つある。
  - `handle_catalog_republish`: 定期再送
  - `apply_republished_request`: 同じ URL への request 単位の GOAWAY。`republish_request_on_current_session` が PUBLISH を張り直した後に送り直す
  - `handle_publisher_request_event`: catalog の SUBSCRIBE を受理した直後
  - `republish_catalog_on_migrated_session`: session 単位の移行後
  - `handle_migrated_catalog`: 別の URL への request 単位の移行後。PUBLISH_DONE、`catalog_request_id` と `catalog_publish_target` の差し替えを行った後に送り直す
- `republish_catalog_at_next_group` の動作は次のとおりである。
  - 送り先は `catalog_sink` で決める。
  - Group ID は送信の成否によらず進める。
  - location は Pass のときだけ更新する。
- `republish_catalog_at_group` は、指定した Group に送り、`Result<ObjectFilterOutcome>` を返すだけである。location は更新しない。
- session 単位の移行では、`replace_with_migrated_session` が旧 client を手放す。`cat_tokens_changed` が真のときだけ、`CatalogContext::json` でカタログを作り直す。
- loc 経路の Object payload は LOC である。`build_video_loc_properties` などが LOC property を組み立てる。
  - live capture では、LOC の Timestamp を Timescale なしで送る。値は Unix epoch からのマイクロ秒である。
  - `--input-mp4` (映像のみ) と `--input-mp4-reencode` (映像と音声) では、入力ファイル由来のメディア時刻を送る。Timescale には入力 track の timescale を使う (`video_timescale` / `audio_timescale` など)。
- loc と cmaf では、映像は 1 GOP を 1 Group にし、音声は 1 フレームを 1 Object・1 Group にする (`deliver_audio_chunk` が Object ごとに `group_id::next_group_id` で進める)。LOCMAF は 1 CMAF segment を 1 Group にする。
- `republish_catalog_at_group` は、PUBLISH 購読への送出結果 (`ObjectFilterOutcome`) だけを返す。受信 SUBSCRIBE の購読者への送出結果は、失敗をログにするだけで返さない。
  - 既存の送り直し (`republish_catalog_at_next_group`) は、この戻り値が Skip のとき location を前回のままにする。
  - 購読が PAUSED のときは、session 層 (`src/session/subscription/validation.rs` の `object_passes_filters`) が Object を落とし、tokio-moq がそれを `ObjectFilterOutcome::Skip` にする。
  - session 層は、Object が購読の filter を通った時点で、Track の Largest Object を記録する。記録の関数は `src/session/subscription/delivery.rs` の `record_published_track_largest` で、`src/session/data.rs` の送出処理から呼ばれる。記録は PUBLISH 由来か SUBSCRIBE 由来かを問わない。そのため、PUBLISH 購読で Skip でも受信 SUBSCRIBE 側に届いていれば、session 層は Largest を観測済みになる。
- media の Object は、経路ごとに組み立てて送る。
  - 映像: `send_encoded_video_frames` が PUBLISH の writer に送り、Pass のとき `media_cache` (FETCH 用) に入れる。受信 SUBSCRIBE の購読者には、`send_video_to_peer_subscriptions` が LOC property を組み立て直して送る (`media_cache` には入れない)。
  - 音声: `deliver_audio_chunk` が `send_audio_datagram` / `send_audio_stream` で PUBLISH に送り、`media_cache` に入れる。受信 SUBSCRIBE の購読者には、`send_audio_to_peer_subscriptions` が購読ごとに組み立て直して送る (`media_cache` には入れない)。終了時のフェードは、`flush_audio_fade` が PUBLISH と `media_cache` にだけ送る。
  - LOCMAF の映像・音声: 既存の経路があり、映像は `VideoInput::Locmaf` から `send_locmaf_input`、音声は `AudioInput::Locmaf` から `send_locmaf_audio_input` が `LocmafObject` を組み立てて送出する。`media_cache` へは `insert_without_properties` で入れる。本 issue はこの経路の挙動を変えない。
- live capture の音声の Timestamp は単調に増えるとは限らない。`src/audio_clock.rs` の `AudioTimestampClock` は、補正を「下がる方向は待たずに合わせる」ので、補正が 1 フレーム分を超えて下がると、次の chunk の Timestamp が直前より小さくなる。
  - 映像も、送出する Timestamp は単調に増えるとは限らない。`src/media_clock.rs` の `WallClockMapper` が単調増加を保証するのは、入力の時刻の換算までである。エンコーダが 1 つの入力から複数の出力を返すと、`crates/moq-pub/src/encoder.rs` の `output_timestamp_us` が `入力の時刻 + 出力の番号 × フレーム間隔` を付ける。この時刻が、次の入力の時刻を超えることがある。再エンコードの `assign_input_timestamps` も同様である。
- 定期再送の `handle_catalog_republish` は、送出エラーを次のように分類する。
  - `is_transport_session_end`: session の終了として扱う
  - `is_peer_stream_reset`: 送出を継続する
  - それ以外: エラーにする
- 音声は OBJECT_DATAGRAM 配送が既定で、`--audio-subgroup` で subgroup 配送に切り替える (`crates/moq-pub/src/cli.rs`)。
  - subgroup 配送では、明示された `--datagram-max-size` / `--audio-redundancy` を警告して無視する。
  - `--stream-mapping` には既定値 (`group`) がある。明示されたかどうかは `stream_mapping_explicit` (`is_explicit` の結果) で既に判定しており、locmaf の入力 (`--input-cmaf` / `--input-cmaf-audio`) との併用はエラーにしている。
- `crates/moq-pub/src/mp4.rs` の `Mp4VideoReader::open` は、最初の sample entry から codec 文字列と Video Config を取り出した後、sample entry 自体は保持しない。B フレームを含む MP4 は拒否する。
- H.264 / H.265 のエンコーダは `allow_frame_reordering: Some(false)` で動かす。LOC 経路は、1 frame に 1 つの Timestamp だけを送る。

### shiguredo_mp4 (2026.6.0-canary.3)

- `Fmp4SegmentMuxer` の tfdt (`base_media_decode_time`) は、track ごとに 0 から始まり、`Sample.duration` の累積で進む。起点や各セグメントの tfdt を外から指定する API はない。track_ID は `tracks.len() + 1` で採番する。
- `Fmp4SegmentMuxer::init_segment_bytes` は、`create_media_segment_metadata` に渡された sample の sample entry から init segment を作る。sample を 1 つも渡していなければ `EmptyTracks` を返す。
  - init segment の ftyp は、既定 (`SegmentMuxerOptions::cmaf` を指定しない場合) では major brand が `iso5`、compatible brands が `iso5` / `iso6` / `mp41` (と codec 由来の brand) である。canary.3 は `cmaf` を指定すると `cmfc` / `cmfs` を出力できる。
  - trex の既定値は、duration / size / flags がいずれも 0 である。
- `MoofBox` / `MfhdBox` / `TrafBox` / `TfhdBox` / `TfdtBox` / `TrunBox` / `MdatBox` と `SampleFlags::from_fields` は公開されている。
- sample entry の構築関数として、`build_av01_box` / `build_avc1_box` / `build_hev1_box` / `build_hvc1_box` / `build_vp08_box` / `build_vp09_box` / `build_opus_box` / `build_mp4a_box` がある。`build_vp09_box` は、keyframe または intra-only frame の header を要求する。
- `Fmp4SegmentDemuxer` は、size / flags を trun → tfhd → trex の順に探し、`!flags.sample_is_non_sync_sample()` を keyframe とする。

## CMSF-01 と MSF-02 / MoQT-23 のずれ

| 項目 | CMSF-01 | MSF-02 / MoQT-23 | 本実装の扱い |
| --- | --- | --- | --- |
| Object から Stream への割り当て | 定めない | §6: packaging が定めない限り Subgroup 0 に置く (SHOULD)。`streamMapping` は `loc` 専用 | cmaf の Object はすべて Subgroup 0 に置く。datagram は使わない。`packagingMetadata` は載せない |
| Group 内の keyframe 数 | §3.4: Group は 1 つ以上の独立符号化列を含む。§3.6.2 の例は Group の途中に SAP type 3 を置く | §4.3: keyframe 間隔の異なる track を同じ altGroup に置く場合、Group に複数の keyframe を置いてはならない (MUST NOT) | 1 GOP = 1 Group とし、keyframe は先頭の 1 つだけにして両方を満たす。食い違いは `docs/msf.md` の CMSF の節に記載する |
| moof 内の Box 名 | §3.3: moof が「Track Box (trak) with a Track ID (track_ID)」を含む | (ISO BMFF では moof が持つのは traf / tfhd の track_ID) | traf / tfhd の track_ID を init segment の trak と一致させる、と読み替える |

## 設計方針

本 issue の変更対象は loc と cmaf の packaging である。locmaf の media 経路 (映像・音声) とカタログの挙動は変えない。

### CLI と Object の形

- CLI に `--packaging <loc|cmaf>` を追加する。既定は `loc` である。cmaf は、moq-pub が扱う全 codec (AV1 / H.264 / H.265 / VP8 / VP9 / Opus / AAC) を対象にする。
  - 0476 が追加した `--input-cmaf` は packaging を `locmaf` に固定する。0480 が追加した `--input-cmaf-audio` も、その音声 track を `locmaf` に固定する。`--input-cmaf` / `--input-cmaf-audio` と `--packaging` の併用は英語のエラーにする。`--packaging` の値集合に `locmaf` を含めない。
- cmaf の Object は 1 sample 分の CMAF chunk とし、LOC と同じく 1 sample を 1 Object にする。
  - 映像は 1 GOP を 1 Group とし、Group 先頭の Object を keyframe にする。Group の境界と CMAF Fragment の境界は一致する。
    - CMSF-01 §3.4 が求めるのは「Group が SAP type 1 か 2 の Object で始まること」であり、SAP type 2 は先行ピクチャを許すため keyframe より広い。
    - 本実装は B フレームを扱わない (エンコーダは `allow_frame_reordering: Some(false)`、`--input-mp4` のパススルーは B フレームを含む MP4 を拒否する) ので先行ピクチャが現れず、keyframe は SAP type 1 か 2 のいずれかになる。どちらでも CMSF-01 §3.4 の条件を満たす。
  - 音声は現状どおり 1 フレームを 1 Object・1 Group にし、すべての sample を sync sample にする。
  - 映像と音声は別の CMAF track にする (CMSF-01 §3.2 の CMAF Track と MOQT track の直接対応)。
  - cmaf の Object には LOC property を付けない。Subgroup の PROPERTIES ビットを立てず、Object に Properties Length も載せない (MoQT-23 §11.3.1)。cmaf でも `SubgroupWriter::new` の `has_properties` には `false` を渡す。
    - LOC property を付けない根拠は、LOC-05 §2.2 が LOC のコンテナ形式で符号化した media object だけを LOC Public Properties の対象とし、CMSF-01 §3.3 が cmaf の Object payload を moof + mdat と定めていることである。
  - `media_cache` には `MediaCache::insert_without_properties` で入れ、FETCH 応答の `serve_fetch_entries` は保持した Object の `has_properties` をそのまま使う。既存の per-object の `has_properties` 経路をそのまま使うので、packaging で分ける処理は足さない。
- Object はすべて Subgroup 0 に置く (MSF-02 §6)。
  - cmaf では、既存の警告判定より前に音声の datagram 配送を無効にする。`--audio-subgroup` の指定がなくても、音声は subgroup で送る。明示された `--datagram-max-size` / `--audio-redundancy` は、subgroup 配送のときと同じく警告して無視する。
  - `--stream-mapping` が明示されていれば (`stream_mapping_explicit` で判定する)、エラーにする。

### tfdt と chunk の組み立て

- tfdt には、LOC 経路で Timestamp として送る値をそのまま使う。timescale は次のとおりとする。
  - live capture では、timescale を 1,000,000 とし、tfdt を capture の timestamp (Unix epoch からのマイクロ秒) とする。映像と音声が同じ時計に載るので、先頭 sample の capture 時刻の差がそのまま tfdt の差になる。
  - `--input-mp4` / `--input-mp4-reencode` では、timescale を LOC 経路の Timescale と同じ入力 track の timescale とし、tfdt を入力ファイル由来のメディア時刻とする。映像と音声は同じファイルの時間軸に載る。
  - track ごとに tfdt を逆行させない。tfdt は sample の decode time であり、chunk の並びで減ってはならない。
    - 映像・音声の両方の track で、Timestamp が直前の chunk の tfdt 以下になる場合だけ、tfdt を「直前の tfdt + 1」(timescale 単位) にし、英語の debug ログを出す。この処理は、track ごとの chunk の組み立てに置く。
    - 下限を「直前の tfdt + 名目の duration」にはしない。映像の `WallClockMapper` が保証するのは、入力の時刻の刻みがメディア時刻の差の半分より大きいことまでである。名目の duration を下限にすると、収束中や丸めの差で、逆行していない普段の chunk にも揃えが入るためである。
    - それ以外は LOC の Timestamp と同じ値を使う。
- `Fmp4SegmentMuxer` が作る media segment は、この決め方に使えない。tfdt が track ごとに 0 から始まり、duration の累積で進むため、次の 2 つが起きる。
  - 映像と音声の先頭 sample の時刻の差が失われ、開始時点で同期がずれる。
  - 名目の duration を累積すると、フレーム落ちのたびに capture 時刻とのずれが積み上がる。
- そのため moq-pub は `Fmp4SegmentMuxer` を init segment の生成にだけ使い、各 chunk は `shiguredo_mp4::boxes` の box で組み立てる。
- init segment は track ごとに `Fmp4SegmentMuxer` を作って生成する。
  - 最初の sample を `create_media_segment_metadata` に 1 回渡して sample entry と timescale を学習させ、`init_segment_bytes` で init segment を得る。このとき返る media segment は使わない。
  - 映像の最初の sample は keyframe であることを前提とする (`--input-mp4` は `Mp4VideoReader::open` が最初のキーフレームまで読み飛ばし、ライブキャプチャと `--input-mp4-reencode` は実エンコーダの先頭フレームがキーフレームになる)。VP9 の sample entry は keyframe の header から作る必要があるため、この順序が必要になる。
    - 前提が崩れた場合 (先頭の映像 sample がキーフレームでない) は、その sample を捨て、キーフレームが届くまで保持しない。キーフレームが届かないまま入力が尽きた場合は、確定できないため英語のエラーを返す。
- sample entry の出どころは次のとおりである。
  - `--input-mp4`: 元の MP4 の sample entry を使う。`Mp4VideoReader::open` が読んだ最初の sample entry を保持してループへ渡す。sample entry が 2 種類以上ある MP4 は、cmaf では `open` の時点で拒否する。
  - live capture と `--input-mp4-reencode`: エンコーダ出力から作る。
- moof の構成は次のとおりである。mfhd と traf (tfhd / tfdt / trun) で moof を組み、続けて mdat を置く。
  - mfhd: sequence_number は track ごとに 1 から増やす。
  - tfhd: track_ID には init segment の trak の track_ID (1) を使い、`default_base_is_moof` を立てる。ftyp の brand は `iso5` 系なので、このフラグを使える。
  - tfdt: 毎 chunk に書き、version 1 (64 bit) にする。Unix epoch マイクロ秒は u32 に収まらないためである。
  - trun: sample ごとに次を書く。trex の既定値は duration / size / flags が 0 で、tfhd にも既定値を置かない。そのため trun に書かないと、demux 側で size 0 になり、すべての sample が keyframe と判定される。
    - duration: 名目値とする。映像は fps から、音声は codec のフレーム長から求める。tfdt を毎 chunk 書くので、誤差は累積しない
    - size
    - flags: `SampleFlags::from_fields` で組む。keyframe は sync sample、それ以外は non-sync sample とする
  - trun の data_offset: trun に 1 つ書く値で、moof の先頭から mdat の payload までの距離とする
  - composition offset は書かない。LOC 経路と同じく、エンコーダ出力の timestamp を表示順 = 復号順として扱う前提である。H.264 / H.265 は `allow_frame_reordering: Some(false)` で、パススルーは B フレームを含む MP4 を拒否する。
- sample entry の作り方 (live capture と `--input-mp4-reencode`)。値の出どころは codec ごとに次のとおりとする。
  - H.264 / H.265:
    - 使う値は keyframe の `EncodedFrame::video_config` (avcC / hvcC のレコード本体) である。
    - このレコード本体には box header がない。そのため、先頭に 8 バイトの box header (size と `avcC` / `hvcC`) を付けてから `AvccBox` / `HvccBox` として decode する。`AvccBox::decode` は box header を要求するためである。
    - H.264: decode した `AvccBox` の SPS / PPS のリストを `build_avc1_box` に渡す。`H264SampleEntryConfig` の length_size は、`length_size_minus_one` を `LengthSize::from_length_size_minus_one` で変換して入れる。
    - H.265: `HvccBox` は VPS / SPS / PPS を `nalu_arrays` にまとめて持つので、nal_unit_type 32 / 33 / 34 の配列から取り出して `build_hvc1_box` に渡す。
      - `H265SampleEntryConfig` は、length_size を同じく変換して入れ、`avg_frame_rate` を `AVG_FRAME_RATE_UNSPECIFIED`、`constant_frame_rate` を `H265ConstantFrameRate::Unknown` とする。moq-sub の録画 (`build_video_entry`) と同じ値である。
  - AV1: keyframe の Video Config (Sequence Header OBU) を `build_av01_box_from_config_obus` に渡す。moq-sub の録画に前例がある。
  - VP8:
    - keyframe の frame header を `bitstream::vp8::parse_frame_header` で解析し、`Vp8SampleEntryConfig` の width / height に、得た幅と高さを入れる。
    - 色特性はビットストリームから得られない。そのため `colour_primaries` / `transfer_characteristics` / `matrix_coefficients` は 2 (unspecified、ISO/IEC 23001-8) とし、`video_full_range_flag` は false とする (実装判断)。
  - VP9:
    - keyframe の frame header を `bitstream::vp9::parse_frame_header` で解析して `build_vp09_box` に渡す。
    - `Vp9SampleEntryConfig` の width / height には、header の幅と高さを入れる。`level` は `LEVEL_UNDEFINED` (0) とし、色特性は VP8 と同じく 2 (unspecified) とする。
  - Opus: OpusHead を組むときと同じ値を `OpusSampleEntryConfig` に入れる。moq-pub の `encoder/audio.rs` の `audio_config` が使う `OpusHead::new` に合わせ、チャンネル数と入力サンプルレートはエンコーダ設定の値、pre_skip と output_gain は 0 とする。OpusHead のバイト列を解析する必要はない。
  - AAC:
    - エンコーダの AudioSpecificConfig を `bitstream::aac::parse_audio_specific_config` で解析し、`build_mp4a_box` に渡す。
    - `Mp4aSampleEntryConfig` は、`es_id` を `EsDescriptor::MIN_ES_ID`、`buffer_size_db` を 0、`max_bitrate` / `avg_bitrate` を `config.audio_bitrate` (CLI の値で単位は kbps) を 1000 倍した bps とする (実装判断)。既存の `encoder/aac.rs` と `src/msf/catalog_builder.rs` も同じく 1000 倍して bps に換算している。
- 配信中に sample entry が最初のものから変わった場合は、英語のエラーログを出して終了する。init segment を差し替えると、独立カタログの再送と購読側の再初期化が必要になり、本 issue の範囲を超えるためである。
  - 検出は、live capture と `--input-mp4-reencode` の映像の keyframe ごとに行う。その keyframe から上の方法で組み直した sample entry を、最初のものと比べる (`SampleEntry` は `PartialEq` を実装している)。
  - `--input-mp4` のパススルーでは検出しない。元の MP4 の sample entry を使い、`Mp4VideoReader::open` が sample entry を 1 種類に限るためである。組み直した entry は元の entry と一致しない (unknown box や compressorname の違い、`hev1` が `hvc1` になる) ので、比べると誤って終了してしまう。
  - 音声は、エンコーダの設定が配信中に変わらないので比べない。
  - 比べる処理は I/O を持たない関数に切り出し、単体テストで固定する。
- chunk のバイト列は、1 sample につき 1 回だけ組み立てる。mfhd の sequence_number も 1 回だけ消費する。
  - 組み立てたバイト列を、同じ Object を送るすべての経路で同じものとして使う。経路は、PUBLISH の writer、受信 SUBSCRIBE の購読者 (`send_video_to_peer_subscriptions` / `send_audio_to_peer_subscriptions`)、`media_cache` (FETCH) である。
  - 終了時のフェード (`flush_audio_fade`) は、まだ送っていないチャンクを次の Group で送るもので、既に送った Object の送り直しではない。フェードの chunk も、同じ音声 track の組み立ての状態で組む。具体的には、mfhd の sequence_number を続きから使い、逆行防止に直前の tfdt を使う。組んだバイト列は PUBLISH と `media_cache` で同じものを使う。別の組み立て状態で組むと、終了時に sequence_number や tfdt が戻り得る。
  - 経路ごとに組み立てると sequence_number が食い違い、同じ Location の Object の payload が変わる。MoQT-23 §7.1 は「An endpoint that receives a duplicate Object with a different Delivery Mode, Subgroup ID, Priority or Payload MUST treat the track as Malformed.」と定める。

### カタログの確定

init segment を作るには sample entry が要る。H.264 / H.265 / AV1 / VP9 などは、エンコーダの出力を見るまで sample entry を作れない。そのため cmaf では、配信する track の最初の保持 sample (映像は最初のキーフレーム) がループに届くのを一律に待つ。現状ではエンコードが `run_publisher_loop` の中にあるため、cmaf ではカタログ未確定のままループに入る。loc では現状の順序 (ループに入る前に `prepare_catalog`) を変えない。

- 状態の持ち方:
  - `PreparedCatalog` から `handle` を外に出す。`handle` は media の送信にも使う session の handle なので、カタログの確定前からループが持つ。
  - `json` と `group_id` を 1 つの `Option` にまとめる。`None` がカタログ未確定を表す。Group ID は、既存の `republish_catalog_at_next_group` と同じく送信の成否によらず進める。
  - `location` は別の `Option` とする。cmaf では、カタログ Object が PUBLISH または受信 SUBSCRIBE の購読 filter を通った時点で `Some` にする。session 層が Largest Object を記録する条件と揃えるためである。loc は既存の更新規則を維持する (下の「location の更新規則」)。
  - cmaf のメディア送出を開始できるのは、完全カタログ Object をいずれかの購読に正常に送出した後とする。`json` の確定や filter の Pass だけでは開始しない。`location` は filter 通過後に送信が失敗しても更新され得るため、初回送出の完了は別に記録する。再送の失敗で未公開には戻さない。
  - 送り直しの可否は `json` の有無で判断する。カタログの FETCH への応答可否は `location` と `json` の有無、fill fetch への応答可否は `location` の有無で判断する。
  - loc でも同じ状態の型を使う。loc は、ループに入る前の `prepare_catalog` の結果から、カタログが公開済みで `location` がある状態で始める。
  - `CatalogContext` の組み立てを `prepare_catalog` から切り出す。現状の `prepare_catalog` と同じく、`start_input_tasks` より前に `prepare_catalog_tracks` の結果から作り、ループまで持ち越す。init segment の欄は cmaf の track だけ空にする。
  - locmaf の track は既存の値を保持する。空にすると locmaf のカタログから CMAF Header が消えるためである。loc の track は元から `None` である。確定時に cmaf の track の値を埋める。
- 初回カタログ公開までのメディアの扱い:
  - 初期化に必要な sample entry を得るための取得・エンコードは行う。最初の保持 sample (映像は最初のキーフレーム) から順に保持し、カタログの初回送出が完了するまでメディア Object の採番、送出、`media_cache` への登録は行わない。`flush_audio_fade` からも未公開のメディアを送出しない。
  - cmaf では、上限を掛ける phase はカタログ確定までとする。保持する sample 数と合計バイト数に上限を設け、上限は設定値から一意に導けないため実装時に定数として決め、単体テストで固定する (目安は sample 数 600 件、合計 64 MiB)。保持そのものは初回送出の完了まで続くが、確定後は新規のメディア入力を読み出さないため、保持量は確定時点で固定される。
    - 数え方は、保持する全 track の sample 数の合計と、保持する sample のエンコード済み payload のバイト数の合計とする。track ごとには数えない。metadata (Timestamp / sample entry / 組み立て後の moof + mdat) のバイト数は含めない。
    - この上限は、必要な sample (映像はキーフレーム) が揃わないまま入力を読み続けないための期限である。relay が catalog の購読を PAUSED にしたまま戻らない場合は、確定後に新規入力を読まないため保持量の増加を伴わず、この上限の理由にしない。
    - `--input-mp4-reencode` は 1 つのリーダーが映像・音声を供給するため、片方の最初の sample が来たことだけを理由にその入力を止めない。
    - 上限を超えるか、必要な sample を揃えられないまま入力が尽きた場合は、メディアを公開せず英語のエラーを返す。
  - カタログ確定後に初回送出を待つ間は、制御イベントとカタログの再送を引き続き処理し、新たなメディア入力は読み出さない。`run_publisher_loop` は、初回送出が完了したら新規入力の到着を待たず、保持した sample を track ごとに元の順序で通常の送出経路に渡してから新規入力の処理を再開する。最初に公開する映像 Group はキーフレームから始める。
    - 「新たなメディア入力を読み出さない」は、`run_publisher_loop` の `select!` の映像 / 音声の入力分岐に、初回送出完了を条件とするガードを付けて実現する。`--input-mp4-reencode` は 1 つのリーダーが両 track を供給するため、映像だけを止めずに両方の分岐を同時に止める。
  - この順序は publisher の送出処理の順序である。別々のストリームを流れる Object の受信順序は保証しない。
- 確定の契機: 有効な track の最初の保持 sample が揃った時点とする。映像は最初のキーフレームを保持 sample とし、キーフレームでない sample は捨てて数えない。
  - 配信する track は、映像と音声のうち有効なもの (`config` の映像・音声の有効フラグ) である。`--no-video` / `--no-audio` で外した track、`--input-mp4` の音声 (映像のみを配信する)、再エンコードで対応する音声がない場合の音声は待たない。
  - `handle_video_input` / `handle_audio_input` は、初回公開前の sample を保持し、各 track の最初の保持 sample の sample entry と timescale をループの状態に記録する。カタログの確定と送出は行わない。映像の最初の sample がキーフレームでない場合は、その sample を捨てて保持しない。
- 確定を実行する場所: `run_publisher_loop` の中で、`handle_video_input` / `handle_audio_input` から戻った直後に、確定の契機を満たしたかを確かめて、専用の関数で確定する。
  - media の送信の結果処理 (`handle_video_input_outcome` など) の中では確定しない。
  - 理由は、media の結果処理が `is_peer_stream_reset` に media 固有の後始末 (現在の Group の writer を捨てて Group ID を進める) を結び付けているからである。カタログの送出エラーがそこへ流れると、カタログの stream の reset が映像の reset として扱われる。
  - 確定の関数は、カタログの送出に必要な状態をループの状態から受け取る。
    - 送出に使うもの: `client`、`handle`、`data_plane`、`catalog_request_id`、`catalog_publish_target`、`peer_subscriptions`
    - 組み立てに使うもの: `CatalogContext`、記録した sample entry、`config.url.cat_tokens`
    - 結果を書き込むもの: カタログの状態 (下の型)、`session_ended`
    - `client` / `handle` / `data_plane` は `replace_with_migrated_session` で差し替わる値なので、確定時点の値を参照する。
- 確定の手順: 確定の契機で、次の順に処理する。
  1. init segment を作り、`CatalogContext` に入れる。
  2. その時点の `cat_tokens` で `CatalogContext::json` を組み立てる。
  3. 現状の `prepare_catalog` と同じく、`group_id::allocate_initial_group_id` で Group ID を払い出す。`json` と `group_id` を `Some` にする。ここでカタログは確定する。
     - 手順 1〜3 のいずれかが失敗した場合 (init segment の生成、`CatalogContext::json`、Group ID の払い出し) は、英語のエラーで終了する。カタログを組めないまま続けても、購読者は起動できないためである。こちらは組み立ての失敗であり、手順 4 の Skip とは扱いを分ける (理由は手順 5 に書く)。
  4. `catalog_sink` → `republish_catalog_at_group` の経路で、その Group にカタログを送る。この経路を使うのは、確定前に catalog の PUBLISH が request 単位で移行していても、現在の送り先に送るためである。
     - 送出の結果は、`Result` ではなく次の情報を持つ結果型 (例: `CatalogPublishResult`) で返す。`Result` にすると、`Err` のときに filter の結果を呼び出し元へ渡せないためである。
       - PUBLISH 購読の filter の結果 (filter の判定まで進まなかった場合は「なし」)
       - PUBLISH 側の送出エラー (なければ「なし」)
       - 受信 SUBSCRIBE の購読のどれかで filter を通過したか、および、どれかに正常に送出したか
     - filter の結果と送出の結果を分けて取り出せるようにする。正常な送出とは、filter が Pass で、Object の書き込みと `finish` が成功したことを指す。
       - 現状の `SubgroupWriter::write_object` (`crates/moq-pub/src/stream_writer.rs`) は、filter を通った後の SUBGROUP_HEADER や payload の送信が失敗すると、`Err` だけを返して Pass を捨てる。
       - そこで、filter の結果と送出の結果を両方返すメソッドを `SubgroupWriter` に追加する。既存の `write_object` はそのメソッドを使って現状と同じ戻り値を返し、media 経路などの他の呼び出し元の挙動は変えない。
       - `catalog::publish_catalog_object` は追加したメソッドを使い、`finish` の失敗も含めて、filter の結果と送出エラーを分けて返す。`catalog::send_catalog` は既に `publish_catalog_object` を使っているので、戻り値の変更に追従させる (Skip をエラーにする挙動は変えない)。
     - `republish_catalog_at_group` と `republish_catalog_at_next_group` は、上の結果型を返すように変える。
       - PUBLISH 側の送出エラーがあれば、現状どおり受信 SUBSCRIBE の購読者への送出を行わずに返す (`.await?` と同じ順序)。
       - 受信 SUBSCRIBE 側の送出エラーは、現状どおりログにして続ける。
       - 関数の中では `location` や初回送出完了の状態を更新しない (`republish_catalog_at_next_group` の引数 `catalog_location: &mut Location` をやめる)。
       - 呼び出し元 (送り直しの 5 経路と確定の関数) は、結果型で `location` と初回送出完了の状態を更新した後、PUBLISH 側の送出エラーを扱う。
       - エラーの分類と扱いは経路ごとに現状のままとする。
         - 3 分類 (`is_transport_session_end` / `is_peer_stream_reset` / それ以外) で扱うのは、`handle_catalog_republish` と確定の関数だけである。
         - 他の 4 経路 (`apply_republished_request` / `handle_publisher_request_event` / `republish_catalog_on_migrated_session` / `handle_migrated_catalog`) は、状態を更新した後、現状どおり英語の warn ログを出して続ける。
     - `location` の更新規則は packaging で分ける。
       - cmaf: PUBLISH または受信 SUBSCRIBE の購読 filter が 1 つでも Pass なら更新する。送出エラーの有無は問わない。session 層が Largest を記録する条件と揃えるためである。
       - loc: PUBLISH 購読の filter の結果が Pass で、かつ PUBLISH 側の送出エラーがない場合だけ更新する。現状の `if published == ObjectFilterOutcome::Pass` (`.await?` の後) と同じであり、loc の挙動はこの issue では変えない。
  5. カタログ送出の結果は次のように扱う。カタログの送出エラーは media の結果処理に渡さない。
     - 完全カタログを PUBLISH または受信 SUBSCRIBE の購読に正常に送出したら、初回送出完了とする。初回の試行だけでなく、送り直しで初めて正常に送出した場合も同じである。
     - 全購読で Skip した場合は `location` を更新しない。PAUSED などで初回送出が完了していなければ、メディアを公開せずに定期再送や catalog の SUBSCRIBE 受理時の送り直しを待つ。Skip はエラーにしない。
       - Skip をエラーにしない理由は、cmaf の確定がループの中で起きるためである。relay が catalog の購読を PAUSED にした後に確定し得るので、そこで終了すると loc 経路には無い終了経路ができる。loc は `prepare_catalog` → `send_catalog` が Skip をエラーにするが、それはループに入る前に公開する経路だからである。
     - 確定時に PUBLISH 側で送出エラーが起きた場合は、`handle_catalog_republish` と同じに分類する。`is_transport_session_end` なら `session_ended` を立てて `LoopFlow::Break` を返す。`is_peer_stream_reset` なら英語のログを出して続ける。それ以外は `close_on_message_error` の後にエラーを返す。filter を通過して `location` が更新されても、正常なカタログ送出が一度もなければメディアは公開しない。
- 初回カタログ公開待ちの制御要求は保留しない。
  - catalog とメディアの SUBSCRIBE は受理できる。対象の track に Largest Object がなければ、SUBSCRIBE_OK の LARGEST_OBJECT は省略する (MoQT-23 §9.19.17)。カタログ確定前なら catalog の購読者には確定時に、確定済みなら受理時の送り直しでカタログ Object を送る。初回カタログ公開前はメディア Object を送らない。
  - メディアがまだ公開されていない間のメディア FETCH は、MoQT-23 §3.2 に従い INVALID_RANGE を返す。未公開の sample は FETCH 用の `media_cache` に入れない。
  - `location` が `None` の間の catalog の FETCH は、Object がない状態として INVALID_RANGE で拒否する。根拠は MoQT-23 §3.2 の「If no Objects have been published for the track ... the publisher MUST return FETCH_ERROR with error code INVALID_RANGE.」である。
    - 購読がある場合は、session 層 (`src/session/fetch.rs`) が先に拒否する。
    - 購読がなく session 層が受理した FETCH は、moq-pub が拒否する。
    - そのために、`catalog_fetch_response` の Location 引数と `CatalogState` の `location` を `Option<Location>` にし、`None` を `InvalidRange` とする。
    - カタログの状態の `json` を `Option` にしたことに合わせ、`CatalogState.json` も `Option<&[u8]>` にする。catalog の FETCH では、`serve_peer_request` は `location` と `json` のどちらかが `None` なら INVALID_RANGE を返し、両方 `Some` のときだけ Object を送出する。
    - 確定の手順で `json` を `location` より先に設定するため、`location` が `Some` なら `json` も `Some` になる。fill fetch が `location` だけを見るのはこのためである。
  - catalog の fill fetch (`OpenFillFetchStream`) は、Largest Object がない間は session 層が開かない (`src/session/subscription/fill.rs`)。防御として、`location` が `None` なら `reject_fill_fetch` にする。
- 確定前の送り直しは飛ばす。
  - 送り直しの 5 経路 (`handle_catalog_republish` / `apply_republished_request` / `handle_publisher_request_event` / `republish_catalog_on_migrated_session` / `handle_migrated_catalog`) は、確定前はカタログの送出だけを飛ばす。
  - 同じ関数の中で行う PUBLISH の張り直しは、確定前も行う。具体的には、`republish_request_on_current_session` の新しい PUBLISH / `catalog_request_id` の差し替え / 旧 request への PUBLISH_DONE と、`handle_migrated_catalog` の PUBLISH_DONE / `catalog_request_id` / `catalog_publish_target` の更新である。確定時の送出は、その時点の送り先に向かう。
  - `cat_tokens_changed` のときの作り直しも、確定前は飛ばす。確定時の手順 2 が、その時点の `cat_tokens` で組み立てる。`replace_with_migrated_session` は確定前も `config.url` を更新する。
  - session 単位の移行では、移行先の session も未確定の状態のまま続け、確定した時点でカタログを送る。
- カタログの状態の判断は、I/O を持たない型に切り出す。既存の `shiguredo_moqt::msf::group::GopTracker` と同じく、その型の単体テストで状態遷移を固定する。疑似キャプチャの入力とイベントの到着順は `run_publisher_loop` の `select!` で決まらず、モックも使えない (AGENTS.md) ためである。型が持つ判断は次のとおりである。
  - 確定の契機: 有効な track ごとに最初の保持 sample を記録し、未確定 (`json` がない) のときだけ、全部揃ったかを返す。映像はキーフレームだけを保持 sample として記録し、破棄した非キーフレームは数えない
  - 保持量の上限: 保持する sample 数と payload のバイト数が、それぞれの上限内かを返す。上限は sample 数とバイト数で別の実装時の定数とし、単体テストから参照できるようにする
  - カタログを送ってよいか・作り直してよいか: `json` があるか。送り直しの 5 経路と、`cat_tokens_changed` のときの作り直しが参照する
  - `location` と初回送出完了の更新: 送出の結果型を受けて、それぞれの規則で更新する
  - カタログの FETCH に応答できるか: `location` と `json` があるか。fill fetch に応答できるか: `location` があるか
  - メディアを公開できるか: 完全カタログの初回送出が完了したか
- PUBLISH の張り直し・PUBLISH_DONE・送り先の更新・catalog の SUBSCRIBE の受理という I/O は、既存の経路を変えずに使う。
  - 送り直しの 5 経路は、カタログを送る直前に型の「送ってよいか」を参照し、送出結果で状態を更新してから、PUBLISH 側の送出エラーを経路ごとの現状の扱い (上記) で処理する。
  - これらの I/O は型の判断を通らないので、型の単体テストの対象にしない。
- 確定時の送出では、その時点でループが持つ `handle` / `catalog_request_id` / `catalog_publish_target` を参照する。確定前にこれらを別の変数へ写して持ち越さない。こうすると、確定前に `replace_with_migrated_session` や request 単位の移行で差し替えられた値で送られる。
- 確定後は、init segment を `initDataList` の `inline` entry に Base64 で入れ、track の `initRef` から参照する。
  - cmaf の track は Video Config / Audio Config を Object property で送らない (cmaf の Object には LOC property を付けない)。そのため MSF-02 §12.2 の object-property の initRef は掛からず、object-property の initDataList entry とそれを指す initRef は載せない。
  - 1 つの track が持てる initRef は 1 つ (MSF-02 §5.2.14) なので、cmaf の track の initRef は CMSF-01 §3.1 の inline entry だけを指す。0467 は、cmaf の track の initRef が inline 以外の entry を指すカタログを `InvalidCatalog` にする。
  - init segment の Base64 化はルート crate の `build_catalog_json` が行う (0476 の配管。ルート crate は `base64ct` を既に依存に持つ)。moq-pub に Base64 の crate は追加しない。
  - catalog の track には `packaging: "cmaf"` と `initRef` を載せる。`CatalogContext` が init segment を持つので、`cat_tokens_changed` で作り直すカタログにも initDataList と initRef が載る。
  - packaging によるカタログの分岐は、`shiguredo_moqt::msf::catalog_builder::build_catalog_json` まで packaging を渡して行う。0476 が `VideoTrackParams` / `AudioTrackParams` に packaging と init segment の欄を足し、`build_catalog_json` を loc / locmaf で分ける。本 issue はその分岐に cmaf を足す。
    - `loc`: 現状どおり `MsfPackaging::Loc`、`packagingMetadata` に `streamMapping`、`video_config_in_objects` / `audio_config_in_objects` が真の track に object-property の initRef を載せる。
    - `cmaf`: `MsfPackaging::Cmaf`、`packagingMetadata` を載せない、`video_config_in_objects` / `audio_config_in_objects` を常に偽にして object-property の entry と initRef を載せない、track ごとに inline entry を 1 つ `initDataList` に載せてその track の `initRef` から指す。
    - 映像と音声で inline entry は分ける (track ごとに init segment が異なる)。
    - `CatalogContext` の `CatalogVideoTrack` / `CatalogAudioTrack` が packaging と init segment を持ち、`json` の組み立て時に `build_catalog` へ渡す。

### 範囲外

- prft による壁時計の同期 (0473)
- init segment の ftyp に CMAF の brand を付けること
  - canary.3 には `SegmentMuxerOptions::cmaf` があり、`cmfc` / `cmfs` を出力できる。
  - CMAF 本体 (ISO/IEC 23000-19) が `refs/` になく、CMAF header の brand 要件を確認できない。そのため本 issue では既定の ftyp (`iso5`) のまま送る。
  - brand の扱いは、CMAF 本体を確認したうえで別 issue にする。
- 配信中の sample entry の変更 (init segment の差し替え)
- SAP Type timeline track と Content Protection の発行
  - cmaf packaging の Content Protection は本 issue では扱わず、別 issue にする。0485 は LOCMAF の入力 (CMAF Header の pssh から `contentProtections` を組み立てる経路) だけを対象にしており、moq-pub が cmaf packaging の track に対して Content Protection を発行する経路は本 issue の範囲外である。
- altGroup (switching set) の配信。`build_catalog` は `alt_group` を設定しない

## 完了条件

- `--packaging cmaf` で、init segment を `initDataList` に載せたカタログを送ること。`cat_tokens` が変わる session 移行で作り直したカタログにも、init segment の inline entry とそれを指す initRef が載ること。cmaf のカタログの initDataList に object-property の entry がないこと。
  - loc のカタログが現状どおり `MsfPackaging::Loc` と `streamMapping` の `packagingMetadata` と object-property の initRef を持ち、挙動が変わらないこと。
- 1 sample ごとの Object (moof + mdat) を Subgroup 0 で送ること。音声も subgroup で送り、Object に LOC property を付けないこと。cmaf の Object を送る Subgroup は PROPERTIES ビットが 0 で、Object に Properties Length を載せないこと。PUBLISH と FETCH 応答のどちらも同じ形であること。
- tfdt は LOC の Timestamp と一致し、timescale は live capture では 1,000,000、`--input-mp4` / `--input-mp4-reencode` では入力 track の timescale であること。live capture では、tfdt が capture の Unix epoch マイクロ秒になること。
  - 例外は、Timestamp が直前の chunk の tfdt 以下になる場合だけである。その場合 tfdt は「直前の tfdt + 1」になり、track ごとに逆行しないこと。直前の tfdt より大きい Timestamp (間隔が名目の duration より短い場合を含む) は、そのまま使われること。
- trun の duration / size / flags が sample ごとに、data_offset が trun ごとに書かれていること。`Fmp4SegmentDemuxer` で demux した sample の size と keyframe 判定が送信側と一致し、時刻は送信側が決めた tfdt と一致すること。tfdt の揃えが発動した chunk では、demux した時刻が「直前の tfdt + 1」になること。
- 同じ Location の media の Object の payload (moof + mdat) のバイト列が、すべての経路で一致すること。経路は、PUBLISH、受信 SUBSCRIBE の購読者、FETCH (`media_cache`) である。
  - cmaf の Object は Properties を載せないので、Properties を含めた形でも経路ごとに一致すること (すべての経路で PROPERTIES ビットが 0)。
  - 音声の終了時のフェードの chunk が、同じ track の sequence_number と tfdt の続きで組まれ、PUBLISH と `media_cache` で同じバイト列になること。
- 完全カタログを正常に送出するまで、映像・音声の Object を採番・送出せず、`media_cache` にも記録しないこと。公開前の SUBSCRIBE は処理し、未公開のメディアの FETCH には INVALID_RANGE を返すこと。終了時の `flush_audio_fade` も公開前には送出しないこと。
- 初回カタログ公開後は、保持した sample を track ごとに元の順序で送り、映像はキーフレームから始まること。
  - カタログ確定までの保持量の上限は実装時の定数として定め、保持量がその定数を超えるとメディアを公開せずに英語のエラーを返すこと。単体テストで、定数内の保持は成功し、定数を超える保持は失敗することを固定すること。
  - 初期化に必要な sample が揃う前の入力枯渇では、メディアを公開せずにエラーを返すこと。先頭の映像 sample がキーフレームでなく、キーフレームが届かないまま入力が尽きた場合も同じくエラーを返すこと。
- 切り出した型の単体テストで、次の判断を固定すること。
  - 確定の契機: 有効な track の最初の保持 sample (映像は最初のキーフレーム) が揃った時点で揃ったと返すこと。映像の先頭がキーフレームでない場合に破棄した非キーフレームを契機に数えないこと (`--no-audio` と `--input-mp4` では音声を待たないこと)
  - 保持量の上限: 定数内の sample 数と payload のバイト数なら上限内と返し、sample 数とバイト数のどちらかが対応する定数を超えると上限超過と返すこと
  - カタログを送ってよいか・作り直してよいか: 確定前 (`json` がない) は否、確定後は可を返すこと
  - `location` の更新: cmaf では PUBLISH または受信 SUBSCRIBE の filter が 1 つでも Pass なら、書き込みに失敗しても `Some` になること。すべて Skip なら更新しないこと。loc では PUBLISH の filter が Pass で送出エラーがないときだけ更新すること (従来どおり)
  - カタログの FETCH / fill fetch: `location` が `None` の間は応答できない (INVALID_RANGE / `reject_fill_fetch`) と返すこと。`json` が `None` の場合も FETCH は INVALID_RANGE にすること
  - メディア公開の可否: カタログ確定だけ、すべての購読での Skip、filter 通過後の送出エラーのいずれでも不可であること。初回の試行または再送で PUBLISH / 受信 SUBSCRIBE のいずれかに完全カタログを正常に送出したら可になり、その後のカタログ再送が失敗しても可のままであること
- 確定を実行する関数について、次のとおりになること。
  - 送出エラーを `handle_catalog_republish` と同じ 3 分類で扱うこと。3 分類は `handle_catalog_republish` と共有する I/O を持たない分類関数に切り出し、その単体テストで固定する
  - media の結果処理に送出エラーを渡さないこと
  - 送出時に、その時点でループが持つ `handle` / `catalog_request_id` / `catalog_publish_target` を参照すること (確定前に写した値を使わないこと)
  - 上の 2 つは関数の構造で満たす要件である。モックを使えず、到着順も制御できないので、テストでは観測できない。コードレビューで確認する
- 手順 1〜3 が失敗したら英語のエラーで終了すること
- 配信中の sample entry の変化を検出する関数を、単体テストで固定すること (同じ設定の keyframe では変化なし、SPS や解像度が変わった keyframe では変化あり)
- 確定後の結果 (カタログの内容と FETCH への応答) を `peer_integration_tests` で確認すること。
- `--stream-mapping` を明示して `--packaging cmaf` と併用すると、エラーになること。
- `--input-cmaf` と `--packaging` を併用すると英語のエラーになること。0476 の `--input-cmaf` (locmaf) の挙動が変わらないこと。
- `--input-cmaf-audio` と `--packaging` を併用すると英語のエラーになること。0480 の `--input-cmaf-audio` (locmaf) の挙動が変わらないこと (回帰)。
- sample entry について、次のとおりになること。
  - `--input-mp4` で、sample entry が 2 種類以上ある MP4 を cmaf では拒否すること
  - 配信中に sample entry が変わったら、英語のエラーで終了すること
- `docs/msf.md` の CMSF の節に、moq-pub の配信形式と「ずれ」の判断を追記すること。
- `crates/moq-pub/README.md` について、次を行うこと。
  - 実行例とオプション表に `--packaging` を追加する。
  - 注意事項に、cmaf での制約を書く。制約は、`--stream-mapping` の明示がエラーになること、音声を subgroup で送ること、`--datagram-max-size` / `--audio-redundancy` を警告して無視することである。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

moq-pub に `--packaging <loc|cmaf>` を追加し、cmaf packaging の track を配信できるようにした。

- `--packaging` は既定 `loc` で、`loc` / `cmaf` だけを受理する。`--input-cmaf` / `--input-cmaf-audio` との併用、`--stream-mapping` の明示指定との併用は英語のエラーにした。cmaf では音声を常に subgroup で送り、`--datagram-max-size` / `--audio-redundancy` は警告して無視する。
- `crates/moq-pub/src/cmaf_packaging.rs` を追加した。
  - `init_segment` が cmaf ブランド (`cmfc` / `cmfs`) の init segment を `Fmp4SegmentMuxer` で組み立てる。
  - `ChunkWriter` が 1 sample 分の `moof` (mfhd + 1 traf (tfhd / tfdt / trun)) + `mdat` を組み立てる。tfdt は version 1 で、直前の tfdt 以下になる Timestamp だけ「直前の tfdt + 1」に揃える。trun には duration / size / flags / data_offset を書く。
  - codec ごとの sample entry 構築 (AV1 / H.264 / H.265 / VP8 / VP9 / Opus / AAC) を追加した。
- カタログの確定をループ内へ移した。`CatalogContext` を `prepare_catalog` から切り出し、cmaf では配信する全 track の最初の保持 sample (映像は最初のキーフレーム) が揃った時点で init segment とカタログを組み立てて送る。それまでの sample は保持し、保持量 (600 sample / 64 MiB) を超えたら英語のエラーで終了する。
- カタログの公開状態を `CatalogPublication` にまとめた。`location` は cmaf では filter が 1 つでも Pass すれば更新し、メディアの送出は完全カタログの初回送出が完了するまで行わない。カタログの FETCH と fill fetch は未公開の間は拒否する。
- メディアの経路を cmaf に対応させた。1 sample = 1 Object を Subgroup 0 で送り、PROPERTIES ビットを 0 にして Properties Length を載せない。chunk のバイト列は PUBLISH / 受信 SUBSCRIBE / `media_cache` で同じものを使い、FETCH も同じ形で返す。音声の終了時のフェードも同じ track の組み立て状態の続きから組む。
- 配信中の sample entry の変化 (キーフレームごとの組み直しの比較) と、`--input-mp4` の cmaf で sample entry が 2 種類以上ある入力の拒否を追加した。
- `docs/msf.md` の CMSF の節に moq-pub の配信形式を、`crates/moq-pub/README.md` に `--packaging` の実行例・オプション表・制約を追記した。
- テスト: `cmaf_packaging.rs` の単体テスト (全 codec の往復、tfdt の単調性、trun の全フィールド、sequence_number の継続)、カタログ / 公開状態 / 保持量の単体テスト、peer harness による統合テスト (MP4 入力・live capture・音声の subgroup 配送・経路ごとのバイト列一致・FETCH の Properties なし) を追加した。
