---
name: shiguredo-moqt
description: "時雨堂の Sans I/O MOQT ライブラリ shiguredo_moqt の機能 / API リファレンス。draft-ietf-moq-transport-23 の制御メッセージ / セッション状態機械、data stream / datagram、LOC / MSF / CMSF / LOCMAF の codec、C4M (CAT / CWT) の認可トークン、音声の再生補助 (playout: 到着の揺らぎと実出力の先行量からの再生予算、鳴らす時刻、A/V 同期、共通の時間軸、時間圧縮/伸長、欠落の補間)、encode / decode やセッション駆動の実装に関する質問時に使用。"
---

# shiguredo_moqt

draft-ietf-moq-transport-23 に基づく Sans I/O / no_std な Media over QUIC Transport (MOQT) ライブラリ。

## 特徴

- **Sans I/O**: I/O を完全に分離。Tokio / async-std / 同期 I/O など任意の環境で使用可能
- **no_std 対応**: `alloc` のみ必要 (`std` 非依存)
- **依存は 6 つのみ**: `bytes` / `hashbrown` / `libm` / `noflate` / `nojson` / `base64ct` (暗号処理は optional feature `aws-lc-rs`)
- **Session 状態機械**: 1 本の Transport Session に閉じた endpoint-local な状態管理
- **インクリメンタルデコード**: フレーム境界に依存せず受信バッファに蓄積しながらデコード
- **音声の再生補助**: 到着の揺らぎと実出力の先行量からの再生予算、鳴らす時刻の決定、A/V 同期の遅延制御、時間圧縮 / 伸長と欠落の補間 (no_std / Sans I/O)
- **対応仕様**: MOQT `draft-23` / LOC `draft-05` / MSF `draft-02` / CMSF `draft-02` / LOCMAF `draft-02` / C4M `draft-02`

## バージョン情報

- crate 名: `shiguredo_moqt`
- バージョン: 2026.0.0
- Rust Edition: 2024
- 最小 Rust バージョン: 1.95
- ライセンス: Apache-2.0

**重要**: このライブラリは re-export を行わない。型は定義元モジュールから直接 import すること。

```rust
// OK
use shiguredo_moqt::session::core::Session;
use shiguredo_moqt::session::types::{SessionEvent, Transport};
use shiguredo_moqt::stream::subgroup::SubgroupHeader;
use shiguredo_moqt::message::common::TrackNamespace;

// NG (re-export は存在しない)
use shiguredo_moqt::session::Session;
use shiguredo_moqt::stream::SubgroupHeader;
```

## モジュール構成

| モジュール | 役割 |
| --- | --- |
| `message` | 制御メッセージ。`message::common` に `TrackNamespace` / `Location` |
| `message_parameter` | Message Parameters |
| `parameter` | SETUP Options |
| `decoder` | `MessageDecoder` (制御メッセージのインクリメンタルデコード) |
| `stream` | data stream / datagram のヘッダとデコーダ / エンコーダ |
| `session` | `session::core::Session` 状態機械 |
| `loc` | LOC Properties、表示時刻の換算、映像 / 音声 Object の組み立て |
| `loc::audio_config` | OpusHead (RFC 7845 §5.1) |
| `locmaf` | LOCMAF の Object codec と正規化再構成 |
| `object_properties` | Object-scoped Properties |
| `track_properties` | Track Properties |
| `msf` | MSF / CMSF Catalog / Timeline / URI |
| `msf::catalog_builder` | publisher 側のカタログ組み立て |
| `msf::compression` | MSF_COMPRESSION の解決 |
| `msf::group` | Group の境界と Group ID の採番 |
| `msf::receiver` | 受信したカタログ Object の適用状態 |
| `msf::selection` | 購読する track の選択 |
| `msf::variant` | multi-variant track switching |
| `c4m` | C4M (CAT / CWT) のトークン発行 / 検証と `moqt` クレームの認可 |
| `c4m::cbor` / `c4m::cose` / `c4m::crypto` | CBOR / COSE のコーデックと暗号 trait |
| `c4m::cat` / `c4m::jwk` / `c4m::jwt` / `c4m::dpop` | CAT / JWK / JWT / DPoP proof |
| `varint` | 可変長整数 (vi64) |
| `name` | Namespace / Track Name の文字列表現 |
| `grease` | GREASE 値の生成・判定 |
| `subgroup_tracker` | Subgroup 再オープン禁止の検証 |
| `audio_clock` | 受信音声の時計の傾斜とオフセットの推定 |
| `group_switch_gate` | 前の Group の stream が開いている間、次の Group の映像 Object を保留する判定 |
| `media_clock` | TIMESTAMP と受信側の時計を結ぶ基準時刻の推定 |
| `pending_subgroup_buffer` | 未到着の Subgroup より前の Object を保留するバッファ |
| `video_decode_order` | 映像 Object の復号順と表示順の管理 |
| `video_object_reorder` | object モードの映像 Object の順序回復 (欠けは期限と容量の範囲でだけ待つ) |
| `playout` | 到着の揺らぎと実出力の先行量からの再生予算、鳴らす時刻の決定、A/V 同期、共通の時間軸、時間圧縮 / 伸長と欠落の補間 |
| `error` | エラー型とエラーコード定数、PUBLISH_DONE の分類 |
| `fetch_cache` | publish 済み Object の保持と FETCH 応答の計画 |
| `moqt_uri` | `moqt://` URI のパース |

## クイックスタート

### 制御メッセージの encode / decode

```rust,no_run
use shiguredo_moqt::error::MessageError;
use shiguredo_moqt::message::{ControlMessage, Setup};
use shiguredo_moqt::parameter::{DEFAULT_MAX_CONTROL_MESSAGE_SIZE, SetupOptions};

fn main() -> Result<(), MessageError> {
    let msg = ControlMessage::Setup(Setup {
        options: SetupOptions::new(),
    });
    // peer の SETUP 受信前は既定値 (65535) が送信上限になる
    let bytes = msg.encode(DEFAULT_MAX_CONTROL_MESSAGE_SIZE)?;

    let (decoded, consumed) = ControlMessage::decode(&bytes)?;
    let _ = (decoded, consumed);
    Ok(())
}
```

### セッション

```rust,no_run
use shiguredo_moqt::parameter::SetupOptions;
use shiguredo_moqt::session::core::Session;
use shiguredo_moqt::session::types::{SessionError, SessionEvent, Transport};

fn main() -> Result<(), SessionError> {
    let mut session = Session::new_client(Transport::Quic, SetupOptions::new())?;
    while let Some(event) = session.poll_event() {
        match event {
            SessionEvent::SendControl(msg) => {
                // 制御ストリームへ msg.encode(peer の MAX_CONTROL_MESSAGE_SIZE)? を書き出す
                let _ = msg;
            }
            SessionEvent::Established => {
                // 両側の SETUP が完了
            }
            SessionEvent::CloseSession(e) => {
                // QUIC CONNECTION_CLOSE 等で接続を閉じる
                let _ = e;
            }
            _ => {}
        }
    }
    Ok(())
}
```

## 制御メッセージ (`message`)

```rust
fn encode(&self, max_control_message_size: u64) -> Result<Vec<u8>, MessageError>
fn decode(buf: &[u8]) -> Result<(ControlMessage, usize), MessageError>
```

`Type (vi64) | Length (vi64) | Message Body` 形式。`decode` は `(メッセージ, 消費バイト数)` を返す。
`encode` は peer の `MAX_CONTROL_MESSAGE_SIZE` を超える本文を書き出す前に拒否する
(draft-ietf-moq-transport-23 §9)。

主な variant:

| variant | 用途 |
| --- | --- |
| `Setup(Setup)` | セッション確立 |
| `Goaway(Goaway)` | セッション終了通知 |
| `RequestOk` / `RequestError` | 共通応答 (PUBLISH への PUBLISH_OK は `RequestOk` の別名)。`RequestError` は Error Details (REDIRECT / UNSUPPORTED_PROPERTY Error Detail) を運ぶ |
| `Subscribe` / `SubscribeOk` | SUBSCRIBE |
| `Publish` / `PublishDone` | PUBLISH |
| `PublishStateNotify` | 状態通知 |
| `RequestUpdate` | 更新要求 |
| `Fetch` | FETCH (成功応答は `RequestOk` = FETCH_OK) |
| `TrackStatus` | TRACK_STATUS (送信側と受信側の両方) |
| `Unsupported` | 定義済みだが本ライブラリが扱わない型 (本体は生バイト列のまま保持) |

補助型:

```rust
use shiguredo_moqt::message::common::{Location, TrackNamespace};

// TrackNamespace: フィールド数 0〜32、空フィールド禁止、合計 4096 バイト以下
fn new(fields: Vec<Vec<u8>>) -> Result<TrackNamespace, MessageError>
fn fields(&self) -> &[Vec<u8>]
fn is_session_level(&self) -> bool
fn is_single_period(&self) -> bool
fn byte_length(&self) -> usize

// Location: group_id / object_id の公開フィールドを持つ。Copy / Ord
pub struct Location {
    pub group_id: u64,
    pub object_id: u64,
}

// ReasonPhrase: 1024 バイト超でエラー
fn new(s: impl Into<String>) -> Result<ReasonPhrase, MessageError>
fn as_str(&self) -> &str
```

## インクリメンタルデコード (`decoder`)

```rust
use shiguredo_moqt::decoder::MessageDecoder;
use shiguredo_moqt::parameter::DEFAULT_MAX_CONTROL_MESSAGE_SIZE;

// 自側が受信を許容する制御メッセージ長の上限を渡す
let mut decoder = MessageDecoder::new(DEFAULT_MAX_CONTROL_MESSAGE_SIZE);
decoder.push(&data);
if let Some(msg) = decoder.try_decode_message()? {
    // msg を Session::recv_control 等に渡す
}
```

```rust
fn new(max_control_message_size: u64) -> MessageDecoder
fn push(&mut self, data: &[u8])
fn try_decode_message(&mut self) -> Result<Option<ControlMessage>, MessageError>
fn try_decode_varint(&mut self) -> Result<Option<u64>, MessageError>
fn try_peek_varint(&self) -> Result<Option<u64>, MessageError>
```

- `Ok(Some)` = デコード成功 / バッファから消費済み (`try_peek_varint` は消費しない)
- `Ok(None)` = データ不足 (追加の `push` が必要)
- `Err` = デコードエラー

`try_peek_varint` は制御ストリーム先頭の varint を消費せずに読み、stream type として検証する。
制御ストリームの先頭 varint は SETUP メッセージの Type (`0x2F00`) が stream type を兼ねるため、
続く `try_decode_message` が同じ varint を SETUP の Type として読む。
`try_decode_varint` は data stream の先頭 stream type を消費しながら読む。

## セッション (`session`)

### 生成と基本操作

```rust
use shiguredo_moqt::parameter::SetupOptions;
use shiguredo_moqt::session::core::Session;
use shiguredo_moqt::session::types::Transport;

fn new_client(transport: Transport, options: SetupOptions) -> Result<Session, SessionError>
fn new_server(transport: Transport, options: SetupOptions) -> Result<Session, SessionError>
fn poll_event(&mut self) -> Option<SessionEvent>
fn tick(&mut self, now_ms: u64)
fn close(&mut self, code: u64, reason: impl Into<Cow<'static, str>>)
fn state(&self) -> SessionState
fn role(&self) -> Role
fn transport(&self) -> Transport
fn peer_goaway(&self) -> Option<&PeerGoawayInfo>
fn goaway_drain_snapshot(&self) -> GoawayDrainSnapshot
fn goaway_drain_ready(&self) -> bool
fn send_goaway(&mut self, new_session_uri: Vec<u8>, timeout: u64) -> Result<(), SessionError>
fn send_goaway_on_request_stream(
    &mut self,
    request_id: u64,
    new_session_uri: Vec<u8>,
    timeout: u64,
) -> Result<(), SessionError>
```

request stream 上の GOAWAY を送れるのは request の receiver だけである
(draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "Only the receiver of a request can send GOAWAY on
its request stream.")。request の sender (initiator) が `send_goaway_on_request_stream` を呼ぶと
`PROTOCOL_VIOLATION` (`0x3`) で拒否され、イベントも期限 state も残らない。自側 state に該当 request が
無い場合も receiver であることを確認できないため、同じく拒否する。受信側では、自側が receiver
(応答側) のときに sender から GOAWAY を受け取ると、同節の MUST に従って `PROTOCOL_VIOLATION` で
セッションを閉じる。sender が receiver から受け取る GOAWAY は正当であり、
`GoawayReceived { on_request_stream: Some(..) }` で通知する。request を破棄済みなどで sender /
receiver を判定できない場合は MUST の条件が成立しないため、閉じずに受理して通知する。

`tick(now_ms)` には単調増加ミリ秒時刻を渡す。control message / GOAWAY のセッション全体の
タイムアウトと data stream timeout を評価する。control message / GOAWAY と FETCH stream の
data stream timeout の満了時は `CloseSession` をキューへ積む。subgroup stream の data stream
timeout ではセッションを閉じず、当該 stream に `StopSendingDataStream { stream_id, error_code }` を積む
(draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の "it MAY send a STOP_SENDING on
that stream or terminate the subscription" に従い、購読は生かしたまま timeout した stream だけを止める。
§6.6 (Termination) は単一購読の条件をセッションエラーへ昇格させることを MAY で認めており、
クローズも仕様違反ではないが、他の購読への影響を避けるため STOP_SENDING を選ぶ)。
timeout 後に同じ stream へ届く Object / FIN / RESET_STREAM は `peer_alias_retention_ms` の
保持期間の間 no-op で吸収する。
あわせて subscription の delivery timeout は `ResetDataStream { error_code: STREAM_DELIVERY_TIMEOUT }` を積み、
alias tombstone / 破棄対象 stream id の保持期間は期限切れの片付けだけを行う。
request stream 上の GOAWAY の timeout はセッションを閉じず、
当該 request の `ResetRequestStream { error_code: STREAM_GOING_AWAY }` を積む。さらに期限到達時には、
まだ終端していない request を終端して `RequestTerminated { reason: GoawayTimeout }` を 1 回だけ積む
(reset 後は PUBLISH_DONE を送れないため)。既に終端済みの request には reset イベントだけを積む。
自側が control stream で GOAWAY を送信済みの場合、open request が無くなった時点
(`goaway_drain_ready() == true`) で `GoawayDrainReady` を 1 回だけ積む。受信側は
`peer_goaway()` で `new_session_uri` / `timeout` をいつでも参照でき、移行判断に使える。

タイマーと Auth Token:

```rust
fn control_message_timeout_ms(&self) -> Option<u64>
fn set_control_message_timeout_ms(&mut self, timeout_ms: Option<u64>)
fn data_stream_timeout_ms(&self) -> Option<u64>
fn set_data_stream_timeout_ms(&mut self, timeout_ms: Option<u64>)
fn peer_auth_token_cache(&self) -> &AuthTokenCache
fn peer_max_auth_token_cache_size(&self) -> u64
fn peer_alias_retention_ms(&self) -> u64
fn set_peer_alias_retention_ms(&mut self, retention_ms: u64)
fn local_max_control_message_size(&self) -> u64
fn peer_control_message_size_limit(&self) -> PeerControlMessageSizeLimit
```

### 利用者が match / 引数で使う enum

```rust
pub enum Transport { Quic, WebTransport, Qmux }
pub enum Role { Client, Server }
pub enum SessionState { LocalSetupSent, Established, Closing, Closed }
pub enum TrackRole { Publisher, Subscriber }
pub enum SubscriptionInitiator { Subscriber, Publisher }
pub enum SubscriptionState { Pending, Established, Terminated }
pub enum RequestKind { Subscribe, Publish, Fetch, TrackStatus }
pub enum RequestStreamEnd {
    Fin,
    Reset { error_code: u64, reliable_size: Option<u64> },
}
pub enum FetchState { Pending, Established, Terminated }
pub enum FetchHeaderAcceptance { Accepted, RequestNotRegistered }
pub enum TrackDataAcceptance { Accepted, UnknownTrackAlias, Discarded, FilteredOut }
pub enum DatagramAcceptance { Object(TrackDataAcceptance), Padding }
pub enum PeerControlMessageSizeLimit { BeforeSetup, Omitted, Advertised(u64) }
```

`DataStreamResetReason` は `fn error_code(self) -> u64` で対応する Stream Reset Error Code を取得できる。
draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes) は `UNKNOWN_OBJECT_STATUS` (`0x6`) を
定義しない。FETCH 応答で Object の status を判定できない場合は `send_fetch_end_of_range` で
End of Unknown Range (`0x10C`、§11.4.2 (End of Range)) を示したうえで残りの既知 Object を
`send_fetch_object` で送り続ける (§3.2.2 (Gaps in a Fetch Stream))。また、認可トークンの失効で
購読を終える場合は `send_publish_done` に `PUBLISH_DONE_EXPIRED_AUTH_TOKEN` (`0x7`) を渡す
(§9.9 (PUBLISH_DONE) の SHOULD)。

### `SessionEvent`

`poll_event()` が返すイベント。I/O 層はこれを受けて実際の送信 / 切断を行う。

| variant | 意味 |
| --- | --- |
| `SendControl(ControlMessage)` | 制御ストリームに書く |
| `SendRequest { request_id, message }` | 新規 bidi request stream を開いて書く |
| `SendOnStream { request_id, message, fin }` | 既存 bidi request stream に書く (`fin` で FIN) |
| `Established` | 両側 SETUP 完了 |
| `CloseSession(SessionError)` | 自側が決めたセッション終了。`error.code` / `error.reason` で接続を閉じる |
| `PeerClosed(SessionError)` | peer が transport 層で終了した通知。接続は既に閉じているため送り返さず、`error.code` / `error.reason` をアプリで観測する。理由を取得できない transport では `error.reason` は空文字列 |
| `RequestUpdateReceived { request_id, parameters }` | REQUEST_UPDATE 受信 |
| `PublishStateNotifyReceived { request_id, parameters }` | PUBLISH_STATE_NOTIFY 受信 |
| `PublishNamespaceReceived { request_id, track_namespace, parameters }` | PUBLISH_NAMESPACE 受信 (subscriber 側。REQUEST_OK / REQUEST_ERROR で応答する) |
| `SubscribeNamespaceReceived { request_id, track_namespace, parameters }` | SUBSCRIBE_NAMESPACE 受信 (publisher 側。`send_namespace` / `send_namespace_done` で発見結果を返す) |
| `SubscribeTracksReceived { request_id, track_namespace, parameters }` | SUBSCRIBE_TRACKS 受信 (publisher 側。`send_publish` に SUBSCRIBE_TRACKS_ID を載せるか `send_publish_skipped` で返す) |
| `SubscribeTracksUpdated { request_id, track_namespace, parameters }` | SUBSCRIBE_TRACKS の REQUEST_UPDATE を適用 (publisher 側。`track_namespace` は適用済み prefix、`parameters` は累積値の現在値) |
| `SubscribeTracksTerminated { request_id }` | SUBSCRIBE_TRACKS の終了 (publisher / subscriber の両方。peer REQUEST_ERROR / RESET_STREAM / requester 側 peer FIN / GOAWAY timeout / Session の REQUEST_UPDATE 拒否で 1 回だけ発行。アプリ自身の `forget_track_subscription` / `stop_sending` / `send_request_error` では発行しない) |
| `NamespaceReceived { request_id, track_namespace, parameters }` | NAMESPACE 受信。`track_namespace` は要求の prefix と suffix を結合した完全な名前空間 |
| `NamespaceDoneReceived { request_id, track_namespace }` | NAMESPACE_DONE 受信 (prefix 更新による暗黙の終了を含む) |
| `PublishSkippedReceived { request_id, track_namespace, track_name }` | PUBLISH_SKIPPED 受信 |
| `RequestOkReceived { request_id, request_kind, parameters }` | REQUEST_OK 受信 (TRACK_STATUS_OK が未知の Mandatory Track Property を含む場合は発行せず `TrackStatusUnsupported` を発行する)。TRACK_STATUS_OK の EXPIRES は `parameters.expires()` と `TrackStatusEntry::expires_ms()` の双方で参照できる |
| `TrackStatusUnsupported { request_id, unsupported_property_types }` | TRACK_STATUS_OK が未知の Mandatory Track Property を含む (draft-ietf-moq-transport-23 §3.7)。`unsupported_property_types` は昇順・重複なしの Property Type 一覧。entry は `TrackStatusResponse::Unsupported` になり、応答タイマーは解除される |
| `FetchOkReceived { request_id, end_location, expires_ms }` | FETCH_OK 受信。`expires_ms` は FETCH_OK の EXPIRES (不在と 0 は `None`) であり、`Session::fetch(request_id)` の `Fetch::expires_ms` とも同じ値になる |
| `PublishDoneReceived { request_id, status_code, stream_count, reason }` | PUBLISH_DONE 受信 |
| `RequestErrorReceived { request_id, error_code, retry_interval, reason, error_details }` | REQUEST_ERROR 受信 (`error_details.redirect()` で REDIRECT、`error_details.unsupported_properties()` で未対応 Property Type の一覧を取得) |
| `RequestTerminated { request_id, kind, reason }` | request が Terminated に遷移 |
| `GoawayReceived { new_session_uri, timeout, on_request_stream }` | GOAWAY 受信 |
| `GoawayDrainReady` | 自側 GOAWAY の drain 完了 (open request が無くなった。NO_ERROR で閉じてよい) |
| `SendPaddingStream { length }` | 指定長のパディングストリームを送る |
| `SendPaddingDatagram { length }` | 指定長のパディングデータグラムを送る |
| `ResetDataStream { stream_id, error_code, reliable_size }` | data stream を reset する |
| `StopSendingDataStream { stream_id, error_code }` | 受信 data stream に STOP_SENDING を送る (DATA_STREAM_TIMEOUT / REQUEST_ERROR (§9.8) / forget_subscription (§9.9))。error_code は STREAM_CANCELLED。forget_subscription は移管先の無い open な subgroup stream と fill fetch stream を stream_id 昇順に送る |
| `OpenFillFetchStream { request_id, subscription_request_id, start, end }` | fill fetch stream を開く。`request_id` は FETCH_HEADER の起因 Request ID、`subscription_request_id` は fill 対象購読、`start` / `end` は解決済み range。FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE の処理と PUBLISH の送信で発火する |
| `ResetRequestStream { request_id, error_code }` | request stream の送信方向を reset する |
| `StopSendingRequestStream { request_id, error_code }` | request stream の受信方向に STOP_SENDING を送る |
| `FinishRequestStream { request_id }` | request stream の送信方向を FIN で閉じる |

