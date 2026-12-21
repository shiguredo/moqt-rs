# moq-sub が SUBSCRIBE_TRACKS 由来の PUBLISH を再生・録画へ流す

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21
- Deps-Closed: 0530

## 目的

moq-sub は SUBSCRIBE_TRACKS で PUBLISH を受理して PUBLISH_OK を返すが、Object を
`TrackKind::Discard` として捨てている。`--subscribe-tracks` を「SUBSCRIBE_TRACKS で
video / audio の PUBLISH を受けて再生・録画するモード」に変え、catalog から選択した
Full Track Name の PUBLISH を既存の復号器・録画器へ流す。catalog は従来どおり SUBSCRIBE で
取得し、SAP timeline は SUBSCRIBE のままとする。publisher 再接続後の引き継ぎは 0532 で扱う。

## 現状

- `crates/moq-sub/src/pipeline/events.rs` の `accept_subscribe_tracks_publish` は alias を
  `TrackKind::Discard` に登録し、PUBLISH_OK を返す。
- `crates/moq-sub/src/pipeline/stream.rs` の `handle_subgroup_stream` は
  `TrackKind::Discard` の Object を読み捨てる。
- `crates/moq-sub/src/pipeline/media.rs` の `plan_datagram` は `TrackKind::Discard` を無視する。
- 通常の catalog / video / audio は SUBSCRIBE で確立し、catalog の codec / samplerate /
  channels から復号器を組み立てる。cmaf の initRef と Video / Audio Config は
  SUBSCRIBE_OK の Track Properties から解決する。
- `--subscribe-tracks` は既定無効で、受理した PUBLISH を再生に使わない。CLI の help と
  README も「received objects are discarded」と説明している。
- `prepare_runtime` は media の SUBSCRIBE、SUBSCRIBE_TRACKS、録画器・復号器の準備の順に
  実行する。SUBSCRIBE_TRACKS の REQUEST_ERROR は `subscribe_tracks` が応答を待って `Err` を
  返し、`prepare_track_subscriptions` が警告して継続する。遅れて届く REQUEST_ERROR は
  `handle_request_error_received` が警告する。
- 0530 は `TrackSubscription { id: SubscriptionId, kind: TrackKind }` を導入し、
  `track_map` を alias -> `TrackSubscription` にする。PUBLISH 購読の Request ID / alias /
  状態の複数化は 0531 / 0532 に委ねている。
- 既存の `accept_subscribe_tracks_publish` は同じ Full Track Name の重複 PUBLISH を
  `duplicate` としてログに出し、`TrackKind::Discard` に登録する。

## 設計方針

- `--subscribe-tracks` の意味を「SUBSCRIBE_TRACKS で video / audio の PUBLISH を受けて
  再生・録画する」に変更する。既定は無効のままとする。無効時は従来の SUBSCRIBE 再生を
  変えない。CLI の help、`crates/moq-sub/README.md`、`docs/missing-features.md` §5.7.1 を
  更新する。
- 起動順序を次のようにする。
  1. catalog を SUBSCRIBE で取得し、catalog から選択した video / audio の Full Track Name と
     Track 定義を解決する。
  2. `--subscribe-tracks` が有効なら、video / audio の SUBSCRIBE を送らず、選択した
     Track の namespace ではなく既存の `--namespace` を prefix とする SUBSCRIBE_TRACKS を
     送る。SAP timeline は従来どおり SUBSCRIBE で取得する。選択した video / audio の
     namespace が `--namespace` の外にある場合は、その Track を SUBSCRIBE へフォールバック
     する。
  3. 選択した video / audio の PUBLISH を待ち、PUBLISH の Track Properties から cmaf の
     initRef、Video / Audio Config を解決し、catalog の codec / samplerate / channels と
     合わせて復号器・録画器・`StreamTaskContext` を準備する。
  4. PUBLISH_OK を送る。PUBLISH のデータストリームが PUBLISH_OK より先に届く場合は、
     初期化が完了するまで Object をバッファし、PUBLISH_OK 送信後に処理する。
- PUBLISH の Full Track Name が選択済みの video / audio の Full Track Name と一致する場合だけ、
  catalog の役割 (Video / Audio) へ写像する。catalog の Full Track Name と一致する PUBLISH、
  選択していない Track の PUBLISH、SAP timeline の PUBLISH は、従来どおり PUBLISH_OK を返して
  `TrackKind::Discard` として読み捨てる。catalog は SUBSCRIBE で取得するため、catalog の
  PUBLISH を catalog 状態へ適用しない。
