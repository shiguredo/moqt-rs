# Media over QUIC Transport (MOQT)

[draft-ietf-moq-transport-23](https://datatracker.ietf.org/doc/html/draft-ietf-moq-transport-23) の実装状況です。

## ストリーム

MOQT の単方向ストリームは先頭の varint で種別を表します。制御ストリームの先頭 varint は
SETUP メッセージの Type (`0x2F00`) であり、stream type を兼ねます (§6.4.1 Table 2 / §9.1 Figure 7)。
SETUP の Type を別に前置しないため、`0x2F00` はワイヤに 1 回だけ現れます。
`stream::encode_control_stream_setup` は SETUP の Type から始まるバイト列を返します。

受信側は `MessageDecoder::try_peek_varint` でバッファを消費せずに先頭 varint を読み、
stream type として検証します。続く `MessageDecoder::try_decode_message` が同じ varint を
SETUP の Type として改めてデコードします。data stream の先頭 varint は種別そのものであり、
`MessageDecoder::try_decode_varint` で消費しながら読みます。

未知の単方向ストリーム種別、2 本目の制御ストリーム、SETUP 以外で始まる制御ストリーム、
SETUP の二重受信は拒否します。制御ストリームの FIN / RESET は `CLOSED_CONTROL_STREAM`
(`0x306`) として扱います。

## コントロールメッセージ

- SETUP
- GOAWAY (Request ID フィールドなし、New Session URI + Timeout のみ)
- REQUEST_OK / REQUEST_ERROR
  - PUBLISH への肯定応答 PUBLISH_OK は REQUEST_OK の別名 (共有ワイヤメッセージ)
  - REQUEST_OK が運べるパラメータは応答の種類ごとの許可集合に限る (codec 層は EXPIRES / LARGEST_OBJECT の和集合で検証し、種類ごとの厳密な検証はセッション層が行う)
  - REQUEST_ERROR は Error Details (Delta Type 付き KVP) の REDIRECT Error Detail (`0x01`) と UNSUPPORTED_PROPERTY Error Detail (`0x02`) に対応する。REDIRECT (`0x34`) では REDIRECT Detail が必須で、UNSUPPORTED_EXTENSION (`0x33`) では未対応の Mandatory Track Property の型ごとに 1 つ載せる
- PUBLISH / PUBLISH_DONE
  - PUBLISH は Subscription Parameters を運び、auth token のコピーを禁じる
- PUBLISH_STATE_NOTIFY
- SUBSCRIBE / SUBSCRIBE_OK / REQUEST_UPDATE
  - REQUEST_UPDATE は到着順に処理し、REQUEST_UPDATE_OK も受信順に返す。1 本の request stream 上で
    完結する応答のため Request ID を運ばない (§9.5)。FILL_PARAMETERS を含む REQUEST_UPDATE は
    coalescing せず 1 通ずつ適用する (§9.5 / §9.19.15)
- FETCH / FETCH_OK (FETCH への REQUEST_OK の別名であり、専用のワイヤメッセージはない。旧 FETCH_OK の Type `0x18` は予約値として拒否する)
  - 単一形式のみ (range は LOCATION_FILTER で指定、Standalone / Joining の種別とメッセージ内 Start / End Location は廃止済み)
  - Group Order が Descending (0x02) のときは `FetchStreamDecoder::new_with_group_order` に 0x02 を渡す必要があり、ギャップの意味解釈 (非存在 / 不明の区別、末尾ギャップの FIN 判定) はアプリ責務
  - 相対 Location Filter (Location Filter Type 0x01 / 0x05) を含む FETCH は受信時に REQUEST_ERROR の INVALID_RANGE (`0x11`) で拒否し、送信時は送出前に拒否する (§3.2 / §9.19.9)
  - 未公開トラックへの FETCH は、publisher 役 subscription があり Largest Object が未観測なら
    REQUEST_ERROR の INVALID_RANGE で自動拒否する。publisher 役 subscription が無いトラックは Pending で受理し、
    アプリが §3.2 に従って REQUEST_ERROR(INVALID_RANGE) または `send_fetch_ok` で応答する (キャッシュ / relay 応答の契約)
- TRACK_STATUS (subscriber 側の送信と応答受信、publisher 側の受信と応答送信の両方。受信側は subscription state も Track Alias も作らない)
  - TRACK_STATUS_OK の EXPIRES は同じ Track の SUBSCRIBE_OK で提示される見込みの購読期限であり、要求自体の期限ではない。
    単発要求のため期限タイマーは起動せず、`TrackStatusEntry::expires_ms` で参照する (FIN と破棄の条件は EXPIRES の有無で変わらない)
  - TRACK_STATUS_OK の Track Properties は INCLUDE_PROPERTIES=0 でも MSF_COMPRESSION と
    IMMUTABLE_PROPERTIES を残し、他の Track Property だけを空化する (SUBSCRIBE_OK / PUBLISH /
    FETCH_OK と同じ。§9.12 が SUBSCRIBE_OK と同じ Track Properties を返すと定め、§9.19.22 の
    空化は SHOULD、draft-ietf-moq-msf-02 §12.1.1 の MSF_COMPRESSION は MUST include であるため)

## Data stream / Datagram

- Subgroup Header (Subgroup ID mode 含む)
- Fetch Header
- Subgroup Object / Fetch Stream Object
- Fetch の End of Non-Existent Range / End of Unknown Range / End of Timed-Out Range / End of Gone Range マーカー
  (Group Order が Descending (0x02) のときは Group 降順 / 同 Group 内 Object ID 昇順でデルタを解決する。
  End of Range (0x8C / 0x10C / 0x20C / 0x40C) の Group ID / Object ID は FETCH_HEADER 直後の最初の entry だけが
  絶対値で、後続は直前の値との delta を Group Order に従って解決する。Group ID Delta が 0 なら Object ID は
  直前の Object ID + Object ID Delta + 1、非ゼロなら Object ID Delta が新しい Group の絶対 Object ID になる
  (§11.4.2.1))
  - Gone は元の publisher が再配送できないが存在自体は否定しない状態であり (draft-ietf-moq-transport-23 §2.1.2)、Non-Existent (存在しないと確定した状態) とは区別する
- Object Datagram
- Object の Delivery Mode (Subgroup / Datagram) を Object 単位で追跡し、重複 Object の Malformed 検出 (§12.1 の条件 7) に使う。送信側の強制は行わない
- Malformed Track (§12.1) の検出は条件 1〜10 に対応する。同じ Subgroup の Publisher Priority の不一致 (条件 1)、
  Subgroup / Group / Track の最終 Object より後ろの Object (条件 2〜5)、重複 Object の Payload / Immutable Properties の
  不一致 (条件 6)、Delivery Mode の不一致 (条件 7)、サポートする Property のスコープ外受信 (条件 8)、
  複数を許さない Property の重複 (条件 9)、不存在と記録した Object の受信と受信済み Object の不存在通知 (条件 10) を
  検出する。検出時は同じ Track の購読を取消し、アプリへ `MalformedTrack` を通知する (送信側の強制は行わない)
- Object Status (Normal / End of Group / End of Track)
- Object Properties
- Padding (stream / datagram、stream 側は読み捨て)
- Type Flags の未知 set bit は INVALID_STREAM_HEADER (`0x200`) として拒否する。Object Status の
  未知値と非 Normal Status への Properties は INVALID_OBJECT_STATUS (`0x202`)、Object の
  復号失敗は MALFORMED_OBJECT (`0x201`)、シリアライズ途中の FIN は TRUNCATED_OBJECT (`0x203`)

## Setup Options

- `PATH`
- `AUTHORIZATION_TOKEN`
- `MAX_AUTH_TOKEN_CACHE_SIZE`
- `AUTHORITY`
- `MOQT_IMPLEMENTATION`
- `MAX_REQUEST_UPDATES`
- `MAX_FILTER_RANGES`
- `MAX_CONTROL_MESSAGE_SIZE` (受信上限と peer へ提示する送信上限。省略時の既定値と最小値は 65535)

## Message Parameters

- Authorization Token
- Object Delivery Timeout (起点は last header byte)
- Subgroup Delivery Timeout
- Expires (すべての OK 応答で受理する。TRACK_STATUS_OK の値は仮の購読期限であり期限タイマーを起動しない。
  FETCH_OK の値は `Fetch::expires_ms` と `FetchOkReceived.expires_ms`、TRACK_STATUS_OK は受信した値を `TrackStatusEntry::expires_ms` で参照できる)
- Fill Timeout
- Fill Parameters (FILL_PARAMETERS は「Number of Parameters (vi64) + その個数の Parameters」で符号化し、
  外側の byte length ではない。内側は FILL_PARAMETERS を再帰させず、§9.19.15 の許可型に限る。
  fill fetch stream に対応する)
- Paused / Unpaused (旧 FORWARD を置き換えた PAUSED。Type `0x11`、0 = unpaused / 1 = paused、既定 0)
- Group Order
- Include Properties (0 のとき OK 応答と resulting PUBLISH の Track Properties を空化する。
  MSF_COMPRESSION と IMMUTABLE_PROPERTIES は draft-ietf-moq-msf-02 §12.1.1 の MUST include を
  優先して残す。SUBSCRIBE_OK / PUBLISH / FETCH_OK / TRACK_STATUS_OK が対象)
- Largest Object (SUBSCRIBE_OK / PUBLISH / 購読と FETCH の REQUEST_UPDATE_OK / TRACK_STATUS_OK / PUBLISH_STATE_NOTIFY では
  session 層が Track 単位で自動補完する。自動補完は利用者指定値と観測最大の大きい方を載せ、指定値を下げない。
  観測値は publisher 役 subscription の送信記録に限られ、FETCH 応答で送った Object は含まれない。
  自側が publish した最大は publisher 役 subscription を forget した後も保持する。
  FETCH_OK は要求範囲と Largest Object から応答範囲の終端を導出し、Largest Object が要求範囲内なら
  LARGEST_OBJECT を載せて応答をそこへ切り詰め、範囲外なら取り除く。要求が End を省略している場合の End は
  Largest Object なので、自前のキャッシュから Largest Object を把握している利用者は `send_fetch_ok` に渡す)
- Location Filter (range を LOCATION_FILTER で指定。§9.19.9 の Location Filter Type ごとに後続フィールドが決まる符号化で、Type 0x00 (None) と 0x05 (Next Object) を区別する)
  - publisher の送信側は subscription に加え、FETCH 応答と fill fetch stream の Object Location を
    要求範囲 (FETCH_OK の応答範囲の終端を含む) で検証する (`send_fetch_object` が範囲外を
    `LocalFilterMismatch` で拒否する)。End of Range は Object ではないため `send_fetch_end_of_range`
    を使い、Location 検証の対象外とする。
  - FETCH 応答に対する Range Filters (§3.3.2 の Subgroup / Object ID / Priority / Object Property) は
    `send_fetch_object_with_context` が Subgroup ID / Publisher Priority / Object Properties の
    文脈付きで評価し、通らない Object を `LocalFilterMismatch` で拒否する (§3.3.3 の MUST)。
    文脈を渡さない `send_fetch_object` は Subgroup ID なし、既定 Priority、Properties なしとして
    同じ判定を行う
- New Group Request
- Range Filters (Subgroup / ObjectID / Priority / Object Property / Track Property)
  - codec と MAX_FILTER_RANGES / 重複 / 構造の検証
  - session 層で Object の forward 判定 (`object_passes_filters` / `header_passes_filters`)
  - TRACK_PROPERTY_FILTER は SUBSCRIBE_TRACKS の Track 選別に使える
    (`MessageParameters::track_property_filter_passes`)。draft-23 §3.6.1 (Filtering
    SUBSCRIBE_TRACKS) / §3.6.2 (Parameters on SUBSCRIBE_TRACKS) に従う
- Subscribe Tracks ID (PUBLISH のみ。SUBSCRIBE_TRACKS の Request ID を相関情報として `Subscription`
  に保持する。対応する SUBSCRIBE_TRACKS を自側が送っていれば、prefix との一致、同じ track の
  重複 PUBLISH、PUBLISH_SKIPPED 後の PUBLISH を検証する。対応する要求が無い PUBLISH は、従来
  どおり値を保持するだけで通常の検証と受理判断へ進む。`resulting_publish_parameters` は
  this ID を引き継がない)
- Subscriber Priority
- Track Namespace Prefix

## Track Properties

- `OBJECT_DELIVERY_TIMEOUT`
- `SUBGROUP_DELIVERY_TIMEOUT`
- `MAX_CACHE_DURATION`
- `DEFAULT_PUBLISHER_PRIORITY`
- `DEFAULT_PUBLISHER_GROUP_ORDER`
- `DYNAMIC_GROUPS`
- `IMMUTABLE_PROPERTIES` (入れ子の検証と統合検索対応)

## Object Properties

- `OBJECT_DELIVERY_TIMEOUT`
- `SUBGROUP_DELIVERY_TIMEOUT`
- `IMMUTABLE_PROPERTIES`
- `PRIOR_GROUP_ID_GAP`
- `PRIOR_OBJECT_ID_GAP`

## その他

- GREASE 値の生成と判定 (`grease::{generate / is_grease}`)
- Namespace / Track Name のシリアライズ表現とパース (`name::{parse_name / parse_name_with_percent_encoding / serialize_name / parse_namespace / serialize_namespace / parse_track_name / serialize_track_name}`)
- 空 (0 バイト長) の Track Name を拒否する (§2.4.1。`.session` の旧例外は draft から削除済み)
- `NEW_GROUP_REQUEST` は `DYNAMIC_GROUPS` を受信していなくても受理する (§3.5.1 / §9.19.19)
- Subgroup 再オープン禁止の検証 (`subgroup_tracker::SubgroupTracker`)
- 到着の揺らぎと実出力の先行量からの再生予算、鳴らす時刻の決定、A/V 同期の遅延制御、音声と映像の共通の時間軸、表示時刻に合わせたフレームの選択、時間圧縮 / 伸長と欠落の補間 (`playout::{timeline, scheduler, buffer, stretch, expansion, predictor, gap, splice_fade, resample, timing, catch_up, publish_catch_up}`)
- メディア時刻の Unix epoch の壁時計への換算 (`media_clock::WallClockMapper`)
- セッション終了 / REQUEST_ERROR / PUBLISH_DONE / Stream Reset のエラーコード (`error` モジュール)。
  セッション終了コードの分類は後述の「セッション終了コードの分類」を参照

## namespace 発見 / 告知

draft-ietf-moq-transport-23 §4 (Namespace Discovery) の 6 種を実装する。relay の forwarding
(§7) は実装しないが、これらは client / server の endpoint 同士でも使う request である。

| メッセージ | 型 | 送る側 | 受ける側 |
| --- | --- | --- | --- |
| `PUBLISH_NAMESPACE` | `0x06` | publisher | subscriber |
| `SUBSCRIBE_NAMESPACE` | `0x50` | subscriber | publisher |
| `SUBSCRIBE_TRACKS` | `0x51` | subscriber | publisher |
| `NAMESPACE` / `NAMESPACE_DONE` | `0x08` / `0x0E` | publisher | subscriber |
| `PUBLISH_SKIPPED` | `0x0F` | publisher | subscriber |

`NAMESPACE` / `NAMESPACE_DONE` / `PUBLISH_SKIPPED` は応答専用であり、request stream の先頭に
置くと `UNEXPECTED_MESSAGE` (`0x303`) でセッションを閉じる。§9 Table 5 に無い型も
`MessageError::InvalidMessageType` (セッション終了コードは `UNEXPECTED_MESSAGE`) で拒否する。

### API と状態

3 種の request は `Pending` → `Established` → `Terminated` の状態を持ち、
`Session::publish_namespace_request` / `namespace_subscription` / `track_subscription` で参照、
`forget_publish_namespace` / `forget_namespace_subscription` / `forget_track_subscription` で
回収する。要求の送信 API は `send_publish_namespace` / `send_subscribe_namespace` /
`send_subscribe_tracks` であり、REQUEST_OK を受けると `Established` になる。
応答側は `send_request_ok` / `send_request_error` で応答する。

応答 stream への送信は `send_namespace` / `send_namespace_done` / `send_publish_skipped` である。
受信側は `SessionEvent::NamespaceReceived` / `NamespaceDoneReceived` / `PublishSkippedReceived`
で完全な Track Namespace (prefix と suffix の結合) を受け取る。request stream の開始メッセージは
`SessionEvent::PublishNamespaceReceived` / `SubscribeNamespaceReceived` / `SubscribeTracksReceived`
でアプリへ渡す。

### 検証

- §9.19.1 (Parameter Scope): メッセージ型ごとに許可されないパラメータの受信は
  `INVALID_PARAMETER` (`0x305`) でセッションを閉じる。`PUBLISH_NAMESPACE` / `SUBSCRIBE_NAMESPACE` が
  許可するのは AUTHORIZATION_TOKEN のみ。`SUBSCRIBE_TRACKS` は §9.17 (SUBSCRIBE_TRACKS) が
  列挙する 14 種をそのまま採る。§3.6.2 (Parameters on SUBSCRIBE_TRACKS) は単一 Track の
  SUBSCRIBE にだけ意味を持つ RENDEZVOUS_TIMEOUT / NEW_GROUP_REQUEST を SUBSCRIBE_TRACKS に
  載せられないと定めるため、SUBSCRIBE の許可集合との和集合にはしない。`NAMESPACE` は §9.15 が
  許可パラメータを列挙しないため空集合として扱う
- §3.3.2 (Range Filters) / §9.1.6 (MAX FILTER RANGES): 重複と `MAX_FILTER_RANGES` 超過は
  `INVALID_FILTER` (`0x36`) でメッセージ単位に拒否する。SUBSCRIBE_TRACKS の
  `TRACK_PROPERTY_FILTER` は `MessageParameters::track_property_filter_passes` で Track
  Properties に対して評価できる
- §2.4.3 (Reserved Namespaces) / §6.5 (Session-Level Tracks and Namespaces): `.` 単独または
  `.session` の prefix への request は `DOES_NOT_EXIST` (`0x10`) でメッセージ単位に拒否する
- §4.2 (Subscribing to Namespaces): `NAMESPACE_DONE` を対応する `NAMESPACE` より先に受信したら
  `UNEXPECTED_MESSAGE` でセッションを閉じる
- §3.6.3 (Skipped Tracks) / §9.5.2 (Updating Namespace Subscriptions): `PUBLISH_SKIPPED` を
  送った (受けた) track への PUBLISH と、同じ SUBSCRIBE_TRACKS に対する同じ track の重複
  PUBLISH を `PROTOCOL_VIOLATION` で拒否する
- §9.5 (REQUEST_UPDATE): namespace 系 request の更新を実装する。許可パラメータは
  `PUBLISH_NAMESPACE` が AUTHORIZATION_TOKEN、`SUBSCRIBE_NAMESPACE` が
  AUTHORIZATION_TOKEN と TRACK_NAMESPACE_PREFIX、`SUBSCRIBE_TRACKS` が
  AUTHORIZATION_TOKEN / PAUSED / TRACK_PROPERTY_FILTER / TRACK_NAMESPACE_PREFIX である。
  prefix / PAUSED / filter / token の反映は Session が機械的に行い、成功時は
  REQUEST_UPDATE_OK を自動送出する。REQUEST_UPDATE_OK は EXPIRES と LARGEST_OBJECT を
  受理する (初回応答の EXPIRES だけの集合と区別する)。予約名前空間への prefix 更新は
  `DOES_NOT_EXIST` (`0x10`) で拒否し、bidi stream を閉じる (§9.5.1)
- §9.5.2: `SUBSCRIBE_NAMESPACE` / `SUBSCRIBE_TRACKS` は REQUEST_UPDATE の
  `TRACK_NAMESPACE_PREFIX` で prefix を更新できる。`SUBSCRIBE_NAMESPACE` では新しい prefix に
  一致しなくなった namespace を暗黙の `NAMESPACE_DONE` として通知する
- §9.5 (REQUEST_UPDATE) / §9.5.2 (Updating Namespace Subscriptions): `SUBSCRIBE_TRACKS` の
  更新を適用した publisher 側では `SessionEvent::SubscribeTracksUpdated` を発行し、適用済みの
  `track_namespace` と累積パラメータの現在値を通知する。peer の REQUEST_ERROR / RESET_STREAM /
  requester 側 peer FIN / GOAWAY timeout / Session が REQUEST_UPDATE を拒否して REQUEST_ERROR を
  送ったときは、publisher / subscriber の両方で `SessionEvent::SubscribeTracksTerminated` を
  1 回だけ発行する。アプリ自身の `forget_track_subscription` / `stop_sending` /
  `send_request_error` では発行しない
- §8.9 (Authorization Token Compression): Alias Type REGISTER のトークンは拒否する場合も
  token cache へ登録し (MUST)、(Token Type, Token Value) の重複は alias 解決後まで含めて判定し
  `REQUEST_ERROR` の `MALFORMED_AUTH_TOKEN` でメッセージ単位に拒否する

`RENDEZVOUS_TIMEOUT` (`0x04`) は §9.19.6 (RENDEZVOUS TIMEOUT Parameter) と §16.7 (Message
Parameters) の Table 14 に定義済みのため、SUBSCRIBE への出現は受理する。本ライブラリは値を
解釈せず、`Subscription` にも保持しない。アプリは decode 済みの `MessageParameters` から読める。
SUBSCRIBE_TRACKS へは載せられない (§3.6.2) ため、受信すると `INVALID_PARAMETER` でセッションを
閉じる。`NEW_GROUP_REQUEST` (`0x32`) も同じ扱いである (§9.19.19)。

## モジュール構成

| モジュール | 概要 |
| --- | --- |
| `c4m` | C4M (CAT / CWT) のトークン発行 / 検証、bearer の接続束縛、`moqt` クレームの認可 |
| `c4m::cat` | CAT のクレーム / トークン / 発行ビルダー / bearer 検証 |
| `c4m::cbor` | CBOR (RFC 8949) の encode / decode |
| `c4m::cose` | COSE (RFC 9052) の構造とアルゴリズム定義 |
| `c4m::crypto` | 署名 / 検証 / ハッシュの trait と鍵表現 (aws-lc-rs 実装は feature) |
| `c4m::jwk` | JWK (RFC 7517) と JWK サムプリント (RFC 7638) |
| `c4m::jwt` | JWS compact (RFC 7515) の JWT (旧 JWT 形式の DPoP proof 用) |
| `c4m::dpop` | DPoP proof の検証と発行。旧 JWT 形式と draft-02 §4.2 の CWT 形式 |
| `audio_clock` | 受信音声の時計の傾きとオフセットの推定 |
| `decoder` | バッファ付きインクリメンタル制御メッセージデコーダー |
| `group_switch_gate` | 前の Group の stream が開いている間、次の Group の映像 Object を保留する判定 |
| `media_clock` | TIMESTAMP と受信側の時計を結ぶ基準時刻の推定 |
| `error` | コーデックエラー型とセッション終了 / REQUEST_ERROR / PUBLISH_DONE / Stream Reset の各コード、PUBLISH_DONE の分類、data stream 復号エラーの終了コード |
| `fetch_cache` | publish 済み Object の保持と FETCH 応答の計画 (End of Range、evict 済みの不明扱い) |
| `grease` | GREASE 値の生成と判定ユーティリティ |
| `loc` | LOC Properties の encode / decode、表示時刻の換算、キーフレーム判定、映像 / 音声 Object の組み立て |
| `loc::audio_config` | OpusHead (RFC 7845 §5.1) の構築とパース |
| `message` | 制御メッセージ、`TrackNamespace`、`Location` |
| `message_parameter` | Message Parameters と `AUTHORIZATION_TOKEN`、SUBSCRIBE / FETCH の定石パラメータ |
| `msf` | MSF Catalog / Timeline / URI の encode / decode |
| `msf::catalog_builder` | publisher 側のカタログ組み立て |
| `msf::compression` | Track / Object の MSF_COMPRESSION の解決と併用の拒否 |
| `msf::group` | 映像 Group の境界 (GOP / `NEW_GROUP_REQUEST`) と Group ID の採番 |
| `msf::receiver` | 受信したカタログ Object の適用状態 |
| `msf::selection` | カタログから購読する track を選ぶ規則 |
| `msf::variant` | multi-variant track switching の packaging 検証と切替判定 |
| `name` | Namespace / Track Name のシリアライズ表現とパース (`parse_name` / `parse_name_with_percent_encoding` / `serialize_name` / `parse_namespace` / `serialize_namespace` / `parse_track_name` / `serialize_track_name`) |
| `object_properties` | Object-scoped Properties と `IMMUTABLE_PROPERTIES` 補助デコーダー |
| `pending_subgroup_buffer` | 未到着の Subgroup より前の Object を保留するバッファ |
| `parameter` | SETUP Options の encode / decode と client の SETUP 構築 |
| `playout` | 到着の揺らぎと実出力の先行量からの再生予算、鳴らす時刻の計画と確定、A/V 同期の遅延制御、音声と映像の共通の時間軸、表示時刻に合わせたフレームの選択、時間圧縮・伸長と欠落の補間、帯域制限のレート変換 |
| `session` | 1 本の `MOQT Transport Session` に閉じた sans I/O な状態機械で、control plane に加えて request stream / data stream / datagram の state も扱う |
| `stream` | data stream ヘッダ、`SubgroupStreamDecoder`、`FetchStreamDecoder`、`FetchStreamEncoder`、`SubgroupWriteState` |
| `subgroup_tracker` | Subgroup 再オープン禁止の検証ユーティリティ |
| `track_properties` | Track Properties の encode / decode |
| `video_decode_order` | 映像 Object の復号順と表示順の管理 |
| `video_object_reorder` | object モードの映像 Object の順序回復 (欠けは期限と容量の範囲でだけ待つ) |
| `varint` | 可変長整数 (vi64) の encode / decode |
| `moqt_uri` | `moqt://` URI と MSF fragment のパース、`ServerUrl`、`cat` トークンの抽出 |

内部専用の `kvp` モジュール (delta-key 骨格) は公開 API ではありません。

## アーキテクチャ

| 層 | 主なモジュール | 概要 |
| --- | --- | --- |
| Codec / helper | `varint`, `message`, `name`, `message_parameter`, `parameter`, `decoder`, `stream`, `loc`, `msf`, `object_properties`, `track_properties`, `grease`, `playout`, `media_clock`, `error`, `c4m`, `fetch_cache`, `moqt_uri` | ワイヤ形式の encode / decode と検証、再生制御の純粋な処理、FETCH 応答の計画 |
| Stateful helper | `subgroup_tracker`, `session::auth_token_cache::AuthTokenCache`, `session::request_id::RequestIdGenerator`, `session::request_id::RequestIdTracker` | セッション実装で使う状態付き補助コンポーネント |
| Session | `session` | 1 本の `MOQT Transport Session` に閉じた endpoint-local な protocol state を管理する |

`session` は SETUP と Request ID 管理に加えて、SUBSCRIBE / PUBLISH / FETCH / TRACK_STATUS と
namespace 系 (PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS) の bidi request stream を扱います。
uni data stream と datagram の送受信 state も扱います。
REQUEST_UPDATE / PUBLISH_DONE / STOP_SENDING、FETCH、GOAWAY ハンドシェイクと drain、delivery timeout などの deadline 管理 (`tick` 駆動) も行います。
namespace 発見 / 告知のプロトコルメッセージ (PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS /
NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED) は `session` が扱います。一方で I/O、非同期処理、
MoQ リレーが担う forwarding は含みません。

## セッション終了コードの分類

draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) / §16.12.1
(Session Termination Error Codes) のコードを `error` モジュールで定義し、違反の原因を失わない
最も具体的なコードで `Session` を閉じる。汎用の `PROTOCOL_VIOLATION` (`0x3`) は、より具体的な
コードが定められていない違反にだけ使う。

