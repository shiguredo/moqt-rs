# moq-sub の LOCMAF 購読に対応する

- Created: 2026-12-02
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

moq-sub は `loc` packaging の track しか購読しない。そのため、LOCMAF の publisher が出す track は再生も録画もできない。本 issue では、moq-sub が `locmaf` packaging の映像 / 音声 track を購読し、CMAF chunk を再構成して再生と `--mp4` 録画に載せられるようにする。

LOCMAF 対応は複数の issue に分ける。本 issue は平文の LOCMAF だけを担当し、CENC は 0479 で扱う。実装順は 0470 → 0476 → 0478 → 0479 である。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0470 | カタログの Content Protection | 前提。`MsfTrack::content_protection_ref_ids` を使う。0470 の完了後に着手する |
| 0475 | カタログの `locmaf` packaging と Object codec | 実装済み (closed)。`LocmafObject` / `LocmafGroupState` / `LocmafChunk::reconstruct` / `LocmafTrackDefaults` を使う |
| 0476 | moq-pub の LOCMAF 配信 | 未実装の前提。E2E テストの送信側に使う |
| 0477 | moq-pub の LOCMAF + CENC 配信 | 0479 の E2E テストの送信側として前提にする |
| 0471 | moq-pub の cmaf 配信 | open で未実装。0476 が導入する packaging / init segment の配管を再利用する側になる |
| 0472 | moq-sub の cmaf 購読 | open で未実装。本 issue が導入する sample 単位の配送経路を再利用する側になる |
| 0478 (本 issue) | moq-sub の LOCMAF 購読 | 平文の LOCMAF の購読・再生・録画 |
| 0479 | moq-sub の LOCMAF で CENC のメタデータを扱う | 保護 track の録画と CENC メタデータの引き継ぎ |

## 現状

- `crates/moq-sub/src/pipeline.rs` の `receive_catalog` は `shiguredo_moqt::msf::selection::select_track` で track を選ぶ。`select_track` は `is_loc_packaging` が真の track だけを候補にし、この関数は `MsfPackaging::Loc` だけを真にする。そのため `locmaf` の track は購読対象にならない。
- `extract_video_info` は catalog の `streamMapping` を読む (`track.stream_mapping()`)。`extract_audio_info` は読まない。LOCMAF-02 §5 は `streamMapping` を定義しないため、LOCMAF の track では継承規則ではなく「解釈しない」扱いにする必要がある (0468 の方針を踏襲する)。
- Object payload は LOC property 前提である `deliver_video_object` / `AudioDelivery::deliver` が処理する。どちらも `LocProperties::decode` を通して `extract_timestamp_timescale` / `extract_video_config` / `extract_audio_config` / `is_video_keyframe` を使う。LOCMAF Object の payload は property block ではなく LOCMAF の要素列なので、この経路にはそのまま流せない。
- `build_stream_video_decoder` は codec 文字列からデコーダを作るだけで、codec 設定は受け取らない。設定は `decode_video_frames(payload, video_config, decoder)` → `VideoDecoder::decode(payload, config)` の経路で Object ごとに渡している。
- `--mp4` 録画は `crates/moq-sub/src/mp4.rs` の `Writer` が LOC の codec 設定から sample entry を作る (`build_video_entry` / `build_audio_entry`)。`build_video_entry` は av01 も作れる。
  - `Writer::accept_video` は keyframe と Video Config が揃うまで待ち、`Writer::build_entry` は Video Config がなければエラーにする。
  - LOCMAF の Object payload はそのまま sample ではないため、この経路にも流せない。
