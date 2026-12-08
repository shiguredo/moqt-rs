# DRM (ClearKey) ライブ LOCMAF 設計

## この文書の目的

Sora の Media over QUIC 実装 (MoQ リレー) を介して、配信側で暗号化した音声と映像を送出し、受信側で復号して再生するまでの設計をまとめる。

最初の対象は ClearKey とし、配信側はカメラ / マイク / 疑似キャプチャの入力をその場で LOCMAF にパッケージし、CENC で暗号化して送出する。
MP4 ファイルを入力にするのではなく、通常の配信経路の中で暗号化する。

## 結論

- 配信側はライブ入力から LOCMAF を組み立て、その場で CENC 暗号化して送出する
- CLI に `--packaging locmaf` を追加し、カメラ / 疑似キャプチャ / MP4 再エンコードの入力で使えるようにする
- 保護方式は `cenc` (AES-128-CTR) とする
- 鍵方式は ClearKey とし、鍵は CLI の `--clear-key KID:KEY` で渡す
- 音声は full-sample 暗号化、映像は NAL 単位の subsample 暗号化とする
- 映像の対応コーデックは H.264 / H.265 とする
- 暗号化と復号は新しい共有クレート `crates/moq-cenc` に置く
- `moq-sub` は保護された LOCMAF の track を復号して再生する
- `--drm` は追加しない。既存の `--drm-system` は入力の保護方式を表すため、出力の暗号化と混ぜない

## 実装状況

- `crates/moq-cenc` は実装済みである。AES-128-CTR のサンプル暗号化と復号、8 / 16 バイト IV、subsample をまたぐ CTR、H.264 / H.265 の NAL subsample、AV1 のタイル境界、VP9 の superframe と uncompressed header の解析、ClearKey の `pssh`、`tenc`、`encv` / `enca` の組み立てを持つ。テストは 53 件通過している
- `moq-pub` のライブ LOCMAF は実装済みである。`--packaging locmaf` と `--clear-key` を追加し、カメラ / 疑似キャプチャ / `--input-mp4` / `--input-mp4-reencode` から `LocmafChunk` を組み立てる
- 映像は H.264 / H.265 / AV1 / VP9 の subsample、音声は full-sample で暗号化する。保護された sample entry と `pssh` を持つ init segment をカタログの inline の `initDataList` に載せ、`contentProtections` と `contentProtectionRefIDs` も組み立てる
- `moq-sub` の保護 LOCMAF の復号は実装済みである。`--clear-key KID:KEY` を繰り返し指定でき、`tenc.default_KID` に一致する鍵で映像の subsample と音声の full-sample を復号して再生する。復号は codec に依存せず、`senc` の subsample map だけで動く。復号した sample は録画に使わず、録画は暗号化されたまま fragmented MP4 に書く
- `cbcs`、VP8 の暗号化、ブラウザ EME、ライセンスサーバー、LOC から CMAF へのゲートウェイは未実装である

## 設計時の現状

このリポジトリには CENC の signaling とコンテナの再構成が既に実装されている。

- CMSF カタログの `contentProtections` / `contentProtectionRefIDs` の encode / decode と検証
- `tenc` / `pssh` / `senc` / `saiz` / `saio` のボックスと、LOCMAF の CENC フィールド
- `--input-cmaf` / `--input-cmaf-audio` による保護された CMAF のパススルー配信
- `moq-sub` による保護された LOCMAF の購読と、暗号化されたままの fragmented MP4 録画

この設計を始めた時点では、次のものは実装されていなかった。

- ライブ入力から LOCMAF を組み立てる publisher 経路
- 平文のサンプルを CENC で暗号化する処理
- 平文の sample entry を `encv` / `enca` に置き換える処理
- 保護されたトラックを復号してデコードする処理
- ClearKey の鍵を CLI から受け取る処理

設計当時の LOCMAF は `--input-cmaf` / `--input-cmaf-audio` のファイル入力からしか作れなかった。
ライブ入力の LOCMAF は今回新しく追加した。

