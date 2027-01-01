# moq-pub / moq-sub と仕様の差分 (足りていない機能)

調査日: 2027-01-01。

基準: develop の `91f81a7` (2027-01-01) 時点のスナップショット。

この文書はコードと仕様の差分を把握するためのスナップショットであり、最新の実装状況は
常にコードを参照すること。

対象仕様は `refs/moq/` の MOQT `draft-ietf-moq-transport-23`、LOC `draft-ietf-moq-loc-05`、
MSF `draft-ietf-moq-msf-02`、CMSF `draft-ietf-moq-cmsf-02`、C4M `draft-ietf-moq-c4m-02` である。
対象コードは `src/` (ライブラリ)、`crates/moq-pub`、`crates/moq-sub`、
`crates/tokio-moq` (transport 層)。

`CODEBASE.md` の「クライアントとサーバーのみで MoQ リレーには対応しないこと」により、
relay の転送 (`§7` 全体、§3.2.3 Relay Fetch Handling、§7.5.1 / §7.7.1 Relay Switchover、
relay による namespace の集約 / forwarding) は本稿の対象外とする。namespace 発見 / 告知の
6 メッセージ (`PUBLISH_NAMESPACE` / `SUBSCRIBE_NAMESPACE` / `SUBSCRIBE_TRACKS` /
`NAMESPACE` / `NAMESPACE_DONE` / `PUBLISH_SKIPPED`) は client / server の endpoint 同士でも
使うため実装済みであり、本稿の「足りていない機能」には含めない (`docs/moqt.md` の
「namespace 発見 / 告知」を参照)。
`docs/moqt.md` / `docs/msf.md` / `docs/loc.md` / `docs/c4m.md` の「未対応」や「残る制約」に
書かれている内容も既知として扱い、重複して数え上げない。

## 1. 結論

ライブラリ (`src/`) のプロトコル被覆は高い。draft-23 の制御メッセージ、Setup Options (8 種すべて)、
メッセージパラメータ、Track / Object Property、エラーコードはほぼ実装済みである。
足りていないのは次の 4 層に分かれる。

1. **仕様側で明示的に未実装のまま残っている機能**: Secure Objects (LOC §3 / MSF §4.4)、
   LOC の Video Payload Format (§2.1)。Log / Metrics の payload codec は `msf::log` /
   `msf::metrics` で実装済みであり、publishTracks への配置と role の MUST ペア検証だけが
   残っている。
2. **ライブラリには API があるのに、moq-pub / moq-sub から使われていない機能**:
   TRACK_STATUS、Media / Event Timeline (SAP Type timeline 以外)、パディング、
   `publishTracks`、Audio Level、`END_OF_GROUP` など。
3. **アプリ機能として欠けているもの**: REQUEST_ERROR の REDIRECT 追随、トラック選択と切替、
   シーク / 巻き戻し、ライブ中の track 追加への追随、配信終了のシグナリング、統計表示。
4. **MUST 未達 / 仕様違反になりうる箇所**:
   `isLive=false` の `targetLatency` (MSF §5.2.9)、
   `connectionURI` の新規接続 (MSF §5.2.37)、
   範囲指定の購読反映 (MSF §11.1.1)。

以下、根拠となる仕様の節とコード位置を添えて列挙する。

## 2. 仕様側で未実装

| 機能 | 仕様 | 現状 | issue |
| --- | --- | --- | --- |
| Secure Objects による E2E 暗号化と復号 | LOC §3、MSF §4.4 | 未実装。MSF の signaling フィールドは扱うが、`ENCRYPTED_LIST` (`0x0A`) / `PADDING` (`0x32`) Object Property と暗号処理が無い | 未着手 |
| MSF_COMPRESSION property による catalog 圧縮 | MSF §5.5 / §12.1 | 実装済み。0x78 の Track Property / Object Property を `MsfCompression` で解釈し、catalog / timeline の encode / decode が signal を受け取る | - |
| Log / Metrics track の payload | MSF §9 / §10 | payload codec は実装済み。publishTracks 配置と role の MUST ペア検証は未対応。MOQLOG-04 §5.2 の End of Group Object Status / 単一 Subgroup 0 / Datagram 禁止、§5.4 の Track Properties、MOQMETRICS-03 §5.3 の catalog group 先行 / §5.4 の Prior Object ID Gap / End of Group も未対応 | 未着手 |
| LOC の Video Payload Format | LOC §2.1 | 部分実装。`loc::video_payload` で 1〜4 バイト length prefix / 3 / 4 バイト start code / length 1 = start code を扱う。example の annexB 統合と payload 内 parameter set は未対応 | 未着手 |
| LOC の Track スコープ Property | LOC §6.1 Table 1 | PUBLISH / SUBSCRIBE_OK で受信した場合、受信側は `Subscription::peer_track_properties` から `TrackProperties::find_varint` / `find_bytes` と `codec_string` (0x11 CODEC_STRING、UTF-8 検証) で取得できる。publisher example からの送信は未対応 | 未起票 |
| DPoP proof の送信 | C4M §4.2 / §4.3 | CWT 形式 proof の codec と一括検証 API は実装済み。CWT proof を MOQT の AUTHORIZATION_TOKEN に載せる方法は仕様で未定義であり、example の URL 経路も proof を送らない | 未起票 |
| C4M の複合クレーム評価 | C4M §2.1.1 / 付録 A.6 | 未実装。claim key 0 を含む公式 A.6 の複合クレームは decode で `ReservedClaimKey(0)` として拒否する。claim key が 0 でない複合クレームは `CatClaims::raw` に保持し、or / and / nor を評価しない。複合クレームだけのトークンは認可されず、top-level の `moqt` と併存する場合は top-level だけで認可されるため、制限を評価する利用側は fail-closed に扱うこと | 未起票 |
| C4M の RSA 署名 | C4M §4.2 (DPoP proof の alg) / CAT の COSE alg | 未実装。ES256 / ES384 / ES512 / EdDSA のみ | 未起票 |
| C4M の `catreplay` 2 | C4M §3 | 未実装。2 は実装定義であり、bearer 検証では未対応として拒否する | 未起票 |
| C4M の `moqt-reval` 再検証 | C4M §2.2 | 受理可否の判定は実装済み。既定 (再検証できない) では `moqt-reval` を持つトークンを拒否し、`revalidation_interval_seconds` で宣言した再検証能力に応じて受理する。ライブラリは Sans-I/O のため再検証そのものは実行せず、非ゼロの `moqt-reval` を持つトークンを受理した利用側がその間隔以内で検証し直す必要がある (0 は再検証しない) | 未起票 |
| C4M の PBT モデルと fuzz の穴 | C4M 全体 (2026-11-04 時点は draft-02) | PBT の予約 claim label モデルは 0〜8 に合わせて更新済みであり、`CatClaims::validate` は fuzz 対象に追加済みである。旧 JWT 形式 proof の encode 経路 (`DpopProofBuilder::build`) の fuzz は未対応である | 未着手 |

C4M draft-02 の `moqt` クレームの map 化と未知キーの fail-closed、Private Use の暫定 claim label、
アクション 1 〜 9、`catreplay` 1 の接続束縛、CWT 形式 proof の codec と一括検証、公式ベクタへの
追従は実装済みである。CWT 形式 proof の一括検証は実装済みのため未対応表から外し、proof の
運搬は「DPoP proof の送信」として残した。proof の運搬方法が仕様で確定したわけではない。
付録 A.5 の `moqt_admin_wildcard` は action 0 の期待値が公式ベクタと実装で一致しないため、
公式ベクタを保持したうえで action 0 を既知 action としない扱いを続ける。

## 3. ライブラリの API 露出と example での未使用

`src/` の公開 API のうち `crates/` から呼ばれていないもの、および draft の MAY に
対応していないものを機械的に抽出した。「実装済みだがクライアント機能として
露出していない」ものである。

