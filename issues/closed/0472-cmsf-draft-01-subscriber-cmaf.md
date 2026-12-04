# moq-sub で cmaf packaging の購読に対応する

- Created: 2026-11-23
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-04
- Refreshed: 2026-12-03

## 目的

moq-sub は `loc` と `locmaf` の track しか購読対象にしない。そのため、CMSF の publisher が出す cmaf の media は再生も録画もできない。本 issue では、moq-sub が cmaf の映像 / 音声 track を購読・デコード・録画できるようにする。

前提となる issue は次のとおりである。CMSF 対応全体の方針は 0467 を参照すること。0470 / 0476 / 0478 / 0479 は実装済み (closed) であり、残る実装順は 0471 → 本 issue とする。

| issue | 内容 | 本 issue での使い方 |
| --- | --- | --- |
| 0467 | cmaf packaging | 実装済み (closed)。カタログの decode |
| 0470 | Content Protection | 実装済み (closed)。`MsfTrack::content_protection_ref_ids` で保護 track を判別する |
| 0476 | moq-pub の LOCMAF 配信 | 実装済み (closed)。packaging / init segment の配管を使う |
| 0478 | moq-sub の LOCMAF 購読 | 実装済み (closed)。CMAF Header の解析、初期化済み demuxer、音声の sample 単位の配送経路、sample entry の録画経路、対応外の状態を再利用する |
| 0471 | moq-pub の cmaf 配信 | E2E テストの送信側。0476 の配管を再利用する |
| 0468 | `stream_mapping` を loc に限る | 未実装。本 issue は 0468 の完了を前提にせず、0478 が持つ packaging の分岐を cmaf に広げる |
| 0479 | moq-sub の LOCMAF + CENC 購読 | 実装済み (closed)。`contentProtectionRefIDs` の除外を packaging ごとに分ける必要があるため参照する |

壁時計の同期 (prft) は 0473 で扱う。本 issue では、cmaf の Object を `TimestampKind::MediaTime` として扱う。

## 現状

- `src/msf/selection.rs` の `select_track` は `is_loc_family_packaging` を使い、`loc` と対応 version の `locmaf` の track を選ぶ。cmaf は選ばない。`is_loc_family_packaging` は `is_loc_packaging` と `is_locmaf_packaging` の論理和である。`select_video_track` / `select_audio_track` という関数はない。
- カタログの更新はメディアの経路に届かない。起動時に解決した track は変更せず、カタログの状態だけを最新に保つ。
- LOC 経路では、Object の LOC property から次を得る。
  - 表示時刻: `extract_timestamp_timescale`、`shiguredo_moqt::loc::timestamp_us`、`shiguredo_moqt::loc::timestamp_kind`
  - codec 設定: `extract_video_config` / `extract_audio_config`。中身は avcC / hvcC のレコード本体、AV1 の Sequence Header OBU、Opus の OpusHead、AAC の AudioSpecificConfig である
  - keyframe の判定: `is_video_keyframe`。Video Frame Marking を使い、なければ Video Config の有無で判定する。この判定は、復号順の判定と録画で共有する
- `crates/moq-sub/src/main.rs` の `wall_clock_timestamp` / `wall_clock_pts` は、`TimestampKind::WallClock` のときだけ時刻を返す。
  - `TimestampKind::MediaTime` / `TimestampKind::None` の映像フレームは時間軸に載らず、届いた順に表示される。
  - 音声は時間軸に載らなくても、並べ方に Object の PTS を使う。`AudioDeliveryOrder::admit` は位置 (Location) を優先して stale を判定し、位置がないときだけ PTS を使う。
- 音声デコーダは codec 設定を受け取らない。`crates/moq-sub/src/decoder.rs` の `AudioDecoder::build(codec, sample_rate, channels)` と `AudioDecoder::decode(data)` は、catalog の samplerate / channelConfig だけで構成する。
  - LOC の Audio Config を使うのは、catalog との整合の警告 (`validate_audio_config`) と録画 (`record_audio_object` → `parse_audio_config`) だけである。`parse_audio_config` は Opus の OpusHead と AAC の AudioSpecificConfig を扱う (0483 で実装済み、closed)。