| コード | 定数 | 主な発生源 |
| --- | --- | --- |
| `0x6` | `SESSION_MALFORMED_KEY_VALUE` | KVP の Length/Value が型の定義と一致しない (§8.3) |
| `0x16` | `SESSION_MALFORMED_AUTH_TOKEN` | Authorization Token の構造が不正 (§8.9) |
| `0x200` | `SESSION_INVALID_STREAM_HEADER` | 未知のストリーム型 / データグラム型、不正な Type Flags (§6.4.1 / §11) |
| `0x201` | `SESSION_MALFORMED_OBJECT` | Object の直列化を復号できない (§11.4.1 / §11.4.2.2) |
| `0x202` | `SESSION_INVALID_OBJECT_STATUS` | 未知の Object Status、非 Normal Status への Properties (§11.1.1 / §11.1.2) |
| `0x203` | `SESSION_TRUNCATED_OBJECT` | シリアライズ途中の Object での FIN (§11.3) |
| `0x300` | `SESSION_MALFORMED_MESSAGE` | 制御メッセージを解析できない、本文長が Length と一致しない (§9) |
| `0x301` | `SESSION_INVALID_FIELD` | 制御メッセージは解析できたがフィールド値が許容範囲外 (§9.3) |
| `0x302` | `SESSION_INVALID_TRACK_NAMESPACE` | 空の Track Namespace Field、32 超のフィールド (§8.7) |
| `0x303` | `SESSION_UNEXPECTED_MESSAGE` | 未知のメッセージ型、誤ったストリーム、順序違反、重複応答 (§6.3 / §9) |
| `0x304` | `SESSION_ROLE_VIOLATION` | peer の role では送れないメッセージ / フィールド (§9.1.4 / §9.2 / §9.4.2.1) |
| `0x305` | `SESSION_INVALID_PARAMETER` | Message Parameter の未知・重複・不許可・値域外 (§9.19) |
| `0x306` | `SESSION_CLOSED_CONTROL_STREAM` | 制御ストリームの閉鎖 (§6.3) |
| `0x400` | `SESSION_DELTA_ENCODING_OVERFLOW` | デルタエンコーディングの復号結果が u64 の範囲外 (§8.3 / §9.19 / §11) |
| `0x401` | `SESSION_FIELD_LENGTH_EXCEEDED` | フィールド / 構造が最大長を超える (§8.3 / §8.7 / §9) |

