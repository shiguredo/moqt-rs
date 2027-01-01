# refs/ 実装適合性の監査

- 調査日: 2027-01-01
- 基準: `develop` の `91f81a7`
- 対象: `refs/` 配下の全ファイルと、このリポジトリの実装 (`src/`、`crates/`、`tests/`、`pbt/`、`fuzz/`)
- 既知差分の確認先: `docs/missing-features.md`、`docs/moqt.md`、`docs/msf.md`、`docs/loc.md`、`docs/c4m.md`、`docs/drm.md`、`docs/happy-eyeballs.md`、`docs/multipath.md`、`docs/tokio-moq-transport-notes.md`、`issues/` の open issue (0501〜0524)

## 1. refs/ の棚卸し

### 1.1 直接実装または引用している仕様

- MOQT: `refs/moq/draft-ietf-moq-transport-23.txt`
- LOC: `refs/moq/draft-ietf-moq-loc-05.txt`、`refs/rfc6464.txt`、`refs/rfc9626.txt`、`refs/webcodecs/webcodecs-codec-registry-20260212.txt`
- MSF: `refs/moq/draft-ietf-moq-msf-02.txt`、`refs/moq/draft-jennings-moq-log-04.txt`、`refs/moq/draft-jennings-moq-metrics-03.txt`、`refs/rfc1952.txt`、`refs/rfc3986.txt`、`refs/rfc5646.txt`、`refs/rfc5905.txt`、`refs/rfc8259.txt`
- CMSF / LOCMAF: `refs/moq/draft-ietf-moq-cmsf-02.txt`、`refs/moq/draft-einarsson-moq-locmaf-02.txt`、`refs/rfc6381.txt`、`refs/rfc7798.txt`、`refs/rfc7845.txt`
- C4M: `refs/moq/draft-ietf-moq-c4m-02.txt`、`refs/moq/draft-nandakumar-moq-generic-dpop-proof-00.txt`、`refs/cbor/` の RFC 4648 / 7515 / 7517 / 7638 / 8032 / 8392 / 8747 / 8949 / 9052 / 9053 / 9449 / 9596 / 9679
- Transport: `refs/quic/rfc9000.txt`、`rfc9001`、`rfc9002`、`rfc9221`、`draft-ietf-quic-qmux-02`、`draft-ietf-quic-reliable-stream-reset-11`、
  `draft-ietf-quic-qlog-main-schema-16`、`refs/webtrans/draft-ietf-webtrans-http2-16`、`draft-ietf-webtrans-http3-17`、`refs/h3/rfc9114`、`rfc9204`、
  `refs/happy/draft-ietf-happy-happyeyeballs-v3-06`、`refs/moq/draft-nandakumar-moq-qmux-moqt-00`

### 1.2 依存ライブラリの根拠資料

QUIC / HTTP/2 / HTTP/3 / WebTransport / QMux の低レイヤは tobi-quic、http3-rs、http2-rs、qmux-rs に委譲している。
`refs/quic/rfc8999`、`rfc9287`、`rfc9308`、`rfc9312`、`rfc9368`、`rfc9369`、`draft-ietf-quic-ack-frequency-14`、
`draft-ietf-quic-extended-key-update-03`、`draft-ietf-quic-load-balancers-22`、`draft-ietf-quic-multipath-21`、
`draft-ietf-quic-receive-ts-04`、`refs/h3/draft-ietf-quic-qlog-h3-events-16`、`refs/quic/draft-ietf-quic-qlog-quic-events-16`、
`refs/webtrans/draft-ietf-webtrans-overview-14` は、このリポジトリのコードや docs からは直接参照されていない。

`refs/quic/draft-ietf-quic-multipath-21` について、`docs/multipath.md` と `crates/tokio-moq/src/multipath.rs` は RFC 10069 を参照しているが、`refs/quic/` には RFC 10069 が無く、draft-21 も参照されていない。節番号は draft-21 と一致しているため、RFC 表記にするなら一次資料の追加が必要である。

### 1.3 このリポジトリから参照されていない refs

- MOQ の実験・将来仕様: `draft-altanai-moq-relay-geocode-02`、`draft-duke-moq-subscribe-rewind-02`、`draft-englishm-moq-cdn-provisioning-00`、
  `draft-englishm-moq-relay-dos-02`、`draft-frindell-moq-moqpack-00`、`draft-ietf-moq-privacy-pass-auth-04`、`draft-jiang-moq-multimodal-feedback-00`、
  `draft-liu-moq-feedback-03`、`draft-liu-moq-live-agent-interaction-02`、`draft-nandakumar-moq-lb-00`、`draft-pardue-moq-qlog-moq-events-08`
- QUIC の拡張・派生仕様: `draft-ietf-quic-ack-frequency-14`、`draft-ietf-quic-extended-key-update-03`、`draft-ietf-quic-load-balancers-22`、`draft-ietf-quic-multipath-21`、`draft-ietf-quic-receive-ts-04`、`draft-ietf-quic-qlog-quic-events-16`、`rfc8999`、`rfc9287`、`rfc9308`、`rfc9312`、`rfc9368`、`rfc9369`
- qlog: `refs/h3/draft-ietf-quic-qlog-h3-events-16`、`refs/quic/draft-ietf-quic-qlog-quic-events-16`。`draft-ietf-quic-qlog-main-schema-16` だけは `crates/tokio-moq/src/quic/qlog.rs` から参照されている
- WebTransport の概要文書: `refs/webtrans/draft-ietf-webtrans-overview-14` (Transport 監査では WebTransport の最大 datagram size と exporter の根拠として参照した)

これらは README が対応をうたっている仕様の範囲外、または依存クレートが扱う低レイヤの参考資料である。実装対象にするかどうかは別途判断が必要である。

## 2. 新規の差分

### 2.1 MOQT transport draft-23

#### MUST 未達 (条件付き・要判断)

- **未公開トラックへの FETCH を `INVALID_RANGE` で自動拒否しない**
  - 仕様: `draft-ietf-moq-transport-23` §3.2 "If no Objects have been published for the track or Start Location is greater than the Largest Object ... the publisher MUST return FETCH_ERROR with error code INVALID_RANGE."
  - 実装: `src/session/fetch.rs:918-937` は publisher 役 subscription がある場合にのみ未公開トラックを `REQUEST_ERROR(INVALID_RANGE)` にする。publisher 役 subscription が無いトラックは `Fetch` を Pending で登録する
  - 補足: Session は `published_track_largest` で publish 履歴を追跡しており、未公開と判定できるケースがある。アプリが `send_request_error` を返せば MUST は満たせるが、ライブラリ側の自動拒否は非対称である

#### SHOULD 未達

- **`TRACK_STATUS_OK` の `INCLUDE_PROPERTIES=0` で `MSF_COMPRESSION` を残さない**
  - 仕様: `draft-ietf-moq-transport-23` §9.12、§9.19.22、`draft-ietf-moq-msf-02` §12.1.1
  - 実装: `src/session/track_status.rs:313` は `TrackProperties::new()` で全空化する。`SUBSCRIBE_OK` (`src/session/subscription/send.rs:811-813`)、`PUBLISH` (`send.rs:617-620`)、`FETCH_OK` (`src/session/fetch.rs:562-564`) は `retain_msf_compression` で `MSF_COMPRESSION` と `IMMUTABLE_PROPERTIES` を残す
  - 影響: 圧縮 track に `INCLUDE_PROPERTIES=0` の `TRACK_STATUS` を送ると、`TRACK_STATUS_OK` だけが `SUBSCRIBE_OK` と異なる空 Track Properties になる