- `start_media_recorder` は `VideoTrackInfo` と音声の `(sample_rate, channels)` / codec から `VideoSetup` / `AudioSetup` を組み立てる。どちらの情報型も sample entry を持たず、`VideoSetup` は `codec` / `fps`、`AudioSetup` は `sample_rate` / `channels` だけを持つ。`AudioSetup` は `Copy` である。
- `Writer` は `Video` / `Audio` / `Finish` のメッセージしか持たず、映像 track を途中で放棄する API はない。
- `crates/moq-sub/src/decoder.rs` の `AudioDecoder::build(codec, sample_rate, channels)` は codec 設定を受け取らず、catalog の samplerate / channelConfig だけで構成する。
- カタログの更新はメディアの経路に届かない。起動時に解決した track は変更せず、カタログの状態だけを最新に保つ。
- `Fmp4SegmentDemuxer::handle_media_segment` は 1 回の呼び出しで moof + mdat を 1 組処理し、moof より前の box は読み飛ばす。`Fmp4SegmentDemuxer` は `Clone` である。
- 次の shiguredo_mp4 の型を参照する。
  - `demux::Fmp4SegmentDemuxer` と `mux::Fmp4SegmentMuxer` (後者は録画には使わず、テスト入力の生成に使う)。
  - `boxes::MoovBox` (`trak_boxes` / `mvex_box.trex_boxes`) と `TrakBox` (`tkhd_box` / `edts_box` / `mdia_box`)。
  - `demux::Sample::encryption_info` と `boxes::SampleEncryptionInfo`。
  - `demux::TrackInfo` は track_id / kind / duration / timescale / movie_timescale / edit_list を持つ。sample entry は `Sample::sample_entry` でしか得られない。
- moq-sub は Base64 の crate を直接依存に持たない。`src/msf.rs` の `MsfInitData` は `data` を文字列として保持するだけで、Base64 の decode は呼び出し側の責務である。workspace の `Cargo.toml` と `crates/tokio-moq/Cargo.toml` は `base64ct` を既に使っている。
- `read_video_fetch_stream` は 1 本の FETCH 応答で最大 `FETCH_RECENT_GROUPS` (4) 個の Group を処理し得る。

## 仕様の要点

### カタログ (§5)

- packaging 値は `"locmaf"` である。`packagingMetadata` に `version` キーが必須で、LOCMAF-02 が定める version は `0.4` である。
- 受信側は、未対応の version、または `version` キーを持たない LOCMAF track を購読してはならない (MUST NOT)。同じ source を別の packaging でも提供している場合は、そちらを選んでもよい (MAY)。
- `initRef` は全 role で必須である。参照先の `initDataList` entry の type は問わず、`inline` が一般的である。
- LOCMAF は `streamMapping` を定義しない。LOCMAF track は 1 group の Object を単一の subgroup に載せる (§3)。
- CMAF Header (ftyp + moov) は `initRef` 経由で運ぶ (§6)。moov は単一の trak を持たなければならない (§4.1)。
- DRM は CMSF の `contentProtections` / `contentProtectionRefIDs` で通知する (§5)。本 issue は平文だけを扱う。

### Group / Object (§3, §7)

- 1 MOQT group = 1 CMAF segment、1 MOQT Object = 1 CMAF chunk である。
- 1 group の全 Object は単一の subgroup に載る (MUST)。Datagram Delivery Mode は使わない (MUST NOT)。
- group の最初の moof を持つ Object は full header でなければならない (MUST)。
- group 内の Object 欠落 (Object ID の飛び、subgroup stream の reset) を検出したら、以降の delta を適用してはならない (MUST NOT)。次の full chunk、次の rawBoxes Object、または次の group から再開する。
- moof を持つ Object は `genBox* → locmafHeader → mdat raw payload` である。もう 1 つの形は payload 全体が単一の rawBoxes 要素になる形である。
- rawBoxes Object の bytes は CMAF chunk そのものであり、再構成を要しない (§9.4)。

### 再構成と消費 (§15, §16)

- 受信側は effective 値と `LocmafTrackDefaults` から `LocmafChunk::reconstruct` で CMAF chunk を組み立てる。CMAF chunk は chunk interface の入力であり、`Fmp4SegmentDemuxer` にそのまま渡せる。
- frame interface を使う場合は `LocmafChunk` の accessor (`sample_byte_range` / `sample_duration_at` / `sample_flags_at` / `sample_composition_time_offset`) で sample ごとに取り出せる。
- CMAF Header から取り出すのは、単一 trak の track_ID、mdhd.timescale、trex の既定値、hdlr の handler type、elst の有無である。これらが `LocmafTrackDefaults` になる。

