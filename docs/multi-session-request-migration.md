# 複数 session 併走による request 単位の GOAWAY 移行の設計

## この文書について

request stream GOAWAY の非空 New Session URI
移行を実装するための設計である。設計 issue の成果物として、
crates 配下の `moq-pub` / `moq-sub` の単一 session 前提を複数 session 併走へ拡張する方法を決定する。

## 0. 実装状況

この設計の全体を `SessionHandle` 化する方式ではなく、移行対象の request だけを専用タスクの
side session で扱う方式を実装した。現在の実装は次のとおり。

- subscriber: catalog / video / audio の SUBSCRIBE と FETCH を side session へ移行する。
  移行先 URL ごとに side session を 1 本にまとめ、複数の request を共有する。
- publisher: video / audio / catalog の PUBLISH を side session へ移行する。同じく
  移行先 URL ごとに 1 本の side session を共有する。
- 未対応: side session 自身が GOAWAY / 切断を受けた場合の再移行。`SessionHandle` 化による
  全 session の統一的な管理 (§3.1〜§3.3) は採用していない。

## 1. 前提と現状

### 1.1 仕様

draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、request stream 上に GOAWAY を送れるのは request の
receiver だけで ("Only the receiver of a request can send GOAWAY on its request stream.")、request stream 上の
GOAWAY を受けた request の sender に "the sender of the request SHOULD re-issue that specific request on a
session at the specified URI (or the current session if no URI is provided), and close the old request stream
using the appropriate mechanism (e.g. FIN, stream reset, or PUBLISH_DONE)" を SHOULD で要求する。
§6.6.1 (Graceful Session Migration) は新しい session の確立と移行の
期限を、§7.7.1 (Graceful Publisher Relay Switchover) は publisher 側の移行を定める。

### 1.2 現在の crates の構造

- `crates/moq-pub/src/pipeline.rs` と `crates/moq-sub/src/pipeline.rs` の main ループは、1 つの
  `MoqtClient` と 1 つの `DataPlaneHandle` を所有する。
- control GOAWAY の移行は session 全体の置換である。`migrate_publisher_session` は新 session を確立して
  `MigratedSession` を返し、main ループの `migration_outcome` 分岐が `client` / `data_plane` を差し替える。
  `spawn_old_session_close` は旧 session の PUBLISH を PUBLISH_DONE で終端して NO_ERROR で閉じる。
- request stream GOAWAY の現状は publisher と subscriber で異なる。
  - 設計当時は、moq-pub の `goaway_action` が空 URI のときだけ現在の session で PUBLISH を再発行し、
    非空 URI は移行しない実装だった。現在は `same_session_url` で同一 URL を判定し、別 URL なら
    side session へ移行する。
  - 設計当時は、moq-sub も移行先 URL が現在の URL と同じときだけ現在の session で再発行していた。
    現在は `goaway_request_kind` で対象を解決し、別 URL なら side session へ移行する。
- moq-sub は Track Alias の対応表 `track_map` (alias → `TrackSubscription { id: SubscriptionId, kind: TrackKind }`) と
  `media_fetch_targets` (fetch request ID → TrackKind) を持ち、stream task は 1 つの `DataPlaneHandle` と
  これらの表を共有する。`SubscriptionId` は同じ役割 (TrackKind) の複数購読を区別するプロセス内で一意な
  連番であり、session 移行をまたぐ同一性は保証しない。moq-pub は両表を持たず、
  固定 alias (`VIDEO_TRACK_ALIAS` / `AUDIO_TRACK_ALIAS`) と `PublisherSession` の request ID、`data_plane` を
  共有する。
- `crates/tokio-moq/src/peer_harness.rs` の `goaway_migration_switches_to_the_new_session` は 2 つの
  `TestPeerServer` / `TestPeer` / `MoqtClient` を同時に保持して control GOAWAY 移行を検証済みである。
  `peer_harness` は `test-support` feature で公開しており、moq-pub / moq-sub の統合テストからも参照できる
  (既定 off、`tokio-moq` は `publish = false`)。example の統合テストはこの feature を使って 2 session を駆動する。

## 2. 制約

