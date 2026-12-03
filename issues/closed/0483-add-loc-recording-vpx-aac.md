# moq-sub の LOC 録画で VP8 / VP9 / AAC を扱えるようにする

- Created: 2026-12-03
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

moq-sub は LOC の track として VP8 / VP9 / AAC-LC を受信して再生できる (AAC-LC の再生は macOS 限定)。`--mp4` 録画はそれらを保存できない。moq-pub は LOC の映像 codec に VP8 / VP9 を選べ、macOS では音声 codec に AAC-LC を選べる。

0478 は LOCMAF の track で CMAF Header の sample entry をそのまま録画に使う。しかし LOC の track は CMAF Header を持たないため、LOC の Video Config / Audio Config から sample entry を組み立てる経路が別に要る。本 issue では、LOC の VP8 / VP9 / AAC-LC の track を `--mp4` で録画できるようにする。

0478 の完了後に着手する。0478 が `VideoSetup` / `AudioSetup` に sample entry の欄を足し、`Writer::accept_video` の開始条件を変える。本 issue はその変更の上に LOC 経路の sample entry 構築を足す。0478 が未完了の場合は実装を止め、リードに相談する。

## 現状

- `crates/moq-sub/src/mp4.rs` の `build_video_entry` は `av01` / `avc1` / `hvc1` / `hev1` だけを扱い、VP8 / VP9 は `unsupported video codec for MP4 recording` のエラーにする。
- `build_audio_entry` は常に `build_opus_box` で `Opus` の sample entry を作る。`mp4a` の sample entry を作る経路はない。
- `start_media_recorder` は音声を `decoder::is_opus_codec` が真のときだけ録画対象にする。AAC-LC の track では音声を録画せず、`MP4 recording supports Opus audio only; audio is not recorded` を警告する。
- `Writer::accept_video` は「keyframe かつ PROP_VIDEO_CONFIG が揃っている」まで待つ。VP8 / VP9 は codec 固有の設定を持たず、`crates/moq-pub/src/encoder/vpx.rs` も `video_config: None` を返すため、映像の録画が始まらない。映像が始まらない間は `Writer::accept_audio` も音声を待つため、VP8 / VP9 の映像と Opus の音声を同時に購読すると `--mp4` はファイルを作らない。
- `Writer::build_entry` は映像で PROP_VIDEO_CONFIG を運ぶ `SampleConfig::Video` を要求する。`SampleConfig` の Audio は `OpusHead` 固定である。
- `record_audio_object` は `is_opus_codec` のときだけ Audio Config を `OpusHead::parse` に通す。AAC の Audio Config は AudioSpecificConfig だが、`AudioDelivery::deliver` の分岐はこれを解釈せずに捨てている。
- `AudioSetup` は `sample_rate` と `channels` だけを持ち、codec を持たない。`VideoSetup` は `codec` と `fps` だけを持ち、sample entry に必要な幅・高さを持たない。
- `crates/moq-sub/README.md` の `--mp4` の行は「音声は Opus のみ」としている。
- `crates/moq-sub/src/mp4.rs` のテスト `build_video_entry_rejects_unsupported_codec` は `vp09.00.10.08` を未対応 codec の例に使っている。VP9 が対応対象になるとこのテストの例を変える必要がある。
- shiguredo_mp4 2026.6.0-canary.3 には次の API がある。
  - `bitstream::vp8` の `parse_frame_header` / `build_vp08_box` / `Vp8SampleEntryConfig`
  - `bitstream::vp9` の `parse_frame_header` / `build_vp09_box` / `Vp9SampleEntryConfig`
  - `bitstream::aac` の `parse_audio_specific_config` / `build_mp4a_box` / `AudioSpecificConfig` / `Mp4aSampleEntryConfig` / `AudioObjectType` / `SamplingFrequency` / `ChannelConfiguration`
  - `boxes::SampleEntry` に `Vp08` / `Vp09` / `Mp4a` の variant がある。
- `build_vp08_box` は `vpcC` の profile 0 / level 0 / bit depth 8 / chroma_subsampling 1 を固定し、幅・高さと色特性だけを呼び出し側から取る。`build_vp09_box` は keyframe または intra-only frame の `Vp9FrameHeader` を要求し、profile / bit depth / chroma_subsampling / video_full_range_flag を header から写す。level と色特性は呼び出し側が指定する。
- `build_mp4a_box` は `AudioSpecificConfig` と `Mp4aSampleEntryConfig` から `mp4a` と `esds` を組み立てる。`esds` の `ES_Descriptor` / `DecoderConfigDescriptor` / `DecoderSpecificInfo` はこの関数が作る。
- `Mp4FileDemuxer` は録画した非 fragmented MP4 を読み戻せ、最初の sample の `Sample::sample_entry` から stsd の entry を確認できる。