#### ドキュメント齟齬

- `docs/moqt.md:53-57` は Malformed Track の検出が条件 6〜10 のみと読めるが、実装は条件 1〜5 も検出する (`src/session/data.rs:1569`、`1821-1853`、`4470`、`4550`、`3864-3920`)
- `src/message_parameter.rs:893-897` の `subscribe_tracks_id()` doc は「本ライブラリは SUBSCRIBE_TRACKS を実装しない」と書くが、`src/session/namespace.rs:1646` 以降と `src/session/subscription/recv.rs:575` 以降で SUBSCRIBE_TRACKS の相関・prefix 一致・重複 PUBLISH などを検証している
- `src/session/types.rs:2387-2391` の `PendingUpdateGroup` doc は namespace 系 request を受理しないと書くが、実際は `pending_prefix_updates` で直列化している
- `src/message.rs:102-105` のコメントは `SUBSCRIBE_NAMESPACE_OK` / `SUBSCRIBE_TRACKS_OK` / `PUBLISH_NAMESPACE_OK` を未実装と書くが、これらは `REQUEST_OK` (`0x07`) の別名として実装済みである (`src/message.rs:385-397`、`src/session/namespace.rs:901` 以降)

### 2.2 MSF draft-02 と Log / Metrics

#### MUST 違反

- **SAP Type timeline の Object Property `MSF_COMPRESSION` を購読側が確認しない**
  - 仕様: `draft-ietf-moq-msf-02` §12.1.2 "Subscribers MUST check for this property on each received object before processing its payload."
  - 実装: `crates/moq-sub/src/pipeline/stream.rs:973` の `handle_subgroup_sap_timeline_stream` は `object.properties_bytes` を読まない。
    `crates/moq-sub/src/pipeline/track.rs:342` の `SapTimelineState::apply_object` は Track Property 由来の `self.compression` だけを使う。
    圧縮の設定箇所も Track Property のみ (`crates/moq-sub/src/pipeline/runtime.rs:2253`、`events.rs:1415`、`events.rs:2327`)
  - 影響: Object Property で圧縮された timeline Object を非圧縮 JSON として解析して失敗し、警告のうえ record を捨てる。Track と Object の併用 (§12.1 の MUST NOT) も未検出。`Session::msf_compression_for_object` (`src/session/types.rs:2633`) は未使用
- **`MsfCatalogDocument::encode` / `decode` が catalog の `%` 規約を検証しない**
  - 仕様: `draft-ietf-moq-msf-02` §5.4.1 "The percent character (%) MUST NOT appear in catalog field values except as part of a variable reference. Literal percent characters are not permitted."
  - 実装: `src/msf.rs:3740` の `decode` は `decode_json` へ直行し、`encode` (`src/msf.rs:3715`) も形式検証のみである。検証は `resolve_catalog_variables` (`src/msf.rs:8168`) 経由に限られる。`src/msf.rs:8042` のコメントも decode 層は `%` を検証しないと明記している
  - 影響: 公開 API の `encode` はリテラル `%` を含む catalog を生成でき、`decode` 単体も受理する。moq-sub の受信経路は `decode_with_variables` 経由なので検証される。`catalog_builder` は `authInfo` に正当な `%cat%` を出すため、変数参照は許可する必要がある
- **Media Timeline template の不変性を catalog 更新で検証しない**
  - 仕様: `draft-ietf-moq-msf-02` §7.4.2 "Publishers MUST NOT change the template values for a track after the first Object has been published."
  - 実装: `src/msf.rs:7354` の `decode_template` は形式のみ検証する。`MsfCatalogTracker` (`src/msf.rs:2749`) は isComplete と isLive の履歴だけを持ち、`observe` (`src/msf.rs:2810`) と `apply_delta` (`src/msf.rs:3098`) に template 比較が無い
  - 影響: Full catalog の置き換えや delta の `update` で既存 track の template を変更しても受理される

#### MUST 未達 (要解釈確認)

- **Event Timeline の `depends` を `MediaPtsMs` index のときだけ要求する**
  - 仕様: `draft-ietf-moq-msf-02` §8.3 "If an Event Timeline track has an index reference which refers to one or more Media Timeline tracks, then those Media Timeline tracks MUST be listed in a 'depends' Section 5.2.15 field"
  - 実装: `src/msf.rs:5248` の `validate_event_timeline_depends` は `uses_media_pts` が偽なら即 `Ok` を返す。`T` (wallclock) / `L` (Location) index の event timeline が media timeline を参照していても depends 未記載を受理する
  - 補足: 「index reference」に T / L も含むなら MUST 未達である。実装と `docs/msf.md:78` は M のみ必須と解釈している

#### SHOULD 未達

- **track 種別に合わない任意フィールドの SHOULD NOT を検証しない**
  - 仕様: §5.2.21 framerate、§5.2.25 maxGopDuration、§5.2.27 / §5.2.28 width / height、§5.2.31 / §5.2.32 displayWidth / displayHeight
  - 実装: `src/msf.rs:5403` の `validate_full_track` と `src/msf.rs:4564` の `validate_media_track_fields` は、audio track に framerate / maxGopDuration / width / displayWidth があっても拒否しない。CMSF 系だけ `CmsfFieldScope` (`src/msf.rs:4821`) で SHOULD NOT を適用している
- **Event Timeline の index 種の統一 (SHOULD) を検証しない**
  - 仕様: §8.2 "Event timelines SHOULD use the same index reference type for each record."
  - 実装: `src/msf.rs:4024` の `MsfEventTimeline::decode` / `src/msf.rs:7759` の `decode_event_entry` は各 record で T / L / M が 1 つであることだけを検証し、record 間の統一を見ない
- **§5.2.4.1 の「意味のないフィールドを含めない SHOULD NOT」の適用が CMSF に偏る**
  - 仕様: §5.2.4.1 "Fields with no meaning for a given pair SHOULD NOT be included"
  - 実装: CMSF 系のみ packaging に応じて捨てる。timeline / log / metrics などの track に media 用フィールドがあっても受理する

#### MAY 未実装

- **catalog 参照 (`packaging: "catalog"`) を購読側がたどらない・循環検出 API が無い**
  - 仕様: §5、§5.6.16、§13.7 "Subscribers MUST detect reference cycles and SHOULD bound the depth of catalog references they will follow."
  - 実装: `src/msf.rs:516` の `MsfPackaging::Catalog` は decode / encode できるが、`src/msf/selection.rs:147` の `is_supported_media_packaging` は catalog を購読候補にせず、moq-sub は参照先 catalog を購読しない。参照解決・循環検出・深さ上限のコードは無い

#### 軽微な MUST / URI 検証

- **`?` だけの空 query を受理する**
  - 仕様: `draft-ietf-moq-msf-02` §11.1 "If the query is absent, the ? separator MUST be omitted."
  - 実装: `src/msf/uri.rs:355` の `split_moqt_uri` は `?` があれば `query=Some("")` を作り、`src/setup_uri.rs:276` の `validate_query` は空文字列を受理する。`moqt_uri::parse_url` も `src/setup_uri.rs:286` 経由で同様
  - 影響: `moqt://host/path?#msf:...` が受理される

#### ドキュメント齟齬