- 映像・音声の配送は Object 単位である。
  - `deliver_video_object` は 1 Object を 1 回だけ復号し、`send_decoded_frames` は Object の時刻を全フレームに載せる。復号順の判定 (`VideoDecodeOrder`) は `VideoObjectPosition` (Group ID / Object ID / keyframe / Prior Object ID Gap) で行う。Prior Object ID Gap は MOQT の Object Properties から `prior_object_id_gap_of` で読む。
  - `AudioDelivery::deliver` も、重複・購読境界・送出順の判定と復号を Object ごとに 1 回行う。
- 0478 が LOCMAF の購読で次を導入した。本 issue はこれを再利用する。
  - `loc` と `locmaf` を扱う packaging の述語と、`select_track` からの利用
  - CMAF Header (ftyp + moov) の解析と検証 (`BoxHeader` で `moov` を切り出して `MoovBox::decode`、trak / trex / stsd / sample entry / codec 一致 / avcC と hvcC のパラメータセット)。initDataList の inline entry の Base64 decode と `base64ct` 依存
  - 初期化済み `Fmp4SegmentDemuxer` の作成と clone による配布
  - 音声の sample 単位の復号・送出・録画の内部経路 (`deliver_locmaf_object`)、映像の Object payload を受ける `deliver_locmaf_video_object`、track 単位の状態 (対応外の状態) の配布
  - `VideoSetup` / `AudioSetup` への sample entry の追加と、`Writer` の entry 構築の変更
  - composition offset を対応外にする規則と、録画器へ映像 track の放棄を伝えるメッセージ
- MP4 録画 (`--mp4`、`crates/moq-sub/src/mp4.rs`) は、LOC の codec 設定から sample entry を組み立て、Object payload をそのまま sample として書く。0478 は sample entry を持つ track では sample entry をそのまま使う経路を足した。
  - 映像: 現行の `build_video_entry` は AV1 / H.264 / H.265 / VP8 / VP9 を扱う (0483 で実装済み、closed)。cmaf の track は init segment の sample entry をそのまま使うため、`build_video_entry` を通らない。
  - 音声: 現行の `build_audio_entry` は Opus / AAC-LC の sample entry を作る (0483 で実装済み、closed)。cmaf の track は init segment の sample entry をそのまま使うため、`build_audio_entry` を通らない。`crates/moq-sub/README.md` の `--mp4` の行は 0478 が locmaf の track の扱いを書き、0483 が LOC の VP8 / VP9 / AAC-LC を足した。
  - 録画器は sample を PTS の順に並べ、`composition_time_offset` を書かない。
- moq-sub は LOC の track の initRef と initDataList を読まない。cmaf / locmaf の track は `resolve_locmaf_track` が initRef の参照先から CMAF Header を取り出す (0478 で実装済み)。
  - moq-pub は Video Config / Audio Config を Object に載せる loc の track (VP8 / VP9 の映像を除く) に、type `object-property` の initDataList entry (`video-config` / `audio-config`、data は `0x0D` / `0x0F`) を指す initRef を載せる (MSF-02 §12.2)。
  - 載せるかどうかは `crates/moq-pub/src/pipeline.rs` の `prepare_catalog_tracks` が決め、`src/msf/catalog_builder.rs` の `build_catalog` が initRef を組み立てる。
- `shiguredo_mp4` (2026.6.0-canary.3) について:
  - `Fmp4SegmentDemuxer::handle_init_segment` は init segment を解析する。media trak ごとに `mvex` の `trex` を要求する。
  - `Fmp4SegmentDemuxer::handle_media_segment` は、1 回の呼び出しで moof + mdat を 1 組しか処理できない。2 組以上を含む入力はエラーになる。
  - moof の前の `prft` などは、解釈せずに読み飛ばす。canary.3 は先頭の `styp` だけ型付きで読み、`styp()` で返す。
  - sample の時刻は tfdt と trun から求め、PTS は `timestamp + composition_time_offset` である。
  - moov にない track_ID の traf はエラーにする。
  - `Fmp4SegmentDemuxer::tracks` が返す `TrackInfo` は track_id / kind / duration / timescale / movie_timescale / edit_list を持ち、sample entry は公開しない。sample entry は demux した `Sample::sample_entry` でしか得られず、変化がなければ `None` になる。`Fmp4SegmentDemuxer` は `Clone` を実装している。
  - init segment の moov は `shiguredo_mp4::boxes::MoovBox` で decode でき、stsd の entry を直接読める。