## 設計方針

### track の選択と警告

- `src/msf/selection.rs` に LOCMAF 用の判定を追加し、`locmaf` の track を購読候補に含める。`is_loc_packaging` の意味は変えず、`loc` と対応 version の `locmaf` をまとめて扱う新しい述語 (loc 系列の packaging か) を追加し、`select_track` がそれを使う。
  - `is_loc_packaging` は `pipeline.rs` のテストが名前で参照しているため、削除せずに残す。削除する場合は呼び出し元とテストを同時に直す。
  - `select_track` は純粋関数のままにする。version 不一致の `locmaf` と `contentProtectionRefIDs` を持つ track は述語の段階で除外し、警告は `receive_catalog` が catalog を 1 回走査して出す。ログは `shiguredo_moqt` (no_std) ではなく moq-sub が持つ。
- LOCMAF の購読可否は、`MsfTrack::locmaf_version()` が `LOCMAF_VERSION` と一致する場合だけ真とする。version が無い、または一致しない track は購読対象から外し、英語のログで 1 回だけ警告する。LOCMAF-02 §5 の MUST NOT に対応する。
  - 同じ catalog に `locmaf` と `loc` の同一 source があれば `loc` の track を選んでよい (MAY)。`cmaf` を選べるのは 0472 の完了後である。`select_track` は候補を順に見て最初に条件を満たす track を返すため、`locmaf` の track を除外しても `loc` の track が残っていれば購読は成立する。この挙動を doc コメントに書く。
  - `locmaf_version()` は 0475 で実装済みであり、本 issue では変更しない。
- `streamMapping` は `locmaf` の track では解釈しない。`extract_video_info` は packaging が `locmaf` のとき `track.stream_mapping()` を呼ばずに `StreamMapping::Group` を使う。0468 (loc 以外では解釈しない) が完了していれば同じ結果になるが、本 issue は 0468 の完了を前提にせず、この分岐を自前で持つ。
- LOCMAF の track では `StreamMapping::Group` を前提にする。LOCMAF-02 §3 が 1 group 1 subgroup を MUST としているためである。`object` モードの並べ替え経路 (`ObjectModeVideo`) は通さない。

### initDataList と `LocmafTrackDefaults`

- 起動時に解決した track のうち packaging が `locmaf` の track に限り、`initRef` が指す `initDataList` entry から CMAF Header の bytes を得る。
  - entry が `inline` なら Base64 を decode する。moq-sub に Base64 の crate を依存として加える (`base64ct`。`shiguredo-rust` の選定に従う)。
  - entry が `inline` 以外の場合は、CMAF Header を取得できないため、その track を購読対象から外して英語の警告を 1 回だけ出す。0475 は `locmaf` の initRef の type を問わないためである。取得手段 (track property / object property) の実装は本 issue の範囲外とする。
- CMAF Header のバイト列から `moov` を探して `MoovBox::decode` に渡す。`MoovBox::decode` は入力の先頭が `moov` であることを要求するため、`BoxHeader` でトップレベル box を走査し、`ftyp` を読み飛ばして `moov` のスライスを渡す。
- 次の前提を確かめる。満たさない場合は既存の `extract_video_info` の失敗と同じく、英語のエラーで起動を失敗させる。
  - `moov` の trak が 1 つだけで、その handler が `vide` か `soun` で、role (映像 / 音声) と handler が一致する。LOCMAF-02 §4.1 / §6 の「moov は単一の trak」に対応する。
  - `mvex` の trex が 1 つだけで、その track_ID が tkhd の track_ID と一致する。
  - stsd の entry が 1 つだけで、moq-sub が扱える種類 (avc1 / hev1 / hvc1 / av01 / vp08 / vp09 / Opus / mp4a) である。
  - sample entry の codec の種類が catalog の `codec` の種類と一致する。デコーダは catalog の codec から作るためである。
  - avc1 は avcC に SPS / PPS が、hev1 / hvc1 は hvcC に VPS / SPS / PPS がある。