- CODEBASE.md のとおり、`Session` は 1 本の MOQT Transport Session に閉じた endpoint-local の protocol state
  machine であり、Sans I/O / no_std を守る。本設計ではライブラリの `Session` API を複数 session 対応に拡張しない。
  session の所有とルーティングは crates と `crates/tokio-moq` の範囲に閉じる。
- relay 機能は追加しない。モック / スタブは使わず、失敗系も実 peer の REQUEST_ERROR / 無応答 / 切断で作る。
- 設計の反映先の issue は、reopened の理由を追記してから実装対象へ戻す。

## 3. 設計

### 3.1 session 管理

`MoqtClient` の送信 API / `tick_now` / `next_event` は `&mut self` を要求するため、main ループが複数の
`MoqtClient` を保持して `next_event` を回す方式は成立しない。session ごとに専用タスクが `MoqtClient` を所有し、
main ループはチャネルでコマンドとイベントをやり取りする。

```text
SessionHandle {
    id: SessionId,                    // example 内で一意な連番
    commands: mpsc::Sender<SessionCommand>,
    events: mpsc::Sender<(SessionId, ClientEvent)>,      // main ループが持つ 1 本の受信チャネルへ送る
    alias_map: Arc<StdMutex<HashMap<u64, TrackSubscription>>>, // この session の Track Alias 対応表
    request_map: Arc<StdMutex<HashMap<u64, TrackKind>>>,       // この session の request ID 対応表
    url: ServerUrl,
}

SessionCommand {
    Send(Box<dyn FnOnce(&mut MoqtClient) -> ...>), // 実際は種別ごとの enum にする
    Tick,
    Shutdown,
}
```

- session task は `MoqtClient` を所有し、`commands` を待つ `select!` と `next_event` のポーリングを交互に行う。
  イベントは `(SessionId, ClientEvent)` として main ループが持つ 1 本のイベントチャネルへ送る。
- main ループは 1 本のイベントチャネルを `select!` で待ち、`SessionId` から `SessionHandle` を解決する。
  複数 session のイベントは到着順に処理される。
- `tick` は main ループの周期処理で全 `SessionHandle` に `SessionCommand::Tick` を送る。data stream timeout /
  delivery timeout / GOAWAY deadline は session 単位で進む。
- session の終了 (`CloseSession`) はイベントとして通知し、main ループが handle を `Draining` にして掃除する。
  task の JoinHandle は handle が保持し、破棄時に abort する。
- 送信 API は `SessionCommand` の enum で表現する。汎用のクロージャを送ると `Send` 制約とエラー型の扱いが
  複雑になるため、`Subscribe` / `Fetch` / `Publish` / `SendObject` / `SendRequestError` など必要な操作だけを
  enum variant にする。戻り値は oneshot チャネルで返す。

### 3.2 request と session の対応

アプリの識別子は request ID 単独ではなく `(SessionId, request_id)` の組とする。

```text
RequestOwner {
    session: SessionId,
    request_id: u64,     // その session 内の Request ID
    kind: RequestKind,   // Subscribe / Fetch / Publish
    track: TrackKind,    // Video / Audio / Catalog / Other
}
```

- 論理 track (`TrackKind`) ごとに `RequestOwner` を 1 つ保持し、移行時に差し替える。
- `SessionEvent` の request ID は handle の `session.id` と組にしてからアプリの対応表を引く。request ID が
  session 間で衝突しても取り違えない。
- 送信 API は `RequestOwner` から `SessionHandle` を解決して `SessionCommand` を送る。

### 3.3 data plane のルーティング

- subscriber 側 (moq-sub): 受信 data stream の処理タスクは、起動時に
  `(SessionId, DataPlaneHandle, Arc<Mutex<HashMap<u64, TrackSubscription>>>)` を受け取る。`SUBGROUP_HEADER` の Track
  Alias はその session の alias 表で解決する。alias は session ごとに独立しているためグローバルな対応表は
  持たない。`media_fetch_targets` も session ごとの表に分ける。
- publisher 側 (moq-pub): 固定 alias と `PublisherSession` の request ID を session ごとに分離する。
  旧 session の Object 送信と新 session の PUBLISH を並行させるため、video / audio / catalog の送信経路は
  `RequestOwner` から session を解決して `SessionCommand::SendObject` を送る。