`docs/msf.md` には「暗号化と復号そのものは範囲外である」と書いてあった。
この文書は、その範囲をライブ LOCMAF のサンプルに限って実装するための設計である。

## 全体像

### サンプルの構成

```text
カメラ / マイク / 疑似キャプチャ
    |
    | エンコード
    v
moq-pub (ライブ LOCMAF + CENC)
    |
    | LOCMAF (ClearKey)
    v
Sora の Media over QUIC 実装 (MoQ リレー)
    |
    | LOCMAF (ClearKey)
    v
moq-sub (復号して再生)
```

`moq-pub` は入力フレームをエンコードし、サンプル単位で暗号化して LOCMAF の Object として送る。
`moq-sub` は LOCMAF を購読し、サンプル単位で復号してデコーダへ渡す。

### 将来のゲートウェイ

最終的には、Sora の MoQ リレーから平文の LOC トラックを受け取り、DRM をかけて別の名前空間へ戻すゲートウェイが必要になる。

```text
publisher
    | LOC (平文)
    v
Sora の Media over QUIC 実装
    | LOC (平文)
    v
DRM ゲートウェイ ---- 鍵の取得 (将来は CPIX など)
    | CMAF / LOCMAF + CENC
    v
Sora の Media over QUIC 実装
    |
    v
視聴者
```

このゲートウェイは今回のサンプルとは別の実装になる。
ただし、サンプルで作る次の部分はそのまま再利用する。

- AES-CTR によるサンプル暗号化と IV の扱い
- sample entry の保護と init segment の組み立て
- ClearKey の pssh と、CMSF カタログの `contentProtections` の組み立て
- ライブのサンプルから `LocmafChunk` を組み立てる処理

ゲートウェイに固有の作業は、LOC から CMAF を作る部分 (Annex B から長さプレフィックスへの変換、avcC / hvcC の組み立て、タイムスタンプの補正) である。
これは暗号化とは独立している。

### 今回の実装範囲

- `crates/moq-pub` と `crates/moq-sub` を拡張する
- リポジトリ直下に別のバイナリを新設するのではなく、既存のサンプルを使う
- `moq-pub` の追加は次のとおり
  - `--packaging locmaf` を追加する
  - カメラ / 疑似キャプチャ / `--input-mp4` / `--input-mp4-reencode` の入力を対象にする
  - `--clear-key` で出力を暗号化する
- `moq-sub` の追加は次のとおり
  - `--clear-key` で保護された LOCMAF を復号する
- `--input-cmaf` / `--input-cmaf-audio` は既存のパススルー経路として残す。今回の暗号化の対象にはしない
- cmaf packaging の保護トラックの購読と復号は対象外とする

## 方式の決定

### cenc を選ぶ

CMSF は `cbcs` を RECOMMENDED としているが、今回のサンプルは `cenc` を使う。
理由は次のとおりである。

- Chrome は ClearKey で `cenc` を常にサポートする
- CMSF の ClearKey の例も `cenc` である
- `cenc` は per-sample IV と AES-CTR だけで実装でき、`cbcs` のパターン暗号と constant IV が不要である
- LOCMAF と既存の `LocmafCenc` は `cenc` の per-sample IV と subsample map をそのまま運べる

`cbcs` は FairPlay とハードウェアデコーダ向けの次段階とする。
`cbcs` を実装するときは、次の点を追加する。

- `tenc` の `default_constant_IV`
- `crypt_byte_block` / `skip_byte_block`
- subsample ごとに CBC チェーンを constant IV から開始する処理
- 16 バイト未満の末尾を clear にする処理

### ClearKey を使う

ClearKey は試験用の鍵システムであり、ライセンスサーバーなしで鍵を渡せる。
今回のサンプルでは、`moq-pub` と `moq-sub` の両方に同じ KID と鍵を CLI で渡す。

- system ID は `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` に固定する
- `pssh` は version 1 とし、system ID と KID リストを持つ
- `pssh` の `data` は空にする
- ClearKey の鍵は 16 バイト、KID も 16 バイトとする

`pssh` は ClearKey では SHOULD であり、EME の `encrypted` イベントの initData にも使われる。
今回のサンプルは `pssh` を必ず init segment とカタログに入れる。

