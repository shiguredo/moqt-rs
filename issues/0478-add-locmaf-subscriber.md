# moq-sub の LOCMAF 購読に対応する

- Created: 2026-12-02
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

moq-sub は `loc` packaging の track しか購読しない。そのため、LOCMAF の publisher が出す track は再生も録画もできない。本 issue では、moq-sub が `locmaf` packaging の映像 / 音声 track を購読し、CMAF chunk を再構成して再生と `--mp4` 録画に載せられるようにする。

LOCMAF 対応は複数の issue に分ける。本 issue は平文の LOCMAF だけを担当し、CENC は 0479 で扱う。

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0475 | カタログの `locmaf` packaging と Object codec | 実装済み (closed)。`LocmafObject` / `LocmafGroupState` / `LocmafChunk::reconstruct` / `LocmafTrackDefaults` を使う |
| 0476 | moq-pub の LOCMAF 配信 | E2E テストの送信側として前提にする (並行作成中) |
| 0477 | moq-pub の LOCMAF + CENC 配信 | 0479 の E2E テストの送信側として前提にする (並行作成中) |
| 0478 (本 issue) | moq-sub の LOCMAF 購読 | 平文の LOCMAF の購読・再生・録画 |
| 0479 | moq-sub の LOCMAF で CENC のメタデータを扱う | 保護 track の録画と CENC メタデータの引き継ぎ |

## 現状

- `crates/moq-sub/src/pipeline.rs` の `receive_catalog` は `shiguredo_moqt::msf::selection::select_track` で track を選ぶ。`select_track` は `is_loc_packaging` が真の track だけを候補にし、この関数は `MsfPackaging::Loc` だけを真にする。そのため `locmaf` の track は購読対象にならない。
- `crates/moq-sub/src/pipeline.rs` の `extract_video_info` / `extract_audio_info` は catalog の `streamMapping` を読む。LOCMAF-02 §5 は `streamMapping` を定義しないため、LOCMAF の track では継承規則ではなく「解釈しない」扱いにする必要がある (0468 の方針を踏襲する)。
- Object payload は LOC property 前提である `deliver_video_object` / `AudioDelivery::deliver` が処理する。どちらも `LocProperties::decode` を通して `extract_timestamp_timescale` / `extract_video_config` / `extract_audio_config` / `is_video_keyframe` を使う。LOCMAF Object の payload は property block ではなく LOCMAF の要素列なので、この経路にはそのまま流せない。
- `--mp4` 録画は `crates/moq-sub/src/mp4.rs` の `Writer` が LOC の codec 設定から sample entry を作る (`build_video_entry` / `build_audio_entry`)。`Writer::accept_video` は keyframe と Video Config が揃うまで待ち、`Writer::build_entry` は Video Config がなければエラーにする。LOCMAF の Object payload はそのまま sample ではないため、この経路にも流せない。
- `crates/moq-sub/src/decoder.rs` の `AudioDecoder::build(codec, sample_rate, channels)` は codec 設定を受け取らず、catalog の samplerate / channelConfig だけで構成する。映像は `build_stream_video_decoder` が codec 設定 (avcC / hvcC のレコード本体) を渡す。
- カタログの更新はメディアの経路に届かない。起動時に解決した track は変更せず、カタログの状態だけを最新に保つ。
- `shiguredo_mp4` は 2026.6.0-canary.3 に更新済みである (未コミット差分あり)。`Fmp4SegmentDemuxer` / `Fmp4SegmentMuxer`、`boxes_cenc`、`mux::SampleEncryptionInfo` が使える。
  - `Fmp4SegmentDemuxer::handle_init_segment` は init segment を解析し、`handle_media_segment` は 1 回の呼び出しで moof + mdat を 1 組処理する。
  - `tracks` が返す `TrackInfo` は track_id / kind / duration / timescale だけを持ち、sample entry は demux した `Sample::sample_entry` でしか得られない。
- moq-sub は Base64 の crate を直接依存に持たない。`src/msf.rs` の `MsfInitData` は `data` を文字列として保持するだけで、Base64 の decode は呼び出し側の責務である。workspace の `Cargo.toml` と `crates/tokio-moq/Cargo.toml` は `base64ct` を既に使っている。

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

### 再構成と消費 (§15, §16)

- 受信側は effective 値と `LocmafTrackDefaults` から `LocmafChunk::reconstruct` で CMAF chunk を組み立てる。CMAF chunk は chunk interface の入力であり、`Fmp4SegmentDemuxer` にそのまま渡せる。
- frame interface を使う場合は `LocmafChunk` の accessor (`sample_byte_range` / `sample_duration_at` / `sample_flags_at` / `sample_composition_time_offset`) で sample ごとに取り出せる。
- rawBoxes Object の正規形は運ばれた box の bytes そのものである。再構成を要しない。
- CMAF Header から取り出すのは、単一 trak の track_ID、mdhd.timescale、trex の既定値、hdlr の handler type、elst の有無、tenc の既定値である。これらが `LocmafTrackDefaults` になる。