- 得た値を `LocmafTrackDefaults` に組み立てる。`track_id` は単一 trak の tkhd、`timescale` は mdhd、`handler_type` は hdlr、`has_edit_list` は elst の有無、`trex` は mvex の trex から作る。
  - `has_edit_list` は `elst` の有無とする。`edts` の有無ではない (edts があっても elst を持たないことがある)。
  - `tenc` は `None` に固定する。CENC は 0479 の範囲である。本 issue では `contentProtectionRefIDs` を持つ track を購読対象から外し、英語のログで 1 回だけ警告する。
- 同じ init segment で `Fmp4SegmentDemuxer::handle_init_segment` を一度だけ呼び、初期化済みの demuxer を track ごとに保持する。stream ごとの task はそれを clone して使う。`handle_media_segment` は `&mut self` を取るので、共有して lock するより clone のほうが既存の stream ごとの処理と合う。
- カタログの更新はメディアの経路に届かない (現状どおり)。購読中に CMAF Header が変わる場合は扱わない。

### Object の受信と chunk の再構成

- LOCMAF の Object には専用の入口の関数を設ける。入力は次のとおりである。
  - Object payload
  - Object の位置 (Group ID / Object ID)
  - track ごとの `LocmafGroupState` (group ごとに作る)
  - `LocmafTrackDefaults` と、初期化済みの `Fmp4SegmentDemuxer`
  - 復号順の判定に使う Prior Object ID Gap
- 処理の順序は次のとおりである。
  - `LocmafObject::decode` で要素列を解析する。失敗した Object は破棄し、英語のログを出して `LocmafGroupState::reset` する。
  - `LocmafGroupState::apply` を呼ぶ。rawBoxes Object では state が reset されて `Ok(None)` が返る。`Err` のときは復号・録画に進まず、state を reset する。
  - rawBoxes Object なら `LocmafObject::raw_boxes()` の bytes をそのまま `Fmp4SegmentDemuxer::handle_media_segment` に渡す。rawBoxes は再構成を要さない完全な CMAF chunk であり、捨てない。state は reset 済みなので、次の moof を持つ Object は full から始まる。
  - それ以外は `LocmafChunk::reconstruct` で CMAF chunk を組み立て、`Fmp4SegmentDemuxer::handle_media_segment` で sample を取り出す。demux した sample は demuxer を借用しているので、所有する値 (mdat 内のデータ範囲・DTS・composition offset・duration・keyframe) に写してから使う。
  - 取り出した sample を既存の復号・送出・録画の経路へ渡す。判定 (重複・購読境界・復号順) と時刻付けの規則は、既存の LOC 経路 (`deliver_video_object` / `AudioDelivery`) と同じにする。sample 単位の配送は本 issue で導入し、0472 がそれを再利用する。
- Object 欠落の検出は session / application の責務である (0475 の範囲外)。LOCMAF の group は 1 本の subgroup stream に載るため、次のいずれかで欠落を検出したら `LocmafGroupState::reset` し、以降の delta を適用しない。
  - 同じ group の Object ID が 1 ずつ増えない (飛びがある)。
  - subgroup stream が reset された、または Object の読み取りが途中で終わった。
  - この場合、次の full chunk、次の rawBoxes Object、または次の group から再開する。再開できないまま group が終わった場合は、その group を捨てる。
  - `LocmafGroupState` の欠落判定は Object ID の連続性だけで行う。LOCMAF では Object ID の飛びがそのまま欠落であり、gap による意図的なスキップは扱わない。
  - 復号順の判定 (`VideoDecodeOrder`) には既存の Prior Object ID Gap の経路を使う。0476 の LOCMAF publisher は `has_properties: false` で Object Properties を載せないため `prior_object_id_gap_of` は 0 を返すが、Properties が届けばその値を渡す。