### 鍵の形式

CLI では `KID:KEY` の形式で受け取る。

- KID は 32 桁の 16 進数、または `8-4-4-4-12` の UUID 形式
- KEY は 32 桁の 16 進数
- 大文字と小文字は区別しない
- 区切りのコロンは 1 つだけ許可する

例:

```text
01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff
```

鍵は argv に残るため、`ps` やシェル履歴から見える。
サンプル用途に限ることを help と README に明記する。
鍵はログとエラーメッセージには出さない。

## 配信側の設計

### 共有クレート moq-cenc

`crates/moq-cenc` を新しい workspace member として追加する。
`shiguredo_moqt` 本体は no_std を維持するため、暗号処理はこのクレートに閉じ込める。

構成:

- `key.rs`
  - `ClearKey` (KID と鍵)
  - `KID:KEY` のパースと検証
  - 鍵を伏せる `Debug`
- `cenc.rs`
  - `ProtectionScheme` (`Cenc` だけを実装し、`Cbcs` は明示的に拒否する)
  - `TrackEncryption` (`tenc` の既定値)
  - `SampleEncryption` (per-sample IV と subsample map)
  - IV の展開、AES-128-CTR の暗号化と復号
- `nal.rs`
  - H.264 / H.265 の長さプレフィックス付き NAL の走査
  - VCL / 非 VCL の判定
  - subsample map の組み立て
- `mp4.rs`
  - `tenc` / `sinf` / `schm` / `schi` の組み立て
  - 平文の sample entry から `encv` / `enca` への変換
  - ClearKey の `pssh` の組み立て
- `error.rs`
  - このクレートのエラー型

依存は `aws-lc-rs` と `shiguredo_mp4` に限定する。
暗号ライブラリは時雨堂の規約に合わせて `aws-lc-rs` を使う。

### ライブ LOCMAF publisher

`moq-pub` に `crates/moq-pub/src/locmaf_packaging.rs` を追加する。
既存の `cmaf_packaging.rs` と同じく、エンコーダ出力から LOCMAF の Object を組み立てる。

#### init segment

CMAF Header (`ftyp` + `moov`) は、既存の `cmaf_packaging::init_segment` と同じ方法で組み立てる。
`Fmp4SegmentMuxer` に sample entry と timescale を渡して `ftyp` + `moov` を得る。

暗号化する場合は、次の順で保護する。

1. エンコーダの設定から平文の sample entry を作る
2. `moq-cenc` の `protect_sample_entry` で `encv` / `enca` を作る
3. `tenc` と ClearKey の `pssh` を組み立てる
4. `Fmp4SegmentMuxer` の `SegmentMuxerOptions` に `pssh` を渡し、保護された sample entry で init segment を作る

カタログの `initDataList` には、この init segment を Base64 にして inline で載せる。

#### サンプルから LocmafChunk を作る

ライブの 1 サンプルを 1 つの `LocmafChunk` にする。

- 映像
  - 1 フレーム = 1 Object
  - キーフレームで新しい Group を開始する
  - `sample_count = 1`
  - `base_media_decode_time` はフレームの timestamp
  - `sample_durations`、`sample_sizes`、`sample_flags`、`composition_time_offsets` を 1 要素で作る
  - `mdat_payload` は暗号化したサンプル
  - `cenc` は subsample map を持つ `LocmafCenc`
- 音声
  - 1 フレーム = 1 Object
  - 最初は 1 フレーム = 1 Group とし、各 Group の先頭で full header を送る
  - `mdat_payload` は暗号化したサンプル
  - `cenc` は full-sample 暗号化の `LocmafCenc`
- 共通
  - `sequence_number` は track ごとに 1 から増やす
  - `sample_description_index` は 1
  - `gen_boxes` は空にする。`prft` は今回のサンプルでは付けない
  - `LocmafChunk` を `LocmafGroupState::encode_full` / `encode_delta` に渡し、LOCMAF Object にする

音声を 1 フレーム = 1 Group にすると delta header の圧縮効果は得られないが、Group の境界が単純になり、最初の実装として扱いやすい。
音声 Group を映像の GOP に揃える最適化は後続とする。