長さ超過とデルタ溢出は他の分類より優先する (§12.2 の "When more than one code applies, an
endpoint uses DELTA_ENCODING_OVERFLOW or FIELD_LENGTH_EXCEEDED in preference to the other
codes.")。各 codec は長さと溢出を他の検証より先に判定する。

未知の終了コードは `normalize_session_termination_code` が `INTERNAL_ERROR` (`0x1`) に正規化する
(§13 (Grease))。定義済みコードは正規化で変化しない。

## 要求、配送終了、stream reset のエラーコード

draft-ietf-moq-transport-23 §12.3 (Request Error Codes) / §16.12.2 (REQUEST_ERROR Codes)、
§12.4 (Publish Done Codes) / §16.12.3 (PUBLISH_DONE Codes)、§12.5 (Stream Reset Error Codes) /
§16.12.4 (Stream Reset Error Codes) のコードを `error` モジュールで定数として定義する
(`REQUEST_*` / `PUBLISH_DONE_*` / `STREAM_*`)。

- REQUEST_ERROR は `UNAVAILABLE` (`0x0A`、`REQUEST_UNAVAILABLE`) を持つ。応答側が現時点では
  要求を満たせないが後で満たせる可能性があることを表し、Retry Interval で再試行可能な時刻を
  示す (§12.3)
- PUBLISH_DONE は `EXPIRED_AUTH_TOKEN` (`0x7`、`PUBLISH_DONE_EXPIRED_AUTH_TOKEN`) を持つ。
  購読を認可したトークンの有効期限が切れたために購読を終える場合、publisher は本コードを
  `send_publish_done` に渡す (§9.9 の SHOULD、§12.4)
- Stream Reset は `EXPIRED_AUTH_TOKEN` (`0x7`、`STREAM_EXPIRED_AUTH_TOKEN`) を持ち、
  `DataStreamResetReason::ExpiredAuthToken` から選べる (§12.5)
- draft-23 は REQUEST_ERROR の `PREFIX_OVERLAP` (`0x30`) と Stream Reset の
  `UNKNOWN_OBJECT_STATUS` (`0x6`) をレジストリから削除した。どちらも既知コードとして定義せず、
  受信した場合は §13 (Grease) の未知コード規則に従って `normalize_request_error_code` /
  `normalize_stream_reset_code` がそれぞれの `INTERNAL_ERROR` に正規化する
- `DataStreamResetReason` は Stream Reset Error Code を型で固定する公開 enum であり、
  削除された `UNKNOWN_OBJECT_STATUS` に対応する variant を持たない

未知コードの正規化は文脈ごとの関数 (`normalize_request_error_code` /
`normalize_publish_done_code` / `normalize_stream_reset_code`) が担う。§13 (Grease) の
"Receipt of an unknown error code in any error context (Session Termination, REQUEST_ERROR,
PUBLISH_DONE, or Data Stream Reset) MUST be treated as equivalent to INTERNAL_ERROR for that
context." に従い、既知コードはそのまま返し、未知コードはその文脈の `INTERNAL_ERROR` を返す。