- `docs/missing-features.md:139` の「`is_live` は example から参照されていない (grep で 0 件)」と行番号 `2150-2175` が古い。
  `is_live` は `crates/moq-sub/src/pipeline/events.rs:203`、`crates/moq-pub/src/pipeline/catalog.rs:182`、`crates/moq-pub/src/pipeline/events.rs:1314` で参照されている。
  `crates/moq-sub/src/pipeline.rs` は 524 行で 2150 行は存在しない
- `docs/missing-features.md:148` の `crates/moq-sub/src/catalog.rs` は存在しない。実際は `crates/moq-sub/src/pipeline/catalog.rs`
- `docs/msf.md:25` の isLive の節番号 `§5.2.7` は誤り。正しくは §5.2.8 (同ファイル `:67` では正しい)
- `docs/missing-features.md:54` の Log / Metrics 残作業の記述が不足している。publishTracks への配置と role の MUST ペア検証だけでなく、
  MOQLOG-04 §5.2 の End of Group Object Status / 単一 Subgroup 0 / Datagram 禁止、§5.4 の Track Properties、
  MOQMETRICS-03 §5.3 の catalog group 先行 / §5.4 の Prior Object ID Gap / End of Group も未実装である。`docs/msf.md:574` と記述範囲が食い違う

### 2.3 CMSF draft-02 と LOCMAF draft-02

#### MUST 違反 / MUST 未達

- **CMSF §5.2.1.3「All tracks of a switching set MUST use the same scheme.」を catalog 検証が行わない**
  - 実装: `src/msf.rs:7181-7238` の `validate_content_protections` は entry 単体の scheme 値域だけを検査し、
    `src/msf.rs:5061-5085` の `validate_alt_group_stream_mapping` は streamMapping だけを altGroup 横断で検査する。
    `validate_after_delta` (`src/msf.rs:3433-3471`) と `validate_full_catalog_for_encode` (`src/msf.rs:5752-5799`) に scheme 一致検査が無い。
    moq-sub も `crates/moq-sub/src/pipeline/catalog.rs:1466-1536` で track ごとに自身の `schm.scheme_type` と比較するだけである
- **CMSF §3.3「moof は mfhd と、track_ID が一致する traf を持たなければならない」の受信検証が traf 0 個を見逃す**
  - 実装: `crates/moq-sub/src/locmaf.rs:1712-1728` の `check_segment_track_ids` は `moof.traf_boxes` を走査するだけで、0 個でも通す。`parse_cmaf_object_bytes` (`crates/moq-sub/src/locmaf.rs:1372-1479`) は moof + mdat の組が 1 つ以上あれば `Segments` を返す。Group 先頭以外の Object は警告なしに受理される

#### SHOULD 未達

- **CMSF §3.8.3「independent timeline はアクセス可能な全 Object の record を含む SHOULD」を moq-pub が満たさない**
  - 実装: `crates/moq-pub/src/pipeline/sap_timeline.rs:51-60` は Object ID 0 の independent timeline でも `let records = [record];` の 1 件しか載せない。moq-sub は independent を状態の置き換えとして扱う (`src/msf.rs:4289-4295`) ため、Group ごとに過去 record が失われる
- **CMSF §5.2.1.4.5 の PSSH SHOULD をライブラリが検証しない**
  - 実装: `src/msf.rs:7181-7238` は `pssh` の Base64 検証と FairPlay の `certURL` 必須だけを行う。Widevine / PlayReady の `pssh` 不在を検査しない。moq-pub は Widevine の `pssh` を必須にしている (`crates/moq-pub/src/drm.rs:272-284`) が PlayReady は CLI 非対応である

#### MAY 未実装 / example の制約

- **LOCMAF §14 の event-only track を moq-pub / moq-sub が扱えない**
  - 実装: ライブラリ (`src/locmaf/object.rs:304-307`、`src/locmaf/group.rs:200-210`、`src/locmaf/reconstruct.rs:444-447`) は n == 0 を実装済みである。
    一方 moq-pub の `--input-cmaf` は sample 0 個の chunk をエラーにし (`crates/moq-pub/src/cmaf.rs:602-604`)、
    moq-sub の LOCMAF 受信経路は genBox の emsg を解析しない (`crates/moq-sub/src/locmaf.rs:1200-1249`)

#### ドキュメント齟齬

- **LOCMAF §7.1 の「header の後の genBox は malformed」と `docs/msf.md` の記述が矛盾する**
  - 仕様: `draft-einarsson-moq-locmaf-02` §7.1 "Exactly one header element MUST appear in a moof-carrying LOCMAF Object ... A genBox that follows the header is malformed."
  - 実装 / docs: `docs/msf.md:471` は「header の後に genBox が続く Object は受理され、その genBox は mdat payload の一部になる」と逆の記述である。`src/locmaf/object.rs:101-123` は header で要素ループを終了し残りを mdat とするため、仕様どおり拒否できない
- **MSF §6.3.2 の switch point 式の引用が仕様と異なり、実装も G0 を引く (要確認)**
  - 仕様: `draft-ietf-moq-msf-02` §6.3.2 は `(G * S + N) / T` が整数になるとき有効とし、G0 を引く記述は無い
  - 実装 / docs: `src/msf/variant.rs:11-12`、`src/msf/variant.rs:305-317`、`docs/msf.md:82` は `(G - G0) * S + N` を使う。§4.3 が共有開始 Group ID を許すため、仕様の式が G0 = 0 を暗黙前提にしている可能性が高いが、引用と実装の整合を確認する必要がある

### 2.4 LOC draft-05

#### 実装の不整合 (要確認)

- **`TIMESCALE=0` で `timestamp_us` と `timestamp_kind` の解釈が一致しない**
  - 仕様: `draft-ietf-moq-loc-05` §2.3.1.1 は Timescale が無い場合に Unix epoch からのマイクロ秒として解釈すると定める。TIMESCALE = 0 の扱いは明記されていない
  - 実装: `src/loc.rs:796-805` の `timestamp_us` は timescale 0 をマイクロ秒 (壁時計) として扱う。`src/loc.rs:815-821` の `timestamp_kind` は timescale 0 を `MediaTime` として扱う。`src/loc.rs:1468-1487` のテストもこの不整合を固定している
  - 影響: `crates/moq-sub/src/pipeline/delivery.rs:271` と `:372` で同じ Object から `timestamp_kind = MediaTime`、`pts_us = timestamp` (壁時計扱いの値) が作られ、再生側が壁時計をメディア時刻として扱う可能性がある

#### SHOULD 未達

- **`OpusHead::parse` が version 2〜15 を拒否する**
  - 仕様: `refs/rfc7845.txt` §5.1 "an implementation of this specification SHOULD accept any stream with a version number of '15' or less"
  - 実装: `src/loc/audio_config.rs:59-60` は `bytes[8] != 1` で拒否する。コードコメントも「本実装は version 1 だけを受理する (厳格化)」と明記している
  - 影響: version 2〜15 の OpusHead は `crates/moq-sub/src/pipeline/delivery.rs:325` で警告になり、録画経路 (`crates/moq-sub/src/mp4.rs:268-271`) では `AudioConfigState::Invalid` になる
- **LOC の不変プロパティを `IMMUTABLE_PROPERTIES` に置いていない**
  - 仕様: `draft-ietf-moq-loc-05` §3.1.2 "LOC Properties that should be immutable but visible to relays SHOULD be encoded as Immutable Properties"
  - 実装: `src/loc.rs:823-899` の `LocProperties::video_object` / `audio_object` は `VIDEO_CONFIG` / `AUDIO_CONFIG` などを最上位の Object Properties に置く。`crates/moq-pub` もこの builder を使う