- 時刻と keyframe:
  - 表示時刻は、sample の DTS (tfdt と trun から求めたもの) を `LocmafTrackDefaults::timescale` でマイクロ秒に換算して求める。catalog の `timescale` は使わない。
  - 換算は `shiguredo_moqt::loc::timestamp_us` と同じく u128 で中間計算し、`i64::MAX` で飽和させる。live capture の tfdt は Unix epoch マイクロ秒 (約 1.8e15) で、timescale は 1,000,000 なので、u64 の乗算では桁があふれる。
  - これを `TimestampKind::MediaTime` として扱う。壁時計の同期 (`prft`) は 0473 の範囲であり、本 issue では扱わない。
  - keyframe の判定は、demux した sample の `keyframe` を使う。`is_video_keyframe` の LOC property による判定は使わない。
- composition offset (B フレーム) は 0472 と同じく対応範囲外とする。0 でない sample を検出したら、その track を「対応外」とし、英語のエラーを 1 回だけ出して以後の Object をすべて破棄する。状態は track 単位で共有する。録画器には映像 track の放棄を伝えるため、`Recorder` に新しいメッセージを追加し、`Writer` が保留中の音声の待ちを解く。

### codec 設定

- デコーダに渡す codec 設定を作るのは H.264 / H.265 だけである。CMAF Header の sample entry の avcC / hvcC からレコード本体を取り出す。LOC 経路の `extract_video_config` は LOC properties から取るため使えず、sample entry から取り出す関数を新設する。0472 はこの関数を再利用する。
- AV1 は設定を作らない。AV1 のデコーダは payload 内の Sequence Header OBU で初期化するためである。
- 音声デコーダは catalog の samplerate / channelConfig から作る。Opus の catalog との整合の警告 (`validate_audio_config`) は、CMAF Header の dOps から作った `OpusHead` を渡して行う。

### `--mp4` 録画

- 再構成した CMAF chunk を demux して得た sample を、sample ごとに 1 sample として書く経路を追加する。
- CMAF Header の sample entry を、catalog 解決時の `VideoTrackInfo` / `AudioTrackInfo` に載せ、`start_media_recorder` まで運ぶ。`VideoSetup` / `AudioSetup` に sample entry の欄を加え、`AudioSetup` の `Copy` を外す。
- sample entry を持つ track では、次のとおりにする。
  - `Writer::accept_video` は keyframe だけを開始条件にし、Video Config を待たない。
  - `Writer::build_entry` は sample entry をそのまま使う。
- これで LOCMAF の track は VP8 / VP9 / AAC も録画の対象になる。AV1 は LOC 経路の `build_video_entry` が既に扱える。LOC 経路が VP8 / VP9 / AAC を扱えない理由 (sample entry を作れない、Opus しか作らない) は、sample entry が手元にある LOCMAF では当てはまらない。
- 録画器は PTS の順に並べ、`composition_time_offset` を書かない。LOCMAF の映像は届いた順 (復号順) に表示される。
- CENC のメタデータは本 issue では書かない。保護された track は購読対象から外しているため、`Sample.encryption_info` は常に `None` になる。

### 呼び出し元の分岐と状態

- 映像は `decode_video_stream` (group モードの live) と `read_video_fetch_stream` (FETCH 応答) の両方で LOCMAF の入口を呼ぶ。FETCH 応答の経路を漏らすと、FETCH で取得した keyframe が LOC property 前提の経路で捨てられる。
- 音声は `decode_audio_stream` (subgroup)、`deliver_datagram` (main ループの datagram)、`run_side_session` (request 移行の side session の datagram) で LOCMAF の入口を呼ぶ。ただし LOCMAF は Datagram Delivery Mode を使わないため、datagram で届いた LOCMAF の Object は破棄し、英語のログを 1 回だけ出す。
- `ObjectModeVideo::deliver_object` (object モード) は通らない。LOCMAF は `streamMapping` を定義せず、group モードだけを使う。
- track 単位の状態は `prepare_delivery_state` と `ChannelSetupInputs` の既存の経路で配る。
  - `LocmafTrackDefaults` と初期化済みの demuxer は、カタログを解決する時点で 1 つ作る。stream ごとの task はそれを clone して使う。失敗は既存と同じく `receive_catalog` の `.transpose()?` で起動の失敗にする。
  - 対応外の状態は track 単位で共有する。同じインスタンスを配らないと「エラーを 1 回だけ出す」と「以後すべて破棄する」が成り立たない。
  - `LocmafGroupState` は Group ID ごとに作る。live の subgroup stream は 1 Group だが、`read_video_fetch_stream` は `FETCH_RECENT_GROUPS` 個の Group を 1 本の stream で処理するため、task 内に Group ID から state への map を持ち、Group ID が変わったら前の state を捨てる。
  - 音声は subgroup stream が 1 Group を運び、明示 FETCH も発行しないため、stream task に 1 つの `LocmafGroupState` を持てばよい。