- FETCH 応答 / fill fetch stream は `(SessionId, request_id)` をキーにした
  `fetch_owner: HashMap<(SessionId, u64), TrackKind>` で解決する。`OpenFillFetchStream` イベントは
  その session の `DataPlaneHandle` で処理し、開いた stream を同じ session に登録する。
- datagram は session ごとの受信ループから `(SessionId, track_alias)` で alias 表を引く。
- peer request は session ごとに応答する。応答の `send_request_error` / `send_request_ok` は受信した session の
  `SessionCommand` に対して送る。
- `DataPlaneHandle` は session ごとに 1 つであり、ライブラリ API の変更は不要である。変更点は
  「どの `DataPlaneHandle` を使うか」を stream task と main ループが明示的に受け取ることに限る。

### 3.4 移行状態機械

移行対象 request ごとに次の状態を持つ。

```text
Idle
  -> Received { target_url, deadline }        // §9.2 受信
  -> Establishing { target_url, deadline }    // 新 session 確立中 (URL ごとに 1 回)
  -> Reissuing { new_session, new_request_id }// 新 session で再発行済み
  -> AwaitingOk { new_session, new_request_id }// 応答待ち
  -> Completed { old_session, new_session }   // 受理後に旧 request を終端
  -> Failed { reason }                        // 期限切れ / 拒否 / 新 session 断
```

- `Establishing` は control GOAWAY 移行の接続確立、認可トークン引き継ぎ、指数バックオフ、期限の既存実装
  (`establish_publisher_session_with_retry` / `migration_target` / `MigrationDeadline`) を共通化して使う。
  control GOAWAY と異なり旧 session を閉じず、`SessionHandle` を追加するだけにする。
- `Reissuing` では request 種別ごとの再発行 API を新しい handle に対して送る。
- `AwaitingOk` で受理 (`SUBSCRIBE_OK` / `FETCH_OK` / `PUBLISH_OK`) を受けたら、旧 request を種別に応じて
  終端する。SUBSCRIBE / FETCH は bidi request stream を FIN または RESET_STREAM、PUBLISH は
  PUBLISH_DONE (GOING_AWAY) で終端する (§9.2 の "appropriate mechanism")。
- 旧 request の終端後、`RequestOwner` を新 session の組へ差し替え、旧 session は他の request が残る限り
  維持する。残りの request と data plane が無くなったら旧 session を close する。
- 期限切れは `Failed` とし、control GOAWAY 移行と同じ警告を出して main ループを終了する (アプリの判断)。
  request stream GOAWAY の Timeout は当該 request stream を GOING_AWAY で reset するだけで、session 自体は閉じない。
  「旧 session で継続」には倒さない理由は、peer が当該 request の受信を期限後に打ち切るためである。

### 3.5 同一 URL と複数 request の共有

- `migration_target` で解決した移行先 URL が現在の session の URL と同じ場合は、新 session を作らず現在の
  session で再発行する (moq-sub の `same_session_url` の既存挙動を保存する)。別 URL のときだけ新 session を
  確立する。
- 同一移行先 URL を指す複数 request は 1 つの新 session を共有する。moq-sub は catalog / video / audio の 3
  request を持ち、同じ GOAWAY URI が届くことがあるため、URL ごとにセッション確立を 1 回にまとめる。
  状態機械は URL 単位の `Establishing` と request 単位の `Reissuing` / `AwaitingOk` を分けて持つ。

### 3.6 重複と順序

- 論理 track ごとに「最後にアプリへ渡した Location」(`delivered_watermark: HashMap<TrackKind, Location>`) を
  保持する。移行中は新旧 session の両方から Object が届き得るため、受信 Object の Location が watermark
  以下ならアプリへ渡さず破棄する。watermark はアプリへ渡した時点で更新する。
- catalog の適用は `MsfCatalogReceiver` へ到着順に適用する既存経路を維持し、重複 Object は watermark で落とす。
  catalog の delta は Location 順に届くため watermark による重複排除で十分である。