## CMSF-01 と MSF-02 / ISO BMFF のずれ

| 項目 | CMSF-01 | MSF-02 / ISO BMFF | 本実装の扱い |
| --- | --- | --- | --- |
| moof 内の Box 名 | CMSF-01 §3.3: moof が「Track Box (trak) with a Track ID (track_ID)」を含む | ISO BMFF では moof が持つのは traf / tfhd の track_ID | traf / tfhd の track_ID が init segment の trak と一致すること、と読み替えて検証する |
| Object から Subgroup への割り当て | 定めない | MSF-02 §6: packaging が定めない限り Subgroup 0 に置く (SHOULD) | cmaf の track は Subgroup 0 を前提に、group mapping と同じ経路で受信する。1 Group を複数の Subgroup に分ける publisher には対応しない。moq-sub の group 経路は stream ごとに復号器を作るため、Subgroup をまたぐ参照が切れる |

## 設計方針

### track の選択

- `src/msf/selection.rs` の `select_track` が使う述語を、`is_loc_family_packaging` を変えずに cmaf も含む新しい `is_supported_media_packaging` に切り替える。`is_loc_packaging` と `is_loc_family_packaging` の意味は変えない。
  新しい述語の doc と、cmaf を含むこと・`is_loc_family_packaging` の結果が変わらないことを固定する単体テストを更新する。`contentProtectionRefIDs` を持つ cmaf の除外は `select_track` のテストで固定する。
- `contentProtectionRefIDs` を持つ **cmaf** の track は `select_track` で除外する (CENC の復号は範囲外)。0479 が locmaf の保護 track を購読対象に含めたため、除外は packaging が cmaf のときに限る。`select_track` で除外すると、同じ catalog の `loc` の track が次の候補として選ばれる。`extract_video_info` / `extract_audio_info` では除外しない
  (保護された cmaf を選んだ後で落とすと、`loc` へのフォールバックが効かない)。
- `extract_video_info` の `stream_mapping()` の扱いは、0468 の完了を前提にしない。現行は `packaging` が `MsfPackaging::Locmaf` のときだけ `track.stream_mapping()` を呼ばず `StreamMapping::Group` を使う。cmaf では `streamMapping` が定義されていないため、この分岐を cmaf にも広げる
  (`MsfPackaging::Locmaf | MsfPackaging::Cmaf` で `StreamMapping::Group` にする)。MSF-02 §5.2.5 は packaging に定義されていないキーを無視することを MUST とする。`loc` の track は従来どおり `stream_mapping()` を解釈する。

### init segment の読み込み (起動時)

- 起動時に解決した track のうち、packaging が cmaf の track に限り、`initRef` が指す initDataList の inline entry の Base64 を decode する。参照先が `inline` であることは 0467 が catalog の decode で検証する。Base64 の decode は 0478 が追加した経路を使い、本 issue では依存を追加しない。
- loc の track の initRef (MSF-02 §12.2 の `object-property` の entry を指す) は読まず、LOC 経路は現状どおり in-band の Video Config / Audio Config を使う。
- init segment の解析と検証は 0478 が導入した共通の関数を使う。`BoxHeader` で `moov` を切り出して `MoovBox::decode` し、次の前提を確かめる。cmaf 固有の差分だけを本 issue で足す。
  - moov の trak が 1 つだけで、handler が `vide` か `soun` で、role (映像 / 音声) と一致する。0478 と同じ検査を使う。
  - `mvex` の trex が 1 つだけで、track_ID が tkhd と一致する。canary.3 の `Fmp4SegmentDemuxer` が trex を要求するため、0478 と同じ検査を使う。
  - stsd の entry が 1 つだけで、moq-sub が扱える種類 (avc1 / hev1 / hvc1 / av01 / vp08 / vp09 / Opus / mp4a) である。
  - sample entry の codec の種類が catalog の `codec` の種類と一致する。
  - avc1 は avcC に SPS / PPS が、hev1 / hvc1 は hvcC に VPS / SPS / PPS がある。パラメータセットを in-band でだけ運ぶ track には対応しない。