#### 設計上の制約

- `NalUnitFormat::start_code(3)` は 3 バイト start code を無条件に許可する。仕様 §2.1.4 は「length prefix と Video Config を全く使わない track でのみ 3 バイト start code を使える MAY」と定める。track 文脈を持たない API のため呼び出し側の責任になる
- `CODEC_STRING` (0x11) は UTF-8 だけを検証し、WebCodecs Codec Registry の登録値との一致は検証しない。仕様は「WebCodecs Codec Registry で定義される codec 文字列」と定めるが、受信側の拒否を MUST とはしていない

### 2.5 C4M draft-02 と CBOR / COSE

#### MUST 違反

- **COSE ヘッダの `typ` / `content type` の値型を検証していない**
  - 仕様: `refs/cbor/rfc9596.txt` §2、`refs/cbor/rfc9052.txt` §3.1 Table 3、`refs/cbor/rfc8392.txt` §7.2 手順 4
  - 実装: `src/c4m/cose.rs:443-448` の `HEADER_TYPE`、`src/c4m/cose.rs:458` の `HEADER_CONTENT_TYPE` は `entry.clone()` をそのまま保持し、
    `Header::encode` (`src/c4m/cose.rs:479-484`) も型を検査しない。`typ = 1`、`typ = []`、`content type = true` を受理する。
    `CwtDpopProofCodec::decode` (`src/c4m/dpop.rs:1923-1927`) は proof 経路だけ型を検証している
- **タグ付き COSE_Sign1 / COSE_Mac0 で `alg` が無いメッセージを受理する (既知・未解決)**
  - 仕様: `refs/cbor/rfc9052.txt` §3.1
  - 実装: `src/c4m/cose.rs:637-655` のタグ付き分岐は `header.algorithm` が `None` でも受理する。`CoseMessage::encode` (`src/c4m/cose.rs:787-791`) も欠落を許す。高レベル API は `MissingAlgorithm` にするためトークン / proof の受理判定では拒否される
  - 関係: closed 0347 が「decode のタグ付き alg 欠落受理は既存挙動、変更しない」と明記している。docs/c4m.md は protected 必須と記載している
- **`CwtDpopProofCodec::new` が予約 claim key 0 を受理する**
  - 仕様: `refs/cbor/rfc8392.txt` §9.1.2、C4M draft-02 付録 A.6
  - 実装: `src/c4m/dpop.rs:1774-1783` は `(1..=8)` のみ拒否し、0 を許可する。CAT の登録キー (308〜323) や `-65537` / `-65538` も許可する。`CatClaims::decode` と `CwtDpopProofCodec::decode_claims` も claim key 0 を raw claim として受理する
- **`cnf` の単一 PoP 鍵要件を検証していない**
  - 仕様: `refs/cbor/rfc8747.txt` §3.1
  - 実装: `src/c4m/cat.rs:220-255` の `Confirmation::decode` は複数 method を受理する。`src/c4m/dpop.rs:1519-1548` の `verify_key_binding` は `ckt` / `jkt` だけを照合し、`raw` の `COSE_Key` (1) などは無視する。`decode_kccs_confirmation_key` (`src/c4m/dpop.rs:2192-2209`) も最初の `COSE_Key` だけを採用する

#### SHOULD 未達

- **`cti` をテキスト文字列でも受理する**
  - 仕様: `refs/cbor/rfc8392.txt` §3.1.7 と Table 1 (byte string)
  - 実装: `src/c4m/cat.rs:576-583` は `ByteString` と `TextString` の両方を受理する。コメント (`src/c4m/cat.rs:579`) は「付録 A.2 / A.3 のベクタはテキスト文字列を使う」と書くが、draft-02 の A.2 / A.3 の payload は bstr である。`src/c4m/dpop.rs:2049-2055` の proof 側は bstr のみ受理する
- **`actx` の閉じた CDDL map に未知メンバーを許容する**
  - 仕様: C4M §4.2 の `moqt-actx` は閉じた map
  - 実装: `src/c4m/dpop.rs:2088-2155` の `decode_cwt_authorization_context` は未知の int / 非 int キーを `raw` に保持し、`verify_request` (`src/c4m/dpop.rs:1142-1196`) は `raw` を検査しない。`src/c4m/dpop.rs:2183` は encode 時にも `raw` を出力する
- **`CatToken::decode_moqt_auth_token` が CBOR 以外の表現を受理する**
  - 仕様: C4M §8.2.1 は Auth Token Type 0x01 の Token Payload を CBOR エンコードされた CWT と定める
  - 実装: `src/c4m/cat.rs:1391-1396` の `decode_moqt_auth_token` は `decode` (`src/c4m/cat.rs:1296-1318`) に委譲し、compact 形式や Base64 テキストも受理する
- **PBT の予約 claim label モデルが実装の拒否集合を網羅していない**
  - 実装: `pbt/tests/prop_c4m/dpop.rs:1586-1603` は `LABELS = &[6, 7, 100, 101, -65539]` を使い、モデルも 6 と 7 だけを予約として扱う。実装の `1..=8` 拒否と一致しない 1〜5、8、0 は生成されない

#### MAY 未実装

- draft-nandakumar の CWT 形式 DPoP proof (`COSE_Key` label 4、文字列 action) は未対応である。C4M draft-02 の `kccs` (label 14) と整数 action のみを扱う (`src/c4m/dpop.rs:1915-1954`)。旧 JWT 形式の互換 API だけが draft-nandakumar を参照している

#### 既知・未解決

- `SUBSCRIBE_NAMESPACE` / `SUBSCRIBE_TRACKS` に AUTHORIZATION_TOKEN を付けない (`draft-ietf-moq-msf-02` §11.5.3)。
  `crates/tokio-moq/src/moqt_client.rs:2685-2700` の `subscribe_namespace` と `:2707-2722` の `subscribe_tracks` は `with_auth_parameters` を通らない。
  moq-sub も `MessageParameters::new()` を渡す (`crates/moq-sub/src/pipeline/runtime.rs:2489-2495`、`events.rs:2399-2402`)。closed 0540 / 0432 で範囲外と明記されている

#### ドキュメント齟齬

- `docs/c4m.md:732` の「クエリパラメータの重複は最後の値を使います」は古い。実装は重複した `tns` / `tn` のすべての値が一致することを要求する (`src/c4m/dpop.rs:221-267`、`:347-363`)。closed 0377 で修正済みだが docs が未更新である
- `docs/c4m.md:271` は `nbf` の tolerance に触れていない。実装は `reference_time_seconds + clock_tolerance_seconds < not_before` で判定する (`src/c4m/cat.rs:792-796`)
- `docs/missing-features.md:61` の C4M PBT / fuzz の記述は古い。`fuzz/fuzz_targets/fuzz_c4m_cat_validate.rs` が存在し、closed 0356 で PBT モデルの独立化と `CatClaims::validate` の fuzz 追加が完了している
- `docs/moqt.md:378` は同一 origin のトークン引き継ぎを `draft-ietf-moq-msf-02` §11.5.4 と引用するが、§11.5.4 は Authorization Failures であり同一 origin の記述は無い。実装側の設計である (`crates/tokio-moq/src/lib.rs:592-597`)
- `docs/missing-features.md:451-452` は「`--subscribe-tracks` モードとそのフォールバック経路は ... 既存の URL `cat_tokens` の挙動を維持する」と書くが、SUBSCRIBE_TRACKS 自体には URL の `cat_tokens` が付かない
- `src/c4m/cat.rs:579` の「付録 A.2 / A.3 のベクタはテキスト文字列を使う」は誤り (bstr)。`pbt/tests/prop_c4m/common.rs:7` は match 規則を draft-01 §2.1 と引用している (draft-02 を参照すべき)