bidi request stream は方向ごとに独立して閉じる (draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure))。
`RequestTerminated { reason: PeerStreamFin }` は peer の FIN の到着と同時に発行されるとは限らず、
自側が SUBSCRIBE / FETCH / TRACK_STATUS の responder、または PUBLISH を送った側 (publisher 役) で
最終メッセージを未送信の場合は peer の FIN と自側が最終メッセージとともに送る FIN の両方が揃った時点で発行される。
自側の最終メッセージで終端が確定する場合、`RequestTerminated` はその API 呼び出しで当該 request に積む最後のイベントであり、
最終メッセージの `SendOnStream { fin: true }` と、FETCH の REQUEST_UPDATE 失敗による自動の `ResetDataStream` より後に出る。
`RequestTerminated` を受けて request stream の送信半を捨てる I/O 層でも、最終メッセージと FIN を落とさない。
request stream 上の GOAWAY の timeout 満了で自側が終端した場合は
`RequestTerminated { reason: GoawayTimeout }` が発行される (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の
"SHOULD reset the stream with GOING_AWAY" を送信方向のみで満たすため、PUBLISH_DONE は送れず保留分は破棄される)。
reset するのは送信方向だけなので peer の送信方向は開いたままであり、終端済み request へ届く
1 回目の peer FIN / RESET_STREAM は no-op で吸収される。peer が reset を観測する前に開いた
FETCH 応答の遅延 data stream は破棄対象 stream として吸収し、
fill fetch stream は subscription への帰属を保ったまま受理する (破棄後の終端通知は no-op)。peer が GOAWAY / reset を観測する前に
送った応答 (SUBSCRIBE_OK / REQUEST_OK / REQUEST_ERROR / FETCH_OK / PUBLISH_DONE) と
REQUEST_UPDATE / PUBLISH_STATE_NOTIFY は、各ハンドラがそのメッセージに該当する仕様の検証
(送信者、種別、自側の役割、パラメータスコープ、PAUSED、Track Alias、Request ID、
MAX_REQUEST_UPDATES、auth token、応答範囲 (LARGEST_OBJECT と要求 End)) を行ったうえで、状態遷移せず受理する
(subscription の遅延 REQUEST_ERROR は呼び出し元の §9.4.2.1 REDIRECT 検証のみで受理する)。遅延した REQUEST_ERROR では `RequestErrorReceived`
のみを通知する (他の応答は状態遷移もイベント発行もしない)。ローカル終端済みの REQUEST_UPDATE では
Range Filter の内容検証を省略する (draft §3.3.2 の MUST は REQUEST_ERROR による拒否であり、
送信方向を reset 済みで応答を送れないため満たせない)。終端で PUBLISH_OK / REQUEST_UPDATE_OK の
区別が state から失われるため、REQUEST_OK のパラメータは両 context の許可集合で検証する
(自側 publisher で initiator の場合、PUBLISH_OK context でも LARGEST_OBJECT を許容する残差がある)。state テーブルから破棄済みの
request (`forget_*` 後) へのメッセージは request 種別と状態が失われているため受理せず、
従来どおりセッションを閉じる (遅延メッセージの到着が止まってから
`forget_*` を呼ぶこと。peer の close 通知は no-op で吸収されるため通知されない)。
メッセージ内容が仕様の MUST に反する場合や、それ以外のメッセージ (PUBLISH 等) は従来どおり
セッションを閉じる。

### 受信 API

```rust
// 制御ストリーム / bidi request stream
fn recv_control(&mut self, msg: ControlMessage) -> Result<(), SessionError>
fn recv_control_stream_type(&mut self, stream_type: u64) -> Result<(), SessionError>
fn recv_control_stream_closed(&mut self, end: RequestStreamEnd) -> Result<(), SessionError>
fn recv_session_closed(&mut self, code: u64, reason: impl Into<Cow<'static, str>>)
fn recv_request(&mut self, msg: ControlMessage) -> Result<(), RecvRequestError>
fn recv_request_stream_closed(&mut self, request_id: u64, end: RequestStreamEnd) -> Result<(), SessionError>
fn recv_stream_message(&mut self, request_id: u64, msg: ControlMessage) -> Result<(), SessionError>

// data stream / datagram
fn recv_data_stream_type(
    &mut self,
    stream_id: DataStreamId,
    stream_type: u64,
) -> Result<DataStreamType, RecvDataStreamError>
fn recv_data_stream_stop_sending(
    &mut self,
    stream_id: DataStreamId,
    error_code: Option<u64>,
) -> Result<(), SessionError>
fn recv_subgroup_header(
    &mut self,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
) -> Result<TrackDataAcceptance, SessionError>
fn recv_subgroup_object(
    &mut self,
    stream_id: DataStreamId,
    object: &DecodedSubgroupObject,
) -> Result<TrackDataAcceptance, SessionError>
fn recv_fetch_header(
    &mut self,
    stream_id: DataStreamId,
    header: &FetchHeader,
) -> Result<FetchHeaderAcceptance, SessionError>
fn recv_fetch_entry(&mut self, stream_id: DataStreamId) -> Result<(), SessionError>
fn recv_fetch_data_stream_closed(&mut self, request_id: u64, end: RequestStreamEnd) -> Result<(), SessionError>
fn fetch_stop_sending_received(&mut self, request_id: u64, error_code: Option<u64>) -> Result<(), SessionError>
fn recv_datagram(&mut self, raw: &[u8]) -> Result<DatagramAcceptance, SessionError>
fn recv_object_datagram(&mut self, datagram: &ObjectDatagram) -> Result<TrackDataAcceptance, SessionError>
fn recv_padding_datagram(&mut self) -> Result<(), SessionError>
fn recv_data_stream_closed(&mut self, stream_id: DataStreamId, end: RequestStreamEnd) -> Result<(), SessionError>
fn report_mid_object_fin(&mut self, stream_id: DataStreamId) -> Result<(), SessionError>
```

`DataStreamId(pub u64)` は受信 uni data stream を呼び出し側が管理するための識別子。

`recv_session_closed(code, reason)` は peer が transport 層でセッションを終了した通知である
(QUIC の CONNECTION_CLOSE / WebTransport の WT_CLOSE_SESSION)。呼ぶと状態が `Closing` になり、
`poll_event` で `SessionEvent::PeerClosed` を取り出した時点で `Closed` になる。`Closing` /
`Closed` では no-op であり、後続の `recv_control_stream_closed` も no-op になる。`code` は
transport が通知した値のままで、`reason` は取得できた場合だけ渡す (取得できない transport は
空文字列)。自側の終了 (`close` / プロトコル違反の検出) は `SessionEvent::CloseSession` で通知する。

`recv_subgroup_object()` は Object 単位のフィルタ再適用結果を `TrackDataAcceptance` で返す。
`FilteredOut` / `Discarded` の Object は Application へ渡さないが、wire 上の payload は
デコーダから読み出して消費する必要がある。

`recv_fetch_header()` は受理結果を `FetchHeaderAcceptance` で返す。`Accepted` は Session が
stream を受理したこと、`RequestNotRegistered` は対応する要求がまだ登録されていないことを表す
(`RequestNotRegistered` でもセッションは閉じない)。FILL_PARAMETERS 付き PUBLISH を送った
publisher は初回 fill の fill fetch stream を開くが (draft-ietf-moq-transport-23 §3.4.1
(Opening and Closing Fill Fetch Streams))、PUBLISH の bidi stream と初回 fill の uni stream の
到着順序は保証されないため、PUBLISH の処理前に fill が届きうる。§11.4.1 (Fetch Header) は
未知の Request ID の扱いを定めないため、caller は stream と decode 済みヘッダを有限の上限 /
期限で保留し、PUBLISH の受理後に同じヘッダを再通知すること。tokio-moq の
`DataPlaneHandle::recv_fetch_header()` はこの契約を実装しており、戻り値は
`FetchHeaderRegistration` (`Accepted` / `Pending` / `Rejected`) である。`Pending` は保留を
作ったことを表し、`wait_fetch_header_registration()` で受理を待ってから entry の処理へ進む。
PUBLISH の受理を観測した側は `notify_publish_accepted(request_id)` を呼んで保留を解決する
(`MoqtClient` の受信ループが呼ぶ。制御メッセージを独自に処理する場合はアプリが呼ぶ)。
保留は接続あたり上限 64 件 / 期限 5 秒であり、期限切れ / 上限超過
(`FetchHeaderResolution::Discarded` / `FetchHeaderRegistration::Rejected`) では stream の
読み取りを打ち切る (Session の会計は解放済み)。

`recv_request_stream_closed(rid, RequestStreamEnd::Fin)` は、自側が SUBSCRIBE / FETCH /
TRACK_STATUS の responder、または PUBLISH を送った側 (publisher 役) で `Established` のとき
request を終端しない。この場合 `RequestTerminated` は自側が最終メッセージを
`fin: true` で送った時点 (PUBLISH_DONE、単独の REQUEST_ERROR、TRACK_STATUS_OK) で発行される。
request stream 上の GOAWAY の timeout が満了した場合も request を終端し、
`RequestTerminated { reason: GoawayTimeout }` が発行される (詳細は `RequestTerminated` の項を参照)。
このとき publisher 役 fetch の open 中の outgoing FETCH data stream は Session が reset しないため、
アプリが `send_fetch_data_stream_closed` で閉じること。
`RequestStreamEnd::Reset` は cancel として即時に終端する
(draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
`error_code` は `Option<u64>` であり、`None` は「アプリケーションエラーコード無し」を表す
(draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams)。WebTransport over HTTP/3 経路で
HTTP/3 のコードを MOQT のコードへ戻せない場合に `None` になる)。QUIC 直接接続と QMux は
QUIC のコード space を共有し、WebTransport over HTTP/2 は capsule がコードをそのまま運ぶため、
いずれも常に `Some`。
`recv_data_stream_stop_sending(stream_id, error_code)` と
`fetch_stop_sending_received(request_id, error_code)` の `error_code` も同じ意味である。
受信したコードは `Session::stopped_outgoing_subgroup_error_code(request_id, track_alias,
group_id, subgroup_id) -> Option<Option<u64>>` (外側が再オープン禁止の有無、内側がコードの有無) と
`Session::outgoing_subgroup_reopen_blocked(track_alias, group_id, subgroup_id) -> bool`
(alias を共有する別 request の停止エントリも含めた送信前の再オープン禁止判定) と
`Fetch::peer_stop_sending_error_code` (外側がデータストリーム側の STOP_SENDING 受理の有無、
内側がコードの有無) から参照できる。

### 送信 API

```rust
// subscription
fn send_subscribe(
    &mut self,
    track_namespace: TrackNamespace,
    track_name: Vec<u8>,
    parameters: MessageParameters,
) -> Result<u64, SendRequestError>
fn send_publish(
    &mut self,
    track_namespace: TrackNamespace,
    track_name: Vec<u8>,
    track_alias: u64,
    parameters: MessageParameters,
    track_properties: TrackProperties,
) -> Result<u64, SendRequestError>
fn send_subscribe_ok(
    &mut self,
    request_id: u64,
    track_alias: u64,
    parameters: MessageParameters,
    track_properties: TrackProperties,
) -> Result<(), SessionError>
fn send_request_update(&mut self, request_id: u64, parameters: MessageParameters) -> Result<(), SessionError>
fn send_publish_state_notify(&mut self, request_id: u64, parameters: MessageParameters) -> Result<(), SessionError>
fn send_publish_done(
    &mut self,
    request_id: u64,
    status_code: u64,
    stream_count: u64,
    reason: ReasonPhrase,
) -> Result<(), SessionError>

// FETCH
fn send_fetch(
    &mut self,
    track_namespace: TrackNamespace,
    track_name: Vec<u8>,
    parameters: MessageParameters,
) -> Result<u64, SendRequestError>
fn send_fetch_ok(
    &mut self,
    request_id: u64,
    parameters: MessageParameters,
    track_properties: TrackProperties,
) -> Result<(), SessionError>

// namespace 発見・告知 (draft-ietf-moq-transport-23 §4)
fn send_publish_namespace(
    &mut self,
    track_namespace: TrackNamespace,
    parameters: MessageParameters,
) -> Result<u64, SendRequestError>
fn send_subscribe_namespace(
    &mut self,
    track_namespace: TrackNamespace,
    parameters: MessageParameters,
) -> Result<u64, SendRequestError>
fn send_subscribe_tracks(
    &mut self,
    track_namespace: TrackNamespace,
    parameters: MessageParameters,
) -> Result<u64, SendRequestError>
fn send_namespace(
    &mut self,
    request_id: u64,
    track_namespace_suffix: TrackNamespace,
    parameters: MessageParameters,
) -> Result<(), SessionError>
fn send_namespace_done(
    &mut self,
    request_id: u64,
    track_namespace_suffix: TrackNamespace,
) -> Result<(), SessionError>
fn send_publish_skipped(
    &mut self,
    request_id: u64,
    track_namespace_suffix: TrackNamespace,
    track_name: Vec<u8>,
) -> Result<(), SessionError>

// TRACK_STATUS
fn send_track_status(
    &mut self,
    track_namespace: TrackNamespace,
    track_name: Vec<u8>,
    parameters: MessageParameters,
) -> Result<u64, SendRequestError>

// 受信した TRACK_STATUS への応答は send_request_ok (TRACK_STATUS_OK) と
// send_request_error (REQUEST_ERROR) で送る。どちらも送信後に bidi stream を FIN で閉じる。

// 共通応答
fn send_request_ok(
    &mut self,
    request_id: u64,
    parameters: MessageParameters,
    track_properties: TrackProperties,
) -> Result<(), SessionError>
fn send_request_error(
    &mut self,
    request_id: u64,
    error_code: u64,
    retry_interval: u64,
    reason: ReasonPhrase,
    error_details: ErrorDetails,
) -> Result<(), SessionError>
```

### data plane 送信 API

```rust
fn send_subgroup_header(
    &mut self,
    stream_id: DataStreamId,
    request_id: u64,
    header: &SubgroupHeader,
) -> Result<(), SessionError>
fn send_subgroup_object(
    &mut self,
    stream_id: DataStreamId,
    object_id: u64,
    properties_bytes: Option<&[u8]>,
) -> Result<(), SendRequestError>
fn send_data_stream_closed(&mut self, stream_id: DataStreamId, end: RequestStreamEnd) -> Result<(), SessionError>
fn send_fetch_header(&mut self, stream_id: DataStreamId, request_id: u64) -> Result<(), SessionError>
fn send_fill_fetch_header(&mut self, stream_id: DataStreamId, fill_request_id: u64) -> Result<(), SessionError>
fn send_fetch_object(
    &mut self,
    stream_id: DataStreamId,
    location: &Location,
) -> Result<(), SendRequestError>
fn send_fetch_object_with_context(
    &mut self,
    stream_id: DataStreamId,
    location: &Location,
    subgroup_id: Option<u64>,
    publisher_priority: u8,
    properties_bytes: Option<&[u8]>,
) -> Result<(), SendRequestError>
fn send_fetch_end_of_range(&mut self, stream_id: DataStreamId) -> Result<(), SessionError>
fn send_fetch_data_stream_closed(&mut self, stream_id: DataStreamId) -> Result<(), SessionError>
fn send_object_datagram(
    &mut self,
    request_id: u64,
    group_id: u64,
    object_id: u64,
    properties_data: Option<Vec<u8>>,
    status: Option<u64>,
    end_of_group: bool,
) -> Result<(), SendRequestError>
fn send_data_stream_stop_sending(&mut self, stream_id: DataStreamId) -> Result<(), SessionError>
fn reset_outgoing_data_stream(
    &mut self,
    stream_id: DataStreamId,
    reason: DataStreamResetReason,
) -> Result<(), SessionError>
```

### forget API

```rust
fn forget_subscription(&mut self, request_id: u64) -> Option<Subscription>
fn forget_fetch(&mut self, request_id: u64) -> Option<Fetch>
fn forget_track_status(&mut self, request_id: u64) -> Option<TrackStatusEntry>
```

`TrackStatusEntry::expires_ms()` は TRACK_STATUS_OK が提示した EXPIRES (ミリ秒) を返す。
draft-ietf-moq-transport-23 §9.19.16 (EXPIRES Parameter) により、値は同じ Track の
SUBSCRIBE_OK で提示される見込みの購読期限であり、TRACK_STATUS 要求自体の期限ではない。
TRACK_STATUS は単発要求であるため、この値で期限タイマーは起動せず、FIN と `forget_track_status` の
条件も EXPIRES の有無で変わらない。FETCH_OK の EXPIRES は `Fetch::expires_ms` に保持され
(受信側は受信値、送信側は送信値)、同じく期限タイマーは起動しない。

`Session::forget_subscription` は、購読状態の削除時に関連する open な受信 data stream へ
`SessionEvent::StopSendingDataStream` (CANCELLED 0x1) を stream_id の昇順で発行する
(draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) の SHOULD)。対象は移管先の無い subgroup stream と
fill fetch stream であり、共有 Track Alias で生きた別 subscription へ移管する stream、通常の
FETCH 応答 stream、`Discarded` と終端済みの stream は対象外である。除去した fill fetch stream の
id は破棄対象の保持集合へ移るため、その後に届く FIN / RESET_STREAM は no-op で吸収される。