FETCH 応答で Object の status を判定できない場合は stream を reset せず、対象範囲を
End of Unknown Range (`0x10C`、§11.4.2 (End of Range)) で示して残りの既知 Object の配送を
続ける (§3.2.2 (Gaps in a Fetch Stream))。subscriber は End of Unknown Range の entry を
受理した後も同じ stream から後続の既知 Object を受け取る。

## GOAWAY によるセッション移行

`Session` は GOAWAY を移行の合図として扱い、接続の張り替え自体は I/O 層とアプリに任せます (Sans-I/O)。仕様と実装の責務は次のとおりです。

- 受信側: `GoawayReceived { new_session_uri, timeout, on_request_stream }` を発行し、`peer_goaway()` でも同じ情報を参照できます。control stream の GOAWAY は session 全体、request stream の GOAWAY は当該 request だけが対象です (`on_request_stream`)。control GOAWAY の受信後、自側からの
  新規 SUBSCRIBE / PUBLISH / FETCH / TRACK_STATUS と namespace 系 (PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE /
  SUBSCRIBE_TRACKS) は `SendRequestError::PeerGoawayReceived` で拒否されます (draft-ietf-moq-transport-23 §9.2 の SHOULD NOT)。
- 送信側: `send_goaway` / `send_goaway_on_request_stream` で送ります。client は空の New Session URI を送る MUST、URI は 8192 バイト以下です。二重受信は `UNEXPECTED_MESSAGE` (`0x303`)、client からの非空 URI は `ROLE_VIOLATION` (`0x304`)、8192 バイト超は `FIELD_LENGTH_EXCEEDED` (`0x401`) です。`tick(now_ms)` が期限を進め、
  open request が残ったまま期限を過ぎると `CloseSession(GOAWAY_TIMEOUT)` を積みます (control stream)。request stream の GOAWAY は期限で当該 request stream を `GOING_AWAY` で reset します。