| 機能 | API / 現状 | 仕様 | 影響 |
| --- | --- | --- | --- |
| FETCH の任意位置指定 | `MoqtClient::fetch` と `Session::send_fetch` があり、moq-sub は映像の直近 Group と catalog の fill fetch に使う。任意の過去位置へのシークや音声の明示 FETCH は未対応 (§6.1) | §3.2 / §9.11 | シーク、巻き戻し、切断後の追いつきができない |
| TRACK_STATUS | `send_track_status` / `forget_track_status` | §9.12 | 購読前にトラックの存在・最新 Object を確認できない。moq-pub 側は受信しても `NOT_SUPPORTED` で拒否する |
| Media / Event Timeline | `msf::encode_media_timeline` / `encode_event_timeline` | MSF §7 / §8 | SAP Type timeline 以外のタイムラインは moq-pub が配信せず、moq-sub も受信しない |
| Timeline のテンプレート展開 | `MsfTemplate::resolve_entry` | MSF §7.4 | テンプレート形式の Timeline を使えない |
| MSF fragment の範囲指定 | `msf::uri` の `wallclock_ranges` / `mediatime_ranges` / `location_ranges` / 各 `*_range_union` | MSF §11.1.1 | 範囲指定を購読に反映せず全期間を購読する |
| `MAX_FILTER_RANGES` の宣言 | `ConnectParams::max_filter_ranges` / `SETUP_OPTION_MAX_FILTER_RANGES` | §9.1.6 | ライブラリ既定は未宣言 (0) で、moq-pub だけが 16 を宣言する。moq-sub は Range Filter を送らない |
| `MAX_REQUEST_UPDATES` / `MAX_AUTH_TOKEN_CACHE_SIZE` | `SETUP_OPTION_*` | §9.1.7 / §9.1.3 | 既定値で実害は無いが、上限を宣言しない |
| パディング | `send_padding_stream` / `send_padding_datagram` / `recv_padding_datagram` | §11.5 | 帯域の押し上げや MTU 探索に使えない (優先度は低い) |
| RESET_STREAM_AT | `reset_outgoing_data_stream_at` | webtrans-http3 §4.4 | WtH3 は data stream の reset で送出できる。WtH2 / QUIC / QMux は未対応 (`Unsupported`) |
| `wt-h3` の選択 | `Transport::WtH3` | webtrans-http3 §4.4 | tobi-quic を使うため、すべての対応プラットフォームで選べる |
| `PRIOR_GROUP_ID_GAP` | `ObjectProperties::prior_group_id_gap` | §10.8 / MSF §6.1 | moq-pub は前回の Group ID を永続化しないため gap を宣言できない (SHOULD の前提を満たさない) |
| `END_OF_GROUP` | Subgroup Header / Object Datagram のフラグ | §11.2.1 / §11.3.1 | moq-pub は常に false を送る。音声は 1 Group = 1 Object のため、終端を早期に通知できない |
| `publishTracks` | `MsfCatalog::publish_tracks` | MSF §5.1.5 / §5.6.17 | 逆方向 track (Log / Metrics) を告知できず、QoE メトリクスの返送経路が無い |
| `track-property` 型 entry と loc の `initRef` 読み取り | `MsfInitDataKind::TrackProperty`、`MsfTrack::init_ref` | MSF §5.1.7 / §5.2.14 / §12.2、CMSF-02 §3.1 | moq-sub は cmaf の track-property initData を購読し、SUBSCRIBE_OK の Track Property から CMAF Header を取得する。moq-pub は inline を送る。loc の initRef は読まない |
| SAP starting type と SAP Type timeline | `max_grp_sap_starting_type` / `max_obj_sap_starting_type`、`CmsfSapTypeTimeline` | CMSF-02 §3.7.4 / §3.8 | record 変換、`depends` 検証、逐次適用状態、selection、builder を実装し、moq-pub の `--sap-timeline` と moq-sub の自動購読に対応する。record は再生に使わず、`MSF_EVENT_TIMELINE_HEADER` も解釈しない |
| cmaf の `emsg` | `CmsfEmsg` / `CmsfEmsg::matches` / `MsfTrack::emsg`、`moq_codec::emsg::EventMessage` | CMSF-02 §3.7.5 | カタログ encode / decode、空配列・重複検証、`matches`、Event Message box の version 0/1 codec を実装済み。moq-pub は cmaf 映像のキーフレーム Object にだけ生成し、moq-sub は解析してログに出す。イベントチャネル API は無い |
| cmaf / locmaf の object-level 暗号化 (`encryptionScheme`) | `classify_cmaf_protection` | MSF §4.4 / CMSF-02 §5.1 | moq-sub は解除に未対応のため `encryptionScheme` を持つ track を除外する。平文は `encryptionScheme` と `contentProtectionRefIDs` の両方が無いときだけである。moq-pub は `encryptionScheme` を出力せず、ClearKey の暗号化だけに対応する |
| cmaf の multi-variant switching | `msf::variant::validate_multi_variant_packaging`、`keyframeSpacing` | CMSF-02 §3.6 | moq-pub / moq-sub は multi-variant の配信と切替を実装しない。`validate_multi_variant_packaging` は `keyframeSpacing` が正であることと各 Group の Object 数が一致することを入力から検証する。altGroup 内の media duration 一致は未検証 |
| `buffers` / `maxGopDuration` / `maxGroupDuration` | `MsfBuffers` / `MsfTrack` | MSF §5.2.10 / §5.2.25 / §5.2.26 | moq-pub は宣言するが moq-sub は読まない。バッファ下限 / 上限の指示が再生に反映されない |
| `altGroup` | `MsfTrack::alt_group` | MSF §5.2.13 / §4.2 | 品質切替 (ABR) の告知も選択もできない |
| Audio Level | `PROP_AUDIO_LEVEL` | LOC §2.3.3.2 | moq-pub が送らず moq-sub も読まない |
| catalog の delta update 生成 | `MsfCatalogDocument::Delta` | MSF §5.1.6 / §5.3 | moq-pub は常に Full のみ。MAY なので違反ではない |
| `PUBLISH_STATE_NOTIFY` の送信 | `Session::send_publish_state_notify` に `MoqtClient` のラッパーが無い | §9.10 | publisher から状態変化を通知できない |
| PUBLISH_OK 前の Object 送信 | `send_subgroup_header` / `send_object_datagram` が `Established` を要求する | §3.1 (MAY) | publisher は PUBLISH_OK を待つ分だけ購読確立が遅れる (違反ではない) |
| FETCH_OK 前の Object 送信 | `send_fetch_header` が `FetchState::Established` を要求する | §3.2 (MAY) | 応答範囲の終端 (LARGEST_OBJECT が要求範囲内か) が確定するまで FETCH 応答 Object を送れない。fill fetch は `Pending` を許容するため非対称 |
| moqt URI のパース | `msf::uri` は `moqt://authority/path?query#msf:...` を分解し、authority / path / query を RFC 3986 で検証する。`validate_moqt_endpoint_uri` は endpoint URI も検証し、catalog の `connectionURI` は decode / encode で検証される。`?` だけの空 query は拒否する | §6.1 / §6.1.1 / §6.1.2 | 新規接続の確立は transport / example 層の責務 |

Multipath QUIC (RFC 10069) は MOQT の仕様ではなく QUIC の拡張である。Windows 以外の
ビルドでは `tokio_moq::multipath::MultipathOptions` と moq-pub / moq-sub の `--multipath`
から利用できる。WebTransport、QMux、Windows では使えない。詳細と制約は
[multipath.md](multipath.md) にまとめている。

## 4. MUST 未達 / 仕様違反になりうる箇所

### 4.1 Object 側 `IMMUTABLE_PROPERTIES` の LOC 値域検証 (§10.7 / §8.3、ライブラリ)

draft-ietf-moq-transport-23 §10.7 (Immutable Properties) は「When looking for the value of a
property, processors MUST search both the mutable properties and the contents of Immutable
Properties.」と定める。§8.3 (Key-Value-Pair Structure) は、受信側が Type を理解する場合に
Value が定義された serialization と一致しなければ MALFORMED_KEY_VALUE でセッションを閉じる
ことを MUST とする。本実装は次を行う。

- `LocProperties::decode` は最上位と `IMMUTABLE_PROPERTIES` の内側を共通の KVP パーサーで
  検証し、Audio Level の 8 bit 超過、Video Frame Marking の長さ 1-4 バイト違反、構造破損、
  単一 ID の重複、入れ子の 0x0B を拒否する。CODEC_STRING (0x11) の不正 UTF-8 も検証する
- `ObjectProperties::decode` / `encode` は `validate_object_loc_properties` で同じ LOC
  値域を検証する。Session の受信経路は `MalformedKeyValue` を MALFORMED_KEY_VALUE による
  セッション終了に写す
- Track スコープ側は PUBLISH / SUBSCRIBE_OK で受信した場合に
  `Subscription::peer_track_properties` で公開済みであり、最上位と内側の両方を探索できる。
  FETCH_OK の Track Properties は `Session::fetch` の `Fetch::track_properties`、TRACK_STATUS_OK の
  Track Properties は `SessionEvent::RequestOkReceived` の `track_properties` で参照できる
- 残る制約: `LocProperties` 単体は最上位と `IMMUTABLE_PROPERTIES` の内側をまたぐ単一 ID の
  重複を検出しない (§8.4 / §12.1 条件 9)。`ObjectProperties::validate` は両リストを合わせて
  検出し、購読の cancel へ渡す。`OBJECT_PROPERTY_FILTER` の送信側フィルタは Object Properties
  の decode エラーをフィルタ不通過に畳む