`Session::forget_subscription` は、保留中の PUBLISH_DONE (`Subscription::pending_publish_done`) が
ある間は呼ばないこと。呼ぶと PUBLISH_DONE が送信されず、draft-ietf-moq-transport-23 §9.5.1
(Updating Subscriptions) の MUST を果たせない。順序契約と受信側の追跡状態の扱いの全文は
`Session::forget_subscription` の doc を参照すること。前提条件は API ごとに異なる
(`forget_subscription` は `cleanup_ready`、`forget_fetch` / `forget_track_status` はそれぞれの終端
条件) ため、呼ぶ前に各 API の doc を確認すること。

### 公開定数

| 定数 | 値 | 説明 |
| --- | --- | --- |
| `PUBLISH_DONE_STREAM_COUNT_UNKNOWN` | `u64::MAX` | Stream Count が不明な場合の sentinel |
| `DEFAULT_PEER_ALIAS_RETENTION_MS` | `5000` | キャンセル済み peer publisher alias の tombstone 保持期間 (ms) |
| `PUBLISHER_PRIORITY_DEFAULT` | `128` | DEFAULT_PUBLISHER_PRIORITY の既定値 |
| `DEFAULT_PUBLISHER_GROUP_ORDER_ASCENDING` | `0x1` | DEFAULT_PUBLISHER_GROUP_ORDER の既定値 |
| `MAX_NEW_SESSION_URI_LENGTH` | `8192` | GOAWAY の New Session URI 最大長 |

### エラー型

```rust
pub struct SessionError {
    pub code: u64,
    pub reason: Cow<'static, str>,
}

pub enum SendRequestError {
    PeerGoawayReceived,
    LocalFilterMismatch,
    LocalDatagramTimeout,
    Session(SessionError),
}

pub enum RecvRequestError {
    BeforeSessionEstablished,
    Session(SessionError),
}

pub enum RecvDataStreamError {
    BeforeSessionEstablished,
    InvalidInput(SessionError),
    Session(SessionError),
}
```

- `SendRequestError` は `as_session_error()` で `SessionError` を取り出せる (`PeerGoawayReceived` / `LocalFilterMismatch` / `LocalDatagramTimeout` は `None`)。これらは wire コードを持たないため公開 API に渡す必要はない (渡しても各レジストリの `*_INTERNAL_ERROR` に置換される)
- `RecvRequestError` / `RecvDataStreamError` は `BeforeSessionEstablished` なら session state に影響しない

## data stream / datagram (`stream`)

### 受信ストリーム種別

```rust
use shiguredo_moqt::stream::DataStreamType;

pub enum DataStreamType { Fetch, Subgroup, Padding }
```

```rust
fn classify_data_stream_type(type_id: u64) -> Option<DataStreamType>
```

### ヘッダ型

```rust
use shiguredo_moqt::stream::subgroup::{SubgroupHeader, SubgroupIdMode, SubgroupObject};
use shiguredo_moqt::stream::fetch::{
    FetchHeader, FetchPriorContext, FetchSubgroupIdMode, FetchStreamEntry, FetchStreamObject,
};
use shiguredo_moqt::stream::datagram::ObjectDatagram;

pub enum SubgroupIdMode { Zero, FirstObjectId, Explicit(u64) }
pub enum FetchSubgroupIdMode { Zero, PreviousSame, PreviousPlusOne, Explicit(u64) }
pub enum FetchPriorContext { First, NoPriorActualObject, HasPriorObject }
```

型ごとのシグネチャは次のとおり (一般化しない。実際の `src/stream/` と一致させること)。

```rust,ignore
// ヘッダ (draft-ietf-moq-transport-23 §11.3.1 / §11.4.1)
fn SubgroupHeader::encode(&self) -> Vec<u8>
fn SubgroupHeader::decode(buf: &[u8]) -> Result<(SubgroupHeader, usize), MessageError>
fn FetchHeader::encode(&self) -> Vec<u8>
fn FetchHeader::decode(buf: &[u8]) -> Result<(FetchHeader, usize), MessageError>

// Object (Properties の有無は引数で渡す)
fn SubgroupObject::encode(
    &self,
    has_properties: bool,
    properties_data: Option<&[u8]>,
    buf: &mut Vec<u8>,
) -> Result<(), MessageError>
fn SubgroupObject::decode(
    buf: &[u8],
    has_properties: bool,
) -> Result<(SubgroupObject, Option<Vec<u8>>, usize), MessageError>

fn FetchStreamEntry::encode(
    &self,
    properties_data: Option<&[u8]>,
    prior_context: FetchPriorContext,
    buf: &mut Vec<u8>,
) -> Result<(), MessageError>
fn FetchStreamEntry::decode(
    buf: &[u8],
    prior_context: FetchPriorContext,
) -> Result<(FetchStreamEntry, usize), MessageError>

fn FetchStreamObject::encode(
    &self,
    properties_data: Option<&[u8]>,
    prior_context: FetchPriorContext,
    buf: &mut Vec<u8>,
) -> Result<(), MessageError>
// FetchStreamObject に公開の decode は無い。`FetchStreamEntry::decode` が
// flags を読んでから内部の decode_after_flags を通す

// Datagram (1 datagram = 1 バッファ)
fn ObjectDatagram::encode(&self) -> Result<Vec<u8>, MessageError>
fn ObjectDatagram::decode(buf: &[u8]) -> Result<(ObjectDatagram, usize), MessageError>
```

`ObjectDatagram::properties_data` と `send_object_datagram` の `properties_data` は、Properties Length varint を含む生バイト列である (`SubgroupObject` / `FetchStreamObject` と同じ規約)。Datagram では Properties Length = 0 はプロトコル違反であり、encode / 送信 API が拒否する。

`send_object_datagram` の `end_of_group` は Object Datagram の END_OF_GROUP bit に対応し、その位置より大きい Object ID の Object が同じ Group に存在しないことを宣言する。`status` を指定した datagram と END_OF_GROUP bit は同時に指定できず、encode / 送信 API が拒否する。

### デコーダ / エンコーダ

```rust
use bytes::Bytes;
use shiguredo_moqt::stream::decoder::{SubgroupStreamDecoder, FetchStreamDecoder};
use shiguredo_moqt::stream::encoder::{FetchStreamEncoder, FetchObjectInput};

// SubgroupStreamDecoder
fn new() -> SubgroupStreamDecoder
fn push(&mut self, data: &[u8])
fn push_bytes(&mut self, data: Bytes)
fn try_decode_header(&mut self) -> Result<Option<SubgroupHeader>, MessageError>
fn try_decode_object(&mut self) -> Result<Option<DecodedSubgroupObject>, MessageError>
fn try_read_payload(&mut self) -> Option<Bytes>
fn consume_payload(&mut self, length: u64) -> Result<(), MessageError>
fn resolved_subgroup_id(&self) -> Option<u64>
fn finish(&self) -> Result<(), MessageError>

// FetchStreamDecoder
fn new() -> FetchStreamDecoder
fn new_with_group_order(group_order: u8) -> Result<FetchStreamDecoder, MessageError>
fn set_subgroup_final_object(
    &mut self,
    group_id: u64,
    subgroup_id: u64,
    final_object_id: u64,
) -> Result<(), MessageError>
fn push(&mut self, data: &[u8])
fn push_bytes(&mut self, data: Bytes)
fn try_decode_header(&mut self) -> Result<Option<FetchHeader>, MessageError>
fn try_decode_entry(&mut self) -> Result<Option<DecodedFetchEntry>, MessageError>
fn try_read_payload(&mut self) -> Option<Bytes>
fn consume_payload(&mut self, length: u64) -> Result<(), MessageError>
fn finish(&self) -> Result<(), MessageError>

// FetchStreamEncoder
fn new(request_id: u64) -> FetchStreamEncoder
fn new_with_group_order(request_id: u64, group_order: u8) -> Result<FetchStreamEncoder, MessageError>
fn encode_header(&self) -> Vec<u8>
fn encode_object(
    &mut self,
    input: &FetchObjectInput,
    properties_data: Option<&[u8]>,
    buf: &mut Vec<u8>,
) -> Result<(), MessageError>
fn encode_end_of_non_existent_range(&mut self, group_id: u64, object_id: u64, buf: &mut Vec<u8>) -> Result<(), MessageError>
fn encode_end_of_unknown_range(&mut self, group_id: u64, object_id: u64, buf: &mut Vec<u8>) -> Result<(), MessageError>
fn encode_end_of_timed_out_range(&mut self, group_id: u64, object_id: u64, buf: &mut Vec<u8>) -> Result<(), MessageError>
```

- `SubgroupStreamDecoder` は `try_decode_object` / `consume_payload`、`FetchStreamDecoder` は `try_decode_entry` / `consume_payload` とメソッド名が異なる
- ペイロード本体はデコーダの責務外。`payload_length` バイト分を外部で読み出したら、デコーダのバッファが空であることを確認して `consume_payload` を呼ぶ。バッファ内のペイロードは `try_read_payload` で読み出す
- Object Properties は `DecodedSubgroupObject::properties_bytes` と `DecodedFetchObject::properties_bytes` の
  どちらも Properties Length varint 込みの生バイト列であり、`LocProperties::decode` にそのまま渡せる。
  wire に現れた varint をそのまま保持するため、Properties Length = 0 は最小形なら `0x00` の 1 バイトになる
- Properties フィールドの有無は Subgroup では SUBGROUP_HEADER の Type Flags の PROPERTIES ビット、
  FETCH では Serialization Flags (draft-ietf-moq-transport-23 §11.4.1.1 Table 10) の bit `0x20` が示す。
  どちらの経路も、無い場合は `None`、ある場合は `Some` になる
- `FetchStreamEncoder` は前回オブジェクトとの差分 (デルタ圧縮) を内部状態で判断する
- `FetchStreamEncoder::new` は Group Order を Ascending (0x01) に固定する。`new_with_group_order` は 0x01 (Ascending) と 0x02 (Descending) を受け付け、それ以外は `ProtocolViolation` を返す (`FetchStreamDecoder::new_with_group_order` と対称)
- `FetchStreamEncoder` はペイロードを出力しない。返したバイト列の後ろに呼び出し側がペイロードを結合する

## SETUP Options (`parameter`)

```rust
use shiguredo_moqt::parameter::{SetupOption, SetupOptionValue, SetupOptions};

pub struct SetupOptions(/* Vec<SetupOption> */);

fn new() -> SetupOptions
fn push(&mut self, p: SetupOption)
fn len(&self) -> usize
fn is_empty(&self) -> bool
fn encode(&self, buf: &mut Vec<u8>) -> Result<(), MessageError>
fn decode(buf: &[u8]) -> Result<(SetupOptions, usize), MessageError>

// アクセサ
fn path(&self) -> Option<&[u8]>
fn authorization_tokens(&self) -> Vec<&AuthorizationToken>
fn max_auth_token_cache_size(&self) -> Option<u64>
fn authority(&self) -> Option<&[u8]>
fn max_request_updates(&self) -> Option<u64>
fn max_filter_ranges(&self) -> Option<u64>
fn max_control_message_size(&self) -> Option<u64>

pub struct SetupOption {
    pub option_type: u64,
    pub value: SetupOptionValue,
}

pub enum SetupOptionValue {
    VarInt(u64),
    Bytes(Vec<u8>),
    AuthorizationToken(AuthorizationToken),
}
```

Setup Option 型定数:

| 定数 | 値 |
| --- | --- |
| `SETUP_OPTION_PATH` | `0x01` |
| `SETUP_OPTION_AUTHORIZATION_TOKEN` | `0x03` |
| `SETUP_OPTION_MAX_AUTH_TOKEN_CACHE_SIZE` | `0x04` |
| `SETUP_OPTION_AUTHORITY` | `0x05` |
| `SETUP_OPTION_MAX_FILTER_RANGES` | `0x06` |
| `SETUP_OPTION_MOQT_IMPLEMENTATION` | `0x07` |
| `SETUP_OPTION_MAX_REQUEST_UPDATES` | `0x08` |
| `SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE` | `0x09` |

`MAX_CONTROL_MESSAGE_SIZE` (0x09) は奇数型のため §8.3 (Key-Value-Pair Structure) の
Length 付きバイト列であり、その中身が varint である (draft-ietf-moq-transport-23 §9.1.8)。
省略時の既定値と最小値は 65535 で、
`DEFAULT_MAX_CONTROL_MESSAGE_SIZE` / `MIN_MAX_CONTROL_MESSAGE_SIZE` にある。
受信上限は `MessageDecoder::new` と `ControlStream::new` に、送信上限は
`Session::peer_control_message_size_limit()` から取得する。

## Message Parameters (`message_parameter`)

```rust
use shiguredo_moqt::message_parameter::{
    AuthorizationToken, LocationFilter, LocationFilterUpdate, MessageParameter, MessageParameters,
    MessageParameterValue,
};

pub struct MessageParameter {
    pub param_type: u64,
    pub value: MessageParameterValue,
}

pub enum MessageParameterValue {
    Uint8(u8),
    VarInt(u64),
    Location { group: u64, object: u64 },
    LengthPrefixed(Vec<u8>),
    LocationFilter(LocationFilter),
    FillParameters(MessageParameters),
    AuthorizationToken(AuthorizationToken),
    TrackNamespacePrefix(TrackNamespace),
}

pub struct MessageParameters(/* Vec<MessageParameter> */);

fn new() -> MessageParameters
fn push(&mut self, p: MessageParameter)
fn len(&self) -> usize
fn is_empty(&self) -> bool
fn as_slice(&self) -> &[MessageParameter]
fn encode(&self, buf: &mut Vec<u8>) -> Result<(), MessageError>
fn decode(buf: &[u8]) -> Result<(MessageParameters, usize), MessageError>
```

主なアクセサ:

```rust
fn object_delivery_timeout(&self) -> Option<u64>            // 0x02
fn subgroup_delivery_timeout(&self) -> Option<u64>          // 0x06
fn expires(&self) -> Option<u64>                            // 0x08
fn largest_object(&self) -> Option<(u64, u64)>              // 0x09
fn fill_timeout(&self) -> Option<u64>                       // 0x0A
fn paused(&self) -> Option<u8>                              // 0x11
fn subscriber_priority(&self) -> Option<u8>                 // 0x20
fn location_filter_typed(&self) -> Result<Option<LocationFilter>, MessageError>  // 0x21
fn location_filter_update(&self) -> Result<LocationFilterUpdate, MessageError>  // 0x21
fn group_order(&self) -> Option<u8>                         // 0x22
fn new_group_request(&self) -> Option<u64>                  // 0x32
fn track_namespace_prefix(&self) -> Option<&TrackNamespace> // 0x34
fn include_properties(&self) -> Option<u8>                  // 0x35
fn subscribe_tracks_id(&self) -> Option<u64>                // 0x36
```

主なパラメータ型定数:

| 定数 | 値 |
| --- | --- |
| `PARAM_OBJECT_DELIVERY_TIMEOUT` | `0x02` |
| `PARAM_AUTHORIZATION_TOKEN` | `0x03` |
| `PARAM_RENDEZVOUS_TIMEOUT` | `0x04` |
| `PARAM_SUBGROUP_DELIVERY_TIMEOUT` | `0x06` |
| `PARAM_EXPIRES` | `0x08` |
| `PARAM_LARGEST_OBJECT` | `0x09` |
| `PARAM_FILL_TIMEOUT` | `0x0A` |
| `PARAM_PAUSED` | `0x11` |
| `PARAM_SUBSCRIBER_PRIORITY` | `0x20` |
| `PARAM_LOCATION_FILTER` | `0x21` |
| `PARAM_GROUP_ORDER` | `0x22` |
| `PARAM_FILL_PARAMETERS` | `0x23` |
| `PARAM_SUBGROUP_FILTER` | `0x25` |
| `PARAM_OBJECTID_FILTER` | `0x26` |
| `PARAM_PRIORITY_FILTER` | `0x27` |
| `PARAM_OBJECT_PROPERTY_FILTER` | `0x28` |
| `PARAM_TRACK_PROPERTY_FILTER` | `0x29` |
| `PARAM_NEW_GROUP_REQUEST` | `0x32` |
| `PARAM_TRACK_NAMESPACE_PREFIX` | `0x34` |
| `PARAM_INCLUDE_PROPERTIES` | `0x35` |
| `PARAM_SUBSCRIBE_TRACKS_ID` | `0x36` |

`SUBSCRIBE_TRACKS_ID` (0x36) は PUBLISH でのみ出現できる varint で、SUBSCRIBE_TRACKS の
Request ID を運ぶ。受信側は値を `Subscription::subscribe_tracks_id` に相関情報として保持する。
自側が対応する SUBSCRIBE_TRACKS を送っていれば、prefix との一致、同じ track の重複 PUBLISH、
PUBLISH_SKIPPED 後の PUBLISH を検証する (§3.6 / §9.5.2 / §9.18)。対応する要求が無い PUBLISH は
通常の検証と受理判断へ進む。`MessageParameters::resulting_publish_parameters` はこの型を
引き継がない。`MessageParameters::track_property_filter_passes` で TRACK_PROPERTY_FILTER を
Track Properties に対して評価できる。

`AuthorizationToken` は `Delete` / `Register` / `UseAlias` / `UseValue` の variant を持つ。各メソッドは `pub(crate)` のため、利用側は variant を直接構築して `MessageParameterValue` に格納する。

`LocationFilter` は Location Filter Type (vi64) が後続フィールドを定める符号化の typed 表現で、次の variant を持つ。

- `NoFilter` (Type 0x00)
- `RelativeGroup { start_group }` (Type 0x01)
- `AbsoluteStart { start }` (Type 0x02)
- `AbsoluteRange { start, end_group_delta }` (Type 0x03)
- `AbsoluteRangeWithEnd { start, end_group_delta, end_object }` (Type 0x04)
- `NextObject` (Type 0x05)

`MessageParameters::location_filter_update()` は `LocationFilterUpdate` の `Unchanged` (パラメータ省略) / `Removed` (Type 0x00 = フィルタなし) / `Set(filter)` を返す。

## LOC Properties (`loc`)

```rust
use shiguredo_moqt::loc::{LocProperties, LocProperty, LocPropertyValue};

pub enum LocPropertyValue {
    VarInt(u64),
    Bytes(Vec<u8>),
}

pub struct LocProperty {
    pub prop_id: u64,
    pub value: LocPropertyValue,
}

fn new() -> LocProperties
fn push(&mut self, prop: LocProperty)
fn len(&self) -> usize
fn is_empty(&self) -> bool
fn iter(&self) -> impl Iterator<Item = &LocProperty>
fn encode(&self) -> Result<Vec<u8>, MessageError>
fn decode(buf: &[u8]) -> Result<(LocProperties, usize), MessageError>

// アクセサ
fn timestamp(&self) -> Option<u64>
fn timescale(&self) -> Option<u64>
fn codec_string(&self) -> Result<Option<&str>, MessageError>
fn video_frame_marking(&self) -> Option<&[u8]>
fn audio_level(&self) -> Option<u64>
fn video_config(&self) -> Option<&[u8]>
fn audio_config(&self) -> Option<&[u8]>
fn find_varint(&self, prop_id: u64) -> Option<u64>
fn find_bytes(&self, prop_id: u64) -> Option<&[u8]>
```

`find_varint` は偶数 ID、`find_bytes` は奇数 ID の値を返す。どちらも最上位 (mutable) リストを
先に、次に `IMMUTABLE_PROPERTIES` (0x0B) の内側を探索する (draft-ietf-moq-transport-23 §10.7
(Immutable Properties) の "MUST search both")。既知プロパティの accessor も同じ探索を行う。
`iter` / `len` / `is_empty` は最上位リストだけを対象にし、`IMMUTABLE_PROPERTIES` の内側は含まない。
`codec_string` は CODEC_STRING (`0x11`) を UTF-8 文字列として返し、欠落は `Ok(None)`、
不正な UTF-8 は `MalformedKeyValue` にする。`IMMUTABLE_PROPERTIES` の内側 KVP が解析 /
検証できない場合も `Ok(None)` になる (既知の制約)。encode / decode は最上位と
`IMMUTABLE_PROPERTIES` 内側の UTF-8 を検証する。encode は内側の構造 / 値域も検証して
解析できない内側を拒否し、decode は解析できる内側だけ UTF-8 を検証する。