- 映像 / 音声の decode order は論理 track 単位で維持する。移行直後は watermark より後の Object だけを復号へ
  渡すため、`VideoDecodeOrder` / `AudioDeliveryOrder` は session をまたいで共有する。

### 3.7 request 種別ごとの移行手順

| 種別 | 再発行 | 旧 request の終端 | 備考 |
| --- | --- | --- | --- |
| SUBSCRIBE | catalog は FILL_PARAMETERS 付き、video / audio は LOCATION_FILTER (Absolute Start) だけで再購読する | 送信方向を RESET_STREAM、受信方向を STOP_SENDING で終端する | 再購読のパラメータは session をまたいで共有する last_locations から決める |
| FETCH | 新 session で同じ range / パラメータを送る | 送信方向を RESET_STREAM、受信方向を STOP_SENDING で終端する。応答 data stream は終端通知する | 応答 data stream は新 session 側で `fetch_owner` に登録する |
| PUBLISH | 新 session で同じ track / properties を送る | PUBLISH_DONE (GOING_AWAY) | 新 session で PUBLISH_OK を受けるまで旧 session で Object を送り続ける。切替後は旧 session の incoming を停止する |

- catalog の再購読は FILL_PARAMETERS を載せ、再発行した catalog 購読の fill fetch stream は catalog として
  適用する。video / audio の再購読に FILL_PARAMETERS は載せない。video は SUBSCRIBE_OK の
  LARGEST_OBJECT までを FETCH で補う。
- 認可トークンは control GOAWAY 移行と同じ規則で引き継ぐ (同一 origin のときだけ引き継ぎ、別 origin では
  再取得する)。移行先 URL は `migration_target` で解決する。
- catalog の FILL_PARAMETERS は再購読する時点で最後に受信した位置から組み立てる。video / audio の
  LOCATION_FILTER (Absolute Start) も同じ last_locations から作る。FILL_PARAMETERS 内のパラメータは
  subscription 状態として保持しない (§9.19.15)。
- 同じ session での再発行では、旧 request stream を RESET_STREAM (送信方向) / STOP_SENDING
  (受信方向) で終端してから新しい request を発行する。別 URL の side session へ移した SUBSCRIBE は
  side session タスクから旧 session の request を終端できないため、移行完了後に旧 session を閉じる
  ときの STOP_SENDING で回収する。

### 3.8 失敗時

- 新 session の確立失敗、再発行の拒否 (REQUEST_ERROR)、新 session の切断は `Failed` とし、理由をログに出す。
- GOAWAY の Timeout は `GoawayReceived.timeout` を絶対時刻へ変換して保持し、`Establishing` / `AwaitingOk`
  の各段階で残り時間を確認する。期限を過ぎたら背景タスクを abort し、main ループを終了する。
- 旧 request stream の終端に失敗した場合はセッションを閉じずにログを出し、slot の掃除で回収する。
- 失敗系のテストは実 peer の REQUEST_ERROR、無応答、切断で作り、モックやスタブは使わない。

### 3.9 観測

- `SessionEvent::GoawayReceived { on_request_stream: Some(request_id), new_session_uri, timeout }` で
  移行対象を特定できる。example は `(SessionId, request_id)` を `RequestOwner` に解決してから移行を開始する。
- 移行の開始、確立、再発行、完了、失敗を `tracing` で記録する。control GOAWAY 移行と同じイベント名 /
  レベルに揃える。
- 移行回数と失敗数を example のログで観測できるようにする。メトリクスライブラリの追加はしない。

### 3.10 テスト

- `peer_harness` は 2 つの `TestPeerServer` / `MoqtClient` を同時に保持する control GOAWAY 移行テストを持つ。
  `test-support` feature で moq-pub / moq-sub の `#[cfg(test)]` から参照できるようにしたため、example の
  統合テストは 2 session を同時に駆動して移行を検証する。test-support を先行する案を採用した。