## 設計方針

### track の選択とカタログの読み込み

- `src/msf/selection.rs` に LOCMAF 用の判定を追加し、`locmaf` の track を購読候補に含める。`is_loc_packaging` の意味は変えず、`loc` と `locmaf` をまとめて扱う新しい述語 (loc 系列の packaging か) を追加し、`select_track` がそれを使う。
  - `is_loc_packaging` は 0472 の完了条件と `pipeline.rs` のテストが名前で参照しているため、削除せずに残す。削除する場合は呼び出し元とテストを同時に直す。
- LOCMAF の購読可否は、`MsfTrack::locmaf_version()` が `LOCMAF_VERSION` と一致する場合だけ真とする。version が無い、または一致しない track は購読対象から外し、英語のログで 1 回だけ警告する。LOCMAF-02 §5 の MUST NOT に対応する。
  - 同じ catalog に `locmaf` と別 packaging の同一 source があれば、別 packaging の track を選んでよい (MAY)。`select_track` は候補を順に見て最初に条件を満たす track を返すため、`locmaf` の track を除外しても `loc` / `cmaf` の track が残っていれば購読は成立する。この挙動を doc コメントに書く。
  - `locmaf_version()` は 0475 で実装済みであり、本 issue では変更しない。
- `streamMapping` は `locmaf` の track では解釈しない。`extract_video_info` は `track.stream_mapping()` を呼ぶため、packaging が `locmaf` のときは呼ばずに `StreamMapping::Group` を使う。0468 (loc 以外では解釈しない) が完了していれば同じ結果になるが、本 issue は 0468 の完了を前提にせず、この分岐を自前で持つ。
- LOCMAF の track では `StreamMapping::Group` を前提にする。LOCMAF-02 §3 が 1 group 1 subgroup を MUST としているためである。`object` モードの並べ替え経路 (`ObjectModeVideo`) は通さない。

### initDataList と `LocmafTrackDefaults`

- 起動時に解決した track のうち packaging が `locmaf` の track に限り、`initRef` が指す `initDataList` entry から CMAF Header の bytes を得る。
  - entry が `inline` なら Base64 を decode する。moq-sub に Base64 の crate を依存として加える (`base64ct`。`shiguredo-rust` の選定に従う)。
  - entry が `inline` 以外の場合は、CMAF Header を取得できないため、その track を購読対象から外して英語のエラーを 1 回だけ出す。0475 は `locmaf` の initRef の type を問わないためである。取得手段 (track property / object property) の実装は本 issue の範囲外とする。
- CMAF Header のバイト列は `shiguredo_mp4::boxes::MoovBox` で decode し、次の前提を確かめる。満たさない場合は既存の `extract_video_info` の失敗と同じく、英語のエラーで起動を失敗させる。
  - media の trak (handler が `vide` か `soun`) が 1 つだけで、role (映像 / 音声) と handler が一致する。LOCMAF-02 §4.1 / §6 の「moov は単一の trak」に対応する。
  - stsd の entry が 1 つだけで、moq-sub が扱える種類 (avc1 / hev1 / hvc1 / av01 / vp08 / vp09 / Opus / mp4a) である。
  - sample entry の codec の種類が catalog の `codec` の種類と一致する。デコーダは catalog の codec から作るためである。
  - avc1 は avcC に SPS / PPS が、hev1 / hvc1 は hvcC に VPS / SPS / PPS がある。
- 得た値を `LocmafTrackDefaults` に組み立てる。`track_id` は単一 trak の tkhd、`timescale` は mdhd、`handler_type` は hdlr、`has_edit_list` は edts の有無、`trex` は mvex の trex、`tenc` は sinf / schi の tenc から作る。
  - 平文の track は `tenc` を `None` にする。保護された track は 0479 の範囲である。本 issue では `contentProtectionRefIDs` を持つ track を購読対象から外し、英語のログで 1 回だけ警告する (0472 の規則を踏襲する)。
- 同じ init segment で `Fmp4SegmentDemuxer::handle_init_segment` を一度だけ呼び、初期化済みの demuxer を track ごとに保持する。stream ごとの task はそれを clone して使う。`handle_media_segment` は `&mut self` を取るので、共有して lock するより clone のほうが既存の stream ごとの処理と合う。
- カタログの更新はメディアの経路に届かない (現状どおり)。購読中に CMAF Header が変わる場合は扱わない。

### Object の受信と chunk の再構成

- LOCMAF の Object には専用の入口の関数を設ける。入力は次のとおりである。
  - Object payload
  - Object の位置 (Group ID / Object ID)
  - track ごとの `LocmafGroupState` (group ごとに作る)
  - `LocmafTrackDefaults` と、初期化済みの `Fmp4SegmentDemuxer`
  - MOQT の Object Properties から解決した Prior Object ID Gap (復号順の判定に使う)