#### 既存の LOCMAF 送信経路の再利用

`moq-pub` には `--input-cmaf` 用の LOCMAF 送信経路が既にある。

- `LocmafInput::Chunk` を `send_locmaf_input` / `send_locmaf_audio_input` に渡す
- Group の開始で Subgroup stream を開き、full header を送る
- 同じ Group の続きは delta header を送る

ライブ入力でも、エンコード済みフレームから `LocmafChunk` を作り、同じ `LocmafInput::Chunk` として渡す。
新しい送信経路を二重に作らない。

#### カタログ

ライブ LOCMAF の catalog track は次の値を持つ。

- `packaging` は `locmaf`
- `packagingMetadata` は `version=0.4`
- `initRef` は inline の `initDataList` entry を指す
- `contentProtectionRefIDs` は暗号化する track にだけ付ける

映像と音声の両方を配信する場合は、それぞれの init segment を `initDataList` に載せる。
カタログは、映像と音声の最初のサンプルが揃って sample entry が確定してから送る。
それまでのサンプルは保持し、保持量が上限を超えたらエラーにする。

#### 暗号化のタイミング

ライブ入力は周回しないため、`--input-cmaf` のような two-time pad の問題はない。
サンプルごとに 8 バイトの IV を生成し、その場で暗号化する。

- 音声はサンプル全体を 1 つの protected range とする
- 映像は NAL 単位に分割し、clear と protected の範囲を作る
- subsample の clear + protected の合計は、必ずサンプルサイズと一致させる
- 暗号化したサンプルから `LocmafCenc` を組み立てる

### AES-128-CTR と IV

`cenc` の IV は 8 バイトまたは 16 バイトである。
今回は 8 バイトを使う。

- 8 バイト IV は 16 バイトの counter block の bytes 0..7 にコピーし、bytes 8..15 を 0 にする
- counter block の下位 8 バイト (bytes 8..15) が 64 bit big-endian のブロックカウンタになる
- clear 領域を挟んでも、protected 領域は 1 本の連続した CTR ストリームとして扱う
- protected 領域の合計を連結して AES-CTR をかけ、元の位置へ戻す

実装では、サンプルごとに protected 領域を連結したバッファを作り、`aws_lc_rs::cipher::EncryptingKey::ctr` と `EncryptionContext::Iv128` で処理する。
復号は同じ処理を `DecryptingKey::ctr` で行う。

### 動画の subsample

CENC では、NAL 構造の動画は full-sample 暗号化ではなく subsample 暗号化を使う。
今回の実装は H.264 / H.265 を対象にする。

H.264:

- NAL の長さプレフィックスは clear にする
- NAL ヘッダ (1 バイト) は clear にする
- スライス NAL は、長さプレフィックスに続く NAL の先頭 32 バイトまでを clear にし、残りを protected にする
- SPS / PPS / SEI / AUD などの非 VCL NAL は全体を clear にする

H.265:

- NAL の長さプレフィックスは clear にする
- NAL ヘッダ (2 バイト) は clear にする
- スライス NAL は、長さプレフィックスに続く NAL の先頭 32 バイトまでを clear にし、残りを protected にする
- VPS / SPS / PPS / SEI / AUD などの非 VCL NAL は全体を clear にする

32 バイトの clear は Apple の SAMPLE-AES と同じ考え方である。
CENC が要求する NAL 長と NAL ヘッダの clear を満たし、スライスヘッダも clear に収めることを意図する。
スライスヘッダの終端を厳密に求める最適化は、後続の課題とする。

NAL の長さプレフィックスのサイズは、sample entry の `avcC` / `hvcC` の `lengthSizeMinusOne` から決める。
`BytesOfClearData` は u16 のため、32 バイトの clear と長さプレフィックスは収まる。
subsample 数が多く `saiz` の補助情報が 255 バイトを超える場合は、エラーにする。

AV1:

- すべての OBU ヘッダと `obu_size` は clear にする
- Temporal Delimiter / Sequence Header / Frame Header / Redundant Frame Header / Padding / Metadata OBU は全体を clear にする
- `OBU_FRAME` / `OBU_TILE_GROUP` のタイルデータを保護する
- タイルのサイズが 16 バイトの倍数でない場合、保護区間の開始を後ろへずらし、終端はタイルの最後のバイトに固定する
- 16 バイト未満のタイルは保護せず、周囲の clear に含める

AV1 の規則は AV1 Codec ISO Media File Format Binding v1.3.0 §4.1 の cenc の 3 条件に由来する。

- `BytesOfProtectedData` は 16 バイトの倍数であること
- `BytesOfProtectedData` は `decode_tile` の最後のバイトで終わること
- `BytesOfProtectedData` は `decode_tile` の完全な 16 バイトブロックすべてを覆うこと

原文の NOTE も「`BytesOfProtectedData` が `decode_tile` の先頭ではなく、その後ろの何バイトかから始まりうる」と述べており、開始側をずらす解釈と一致する。

VP9:

- uncompressed header は clear にする
- 保護区間の開始を 16 バイト境界へ揃え、終端はフレームの末尾に固定する
- superframe では各フレームの uncompressed header と superframe index を clear にする
- `NumFrames` が 1 の superframe も合法であり、index の有無 (`index_size > 0`) で superframe を判定する
- 16 バイト未満のフレームは保護せず、全体を clear にする

VP9 の規則は VP Codec ISO Media File Format Binding v1.0 の "Common Encryption" に由来する。
同節は "Block alignment is achieved by adjusting the size of the unencrypted bytes that precede the encrypted bytes for the frame" と述べており、調整するのは開始側の clear 長だけである。
また `sinf` の `schm.scheme_type` は `cenc` でなければならない (SHALL)。

VP8 は対象外とする。
VP8 / VP9 binding は VP8 も subsample 暗号化の対象と書くが、VP8 の clear 範囲を定めた規定が無い。
参照実装も VP8 の subsample 暗号化を行っていない (Shaka Packager は full-sample 暗号化、GPAC は実質未対応)。
`--clear-key` と VP8 を組み合わせた場合は、対応していないコーデックとしてエラーにする。

### LOCMAF への載せ方

- 音声は `per_sample_iv_size = 8`、`initialization_vectors` に IV を並べ、`subsample_map = None` とする
- 映像は `per_sample_iv_size = 8`、`subsample_map = Some(...)` とする
- `LocmafCenc` の IV の長さは `sample_count * 8` に一致させる
- `LocmafChunk.cenc` は保護されたすべての chunk で `Some` にする

`LocmafGroupState::encode_full` / `encode_delta` は、`LocmafCenc` の per-sample IV と subsample map を LOCMAF のフィールドに変換する。
既存の実装をそのまま使う。

### カタログの Content Protection

カタログには次の値を載せる。

- root の `contentProtections` に ClearKey の entry を 1 つ以上
  - `refID` は映像が `cp-0`、音声が `cp-audio-0`
  - `defaultKID` は KID の UUID 表記
  - `scheme` は `cenc`
  - `drmSystem.systemID` は ClearKey
  - `pssh` は Base64 にした version 1 の PSSH box
  - `laURL` は `--drm-la-url` が指定されたときだけ
- track の `contentProtectionRefIDs` に対応する `refID`

映像と音声で同じ鍵を使う場合も、track ごとに entry を作る。
`refID` の prefix は既存の `build_content_protections` の規則に合わせる。

## 受信側の設計

### 鍵の照合

`moq-sub` は保護された LOCMAF の track について、次の条件を満たすときだけ復号する。

- カタログの `contentProtections` に ClearKey の system ID がある
- `tenc.scheme_type` が `cenc` である
- `tenc.default_kid` に対応する鍵が `--clear-key` で渡されている

条件を満たさない場合は、従来どおり購読と録画だけを行い、再生しない。
`cbcs` の track は復号せず、理由を 1 回だけ警告する。

### 復号の位置

`moq-sub` は LOCMAF Object を CMAF chunk に戻し、`Fmp4SegmentDemuxer` でサンプルを取り出している。
復号は demux の後、デコーダへ渡す直前に行う。