- 検証項目:
  1. 非空 URI の request stream GOAWAY で指定 URI の session が確立され、当該 request だけが再発行される
  2. 旧 session の他の request と data plane (Object 送受信) が継続する
  3. subscriber の同一 URL の非空 URI の request stream GOAWAY は現在の session で再発行される (既存挙動の保存)
  4. publisher の同一 URL の非空 URI の request stream GOAWAY は現在の session で PUBLISH が再発行される
     (新規実装)
  5. 同一移行先 URL を指す複数 request は 1 つの新 session を共有する
  6. 空 URI の request stream GOAWAY は従来どおり現在の session で再発行される
  7. 期限内に移行できない場合の警告と終了
  8. 移行中の重複 Object がアプリへ二重に渡らない
- テストは実 peer の REQUEST_ERROR / 無応答 / 切断で failure injection を作る。

## 4. 実装タスク分割

現行実装は §0 のとおり、全体を `SessionHandle` 化する方式ではなく、移行対象の request だけを
URL ごとの side session の専用タスクで扱う方式である。実装済みのタスクは次のとおり。

1. `crates/tokio-moq` に request stream GOAWAY の観測と、side session での再発行に必要な client API を
   用意する。`SessionEvent::GoawayReceived { on_request_stream: Some(..) }` を example が扱えるようにし、
   `subscribe_track_with_parameters` / `fetch` / `stop_sending` を side session でも使えるようにする。
   対象: `crates/tokio-moq/src/`。実装済み。
2. 2 session を同時に駆動するテスト補助を用意する。test-support feature を先行する方針を採用した。
   対象: `crates/tokio-moq/src/peer_harness.rs`。実装済み。
3. moq-sub の main ループに request 単位 GOAWAY の移行タスクを追加する。catalog は FILL_PARAMETERS、
   video / audio は Absolute Start で再購読し、video は LARGEST_OBJECT までを FETCH で補う。
   audio / video の delivery order と last_locations は session をまたいで共有する。
   対象: `crates/moq-sub/src/pipeline.rs`。実装済み。
4. moq-pub の main ループに PUBLISH の request 単位移行を追加する。PUBLISH_DONE (GOING_AWAY) で旧
   subscription を終端し、新 session で PUBLISH_OK を受けるまで旧 session の Object 送信を続ける。
   対象: `crates/moq-pub/src/pipeline.rs`。実装済み。
5. 移行中の重複排除 (`AudioDeliveryOrder` / `VideoDecodeOrder`) と catalog / decode order の共有状態を
   実装する。対象: 両 example。実装済み。
6. docs を実装に合わせて更新する。この文書と `docs/missing-features.md` は side session 方式に更新済み
   である。`docs/moqt.md` は session 層の request stream GOAWAY の記述を持つ。
7. テスト (移行成功、同一 URL、失敗、重複排除) を peer_harness の実 peer 統合テストとして追加する。
   対象: `crates/moq-sub/src/pipeline.rs` / `crates/moq-pub/src/pipeline.rs`。実装済み。

未対応 (今後の課題):

- side session 自身が GOAWAY / 切断を受けた場合の再移行。
- 全 session を統一管理する `SessionHandle` 化 (§3.1〜§3.3)。現行方式では採用していない。

## 5. 実装時の受入基準

- 非空 New Session URI の request stream GOAWAY を受けたとき、移行先 URL が現在の URL と異なる場合は指定 URI の
  session が確立され、当該 request だけが新 session で再発行され、旧 request stream が FIN / RESET_STREAM /
  PUBLISH_DONE の適切な方法で閉じられること。
- 移行先 URL が現在の URL と同じ場合、subscriber は新 session を作らず現在の session で当該 request が再発行される
  こと (既存挙動の保存)。publisher は非空 URI の同一 URL でも、現在の session で PUBLISH が再発行されること
  (新規実装)。
- 同一移行先 URL を指す複数 request は 1 つの新 session を共有すること。
- 旧 session の他の request と data plane が継続すること (Object の送受信が途切れないこと)。
- 空 URI の request stream GOAWAY は従来どおり現在の session で再発行されること。
- 期限内に移行できない場合、control GOAWAY 移行と同じ警告と終了になること。
- 移行中に旧 session で in-flight だった Object がアプリへ二重に渡らないこと。
- `docs/moqt.md` / `docs/missing-features.md` の記述が実装と一致すること。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` /
  `cargo fmt --all -- --check` が通ること。