## 設計方針

### codec と sample entry の対応

catalog の codec 文字列と sample entry を次のように対応させる。catalog の VP8 の codec は `vp8` であり、`vp08` は sample entry の box type である。VP9 の codec は `vp09` 単独か `vp09.<profile>.<level>.<bit depth>` である。

| codec | sample entry | 構築 |
| --- | --- | --- |
| `vp8` | `vp08` | `build_vp08_box` |
| `vp09` / `vp09.*` | `vp09` | `bitstream::vp9::parse_frame_header` から `build_vp09_box` |
| `mp4a` / `mp4a.40.2` | `mp4a` | `parse_audio_specific_config` から `build_mp4a_box` |

### sample entry の出どころ

- 0478 が足す `VideoSetup` / `AudioSetup` の sample entry の欄は、0478 の完了時点では CMAF Header を持つ LOCMAF の track だけが使う (0472 の完了後は cmaf の track も使う)。LOC の track は `None` にして、`build_video_entry` / `build_audio_entry` を拡張する。
- 理由は、LOC には CMAF Header がなく、sample entry の材料が最初のサンプルまで確定しないことである。VP9 の profile / bit depth は最初の keyframe の payload から、AAC の ASC は最初の Audio Config からしか得られない。VP8 は catalog の幅・高さで確定するが、録画を始める時点まで entry を作らない既存の構造に合わせる。カタログ解決時に sample entry を作って `Setup` に載せる案は、VP9 / AAC の材料を先取りできない。
- `Writer::build_entry` は、sample entry が `Some` ならそれを clone してそのまま使い、`None` なら codec に応じて builder を呼ぶ。0478 の LOCMAF の挙動は変えない。
- `VideoSetup` に `width: u32` / `height: u32` を、`AudioSetup` に `codec: String` を足す。`AudioSetup` は 0478 で `Copy` が外れるため、追加するフィールドも `Copy` を前提にしない。

### VP8 / VP9

- VP8 / VP9 の Video Config は存在しないものとして扱う。LOC の Video Config は codec の extradata を運ぶが、`crates/moq-sub/src/decoder/vpx.rs` の doc コメントも「VP8 / VP9 には avcC / hvcC に相当する codec 固有の設定データが無く、必要な情報はペイロード内のフレームヘッダに含まれる」としている。Video Config が届いても無視する。
- VP8 は keyframe の payload を解析しない。`build_vp08_box` が profile 0 / level 0 / bit depth 8 / chroma_subsampling 1 を固定するため、次の値で足りる。
  - 幅・高さは catalog の `width` / `height` を `u16` に変換して使う。catalog の値は track 全体の値であり、単一の keyframe の寸法より sample entry に適するためである。収まらない場合はその track の録画を止め、英語のエラーを出す。
  - 色特性は `Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED` / `TRANSFER_CHARACTERISTICS_UNSPECIFIED` / `MATRIX_COEFFICIENTS_UNSPECIFIED` (いずれも 2) とし、`video_full_range_flag` は false にする。VP8 の keyframe header から色特性を得る API がなく、catalog にも色情報がないためである。
- VP9 は最初に書き出す keyframe の payload を `bitstream::vp9::parse_frame_header` で解析し、得た `Vp9FrameHeader` と `Vp9SampleEntryConfig` を `build_vp09_box` に渡す。
  - profile / bit depth / chroma_subsampling / video_full_range_flag は header から入る。
  - `level` は `Vp9SampleEntryConfig::LEVEL_UNDEFINED` (0) にする。単一の keyframe から level は確定できず、catalog の codec 文字列の level を転記すると実ストリームと食い違う可能性があるためである。
  - 色特性は VP8 と同じく Unspecified (2) にする。
  - 幅・高さは catalog の値を使う。
  - parse または build に失敗した場合は、その track の録画を止めて英語のエラーを出す (既存の entry 構築失敗と同じ扱い)。再生は継続する。
- 最初に書き出す映像サンプルが最初の keyframe になるとは限らない。`Writer::insert` は基準時刻より前のサンプルを `MAX_TRACK_START_OFFSET_US` (60 秒) 以内のときだけ破棄し、それより大きい差は受理する。そのため、keyframe の後に 60 秒以上前の timestamp を持つ delta が届くと、その delta が最初に flush される映像サンプルになり得る。
- これを避けるため、`Writer` は `video_started` を立てた最初の keyframe の payload と config (`PROP_VIDEO_CONFIG`) を保持し、sample entry の構築にはその keyframe の payload と config を使う。`audio_config` を保持するのと同じ形にする。mixed time base の入力でも、VP9 の entry 構築が delta で失敗せず、AV1 / H.264 / H.265 の config が失われないことをテストで固定する。