### 2.6 QUIC / WebTransport / QMux / Happy Eyeballs

#### MUST 違反 / MUST 未達

- **WebTransport over HTTP/3: サーバー開始 bidi stream の不正 signal を drop している**
  - 仕様: `refs/h3/rfc9114.txt` §6.1 "Clients MUST treat receipt of a server-initiated bidirectional stream as a connection error of type H3_STREAM_CREATION_ERROR unless such an extension has been negotiated."、`refs/webtrans/draft-ietf-webtrans-http3-17.txt` §4.3 の signal 値 `0x41`
  - 実装: `crates/tokio-moq/src/webtransport_h3.rs:3062-3080` で `InvalidFormat` を `RouteInput::InvalidFormat` にし、`:2825-2839` の `decide_route` が `RouteAction::Discard` を返し、`:3126-3131` で接続を閉じずに drop する
- **WebTransport over HTTP/3: STOP_SENDING 応答と drop 時の自動 reset が RESET_STREAM_AT を使わない**
  - 仕様: `refs/webtrans/draft-ietf-webtrans-http3-17.txt` §4.4 "WebTransport implementations MUST use the RESET_STREAM_AT frame ... when resetting a WebTransport data stream"
  - 実装: 明示的な `WtSendStream::reset` (`crates/tokio-moq/src/webtransport_h3.rs:2497-2533`) は `reset_stream_at` を使うが、ストリーム作成時 (`:1979-1994`、`:2069-2087`) に tobi-quic の `set_reliable_reset_prefix` を呼んでいない。tobi-quic の STOP_SENDING 応答と未終端ストリームの drop は `RESET_STREAM` になる
- **WebTransport over HTTP/3 / HTTP/2: バッファする stream / datagram の上限と `WT_BUFFERED_STREAM_REJECTED` がない**
  - 仕様: `refs/webtrans/draft-ietf-webtrans-http3-17.txt` §4.6 "endpoints MUST limit the number of buffered streams and datagrams ... a stream MUST be closed by sending a RESET_STREAM and/or STOP_SENDING with the WT_BUFFERED_STREAM_REJECTED error code ... a datagram MUST be dropped"
  - 実装: `crates/tokio-moq/src/webtransport_h3.rs:177` の `received_datagrams` は上限なしで `:261-272` が受信ごとに push する。stream は `:988` の capacity 16 の channel と `:1224-1250` のタスクで、上限超過時に `WT_BUFFERED_STREAM_REJECTED` を送る経路はない。H2 も `crates/tokio-moq/src/webtransport_h2.rs:402` の datagram キューが上限なしである
- **QMux: ALPN 交渉失敗時に TLS ハンドシェイクを `no_application_protocol` alert で中断していない**
  - 仕様: `refs/quic/draft-ietf-quic-qmux-02.txt` §8.1
  - 実装: `crates/tokio-moq/src/qmux.rs:243-260` は rustls の `TlsConnector::connect(...).await` を完了させた後に ALPN を確認し、`TransportError::Internal` を返す。コメント (`:251-254`) も「ハンドシェイクは完了しているため alert は送れない」と認めている
- **WebTransport: アプリケーションへ送信可能な最大 datagram size を提供する API がない**
  - 仕様: `refs/webtrans/draft-ietf-webtrans-overview-14.txt` §4.2 "The application MUST be provided with the maximum datagram size that it can send"
  - 実装: `crates/tokio-moq/src/lib.rs:903-908` の `ConnectParams::datagram_max_size` は呼び出し側が入力する推定値で、QMux の警告 (`:1204`) にしか使わない。`MoqtClient` / `StreamHandle` / `quic::Connection` に最大 datagram size を取得する公開 API はない。moq-pub は固定の `--datagram-max-size` (`crates/moq-pub/src/cli.rs:207`、既定 1160) で送信する
- **WebTransport over HTTP/3: セッション終了時にアイドルな関連ストリームを `WT_SESSION_GONE` で中断しない**
  - 仕様: `refs/webtrans/draft-ietf-webtrans-http3-17.txt` §6
  - 実装: `crates/tokio-moq/src/webtransport_h3.rs:2449-2474` と `:2662-2686` はストリームの送受信操作を待っている間だけセッション状態を観測して `abort_session_gone` を呼ぶ。`WtSendStream` / `WtRecvStream` に `Drop` 実装はなく、`WtSession::close` (`:2103-2105`) もストリームを保持しないため、待機中でないストリームは `WT_SESSION_GONE` で reset されない
- **WebTransport: keying material exporter API がない (SHALL)**
  - 仕様: `refs/webtrans/draft-ietf-webtrans-overview-14.txt` §4.1、`draft-ietf-webtrans-http3-17` §4.8、`draft-ietf-webtrans-http2-16` §5.3
  - 実装: リポジトリ内に exporter / keying material の公開 API・呼び出しは無い。依存の shiguredo_http2 には `webtransport::exporter` があるが、tokio-moq からは使っていない

#### SHOULD 未達 / 仕様との不整合

- **WebTransport over HTTP/2: CONNECT stream の clean な終了を code 0 の peer close として扱っていない**
  - 仕様: `refs/webtrans/draft-ietf-webtrans-http2-16.txt` §6.12
  - 実装: `crates/tokio-moq/src/webtransport_h2.rs:1569-1574` と `:1590-1593` は `WtSessionState::ClosedByPeer` にするだけで `peer_close` を設定しない。
    `:686-691` の `peer_session_close()` は `None` のまま。H3 側 (`webtransport_h3.rs:431-462`) は code 0 / 空理由を記録する。
    `crates/tokio-moq/src/moqt_client.rs:3854-3861` の `notify_peer_session_closed` は `Some(close)` を要求するため、H2 の clean close で MOQT `Session` へ `PeerClosed` が伝わらない
- **WebTransport over HTTP/2: `WT_RESET_STREAM` の Reliable Size を運ばないというコメントが誤り**
  - 仕様: `refs/webtrans/draft-ietf-webtrans-http2-16.txt` §6.2 は Reliable Size を含むと定める
  - 実装: `crates/tokio-moq/src/webtransport_h2.rs:955-957` に「`WT_RESET_STREAM` capsule は Reliable Size を運ばない」とあるが、依存の shiguredo_http2 の `reset_stream` も `reliable_size = stream.send_offset()` を設定している。`WtH2SendStream::reset` (`:959-965`) は `reliable_size: Some(_)` を常に `Unsupported` にする

#### MAY 未実装

- WebTransport over HTTP/3 の 2xx 前 optimistic capsule 送信 (`draft-ietf-webtrans-http3-17` §3.2 の MAY) は未実装
- WebTransport over HTTP/3 §4.7 / HTTP/2 §6.13 の drain 後の継続利用は MAY。実装は drain で新規ストリーム / datagram を拒否しており、より厳しい方針である

#### ドキュメント齟齬