- 満たさない場合は、既存の `extract_video_info` の失敗と同じく、英語のエラーで起動を失敗させる。
- 同じ init segment で `Fmp4SegmentDemuxer::handle_init_segment` を一度だけ呼び、初期化済みの demuxer を track ごとに保持する。stream ごとの task は、それを clone して使う。この保持と配布は 0478 が導入した `ChannelSetupInputs` の経路を使う。
- カタログの更新はメディアの経路に届かない (現状どおり)。そのため、購読中に init segment が変わる場合は扱わない。

### cmaf の track 情報の型と配布

- cmaf は locmaf と同じく initRef の inline entry から CMAF Header を得る。既存の `LocmafTrack` を一般化して `CmafTrack` に改名し、`decode_init_segment` / `LocmafTrackError` / `resolve_locmaf_track` も `decode_cmaf_init_segment` / `CmafTrackError` / `resolve_cmaf_track` に改名する。
  LOCMAF Object の再構成 (`LocmafGroupReceiver` / `LocmafGroupReceiverSet` / `LocmafGroupState`) は `Locmaf` の名前を残す。`LocmafSample` は demux した sample の所有値であり、cmaf でもそのまま使う。
- `VideoTrackInfo` / `AudioTrackInfo` は `packaging: MsfPackaging` を持ち、`locmaf: Option<Arc<LocmafTrack>>` を `init: Option<Arc<CmafTrack>>` に置き換える。`init` は cmaf / locmaf のとき `Some`、loc のとき `None` である。`packaging` が locmaf なら `LocmafGroupReceiver` の経路、cmaf なら後述の cmaf の前段を通す。
- cmaf の track 情報と対応外の状態 (`LocmafUnsupportedTrack`) を次へ配る。`ChannelSetupInputs` から `StreamTaskContext` と `PipelineState` / `StreamChannels` へ渡し、stream ごとの task は `Arc` を clone して受け取る。
  - `ChannelSetupInputs`
  - `StreamTaskContext`
  - `VideoStreamContext` (`locmaf: Option<LocmafStreamState>` に加えて `cmaf: Option<CmafStreamState>` を足す)
  - `VideoFetchDecoding` (`Locmaf` に相乗りさせず `Cmaf` variant を足す)
  - `AudioSubgroupContext`
  - `DatagramTaskContext` (現在は `locmaf_video` / `locmaf_audio` の bool しか無い)
  - `RequestMigrationShared`
  - `plan_datagram` / `DatagramAction`
- `VideoFetchDecoding::Locmaf` は `LocmafGroupReceiver::accept_object` で LOCMAF Object を再構成する。cmaf の Object は完全な moof + mdat であり、同じ variant に流すと再構成に失敗して全 Object を捨てる。そのため cmaf 用の variant を新設し、初期化済み demuxer を保持して分割・検証へ渡す。
- cmaf の音声は datagram でも届く。main ループの `deliver_datagram` と request 移行の side session (`run_side_session`) の両方に、cmaf の track 情報と、そこから clone した `Fmp4SegmentDemuxer` を配る。`DatagramTaskContext` は bool ではなく cmaf の track 情報と demuxer を保持し、`deliver_datagram` は
  demuxer を更新するため `&mut DatagramTaskContext` を受ける。`RequestMigrationShared` も cmaf の track 情報を持ち、side session は自分の demuxer を clone する。
- cmaf の映像 datagram は、この example が映像 datagram の配送経路を持たないため、現行どおり `DatagramAction::Unsupported` として扱い、警告を 1 回だけ出す。`plan_datagram` は bool ではなく映像 / 音声の `MsfPackaging` (未購読なら `None`) を受け取り、cmaf の音声を cmaf の前段へ流す `DatagramAction::CmafAudio` を返す。

### Object payload の分割と検証