### AAC

- AAC の Audio Config は AudioSpecificConfig (ISO/IEC 14496-3 §1.6.2.1) である。`parse_audio_specific_config` で解析し、`build_mp4a_box` に渡す。`esds` の `ES_Descriptor` / `DecoderConfigDescriptor` / `DecoderSpecificInfo` は自前で組まず、この関数に任せる。
- `Mp4aSampleEntryConfig` は、`es_id` を `EsDescriptor::MIN_ES_ID`、`buffer_size_db` を 0、`max_bitrate` / `avg_bitrate` を 0 にする。録画のセットアップは catalog の `bitrate` / `avgBitrate` を運んでおらず、esds のビットレートは情報提供用であるため、0 (不明) とする。
- catalog の `samplerate` / `channelConfig` との整合は次のように取る。
  - ASC が届いた場合は ASC を録画の sample entry の正とする。`build_mp4a_box` は channelcount / samplerate を ASC から導出する。
  - ASC のサンプリング周波数・チャンネル数が catalog と食い違う場合は、英語の警告を 1 回出す。再生のデコーダは catalog の値で作り続ける。
  - codec が `mp4a.40.2` で ASC が届かない場合は、catalog の `samplerate` と `channelConfig` から AAC-LC の ASC を組み立てる (`AudioObjectType::AacLc` / `SamplingFrequency::from_hz` / `ChannelConfiguration::Mono` または `Stereo`)。`channelConfig` は購読時に 1 / 2 に検証済みである。bare `mp4a` ではこの合成をせず、録画しない。
    - `samplerate` が 0 または `SamplingFrequency::from_hz` が受け付けない値の場合は、音声の録画を止め、英語の警告を 1 回出す。
  - ASC が届いたが `parse_audio_specific_config` が失敗した場合は、AAC-LC 以外の object type である可能性があるため、catalog からの ASC 合成でフォールバックしない。音声の録画を止め、英語の警告を 1 回出す。この「ASC が無い」と「ASC が不正」を区別するため、`AudioSample.config` は `Option` ではなく次の状態を持つ型にする。
- 録画する AAC は AAC-LC に限る。`mp4a.40.2` は AAC-LC が確定しているので、ASC が無ければ catalog から合成する。`mp4a` 単独は AAC-LC を特定しない (RFC 6381 §3.3) ため、ASC が届いて AAC-LC と解析できた場合だけ録画し、ASC が無い場合は録画しない。`mp4a.40.5` などの AAC-LC 以外の object type は、再生はそのまま行い、音声の録画だけを行わない。`build_mp4a_box` が AAC-LC の ASC しか受け付けないため、誤った esds を書かないようにする。
- `AudioSample` の `config` を `AudioConfigState` に変える。variant は `None` (Audio Config が届いていない)、`Opus(OpusHead)`、`Aac(AudioSpecificConfig)`、`Invalid` (Audio Config が届いたが解析できない) とする。
  - `AudioDelivery` の `is_opus_codec: bool` は codec 種別 (Opus / AAC / その他) に置き換え、`record_audio_object` が種別に応じて OpusHead または ASC を解析し、失敗時は `Invalid` を入れる。
  - `build_audio_entry` は `None` と `Invalid` を区別して扱う。
- 録画対象の音声 codec の判定は `crates/moq-sub/src/mp4.rs` の `is_recordable_audio_codec` に切り出し、`start_media_recorder` とテストで共有する。
- 音声サンプルの尺のフォールバックを、Opus は 20 ms のまま、AAC-LC は 1024 / sample rate にする。AAC-LC の 1 frame は 1024 サンプルであり、20 ms 固定は 48 kHz で約 1.33 ms ずれる。`sample_rate` が 0 の場合はゼロ除算を避けて 20 ms にフォールバックする。

### Writer の開始条件と entry 構築

- `Writer::accept_video` の開始条件は「keyframe であり、かつ次のいずれか」にする。
  - LOCMAF の sample entry を持つ。
  - codec が VP8 / VP9 である。
  - PROP_VIDEO_CONFIG を持つ (既存の AV1 / H.264 / H.265)。