- `docs/missing-features.md:654-656` の「request stream の cancel は `reliable_size: None` のため従来の `RESET_STREAM` を使う」は誤り。`crates/tokio-moq/src/webtransport_h3.rs:2518-2525` は `reset_stream_at_supported` なら `reliable_size: None` でも `reset_stream_at(error_code, self.header_len)` を使う
- `crates/tokio-moq/src/transport.rs:22-23` と `crates/tokio-moq/README.md:33` の「Windows では webtransport_h3 をコンパイルしない」は現状と異なる。`crates/tokio-moq/src/lib.rs:88` は `pub mod webtransport_h3;` を無条件で宣言し、`moqt_client.rs:2066` の `establish_wt` にも `cfg(windows)` は無い
- `crates/tokio-moq/src/webtransport_h3.rs:2109-2111` の `WtSession::close` の「非対応」2 項目は実装済みである (CONNECT stream の受信半への STOP_SENDING with WT_SESSION_GONE は `:1632-1645`、`:1761-1782`。WT_CLOSE_SESSION 後の追加データの H3_MESSAGE_ERROR reset は `:1557-1565`、`:1713-1732`)
- `crates/tokio-moq/src/webtransport_h3.rs:2403-2407` の「受信側では常に `None` にする」は誤り。実際は tobi-quic の `reliable_size: Option<u64>` をそのまま渡している (`:2673-2679`)
- `crates/tokio-moq/src/quic/connection.rs:287-292` と `docs/multipath-verification-20261215.md:33` の「RFC 10069 Section 7.2 はパスの起動間隔を 1 PTO 以上空けることを求める」は誤り。
  `refs/quic/draft-ietf-quic-multipath-21.txt` §7.2 は Security Considerations で pace / 同時検証数制限を「検討してよい」と助言するだけである。
  `path open rate limited: wait at least one PTO` は tobi-quic 独自の制限である
- `docs/missing-features.md:680` の「`rg 'early_data|0-rtt|resumption' crates/` が 0 件」は古い。`crates/tokio-moq/src/webtransport_h3.rs:944`、`:958` などに 0-RTT の言及がある (0-RTT 未使用の結論自体は変わらない)
- `docs/moqt.md:368` の GOAWAY drain の説明は、`src/session/goaway.rs:89-136` が namespace request と `pending_publish_done` を blocker にしていない現状と一致しない (既知 issue 0503)

## 3. 既知 open issue の現行コード確認

`issues/` の open issue 0501〜0524 は、いずれも現行コードで未解決であることを確認した。主な確認箇所は次のとおりである。

- 0501: Range Filters の sender role 制限なし (`src/session/subscription/send.rs:1036`、`src/session/subscription/recv.rs:1078`、`src/message.rs:175`)
- 0503: GOAWAY drain の blocker に namespace request と `pending_publish_done` が無い (`src/session/goaway.rs:89-129`)
- 0504: `REQUEST_OK` / `REQUEST_ERROR` の重複応答と role 違反の検出漏れ (`src/session/namespace.rs:1404-1419`、`src/session/subscription/dispatch.rs:557-561`、`src/session/fetch.rs:1390-1433`)
- 0505: decode 済み `NAMESPACE` / `PUBLISH_SKIPPED` の検証漏れ (`src/session/namespace.rs:1474-1512`、`:1573-1592`)
- 0506: `MAX_REQUEST_UPDATES` の広告値と受入上限の不一致 (`src/session/core.rs:3147`、`src/session/subscription/recv.rs:1326`、`src/parameter.rs:553`)
- 0507: `SUBSCRIBE_TRACKS` の `INCLUDE_PROPERTIES=0` で空化された `PUBLISH` の `DYNAMIC_GROUPS` 扱い (`src/session/subscription/recv.rs:578`)
- 0508: 保留中の `PUBLISH_DONE` がある間も `forget_subscription` が購読を破棄する (`src/session/subscription.rs:192-203`)
- 0510: `FETCH` の End of Group / End of Track を Track 終端状態へ反映しない (`src/session/data.rs:2772-2778`)
- 0511: フィルタで除外する Object の Object Properties を KVP として検証しない (`src/session/subscription/validation.rs:301-325`)
- 0512: `SUBGROUP_DELIVERY_TIMEOUT` の all data committed を観測する API がない
- 0513: 送信側の Authorization Token Alias 状態を管理しない (`src/session/core.rs:88-89`)
- 0514: Malformed Track 条件 6 / 7 の検出が request 単位に限定される (`src/session/data.rs:5574`)
- 0515: `docs/moqt.md` と `docs/missing-features.md` の記述ずれ (複数箇所)
- 0516: GOAWAY 後の namespace request 拒否 role が逆 (`src/session/namespace.rs:1067-1073`、`:1112-1118`、`:1160-1166`)
- 0517: `moqt_uri::parse_url` が空 host を拒否しない (`src/moqt_uri.rs:327-389`)
- 0518: QUIC ClientHello で `moqt-23` と `h3` を同時に提示しない (`crates/tokio-moq/src/tls.rs:113`、`:288`)
- 0519: SETUP 待ちにも制御メッセージ応答タイムアウトを適用しない (`src/session/core.rs:414`、`:2679`)
- 0520: Reason Phrase の不正 UTF-8 が `ProtocolViolation` のまま (`src/message.rs:548`)
- 0521: `send_fetch_object_with_context` の Object Properties 検証と Properties Length 規約のずれ (`src/session/subscription/validation.rs:314`、`src/session/data.rs:665`)
- 0522: `MediaCache::plan` が降順 Group Order を `UnsupportedGroupOrder` にする (`src/fetch_cache.rs:464`)
- 0523: datagram の delivery timeout 起点が `last_tick_ms` 近似のまま (`src/session/data.rs:3445-3488`)
- 0524: fill fetch が PUBLISH 受理前に到着した場合の gap context が既定値のまま (`src/session/data.rs:2830`、`:3262`)

## 4. 確認できた実装済み範囲

- MOQT: 制御メッセージ 18 種、stream type、Setup Options 8 種、Message Parameters の scope / 値域、Range Filter / Location Filter、
  AUTHORIZATION_TOKEN alias 解決、Track / Object Properties の scope / 多重 / 値域、IMMUTABLE_PROPERTIES の統合検索、Mandatory Track Property、
  Request ID の parity / 重複 / 採番、GOAWAY、Error Detail、Grease 正規化、Subgroup / Fetch stream の header / flag 検証、
  Malformed Track 条件 1〜10、Track Alias 重複、MOQT URI
- MSF: Catalog full / delta の encode / decode と検証、変数置換、圧縮、Media / Event Timeline、SAP Type timeline の逐次適用、URI / fragment、Log / Metrics payload codec、selection、catalog_builder
- CMSF / LOCMAF: catalog の packaging / initRef / initDataList / streamMapping / emsg / contentProtections / SAP starting type、LOCMAF の要素列 / framing / sequence number / CENC / 正規化再構成 / frame interface、moq-pub / moq-sub の live LOCMAF / CMAF 暗号化と復号、emsg / prft の codec
- LOC: 7 種の LOC Properties の encode / decode / scope / 値域、Video Payload Format の NAL 境界処理、OpusHead の構築とパース (version 1〜15)
- C4M: CBOR の決定論的エンコード、COSE の構造 / 署名対象 / サムプリント、CWT クレーム、CAT の `moqt` / `moqt-reval` / `catreplay` / `cnf` / `catdpop`、CWT 形式 DPoP proof、旧 JWT 形式 proof、認可経路
- Transport: QUIC / WebTransport の ALPN 検証、SETUP の AUTHORITY / PATH、WebTransport over HTTP/3 / HTTP/2 の handshake と設定待ち、QMux のフロー制御と DATAGRAM 上限、Happy Eyeballs v3 の設定値とスケジューラ、GOAWAY 移行補助