- Object payload はトップレベルの box の境界で分割し、moof + mdat の組ごとに `handle_media_segment` に渡す。CMSF-01 §3.3 は 1 Object に複数の CMAF Chunk を許すが、`handle_media_segment` は 1 回に 1 組しか処理できないためである。moof の前にある box (prft など) は、直後の組に含めて渡す。
- Object 内の全組を demux して検証し終えてから、復号・録画に進む。demux した sample は demuxer を借用しているので、所有する値 (mdat 内のデータ範囲・DTS・composition offset・duration・keyframe) に写してから使う。
- Object 単位で次を検証する。違反した Object は破棄し、英語のログを出す。
  - moof + mdat を 1 組以上含む
  - 全組のすべての traf の track_ID が、init segment の media trak の track_ID と一致する (CMSF-01 §3.3 の「MUST contain a single track」)。traf の数は問わない。これは仕様の断定ではなく、`Fmp4SegmentDemuxer` が受理する形をそのまま受理する実装判断である
  - この検査は `MoofBox` の traf の track_ID を直接照合して行う。demuxer は、moov にあっても handler が vide / soun / subt / text 以外の trak の traf を、エラーにせず黙って捨てるので、demuxer の結果だけでは single track を確かめられない
  - Group 先頭の Object (Object ID 0) の先頭 sample が keyframe である (SAP type 1 か 2、CMSF-01 §3.4)
- 分割・検証・sample の写し出しは I/O を持たない関数 (`parse_cmaf_object`) に切り出し、単体テストで固定する。入力は `shiguredo_mp4::boxes` で組み立てた実際のバイト列とし、モックは使わない (AGENTS.md)。

### cmaf の入口

- 既存の `deliver_video_object` / `AudioDelivery::deliver` は、時刻 (映像は keyframe も) を LOC property から得る。そのため、cmaf の Object には別の前段を設ける。前段が受け取るのは次のとおりである。
  - 分割と検証を終えた所有値の sample の列
  - track の init segment 由来の情報 (mdhd の timescale、sample entry)
  - Object の位置 (Group ID / Object ID)。音声の重複と購読境界の判定に使う
  - MOQT の Object Properties から解決した Prior Object ID Gap。復号順の判定 (`VideoObjectPosition`) に使う
- `deliver_locmaf_video_object` の後段 (録画、キーフレーム判定、`VideoDecodeOrder`、購読境界、`send_decoded_frames`) を、`&[LocmafSample]` と `&CmafTrack` を受け取る `deliver_video_samples` に切り出す。cmaf の前段は、分割・検証で得た sample 列をこの関数へ渡す。音声は既存の `deliver_locmaf_object` をそのまま使う (Object 単位で 1 回 admit し、sample ごとに復号・送出・録画する)。
- cmaf の track では、次の 5 つの呼び出し元が cmaf の前段を呼ぶように分岐させる。映像 2 経路と音声 3 経路である。分岐と状態の配布は 0478 が導入した経路を再利用する。
  - 映像: `decode_video_stream` (group モードの live) と `read_video_fetch_stream` (FETCH 応答)。映像の FETCH は、起動時・session の移行時・request の移行時に `fetch_recent_video_groups` で発行される。そのため FETCH 応答の経路を漏らすと、FETCH で取得した keyframe が LOC 経路で捨てられる。
  - 音声: `decode_audio_stream` (subgroup)、`deliver_datagram` (main ループの datagram)、`run_side_session` (request 移行の side session の datagram)。cmaf は LOCMAF と違って datagram 配送を禁止していないため、音声は 3 経路すべてに配る。
- `ObjectModeVideo::deliver_object` (object モード) は通らない。cmaf の track は `StreamMapping::Group` になるためである。

### 1 Object に複数の sample がある場合の処理単位

- 重複・購読境界・復号順 (`VideoDecodeOrder`) の判定は、Object 単位とする。Object の keyframe には、先頭 sample の `keyframe` を使う。
- 映像の復号と時刻付けは sample ごとに行う。sample を順に復号し、得たフレームにはその sample の時刻を載せる。
- 音声は、Object 単位で 1 回 `AudioDeliveryOrder::admit` し、sample ごとに復号・送出する。同じ Object の sample は同じ Location を共有するため、sample ごとに `admit` すると 2 つ目以降が stale と判定される。重複と購読境界の判定も Object 単位のままとする。
- 録画は sample ごとに 1 sample として書く。

### 時刻と keyframe

- 表示時刻は、sample の DTS (tfdt と trun から求めたもの) を、init segment の mdhd の timescale でマイクロ秒に換算して求める。catalog の `timescale` は使わない。
- 換算は `shiguredo_moqt::loc::timestamp_us` と同じく u128 で中間計算し、`i64::MAX` で飽和させる。live capture の tfdt は Unix epoch マイクロ秒 (約 1.8e15) で、timescale は 1,000,000 なので、u64 の乗算では桁があふれる。
- これを `TimestampKind::MediaTime` として扱う。
- keyframe の判定は、demux した sample の `keyframe` を使う。`is_video_keyframe` の LOC property による判定は使わない。