- `build_video_entry` を `VideoSetup`、既存 codec 用の config (`Option<&[u8]>`)、最初の keyframe の payload を受け取る形に変え、VP8 / VP9 の分岐を足す。AV1 / H.264 / H.265 は config、VP8 / VP9 は payload を使う (VP8 はどちらも使わない)。
- `build_audio_entry` を `AudioSetup` と `&AudioConfigState` を受け取る形に変え、codec で Opus と AAC を分岐する。`None` と `Invalid` を区別し、AAC では `None` のときだけ catalog から ASC を合成し、`Invalid` なら録画を止める。返り値を `Result<SampleEntry>` にする。
- Writer の `audio_opus_head` を `audio_config: AudioConfigState` に置き換え、破棄された先頭サンプルが運んだ設定を sample entry の構築に使えるようにする (既存の OpusHead の保持と同じ)。`Invalid` も保持し、解析失敗を「未観測」と取り違えない。

### 起動時の設定とドキュメント

- `start_media_recorder` は Opus に加えて `mp4a.40.2` と bare `mp4a` も暫定的に `AudioSetup` にする (bare `mp4a` は ASC が AAC-LC と解析できた場合だけ sample entry を作る)。`AudioSetup` を作らないと `Writer::accept_audio` が音声を受理せず、ASC を見る機会が無いためである。
- AAC-LC 以外の `mp4a.*` と、録画できない codec は音声を録画せず英語の警告を出す。既存の警告文 `MP4 recording supports Opus audio only; audio is not recorded` は AAC-LC を加えた文面に更新する。
- `crates/moq-sub/README.md` の `--mp4` の行を、映像は VP8 / VP9 / AV1 / H.264 / H.265、音声は Opus / AAC-LC を録画できると書き直す。0478 が入れる「Opus のみは loc の track に限る」という記述も、本 issue で「loc の track でも Opus / AAC-LC を録画できる」に直す。
- `crates/moq-sub/src/mp4.rs` のモジュール doc と `VideoSetup` / `AudioSetup` の doc の対応 codec を更新する。
- `docs/missing-features.md` の 6.13 (録画の音声は Opus のみ) が本 issue の完了時点の録画対応と食い違わないようにする。6.13 の更新は本 issue が担当する (0474 は 6.13 を本 issue の担当として対象外にしている)。

## テスト

- 入力は実際の VP8 / VP9 の keyframe と AAC-LC の ASC を使い、モックは使わない。
  - VP8 は libvpx が生成した keyframe (shiguredo_mp4 の testdata `black-vp8-keyframe.vp8` と同じバイト列) を使う。
  - VP9 は libvpx-vp9 が生成した keyframe (shiguredo_mp4 の testdata `black-vp9-keyframe.vp9` と同じバイト列) を使う。
  - AAC-LC は 48 kHz モノラルの ASC (AOT 2 / samplingFrequencyIndex 3 / channelConfiguration 1 の `0x11 0x88`) を使う。
- `Recorder::start` で録画し、`Mp4FileDemuxer` で読み戻して最初の `Sample::sample_entry` を確かめる。
  - VP8: `SampleEntry::Vp08` であり、`vpcC` の profile 0 / level 0 / bit depth 8 / chroma_subsampling 1 と catalog の幅・高さが入っていること。
  - VP9: `SampleEntry::Vp09` であり、`vpcC` の profile / bit depth / chroma_subsampling / video_full_range_flag が keyframe の `Vp9FrameHeader` と一致し、level が 0 であること。
  - AAC: `SampleEntry::Mp4a` であり、`esds` の `DecoderSpecificInfo` が `encode_audio_specific_config` の正規形と一致し、channelcount / samplerate が ASC 由来であること。
- Video Config を持たない VP8 / VP9 の keyframe で録画が始まること、および Opus の音声を併せて録画できることを固定する。
- mixed time base の入力で、keyframe の後に 60 秒以上前の timestamp を持つ delta が届いても、VP9 の sample entry が keyframe の payload から作られることを固定する。AV1 では keyframe の Video Config が sample entry に使われることも固定する。
- AAC の Audio Config を持たない音声でも catalog から `mp4a` の sample entry を作って録画できること、Audio Config の ASC と catalog が食い違う場合に警告が出ることを固定する。
- 最初の音声サンプルが破棄された場合でも、そのサンプルが運んだ ASC が sample entry に使われることを固定する。
- `is_recordable_audio_codec` が `opus` / `mp4a` / `mp4a.40.2` を真、`mp4a.40.5` を偽にすること。bare `mp4a` の録画可否は、ASC の解析結果を見て `build_audio_entry` が決める。
- ASC が届いて解析に失敗した場合、音声の録画が止まり、英語の警告が 1 回出ること。bare `mp4a` で ASC が無い場合も録画しないこと。
- 音声サンプルの期待尺が、Opus は 20 ms、loc packaging の AAC-LC は 1024 / sample rate になること。locmaf packaging の track は CMAF Header の sample entry を使うため、1 フレームのサンプル数を codec 文字列から決められず 20 ms のままになる。
- 既存の Opus / AV1 / H.264 / H.265 の録画の挙動が変わらないこと (関数のシグネチャ変更に伴うテストコードの修正は除く)。`build_video_entry_rejects_unsupported_codec` の未対応 codec の例は `vp09.00.10.08` 以外に変える。
- 録画のテストは shiguredo_mp4 だけで完結するため、macOS 以外でも実行できる。