- 処理の順序は次のとおりである。
  - `LocmafObject::decode` で要素列を解析する。失敗した Object は破棄し、英語のログを出して `LocmafGroupState::reset` する。
  - `LocmafGroupState::apply` を呼ぶ。`Ok(None)` (rawBoxes) と `Err` のときは復号・録画に進まない。rawBoxes は state を reset するだけなので、次の full chunk から再開する。
  - `LocmafChunk::reconstruct` で CMAF chunk を組み立て、`Fmp4SegmentDemuxer::handle_media_segment` で sample を取り出す。demux した sample は demuxer を借用しているので、所有する値 (mdat 内のデータ範囲・DTS・composition offset・duration・keyframe) に写してから使う。
  - 取り出した sample を既存の復号・送出・録画の経路へ渡す。判定 (重複・購読境界・復号順) と時刻付けの規則は 0472 の cmaf の入口と同じにする。
- Object 欠落の検出は session / application の責務である (0475 の範囲外)。LOCMAF の group は 1 本の subgroup stream に載るため、次のいずれかで欠落を検出したら `LocmafGroupState::reset` し、以降の delta を適用しない。
  - 同じ group の Object ID が 1 ずつ増えない (飛びがある)。
  - subgroup stream が reset された、または Object の読み取りが途中で終わった。
  - この場合、次の full chunk、次の rawBoxes Object、または次の group から再開する。再開できないまま group が終わった場合は、その group を捨てる。
  - 復号順の判定 (`VideoDecodeOrder`) は既存の Prior Object ID Gap の経路をそのまま使う。LOCMAF の Object 欠落は gap として publisher が通知できるため、0 固定にしない。
- 時刻と keyframe:
  - 表示時刻は、sample の DTS (tfdt と trun から求めたもの) を `LocmafTrackDefaults::timescale` でマイクロ秒に換算して求める。catalog の `timescale` は使わない。
  - 換算は `loc_timestamp_us` と同じく u128 で中間計算し、`i64::MAX` で飽和させる。live capture の tfdt は Unix epoch マイクロ秒 (約 1.8e15) で、timescale は 1,000,000 なので、u64 の乗算では桁があふれる。
  - これを `TimestampKind::MediaTime` として扱う。壁時計の同期 (`prft`) は 0473 の範囲であり、本 issue では扱わない。
  - keyframe の判定は、demux した sample の `keyframe` を使う。`is_video_keyframe` の LOC property による判定は使わない。
- composition offset (B フレーム) は 0472 と同じく対応範囲外とする。0 でない sample を検出したら、その track を「対応外」とし、英語のエラーを 1 回だけ出して以後の Object をすべて破棄する。状態は track 単位で共有する。録画器には映像 track の放棄を伝え、音声の待ちを解く。

### codec 設定

- デコーダに渡す codec 設定を作るのは H.264 / H.265 だけである。CMAF Header の sample entry の avcC / hvcC からレコード本体を取り出す。0472 の cmaf の入口と同じ関数を共有する。
- AV1 は設定を作らない。AV1 のデコーダは payload 内の Sequence Header OBU で初期化するためである。
- 音声デコーダは catalog の samplerate / channelConfig から作る。Opus の catalog との整合の警告 (`validate_audio_config`) は、CMAF Header の dOps から作った `OpusHead` を渡して行う。

### `--mp4` 録画

- 再構成した CMAF chunk を demux して得た sample を、sample ごとに 1 sample として書く経路を追加する。
- CMAF Header の sample entry をそのまま使う。`start_media_recorder` が組み立てる `VideoSetup` / `AudioSetup` に、LOCMAF の track の sample entry を載せる欄を加える。
- sample entry を持つ track では、次のとおりにする。
  - `Writer::accept_video` は keyframe だけを開始条件にし、Video Config を待たない。
  - `Writer::build_entry` は sample entry をそのまま使う。
- これで LOCMAF の AV1 / AAC / VP8 / VP9 も録画の対象になる。LOC 経路の録画がこれらを扱えない理由 (sample entry を作れない、Opus しか作らない) は、sample entry が手元にある LOCMAF では当てはまらない。
- 録画器は PTS の順に並べ、`composition_time_offset` を書かない。LOCMAF の映像は届いた順 (復号順) に表示される。
- CENC のメタデータは本 issue では書かない。保護された track は購読対象から外しているため、`Sample.encryption_info` は常に `None` になる。

### 呼び出し元の分岐