### テスト

- I/O を持たない関数に切り出し、単体テストで固定する。入力は `shiguredo_mp4::boxes` で組み立てた実際のバイト列とし、モックは使わない (AGENTS.md)。
  - full → delta の列を `LocmafGroupState::apply` に通し、`LocmafChunk::reconstruct` で組み立てた chunk を `Fmp4SegmentDemuxer` で demux して sample が得られること。
  - group 境界をまたぐケース (group ごとに `LocmafGroupState` を作り直すこと、前の group の参照状態を引き継がないこと)。
  - FETCH 応答で 2 つ以上の Group を含むケースで、Group ごとに state が切り替わること。
  - Object 欠落 (Object ID の飛び) を検出して reset し、次の full chunk から再開すること。reset 後に delta だけが届いた場合は適用しないこと。
  - rawBoxes Object の bytes を demux して sample が得られること。rawBoxes が state を reset し、次の moof を持つ Object が full であること。
  - Prior Object ID Gap を持つ Properties が無い場合に 0 として扱い、Object ID の飛びで reset すること。
  - DTS のマイクロ秒換算 (live capture の epoch マイクロ秒と timescale 1,000,000 で桁があふれないこと)。
  - CMAF Header の前提 (trak が 1 つ、trex が 1 つで track_ID が一致、stsd の entry が 1 つで扱える種類、catalog の codec と一致、avcC / hvcC のパラメータセット) の検査。`ftyp` + `moov` のバイト列から `moov` を切り出して decode できること。
  - `has_edit_list` が elst の有無で決まること (elst あり / edts あり elst なし / どちらもなし)。