## 完了条件

- LOC の VP8 / VP9 / AAC-LC の track を `--mp4` で録画できること。
  - VP8 / VP9 は Video Config が無くても最初の keyframe から録画が始まること。
  - VP8 / VP9 の映像と Opus / AAC-LC の音声を同時に購読した場合も、映像の開始待ちで音声が録画されない状態にならないこと。ただし、Video Frame Marking も Video Config も無い track は、範囲外のとおり録画しない。
- 録画した MP4 の stsd の sample entry が、VP8 は `vp08`、VP9 は `vp09`、AAC-LC は `mp4a` であること。
- VP8 の `vpcC` が profile 0 / level 0 / bit depth 8 / chroma_subsampling 1 と catalog の幅・高さになること。
- VP9 の `vpcC` が最初の keyframe の `Vp9FrameHeader` と一致し、level が 0 であること。
- AAC の `esds` が ASC を `DecoderSpecificInfo` に持ち、channelcount / samplerate が ASC 由来であること。
- AAC の Audio Config が無い場合に catalog から AAC-LC の ASC を組み立てて録画できること。ASC が届いたが解析できない場合は録画せず、英語の警告が 1 回出ること。
- AAC の Audio Config と catalog の samplerate / channelConfig が食い違う場合に英語の警告が出ること。
- AAC-LC 以外の `mp4a.*` と、ASC を持たない `mp4a` 単独は音声を録画せず、英語の警告を 1 回出すこと。
- 0478 の sample entry を持つ track は、その sample entry をそのまま使うこと (LOCMAF の録画が変わらないこと)。
- 既存の Opus / AV1 / H.264 / H.265 の録画が変わらないこと。
- 上記をモックなしの単体テストで固定すること。
- `crates/moq-sub/README.md` の `--mp4` の制約、`crates/moq-sub/src/mp4.rs` のモジュール doc、`docs/missing-features.md` の 6.13 を更新すること。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 範囲外

- Video Frame Marking も Video Config も無い publisher の VP8 / VP9 の keyframe 判定。LOC 経路の既存規則 (Video Frame Marking が無ければ Video Config の有無で代用する) のままとし、そのような track の録画は開始されない。
- catalog の `bitrate` / `avgBitrate` を esds に載せること。
- AAC-LC 以外の object type (HE-AAC など) の録画。
- リレーを必要とする E2E テストの追加。stsd は単体テストで固定する。
- 0478 が扱う LOCMAF の受信経路と、B フレーム (composition offset) の扱い。

## 解決方法

moq-sub の `--mp4` 録画で、LOC packaging の VP8 / VP9 の映像と AAC-LC の音声を扱えるようにした。

- `VideoSetup` に catalog の幅・高さ、`AudioSetup` に codec を足した。VP8 は `build_vp08_box` で固定の `vpcC` と catalog の寸法、VP9 は最初のキーフレームの uncompressed header と catalog の寸法から `vp09` の sample entry を組み立てる
- Video Config を持たない VP8 / VP9 は、最初のキーフレームだけで録画を開始する。`Writer` は最初に受け入れたキーフレームの payload と Video Config を保持し、mixed time base で delta が先に flush されても keyframe から sample entry を作る
- AAC は `AudioSpecificConfig` を `AudioConfigState` で「未観測」「Opus」「AAC」「解析失敗」に区別し、`mp4a` の sample entry と `esds` を組み立てる。ASC が無い `mp4a.40.2` は catalog から AAC-LC の ASC を合成し、解析に失敗した場合と ASC を持たない bare `mp4a` は音声を録画しない
- ASC と catalog の samplerate / channelConfig が食い違う場合は英語の警告を出し、sample entry は ASC を正とする
- 期待尺を codec に応じて変えた (Opus 20 ms、loc packaging の AAC-LC は 1024 / sample rate)。locmaf packaging は CMAF Header の sample entry を使うため従来の 20 ms のままにした
- 実 VP8 / VP9 キーフレームと実 ASC を使う単体テストを追加し、README と `docs/missing-features.md` を更新した