| 定数 | 値 |
| --- | --- |
| `PROP_TIMESTAMP` | `0x10` |
| `PROP_TIMESCALE` | `0x08` |
| `PROP_CODEC_STRING` | `0x11` |
| `PROP_VIDEO_FRAME_MARKING` | `0x09` |
| `PROP_AUDIO_LEVEL` | `0x0C` |
| `PROP_VIDEO_CONFIG` | `0x0D` |
| `PROP_AUDIO_CONFIG` | `0x0F` |

偶数 ID は varint 値、奇数 ID は長さ付きバイト列。`PROP_CODEC_STRING` の値は WebCodecs
Codec Registry の codec 値の UTF-8 文字列である (draft-ietf-moq-loc-05 §2.3.1.3)。

## Object / Track Properties

### `object_properties`

```rust
use shiguredo_moqt::object_properties::{
    ObjectProperties, ObjectProperty, ObjectPropertyValue, ObjectPropertyTracker,
    ObjectFieldTracker,
};

fn new() -> ObjectProperties
fn push(&mut self, prop: ObjectProperty)
fn encode(&self, buf: &mut Vec<u8>) -> Result<(), MessageError>
fn decode(buf: &[u8]) -> Result<(ObjectProperties, usize), MessageError>

// アクセサ
fn object_delivery_timeout(&self) -> Option<u64>
fn subgroup_delivery_timeout(&self) -> Option<u64>
fn prior_group_id_gap(&self) -> Option<u64>
fn prior_object_id_gap(&self) -> Option<u64>
fn immutable_properties(&self) -> Option<&[u8]>
fn find_varint(&self, prop_type: u64) -> Option<u64>
```

| 定数 | 値 |
| --- | --- |
| `PROP_PRIOR_GROUP_ID_GAP` | `0x3C` |
| `PROP_PRIOR_OBJECT_ID_GAP` | `0x3E` |

`PROP_OBJECT_DELIVERY_TIMEOUT` / `PROP_SUBGROUP_DELIVERY_TIMEOUT` / `PROP_IMMUTABLE_PROPERTIES` は `track_properties` から import する。

### `track_properties`

```rust
use shiguredo_moqt::track_properties::{
    TrackProperties, TrackProperty, TrackPropertyValue,
};

fn new() -> TrackProperties
fn push(&mut self, p: TrackProperty)
fn encode(&self, buf: &mut Vec<u8>) -> Result<(), MessageError>
fn decode(buf: &[u8]) -> Result<TrackProperties, MessageError>

// アクセサ
fn dynamic_groups(&self) -> Option<u64>
fn default_publisher_priority(&self) -> Option<u8>
fn default_publisher_group_order(&self) -> Option<u8>
fn object_delivery_timeout(&self) -> Option<u64>
fn subgroup_delivery_timeout(&self) -> Option<u64>
fn has_unknown_mandatory(&self) -> bool
fn unknown_mandatory_types(&self) -> Vec<u64>
fn codec_string(&self) -> Result<Option<&str>, MessageError>
fn find_varint(&self, prop_type: u64) -> Option<u64>
fn find_bytes(&self, prop_type: u64) -> Option<&[u8]>
```

| 定数 | 値 |
| --- | --- |
| `PROP_OBJECT_DELIVERY_TIMEOUT` | `0x02` |
| `PROP_MAX_CACHE_DURATION` | `0x04` |
| `PROP_SUBGROUP_DELIVERY_TIMEOUT` | `0x06` |
| `PROP_IMMUTABLE_PROPERTIES` | `0x0B` |
| `PROP_DEFAULT_PUBLISHER_PRIORITY` | `0x0E` |
| `PROP_DEFAULT_PUBLISHER_GROUP_ORDER` | `0x22` |
| `PROP_DYNAMIC_GROUPS` | `0x30` |

`TrackProperties::decode` はバッファ全体を読み、`(Self, usize)` ではなく `Self` を返す点に注意。

`find_varint` は偶数型、`find_bytes` は奇数型の値を返す。どちらも mutable リストを先に、
次に `IMMUTABLE_PROPERTIES` (0x0B) の内側を探索する (draft-ietf-moq-transport-23 §10.7
(Immutable Properties) の "MUST search both")。LOC の Track スコープ値
(0x08 TIMESCALE / 0x0D VIDEO_CONFIG / 0x0F AUDIO_CONFIG / 0x11 CODEC_STRING など) は、peer が
PUBLISH / SUBSCRIBE_OK で送った Track Properties を保持する
`Subscription::peer_track_properties` から取得する。`codec_string` は CODEC_STRING (`0x11`) を
UTF-8 文字列として返し、欠落は `Ok(None)`、不正な UTF-8 は `MalformedKeyValue` にする。
`Subscription` は
`Session::subscription(request_id)` で参照でき、FETCH_OK / TRACK_STATUS_OK の
Track Properties はこのフィールドには入らない。

## MSF (`msf`)

### Catalog

```rust,no_run
use shiguredo_moqt::error::MessageError;
use shiguredo_moqt::msf::{MsfCatalogDocument, MsfCompression};

fn example(bytes: &[u8]) -> Result<(), MessageError> {
    // Full / Delta を自動判別
    let doc = MsfCatalogDocument::decode(bytes, MsfCompression::None)?;
    // MSF_COMPRESSION property が Gzip の場合は decode(bytes, MsfCompression::Gzip) を使う
    // URI fragment の変数置換を適用する場合は
    // decode_with_variables(bytes, MsfCompression::None, fragment) を使う
    let gz = doc.encode(MsfCompression::Gzip)?;
    let encoded = doc.encode(MsfCompression::None)?;
    let _ = encoded;
    Ok(())
}
```

型は `MsfCatalogDocument { Full(MsfCatalog), Delta(MsfDeltaUpdate) }`、要素は `MsfCatalog` /
`MsfDeltaOperation` / `MsfDeltaUpdate` / `MsfTrack` / `MsfCloneTrack` / `MsfUpdateTrack` / `MsfRemoveTrack` /
`MsfInitData` / `MsfBuffers` / `MsfPackaging` / `StreamMapping` / `CmsfContentProtection` / `CmsfDrmSystem` /
`CmsfDrmUrl` / `CmsfEmsg` / `CmsfScheme` / `CmsfSapTypeRecord`、定数は `MSF_CATALOG_TRACK_NAME` / `MSF_VERSION` /
`CMSF_SAP_TYPE_EVENT_TYPE` / `CMSF_FAIRPLAY_SYSTEM_ID` / `CMSF_CLEARKEY_SYSTEM_ID` / `CMSF_COMMON_SYSTEM_ID`。

`MsfPackaging` の variant は `Loc` / `MediaTimeline` / `EventTimeline` / `MoqLog` / `MoqMetrics` /
`Catalog` / `Cmaf` / `Locmaf` である (`loc` / `mediatimeline` / `eventtimeline` / `moqlog` / `moqmetrics` /
`catalog` / `cmaf` / `locmaf`)。`MsfTrack::locmaf_version()` は packaging が `Locmaf` のときだけ
`packagingMetadata` の `version` を返す (draft-einarsson-moq-locmaf-02 §5)。

```rust,ignore
pub enum MsfCatalogDocument {
    Full(MsfCatalog),
    Delta(MsfDeltaUpdate),
}

fn apply_delta(
    &mut self,
    delta: &MsfDeltaUpdate,
    catalog_namespace: Option<&TrackNamespace>,
) -> Result<(), MessageError>

pub fn parse_catalog_namespace(value: &str) -> Result<TrackNamespace, MessageError>
pub fn serialize_catalog_namespace(namespace: &TrackNamespace) -> Result<String, MessageError>
pub fn catalog_track_name_bytes(name: &str) -> Result<Vec<u8>, MessageError>

impl MsfCatalog {
    pub fn validate_track_names(
        &self,
        catalog_namespace: Option<&TrackNamespace>,
    ) -> Result<(), MessageError>
}
```

`TrackNamespace` は `shiguredo_moqt::message::common::TrackNamespace` を使う。カタログの
`namespace` は draft-ietf-moq-msf-02 §5.2.2 の `/` 区切り表現で、MOQT の Track Namespace へ
写像してから比較する (§11.2)。`removed_tracks` のキーも写像後の
`(Option<TrackNamespace>, Track Name のバイト列)` である。URL 形式 (§8.8) は写像後の
バイト列に `name::serialize_name` を適用して作る。

`MsfTrack` は `name` / `namespace` / `packaging` / `packaging_metadata` / `depends` (`MsfDependency`) /
`accessible_window_time` / `keyframe_spacing` / `codec` / `mime_type` / `width` / `height` / `framerate` /
`bitrate` / `samplerate` / `channel_config` / `max_grp_sap_starting_type` / `max_obj_sap_starting_type` /
`content_protection_ref_ids` / `emsg` などを持つ単一構造体。Codec / Video / Audio は draft 上の論理的な分類。

`MsfTrack::stream_mapping()` は `Result<Option<StreamMapping>, MessageError>` を返す。`loc` と `cmaf` packaging では
`packagingMetadata` の `streamMapping` を解釈し、キーがなければ `Some(Group)`、`group` / `object` 以外の値は
`InvalidCatalog` にする。`loc` / `cmaf` 以外の packaging では `Ok(None)` を返す (draft-ietf-moq-msf-02 §4.1.1 / §5.2.5、
draft-ietf-moq-cmsf-02 §3.5 / §3.7.3)。
`StreamMapping` の variant は `Group` / `Object` (`group` / `object`) で、`StreamMapping::as_str() -> &'static str`
は JSON に書く値を返す。

### CMSF

CMSF は MSF を拡張し、CMAF でパッケージしたメディアを運ぶ。`MsfPackaging::Cmaf` (`cmaf`) は CMSF-02 が
MSF の許容値に追加した packaging で、track は `initRef` を必須とし、参照先の `initDataList` entry を
`inline` または `track-property` に限る (draft-ietf-moq-cmsf-02 §3.1 / §3.7.1)。`track-property` は role が
video なら VIDEO_CONFIG (0x0D)、audio なら AUDIO_CONFIG (0x0F) を指し、`object-property` と role に対応しない
`track-property` は拒否する。cmaf は role 別の必須フィールド (§3.7.2 Table 3) も持つ。カタログ root の `contentProtections` は
`MsfCatalog::content_protections: Vec<CmsfContentProtection>` で扱い、`MsfTrack` と `MsfCloneTrack` の
`content_protection_ref_ids: Option<Vec<String>>` (`contentProtectionRefIDs`) で entry の `ref_id` (`refID`) を
参照する (§5.2.1 / §5.2.2)。cmaf の `streamMapping` は `group` / `object` を解釈し、同じ altGroup の
cmaf track は同じ値でなければならない (§3.5)。

```rust
use shiguredo_moqt::msf::{
    CMSF_CLEARKEY_SYSTEM_ID, CMSF_COMMON_SYSTEM_ID, CMSF_FAIRPLAY_SYSTEM_ID, CMSF_SAP_TYPE_EVENT_TYPE,
    CmsfContentProtection, CmsfDrmSystem, CmsfDrmUrl, CmsfEmsg, CmsfSapTypeRecord, CmsfScheme,
    MsfEventTimeline,
};
```

- `CmsfContentProtection { ref_id, default_kids, scheme, drm_system }` (`refID` / `defaultKID` / `scheme` / `drmSystem`、すべて必須)
- `CmsfDrmSystem { system_id, la_url, cert_url, authz_url, pssh, robustness }` (`systemID` は必須、それ以外は任意)。
  `authzURL` は `CmsfDrmUrl`、`robustness` は任意の文字列 (空文字列も受理する) である。
  値の検証は `laURL` / `certURL` / `authzURL` の `url` が空文字列でないこと、`pssh` が Base64 であること、
  FairPlay の `certURL` 必須など。`Debug` は URL と `pssh` の値を秘匿する
- `CmsfDrmUrl { url, kind }` (`url` は必須、JSON key `type` に対応する `kind` は任意)
- `CmsfEmsg { scheme_id_uri, value }` (`schemeIdUri` は必須、`value` は任意)。
  `CmsfEmsg::matches(scheme_id_uri, value)` は `scheme_id_uri` の完全一致で判定し、`value: None` は任意の値、
  `Some("")` は空の値だけ、それ以外は完全一致で照合する