- `LocmafSample.encryption_info` から per-sample IV と subsample map を得る
- `tenc` から scheme と KID を得る
- `moq-cenc` の復号関数でサンプルを復号する
- 復号したバイト列だけをデコーダへ渡す

録画には暗号化された `LocmafSample.data` をそのまま渡す。
復号したデータで `LocmafSample` を書き換えない。
`--mp4` の出力は従来どおり、CENC メタデータ付きの fragmented MP4 になる。

### 映像のコーデック設定

`moq-sub` の `decode_cmaf_init_segment` は、保護された `Encv` から内側の codec の 4CC だけを確認し、`video_config` を `None` にしている。
H.264 / H.265 を復号して再生するには、`Encv` の `unknown_boxes` から `avcC` / `hvcC` を取り出す必要がある。

- `frma` が `avc1` の場合は `AvccBox` を探し、SPS / PPS を確認する
- `frma` が `hvc1` / `hev1` の場合は `HvccBox` を探し、VPS / SPS / PPS を確認する
- `frma` が `av01` / `vp08` / `vp09` の場合は従来どおり `None` にする

音声の Opus は、カタログの samplerate と channelConfig からデコーダを作れるため、`dOps` の取り出しは今回の必須要件にしない。
ただし、録画と整合させるために `dOps` を読む実装は後続で追加できる。

### 再生の可否

現在の `moq-sub` は、保護された track ではデコーダを作らない分岐を持っている。
この分岐を「鍵があり、scheme が `cenc` で、コーデックが復号可能ならデコーダを作る」に変える。

対象となる箇所:

- `crates/moq-sub/src/pipeline.rs` の `resolve_cmaf_protection`
- `VideoTrackInfo` / `AudioTrackInfo` の保護フラグ
- 映像デコーダの probe と生成
- 音声デコーダの生成
- `video_decoding_enabled`
- `deliver_locmaf_object` と `deliver_video_samples` のデコード直前

復号に失敗した場合は、その track を復号不可として記録し、以後は録画だけを続ける。
失敗のログは track ごとに 1 回に抑える。

## CLI

### 方針

`--drm` は追加しない。
`--clear-key KID:KEY` だけを追加する。

理由:

- 既存の `--drm-system` は入力の CMAF が既に保護されていることを表す。出力の暗号化に同じ名前を広げると、入力が平文か保護済みかを CLI から判別できなくなる
- CENC の暗号化は 1 回だが、DRM の signaling は複数並べられる。単一値の `--drm <SYSTEM>` は、将来のマルチ DRM を表現できない
- ClearKey は鍵の渡し方 (key provider) と鍵システムの両方を指す。`--clear-key` は鍵の出所を表す名前として自然である
- dash.js の `clearkeys` と Shaka Player の `drm.clearKeys` と同じく、KID と鍵の組で指定できる

将来は次のオプションを追加できる。

- `--clear-key-file PATH`: W3C EME の JWK Set (base64url)
- `--drm-la-url URL`: カタログの `laURL`
- `--cpix-url URL`: CPIX で鍵を取得する key provider
- `--protection-scheme cenc|cbcs`

### moq-pub

```text
--packaging locmaf
--clear-key <KID:KEY>
```

- `--packaging locmaf` を追加する
- `--packaging locmaf` はカメラ / 疑似キャプチャ / `--input-mp4` / `--input-mp4-reencode` の入力で使える
- `--packaging locmaf` は `--input-cmaf` / `--input-cmaf-audio` と併用できない (これらの入力は既に LOCMAF である)
- `--clear-key` は `--packaging locmaf` と併用したときだけ有効にする
- `--clear-key` と `--drm-system` / `--drm-cert-url` は併用できない
- `--clear-key` と `--drm-la-url` は併用できる
- 入力の映像コーデックが H.264 / H.265 以外の場合、`--clear-key` を指定するとエラー
- 入力の音声コーデックが Opus / AAC 以外の場合、`--clear-key` を指定するとエラー
- `--packaging locmaf` で `--clear-key` を指定しない場合は、従来どおり平文の LOCMAF を配信する