- LOC の不変プロパティ (§3.1.2): `LocProperties::video_object` / `audio_object` は `TIMESCALE` と
  `VIDEO_CONFIG` / `AUDIO_CONFIG` を `IMMUTABLE_PROPERTIES` (0x0B) の内側に置く。`TIMESTAMP` と
  `VIDEO_FRAME_MARKING` は Object ごとに変わるため最上位のままである

### 4.2 `isLive=false` の `targetLatency` を使う (MSF §5.2.9、moq-sub)

MSF §5.2.9 は「If isLive is false, this field MUST be ignored.」と定める。
moq-sub は `targetLatency` を再生遅延へ反映するとき `isLive` を見ない
(`crates/moq-sub/src/pipeline/runtime.rs` が `catalog_target_latency_ms` を呼び、
`src/msf/selection.rs` の `catalog_target_latency_ms` は `MsfTrack::is_live` を参照しない)。
`is_live` 自体は example でも参照されている (`crates/moq-sub/src/pipeline/events.rs` の
PUBLISH 終了判定など) が、`targetLatency` の選択には使われない。VOD のトラックで不要な遅延を入れる。

### 4.3 catalog 更新をまたいだ `isLive` の False → True (MSF §5.2.8、moq-sub)

解消済み。MSF §5.2.8 は「A True value MUST NOT follow a False value in a catalog update.」と定める。
ライブラリは同一 catalog 内の delta 再追加を `validate_readded_track` で検証するほか、
独立した Full catalog を順に観測する `MsfCatalogTracker::observe` を提供する。
moq-sub の `MsfCatalogReceiver` は Full catalog の置き換え時と delta 適用時に tracker を更新し、
`isLive` の False → True と `isComplete` の削除を検出する
(`crates/moq-sub/src/pipeline/catalog.rs`)。

### 4.4 `connectionURI` の新規接続 (MSF §5.2.37)

MSF §5.2.37 は `connectionURI` が「valid MOQT endpoint URI でなければならない (MUST)」とし、
指定時は「購読者が新しい MOQT 接続を確立しなければならない (MUST)」と定める。
ライブラリは `msf::uri::validate_moqt_endpoint_uri` を追加し、catalog の `connectionURI` を
decode / encode で検証するようにした。一方、購読者が指定 URI へ新しい MOQT 接続を張る処理は
transport / example 層に無い。publishTracks (Log / Metrics) を使う配信で指定された URI を
購読側が自動で接続する経路は未実装である。

### 4.5 range パラメータの購読への反映 (MSF §11.1.1)

MSF §11.1.1 は「If multiple ranges are specified within the same URL for the same parameter,
the client MUST process the union of those ranges.」と定める。
`MsfFragment::wallclock_range_union` / `mediatime_range_union` / `location_range_union` を
追加し、重なる、隣接する時間範囲、Group ID / Object ID 範囲と終端なしの範囲を union する
ようにした。union した範囲を実際の購読 / FETCH に反映する経路は未実装である
(example からの呼び出しは 0 件)。

### 4.6 `initDataList` の配置 (MSF §5.1.7)

解消済み。MSF §5.1.7 は「The Initialization Data List, if present, SHOULD be located after the
tracks array in the root of the JSON catalog.」と定める。読みやすさのための SHOULD であり、
満たさないカタログも正しい MSF のカタログであるため、`MsfCatalogDocument::decode` は
JSON キーの出現順を問わずに受理する。encode は `tracks` → `publishTracks` → `initDataList`
の順で出力し、SHOULD を満たす。

### 4.7 STOP_SENDING 受信時の open な stream の reset (§3.1.2 / §3.2.4、ライブラリ)

解消済み。§3.1.2 の「The Publisher can remove subscription state as soon as it has received
STOP_SENDING. It MUST reset any open streams associated with the SUBSCRIBE.」と §3.2.4 の
bidi request stream / uni data stream の reset MUST に従い、購読と FETCH の cancel で
open な送信 stream を Session が reset する (`Session::reset_open_outgoing_subgroup_streams` /
`Session::reset_open_outgoing_fetch_streams`)。自動 reset した stream id への
`send_data_stream_closed` / `send_fetch_data_stream_closed` は `Ok(())` で吸収し、
未知の stream id は従来どおり `SESSION_PROTOCOL_VIOLATION` になる。

### 4.8 peer の SETUP を API から読む (§6.3.2 / §9.1.5、ライブラリ)

解消済み。`Session::peer_setup_options()` が peer の `SetupOptions` を返し、
`SetupOptions::iter` / `moqt_implementation` / `max_filter_ranges` /
`max_request_updates` で拡張を判定できる。example のラッパーは peer の SETUP を
読み捨てるが、ライブラリ API としての拡張ネゴシエーションは可能になった。

### 4.9 2026-11-21 の検証で解消した項目

以下は過去の版で「未対応」「MUST 未達」としていたが、現在の実装で解消している。

- MSF: Track Name が空の `msf:` fragment を拒否する (§2.4.1)。`parse_msf_uri` が
  authority / path / query を RFC 3986 で検証し、userinfo を拒否する (§11.1)。
  変数置換は JSON の文字列リテラル内だけを対象にし、文字列外、キー、`\u0025` を拒否する
  (§5.4.1)。`loc` の `streamMapping` は `group` / `object` だけを受理する (§4.1.1)。
  `cmaf` の `streamMapping` も `group` / `object` だけを受理し、キーが無ければ group とする。
  同じ altGroup の cmaf track は同じ `streamMapping` でなければならない (§3.5)。
  `accessibleWindowTime` は tracks / publishTracks を横断して検証する (§5.2.45)。
- C4M: COSE の `alg` でレジストリ名 (tstr) を受理し整数へ正規化する (RFC 9052 §3.1)。
  COSE ヘッダと CAT クレームの重複ラベルを拒否する (RFC 8949 §5.6.1)。
  `catdpop` の負のウィンドウを decode / encode / 検証で拒否する。
  `CwtDpopProofCodec::build` が action に対する target の有無を検証する。
- playout: `u64::MAX` の Object ID を終端として扱い、音声予算、リサンプラ、不感帯の
  飽和演算を修正した。これは仕様 MUST ではなく、公開 API の境界での panic / 誤動作の修正である。
- MSF: `connectionURI` を `validate_moqt_endpoint_uri` で検証し、catalog decode / encode で
  不正な MOQT endpoint URI を拒否するようにした (§5.2.37 / MOQT §6.1)。
- namespace 系 REQUEST_UPDATE: `PUBLISH_NAMESPACE` の AUTHORIZATION_TOKEN 更新と、
  `SUBSCRIBE_TRACKS` の PAUSED / TRACK_PROPERTY_FILTER 更新を受理するようにした (§9.5)。
  3 種の namespace request の更新成功時は REQUEST_UPDATE_OK を自動送出し、
  REQUEST_UPDATE_OK の EXPIRES / LARGEST_OBJECT を初回応答と区別して受理する (§9.3)。
  予約名前空間への prefix 更新は `DOES_NOT_EXIST` で拒否し、セッションを閉じない (§2.4.3)。

## 5. publisher (moq-pub) に足りない機能

### 5.1 配信終了のシグナリングをしない (MSF §11.4)

MSF §11.4 はライブ配信の終了を次の 3 手順で伝えるとする。

1. 全 active track に `PUBLISH_DONE` (MoQT §9.9) を送る
2. VOD 化する場合は `isLive=false` と `trackDuration` を入れた独立カタログを公開する
3. 恒久終了の場合は `isComplete=true` と空の `tracks` を持つ独立カタログを公開する

手順 1 は `PUBLISH_DONE` の status code を定めない。status code は MoQT §12.4 が
「The application SHOULD use a relevant status code in PUBLISH_DONE」とし、
`TRACK_ENDED` (`0x2`) を「The track is no longer being published.」、
`GOING_AWAY` (`0x4`) を「The subscriber or publisher issued a GOAWAY message.」と定める。

moq-pub は終了時に、GOAWAY の送出に先立って各 track に `PUBLISH_DONE(GOING_AWAY = 0x4)` を
送る (`crates/moq-pub/src/pipeline.rs`)。手順 1 はこれで満たす。一方、手順 2 / 3 の独立カタログは
公開しない。catalog は `is_complete: false` / `isLive: true` 固定で `trackDuration` も設定しない
(`crates/moq-pub/src/catalog.rs`)。そのため購読側は、配信の正常終了 (VOD 化と恒久終了) と
publisher の離脱を区別できない。
MSF v02 §11.4 は `PUBLISH_DONE` を使う (v01 §11.3 の `SUBSCRIBE_DONE` から改名されている)。

### 5.2 PUBLISH に Message Parameters を載せられない