- 同じ役割に複数の PUBLISH が届いた場合は、選択済みの Full Track Name に一致する最初の
  1 つだけを再生に使い、2 つ目以降は `TrackKind::Discard` とする。旧 PUBLISH と新 PUBLISH の
  引き継ぎは 0532 で扱う。
- SUBSCRIBE へフォールバックした役割へ後から PUBLISH が届いた場合は、その PUBLISH を
  `TrackKind::Discard` として読み捨てる。SUBSCRIBE_TRACKS は他の Track のために維持する。
- `TrackSubscription` と `SubscriptionId` を使い、`track_map` を alias ->
  `TrackSubscription` にする。PUBLISH 購読は `publish_subscriptions: HashMap<u64,
  PublishSubscription>` で Request ID -> (SubscriptionId, Full Track Name, 役割, alias,
  状態) を保持し、`ignored_publish_requests` を置き換える。再生に使う PUBLISH 購読と
  Discard の PUBLISH 購読を同じ構造で扱う。
- PUBLISH の Track Properties から cmaf の initRef、Track Property の Video / Audio Config、
  Object Properties から可変の初期化データを解決する。`LARGEST_OBJECT` を購読境界に使う。
  初期化データの解決規則は SUBSCRIBE_OK と同じものを使う。
- datagram は音声の PUBLISH だけで扱い、映像と catalog の datagram は `Unsupported` として
  捨てる。subgroup は video / audio の両方で扱う。
- `--subscribe-tracks` が有効で、SUBSCRIBE_TRACKS が REQUEST_ERROR で拒否された場合は、
  選択した video / audio の SUBSCRIBE を改めて発行し、従来の SUBSCRIBE 再生へフォールバック
  する。REQUEST_ERROR は `subscribe_tracks` が応答を待って Err を返すため、
  `prepare_track_subscriptions` が Err を受けた時点でフォールバックする。
  `handle_request_error_received` に遅れて届く REQUEST_ERROR で二重にフォールバックしない。
  SUBSCRIBE_TRACKS の送信前に失敗した場合も同じフォールバックをする。
- フォールバックは video / audio の Track 単位で行う。選択した Track の PUBLISH_SKIPPED を
  受けた場合、その Track は SUBSCRIBE へフォールバックする。選択した Track の namespace が
  `--namespace` の外にある場合と、一定時間 (制御メッセージのタイムアウトと同じ値) 内に
  PUBLISH が来ない場合も、その Track を SUBSCRIBE へフォールバックする。フォールバック時は、
  既に受理した PUBLISH の Object を破棄し、SUBSCRIBE の確立後に復号器・録画器を初期化し直す。
- PUBLISH_SKIPPED はログに残し、他の Track とパイプラインを止めない。
- PUBLISH_DONE の役割単位の扱いと publisher 再接続後の handoff は 0532 で扱う。0531 では
  PUBLISH_DONE の役割単位処理を実装せず、既存の無視経路を維持する。
- PUBLISH 購読の Request ID は `video_request_id` / `audio_request_id` に入れず、
  `publish_subscriptions` で保持する。`handle_publish_done_received` は
  `ignored_publish_requests` の代わりに `publish_subscriptions` を参照するよう変更する。
  PUBLISH_DONE を `permanently_ended_tracks` に入れない。
- `prepare_runtime`、`prepare_track_subscriptions`、`subscribe_media_tracks`、
  `handle_request_error_received`、`handle_publish_skipped_received`、
  `handle_publish_done_received`、`accept_subscribe_tracks_publish`、
  `handle_subgroup_stream`、`plan_datagram` を変更する。

## 完了条件

- `--subscribe-tracks` が有効なとき、catalog を SUBSCRIBE で取得し、video / audio の
  SUBSCRIBE を送らずに SUBSCRIBE_TRACKS を送り、選択した video / audio の PUBLISH の Object が
  デコードされ、MP4 へ録画できること。
- PUBLISH の Track Properties と catalog の情報から、cmaf の initRef、Video / Audio Config、
  codec / samplerate / channels を解決して復号器・録画器を初期化できること。
- `LARGEST_OBJECT` が購読境界に使われ、PUBLISH_OK より先に届いたデータストリームが初期化
  完了までバッファされること。