- `CmsfScheme` の variant は `Cenc` / `Cbcs` (`cenc` / `cbcs`)。`CmsfScheme::as_str() -> &'static str` は JSON に書く値を返す
- `CMSF_FAIRPLAY_SYSTEM_ID` は FairPlay Streaming の `systemID`
- `CMSF_CLEARKEY_SYSTEM_ID` はカタログの ClearKey の `systemID` (`e2719d58-a985-b3c9-781a-b030af78d30e`)、`CMSF_COMMON_SYSTEM_ID` は ClearKey の PSSH box に載せる W3C Common SystemID (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`)。2 つは別物である (§5.4)
- SAP Type timeline の eventType は `CMSF_SAP_TYPE_EVENT_TYPE` (`org.ietf.moq.cmsf.sap`)

`MsfTrack` と `MsfCloneTrack` は `max_grp_sap_starting_type` (`maxGrpSapStartingType`) /
`max_obj_sap_starting_type` (`maxObjSapStartingType`) (`Option<u64>`) を持つ (draft-ietf-moq-cmsf-02 §3.7.4)。
`MsfTrack` と `MsfCloneTrack` は `emsg: Option<Vec<CmsfEmsg>>` を持ち、cmaf の track だけが JSON の `emsg` を持てる (§3.7.5)。
空配列、同じ `schemeIdUri` と `value` の重複、`value` なしの entry と同じ `schemeIdUri` の併用は拒否する。
`MsfCloneTrack` の `max_grp_sap_starting_type` / `max_obj_sap_starting_type` /
`content_protection_ref_ids` / `emsg` は `None` が親からの継承を表す。

`CmsfSapTypeRecord { group_id, object_id, sap_type, time_ms }` (すべて必須) は SAP Type timeline の 1 record である
(draft-ietf-moq-cmsf-02 §3.8.1)。`time_ms` は SAP type 1〜3 では T_SAP、SAP type 0 では Object 内の全 sample の
最も早い presentation time である。`Vec<CmsfSapTypeRecord>::try_from(&MsfEventTimeline)` と
`MsfEventTimeline::try_from(&[CmsfSapTypeRecord])` で双方向に変換し、どちらも違反は `InvalidCatalog` にする。
eventType が `org.ietf.moq.cmsf.sap` の track は `depends` に対象 media track 名ちょうど 1 要素を MUST で持つ (§3.8.2)。

SAP Type timeline の逐次適用状態として `CmsfSapTypeTimeline` がある。`apply_independent` / `apply_incremental` は
payload だけを適用し、`apply_object` は timeline track の Object Location から適用する。`apply_object` は Object ID 0 を
independent、2 番目以降を incremental として扱い、適用済みの最新 Group より前の Object と重複・逆順の Object は
`CmsfSapTypeTimelineOutcome::Ignored` にする。成功時は `Replaced` / `IncrementalApplied` を返す。`records` / `get` / `to_timeline` で現在の record 列を読める。
`accessibleWindowTime` による record の除外は行わない。

Event Message box (`emsg`) の codec は example 共有クレート `moq-codec` の `moq_codec::emsg` にある。
`EventMessage` と `EventMessagePresentationTime` (`Delta` が version 0、`Absolute` が version 1) を持ち、
`encode_box` / `decode_box` で完全な box を扱う。moq-pub は cmaf 映像のキーフレーム Object に Event Message box を
生成し、moq-sub は cmaf Object の `moof` より前の box を解析して `tracing::info!` でログに出す。
moq-sub は cmaf の track-property initData、音声の `streamMapping=object` にも対応する。
moq-pub は `--sap-timeline` で cmaf 映像に対応する SAP Type timeline track (`sap-timeline`) を追加し、各 media Object と
同じ Group ID / Object ID で independent timeline (Object ID 0) または incremental update (Object ID 1 以降) を送る。
moq-sub は映像 track 選択後に `select_sap_type_timeline_track` で対応する track を探して自動購読し、Track Property の
`MSF_COMPRESSION` に従って `decode_event_timeline` で decode した timeline を `CmsfSapTypeTimeline::apply_object` へ
適用する。record は保持するが再生には使わず、公開 API やイベントチャネルは追加していない。

### Timeline

```rust
use shiguredo_moqt::msf::{
    MsfCompression, MsfMediaTimeline, MsfEventTimeline,
    encode_media_timeline, decode_media_timeline,
    encode_event_timeline, decode_event_timeline,
};

fn encode_media_timeline(
    timeline: &MsfMediaTimeline,
    compression: MsfCompression,
) -> Result<Vec<u8>, MessageError>
fn decode_media_timeline(
    data: &[u8],
    compression: MsfCompression,
) -> Result<MsfMediaTimeline, MessageError>
fn encode_event_timeline(
    timeline: &MsfEventTimeline,
    compression: MsfCompression,
) -> Result<Vec<u8>, MessageError>
fn decode_event_timeline(
    data: &[u8],
    compression: MsfCompression,
) -> Result<MsfEventTimeline, MessageError>
```

`compression` は MSF_COMPRESSION property (0x78) の値である。`MsfCompression::Gzip` のときだけ gzip 圧縮 / 展開し、`None` のときは magic byte があっても自動展開しない (draft-ietf-moq-msf-02 §12.1.1)。

### URI

```rust
use shiguredo_moqt::msf::uri::{parse_msf_uri, parse_msf_fragment};

fn parse_msf_uri(uri: &str) -> Result<MsfUri, MessageError>
fn parse_msf_fragment(fragment: &str) -> Result<MsfFragment, MessageError>
```

`MsfFragment` は `parameter_values` / `connection_types` / `wallclock_ranges` / `mediatime_ranges` / `location_ranges` / `cat_tokens` のアクセサを持つ。

### カタログの組み立て (`msf::catalog_builder`)

publisher が送るカタログを組み立てる。`VideoTrackParams` / `AudioTrackParams` / `CatalogSyncParams` を受け取り、role / codec / 解像度 / ビットレート / targetLatency / renderGroup / packagingMetadata / maxGopDuration / maxGroupDuration と initDataList、root の contentProtections を設定する。

```rust
use shiguredo_moqt::msf::catalog_builder::{
    AudioTrackParams, CatalogEmsgParams, CatalogSyncParams, EventTimelineTrackParams, VideoTrackParams,
    build_catalog_json, build_catalog_json_with_emsg, build_catalog_json_with_event_timelines,
    build_catalog_json_with_event_timelines_and_emsg,
};
use shiguredo_moqt::msf::CmsfContentProtection;

fn build_catalog_json(
    video: Option<&VideoTrackParams<'_>>,
    audio: Option<&AudioTrackParams<'_>>,
    sync: CatalogSyncParams,
    cat_tokens: &[Vec<u8>],
    content_protections: &[CmsfContentProtection],
) -> Result<Vec<u8>, MessageError>
```

`build_catalog_json` の引数は変えずに、cmaf 映像 track の `emsg` を設定する
`build_catalog_json_with_emsg` (`CatalogEmsgParams { scheme_id_uri, value }`) と、event timeline track を追加する
`build_catalog_json_with_event_timelines` (`EventTimelineTrackParams`) がある。両方を同時に設定する
`build_catalog_json_with_event_timelines_and_emsg` もあり、`video`、`audio`、`event_timelines`、`sync`、`cat_tokens`、
`content_protections`、`emsg: Option<CatalogEmsgParams<'_>>` を順に受け取る。SAP Type timeline track は
`event_type` に `CMSF_SAP_TYPE_EVENT_TYPE`、`depends` に対象 media track 名 1 要素を渡す。
`CATALOG_PUBLISHER_PRIORITY` (media の既定値 128 より高い 64) も公開する。

### カタログの受信状態 (`msf::receiver`)

受信したカタログ Object を §5 の配置規則で適用する。各 Group の Object ID 0 は独立したカタログ、以降は delta であり、最新 Group より前の Object と重複・逆戻りの Location は無視する。

```rust
use shiguredo_moqt::msf::receiver::{MsfCatalogObject, MsfCatalogReceiver};

impl MsfCatalogObject {
    pub fn decode_with_object_properties(
        location: Location,
        payload: &[u8],
        properties_bytes: Option<&[u8]>,
        track_compression: Option<MsfCompression>,
        fragment: &str,
    ) -> Result<Self, MessageError>
    pub fn decode_with_compression(
        location: Location,
        payload: &[u8],
        compression: MsfCompression,
        fragment: &str,
    ) -> Result<Self, MessageError>
}

impl MsfCatalogDocument {
    pub fn decode_with_variables(
        buf: &[u8],
        compression: MsfCompression,
        fragment: &str,
    ) -> Result<Self, MessageError>
}

impl MsfCatalogReceiver {
    pub fn new(catalog_namespace: TrackNamespace) -> Self
    pub fn catalog(&self) -> Option<&MsfCatalog>
    pub fn apply(&mut self, object: MsfCatalogObject)
        -> Result<MsfCatalogApplyOutcome, MessageError>
}
```

`track_compression` が `None` のときは Track Property が無いことを表す。Track と Object の両方に MSF_COMPRESSION があると §12.1 の MUST NOT として `MalformedTrack` になる。
`fragment` は catalog を取得した URI の `#` 以降全体 (`msf:` を含む) であり、圧縮展開の後に変数置換する。fragment が無い場合は空文字列を渡す。`decode_with_variables` も同じ順序で展開と変数置換を行う。

### 購読する track の選択 (`msf::selection`)

```rust
use shiguredo_moqt::msf::selection::{
    SubscribedTrackLatency, TrackRole, catalog_target_latency_ms, resolve_track_namespace,
    select_event_timeline_track, select_sap_type_timeline_track, select_track,
};

fn resolve_track_namespace(track: &MsfTrack, inherited: &TrackNamespace)
    -> Result<TrackNamespace, MessageError>
fn select_track<'a>(catalog: &'a MsfCatalog, role: TrackRole,
    supported: impl Fn(&str) -> bool) -> Option<&'a MsfTrack>
fn select_event_timeline_track<'a>(catalog: &'a MsfCatalog,
    event_type: &str, media_track_name: &str) -> Option<&'a MsfTrack>
fn select_sap_type_timeline_track<'a>(catalog: &'a MsfCatalog,
    media_track_name: &str) -> Option<&'a MsfTrack>
fn catalog_target_latency_ms(tracks: &[MsfTrack],
    subscribed: &[SubscribedTrackLatency]) -> Option<i64>
```

`select_track` は loc / locmaf / cmaf の packaging と予約 role を満たし、codec が種別に合い、`supported` が
真を返す最初の track を返す。locmaf の track は `LOCMAF_VERSION` と一致する version を持ち、`initRef` が
`inline` の `initDataList` entry を指す場合だけ候補になる。cmaf の track は initRef の解決と CMAF Header の
前提検査を呼び出し側が行い、`contentProtectionRefIDs` を持つ保護された cmaf も候補に含める。inline は
`initDataList`、track-property は SUBSCRIBE_OK の Track Property から CMAF Header を解決する (moq-sub は
track-property を購読後に解決する)。復号の可否と `encryptionScheme` の有無は呼び出し側が判定する
(draft-ietf-moq-cmsf-02 §3.1 / §5.1 / §5.2.2)。`supported` は利用側のデコーダが扱える codec かを表す述語である。

`select_event_timeline_track` は `packaging == EventTimeline`、指定の `eventType`、`depends` に指定の media track 名
1 要素を持つ track を `tracks` から選ぶ。`select_sap_type_timeline_track` は eventType に
`CMSF_SAP_TYPE_EVENT_TYPE` を渡す wrapper である。どちらも `publishTracks` は対象にしない。

### Group の境界と Group ID (`msf::group`)

```rust
use shiguredo_moqt::msf::group::{
    GopTracker, accepts_new_group_request, catalog_max_duration_ms,
    keyframe_interval_frames, next_group_id, next_initial_group_id,
};

fn next_initial_group_id(candidate_ms: u64, last: &mut u64) -> Option<u64>
fn next_group_id(current: u64) -> Option<u64>
fn accepts_new_group_request(next_group_id: u64, current_group_id: Option<u64>) -> bool
fn keyframe_interval_frames(fps: u32, gop_duration_ms: u32) -> u32
fn catalog_max_duration_ms(fps: u32, gop_duration_ms: u32) -> u64
```

`GopTracker` は入力フレームの Timestamp の差分からキーフレームを強制する時点を決める。`NEW_GROUP_REQUEST` による要求は `request_new_group` で予約し、直前の Group が最小長に達した後の最初の入力フレームで要求する。

### MSF_COMPRESSION の解決 (`msf::compression`)

```rust
use shiguredo_moqt::msf::compression::resolve;

fn resolve(track: Option<MsfCompression>, object: Option<MsfCompression>)
    -> Result<MsfCompression, MessageError>
```

Track と Object の両方に property があると `MalformedTrack` になる (draft-ietf-moq-msf-02 §12.1 の MUST NOT)。

### multi-variant track switching (`msf::variant`)

```rust
use shiguredo_moqt::msf::variant::{
    TrackSwitchState, VariantPackaging, VariantTrack, allocate_alt_group_group_ids,
    select_initial_variant, switch_target, validate_multi_variant_packaging,
};
```

publisher 側は §4.3 の packaging を検証し、subscriber 側は §6.3 の switch point で購読先を切り替える。実際の SUBSCRIBE / UNSUBSCRIBE と decoder の再初期化は利用側が行う。
`validate_multi_variant_packaging` は cmaf の `keyframeSpacing` が 1 以上であることと、各 Group の Object 数が
`keyframeSpacing` と一致することを入力メタデータから検証する。altGroup 内の Object の media duration 一致は
入力メタデータにも catalog にも値が無いため検証しない。

## LOCMAF (`locmaf`)

draft-einarsson-moq-locmaf-02 の LOCMAF packaging を扱う。CMAF chunk の moof ヘッダを小さな tagged field に変え、
mdat payload をそのまま MOQT Object の payload として運ぶ低遅延向けの packaging である。カタログの `packaging` は
`locmaf`、`packagingMetadata` の `version` は `0.4` である (§5)。CMAF Header の解析と ISO BMFF の構造検証は
利用側の責務であり、本モジュールは Object の要素列 codec、in-group の full / delta 参照状態、正規形 CMAF chunk の
再構成を提供する (§6, §18)。

```rust
use core::ops::Range;

use bytes::Bytes;
use shiguredo_moqt::locmaf::{
    ELEMENT_TYPE_DELTA_HEADER, ELEMENT_TYPE_FULL_HEADER, ELEMENT_TYPE_GEN_BOX,
    ELEMENT_TYPE_RAW_BOXES, LOCMAF_VERSION, LocmafCenc, LocmafChunk, LocmafError,
    LocmafGenBox, LocmafGroupState, LocmafHeaderKind, LocmafObject, LocmafSubsampleMap,
    LocmafTencDefaults, LocmafTrackDefaults, LocmafTrexDefaults,
};

// genBox と tenc 既定値の構築
fn LocmafGenBox::new(box_name: [u8; 4], payload: impl Into<Bytes>) -> LocmafGenBox
fn LocmafTencDefaults::unprotected() -> LocmafTencDefaults

// Object の要素列 codec (§7, §9)
fn LocmafObject::decode(payload: &[u8]) -> Result<LocmafObject, LocmafError>
fn LocmafObject::decode_bytes(payload: Bytes) -> Result<LocmafObject, LocmafError>
fn LocmafObject::new_raw_boxes(boxes: impl Into<Bytes>) -> Result<LocmafObject, LocmafError>
fn LocmafObject::raw_boxes(&self) -> Option<&[u8]>
fn LocmafObject::raw_boxes_bytes(&self) -> Option<&Bytes>
fn LocmafObject::header_kind(&self) -> Option<LocmafHeaderKind>
fn LocmafObject::gen_boxes(&self) -> &[LocmafGenBox]
fn LocmafObject::mdat_payload(&self) -> &[u8]
fn LocmafObject::encode(&self) -> Result<Vec<u8>, LocmafError>

// in-group の full / delta 参照状態 (§3, §11, §12)
fn LocmafGroupState::new(track_defaults: LocmafTrackDefaults) -> LocmafGroupState
fn LocmafGroupState::reset(&mut self)
fn LocmafGroupState::has_reference(&self) -> bool
fn LocmafGroupState::apply(&mut self, object: &LocmafObject)
    -> Result<Option<LocmafChunk>, LocmafError>
fn LocmafGroupState::encode_full(&mut self, chunk: &LocmafChunk)
    -> Result<LocmafObject, LocmafError>
fn LocmafGroupState::encode_delta(&mut self, chunk: &LocmafChunk)
    -> Result<LocmafObject, LocmafError>

// 正規形 CMAF chunk の再構成と frame interface (§15, §16)
fn LocmafChunk::reconstruct(&self, track_defaults: &LocmafTrackDefaults)
    -> Result<Vec<u8>, LocmafError>
fn LocmafChunk::sample_byte_range(&self, index: usize) -> Option<Range<usize>>
fn LocmafChunk::sample_byte_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_
fn LocmafChunk::sample_duration_at(&self, index: usize) -> Option<u32>
fn LocmafChunk::sample_flags_at(&self, index: usize) -> Option<u32>
fn LocmafChunk::sample_composition_time_offset(&self, index: usize) -> Option<i32>
fn LocmafChunk::sample_initialization_vector(&self, index: usize) -> Option<&[u8]>
fn LocmafChunk::sample_subsample_range(&self, index: usize) -> Option<Range<usize>>
fn LocmafChunk::sample_subsample_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_
```

| 定数 | 値 |
| --- | --- |
| `LOCMAF_VERSION` | `"0.4"` |
| `ELEMENT_TYPE_GEN_BOX` | `1` |
| `ELEMENT_TYPE_FULL_HEADER` | `2` |
| `ELEMENT_TYPE_DELTA_HEADER` | `3` |
| `ELEMENT_TYPE_RAW_BOXES` | `4` |

| 型 | 内容 |
| --- | --- |
| `LocmafObject` | LOCMAF Object payload の要素列 (moof を持つ形と rawBoxes の形) |
| `LocmafHeaderKind` | `Full` / `Delta` |
| `LocmafGenBox` | moof より前の ISO BMFF box |
| `LocmafChunk` | 1 chunk の effective 値。`reconstruct` の入力になる |
| `LocmafGroupState` | group 内の full / delta 参照状態と encode |
| `LocmafTrackDefaults` | CMAF Header から取り出した再構成の既定値 |
| `LocmafTrexDefaults` | trex の既定値 |
| `LocmafTencDefaults` | tenc の既定値。`LocmafTrackDefaults::tenc` は保護されていない track で `None` |
| `LocmafCenc` / `LocmafSubsampleMap` | CENC の per-sample IV と subsample map |
| `LocmafError` | codec のエラー。セッション終了コードへの写像は利用側の責務 |

`LocmafChunk` は `sample_count` / `base_media_decode_time` / `sequence_number` / `sample_description_index` /
`sample_durations` / `sample_sizes` / `sample_flags` / `composition_time_offsets` / `cenc` / `gen_boxes` /
`mdat_payload` を持つ。`LocmafTrackDefaults` は `track_id` / `timescale` / `handler_type` / `has_edit_list` /
`trex` / `tenc` を持ち、CMAF Header の単一 trak、mdhd、trex、tenc から組み立てる (§6)。`handler_type` と
`has_edit_list` は hdlr と elst から取り、正規形の `trun` version の決定に使う (§15.1)。

受信側は `LocmafGroupState::new` で track の既定値を渡し、`LocmafObject::decode_bytes` → `LocmafGroupState::apply` →
`LocmafChunk::reconstruct` の順に呼ぶ。
`decode_bytes` は入力の `Bytes` の範囲を共有するため、小さい payload を長く保持する場合は独立した領域へ写す。
`apply` は rawBoxes Object で `Ok(None)` を返し、参照状態を reset する (§9.3)。group の開始時と Object 欠落時には
`reset` を呼び、次の full chunk または rawBoxes Object から再開する (§3)。rawBoxes Object は `raw_boxes()` の
bytes をそのまま CMAF chunk として使う (§9.4)。

送信側は `LocmafChunk` を組み立てて `encode_full` / `encode_delta` に渡す。`encode_delta` は参照状態が無い場合と、
BMDT が前の chunk の sample duration の合計から導出した値と一致しない場合に `LocmafError::DeltaWithoutReference` /
`LocmafError::ChunkMismatch` を返すため、その場合は `encode_full` に切り替える (§12.2)。できた
`LocmafObject` は `LocmafObject::encode` で Object のバイト列にする。rawBoxes は
`LocmafObject::new_raw_boxes` で作る。

`LocmafError` は Object の要素列、field、sample size、CENC、box と mdat のサイズ、参照状態の違反を表す。
主な variant は `UnexpectedEof` / `UnknownElementType` / `InvalidElementOrder` / `DuplicateFieldId` /
`InvalidHeaderKind` / `MissingRequiredField` / `InvalidListLength` / `InvalidSampleSize` / `InvalidCenc` /
`CencOnUnprotectedTrack` / `DeltaWithoutReference` / `ChunkMismatch` である (全 variant は enum を参照する)。

`LocmafChunk::reconstruct` は genBox* → moof → mdat の順に正規形を組み立てる (§15.2)。`tfhd` の flag、`trun` の
version、`data_offset`、mdat のヘッダ、`saio` の offset は §15.4〜§15.8 のとおりに固定する。再構成した box の
ISO BMFF 構造は検証しないため、media pipeline に渡す前に利用側が検証する (§18)。

購読する track の選択には `msf::selection` の `is_locmaf_packaging` / `locmaf_init_ref_is_inline` を使える。
`is_locmaf_packaging` は `LOCMAF_VERSION` と一致する version を持つ track だけを真にし、
`locmaf_init_ref_is_inline` は `initRef` が `inline` の `initDataList` entry を指すかを返す (§5, §6)。

## FETCH 応答の計画 (`fetch_cache`)

publish 済み Object を Group 単位で時間窓だけ保持し、FETCH に配る Object と End of Unknown Range の位置を決める。

```rust
use bytes::Bytes;
use shiguredo_moqt::fetch_cache::{FetchPlan, MediaCache};

impl MediaCache {
    pub fn new(duration_ms: u64) -> Self
    pub fn duration_ms(&self) -> u64
    pub fn tick(&mut self, now_ms: u64)
    pub fn insert(
        &mut self,
        namespace: &TrackNamespace,
        track_name: &[u8],
        location: Location,
        properties: &LocProperties,
        payload: Bytes,
    ) -> Result<(), MessageError>
    pub fn insert_without_properties(
        &mut self,
        namespace: &TrackNamespace,
        track_name: &[u8],
        location: Location,
        payload: Bytes,
    )
    pub fn largest(&self, namespace: &TrackNamespace, track_name: &[u8]) -> Option<Location>
    pub fn plan(
        &mut self,
        namespace: &TrackNamespace,
        track_name: &[u8],
        group_order: Option<u8>,
        start: Location,
        end: Location,
    ) -> FetchPlan<'_>
}
```

現在時刻は `tick` で渡す。`FetchPlan::entries` が応答に書く entry の並びを返す。
`payload` は `Bytes` をそのまま保持する。大きな受信バッファのスライスを渡すと、保持している間は元の割り当て全体が残るため、小さい payload は独立した領域へ写す。

## MOQT URI (`moqt_uri`)

```rust
use shiguredo_moqt::moqt_uri::{MoqtFragment, ServerUrl, parse_url, same_session_url};

fn parse_url(url: &str) -> Result<ServerUrl, MoqtUriError>
fn same_session_url(current: &ServerUrl, target: &ServerUrl) -> bool
```

`ServerUrl` は authority / path / fragment / MSF fragment / `cat` トークンを保持する。`Debug` は機密値 (query、fragment の value、`cat`、userinfo) を実値で表示しない。`MoqtUriError` は `core::error::Error` を実装する。

## LOC の意味解釈と組み立て (`loc`)

```rust
use shiguredo_moqt::loc::{
    LocProperties, TimestampKind, timestamp_kind, timestamp_us,
};

fn timestamp_us(timestamp: Option<u64>, timescale: Option<u64>) -> Option<i64>
fn timestamp_kind(timestamp: Option<u64>, timescale: Option<u64>) -> TimestampKind

impl LocProperties {
    pub fn video_object(timestamp: u64, timescale: Option<u64>, is_keyframe: bool,
        video_config: Option<&[u8]>) -> Self
    pub fn audio_object(timestamp: u64, timescale: Option<u64>,
        audio_config: Option<&[u8]>) -> Self
    pub fn timestamp_us(&self) -> Option<i64>
    pub fn timestamp_kind(&self) -> TimestampKind
    pub fn video_frame_marking_is_keyframe(&self) -> Option<bool>
}
```

`TimestampKind` は `None` / `WallClock` / `MediaTime` である。OpusHead は `loc::audio_config::OpusHead` の `new` / `encode` / `parse` で扱う。

## SUBSCRIBE / FETCH の定石パラメータ (`message_parameter`)

```rust
use shiguredo_moqt::message_parameter::{
    audio_subscribe_parameters, catalog_subscribe_parameters, fetch_range_parameters,
    plan_fetch_range, video_subscribe_parameters, with_rendezvous_timeout,
};

fn video_subscribe_parameters(last: Option<Location>) -> MessageParameters
fn audio_subscribe_parameters(last: Option<Location>) -> MessageParameters
fn with_rendezvous_timeout(parameters: MessageParameters, timeout_ms: u64)
    -> MessageParameters
fn plan_fetch_range(largest: Option<Location>, groups: u64)
    -> Option<(Location, Location)>
fn fetch_range_parameters(start: Location, end: Location) -> MessageParameters
fn catalog_subscribe_parameters(subscriber_priority: u8) -> MessageParameters
```

### SETUP の構築 (`parameter`)

```rust
use shiguredo_moqt::parameter::build_client_setup_options;

fn build_client_setup_options(
    path: Option<&str>,
    authority: Option<&str>,
    impl_name: &str,
    cat_tokens: &[Vec<u8>],
    max_filter_ranges: Option<u64>,
) -> SetupOptions
```

`max_filter_ranges` が `Some(n)` のとき SETUP に `MAX_FILTER_RANGES` を載せ、`None` では載せない。
n は 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS / FETCH に対する全 Range Filter の Range 総数で、
FILL_PARAMETERS 内側の Range Filter も含む。moq-pub は `Some(16)`、moq-sub と既存の呼び出しは
`None` を使う。

PATH / AUTHORITY は QUIC 接続時だけ渡す。WebTransport では §9.1.1 / §9.1.2 の MUST NOT により `None` を渡す。

### エラーコードの分類 (`error`)

```rust
use shiguredo_moqt::error::{MessageError, PublishDoneKind, publish_done_kind};

impl MessageError {
    pub fn session_termination_code(&self) -> Option<u64>
    pub fn data_stream_termination_code(&self) -> Option<u64>
}

fn publish_done_kind(status_code: u64) -> PublishDoneKind
```

`PublishDoneKind` は `TrackEnded` / `GoingAway` / `Error` である。

## C4M (`c4m`)

draft-ietf-moq-c4m-02 (CAT-4-MOQT) の認可トークンを扱う。CBOR (RFC 8949) / COSE (RFC 9052) / CWT (RFC 8392) / CAT (CTA-5007-B) を含む。
draft-02 の標準形式は COSE 形式の CAT と CWT 形式の DPoP proof である。compact 形式と旧 JWT 形式の proof は互換 API であり、新しい実装では使わない。

```rust,no_run
// この例は aws-lc-rs feature が有効な場合のサンプルである
#[cfg(feature = "aws-lc-rs")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
use shiguredo_moqt::c4m::cat::{
    CatToken, CatTokenBuilder, ClaimValidationOptions, VerifyOptions,
};
use shiguredo_moqt::c4m::crypto::aws_lc_rs::AwsLcRsCrypto;
use shiguredo_moqt::c4m::crypto::CoseKey;
use shiguredo_moqt::c4m::{MoqtAction, MoqtClaim, MoqtScope};

let crypto = AwsLcRsCrypto::new();
let key = CoseKey::symmetric([0xab; 32]);

// 発行 (認可サーバー側): 標準の COSE 形式
let token_bytes = CatTokenBuilder::new()
    .issuer("https://auth.example.com")
    .audience("https://relay.example.com")
    .expiration(1_700_086_400.0)
    .cwt_id(b"token-001".to_vec())
    .moqt(
        MoqtClaim::new().scope(
            MoqtScope::new([MoqtAction::Subscribe, MoqtAction::Fetch])
                .namespace_match(shiguredo_moqt::c4m::NamespaceMatch::Match(
                    shiguredo_moqt::c4m::Match::Exact(b"example.com".to_vec()),
                )),
        ),
    )
    .build_cose(&crypto, &key)?;

// 検証 (MoQ リレー / endpoint 側)
let token = CatToken::decode(&token_bytes)?;
token.verify_with(&crypto, &key, &VerifyOptions::default())?;
// revalidation_interval_seconds の既定は None (再検証できない) で、moqt-reval 付きトークンを拒否する
token.claims().validate(&ClaimValidationOptions {
    reference_time_seconds: 1_700_000_000.0,
    expected_issuers: &["https://auth.example.com"],
    ..Default::default()
})?;

// 署名とクレームの検証だけではまだ認可できない。moqt クレームの scope を確認する
assert!(token
    .claims()
    .authorize(MoqtAction::Subscribe, &[b"example.com"], b"live"));
Ok(())
}
```

`moqt` クレームは CBOR map で、キー 0 にスコープの配列を持つ。キー 0 以外の未知のキーは fail-closed で拒否する。
アクションは SETUP=1 から SUBSCRIBE_TRACKS=9 までで、旧 CLIENT_SETUP=0 は既知のアクションにしない。
`moqt` / `moqt-reval` の claim label は IANA 未割当であり、ライブラリは Private Use の -65537 / -65538 を暫定値として使う (`CLAIM_MOQT` / `CLAIM_MOQT_REVAL`)。旧 327 / 328 は alias にしない。

### 検証の責務

- `CatToken::decode` は構文を解析するだけで、署名も時刻も認可も検証しない。デコードできても認可できるとは限らない
- `CatToken::verify` は署名 / MAC だけを検証する。`CatToken::verify_with` は `VerifyOptions` を指定した場合に `alg` / `typ` も検証する。`CatClaims::validate` は `exp` / `nbf` / `iss` / `aud` と `moqt-reval` の受理可否を stateless に検証し、`CatClaims::authorize` は `moqt` クレームの scope だけを評価する。3 つを組み合わせても `catreplay` と DPoP は検証されない
- `catreplay` を含む bearer トークンは `CatToken::verify_bearer` を使う。`cnf` 付きトークンは `verify_bearer` が拒否する
- `cnf` 付きトークンは `CwtDpopProof::verify_against_cat_token` で proof とまとめて検証する。proof なしの `cnf` 付きトークンを認可してはいけない
- `CwtDpopProof::verify_signature` / `verify_key_binding` / `verify_freshness` などの個別 API は、それぞれの条件だけを検証する。受理判定には使わない
- 時計、I/O、接続識別子、再検証の実行、replay cache の所有は利用側の責務である
- `BearerReplayCache` と `CwtDpopReplayCache` は検証主体が全接続で共有する。接続ごとに作り直さない。両者はキーも保持期間も意味も異なるため、互いに代用しない

### bearer トークンの接続束縛

`catreplay` 1 は「単一接続での再利用だけを許す」の意味である。`cti` と `exp` が必須で、接続が終了してからも `exp` + leeway まで束縛を保持する。

```rust,no_run
// この例は aws-lc-rs feature が有効な場合のサンプルである
#[cfg(feature = "aws-lc-rs")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
use shiguredo_moqt::c4m::cat::{
    BearerReplayCache, BearerVerificationOptions, CatReplay, CatToken, CatTokenBuilder,
    VerifyOptions,
};
use shiguredo_moqt::c4m::crypto::aws_lc_rs::AwsLcRsCrypto;
use shiguredo_moqt::c4m::crypto::CoseKey;
use shiguredo_moqt::c4m::{Match, MoqtAction, MoqtClaim, MoqtScope, NamespaceMatch};

let crypto = AwsLcRsCrypto::new();
let key = CoseKey::symmetric([0xab; 32]);
let moqt_claim = MoqtClaim::new().scope(
    MoqtScope::new([MoqtAction::Subscribe])
        .namespace_match(NamespaceMatch::Match(Match::Exact(b"example.com".to_vec()))),
);

// catreplay 1 のトークンは cti と exp が必須
let token_bytes = CatTokenBuilder::new()
    .issuer("https://auth.example.com")
    .expiration(1_700_086_400.0)
    .cwt_id(b"token-001".to_vec())
    .cat_replay(CatReplay::SingleConnection)
    .moqt(moqt_claim)
    .build_cose(&crypto, &key)?;
let token = CatToken::decode(&token_bytes)?;

// cache は検証主体で共有する。接続ごとに作らない
let mut cache = BearerReplayCache::new(60.0)?;
token.verify_bearer(&crypto, &key, &BearerVerificationOptions {
    reference_time_seconds: 1_700_000_000.0,
    expected_issuers: &["https://auth.example.com"],
    expected_audiences: &[],
    // 再検証できない受信者は None を渡す。moqt-reval 付きトークンは拒否される
    revalidation_interval_seconds: None,
    verify_options: VerifyOptions::default(),
    action: MoqtAction::Subscribe,
    namespace: &[b"example.com"],
    track_name: b"live",
    connection_id: connection_id,
}, &mut cache)?;
Ok(())
}
```

`catreplay` 0 または省略は保護なし、2 は実装定義であり、本実装の bearer 検証は 2 を未対応として拒否する。

### CWT 形式の DPoP proof

draft-02 §4.2 の proof は COSE_Sign1 で、protected ヘッダに `alg` / `typ` / `kccs` を持つ。
`actx` / `ath` の claim label は `TBD_ACTX` / `TBD_ATH` であり、IANA の割当も未確定である。
`CwtDpopProofCodec::new(actx_label, ath_label)` に呼び出し側が決めた label を渡し、発行、デコード、検証で同じ設定を使う。
ライブラリが独自の label を正式値として割り当てることはない。

`kccs` の `cnf` にはクライアントの公開鍵を COSE_Key で入れ、トークンの `cnf` には `ckt` (5、RFC 9679) または `jkt` (323、RFC 7638) を入れる。
`ckt` は `CoseKey::cose_key_thumbprint_sha256`、`jkt` は `Jwk::from_cose_key` と `Jwk::thumbprint_sha256` で計算できる。
`ath` はリレーに提示された CAT のバイト列そのものの SHA-256 であり、`CatToken::raw_token()` を使う。

```rust,no_run
// この例は aws-lc-rs feature が有効な場合のサンプルである
#[cfg(feature = "aws-lc-rs")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
use shiguredo_moqt::c4m::cat::{
    CatToken, ClaimValidationOptions, VerifyOptions, CAT_CONTENT_TYPE,
};
use shiguredo_moqt::c4m::cose::Algorithm;
use shiguredo_moqt::c4m::crypto::aws_lc_rs::AwsLcRsCrypto;
use shiguredo_moqt::c4m::crypto::{CoseCrypto, CoseKey, DigestAlgorithm};
use shiguredo_moqt::c4m::dpop::{
    CwtAuthorizationContext, CwtDpopProofClaims, CwtDpopProofCodec, CwtDpopReplayCache,
    CwtDpopVerification, MOQT_AUTHORIZATION_CONTEXT_TYPE,
};
use shiguredo_moqt::c4m::MoqtAction;

// 未定義の変数は利用側の文脈で用意する疑似コードである
let crypto = AwsLcRsCrypto::new();

// actx / ath の label は未確定。呼び出し側が決めた同じ値を発行、デコード、検証で使う。
// ここでは例示用の値を使っている。仕様で label が確定したら置き換える
let actx_label = -70001;
let ath_label = -70002;
let codec = CwtDpopProofCodec::new(actx_label, ath_label)?;

// cnf の ckt は COSE_Key の SHA-256 サムプリント (RFC 9679)
let expected_ckt = client_public_key.cose_key_thumbprint_sha256(&crypto)?;
let token = CatToken::decode(&token_bytes)?;
let token_confirmation = token.claims().confirmation.as_ref().expect("token has cnf");
assert_eq!(token_confirmation.ckt(), Some(expected_ckt.as_slice()));

// 発行
let ath = crypto.digest(DigestAlgorithm::Sha256, token.raw_token())?;
let proof_bytes = codec.build(&crypto, &client_key, &CwtDpopProofClaims {
    cti: b"proof-001".to_vec(),
    issued_at: unix_now as i64,
    authorization_context: CwtAuthorizationContext {
        context_type: String::from(MOQT_AUTHORIZATION_CONTEXT_TYPE),
        action: MoqtAction::Subscribe.key(),
        namespace: Some(vec![b"example.com".to_vec()]),
        track_name: Some(b"live".to_vec()),
        raw: Vec::new(),
    },
    access_token_hash: ath,
    raw: Vec::new(),
})?;

// 一括検証。CAT の署名、クレーム、scope と proof の全条件を判定する
let namespace: &[&[u8]] = &[b"example.com"];
let proof = codec.decode(&proof_bytes)?;
let mut replay_cache = CwtDpopReplayCache::new(300.0)?;
proof.verify_against_cat_token(&crypto, &CwtDpopVerification {
    token: &token,
    token_key: &token_key,
    token_verify_options: VerifyOptions {
        expected_algorithm: Some(Algorithm::HmacSha256),
        expected_type: Some(CAT_CONTENT_TYPE),
    },
    claim_options: ClaimValidationOptions {
        reference_time_seconds: unix_now,
        clock_tolerance_seconds: 60.0,
        expected_issuers: &["https://auth.example.com"],
        expected_audiences: &["https://relay.example.com"],
        revalidation_interval_seconds: None,
    },
    action: MoqtAction::Subscribe,
    namespace: Some(namespace),
    track_name: Some(b"live"),
    codec,
    default_window_seconds: 60.0,
}, &mut replay_cache)?;
Ok(())
}
```

- 既存の発行者が JWK サムプリントを使う場合は `jkt` で束縛できる

```rust,no_run
// この例は aws-lc-rs feature が有効な場合のサンプルである
#[cfg(feature = "aws-lc-rs")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
use shiguredo_moqt::c4m::jwk::Jwk;

// 既存の発行者が JWK サムプリント (RFC 7638) を使う場合は jkt で束縛する
let jkt = Jwk::from_cose_key(&client_public_key)?.thumbprint_sha256(&crypto)?;
let _ = jkt;
Ok(())
}
```

- `CwtDpopProofCodec::new` は `actx` と `ath` が同じ値になる設定、および CWT の予約・登録済み claim key (0〜8) と衝突する設定を拒否する
- `CwtDpopProof::verify_against_cat_token` は CAT の署名、クレーム、scope、proof の署名、`ckt` / `jkt` の鍵束縛、`ath`、`actx`、鮮度、`cti` の replay をまとめて検証する。`moqt-reval` の受理可否は `claim_options` で判定し、再検証そのものは実行しない
- `CwtDpopReplayCache` は proof の `cti` 用で、bearer の `BearerReplayCache` と代用し合わない
- CWT 形式の proof を MOQT の AUTHORIZATION_TOKEN に載せる方法は仕様で未定義である。独自の envelope を決めない

### 旧 JWT 形式 (互換 API)

旧 draft-01 の JWT 形式の proof は `DpopProof` / `DpopProofBuilder` / `DpopReplayCache` で扱える。
`DpopProof::verify_against_cat_token` と `verify_against_cat_token_with` は proof の署名、`ath`、`cnf` の JWK サムプリントとの一致、actx (action に応じた `resource` の検証を含む)、鮮度、`jti` の replay を検証するが、CAT の署名、クレーム、scope は検証しない。呼び出し側が別途検証すること。
`resource` の検証は action ごとに異なる。
SETUP は `moqt://<authority>` の形式だけを検証し (小文字の `moqt://`、空でない authority、クエリ / フラグメント / パス / userinfo / 空白 / 制御文字なし)、`tns` / `tn` は比較しない。
namespace 操作は `tns` と、actx とクエリの両方に `tn` がある場合の `tn` を検証する。
track 操作は `tns` と、actx に `tn` がある場合の `tn` を検証する。
SETUP では `verify_target` を呼ばず、actx の `tn` の存在だけを要求する。
`DpopVerification::confirmation_key3` は `cnf` の key 3 の解釈で、既定は `ConfirmationKey3Interpretation::IanaKid` である。`Confirmation::jkt()` は IANA 登録の 323 だけを返し、key 3 は `jkt_with` と `kid` に解釈を渡して取り出す。旧形式の検証は 323 を優先し、323 が無い場合は `C4mDraftJkt` を指定したときだけ key 3 を JWK サムプリントとして参照する。key 3 は IANA では `kid` である。
旧形式の `DpopReplayCache` は `max_window_seconds` (既定 300 秒、`DEFAULT_MAX_WINDOW_SECONDS`) で記録を保持し、現在の proof のウィンドウでは古い記録を破棄しない。`with_max_window` で主体が受け入れる `catdpop` ウィンドウの最大値以上に設定すること。proof のウィンドウが最大値を超えると `ReplayWindowTooLarge` で拒否する。

### 残る制約

- Composite claims (`or` / `and` / `nor`) は評価しない。`CatClaims::raw` に保持するだけで、複合クレームの中の `moqt` は読めない
- `catreplay` 2 は実装定義であり、bearer 検証では未対応として拒否する
- `moqt-reval` は `revalidation_interval_seconds` (既定 `None` = 再検証できない) で受理可否を判定し、`None` では値が 0 でも拒否する。再検証そのものは実行しないため、`Some(x)` で非ゼロの `moqt-reval` を持つトークンを受理した場合はその間隔以内で検証し直すこと (0 は再検証しない)
- `cnf` と `catreplay` 1 / 2 が併存するトークンは、意味が未定義のため一括検証 API では受理しない
- RSA 署名は未対応

主な API:

```rust
// トークンの発行 / 検証
use shiguredo_moqt::c4m::cat::{
    BearerReplayCache, BearerVerificationOptions, CatClaims, CatReplay, CatToken,
    CatTokenBuilder, ClaimValidationOptions, Confirmation, VerifyOptions,
};
use shiguredo_moqt::c4m::cose::CoseEncodingOptions;
use shiguredo_moqt::c4m::crypto::{CoseCrypto, CoseKey};
fn CatTokenBuilder::build_compact(&self, crypto: &dyn CoseCrypto, key: &CoseKey) -> Result<String, CatError>
fn CatTokenBuilder::build_cose(&self, crypto: &dyn CoseCrypto, key: &CoseKey) -> Result<Vec<u8>, CatError>
fn CatTokenBuilder::build_cose_with(&self, crypto: &dyn CoseCrypto, key: &CoseKey, options: &CoseEncodingOptions) -> Result<Vec<u8>, CatError>
fn CatTokenBuilder::cat_replay(self, cat_replay: CatReplay) -> CatTokenBuilder
fn CatTokenBuilder::cose_key_thumbprint(self, thumbprint: impl Into<Vec<u8>>) -> CatTokenBuilder
fn CatTokenBuilder::jwk_thumbprint(self, thumbprint: impl Into<Vec<u8>>) -> CatTokenBuilder
fn CatToken::decode(input: &[u8]) -> Result<CatToken, CatError>
fn CatToken::decode_moqt_auth_token(token_type: u64, value: &[u8]) -> Result<CatToken, CatError>
fn CatToken::verify(&self, crypto: &dyn CoseCrypto, key: &CoseKey) -> Result<(), CatError>
fn CatToken::verify_with(&self, crypto: &dyn CoseCrypto, key: &CoseKey, options: &VerifyOptions) -> Result<(), CatError>
fn CatToken::verify_bearer(&self, crypto: &dyn CoseCrypto, key: &CoseKey, options: &BearerVerificationOptions<'_>, cache: &mut BearerReplayCache) -> Result<(), CatError>
fn CatClaims::validate(&self, options: &ClaimValidationOptions<'_>) -> Result<(), ClaimValidationError>
fn CatClaims::authorize(&self, action: MoqtAction, namespace: &[&[u8]], track_name: &[u8]) -> bool
fn CatClaims::get(&self, key: i64) -> Option<&Value>

// moqt クレーム
use shiguredo_moqt::c4m::{Match, MoqtAction, MoqtClaim, MoqtScope, NamespaceMatch};
fn MoqtClaim::authorize(&self, action: MoqtAction, namespace: &[&[u8]], track_name: &[u8]) -> bool
fn MoqtScope::allows(&self, action: MoqtAction, namespace: &[&[u8]], track_name: &[u8]) -> bool
fn MoqtAction::from_key(key: i64) -> Option<MoqtAction>
fn MoqtAction::authorization_context(self) -> Option<&'static str>

// cnf と catreplay
fn CatReplay::key(self) -> i64
fn CatReplay::from_key(key: i64) -> Option<CatReplay>
fn Confirmation::ckt(&self) -> Option<&[u8]>
fn Confirmation::jkt(&self) -> Option<&[u8]>
fn Confirmation::jkt_with(&self, interpretation: ConfirmationKey3Interpretation) -> Option<&[u8]>
fn Confirmation::kid(&self, interpretation: ConfirmationKey3Interpretation) -> Option<&[u8]>
fn BearerReplayCache::new(leeway_seconds: f64) -> Result<BearerReplayCache, BearerReplayError>
fn BearerReplayCache::check_and_bind(&mut self, cti: &[u8], connection_id: &[u8], retain_until: f64, reference_time_seconds: f64) -> Result<(), BearerReplayError>

// DPoP (旧 JWT 形式)
use shiguredo_moqt::c4m::cat::ConfirmationKey3Interpretation;
use shiguredo_moqt::c4m::dpop::{DpopProof, DpopProofBuilder, DpopReplayCache, DpopVerification};
fn DpopProof::decode(input: &str) -> Result<DpopProof, DpopError>
fn DpopProof::verify_key_binding(&self, crypto: &dyn CoseCrypto, confirmation: &Confirmation, interpretation: ConfirmationKey3Interpretation) -> Result<(), DpopError>
fn DpopProof::verify_against_token(&self, crypto: &dyn CoseCrypto, request: &DpopVerification<'_>, replay_cache: Option<&mut DpopReplayCache>) -> Result<(), DpopError>
fn DpopProof::verify_against_cat_token(&self, crypto: &dyn CoseCrypto, token: &CatToken, action: MoqtAction, namespace: &TrackNamespace, track_name: &[u8], reference_time_seconds: f64, default_window_seconds: f64, replay_cache: Option<&mut DpopReplayCache>) -> Result<(), DpopError>
fn DpopProof::verify_against_cat_token_with(&self, crypto: &dyn CoseCrypto, token: &CatToken, action: MoqtAction, confirmation_key3: ConfirmationKey3Interpretation, namespace: &TrackNamespace, track_name: &[u8], reference_time_seconds: f64, default_window_seconds: f64, replay_cache: Option<&mut DpopReplayCache>) -> Result<(), DpopError>
fn DpopReplayCache::new() -> DpopReplayCache
fn DpopReplayCache::with_max_window(max_window_seconds: f64) -> Result<DpopReplayCache, DpopError>
fn DpopReplayCache::max_window_seconds(&self) -> f64
fn DpopReplayCache::check_and_record(&mut self, jti: &str, issued_at: f64, window_seconds: f64, reference_time_seconds: f64) -> Result<(), DpopError>

// DPoP (CWT 形式)
use shiguredo_moqt::c4m::dpop::{
    CwtAuthorizationContext, CwtDpopProof, CwtDpopProofClaims, CwtDpopProofCodec,
    CwtDpopReplayCache, CwtDpopVerification,
};
fn CwtDpopProofCodec::new(actx_label: i64, ath_label: i64) -> Result<CwtDpopProofCodec, DpopError>
fn CwtDpopProofCodec::build(&self, crypto: &dyn CoseCrypto, key: &CoseKey, claims: &CwtDpopProofClaims) -> Result<Vec<u8>, DpopError>
fn CwtDpopProofCodec::decode(&self, bytes: &[u8]) -> Result<CwtDpopProof, DpopError>
fn CwtDpopProof::verify_signature(&self, crypto: &dyn CoseCrypto) -> Result<(), DpopError>
fn CwtDpopProof::verify_key_binding(&self, crypto: &dyn CoseCrypto, confirmation: &Confirmation) -> Result<(), DpopError>
fn CwtDpopProof::verify_against_cat_token(&self, crypto: &dyn CoseCrypto, request: &CwtDpopVerification<'_>, cache: &mut CwtDpopReplayCache) -> Result<(), DpopError>
fn CwtDpopReplayCache::new(max_window_seconds: f64) -> Result<CwtDpopReplayCache, DpopError>
fn CwtDpopReplayCache::check_and_record(&mut self, cti: &[u8], issued_at: f64, reference_time_seconds: f64, window_seconds: f64) -> Result<(), DpopError>

// 鍵のサムプリント
use shiguredo_moqt::c4m::jwk::Jwk;
fn CoseKey::cose_key_thumbprint_sha256(&self, crypto: &dyn CoseCrypto) -> Result<Vec<u8>, CryptoError>
fn Jwk::from_cose_key(key: &CoseKey) -> Result<Jwk, JwkError>
fn Jwk::thumbprint_sha256(&self, crypto: &dyn CoseCrypto) -> Result<Vec<u8>, JwkError>
```

- 直列化は COSE 形式 (COSE_Sign1 / COSE_Mac0、CWT タグは任意) と旧 compact 形式の両方をデコードできる。発行は `build_cose` を標準とする
- 暗号実装は `aws-lc-rs` feature でのみ提供する。既定ビルドは no_std のままで、`CoseCrypto` trait と鍵表現だけを持つ。CAT / COSE / DPoP / JWT / JWK の検証・発行 API は `&dyn CoseCrypto` を受け取るため、外部のバックエンドを渡せる
- 対応アルゴリズムは HMAC 256/384/512、ES256/384/512、EdDSA (Ed25519)。RSA は未対応

## その他

```rust
// varint
use shiguredo_moqt::varint;
fn encode(val: u64, buf: &mut Vec<u8>)
fn decode(buf: &[u8]) -> Result<(u64, usize), MessageError>
fn checked_len(len: u64, remaining: usize) -> Result<usize, MessageError>
fn encoded_len(val: u64) -> usize

// name
use shiguredo_moqt::name::{
    parse_name, parse_name_with_percent_encoding, parse_namespace, parse_track_name,
    serialize_name, serialize_namespace, serialize_track_name,
};
fn serialize_name(namespace: &TrackNamespace, track_name: &[u8]) -> String
fn parse_name(s: &str) -> Result<(TrackNamespace, Vec<u8>), NameParseError>
fn parse_name_with_percent_encoding(s: &str) -> Result<(TrackNamespace, Vec<u8>), NameParseError>
fn serialize_namespace(namespace: &TrackNamespace) -> String
fn parse_namespace(s: &str) -> Result<TrackNamespace, NameParseError>
fn serialize_track_name(track_name: &[u8]) -> String
fn parse_track_name(s: &str) -> Result<Vec<u8>, NameParseError>

// grease
use shiguredo_moqt::grease::{generate, is_grease};
fn generate(n: u64) -> Option<u64>
fn is_grease(value: u64) -> bool

// subgroup_tracker
use shiguredo_moqt::subgroup_tracker::{
    MAX_TRACKED_SUBGROUP_KEYS_PER_TRACK_ALIAS, SubgroupStreamState, SubgroupTracker,
};
fn new() -> SubgroupTracker
fn open(&mut self, track_alias: u64, group_id: u64, subgroup_id: u64) -> Result<(), MessageError>
fn mark_fin(&mut self, track_alias: u64, group_id: u64, subgroup_id: u64, last_object_id: Option<u64>) -> Result<(), MessageError>
fn mark_reset(&mut self, track_alias: u64, group_id: u64, subgroup_id: u64, reliable_size: Option<u64>)
fn mark_stop_sending(&mut self, track_alias: u64, group_id: u64, subgroup_id: u64)
fn get(&self, track_alias: u64, group_id: u64, subgroup_id: u64) -> Option<&SubgroupStreamState>
fn remove_track_alias(&mut self, track_alias: u64)
fn record_priority(
    &mut self,
    track_alias: u64,
    group_id: u64,
    subgroup_id: u64,
    publisher_priority: u8,
) -> Result<(), MessageError>
fn check_object_after_fin(
    &self,
    track_alias: u64,
    group_id: u64,
    subgroup_id: u64,
    object_id: u64,
) -> Option<&'static str>
fn SubgroupStreamState::can_reopen(&self) -> bool
```

`SubgroupTracker` は FIN を最優先の終端理由として扱う。`ClosedFin` のキーへの `mark_reset` / `mark_stop_sending` は状態を変えず、FIN 後の再オープンは拒否される (draft-ietf-moq-transport-23 §11.3.2 / §2.2)。
`SubgroupStreamState::ClosedFin` は値を持たず、FIN 前の最終 Object ID は tracker が状態とは別に保持する (状態エントリの無いキーの FIN も記録し、§12.1 条件 2/3 の検出に使う)。
`track_alias` ごとの追跡キー数が `MAX_TRACKED_SUBGROUP_KEYS_PER_TRACK_ALIAS` (100,000) を超えると、終端済みキーは 3 つの表からまとめて破棄される。`Open` のキーは破棄しない。破棄されたキーは未知キーとして再オープンでき、条件 1〜3 の検出はそのキーについては行われない (known limitation)。

```rust
// playout::stretch
use shiguredo_moqt::playout::stretch::{
    PreemptiveExpansion, compress, compress_with_history, conceal, concealment_end_gain,
    is_time_stretch_available, preemptively_expand,
};
fn compress(
    channels: &mut [&mut [f32]],
    sample_rate: u32,
    max_length_change_samples: usize,
) -> isize
fn compress_with_history(
    channels: &mut [&mut [f32]],
    sample_rate: u32,
    max_length_change_samples: usize,
    history: &[Vec<f32>],
) -> isize
fn preemptively_expand(
    channels: &[Vec<f32>],
    history: &[Vec<f32>],
    sample_rate: u32,
    max_length_change_samples: usize,
) -> PreemptiveExpansion
fn conceal(
    channels: &[&[f32]],
    output: &mut [&mut [f32]],
    sample_rate: u32,
    conceal_us: i64,
) -> isize
fn concealment_end_gain(conceal_us: i64) -> f32
fn is_time_stretch_available(sample_rate: u32) -> bool
```

```rust
// playout::expansion
use shiguredo_moqt::playout::expansion::{ExpandAudioError, expand_audio};
fn expand_audio(
    channels: &[&[f32]],
    sample_rate: u32,
    history: Option<&[&[f32]]>,
) -> Result<Vec<Vec<f32>>, ExpandAudioError>
```

```rust
// playout::predictor
use shiguredo_moqt::playout::predictor::generate_unvoiced;
fn generate_unvoiced(
    coefficients: &[f64; AUDIO_PREDICTOR_ORDER],
    history: &[f64; AUDIO_PREDICTOR_HISTORY_SIZE],
    frames: usize,
    state: u32,
    innovation: f64,
    limit: f64,
    polarity: f64,
) -> Option<Vec<f32>>
```

```rust
// playout::gap
use shiguredo_moqt::playout::gap::{AUDIO_GAP_FADE_US, MaterializedGap, materialize};
fn materialize(
    previous: Option<&[Vec<f32>]>,
    current: &mut [&mut [f32]],
    sample_rate: u32,
    gap_us: i64,
    conceal_us: i64,
) -> MaterializedGap
```

```rust
// playout::splice_fade
use shiguredo_moqt::playout::splice_fade::{
    AudioSpliceEdge, AudioSpliceEdges, cross_fade_head, fade_splice_edge, fade_splice_edge_i16,
    interpolate_splice_gap, merge_faded_planes, smooth_splice_head, splice_fade_samples,
};
fn splice_fade_samples(length: usize, sample_rate: u32) -> usize
fn fade_splice_edge(channels: &mut [&mut [f32]], sample_rate: u32, edge: AudioSpliceEdge)
fn fade_splice_edge_i16(channels: &mut [&mut [i16]], sample_rate: u32, edge: AudioSpliceEdge)
fn interpolate_splice_gap(previous: &[&[f32]], next: &[&[f32]], frames: usize) -> Vec<Vec<f32>>
fn cross_fade_head(
    continuation: &[&[f32]],
    channels: &[&[f32]],
    sample_rate: u32,
) -> Vec<Vec<f32>>
fn smooth_splice_head(
    previous: &[&[f32]],
    channels: &[&[f32]],
    sample_rate: u32,
) -> Vec<Vec<f32>>
fn merge_faded_planes(
    planes: &[&[f32]],
    sample_rate: u32,
    edges: AudioSpliceEdges,
) -> Vec<f32>
```

```rust
// playout::buffer
use shiguredo_moqt::playout::buffer::{
    MAX_PRESENTATION_LAG_US, PlayoutBuffer, PlayoutNearestSelection,
};
fn new(max_queued_frames: usize, track: Track) -> PlayoutBuffer<T>
fn enqueue(&mut self, item: T, timestamp_us: Option<i64>, timeline: &PlayoutTimeline) -> Vec<T>
fn select_nearest(
    &mut self,
    target_us: i64,
    tolerance_us: i64,
    max_late_us: i64,
    selection_target_us: i64,
    timeline: &PlayoutTimeline,
) -> PlayoutNearestSelection<T>
fn presentation_time_us(
    &self,
    timestamp_us: Option<i64>,
    timeline: &PlayoutTimeline,
) -> Option<i64>
fn playout_delay_us(&self, timeline: &PlayoutTimeline) -> Option<i64>
fn len(&self) -> usize
fn is_empty(&self) -> bool
fn clear(&mut self) -> Vec<T>
```

```rust
// media_clock
use shiguredo_moqt::media_clock::WallClockMapper;
fn new() -> WallClockMapper
fn observe(&mut self, media_us: i64, wall_clock_us: i64)
fn to_wall_clock_us(&mut self, media_us: i64, fallback_wall_clock_us: Option<i64>) -> Option<i64>
fn offset_us(&self) -> Option<i64>
fn reset(&mut self)
```

```rust
// playout::scheduler
use shiguredo_moqt::playout::scheduler::{
    AudioPlayoutCommit, AudioPlayoutCommitError, AudioPlayoutConfig, AudioPlayoutDecision,
    AudioPlayoutInput, AudioPlayoutPlan, AudioPlayoutPlay, AudioPlayoutScheduler,
};
fn new() -> AudioPlayoutScheduler
fn with_config(config: AudioPlayoutConfig) -> AudioPlayoutScheduler
fn config(&self) -> AudioPlayoutConfig
fn schedule(&mut self, input: AudioPlayoutInput) -> AudioPlayoutPlan
fn commit(
    &mut self,
    plan: AudioPlayoutPlan,
    actual: AudioPlayoutCommit,
) -> Result<AudioPlayoutPlay, AudioPlayoutCommitError>
fn record_rendered_concealment(&mut self, concealed_us: i64, count: u64)
fn record_media_drop(&mut self)
fn last_end_us(&self) -> Option<i64>
fn note_underrun(&mut self, now_us: i64)
fn rebases(&self) -> u64
fn drops(&self) -> u64
fn compressed_us(&self) -> i64
fn concealed_us(&self) -> i64
fn concealments(&self) -> u64
fn expanded_us(&self) -> i64
fn lateness_us(&self) -> i64
fn reset(&mut self)
fn reset_stats(&mut self)
```

```rust
// playout::timeline
use shiguredo_moqt::playout::timeline::{
    AudioPlayoutDelayStats, DelayBreakdown, PlayoutTimeline, TimelineConfig, Track,
    UnsharedReason,
};
fn new() -> PlayoutTimeline
fn with_config(config: TimelineConfig) -> PlayoutTimeline
fn config(&self) -> TimelineConfig
fn observe(&mut self, track: Track, wall_clock_us: i64, timestamp_us: i64)
fn observe_audio_output_lead(&mut self, lead_us: i64, wall_clock_us: i64)
fn observe_audio_arrival_delay(&mut self, delay_us: Option<i64>, wall_clock_us: i64)
fn compression_deadband_us(&self, default_us: i64) -> i64
fn audio_delay_stats(&self) -> AudioPlayoutDelayStats
fn set_target_latency_ms(&mut self, target_latency_ms: i64)
fn target_latency_ms(&self) -> i64
fn target_latency_limited_us(&self) -> i64
fn presentation_delay_us(&self) -> Option<i64>
fn playout_delay_us(&self) -> Option<i64>
fn presentation_extra_delay_us(&self) -> Option<i64>
fn video_delay_us(&self) -> Option<i64>
fn present_us(&self, track: Track, timestamp_us: i64) -> Option<i64>
fn record_presentation(
    &mut self,
    track: Track,
    timestamp_us: i64,
    presented_wall_clock_us: i64,
)
fn record_presentation_with_target(
    &mut self,
    track: Track,
    timestamp_us: i64,
    presented_wall_clock_us: i64,
    target_wall_clock_us: Option<i64>,
)
fn skew_us(&self, now_us: i64) -> Option<i64>
fn audio_output_skew(
    &self,
    now_us: i64,
    position_at: impl FnOnce(i64) -> Option<AudioOutputMediaPosition>,
) -> Option<AudioOutputSkew>
fn record_untimed_video_presentation(&mut self)
fn has_timestamp_discontinuity(&self, track: Track, wall_clock_us: i64, timestamp_us: i64) -> bool
fn discard_audio_output_observations(&mut self)
fn audio_presentation_epoch(&self) -> u64
fn sharing_bases(&self) -> bool
fn unshared_reason(&self) -> UnsharedReason
fn delay_breakdown(&self) -> DelayBreakdown
fn audio_arrival_delay_us(&self) -> Option<i64>
fn generation(&self) -> u64
fn reset_track(&mut self, track: Track)
fn reset(&mut self)

// playout::timeline (free functions)
use shiguredo_moqt::playout::timeline::{
    audio_arrival_delay_us, audio_arrival_delay_us_with_min, playout_delay_percentile,
    playout_queue_cap_us, sync_compensation_limit_us,
};
fn audio_arrival_delay_us(learned_delay_us: i64) -> i64
fn audio_arrival_delay_us_with_min(learned_delay_us: i64, minimum_delay_us: i64) -> i64
fn sync_compensation_limit_us(base_difference_us: i64, buffer_difference_us: i64) -> i64
fn playout_delay_percentile(frame_interval_us: Option<i64>) -> i64
fn playout_queue_cap_us(max_queued_frames: usize, frame_interval_us: Option<i64>) -> i64
```

```rust
// playout::timing
use shiguredo_moqt::playout::scheduler::AudioPlayoutPlay;
use shiguredo_moqt::playout::timing::{
    AudioPendingCapture, AudioPlayoutGap, AudioPlayoutMiss, AudioPlayoutTimingSnapshot,
    AudioPlayoutTimingStats, MAX_PENDING_RESERVATIONS,
};
fn new() -> AudioPlayoutTimingStats
fn with_window_us(window_us: i64) -> AudioPlayoutTimingStats
fn record_play(&mut self, play: AudioPlayoutPlay, output_position_us: i64)
fn record_repair_scheduled(&mut self, repair_id: u64, play: AudioPlayoutPlay, output_position_us: i64)
fn record_repair_result(&mut self, repair_id: u64, accepted: bool)
fn record_miss(&mut self, miss: AudioPlayoutMiss)
fn record_stopped(&mut self, at_us: i64, position_us: i64)
fn record_stretch_unavailable(&mut self)
fn record_gap(&mut self, gap: AudioPlayoutGap)
fn record_rendered_gap(&mut self, uncovered_us: i64, count: u64, maximum_us: i64)
fn record_rendered_boundary(&mut self, maximum: f32, count: u64)
fn pending_end_us(&mut self, position_us: i64) -> Option<i64>
fn pending_us(&mut self, position_us: i64) -> i64
fn capture_pending_us(&mut self, position_us: i64) -> AudioPendingCapture
fn captured_pending_us(&self, capture: &AudioPendingCapture) -> i64
fn has_unconfirmed_repairs(&self) -> bool
fn clear_reservations(&mut self)
fn discard_unconfirmed_repairs(&mut self)
fn record_underrun(&mut self, underrun_us: i64)
fn snapshot(&mut self, now_us: i64) -> AudioPlayoutTimingSnapshot
fn reset(&mut self)
```

```rust
// playout::render_position / playout::output_sync
use shiguredo_moqt::playout::output_sync::{
    AUDIO_OUTPUT_HISTORY_US, AudioOutputMediaPosition, AudioOutputSkew, AudioOutputSync,
    VIDEO_SELECTION_MAX_CORRECTION_US, video_selection_target_us,
};
use shiguredo_moqt::playout::render_position::{
    AudioRenderMediaAnchor, AudioRenderPosition, AudioRenderPositionSource, AudioRenderedKind,
    AudioRenderedPositionSpan,
};
fn new(sample_rate: NonZeroU32) -> AudioRenderPosition
fn record(&mut self, source: AudioRenderPositionSource, first_frame: i64, end_frame: i64)
fn take_positions(&mut self) -> Vec<AudioRenderedPositionSpan>
fn reset(&mut self)
fn new(output_sample_rate: NonZeroU32) -> AudioOutputSync
fn record(&mut self, spans: &[AudioRenderedPositionSpan], epoch: u64)
fn position_at(&self, frame: i64, epoch: u64) -> Option<AudioOutputMediaPosition>
fn clear(&mut self, first_usable_frame: i64)
fn video_selection_target_us(
    base_target_us: i64,
    audio_media_presentation_us: Option<i64>,
    refresh_us: i64,
) -> i64
```

```rust
// playout::reservation_order
use shiguredo_moqt::playout::reservation_order::{
    AudioReservationOrder, AudioReservationPlacement, AudioReservationRepair,
    AudioReservationRepairError, OrderedAudioMedia, OrderedAudioTimestampKind,
};
fn new() -> AudioReservationOrder
fn plan(
    &mut self,
    media: Option<&OrderedAudioMedia>,
    writable_from_us: i64,
    timestamp_discontinuity: bool,
) -> AudioReservationPlacement
fn commit_append(
    &mut self,
    media: Option<&OrderedAudioMedia>,
    start_at_us: i64,
    played_us: i64,
    basis: AudioPlayoutBasis,
)
fn commit_repair(&mut self, repair: AudioReservationRepair) -> Result<(), AudioReservationRepairError>
fn reset_timestamp_order(&mut self)
fn reset(&mut self)
```

`playout::stretch` は 8 kHz / 16 kHz / 32 kHz / 48 kHz と 44.1 kHz に対応する
(`is_time_stretch_available` で確かめられる)。44.1 kHz は解析用の信号だけを 48 kHz の
格子へ換算し、求めた周期を元のサンプルレートへ戻す。戻り値は長さの変化 (圧縮は負、
伸長は正、0 は操作なし) である。`compress` はピッチ周期 1 つ分を削り、削る位置は
クロスフェードで波形を打ち消さない位置から選ぶ。`compress_with_history` は直前の実音
(最大 30 ms) を解析の履歴に使い、5 / 10 ms の短いフレームでも現在の切断位置で周期が
続いているときだけ削る。
`preemptively_expand` は再同期で浅くなった到着基準の深さを戻す時間伸長であり、
20 ms 以上の音では直前の実音 10 ms と今回の実音を重ね、20 ms 未満では最大 30 ms の
履歴の先頭で重ねて周期 1 つ分を足す。`conceal` は末尾の周期で欠落を埋め、
利得は末尾へ向けて `concealment_end_gain` まで下げる。

`playout::expansion` は出力側で生成する最大 100 ms の続き音を作る。周期が確かな音では `stretch::conceal` の周期補間を使い、それ以外は `playout::predictor` の線形予測へ非周期の励振を入れて合成する。末尾 5 ms が完全な無音なら続き音も無音にする。周期音の音量は周期全体を含む今回の実音で制限する。非周期音は長い履歴から係数を、末尾 5 ms の予測残差から励振の大きさを求め、直前の音量の傾きと既定の減衰 (6.25 ms で 0.9 倍) の小さい方で減衰させる (WebRTC NetEq Expand を参考にしたが、上流とのビット一致ではない)。
`playout::predictor` の `generate_unvoiced` は moqt-js の Wasm カーネル (`audioPredictor.c`) を Rust へ移した数値カーネルであり、JavaScript と同じ演算順序で 12 次の積和を行う。

`playout::resample` は出力のサンプルレートへの変換である。`resample_block` は同じレートとアップサンプリングを線形補間し、
ダウンサンプリングを `ResampleKernel` の Blackman 窓付き sinc で帯域制限する。`start_output_frame` は入力の先頭に対応する出力の
サンプル位置であり、ブロックを連続して変換するときは前のブロックの終端に合わせて進める。同じレート比で繰り返し変換する場合は
`resample_block_with_kernel` に `ResampleKernel` を渡し、係数の生成を 1 回に抑える。フレームをまたぐ連続 PCM のキュー
(`AudioRenderQueue`) は持たない。

`playout::gap` は再生の隙間を材料化する。出力が FIFO (積んだ順に鳴らす) の場合は隙間を積まないと後続が早く鳴って出力が枯れるため、`materialize` は要求した隙間の全長ぶんの音を必ず返す。隙間は先頭から `playout::expansion` の続き音で埋め、残りは無音にする。
続き音は `splice_fade::smooth_splice_head` で直前の音へ接続し、末尾 2 ms を描画前に 0 へ減衰させる (欠落と復帰で同じ波形を読むため、100 ms 付近の欠落から戻る境界に段差を残さない)。続き音を作れないときは、直前の音の最終サンプルから 0 へ 2 ms で減衰させる。今回の音の先頭は、続き音の `[隙間の長さ, 隙間の長さ + 2 ms)` (範囲外は 0) から 2 ms でクロスフェードする。`current` の先頭は書き換わるため `&mut` で渡す。
`MaterializedGap::predicted_samples` は隙間の先頭のうち予測した波形のサンプル数、`merged_head_samples` は今回の音の先頭で混合したサンプル数であり、媒体位置の記録 (`playout::render_position`) で予測した区間と混合した区間を分けるのに使う。`concealed_us` は計器へ渡す補間の長さである。

`playout::splice_fade` は音声の境目をフェードで繋ぐ。`fade_splice_edge` / `fade_splice_edge_i16` は配信側で捨てたフレームの端を 2 ms で 0 へ落とす。
出力側では `interpolate_splice_gap` (直前の末尾から次の先頭への直線)、`cross_fade_head` (補間の続きから実音の先頭へ 2 ms で移る)、`smooth_splice_head` (周期補間の先頭に段差があるときだけ接続を滑らかにする)、`merge_faded_planes` (チャンネルごとの音声をフェードして `f32-planar` へ戻す) を使う。

`playout::scheduler` は目標の時刻に従って音を並べ、間に合わない音は時間圧縮で目標へ戻す。
`AudioPlayoutInput::timestamp_us` が `None` の音 (TIMESTAMP が無い、時刻の候補を区別できない) は到着基準で直前の音の終わりへつなぎ、媒体時刻と再生時刻の対応を残さない。`AudioPlayoutDecision::Drop` は予約の上限を超えた音だけであり、順序が逆転した古い音を捨てるかは呼び出し側が `playout::reservation_order` で決め、捨てた数は `record_media_drop` で数える。
`schedule` は計画 (`AudioPlayoutPlan`) を返すだけで、予約位置も統計も進めない。
呼び出し側が時間圧縮、時間伸長、サンプルへの丸めを適用して出力へ積んだ後に、実際の
開始位置と長さ (`AudioPlayoutCommit`) で `commit` する。`commit` は `AudioPlayoutPlay`
(`arrival_us` / `target_start_us` / `start_at_us` / `played_us` / `basis`) を返すので、
それをそのまま `AudioPlayoutTimingStats::record_play` へ渡す。加工や投入に失敗した計画は
次の計画で失効し、古い計画や二重の確定は `AudioPlayoutCommitError` で拒否される。
`AudioPlayoutDecision::Play` の `total_gap_us` は前の音の終わりから今回の開始までの全長 (`AUDIO_PLAYOUT_MIN_CONCEAL_US` の 500 µs や `AUDIO_PLAYOUT_MAX_CONCEAL_US` の 100 ms で切り捨てない)、`conceal_us` はそのうち補間してよい長さ、`expand_us` は到着基準で予定が到着 + 再生の遅れより不感帯以上に前のときに要求する時間伸長の長さである。
要求を経由せず出力側が補間した量は `record_rendered_concealment` で足せる。出力が枯れたときは、枯れた時間を隙間として二重に数えないよう `note_underrun` に今の時刻を渡す (moqt-rs の出力は FIFO であり、moqt-js には無い)。
圧縮の不感帯は `AudioPlayoutInput::stretch_min_us` (無ければ `AUDIO_PLAYOUT_STRETCH_MIN_US` の 20 ms) であり、時刻基準と到着基準の両方が使う。呼び出し側が `PlayoutTimeline::compression_deadband_us` の値 (5〜20 ms) を渡す。低遅延の指定があるときは、学習前の不感帯も下限の半分 (5〜20 ms) に抑える。
並べすぎの判定は、時刻基準では `delay_us` と `presentation_delay_us` の大きい方に、到着基準では `arrival_delay_us` に、`AUDIO_PLAYOUT_BACKLOG_US` (250 ms) を足した値を超えるかで行う (遅れが 50 ms のとき合計 300 ms = `AUDIO_PLAYOUT_MAX_DELAY_US`)。上限は時間圧縮の成否に関係なく、未加工の音の終端で検査する。

`playout::buffer` は復号したフレームを目標表示時刻に合わせて選ぶキューである。
`select_nearest` は、目標表示時刻から `max_late_us` より古いフレームを先に `dropped` として捨て、`target - max_late` から `selection_target + tolerance` の範囲で `selection_target_us` に最も近い 1 枚を `draw` として選ぶ (同距離なら先に積んだ方)。
`selection_target_us` は鳴っている音声の媒体位置で補正した選択の目標であり、補正しないときは `target_us` と同じ値を渡す。破棄の期限と遅れの判定は補正前の `target_us` で行う。
選んだフレームより前のフレームも `dropped` として返す。`draw_late` は選んだフレームの表示時刻が `target - tolerance` より古い場合に true になる (遅れて提示する逃げ道を使ったとき)。
目標に合うフレームが無く未来のフレームだけなら `draw` は None になり、何も描かずに待つ。期限切れを捨てた後の先頭が表示時刻を決められないフレーム (積んだときの世代が今と違うフレームを含む) なら、それを同じ機会に描く (届いた順に 1 枚ずつ)。
上限 (`TimelineConfig::video_queue_limit`) を超えたフレームは `enqueue` が古い方から返す。
moqt-rs には vsync が無く、呼び出し側のループ周期 (example は 1 ms) ごとに 1 枚選ぶ。`MAX_PRESENTATION_LAG_US` (20 ms) は「表示時刻を過ぎたフレームを 20 ms まで遅れて描く」上限ではなく、表示できるフレームが無いときだけ遅れて提示する逃げ道の上限である。提示遅延がある出し先 (moqt-js の generator 経路に相当) では、その分を足した値を `max_late_us` へ渡す。

`media_clock` はデバイスが返すメディア時刻を Unix epoch の壁時計へ換算する。`observe` で「壁時計 − メディア時刻」の最小値を目標にし、`to_wall_clock_us` でその目標へ向けて 1 回の換算につきメディア時刻の差の半分未満だけ動かす (換算した TIMESTAMP が戻らない)。

`playout::timeline` は表示時刻 = TIMESTAMP + 基準の遅れ + 表示の遅れを返す。基準の遅れは直近 10 秒の (復号の出力の時刻 − TIMESTAMP) の最小値である。
音声の表示の遅れは、直近 2 秒の到着の揺らぎの百分位と直近 1 秒の実出力の先行量の
p95 を足し、`audio_arrival_delay_us_with_min` で設定した下限 (既定 50 ms) と上限 100 ms の
間に切った自動予算である (`observe_audio_output_lead` と `observe_audio_arrival_delay` で
観測を足す)。下限は `TimelineConfig::audio_min_delay_us` で 0〜100 ms から選べる
(moqt-js の `audio.minDelayMs`)。
映像の表示の遅れは揺らぎの百分位 (`playout_delay_percentile`。表示時刻の後に届くフレームが 1 秒に 1 枚になる値で、下限 0.95) を、既定 500 ms と表示待ちのキューが吸収できる長さの小さい方で切った値である。追いつき中の出力と、停滞後にまとめた復号、長い停止の最初の出力は分布へ入れない。
`observe` のたびに観測を足し、`present_us` で表示時刻を、`playout_delay_us` /
`video_delay_us` / `presentation_extra_delay_us` で jitter buffer の遅延を読む。
A/V 同期も `observe` のたびに動き、共有する表示時刻の下限を保持せず、現在の必要量を
毎回引き直す。基準を共有できるときは先行する側を後行側と同じ表示時刻へ揃え、固定の
5 ms 先行を残さない。5 ms (`TIMELINE_SYNC_MIN_DELTA_US`) は、基準を共有できず映像だけを
音声の到着基準へ合わせる場合の許容幅である。
基準の差が `TIMELINE_MAX_COMPENSATED_DIFFERENCE_US` (100 ms) を超えるか動き続けているときは基準を共有せず、音声が到着基準のときは映像だけを `audio_arrival_delay_us()` の値へ合わせる。出力の残差 (`record_presentation_with_target`) は 250 ms の時定数の重み付き平均で平滑化し (端数は四捨五入する)、映像の合わせ先へ足し、1 秒途切れたら失効させる。
映像の表示実績は、呼び出し側が描画を観測した時刻 (example は `poll_events()` の後) で
`record_presentation` へ記録する。write 時刻でも、画面に出た時刻でもない。
`skew_us(now_us)` の鮮度は、実績の新しい方ではなく渡した現在時刻で測る。
`audio_output_skew` は最後に提示した時刻付きの映像の提示時刻で、呼び出し側が引いた音声の媒体位置 (実音か補間か) と照合する (`record_untimed_video_presentation` の後は照合しない)。
同期の根拠には、各トラックの新しい復号出力が必要である。寿命はフレーム間隔の 3 倍 (500〜5,000 ms、間隔が不明なら 5,000 ms) であり、どちらかが失効すると共有の判定は `Unobserved` になり、停止した相手に合わせた補償を失効の時刻から毎秒 20 ms で戻す。復帰した側は到着間隔と媒体時刻の進行が揃うまで同期に使わない。同期の時計は復号出力、出力の先行量、到着基準の深さの観測だけで進み、表示の実績では進まない。媒体時刻が進まない出力と、壁時計が戻った出力は学習しない。
`has_timestamp_discontinuity` は観測を加えずに TIMESTAMP の段差を判定する。`discard_audio_output_observations` は出力の時計を取り直したときに音声の実績、残差、到着基準の深さ、実出力の先行量を捨てる。実出力の先行量は新しい観測が無くても 1 秒で失効する。
moqt-js 0885 の `presentationLatencyTicks` (推定表示時刻) は移植しておらず、推定は
選択の目標にだけ使う。表示の遅れの上限 (`MAX_PRESENTATION_LAG_US`) は映像が遅れて
描かれる量の上限であり、A/V のずれ (`skew_us`) にそのまま現れる。
`delay_breakdown` で内訳 (`AudioPlayoutDelayStats` を含む) を読める。
`targetLatency` は `TimelineConfig` か `set_target_latency_ms` で渡し、上限に収まらない分は
`target_latency_limited_us` で読める。`TimelineConfig` は `video_queue_limit`
(映像の表示待ちのキューの上限、枚)、`max_presentation_delay_ms` (表示の遅れの上限、
既定 500)、`target_latency_ms`、`audio_min_delay_us` (音声の待ち時間の下限、既定 50 ms) を
受ける。
(復号の出力の時刻 − TIMESTAMP) が基準から 2 秒以上離れると基準を取り直して `generation` が進む。

`playout::timing` は再生の観測値を記録して分布と累積を返す。`record_play` でスケジューラが決めた音を、`record_miss` で鳴らさなかった音を、`record_stopped` で停止時に切った予約を記録し、`snapshot` で余裕、鳴り始め、遅れの p50 / p95 / max と累積を読む。鳴らさなかった理由は `Backlog` / `StaleMedia` (順序が逆転した古い音) / `CatchUp` / `Error` / `Stopped` である。
停止台帳 (まだ鳴り終わっていない予約) は、記録時刻ではなく予約と同じ軸で出力が実際に鳴らした位置 (`output_position_us` / `position_us`) で刈る。刈る位置は戻らず、上限は `MAX_PENDING_RESERVATIONS` (2,048 件) である。既存の空きへの差し込みを持つ出力は `record_repair_scheduled` / `record_repair_result` で受理された分だけを台帳へ入れ、拒否を `repair_rejected_*` に数える。
`record_gap` は補間で埋まらなかった区間 (moqt-rs の FIFO 出力で予約時に材料化する経路の計器)、`record_rendered_gap` と `record_rendered_boundary` は出力側が実際に描画した未補間区間とバッファ境界の段差を記録する。`pending_us` / `pending_end_us` で停止時に鳴らし切るまでの残りを読める。`stretch_unavailable_frames` は時間圧縮も補間も使えないサンプルレート (8 kHz / 16 kHz / 32 kHz / 48 kHz / 44.1 kHz 以外) の音の数である。

`playout::render_position` と `playout::output_sync` は、実際に出力したサンプルの位置と音声の媒体時刻の対応を持つ。媒体時刻を持たせるのは未加工の実音と、実音の直後に連続する補間だけであり、未知の区間は補外しない。`AudioOutputSync::position_at` は出力の位置に鳴る媒体位置を返し、`video_selection_target_us` はそれを映像の提示時刻へ換算した値で選択の目標を補正する (表示周期の半分と 20 ms の小さい方まで)。

`playout::reservation_order` は予約の出力順と媒体上の未確定区間を分ける。後続の音は未着の音を待たずに予約し、遅着した古い音は既に空いている区間に全体が入り、先頭をまだ書ける場合だけ差し込む (`Repair`)。差し込めない古い音は `Drop` であり、新しい音の後ろへ追記しない。FIFO の出力では書ける位置が直前の予約の終端以降になるため差し込みは起きない。

`MessageError` は `Clone` 不可。後段へ持ち回る場合は再構築を検討する。

## 準拠仕様

- draft-ietf-moq-transport-23 - Media over QUIC Transport
  - <https://datatracker.ietf.org/doc/html/draft-ietf-moq-transport-23>
- draft-ietf-moq-loc-05 - Media over QUIC - Low Overhead Container
  - <https://datatracker.ietf.org/doc/html/draft-ietf-moq-loc-05>
- draft-ietf-moq-msf-02 - MOQT Streaming Format
  - <https://datatracker.ietf.org/doc/html/draft-ietf-moq-msf-02>
- draft-ietf-moq-cmsf-02 - CMAF compliant implementation of MOQT Streaming Format
  - <https://datatracker.ietf.org/doc/html/draft-ietf-moq-cmsf-02>
- draft-einarsson-moq-locmaf-02 - Low Overhead CMAF for Media over QUIC (LOCMAF) (individual draft)
  - <https://datatracker.ietf.org/doc/html/draft-einarsson-moq-locmaf-02>
- draft-ietf-moq-c4m-02 - Authorization scheme for MOQT using Common Access Tokens
  - <https://datatracker.ietf.org/doc/html/draft-ietf-moq-c4m-02>
- draft-nandakumar-moq-generic-dpop-proof-00 - Application-Agnostic Demonstration Proof of Possession (DPoP) Framework (旧 JWT 形式の互換 API)
  - <https://datatracker.ietf.org/doc/draft-nandakumar-moq-generic-dpop-proof/>
- RFC 8949 - Concise Binary Object Representation (CBOR)
  - <https://www.rfc-editor.org/rfc/rfc8949>
- RFC 9052 / RFC 9053 - CBOR Object Signing and Encryption (COSE)
  - <https://www.rfc-editor.org/rfc/rfc9052>
- RFC 8392 - CBOR Web Token (CWT)
  - <https://www.rfc-editor.org/rfc/rfc8392>
- RFC 8747 - Proof-of-Possession Key Semantics for CBOR Web Tokens (CWTs)
  - <https://www.rfc-editor.org/rfc/rfc8747>
- RFC 9528 - Ephemeral Diffie-Hellman Over COSE (EDHOC) (`kccs` ヘッダ)
  - <https://www.rfc-editor.org/rfc/rfc9528>
- RFC 9679 - CBOR Object Signing and Encryption (COSE) Key Thumbprint
  - <https://www.rfc-editor.org/rfc/rfc9679>

## 注意事項

- 型は定義元モジュールから import する。re-export は存在しない
- `Session` は sans-I/O の状態機械であり、I/O、非同期処理、MoQ リレーが担う namespace 発見 / 告知と forwarding は含まない。`poll_event()` の結果を I/O 層へ渡すのは利用側の責務
- `SendRequestError` のローカルエラー (`PeerGoawayReceived` / `LocalFilterMismatch` / `LocalDatagramTimeout`) は wire コードを持たない。wire コードとして公開 API に渡す必要はない (渡しても各レジストリの `*_INTERNAL_ERROR` に置換される)
- `ControlMessage` と各メッセージ構造体は `Clone` だが `Copy` ではない
- `MessageError` は `Clone` / `Copy` 不可
- 同梱の暗号実装 (`AwsLcRsCrypto`) で `c4m` の署名 / 検証を行うには `aws-lc-rs` feature が必要である。無効時は `CatToken::verify` / `CwtDpopProof::verify_signature` / `DpopProof::verify_signature` などを呼べる実装が存在しない (`CoseCrypto` trait と鍵表現だけがビルドされる)。`CoseCrypto` を自前で実装する場合は feature は不要である。
- ESP32-P4 などでは `aws-lc-rs` feature を無効にし、`CoseCrypto` を実装したバックエンドを `&dyn CoseCrypto` として渡す
- `c4m` のトークン発行は HMAC-SHA256 に RFC 9053 の `5` を使う。draft-02 のベクタも `5` を使う。旧 draft-01 の compact ベクタが使う `-4` は検証でのみ HMAC-SHA256 として受理する
- CWT 形式の DPoP proof の `actx` / `ath` は claim label が TBD である。`CwtDpopProofCodec::new` に呼び出し側が label を指定し、発行、デコード、検証で同じ値を使う。ライブラリが正式な label を割り当てることはない
- CWT 形式の proof を MOQT の AUTHORIZATION_TOKEN に載せる方法は仕様で未定義である。独自の envelope を決めない
- `moqt-reval` は既定 (`revalidation_interval_seconds: None`) では値にかかわらず拒否される。再検証できる場合は `Some(x)` を渡し、受理した非ゼロの `moqt-reval` のトークンをその間隔以内で検証し直すこと (0 は再検証しない)。Composite claims の評価と `catreplay` 2 は未対応
- 旧 compact 形式と旧 JWT 形式の proof は互換 API である。`cnf` の key 3 は IANA では `kid` であり、旧 draft-01 のベクタのように `jkt` として扱う場合は `ConfirmationKey3Interpretation::C4mDraftJkt` を明示する。新しい実装では COSE 形式のトークンと CWT 形式の proof を使う
- 開発中のライブラリであり、仕様は積極的に変更される場合がある