- request stream の GOAWAY の role: 送れるのは request の receiver だけです (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "Only the receiver of a request can send GOAWAY on its request stream.")。
  request の sender (initiator) が `send_goaway_on_request_stream` を呼ぶと `PROTOCOL_VIOLATION` (`0x3`) で拒否し、イベントも期限 state も作りません。自側 state に request が無い場合も
  追跡中の request が必要なため同じく拒否します。受信側では、追跡中の request は request 種別ごとの role 判定を維持し、追跡中でない request は Request ID の偶奇 (client は偶数、server は奇数) と自側 role から receiver を判定します。自側が receiver (応答側) のときに sender から GOAWAY を受け取ると、
  同節の "If the receiver of a request receives a GOAWAY on that request stream, it MUST close the session with a PROTOCOL_VIOLATION." に従って
  `PROTOCOL_VIOLATION` でセッションを閉じます。sender が receiver から受け取る GOAWAY は正当であり、`GoawayReceived { on_request_stream: Some(..) }` で通知します。
- drain 完了: 自側が control GOAWAY を送ったあと、open な購読 / FETCH / TRACK_STATUS が無くなると `GoawayDrainReady` を 1 回発行します (`goaway_drain_ready()` でも参照可能)。namespace 系 request と未送信の `PUBLISH_DONE` は blocker に含めない (既知 issue 0503)。アプリはこの時点で NO_ERROR で閉じるのが RECOMMENDED です (§6.6.1)。期限まで待つ必要はありません。
- example の client は受信した control GOAWAY で新 session をバックグラウンドで確立し、期限付きで
  再試行しながら購読 / 配信を張り直してから旧 session を NO_ERROR で閉じます。subscriber は
  移行中に届いた catalog を fill fetch stream から `MsfCatalogReceiver` へ適用し、音声は最後に受信した
  Location から再開します。publisher は移行先の cat パラメータが変わったとき catalog の authInfo を
  再構築します。request stream の GOAWAY は session を維持し、空 URI (subscriber は現在と同じ
  URL を含む) なら当該 request を再発行します。非空 URI で現在の URL と異なる場合は、移行対象の
  request だけを専用タスクで確立した side session で受信 / 送信し、旧 session は他の request と
  data plane の処理を続けます。subscriber は catalog / video / audio の SUBSCRIBE、publisher は
  video / audio / catalog の PUBLISH を移行できます。New Session URI が空なら現在の URI を
  再利用します。認可トークンは同一 origin のときだけ引き継ぎます。別 origin へ送ると credential の漏洩になるためで、
  移行先ではトークンを再取得します (実装側の設計。再取得は draft-ietf-moq-msf-02 §11.5.4 (Authorization Failures) の対象)。

送信側の運用手順:

1. 移行先 (New Session URI) を受け付けられる状態にしてから GOAWAY を送る。
2. 新規 request は GOING_AWAY で拒否しつつ、既存の購読 / 配信は継続する。
3. `GoawayDrainReady` または `goaway_drain_ready()` を観測したら NO_ERROR で閉じる。
4. 期限内に drain できない場合は `GOAWAY_TIMEOUT` で閉じる (Session が `tick` で発行する `CloseSession` に従う)。