解消済み。`crates/tokio-moq/src/moqt_client.rs` に
`MoqtClient::publish_track_with_parameters` と `MoqtClient::send_publish_track` を追加した。
どちらも呼び出し側の `MessageParameters` を PUBLISH に載せ、
`send_publish_track` は PUBLISH_OK を待たずに送信できる。
既存の `publish_track` は互換のため残している。
`SUBSCRIBE_TRACKS_ID` の付与は呼び出し側の責務であり、tokio-moq は呼び出し側のパラメータを
保持し、AUTHORIZATION_TOKEN だけを追加して core へ渡す。

### 5.3 配送タイムアウトを載せていない

`OBJECT_DELIVERY_TIMEOUT` / `SUBGROUP_DELIVERY_TIMEOUT` (§5.2、§10.1、§10.2) を
Track Property としても Object Property としても設定していない
(`crates/moq-pub/src/pipeline.rs` で映像は `DYNAMIC_GROUPS` のみ、
音声と catalog は `TrackProperties::new()`)。値が 0 (無設定) のときリレーは
期限切れの Object を破棄しないため、ライブ配信で遅延が伸びる原因になる。
ライブラリ側は購読者からのタイムアウトを反映する実装がある
(`src/session/subscription/dispatch.rs`) が、publisher 自身の値は 0 のままである。

### 5.4 優先度が 128 固定で、CLI から変えられない

publisher priority は `const DEFAULT_PUBLISHER_PRIORITY: u8 = 128;`
(`crates/moq-pub/src/pipeline.rs`) を subgroup header と datagram の双方へ
そのまま渡している (`DEFAULT_PUBLISHER_PRIORITY` を参照する video / audio / sap_timeline / events / fetch の送信箇所)。
`DEFAULT_PUBLISHER_PRIORITY` Track Property (§10.4) も `SUBSCRIBER_PRIORITY` も設定せず、
CLI に優先度のオプションも無い。音声と映像が同じ優先度になり、
輻輳時に音声を優先する制御ができない (§5.1.3)。

### 5.5 Track Properties の大半を告知していない

PUBLISH / SUBSCRIBE_OK に載せる Track Property は `DYNAMIC_GROUPS` と
`MAX_CACHE_DURATION` (`crates/moq-pub/src/pipeline.rs` の `cache_duration_properties`) だけである。
`DEFAULT_PUBLISHER_PRIORITY` (§10.4) / `DEFAULT_PUBLISHER_GROUP_ORDER` (§10.5) /
`IMMUTABLE_PROPERTIES` (§10.7) / `EXPIRES` (§9.19.16) は告知していない。
既定の優先度や group order、不変プロパティを宣言しないため、subscriber は publisher の
既定値を推測する必要がある。

### 5.6 Range Filters の評価範囲が限られる

`shiguredo_moqt::parameter::build_client_setup_options` は `max_filter_ranges` 引数で
`MAX_FILTER_RANGES` を宣言できる。moq-pub は `Some(16)` を渡して SETUP に
`MAX_FILTER_RANGES=16` を載せ、TRACK_PROPERTY_FILTER 付きの SUBSCRIBE_TRACKS と
REQUEST_UPDATE で Track を選別する。moq-sub と既存の呼び出しは `None` のままで、
未宣言 (既定 0) を保つ。

受信 SUBSCRIBE とその REQUEST_UPDATE の Object 系 Range Filter は Session が
`object_passes_filters` で評価する。一方、moq-pub は FETCH と fill fetch に Object を
選別する経路を持たないため、Range Filter 付きの catalog FETCH と media FETCH は
`REQUEST_NOT_SUPPORTED`、catalog / media の fill fetch は reset で拒否する。

### 5.7 TRACK_STATUS を拒否する

moq-pub の peer request 処理は SUBSCRIBE / FETCH / SUBSCRIBE_TRACKS を扱う。
SUBSCRIBE_TRACKS は core が受理した `SubscribeTracksReceived` で応答し、一致する published track へ
`SUBSCRIBE_TRACKS_ID` 付きの PUBLISH を返す。TRACK_STATUS などそれ以外の要求は
`REQUEST_NOT_SUPPORTED` で拒否する (`crates/moq-pub/src/pipeline/peer.rs`)。
ライブラリは TRACK_STATUS の受信と応答に対応している
(`src/session/track_status.rs`) ため example 側の実装漏れである。
§9.12 は SUBSCRIBE_OK と同じ Track Properties を持つ応答を求めるが、
transport 層の `send_request_ok` も Track Properties を渡せない
(`crates/tokio-moq/src/moqt_client.rs`)。

### 5.7.1 moq-sub の peer request 拒否方針

moq-sub は `--subscribe-tracks` を指定したときだけ、自側が送った SUBSCRIBE_TRACKS の
Request ID に一致する `SUBSCRIBE_TRACKS_ID` (0x36) を持つ PUBLISH を PUBLISH_OK で受理する
(`crates/moq-sub/src/pipeline.rs`)。catalog から選択した video / audio の Full Track Name に
一致する PUBLISH は PUBLISH_OK で受理し、subgroup stream と datagram の Object を再生・録画へ
流す。選択していない Track、catalog、SAP Type timeline、異なる Full Track Name の PUBLISH は
受理して Object を読み捨てる。同じ Full Track Name の新しい PUBLISH は旧 PUBLISH の drain
完了後に同じ役割へ引き継ぐ。既存の購読と同じ Track Alias を持つ PUBLISH は、alias だけでは
購読を区別できないため `UNINTERESTED` (0x20) で拒否する。

SUBSCRIBE_TRACKS の REQUEST_ERROR や送信失敗、選択した Track の PUBLISH_SKIPPED、
`--namespace` 外の Track、PUBLISH のタイムアウトでは、その Track を従来の SUBSCRIBE 再生へ
フォールバックする。PUBLISH 起点の PUBLISH_DONE は役割の恒久終了にせず、同じ Full Track
Name の新しい PUBLISH を待つ。新しい PUBLISH は旧 PUBLISH の drain 完了後に同じ役割へ
引き継ぎ、映像は次のキーフレーム、音声は旧 PUBLISH の最後の Location より後の Object から
再生する。`--subscribe-tracks` 有効時は catalog の `isComplete=true`、または選択した
PUBLISH 由来 media Track すべての `isLive=false` でパイプラインを終了する。

それ以外の PUBLISH は「不要」として `UNINTERESTED`、SUBSCRIBE / FETCH / TRACK_STATUS は
`NOT_SUPPORTED` (0x3) で拒否する。PUBLISH の拒否時は、当該 subscription に属する open な
publisher 起点 data stream を破棄対象へ移し、`SessionEvent::StopSendingDataStream`
(`STREAM_CANCELLED`) を発行する (`src/session/subscription/dispatch.rs`)。STOP_SENDING フレームの
送出は I/O 層が行う。

### 5.8 メディアの FETCH の対応範囲が限定的

catalog track と配信中の映像 / 音声 track の FETCH は `crates/moq-pub/src/pipeline/peer.rs` から
`serve_media_fetch` (`crates/moq-pub/src/pipeline/fetch.rs`) へ渡して応答する。`MediaCache` が
保持する範囲だけを返し、Range Filters 付きの FETCH は `REQUEST_NOT_SUPPORTED`、未公開 track は
`INVALID_RANGE`、降順 Group Order は未対応として拒否する。SUBSCRIBE に起源を持つ fill fetch
stream にも catalog に加えて映像 / 音声を `MediaCache` から応答する。保持範囲外の過去 Object を
返すことや、複数のフィルタを組み合わせた FETCH には未対応である。

### 5.9 REQUEST_UPDATE の扱いが限定的

受信する REQUEST_UPDATE (`crates/moq-pub/src/pipeline.rs`) は
常に `REQUEST_OK` を返し、実質的に扱うのは `NEW_GROUP_REQUEST` だけである。
フィルタ変更と PAUSED (pause) はライブラリが反映する
(`src/session/subscription/recv.rs`、`src/session/subscription/validation.rs`) が、
priority の変更は購読状態に保存されるだけで送信に反映されず、
`EXPIRES` の延長は `REQUEST_UPDATE_OK` に載せる経路が無い
(`crates/tokio-moq/src/moqt_client.rs` が空パラメータ固定)。
また pause 中もエンコーダは止めず、フィルタ不通過として捨てるだけである。

### 5.10 複数トラック / 階層符号化を出せない

1 つの namespace に `--track-name` (既定 `video`) の 1 本と `audio` の 1 本、
catalog の 1 本を publish する。`--sap-timeline` 指定時は `sap-timeline` を加えた 4 本になる
(`crates/moq-pub/src/pipeline.rs`)。
MSF §5.6.2 (simulcast) / §5.6.3 (SVC) や LOC §4.4〜§4.6 が想定する
`altGroup` / `renderGroup` を使った複数品質の同時配信、`temporalId` / `spatialId` の
告知ができない。品質の切り替えには再起動が要る。

### 5.11 メディア入力の制約