使用例 (macOS で映像も暗号化する場合):

```bash
cargo run -p moq-pub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --fake-capture-device --packaging locmaf --video-codec h264 \
  --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff
```

使用例 (音声だけを暗号化する場合):

```bash
cargo run -p moq-pub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --fake-capture-device --packaging locmaf --no-video \
  --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff
```

### moq-sub

```text
--clear-key <KID:KEY>
```

- 繰り返し指定できる
- 同じ KID を重複して指定した場合はエラー
- 鍵が一致しない保護 track は、従来どおり録画だけを行う
- `cbcs` の track は復号しない
- cmaf packaging の保護 track は今回の対象外とする

使用例:

```bash
cargo run -p moq-sub -- \
  --url moqt://127.0.0.1:4443 --namespace moq-example \
  --clear-key 01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff
```

### エラーとログ

- `--clear-key` の値は、パースエラーのメッセージにもログにも出さない
- KID はログに出してよい
- 鍵は `Debug` でも伏せる
- 鍵が argv に残ることを help と README に書く

## 実装計画

### フェーズ 1: moq-cenc

- `crates/moq-cenc` を workspace に追加する
- ClearKey のパースと検証を実装する
- AES-128-CTR の暗号化と復号を実装する
- H.264 / H.265 の NAL 走査と subsample map の組み立てを実装する
- AV1 の OBU とタイル境界、VP9 の superframe と uncompressed header の走査と subsample map の組み立てを実装する
- 平文の sample entry から `encv` / `enca` への変換を実装する
- ClearKey の `pssh` と `tenc` の組み立てを実装する
- 既知のテストベクタと往復テストを追加する

### フェーズ 2: ライブ LOCMAF publisher

- `crates/moq-pub/src/locmaf_packaging.rs` を追加する
- エンコーダ出力から `LocmafChunk` を作る
- 既存の `send_locmaf_input` / `send_locmaf_audio_input` に接続する
- 保護された init segment を組み立てる
- カタログを `locmaf` packaging で確定する
- `--packaging locmaf` を追加する

### フェーズ 3: 暗号化の配線

- `--clear-key` を追加し、検証を実装する
- 映像と音声のサンプルを暗号化する
- `LocmafCenc` を組み立てる
- カタログの `contentProtections` と `contentProtectionRefIDs` を組み立てる

### フェーズ 4: moq-sub

- `--clear-key` を追加する
- `Encv` から `avcC` / `hvcC` を取り出す
- 鍵と scheme を照合し、復号の可否を決める
- デコード直前にサンプルを復号する
- 録画には暗号化されたデータを渡す
- 復号失敗時のフォールバックを実装する

### フェーズ 5: テストとドキュメント

- e2e テストを追加する
- `moq-pub` / `moq-sub` の README を更新する
- `docs/msf.md` の「暗号化と復号は範囲外」という記述を更新する

### フェーズ 6: 将来

- `cbcs` の暗号化と復号
- 音声 Group を映像の GOP に揃える
- cmaf packaging の暗号化と復号
- ライセンスサーバーと EME
- LOC から CMAF を作るゲートウェイ
- 正確なスライスヘッダ解析による clear 範囲の最適化

## テスト

### 既知のテストベクタ

- AES-128-CTR は NIST SP 800-38A の F.5.1 を使う
- 8 バイト IV の展開と、64 bit big-endian カウンタの増加を検証する
- subsample をまたぐ CTR の連続性を、独立した連結処理と比較する

### 単体テスト

- ClearKey のパース (hex、UUID、長さ違い、コロンなし、複数コロン)
- エラーとログに鍵が出ないこと
- full-sample の暗号化と復号の往復
- subsample の暗号化と復号の往復
- H.264 / H.265 の NAL 走査と subsample map
- AV1 のタイル境界と subsample map
- VP9 の superframe と uncompressed header の走査と subsample map
- sample entry の保護と、`sinf` / `tenc` / `pssh` の内容
- ライブのエンコード済みサンプルから `LocmafChunk` を作れること
- `LocmafChunk` から `senc` / `saiz` / `saio` が生成されること
- `--packaging locmaf` のカタログが正しいこと
- 保護された track を鍵ありで再生し、鍵なしでは再生しないこと