### composition offset (B フレーム)

- 0471 の moq-pub は composition offset を書かない。moq-pub は B フレームを含む MP4 のパススルーも拒否している。
- 録画器は PTS 順に並べて `composition_time_offset` を書かず、MediaTime の映像は届いた順 (復号順) に表示される。そのため、offset が 0 でない sample は正しく扱えない。
- composition offset が 0 でない sample を、分割と検証の段で検出する。検出したら、その track を「対応外」とし、英語のエラーを 1 回だけ出す。以後、その track の Object はすべて破棄する。
  - 対応外の状態の型、track 単位の共有、録画器への映像放棄の通知は 0478 が導入したものを再利用する。
  - 分割と検証の関数は、結果を `LocmafObjectOutcome` と同じ 3 通り (`Samples` / `Dropped` / `UnsupportedCompositionOffset`) に分けて返す。`Samples` は sample の列を返して続ける場合、`Dropped` はこの Object だけを破棄して続ける場合 (CMSF-01 §3.3 / §3.4 の違反)、`UnsupportedCompositionOffset` は track を対応外にする場合 (composition offset) である。
    音声は録画器へ映像放棄を通知せず、対応外の記録だけを行う。
  - session は閉じない。B フレームは CMSF の違反ではないので、PROTOCOL_VIOLATION などで peer との session を閉じるのは誤りになる。
  - 他の track の受信と録画は続ける。

### codec 設定

- デコーダに渡す codec 設定を作るのは、H.264 / H.265 だけである。init segment の sample entry の avcC / hvcC からレコード本体を取り出す。この関数は 0478 が新設したので、本 issue はそれを再利用する。
- AV1 は設定を作らない。AV1 のデコーダは Video Config を使わず、payload 内の Sequence Header OBU で初期化するためである。
- 音声デコーダは、現状どおり catalog の samplerate / channelConfig から作る。音声の設定は作らない。
- Opus の catalog との整合の警告 (`validate_audio_config`) は、cmaf でも行う。init segment の dOps (`DopsBox`) の出力チャンネル数と入力サンプルレートから `OpusHead` を作り、渡す。この処理も 0478 が導入したものを再利用する。
- sample のデータは mdat から取り出す。H.264 / H.265 は長さ前置の NAL で、LOC 経路の payload と同じ形である。

### `--mp4` 録画

- init segment の sample entry をそのまま使い、Object payload ではなく demux した sample のデータを書く。
- `VideoSetup` / `AudioSetup` の sample entry 欄、`Writer::accept_video` の開始条件、`Writer::build_entry` の sample entry 使用は 0478 が導入した。本 issue は cmaf の sample entry をその経路に載せる。
- これで AV1 の cmaf 映像も録画できる。AAC / VP8 / VP9 も、init segment に sample entry があるため同じ経路で録画できる。
- 0483 が LOC 経路の VP8 / VP9 / AAC-LC 録画に対応したため、sample entry の作り方は cmaf と LOC で分かれる。本 issue は cmaf の sample entry 経路を変えない。
- `start_media_recorder` は保護された track を含む録画を fragmented MP4 にし、fragmented の経路では `locmaf.is_none()` の track を録画対象から外す。cmaf の track 情報を一般化した後は、`init.is_none()` に加えて `packaging` が `MsfPackaging::Cmaf` の track も外す。
  cmaf の録画は保護 track を含まない限り非 fragmented 経路になり、保護された locmaf と cmaf が混在する録画では cmaf を対象外にして英語の警告を 1 回出す。
- docs と README に書く制約は次のとおりである。
  - cmaf の録画は、保護 track を含まない場合は非 fragmented MP4 になる。
  - 保護された locmaf と cmaf が混在する録画では、本 issue は cmaf を fragmented MP4 の経路に載せないため、cmaf を録画対象から外す。
  - cmaf の sample entry は init segment の stsd をそのまま使うため、録画できる codec は init segment が持つ sample entry (AV1 / H.264 / H.265 / VP8 / VP9 / Opus / AAC-LC) に限られる。
  - cmaf の音声は datagram でも届き、subgroup stream と同じ再生・録画経路で扱う。
  - cmaf では `streamMapping` を解釈せず Group として扱う。
  - `contentProtectionRefIDs` を持つ cmaf は購読しない。