- 音声は 48 kHz / モノラル固定 (`crates/moq-pub/src/pipeline.rs`、
  `audio_capture.rs`)。CLI にチャンネル指定が無く、ステレオ入力は
  libopus のダウンミックスに任せる (`decoder/opus.rs`)
- `--input-mp4` のパススルーは B フレームを含む MP4 を拒否する
  (`crates/moq-pub/src/mp4.rs` の `open_with_options`)
- HDR / 色情報の扱いが無い。MSF の `displayWidth` / `displayHeight` も設定しない
- 解像度は起動時に確定し、配信中の変更ができない (`pipeline.rs`)

### 5.12 catalog の任意フィールドを出していない

`src/msf/catalog_builder.rs` の `build_catalog` が設定するのは name / namespace /
packaging / role / isLive / codec / width / height / bitrate / targetLatency / renderGroup /
samplerate / channelConfig / authInfo / packagingMetadata / initRef / contentProtectionRefIDs と、
root の initDataList / contentProtections である (framerate / maxGopDuration / maxGroupDuration は
loc と cmaf の映像 track にだけ設定し、cmaf の映像 track は packagingMetadata に streamMapping を明示する)。
必須と条件付き必須は満たすが、
`timescale` (§5.2.22) / `mimeType` (§5.2.20) / `avgBitrate` (§5.2.24) /
`displayWidth` / `displayHeight` (§5.2.31 / .32) / `lang` (§5.2.33) /
`label` (§5.2.11) / `altGroup` (§5.2.13) / `depends` (§5.2.15) /
`template` (§5.2.16) / `temporalId` / `spatialId` (§5.2.17 / .18) /
`trackDuration` (§5.2.36) / `accessibility` (§5.2.44) は未設定である。`emsg` (§3.7.5) は
`--emsg-scheme-uri` 指定時に cmaf 映像 track にだけ設定する。`authzURL` / `robustness` (§5.2.1.4.4 / .6) は
カタログ型では扱うが moq-pub は設定せず、event timeline track は `build_catalog_json_with_event_timelines` や
`build_catalog_json_with_event_timelines_and_emsg` で組み立てられ、moq-pub は `--sap-timeline` で SAP Type timeline track を追加する。
SAP 以外の event timeline は moq-pub が使わない。
購読側の言語選択や表示制御の材料が無い。

### 5.13 逆方向 track (Log / Metrics) を告知しない

MSF §5.1.5 の `publishTracks` を出さないため、subscriber 側から Log / Metrics を
publish する経路が無い (§5.6.17、§10)。

### 5.14 音声の Audio Config を各 Group の先頭に載せない (MSF §12.2)

MSF §12.2 は、初期化データを Object property で送る track について「Publishers SHOULD add
this Object property to the first Object in each Group.」とし、initRef が type `object-property`
の initDataList entry を指すことを MUST とする。moq-pub は loc の track のうち、Video Config を
キーフレーム (Group の先頭) ごとに載せ、Video Config / Audio Config を Object に載せる track
(VP8 / VP9 の映像を除く) に `object-property` 型の entry を指す initRef を載せる
(`src/msf/catalog_builder.rs`)。locmaf と cmaf の track は Object に LOC property を付けず、
`object-property` の initRef も載せない (cmaf は CMSF-02 §3.1 で object-property が禁止されている)。
一方、音声の Audio Config は最初の Object (と移行後の
最初の Object) にだけ載せる (`crates/moq-pub/src/pipeline.rs`)。音声は 1 Object = 1 Group のため、
relay 経由で途中から購読した subscriber は Audio Config を受け取れない (moq-pub へ直接 SUBSCRIBE
した購読者には、その購読の最初の Object に載せる)。moq-sub は音声デコーダを catalog の
codec / samplerate / channelConfig から作るため再生できるが、Audio Config を必要とする
subscriber は SHOULD の前提を満たさない。

## 6. subscriber (moq-sub) に足りない機能

### 6.1 FETCH の利用が限定的 (任意位置のシーク、巻き戻し、欠落回収ができない)

`MoqtClient::fetch` は存在し、`crates/moq-sub/src/pipeline.rs` の
`fetch_recent_video_groups` が映像の購読直後に直近 Group を FETCH する。音声の明示 FETCH は
発行しない。カタログは publisher が開く fill fetch stream と SUBSCRIBE の 2 経路で受ける。
そのため次はできる。

- ライブ配信の途中参加時に、直近 Group の先頭まで遡って表示を開始する (§3.5 の一部)
- 購読前の直近 Group を FETCH で取得する

次はできない。

- 任意の過去位置へのシーク / 巻き戻し
- 受信が途切れた任意区間の後追い補填 (直近 Group 以外)
- 切断後に購読をまたいだ継続的な追いつき
- VOD (MSF §5.6.7) の任意位置からの再生

### 6.2 トラック選択が「最初に見つかった 1 本」で固定

`crates/moq-sub/src/pipeline.rs` は catalog の並び順で最初に一致した
映像コーデック / 音声コーデックのトラックを選ぶ。`--track-name` のような選択肢が無く、
MSF §5.2.7 (role) / §5.2.11 (label) / §5.2.13 (altGroup) / §5.2.33 (lang) による
選択も切替もできない。多言語 / 複数品質のカタログでは意図しない 1 本を選びうる。

### 6.3 catalog の delta update で追加された track を購読しない

`crates/moq-sub/src/pipeline.rs` は適用結果をログに出すだけで、
track の追加 (§5.3 の `add` / `clone`) に追随して SUBSCRIBE を送らない。
削除 (`remove`) に追随した購読終了もしない。カタログが動的に増える配信では、
後から増えた track を永久に受信できない。

### 6.4 `authInfo` による認可要件の判断 (一部制約あり)

MSF §11.5.1 は「購読者は track ごとに `authInfo` を見て認可要件を判断する」と定める。
通常の per-track 購読経路では、track 選択時に `authInfo` を確認し、`cat` scheme の
トークンを `authInfo.cat` から解決して SUBSCRIBE / FETCH / REQUEST_UPDATE に提示する。
`authInfo` が無い track には per-track トークンを提示せず、URL の `cat_tokens` も自動付与しない。
利用可能なトークンが無い track は購読せず、警告を出して次の候補へ進む。通常の per-track
購読経路では、SAP Type timeline も `authInfo` を確認し、利用可能なトークンが無ければ
購読しない。SETUP と catalog track の購読は従来どおり URL の `cat_tokens` を使う。

残る制約:

- `--subscribe-tracks` モードの SUBSCRIBE_TRACKS 要求自体には URL の `cat_tokens` を付けない
  (`MessageParameters::new()` を渡す)。そのモードで PUBLISH を受けた per-track の SUBSCRIBE は
  `authInfo` を認可判定に使わず、既存の URL `cat_tokens` の挙動を維持する。
- 対応する scheme は `cat` だけである。`privacy-pass` など未対応の scheme しかない track は
  通常の per-track 経路では購読しない。
- catalog の delta update で追加された track の購読と `authInfo` の再評価は行わない。
- GOAWAY 移行後の新しい catalog の `authInfo` に基づく track の再選択は行わない。移行時の
  トークンの扱いは 6.6 を参照する。

### 6.5 `packaging` は見るが `isLive` を見ない