## 5. 仕様側の記述齟齬・要確認

- MSF §9.3 は log の Group ID をマイクロ秒、MOQLOG-04 §5.2 は秒と定める。実装は MOQLOG に従う (`src/msf/log.rs:9`)。`docs/msf.md:534` に明記がある
- MSF §11.1.2 は非 (a-z / A-Z / 0-9 / _) を `.` + 小文字 hex でエスケープする MUST だが、§11.1 ABNF は生 pchar を許す。`parse_name_with_percent_encoding` は ABNF 側の生 pchar を受理する (`src/name.rs:255`、`:317`)
- MOQMETRICS §5.3 は catalog 形式 version 1 を定義するが、`CatalogHeader::decode` (`src/msf/metrics.rs:246`) は version 値を検証しない
- C4M draft-02 の例と CDDL / ベクタに食い違いがある。§2.1.2 の例の map 形式とテキスト文字列、§4.2 の例のテキスト文字列、`kccs` (label 14) / 整数 action と draft-nandakumar の `COSE_Key` (label 4) / 文字列 action の差である。実装は CDDL と A.5 ベクタ、C4M draft-02 に従っている
- Happy Eyeballs §5.3 の RFC 6724 Destination Address Selection の MUST 未達、§6 の明示的エラーとタイムアウトの区別がない SHOULD 制約は `docs/happy-eyeballs.md:39`、`:103-105`、`:58-61` に既知

## 6. 次の作業候補

1. MUST 違反 / MUST 未達の修正: SAP timeline の Object Property 圧縮、CMSF switching set の scheme 一致、CMSF moof の traf 0 個、COSE ヘッダ型検証、予約 claim key 0、cnf 単一鍵、WebTransport H3 の不正 signal / RESET_STREAM_AT 自動応答 / バッファ上限 / WT_SESSION_GONE、QMux ALPN alert、最大 datagram size API、exporter API
2. 解釈を確定してから issue 化する項目: Event Timeline の depends、MSF switch point の G0、LOC TIMESCALE = 0、未公開トラックへの FETCH の自動拒否、OpusHead version 2〜15、LOC 不変プロパティ
3. ドキュメント修正: `docs/missing-features.md`、`docs/moqt.md`、`docs/msf.md`、`docs/c4m.md`、`crates/tokio-moq` のコメント類

## 7. 修正状況

### 第 1 バッチ (2027-01-01)

- MSF §5.4.1 の catalog field value の `%` 検証を `MsfCatalogDocument::encode` / `decode` に追加した
- CMSF §5.2.1.3 の switching set の content protection scheme 一致を full catalog / encode / delta 適用後で検証するようにした
- CMSF §3.3 の `moof` の `traf` 0 個拒否を moq-sub に追加した
- C4M の COSE ヘッダ `typ` / `content type` の値型検証と、予約 claim key 0 の拒否を追加した
- RFC 7845 §5.1 の OpusHead version 1〜15 受理に変更した
- WebTransport over HTTP/3 のサーバー開始 bidi stream の不正 signal を `H3_STREAM_CREATION_ERROR` で接続クローズするようにした
- MSF §12.1.2 の SAP Type timeline の Object Property `MSF_COMPRESSION` 確認を moq-sub に追加した
- 関連ドキュメント (`docs/c4m.md`、`docs/msf.md`、`docs/loc.md`、`docs/missing-features.md`、`skills/shiguredo-moqt/SKILL.md`) を更新した

### 第 2 バッチ (2027-01-01)

- MSF §7.4.2 の Media Timeline template 不変性を `MsfCatalogTracker` の full catalog / delta 検証に追加した
- WebTransport over HTTP/3 のストリーム作成時に reliable reset prefix を設定し、STOP_SENDING 応答と drop 時の自動 reset を `RESET_STREAM_AT` にした
- C4M の `cnf` に RFC 8747 §3.1 の単一 proof-of-possession 鍵要件を追加し、`COSE_Key` / `Encrypted_COSE_Key` と他の鍵表現の併存を拒否するようにした
- LOC の `TIMESCALE=0` を壁時計として扱うよう `timestamp_kind` を `timestamp_us` に揃えた
- 関連ドキュメント (`docs/c4m.md`、`docs/msf.md`、`docs/loc.md`) を更新した

### 第 3 バッチ (2027-01-01)

- WebTransport over HTTP/3 §4.6 に合わせて、受信 datagram と uni / bidi ストリームのバッファ上限を設け、
  超過時に datagram を破棄し、ストリームを `WT_BUFFERED_STREAM_REJECTED` で拒否するようにした
- WebTransport over HTTP/2 でも datagram とストリームの防御的上限を設け、超過時に datagram を破棄し、
  `WT_STOP_SENDING` / `WT_RESET_STREAM` で拒否するようにした
- C4M の `cti` を bstr 限定 (RFC 8392 §3.1.7)、CWT 形式 `actx` の未知メンバーを拒否、
  `CatToken::decode_moqt_auth_token` を CBOR CWT 限定にした
- MSF §5.2.21 / §5.2.25 / §5.2.27 / §5.2.28 / §5.2.31 / §5.2.32 の適用外フィールド SHOULD NOT を検証し、
  Event Timeline §8.2 の index 種統一を検証するようにした
- 監査で見つかったドキュメントとコードコメントの古い記述を修正した (`docs/moqt.md`、`docs/missing-features.md`、
  `docs/multipath-verification-20261215.md`、`src/message.rs`、`src/message_parameter.rs`、`src/session/types.rs`、
  `crates/tokio-moq` のコメント)

### 第 4 バッチ (2027-01-01)

- WebTransport overview §4.2 に合わせて `MoqtClient::max_datagram_size` / `StreamHandle::max_datagram_size` を追加した。
  QUIC は tobi-quic の DATAGRAM 上限、H3 は HTTP/3 datagram のヘッダーを差し引いた値、H2 は
  `SETTINGS_MAX_FRAME_SIZE` から求めた保守的上限、QMux はピアの `max_datagram_frame_size` と
  `max_record_size` から求めた上限を返す
- WebTransport over HTTP/3 §6 に合わせて、セッション終了時に待機中でないアイドルなストリームも
  `WT_SESSION_GONE` の `RESET_STREAM_AT` (未対応なら `RESET_STREAM`) と `STOP_SENDING` で中断するようにした。
  H2 には同等の MUST がないことを確認した
- WebTransport overview §4.1 / H2 §5.3 に合わせて `MoqtClient::export_keying_material` を追加した。
  H2 は driver が保持する rustls の exporter で実装した。H3 は tobi-quic が TLS exporter を公開しないため
  `Unsupported` を返す (上流の tobi-quic に exporter API が必要)。native QUIC と QMux も `Unsupported`
- CMSF §3.8.3 に合わせて、moq-pub の Group 先頭 Object の independent timeline にアクセス可能な全 record を
  含めるようにした。media_cache の保持窓と `accessibleWindowTime` の小さい方で刈り、16,384 件の防御的上限を設けた