## 完了条件

- cmaf の映像 / 音声 track を選択し、デコードできること。`contentProtectionRefIDs` を持つ cmaf の track を選ばないこと。この除外は `select_track` で行い、同じ catalog の `loc` の track が選ばれること。
- `extract_video_info` が cmaf の track で `stream_mapping()` を呼ばず、`StreamMapping::Group` にすること。MSF-02 §5.2.5 を根拠とすること。
- 新しい packaging の述語について、doc と単体テストを更新すること。cmaf を含むことと、`contentProtectionRefIDs` を持つ cmaf を `select_track` が除外して `loc` へフォールバックすることを固定すること。
- init segment の前提 (trak が 1 つ、trex が 1 つで track_ID が一致、stsd の entry が 1 つで扱える種類、catalog の codec と一致、avcC / hvcC にパラメータセットがある) を満たさない track で、英語のエラーで起動が失敗すること。
- I/O を持たない関数の単体テストで、次を固定すること。入力は `shiguredo_mp4::boxes` で組み立てた実際のバイト列とする。
  - 複数の CMAF Chunk (moof + mdat の組) を持つ payload の分割と demux、prft を含む組の分割
  - CMSF-01 §3.3 / §3.4 の違反 (moof / mdat の欠如、track_ID の不一致、Group 先頭の非 keyframe) で Object を破棄すること
  - composition offset が 0 でない sample を検出したときに、分割と検証の関数が `LocmafObjectOutcome::UnsupportedCompositionOffset` を返すこと (3 通りの結果を返すこと)
  - media trak 以外の track_ID の traf を含む Object を破棄すること (traf の数は問わず、`Fmp4SegmentDemuxer` が受理する形をそのまま受理すること。実装判断)
  - DTS のマイクロ秒換算 (live capture の epoch マイクロ秒と timescale 1,000,000 で桁があふれないこと)
- 1 Object に複数の sample がある場合に、前段が「1 Object から N 個の sample が返る」ことと `decode_time` が正しいことを、前段の単体テストで固定すること。
  - 入力は `shiguredo_mp4::boxes` で組んだ複数 sample の payload とする。`Fmp4SegmentMuxer::create_media_segment_metadata` に複数 `Sample` を渡す補助関数を新設する (0478 には複数 sample の chunk を組む補助関数が無い)。
  - sample ごとの復号・時刻付け・録画は、後段 (`deliver_video_samples` / `deliver_locmaf_object`) を実デコーダ、実録画器 (`Recorder::start`)、実際の Opus エンコーダの出力で呼ぶテストに分ける。前段は sample 列を返すだけであり、復号・録画まで固定できない。
  - 0471 の moq-pub は 1 Object に 1 sample しか載せないので、E2E では確かめられないためである。
- cmaf の Object の時刻が `TimestampKind::MediaTime` になること。
- cmaf の track で、5 つの呼び出し元 (`decode_video_stream` / `read_video_fetch_stream` / `decode_audio_stream` / `deliver_datagram` / `run_side_session`) がすべて cmaf の前段を呼ぶこと。映像 2 経路と音声 3 経路である。
  - `VideoFetchDecoding` に cmaf 用の variant を新設し、`VideoFetchDecoding::Locmaf` に相乗りさせないこと。`Locmaf` variant の `LocmafGroupReceiver::accept_object` は cmaf の Object を再構成できず、全 Object を捨てるためである。
  - cmaf の音声が datagram で届く経路 (`deliver_datagram` と `run_side_session`) に、cmaf の track 情報と demuxer を配ること。`DatagramTaskContext` の `locmaf_video` / `locmaf_audio` の bool を映像 / 音声の `MsfPackaging` と track 情報に置き換え、`plan_datagram` / `DatagramAction` も cmaf の音声を cmaf の前段へ流すこと。cmaf の映像 datagram は現行どおり扱わないこと。
  - 対応外の状態と初期化済み demuxer が、0478 と同じ経路で配られること。この分岐と配り方は配線の要件で、テストで経路ごとに観測しにくいので、コードレビューで確認する。