- 映像は `decode_video_stream` (group モードの live) と `read_video_fetch_stream` (FETCH 応答) の両方で LOCMAF の入口を呼ぶ。FETCH 応答の経路を漏らすと、FETCH で取得した keyframe が LOC property 前提の経路で捨てられる。
- 音声は `decode_audio_stream` (subgroup)、`deliver_datagram` (main ループの datagram)、`run_side_session` (request 移行の side session の datagram) で LOCMAF の入口を呼ぶ。ただし LOCMAF は Datagram Delivery Mode を使わないため、datagram で届いた LOCMAF の Object は破棄し、英語のログを 1 回だけ出す。
- `ObjectModeVideo::deliver_object` (object モード) は通らない。LOCMAF は `streamMapping` を定義せず、group モードだけを使う。
- track 単位の状態 (再構成用の `LocmafTrackDefaults`、初期化済みの demuxer、対応外の状態、group ごとの `LocmafGroupState`) は、`prepare_delivery_state` と `ChannelSetupInputs` の既存の経路で配る。同じインスタンスを配らないと「エラーを 1 回だけ出す」と「以後すべて破棄する」が成り立たない。
  - `LocmafTrackDefaults` と初期化済みの demuxer は、カタログを解決する時点で作る。失敗は既存と同じく `receive_catalog` の `.transpose()?` で起動の失敗にする。
  - `LocmafGroupState` は Group ID ごとに作る。映像の Group は stream ごとに 1 本の task になるため、stream task の中で作ってよい。音声は 1 group が複数の Object に分かれ得るので、同じく stream task の中で作る。

### テスト

- I/O を持たない関数に切り出し、単体テストで固定する。入力は `shiguredo_mp4::boxes` で組み立てた実際のバイト列とし、モックは使わない (AGENTS.md)。
  - full → delta の列を `LocmafGroupState::apply` に通し、`LocmafChunk::reconstruct` で組み立てた chunk を `Fmp4SegmentDemuxer` で demux して sample が得られること。
  - group 境界をまたぐケース (group ごとに `LocmafGroupState` を作り直すこと、前の group の参照状態を引き継がないこと)。
  - Object 欠落 (Object ID の飛び) を検出して reset し、次の full chunk から再開すること。reset 後に delta だけが届いた場合は適用しないこと。
  - rawBoxes Object が state を reset し、chunk を返さないこと。
  - DTS のマイクロ秒換算 (live capture の epoch マイクロ秒と timescale 1,000,000 で桁があふれないこと)。
  - CMAF Header の前提 (media trak が 1 つ、stsd の entry が 1 つで扱える種類、catalog の codec と一致) の検査。
- 再構成した chunk から sample を取り出し、sample ごとに復号・時刻付け・録画されること。映像は実デコーダ、録画は実録画器、音声は実際の Opus エンコーダの出力を使う (既存の LOC 経路のテストと同じ)。
- 0476 の moq-pub で LOCMAF を publish し、moq-sub で subscribe する E2E テストを `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加する。

## 完了条件

- `locmaf` packaging の映像 / 音声 track を選択し、再生できること。
- `locmaf_version()` が `LOCMAF_VERSION` と一致しない track、および version を持たない track を購読しないこと。同じ catalog に別 packaging の同一 source があれば、そちらを選べること。
- initDataList の `inline` entry から CMAF Header を得て `LocmafTrackDefaults` を組み立て、前提 (media trak が 1 つ、stsd の entry が 1 つで扱える種類、catalog の codec と一致、avcC / hvcC にパラメータセットがある) を満たさない track で英語のエラーにより起動が失敗すること。`inline` 以外の entry を指す track は購読対象から外れること。
- `LocmafGroupState::apply` と `LocmafChunk::reconstruct` で CMAF chunk を組み立て、`Fmp4SegmentDemuxer` で sample を取り出して既存の復号・送出経路へ渡せること。
- Object 欠落 (Object ID の飛び、subgroup の reset) を検出したら `LocmafGroupState::reset` し、次の full chunk / rawBoxes / group から再開すること。reset 後の delta を適用しないこと。
- LOCMAF の Object の時刻が `TimestampKind::MediaTime` になり、keyframe の判定が demux した sample の `keyframe` になること。
- `contentProtectionRefIDs` を持つ track を購読対象から外すこと (CENC は 0479 の範囲)。
- LOCMAF の Object が datagram で届いた場合に破棄し、英語のログを 1 回だけ出すこと。
- `--mp4` 録画で、再構成した chunk を demux した sample と CMAF Header の sample entry から MP4 を書けること。LOCMAF の track では AV1 / AAC / VP8 / VP9 も録画されること。映像の track が最初の keyframe より前に対応外になっても、音声が録画されること。
- 上記を単体テストで固定し、E2E テストを `#[ignore]` 付きで追加すること。
- `crates/moq-sub/README.md` に、LOCMAF の track を購読・録画できることを追記すること。`--mp4` の行の制約 (音声は Opus のみ) は loc の track に限ると書き直すこと。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。