- LOC §3.1.2 に合わせて、`LocProperties::video_object` / `audio_object` が `TIMESCALE` と
  `VIDEO_CONFIG` / `AUDIO_CONFIG` を `IMMUTABLE_PROPERTIES` (0x0B) の内側に置くようにした
- CMSF §5.2.1.4.5 に合わせて、Widevine / PlayReady の content protection entry に `pssh` を要求する
  検証を追加した (空文字列も拒否し、名前指しの 2 種のみ検証する)
- 関連ドキュメント (`docs/msf.md`、`docs/loc.md`、`docs/missing-features.md`) を更新した

### 第 5 バッチ (2027-01-01)

- MSF §11.1 に合わせて、`?` だけの空 query を `split_moqt_uri` と `moqt_uri::parse_url` で拒否するようにした。
  値のある query と SETUP PATH の RFC 3986 挙動は維持する
- MSF §5.2.4.1 に合わせて、`samplerate` / `channelConfig` を video-only の track と media 以外の packaging の
  track で拒否するようにした (audio codec の track への MUST を優先し、判定不能な track は拒否しない)
- MOQT §9.12 / §9.19.22 と MSF §12.1.1 に合わせて、`TRACK_STATUS_OK` の `INCLUDE_PROPERTIES=0` でも
  `MSF_COMPRESSION` と `IMMUTABLE_PROPERTIES` を残すようにした
- draft-ietf-webtrans-http2-16 §6.12 に合わせて、H2 の CONNECT stream の clean な終了を code 0 / 空理由の
  peer close として記録し、MOQT の `PeerClosed` を通知するようにした。`WT_CLOSE_SESSION` の code / reason は保持する
- 未公開トラックへの FETCH の自動拒否は、publisher 役 subscription の無いトラックでアプリがキャッシュや relay 応答を
  返す既存の API 契約と 57 箇所のテストに依存するため行わないと判断した。`send_fetch_ok` の契約と理由をテストで固定した
- 関連ドキュメント (`docs/msf.md`、`docs/moqt.md`) を更新した

未修正の MUST 候補: QMux の ALPN alert (rustls 0.23.49 が TCP TLS のクライアントから
`no_application_protocol` alert を送れない)、WebTransport over HTTP/3 の exporter (tobi-quic の API 不足)。
未公開トラックへの FETCH の `INVALID_RANGE` はアプリの責務として残す (自動拒否は既存契約と両立しない)。
解釈確認・SHOULD 項目: Event Timeline の depends の T / L index の扱い、MSF switch point の G0
(実装は `(G - G0) * S + N`、仕様は G0 を引かない)、catalog 参照の循環検出 (MAY)、
LOCMAF §7.1 の header 後 genBox (mdat payload との区別の仕様上の曖昧さ)、LOCMAF §14 の event-only track (MAY)。

### 第 6 バッチ (2027-01-01)

- MOQMETRICS §5.3 に合わせて、`CatalogHeader` の version を decode / encode で検証し、
  `CATALOG_FORMAT_VERSION` (= 1) 以外を `InvalidMsfPayload` で拒否するようにした
- MSF §8.3 に合わせて `validate_event_timeline_depends_for_track` を追加し、MediaPtsMs index を使う
  event timeline payload を指定 track の `depends` と照合するようにした。T / L index は Media Timeline
  track を参照しないため depends を要求しないという解釈をコメントと docs に明記した
- ドキュメント: Log / Metrics の残作業 (MOQLOG-04 §5.2 の End of Group Object Status / 単一 Subgroup 0 /
  Datagram 禁止、§5.4 の Track Properties、MOQMETRICS-03 §5.3 の catalog group 先行 / §5.4 の Prior Object ID Gap /
  End of Group) を `docs/msf.md` と `docs/missing-features.md` に明記した。MSF §11.1.2 の MUST と
  §11.1 ABNF のパーセントエンコーディングの食い違いは実装が ABNF 側の生 pchar を受理することを記録した。
  Happy Eyeballs §5.3 の RFC 6724 Destination Address Selection が解決器依存で MUST を満たさない環境があることを
  `docs/missing-features.md` に記録した。`docs/moqt.md` の GOAWAY drain は namespace 系 request と
  未送信の `PUBLISH_DONE` を blocker に含めない現状 (既知 issue 0503) に合わせ、`docs/msf.md` の
  isLive の節番号を §5.2.8 に修正した

未修正の MUST 候補: Happy Eyeballs §5.3 の RFC 6724 Destination Address Selection (OS の解決器が
RFC 6724 を適用しない環境では MUST を満たさない。送信元アドレス選択を伴う規則を Sans I/O で実装しない)、
QMux の ALPN alert (rustls 0.23.49 が TCP TLS のクライアントから `no_application_protocol` alert を送れない)、
WebTransport over HTTP/3 の exporter (tobi-quic の API 不足)。
解釈・MAY 項目: MSF §11.1.2 と §11.1 ABNF の食い違い、MSF switch point の G0、catalog 参照の循環検出、
LOCMAF §7.1 の header 後 genBox、LOCMAF §14 の event-only track、未公開トラックへの FETCH の `INVALID_RANGE` 自動拒否。

### 第 7 バッチ (2027-01-01)

- Happy Eyeballs §5.3 に合わせて、`happy-eyeballs` クレートに RFC 6724 §6 の宛先アドレス選択を追加した。
  Default Policy Table (§2.1) と scope (§3.1〜§3.4) を実装し、Rule 6 (Precedence) / Rule 7 (native transport) /
  Rule 8 (scope) / Rule 10 (安定順序) を `interleave_address_families` の前に適用する。Rule 1〜5 と 9 は
  送信元アドレスや到達性・deprecation などの状態を必要とするため OS の解決器と送信元アドレス選択に委ねる
- LOCMAF §7.1 の「header の後の genBox は malformed」と実装の関係を `docs/msf.md` に合わせて記述した
  (mdat payload は任意バイト列であり、実装は header 以降を mdat payload として扱うため genBox の混入を検出しない)

未修正の MUST 候補: QMux の ALPN alert (rustls 0.23.49 の制約)、WebTransport over HTTP/3 の exporter
(tobi-quic の API 不足)。Happy Eyeballs §5.3 は Rule 1〜5 と 9 が送信元アドレス選択と OS の状態に依存する
ため、その部分は OS の解決器に委ねる。
MAY / 解釈項目: LOCMAF §7.1 の header 後 genBox、LOCMAF §14 の event-only track、catalog 参照の循環検出、
MSF §11.1.2 と §11.1 ABNF の食い違い、MSF switch point の G0、未公開トラックへの FETCH の `INVALID_RANGE` 自動拒否。

### 上流への申し送り

- rustls 0.23.49 は 2026-12-18 時点の最新 stable である (0.24.0-dev.4 は pre-release)。
  QMux §8.1 の `no_application_protocol` alert を TCP TLS クライアントから送る公開 API は無い。
  上流で TCP TLS でも ALPN 失敗時に alert を送れる API が追加されれば `crates/tokio-moq/src/qmux.rs` を更新できる。
- tobi-quic (Cargo.lock の 5704fe5) に TLS keying material exporter の公開 API が無い。
  `Connection::export_keying_material` 相当の API を追加し、内部の rustls
  `ConnectionCommon::export_keying_material` を呼べるようにすることが申し送りである。
  tokio-moq 側はラベル `EXPORTER-WebTransport` と WebTransport Exporter Context を組み立てる。
  H2 は既に rustls の exporter で実装済みであり、H3 だけが `Unsupported` になる。