### E2E

- `--fake-capture-device --packaging locmaf --video-codec h264` で
  H.264 と Opus を配信する
- `moq-sub --clear-key` で受信し、映像と音声のフレームがデコードされることを確かめる
- 録画した MP4 が CENC の `tenc` と `pssh` を持つことを確かめる
- 映像のデコードは macOS だけで実行する
- 音声は Opus を使い、対応プラットフォームで実行する

既存の保護トラックのテストは、鍵を渡さない場合の「録画だけ」の挙動を引き続き検証する。
鍵を渡した場合のテストを新しく追加する。

## 制約と未解決事項

- 映像のエンコードと再生は macOS に限られる。H.264 / H.265 のエンコーダとデコーダが macOS の Video Toolbox に依存しているためである
- 音声は Opus / AAC を full-sample で暗号化する。AAC の再生も macOS に限られる
- 映像の H.264 / H.265 の clear 範囲は、長さプレフィックスに続く NAL の先頭 32 バイト固定である。スライスヘッダの終端を厳密に求める最適化は未実装である。AV1 と VP9 はそれぞれのバインディングの規則どおりに clear 範囲を求める
- VP8 の暗号化と復号は未対応である。VP9 binding が VP8 の clear 範囲を定めておらず、参照実装も subsample 暗号化を行っていないためである
- `cbcs` は未対応である
- 音声は最初は 1 フレーム = 1 Group とする。delta header の圧縮効果は得られない
- cmaf packaging の保護トラックは未対応である
- ブラウザの EME での再生は未検証である。init segment の sample entry の子 box 順、pssh の扱い、`laURL` の使い方を実機で確認する必要がある
- ライセンスサーバーからの鍵取得は未対応である。今回は CLI で鍵を渡す
- LOC から CMAF を作るゲートウェイは未実装である
- `--input-cmaf` / `--input-cmaf-audio` の入力を暗号化する経路は今回の対象外である
- ライブ LOCMAF は `prft` を付けない。壁時計との対応は取らず、LOCMAF のメディア時刻だけを使う
- 入力に `sgpd` / `sbgp` / `subs` がある場合の暗号化は対象外とする
- `saiz` の補助情報が 255 バイトを超える subsample 数はエラーにする
- init segment の `encv` / `enca` の子 box 順は、`shiguredo_mp4` の muxer / demuxer で往復できることを確認済みだが、ブラウザでの相互運用は未確認である

## 参考資料

- [draft-ietf-moq-cmsf-01](https://datatracker.ietf.org/doc/html/draft-ietf-moq-cmsf-01)
- [LOCMAF](https://locmaf.dev/)
- [draft-einarsson-moq-locmaf-02](https://datatracker.ietf.org/doc/html/draft-einarsson-moq-locmaf-02)
- [W3C Encrypted Media Extensions](https://www.w3.org/TR/encrypted-media/)
- [Chrome 69 の EME と暗号化方式の解説](https://developer.chrome.com/blog/media-updates-in-chrome-69)
- [ISO/IEC 23001-7:2023](https://www.iso.org/standard/84637.html)
- [Shaka Packager の raw key encryption](https://shaka-project.github.io/shaka-packager/html/tutorials/raw_key.html)
- [dash.js の ClearKey サンプル](https://reference.dashif.org/dash.js/nightly/samples/drm/clearkey.html)
- [AV1-in-ISOBMFF の Common Encryption](https://aomediacodec.github.io/av1-isobmff/#subsample-encryption)
- [VP Codec ISO Media File Format Binding](https://www.webmproject.org/vp9/mp4/)
- [Shaka Packager の CENC v2/3 の議論](https://github.com/shaka-project/shaka-packager/issues/40)
- [oxideav-mp4 の cenc_cipher (仕様の引用付き実装)](https://docs.rs/oxideav-mp4/latest/oxideav_mp4/cenc_cipher/)