- 再構成した chunk から sample を取り出し、sample ごとに復号・時刻付け・録画されること。映像は実デコーダ、録画は実録画器、音声は実際の Opus エンコーダの出力を使う (既存の LOC 経路のテストと同じ)。
- sample entry を持つ track の録画で、VP8 / VP9 / AAC の sample entry がそのまま書かれること。VP8 / VP9 / AAC は LOC 経路では録画できないため、LOCMAF 経路で新たに録画できることを固定する。
- composition offset が 0 でない sample で track が対応外になり、映像の放棄が録画器に伝わって音声の待ちが解けること。
- 0476 の moq-pub で LOCMAF を publish し、moq-sub で subscribe する E2E テストを `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加する。0476 は映像のみを配信するため、E2E で確認できるのは映像だけである。

## 完了条件

- `locmaf` packaging の映像 / 音声 track を選択し、再生できること。
- `locmaf_version()` が `LOCMAF_VERSION` と一致しない track、および version を持たない track を購読しないこと。同じ catalog に `loc` packaging の同一 source があれば、そちらを選べること。警告が 1 回だけ出ること。
- initDataList の `inline` entry から CMAF Header を得て `moov` を切り出し、`LocmafTrackDefaults` を組み立てること。前提 (trak が 1 つ、trex が 1 つで track_ID が一致、stsd の entry が 1 つで扱える種類、catalog の codec と一致、avcC / hvcC にパラメータセットがある) を満たさない track で英語のエラーにより起動が失敗すること。`inline` 以外の entry を指す track は購読対象から外れること。
- `has_edit_list` が elst の有無で決まること。
- `LocmafGroupState::apply` と `LocmafChunk::reconstruct` で CMAF chunk を組み立て、`Fmp4SegmentDemuxer` で sample を取り出して既存の復号・送出経路へ渡せること。rawBoxes Object の bytes も同じ経路で demux して sample を取り出せること。
- Object 欠落 (Object ID の飛び、subgroup の reset) を検出したら `LocmafGroupState::reset` し、次の full chunk / rawBoxes / group から再開すること。reset 後の delta を適用しないこと。
- Prior Object ID Gap の Properties が無い場合に 0 として扱い、Object ID の飛びで欠落を検出すること。
- LOCMAF の Object の時刻が `TimestampKind::MediaTime` になり、keyframe の判定が demux した sample の `keyframe` になること。
- `contentProtectionRefIDs` を持つ track を購読対象から外し、英語のログを 1 回だけ出すこと (CENC は 0479 の範囲)。
- LOCMAF の Object が datagram で届いた場合に破棄し、英語のログを 1 回だけ出すこと。
- 映像は `decode_video_stream` / `read_video_fetch_stream` の両方、音声は `decode_audio_stream` / `deliver_datagram` / `run_side_session` のすべてで LOCMAF の入口を呼ぶこと。FETCH 応答で複数 Group を処理しても Group ごとに state が切り替わること。
- `LocmafTrackDefaults` と初期化済みの demuxer が、カタログ解決時の同じ初期化結果から clone されて各 task に配られること。対応外の状態は track 単位で同じインスタンスが `prepare_delivery_state` と `ChannelSetupInputs` から配られること。
- H.264 / H.265 の codec 設定 (avcC / hvcC のレコード本体) を CMAF Header の sample entry から取り出してデコーダに渡せること。
- `inline` 以外の entry を指す track が購読対象から外れ、英語の警告が 1 回だけ出ること。handler と role が一致しない track が英語のエラーになること。
- composition offset が 0 でない sample を検出したら、その track を対応外にして英語のエラーを 1 回だけ出し、以後の Object を破棄すること。録画器に映像の放棄が伝わり、音声の待ちが解けること。
- `--mp4` 録画で、再構成した chunk を demux した sample と CMAF Header の sample entry から MP4 を書けること。LOCMAF の track では VP8 / VP9 / AAC も録画されること。
- 上記を単体テストで固定し、E2E テストを `#[ignore]` 付きで追加すること。
- `crates/moq-sub/README.md` に、LOCMAF の track を購読・録画できることを追記すること。`--mp4` の行の制約 (音声は Opus のみ) は loc の track に限ると書き直すこと。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

moq-sub で `locmaf` packaging の映像 / 音声 track を購読し、再生と `--mp4` 録画に載せられるようにした。

- `select_track` の候補を `loc` / `locmaf` に広げた。`locmaf` は `packagingMetadata` の `version` が `0.4` で平文のときだけ候補にし、`initRef` が `inline` の initDataList entry を指すことも条件にした。除外された track は同じ source の `loc` にフォールバックする
- `crates/moq-sub/src/locmaf.rs` を追加し、CMAF Header の解析 (`LocmafTrack` / `LocmafTrackDefaults` / sample entry / avcC・hvcC・OpusHead)、`LocmafGroupReceiver` による full / delta / rawBoxes の適用、Object ID の飛びの検出と reset、`LocmafChunk::reconstruct` と demux、`LocmafGroupReceiverSet` による FETCH の複数 Group の切り替えを実装した
- LOCMAF の Object を chunk に戻して sample 単位で配送する経路を、映像 2 経路と音声 3 経路に組み込んだ。時刻は `TimestampKind::MediaTime`、keyframe は demux した sample の値を使う
- `--mp4` 録画で CMAF Header の sample entry をそのまま使えるようにし、VP8 / VP9 / AAC-LC も録画できるようにした。映像に対応できない場合は `Message::AbandonVideo` で保留中の映像を捨てて音声の待ちを解く
- composition time offset が 0 でない track、LOCMAF の datagram、未対応の version、保護された track、`inline` 以外の `initRef` を英語の警告つきで購読対象から外す
- VP8 の catalog codec を登録名 `vp8` に統一した (publisher は sample entry 由来の `vp08.*` を `vp8` に正規化し、subscriber は `vp8` / `vp08.*` の両方を受理する)
- 実 fMP4・実コーデック・実録画器を使う単体テストと、moq-pub の `--input-cmaf` を送信側に使う `#[ignore]` 付きの E2E テストを追加した