- `--mp4` 録画で、demux した sample と init segment の sample entry から MP4 を書けること。cmaf の track では AV1 / AAC / VP8 / VP9 も録画されること。映像の track が最初の keyframe より前に対応外になっても、音声が録画されること。
- 保護 track を含まない cmaf の録画が非 fragmented MP4 になること。保護された locmaf と cmaf が混在する録画で、cmaf を録画対象から外し、英語の警告を 1 回出すこと。この制約と、設計方針「`--mp4` 録画」に列挙した制約を `docs/msf.md` と `crates/moq-sub/README.md` に書くこと。
- `e2e-tests/tests/roundtrip.rs` に、0471 の moq-pub で cmaf を publish し、moq-sub で subscribe する E2E テストを `#[ignore]` 付きで追加すること。
- `docs/msf.md` の CMSF の節に、moq-sub の受信側の判断を追記すること。追記するのは、受信時に traf / tfhd の track_ID を init segment と照合すること、Subgroup 0 を前提にした受信 (1 Group を複数の Subgroup に分ける publisher には対応しないこと)、
  composition offset を対応範囲外とすること、cmaf で `streamMapping` を解釈しないこと、`contentProtectionRefIDs` を持つ cmaf を購読しないこと、cmaf の音声が datagram で届くことである。
- `crates/moq-sub/README.md` に、cmaf の track を購読・録画できることを追記すること。`--mp4` の行には cmaf の録画と fragmented 録画の制約を足すこと。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

moq-sub で cmaf packaging の track を購読・デコード・録画できるようにした。

- `src/msf/selection.rs` に `is_cmaf_packaging` / `is_supported_media_packaging` を追加し、`select_track` を新しい述語に切り替えた。

  既存の `is_loc_packaging` / `is_locmaf_packaging` / `is_loc_family_packaging` の意味は変えていない。`contentProtectionRefIDs` を持つ cmaf の track は選択の述語で除外し、同じ catalog の loc へフォールバックする。
- `crates/moq-sub/src/locmaf.rs` の `LocmafTrack` を `CmafTrack` に一般化し、`parse_cmaf_object` を追加した。

  cmaf の Object payload をトップレベル box で分割し、`moof + mdat` ごとに `Fmp4SegmentDemuxer` で demux する。

  moof の traf の track_ID 照合、`moof + mdat` の欠如、Group の先頭 Object の先頭 sample の keyframe、composition offset の検証を行い、結果を `LocmafObjectOutcome` と同じ 3 通り (`Samples` / `Dropped` / `UnsupportedCompositionOffset`) にする。demux した sample は所有値に写す。
- `crates/moq-sub/src/pipeline.rs` で、`VideoTrackInfo` / `AudioTrackInfo` を `packaging` + `init` (`Option<Arc<CmafTrack>>`) に一般化した。

  ロール単位の `MediaTrackSetup` として `ChannelSetupInputs` / `StreamTaskContext` / `RequestMigrationShared` / `AudioSubgroupContext` / `DatagramTaskContext` に配る。

  映像は `deliver_locmaf_video_object` の後段を `deliver_video_samples` に切り出し、cmaf の前段から呼ぶ。音声は既存の `deliver_locmaf_object` を使う。5 つの呼び出し元 (`decode_video_stream` / `read_video_fetch_stream` / `decode_audio_stream` / `deliver_datagram` / `run_side_session`) を cmaf に対応させた。
- cmaf の sample は `TimestampKind::MediaTime` とし、`sample.decode_time` を mdhd の timescale でマイクロ秒へ換算する。
- `--mp4` 録画は cmaf でも init segment の sample entry を使って sample を書く。保護された locmaf と cmaf が混在する録画では cmaf を録画対象から外して警告する。
- `docs/msf.md` の CMSF の節に受信側の判断を、`crates/moq-sub/README.md` と `crates/README.md` に cmaf 対応を追記した。
- テストを追加した。

  box 分割・traf 照合・keyframe・composition offset・複数 sample の DTS・mdhd timescale の単体テスト、catalog の選択と保護 cmaf のフォールバック、実 VP8 / Opus を使ったデコードと録画の統合テスト、E2E (`#[ignore]`) の cmaf 往復である。