トラックを選ぶ条件は codec の一致、予約 role、`packaging` (§5.2.4) の種別である。`loc` / `locmaf` /
`cmaf` 以外の packaging (`mediatimeline` / `eventtimeline` / `moqlog` / `moqmetrics`) の track は
選ばない。保護された cmaf の track は `contentProtectionRefIDs` を持つが、選択の述語では
除外せず、カタログの ClearKey systemID (`e2719d58-a985-b3c9-781a-b030af78d30e`) で ClearKey と
判定でき復号できる場合だけ購読する (CMSF-02 §5.2.2 / §5.4)。PSSH の Common SystemID
(`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) は ClearKey の判定に使わない。選択した track の
初期化に失敗した場合は次の候補へ進む。cmaf の track-property initData は候補選択時点では解決できないため、
購読確立後に Track Property を検査し、使えない場合は購読をキャンセルして次の候補へ進む。一方、`isLive` (§5.2.8) は判定せず、`isLive=false` の
track も live と同じ経路で購読する (4.2 も参照)。

### 6.6 GOAWAY によるセッション移行

両 example は control stream の GOAWAY を受けると、New Session URI (空なら現在の URI) へ
バックグラウンドで新 session を確立し、Established な購読 / 配信を張り直してから旧 session を
NO_ERROR で閉じる。接続は GOAWAY の Timeout を期限に指数バックオフで再試行し、認可トークンは
同一 origin のときだけ引き継ぐ。旧 session は移行の完了を待たずに timeout 分 sleep することはなく、
StopSending / PUBLISH_DONE のあとすぐに閉じる。移行先の確立や購読の張り直しが一時的に失敗した
場合は期限が残っている限り接続からやり直す。request stream の GOAWAY は session を維持し、
空 URI (subscriber は現在と同じ URL を指定された場合を含む) なら当該 request を現在の
session で再発行する。

残る制約:

- request stream GOAWAY の非空 URI による単一 request 移行は、移行対象の request だけを専用タスクの
  side session で扱う方式で対応している (subscriber は SUBSCRIBE と FETCH、publisher は
  PUBLISH)。移行先 URL ごとに side session を 1 本にまとめ、複数の request を共有する。
- side session 自身が GOAWAY / 切断を受けた場合の再移行は未対応であり、ログを残して
  その track の配送を止める (publisher はパイプラインを終了する)。
- 共有 side session で 1 件の request の再発行に失敗した場合は、control GOAWAY の移行失敗と
  同じく警告を出してパイプラインを終了する。
- 共有 side session へ追加の request を再発行している間は受信ループが止まるため、応答待ちは
  `MIGRATION_RESUBSCRIBE_TIMEOUT` (5 秒) で打ち切る。
- 共有 side session の接続期限は、最初に移行した request の GOAWAY Timeout で固定される。
- subscriber の FETCH は、移行時に旧 request stream を `STOP_SENDING` と `RESET_STREAM` で
  終端する。
- subscriber は移行後の catalog 購読で届く fill fetch stream を `MsfCatalogReceiver` へ適用する。
  publisher が fill に応答しない場合は次の catalog publish まで完全な catalog が届かない
  (外部要因)。
- 音声は移行境界を最後に受信した Location にして Absolute Start で再購読する。移行先が同じ
  publisher の続きとして TIMESTAMP を進める前提であり、別 publisher へ移って TIMESTAMP が
  巻き戻る場合は live 音声が stale として落ちる。
- 移行先の cat パラメータが変わった場合、publisher は catalog の authInfo の有無を新しい cat パラメータに合わせて再構築する。値は `%cat%` のままで、subscriber が移行先 URL の fragment で catalog の変数置換に使う。その authInfo を media track の再発行トークンには使わない。
- 移行先の catalog の `authInfo` に基づく track の再選択は行わない。移行先 URL の `cat` が
  変わっても、移行先の media track の認可トークンは再評価しない。同一 origin への移行では
  移行前の catalog で選択したトークンを再発行に使い、別 origin への移行では credential の
  漏洩を避けるため選択済みトークンを送らず、移行先 URL の `cat_tokens` を使う。`authInfo`
  が無い track は移行先でもトークン無しのままにする。別 origin への移行後は、その session の
  URL の `cat_tokens` を再発行に使う。
- 移行先がまた GOAWAY を返す連鎖は `MigrationLimiter` (10 分で 5 回) で制限する。
- transport (HTTP/3 / HTTP/2) の GOAWAY と WT_DRAIN_SESSION は `WtSessionState::Draining` として
  観測し、現在 URL への移行を開始する。QUIC / QMux は drain 通知が無いため MOQT GOAWAY 起点のみ。
- 期限を過ぎても移行できない場合は従来どおり終了する。

### 6.7 REQUEST_ERROR の REDIRECT に追随しない

REDIRECT Error Detail (`0x01`) 付きの `REQUEST_ERROR` (`0x05`、§9.4.2.1) の移動先へ example は追随しない。
`MoqtClient::next_event` は `SessionEvent::RequestErrorReceived` を配送し、`retry_interval` と
`error_details` (移動先は `error_details.redirect()`) もアプリへ届く (`crates/tokio-moq/src/moqt_client.rs`)。
moq-sub はこのイベントをログに残し、映像 FETCH の拒否なら FETCH 応答の振り分け表から外すだけで、
リダイレクト先へ購読を張り直す経路も、Retry Interval に従って再試行する経路も無い。

### 6.8 TRACK_STATUS を使わない

購読前にトラックの有無や最新 Object を確認する §9.12 の経路を持たない。
`--no-video` / `--no-audio` は catalog の内容だけで判断する。

### 6.9 REQUEST_UPDATE が固定 priority の 1 回だけ

REQUEST_UPDATE の送信は `crates/moq-sub/src/pipeline.rs` の 1 箇所だけで、
固定値 192 の `SUBSCRIBER_PRIORITY` を送る (コメント上もサンプル)。§9.5 が購読で
許す更新のうち、PAUSED (pause / 再開、§3.1.1)、Group Order、Location Filter、
Range Filter、Delivery Timeout はいずれも送らない。REQUEST_UPDATE_OK も
catch-all で読み捨てる (`pipeline.rs`)。`PAUSED=1` による一時停止ができない。

購読中の `NEW_GROUP_REQUEST` (§9.19.19、§3.5.1) も送れない。session は
`DYNAMIC_GROUPS` を受けて保持する (`src/session/subscription/recv.rs`) が、
`MoqtClient` に公開 accessor が無く (`crates/tokio-moq/src/moqt_client.rs`)、
購読確立後に新しい Group を要求する経路が API として存在しない。

### 6.10 SUBSCRIBE に載せるパラメータが 3 種類しかない

moq-sub が実際に載せるのは catalog の `LOCATION_FILTER` + `FILL_PARAMETERS`
(`pipeline.rs`)、映像の `NEW_GROUP_REQUEST=0` (`pipeline.rs`)、
映像への REQUEST_UPDATE の `SUBSCRIBER_PRIORITY=192` (`pipeline.rs`) である。
音声の SUBSCRIBE はパラメータ無し (`pipeline.rs`)。以下は未使用である。

- メディアの `LOCATION_FILTER` (§9.19.9、§3.3.1)。開始位置を指定できないため、
  Group 途中で参加するとキーフレームまで破棄する (`pipeline.rs`)
- Delivery Timeout (§9.19.3 / §9.19.4)。購読側から許容時間を指定できない
- `GROUP_ORDER` (§9.19.8)
- Range Filters (§9.19.10〜§9.19.13、§3.3.2)。moq-sub は `MAX_FILTER_RANGES` を
  宣言しないため送れない。moq-pub は TRACK_PROPERTY_FILTER を SUBSCRIBE_TRACKS で受け、
  受信 SUBSCRIBE の Object 系 Range Filter は Session が評価する。Range Filter 付きの
  FETCH と fill fetch は拒否する (5.6)
- `INCLUDE_PROPERTIES` (§9.19.22)
- `FILL_TIMEOUT` (§9.19.5、§9.19.15)
- `EXPIRES` (§9.19.16)。`SubscribeResult` は `largest_object` しか公開せず
  (`crates/tokio-moq/src/moqt_client.rs`)、期限延長の要求ができない

### 6.11 Object Status / PUBLISH_DONE / Largest Object を判断に使わない

- Object Status (`0x3` End of Group / `0x4` End of Track、§11.1.1) の意味を解釈しない。
  Subgroup / Fetch stream では status を見ずに `payload_length == 0` を一律 skip し
  (`crates/moq-sub/src/pipeline/stream.rs` / `media.rs` の `payload_length == 0` の分岐)、
  datagram は status 付きを `Ignore` にするだけである。デコーダは status を保持している
  (`src/stream/decoder.rs`) ため、Group / Track の終端を PUBLISH_DONE 頼みでしか
  検知できない
- PUBLISH_DONE (§9.9) は PUBLISH 起点の video / audio について恒久終了の判定に使わず、
  同じ Full Track Name の新しい PUBLISH を待つ。SUBSCRIBE 由来の購読では
  `stream_count` の突き合わせと §12.4 の status code 別の扱いをする
- Largest Object (§3.1.4、§9.19.17) はログのみ (`pipeline.rs`)。
  fill range の判断に使わない

### 6.12 MSF の Timeline、範囲指定、buffers を使わない

Media / Event Timeline (§7 / §8)、`msf::uri` の範囲パラメータ (§11.1.1)、
`buffers` / `maxGopDuration` / `maxGroupDuration` (§5.2.10 / §5.2.25 / §5.2.26) は
いずれも example から使われない。Timeline を使った A/V 同期と任意位置再生、
バッファ量の指示に基づく再生制御に対応しない。
SAP Type timeline は moq-pub が発行し moq-sub が
自動購読するが、受信した record は再生・表示に使わず、公開 API やイベントチャネルへも出さない。
SAP Type timeline には `CmsfSapTypeTimeline` の逐次適用状態があり、independent / incremental の
規則を扱う。moq-pub の `SapTimelineRecords` は Group 先頭 Object の independent timeline に
アクセス可能な全 record を Location 昇順で載せ、media_cache の保持窓と `accessibleWindowTime` の
小さい方で窓外の record を捨てる (16,384 件の防御的上限あり)。一方、一般の Media Timeline /
Event Timeline の状態型は無い。

### 6.13 再生面の機能が無い

シーク、一時停止、音量、トラック切替、字幕、複数映像の同時表示、帯域適応、
統計表示のいずれも無い (`crates/moq-sub/src/main.rs` に該当する処理が無く、
`poll_events()` でウィンドウクローズだけを見る)。映像は codec 一致の 1 本のみである。
音声出力は `default` / `none` のみ (`cli.rs`)、録画は MP4 のみである。loc packaging で
録画できる codec は映像が VP8 / VP9 / AV1 / H.264 / H.265、音声が Opus / AAC-LC に限る
(AAC-LC 以外の `mp4a.*` と、Audio Config を持たない `mp4a` 単独は音声を録画しない)。
locmaf packaging と cmaf packaging は CMAF Header の sample entry をそのまま録画に使うため、
この制限は当てはまらない。
保護された cmaf の track も fragmented MP4 に録画され、sample entry (`Encv` / `Enca`)、PSSH、sample の暗号化情報を保持する。cmaf の録画は保護 track を含む場合 fragmented MP4、含まない場合非 fragmented MP4 になる。

### 6.14 datagram は音声しか扱わない

datagram で届いた Object を処理するのは音声だけで (`pipeline.rs`)、
映像と catalog の datagram は 1 回警告して捨てる (`pipeline.rs`)。cmaf の音声も `streamMapping=object` では
datagram を Subgroup stream の並べ替えに混ぜずに無視する (group mapping の cmaf 音声は互換受信する)。
moq-sub は SAP Type timeline の datagram も扱わず無視する。
§11.2 は任意の track に datagram を許すため、publisher が datagram 配送を選ぶと追随できない。

### 6.15 playout の適用層・復号前の層・高レベル API を移植していない

moqt-js (`2c4bd200`、2026-12-16) の playout のうち、純粋な計算と moq-sub への統合は
移植済みである。対象には、繰り返す遅着の推定 (`playout::jitter_estimator`) と自動予算、
`targetLatency` を総遅延として扱う計算、スケジューラの供給不足と連続媒体の接続、
`playout::stretch` の 24 kHz 解析対応と `stretch_for_playout` の最大 2.5 % の線形補間、
予約順の復号前 API、計器とログを含む。

moqt-rs の `playout::stretch` は 8 kHz / 16 kHz / 32 kHz / 48 kHz / 24 kHz / 44.1 kHz に
対応する。24 kHz と 44.1 kHz は解析用の信号だけを 48 kHz の格子へ換算し、求めた周期を
元のサンプルレートへ戻す。周期単位の伸縮ができない音は、連続した実音の履歴があるとき
だけ `stretch_for_playout` が最大 2.5 % の線形補間で長さを変える。映像の表示 (提示時刻の
決定とフレーム選択) は example 側の `crates/moq-sub` が `playout::buffer` と
`playout::timeline` を使って行う。

- 出力側の欠落補間の適用層。moqt-js は `AudioWorklet` の出力コールバックで実出力の
  欠落を検出し、そのときだけ補間する (`AudioRenderConcealer`)。moqt-rs には出力
  コールバックを公開する層が無く、`raw_player` の FIFO へ書き込む前に隙間を材料化する
  (到着側) ため、適用層が違う。補間に使う純粋な DSP (周期補間、線形予測による非周期
  合成、時間伸長、接続フェード) は `playout::{stretch, expansion, predictor,
  splice_fade, gap}` に移植した。`AudioRenderConcealer` の開始フェード途中で欠落へ
  移ったときの減衰は、書き込み前に全長を材料化する FIFO では同じフレーム分割状態を
  持たないため移植していない
  - 同じ理由で、遅着した古い音を予約済みの空きへ差し込む経路も example では使えない
    (積んだ区間へ書けない)。差し込みの判定と計器は `playout::{reservation_order,
    timing}` に移植し、example は古い音を `StaleMedia` として捨てる
- 復号前の層。`PreDecodeDelayQueue` / `PreDecodeDelayStage`、`AudioDecodeOrder`、
  `audioPlayoutDeadline`、`decodeInputTimestamps` / `AudioDecodeInputs`、`AudioDrainFlush`
  は、復号の手前で Object を保留・順序回復・締切管理し、停止時に flush した復号出力を
  待つ層として組で使うため移植していない。`playout::reservation_order` に追加した
  `missing_start_us` / `successor_start_us` は、将来この層を入れるときの純粋な判定だけを
  先に用意したものである
- `AudioClockBridge` (`getOutputTimestamp()` と `performance.now()` の対応、100 ms の
  平滑化、停止の検出) と `AudioRenderQueue` (フレームをまたぐ連続 PCM のキュー)。
  moqt-rs は `raw_player` の累積サンプル数から実出力の先行量を測り、レート変換は
  `playout::resample` の 1 ブロック単位の関数を呼び出し側が使う
- 高レベル API。`MediaPlayout` / `AudioPlayoutSession` / `VideoPlayoutSession` の公開層と、
  per-Object メタデータを出し先へ渡す `VideoDecodeInputs`、映像再生の計器
  `VideoPlayoutTimingStats` は移植していない。moqt-rs の example は CLI 固有の
  `AudioPlayoutAssembly` などで部品を組み立て、映像は `PlayoutBuffer` と独自の計器を使う

計器 (`playout::timing`) は `AudioWorklet` が返す実描画量を前提にした
`record_rendered_gap` / `record_rendered_boundary` を持つが、上の適用層が無いため、
呼び出し側が実際に書き込んだ PCM を測ったときだけ記録できる。

## 7. transport 層 (crates/tokio-moq) の制約

`crates/tokio-moq/README.md` に明記されている内容の再掲を含む。

- `wt-h3` は data stream の reset で `RESET_STREAM_AT` を送出できる。request stream の
  cancel も、ピアが `reset_stream_at` に対応していれば `reliable_size: None` で
  `RESET_STREAM_AT` (Reliable Size はストリームヘッダー長) を使う。`wt-h2` / QUIC /
  QMux は Reliable Size 付き reset に未対応で `Unsupported` を返す
- `wt-h2` の reset は `WT_RESET_STREAM` capsule に依存し、リレーの対応が要る。
  また §6.2 により datagram が reliable / ordered になるため、音声を datagram で
  送る既定の遅延特性が変わる
- `qmux` は QMux (draft-ietf-quic-qmux-02) 経由であり、MOQT 側に QMux 用の ALPN 登録が
  無いため native QUIC と同じ `moqt-23` を広告する。QMux 自身の §8.1 は「QUIC マッピングと
  異なる識別子」を MUST で求めるため、この選択は同節から外れる (interop を優先した)。
  両 draft が決着したら見直す
- QMux の ALPN 交渉に失敗した場合、QMux §8.1 は TLS ハンドシェイクを
  `no_application_protocol` alert で中断する MUST を課すが、rustls 0.23.49 の TCP TLS
  クライアントはこの alert を送れない。rustls 0.23.49 は 2026-12-18 時点の最新 stable であり、
  0.24.0-dev.4 は pre-release である。本実装はハンドシェイク完了後に ALPN を確認し、
  一致しなければ接続を閉じる (上流の制約)
- `qmux` の DATAGRAM は経路での損失を下位の TCP が再送するため起きないが、TCP が再送した
  分だけ遅延が伸びる。加えて QMux はアプリへ速やかに配送できない DATAGRAM の破棄を許すため
  (draft-ietf-quic-qmux-02 Section 6)、受信側のバッファが溢れると欠落しうる。また
  `RESET_STREAM_AT` を実装しないため、reset の `reliable_size` は常に `None` になる
- `MoqtClient::max_datagram_size` で送信可能な datagram payload の最大を取得できる。native QUIC は
  tobi-quic の DATAGRAM 上限、H3 は HTTP/3 datagram のヘッダーを差し引いた値、H2 は
  `SETTINGS_MAX_FRAME_SIZE` から求めた保守的上限、QMux はピアの `max_datagram_frame_size` と
  `max_record_size` から求めた上限を返す
- `MoqtClient::export_keying_material` は WebTransport over HTTP/2 で利用できる。WebTransport over
  HTTP/3 は tobi-quic が TLS keying material exporter を公開しないため `Unsupported` を返す。
  上流の tobi-quic への申し送りは、`Connection::export_keying_material` 相当の API を追加し、
  内部の rustls `ConnectionCommon::export_keying_material` を呼べるようにすることである。
  tokio-moq 側でラベル `EXPORTER-WebTransport` と WebTransport Exporter Context を組み立てる。
  native QUIC と QMux も WebTransport セッションでは
  ないため `Unsupported` を返す
- WebTransport over HTTP/3 のセッション終了時は、待機中でないアイドルなストリームも
  `WT_SESSION_GONE` の `RESET_STREAM_AT` (ピアが未対応なら `RESET_STREAM`) と
  `STOP_SENDING` で中断する。WebTransport over HTTP/2 には H3 §6 と同等の全ストリーム中断の
  MUST がないことを確認した
- WebTransport over HTTP/2 の CONNECT stream の clean な終了は code 0 / 空理由の peer close として
  扱い、MOQT へ `PeerClosed` を通知する。`WT_CLOSE_SESSION` の code / reason は保持し、
  接続エラー (`Event::StreamReset`) は従来どおり `ConnectionFailed` として扱う
- QMux 上の MOQT を扱う individual draft
  (`refs/moq/draft-nandakumar-moq-qmux-moqt-00.txt`) は MOQT draft-16 を前提としており、
  同 draft の control stream (双方向 stream 0) は draft-ietf-moq-transport-23 §6.4.1
  (control stream は単方向) と矛盾する。本実装は QUIC version 1 との 1 対 1 の対応を採る
- `--transport auto` は Happy Eyeballs v3 (draft-ietf-happy-happyeyeballs-v3-06) の
  Connection Attempts に従い、`connection` が無ければ `quic` → `wt-h3` → `qmux` → `wt-h2`、
  `connection=q` は `quic` だけ、`connection=wt` は `wt-h3` → `wt-h2` を競争する。
  `connection=q` で QMux を含めないのは draft-ietf-moq-msf-02 §11.1.1 が Native QUIC を
  MUST で要求するためである。DNS の非同期解決と SVCB/HTTPS レコードの解釈は対象外であり、
  SETUP は勝者だけで交換するため SETUP の失敗は別経路へのフォールバックを起こさない
  (`docs/happy-eyeballs.md`)
- Happy Eyeballs §5.3 の RFC 6724 Destination Address Selection は、Rule 6 (Precedence) /
  Rule 7 (native transport) / Rule 8 (scope) / Rule 10 (安定順序) を実装する。Rule 1〜5 と 9 は
  送信元アドレス選択や到達性・deprecation などの状態を必要とするため OS の解決器と送信元
  アドレス選択に委ねており、それらを必要とする環境では §5.3 の MUST の一部が OS 依存である
  (`docs/happy-eyeballs.md`)
- 証明書検証は既定で `rustls-platform-verifier` を使う。`--cert` で CA 証明書を指定した場合はその証明書だけで検証し、`--insecure` を明示したときだけ検証をスキップする。mTLS (§15.3.1) には対応しない
- 0-RTT (§6.3.1) と再接続 / セッション再開は未対応 (`crates/tokio-moq/src/webtransport_h3.rs` は
  0-RTT を使わないと明記し、`connect_early` を呼ばない。`crates/tokio-moq/README.md` も同じ)
- 無通信時の切断対策が無い。§15.6.1 が挙げる 3 つの選択肢 (transport の keep-alive、
  定期 control message、切断後の再接続) のいずれも実装していない
- §15.6 (Timeouts) が挙げる待機箇所と、ライブラリが自前のタイマーで課す上限の対応は次のとおり。
  §15.6 は「実装ごとに値を決める」とだけ定め、一律の値も MUST も課していないため、ライブラリは
  既定値を固定せずアプリが `set_control_message_timeout_ms` / `set_data_stream_timeout_ms` と
  `tick(now_ms)` で与える
  - 要求への応答待ち: `CONTROL_MESSAGE_TIMEOUT` (`0x11`)。SUBSCRIBE / PUBLISH / FETCH /
    TRACK_STATUS の送信時に deadline を開始し、応答または要求の終端で解除する
  - データストリームのヘッダ / Object の残り (Track Alias 未確立の stream を含む):
    `DATA_STREAM_TIMEOUT` (`0x12`)。`set_data_stream_timeout_ms` の無通信期限と、購読の
    `SUBGROUP_DELIVERY_TIMEOUT` / `OBJECT_DELIVERY_TIMEOUT` (§5.2 / §10.1 / §10.2) から導く期限
  - open な Subgroup / FETCH stream の次の Object または FIN: 購読の Delivery Timeout による
    `DATA_STREAM_TIMEOUT`。subgroup stream は STOP_SENDING と購読維持、FETCH stream は
    セッション終了 (§12.2 が代替措置を示さないため)
  - 購読の次の Subgroup / Datagram: 購読の `OBJECT_DELIVERY_TIMEOUT` と
    `SUBGROUP_DELIVERY_TIMEOUT`。期限到達で当該 stream を `DELIVERY_TIMEOUT` (`0x2`) で reset する
  - PUBLISH_DONE が数えるデータストリーム: タイマー無し。`send_data_stream_closed` を呼ぶ契約で、
    呼び忘れると Stream Count が確定しない (§9.9)
  - GOAWAY 後のセッション終了と drain: `GOAWAY_TIMEOUT` (`0x10`)。request stream の GOAWAY は
    セッションを閉じず当該 stream を `GOING_AWAY` (`0x4`) で reset する
- §15.6 が挙げるトレードオフ (短いと遅いが正しい peer を切り、長いと不正な peer がリソースを
  保持し続ける) はアプリの設定に委ねる。ライブラリは期限到達時に「セッションを閉じるより狭い
  措置」(STOP_SENDING + 購読維持) を選べる箇所で選び、§12.2 の最も具体的なコードを使う

## 8. 付録: ドキュメントと実装の齟齬

実装漏れではないが、調査中に見つかった記述のずれを記す。

- MSF v02 §11.4 は `PUBLISH_DONE` を使う (v01 §11.3 の `SUBSCRIBE_DONE` から改名されている)。
  実装は改名後に追従している

## 9. 優先度の目安

利用者に直接見える欠落から順に並べる。

1. side session 自身が GOAWAY / 切断を受けた場合の再移行 (6.6) — 現在はログを残して配送を止める
2. メディア FETCH の対応範囲の限定 (5.8 / 6.1) — 任意の過去位置へのシーク、巻き戻し、欠落回収ができない
3. 配信終了のシグナリング (5.1) — 正常終了、VOD 化、恒久終了を伝えられない (MSF §11.4)
4. authInfo (6.4) — `--subscribe-tracks` モード、未対応 scheme、delta 追加 track、移行先 catalog の再評価は未対応
5. catalog delta で増えた track への追随 (6.3) — 動的な配信構成に追随できない
6. Object Status と PUBLISH_DONE の未解釈 (6.11) — トラック終端を正しく検知できない
7. 配送タイムアウトの未設定 (5.3) — ライブ遅延が伸びる
8. トラック選択 (6.2) と `isLive=false` の扱い (4.2 / 4.3) — 意図しないトラックを選ぶ
9. `END_OF_GROUP` (3 章) / Track Properties / `EXPIRES` (5.2〜5.5) — リレーと購読者への情報不足
10. Range Filters の FETCH / fill fetch 対応 (5.6 / 6.10)、TRACK_STATUS (5.7 / 6.8)、REDIRECT (6.7)、pause (6.9)
11. Timeline / Metrics (5.13、6.12)、複数トラック配信 (5.10)
12. PUBLISH_OK / FETCH_OK 前の Object 送信 (3 章、いずれも MAY)

## 10. 要確認

- Object 側 `IMMUTABLE_PROPERTIES` の探索と LOC 値域検証 (4.1) は実装済み。`LocProperties`
  単体では cross-list の単一値 ID 重複の検出が残る (`ObjectProperties::validate` は検出する。
  Track 側は `Subscription::peer_track_properties` で公開済み)
- LOC §2.2 (Private Properties) の実害 (`src/loc.rs` は application 責務としている)
- WebTransport の datagram 受信の既知の制約が現行コードで再現するか
- Video Frame Marking の D / B / T / S ビットを使う予定があるか
  (現状は I ビットのみ、`crates/moq-sub/src/pipeline.rs`)
- カメラ経路のエンコーダ (Video Toolbox / libaom / libvpx) が B フレームを出力しうるか
  (パススルーは B フレーム入力を明示的に拒否する)
- 0-RTT: rustls の `enable_early_data` 既定は false。tobi-quic の `connect_early` を使うかは未検討
- `connectionURI` で指定された MOQT endpoint へ新しい接続を張る処理を
  transport / example 層のどちらに置くか (§5.2.37 / §6.1)
- 送信パラメータ検証の残存ギャップ (`src/session/subscription/send.rs` の
  `send_subscribe` / `send_publish` / `send_publish_state_notify` のコメント) を encode 前に閉じるか
- リレー経由でない直接 subscriber の受け入れは、moq-pub が client 専用 (待ち受け API 無し) の
  ため不可。要件次第で判断が必要
- MSF §7.1 は template 形式と explicit payload の併用を MUST NOT とする。library は
  `validate_media_timeline_format` で同一 track 内の併用と media time の降順を検出するが、
  §5.2.16 の cross-track の SHOULD NOT は判定しない
- C4M §2.2 の `moqt-reval` を複合クレーム内に置いたトークンの well-formed 性拒否は未実装
  (composite claims の draft が `refs/` に無い)