- 選択していない Track、catalog、SAP timeline、同じ役割の 2 つ目以降の PUBLISH が
  PUBLISH_OK を返して `TrackKind::Discard` として読み捨てられること。
- SUBSCRIBE_TRACKS の REQUEST_ERROR、送信失敗、選択した Track の PUBLISH_SKIPPED、
  `--namespace` 外の Track、PUBLISH のタイムアウトで、選択した Track を個別に SUBSCRIBE へ
  フォールバックすること。フォールバック後に同じ役割へ届いた PUBLISH が
  `TrackKind::Discard` になること。
- 音声の PUBLISH の datagram が扱われ、映像と catalog の datagram が捨てられること。
- 既存の SUBSCRIBE 再生と `--subscribe-tracks` 無効時の挙動が非退行であること。
- `publish_subscriptions` と `track_map` が PUBLISH 購読の Request ID / alias / 状態を保持し、
  PUBLISH 購読の Request ID が `video_request_id` / `audio_request_id` に入らないこと。
- 上記のテストを `crates/moq-sub/src/pipeline/tests/peer_harness_integration_tests.rs` に
  置くこと。
- `crates/moq-sub/src/cli.rs` の help、`crates/moq-sub/README.md`、
  `docs/missing-features.md` §5.7.1 を更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- publisher 再接続後の継続と handoff (0532)。
- 通常 SUBSCRIBE モードの自動再購読。
- SAP timeline の PUBLISH 再生。
- 同じ Track Alias を共有する並行購読の扱い。

## 解決方法

- `--subscribe-tracks` を、catalog から選択した video / audio を SUBSCRIBE_TRACKS の PUBLISH で
  受けて再生・録画するモードに変更した。有効時は video / audio の SUBSCRIBE を送らず、
  `--namespace` prefix で SUBSCRIBE_TRACKS を送る。catalog と SAP Type timeline は従来どおり
  SUBSCRIBE で取得する。
- 選択した Full Track Name に一致する PUBLISH だけを Video / Audio に写像し、PUBLISH_OK を返す。
  catalog、選択していない Track、SAP Type timeline、同じ役割の 2 つ目以降の PUBLISH は
  PUBLISH_OK を返して `TrackKind::Discard` とする。PUBLISH の Track Alias が既存の購読と
  衝突する場合は `UNINTERESTED` で拒否する。
- PUBLISH の Track Properties から cmaf の initRef、Video Config、Audio Config を解決し、
  catalog の codec / samplerate / channels と合わせて復号器・録画器を準備する。PUBLISH の
  `LARGEST_OBJECT` を購読境界に使う。
- `publish_subscriptions: HashMap<u64, PublishSubscription>` を導入し、PUBLISH 購読の
  Request ID / alias / 役割 / 状態を保持する。PUBLISH の Request ID は
  `video_request_id` / `audio_request_id` に入れない。
- SUBSCRIBE_TRACKS の REQUEST_ERROR、送信失敗、選択した Track の PUBLISH_SKIPPED、
  `--namespace` 外の Track、PUBLISH のタイムアウトでは、選択した Track を SUBSCRIBE へ
  フォールバックする。フォールバック後と同じ役割の PUBLISH は Discard とする。フォールバックで
  候補が変わった場合は targetLatency と `video_subscribed` を更新し、SAP Type timeline は
  最終的に確定した映像 track から選び直す。
- 起動待ちの間も REQUEST_UPDATE に応答し、session GOAWAY / Close / PeerClosed は main ループへ
  渡す。request 単位の GOAWAY は待機を継続する。起動待ち中断時に未解決の cmaf track は
  初期化なしで stream を受けないよう無効化する。
- PUBLISH_DONE は役割の恒久終了に写像せず、既存の無視経路を維持する。PUBLISH 購読が
  PUBLISH_DONE 以外で終端した場合も、同じ役割の後続 PUBLISH を Discard にする。
- `crates/moq-sub/src/cli.rs` の help、`crates/moq-sub/README.md`、
  `docs/missing-features.md` §5.7.1 を更新した。テスト用に
  `TestPeer::send_accepted_request_message` を追加した。
- `crates/moq-sub/src/pipeline/tests/peer_harness_integration_tests.rs` の既存テストを新しい
  挙動に更新し、REQUEST_ERROR / PUBLISH_SKIPPED / namespace 外 / cmaf 初期化のフォールバックと
  再生テストを追加した。
