# moq-sub に購読識別子を導入し track_map を購読単位にする

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21

## 目的

moq-sub が SUBSCRIBE_TRACKS 由来の PUBLISH 購読を再生・録画へ流すには、同じ役割
(Video / Audio) に複数の購読が同時に存在する状態を扱う必要がある。現行の `TrackKind` は
固定の役割で、`track_map` は alias -> `TrackKind` のため、同じ役割の複数購読を区別できない。
`TrackKind` は役割として残し、購読インスタンスを表す `SubscriptionId` を導入して
`track_map` を alias -> 購読エントリへ変える。PUBLISH 起点の再生と publisher 再接続後の
引き継ぎは後続 issue で扱う。

## 現状

- `crates/moq-sub/src/pipeline/session.rs` の `TrackKind` は Video / Audio / Catalog /
  SapTimeline / Discard の固定である。`TrackKind` は stream / media の振り分けと、
  `permanently_ended_tracks`、`LastReceivedLocations`、`plan_for_migration`、
  `reissue_request_target`、`reissue_send_stop_sending` の役割判定に使われている。
- `track_map` は `HashMap<u64, TrackKind>` で、alias から役割だけを引く。
- `permanently_ended_tracks` は `HashSet<TrackKind>`、`LastReceivedLocations` は
  catalog / video / audio / sap_timeline の固定フィールド、`ResubscribePlan` は
  catalog_namespace / video / audio / sap_timeline の固定フィールドである。いずれも役割
  単位で、`TrackKind` をキーにした map ではない。
- `plan_for_migration` は `HashSet<TrackKind>` の `exclude_kinds` と
  `HashMap<u64, (TrackKind, PublishDoneKind)>` の `pending` を使う。`migration_pending_tracks`
  は `HashSet<TrackKind>` である。
- SUBSCRIBE_TRACKS 由来の PUBLISH 購読は `accept_subscribe_tracks_publish` が
  `TrackKind::Discard` として `track_map` に登録する。
- `TrackKind::Discard` は PUBLISH 購読だけでなく、`cancel_unusable_subscription` が初期化
  データを解決できなかった SUBSCRIBE 由来の media track と、`subscribe_sap_timeline_track`
  が `MSF_COMPRESSION` 不正の SUBSCRIBE 由来 SAP timeline にも使う。
- `video_request_id` / `audio_request_id` / `sap_timeline_request_id` と各 alias は
  SUBSCRIBE の 1 役割 1 購読を表す単一スロットである。
- `docs/multi-session-request-migration.md` は `track_map` (alias -> `TrackKind`) と
  `HashMap<TrackKind, Location>` を前提にし、`crates/moq-sub/README.md` は
  `TrackKind::SapTimeline` に言及している。

## 設計方針

- `TrackKind` は役割 (Video / Audio / Catalog / SapTimeline / Discard) として残す。
  `TrackKind::Discard` はキャンセルした SUBSCRIBE 購読と PUBLISH 購読の両方で役割として
  使い続ける。
- `SubscriptionId` を新設する。値はプロセス内で一意な連番とし (session 内でも当然一意)、
  session 移行をまたぐ同一性は持たない。購読の同一性を session をまたいで保つ必要がある処理は、従来どおり役割と
  Request ID / alias の対応で扱う。
- `track_map` の値は `TrackSubscription { id: SubscriptionId, kind: TrackKind }` とする。
  alias から `TrackSubscription` を引き、同じ役割の複数購読を `id` で区別する。
- 既存の Track Alias 衝突拒否 (`accept_subscribe_tracks_publish` の `alias_taken`) は
  維持する。同じ Track の並行購読が同じ Track Alias を共有する場合は 0530 の範囲外とし、
  alias -> 単一 `TrackSubscription` の前提を崩さない。draft-ietf-moq-transport-23 §3.1 は
  同一 Track の並行購読で Track Alias を共有し得るとし、§3.1.3 は同じ Track Alias を同時に
  別 Track に使うことを禁じている。同じ alias の並行購読を扱う必要が生じた場合は、alias ->
  複数購読の対応と Object の帰属判定を別 issue で扱う。
- `permanently_ended_tracks`、`LastReceivedLocations`、`ResubscribePlan`、
  `migration_pending_tracks` は役割単位のまま残す。これらを購読識別子へ広げると、GOAWAY
  移行後の終了判定と Location Filter の再開位置が壊れるため、0530 では変更しない。
  `plan_for_migration` は関数であり、`exclude_kinds` は役割単位、`pending` は Request ID
  キーである。
- SUBSCRIBE の 1 役割 1 購読の単一スロット (`video_request_id` など) は変更しない。
  PUBLISH 購読の Request ID / alias / 状態の複数化は、PUBLISH 再生を扱う 0531 と再接続の
  引き継ぎを扱う 0532 で行う。
- `publish_done_pending` は Request ID をキーにしており、PUBLISH 購読は Request ID で
  区別できるため、0530 では変更しない。
- 既存の SUBSCRIBE 購読の挙動を変えない。終了判定、GOAWAY 移行、再生の既存テストは
  `TrackSubscription` への型変更に合わせて更新してよいが、検証する挙動は変えない。
- `docs/multi-session-request-migration.md` の `track_map` (alias -> `TrackKind`) と
  alias 表の記述を実装に合わせて更新する。`crates/moq-sub/README.md` の
  `TrackKind::SapTimeline` と `docs/missing-features.md` §5.7.1 の alias 衝突拒否は
  0530 で変えないため更新しない。

## 完了条件

- `TrackSubscription { id, kind }` を導入し、`track_map` が alias から `TrackSubscription` を
  返すこと。
- 同じ役割・別 alias の購読を 2 つ登録し、`track_map` から別々の `SubscriptionId` が引ける
  単体テストがあること。`TrackKind::Discard` の PUBLISH 購読とキャンセル済み SUBSCRIBE
  購読が同じ役割でも別 `SubscriptionId` になることを含む。
- 既存の SUBSCRIBE 再生、終了判定、GOAWAY 移行のテストが非退行であること。既存テストは
  `TrackSubscription` への型変更に合わせて更新してよい。
- `TrackKind::Discard` の扱いをコードと doc に反映すること。
- `docs/multi-session-request-migration.md` を更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- PUBLISH 起点の再生 (0531)。
- publisher 再接続後の引き継ぎ (0532)。
- 同じ Track Alias を共有する並行購読の扱い。
- 役割単位の状態 (`permanently_ended_tracks` / `LastReceivedLocations` /
  `ResubscribePlan` / `migration_pending_tracks`) の購読単位化。
- SUBSCRIBE の 1 役割 1 購読の単一スロットの複数化。

## 解決方法

- `SubscriptionId` と `TrackSubscription { id, kind }` を追加し、`track_map` を
  `HashMap<u64, TrackSubscription>` に変更した。`SubscriptionId` はプロセス内で一意な連番
  (`AtomicU64`) とし、session 内でも一意で、session 移行をまたぐ同一性は保証しない。
  `insert_track_subscription` で採番と登録を 1 箇所にまとめ、すべての登録経路
  (catalog / 映像 / 音声 / SAP Type timeline / PUBLISH 受理 / キャンセル済み SUBSCRIBE /
  再発行 / 移行後の再構築) が同じ処理を通るようにした。
- `stream.rs` の alias 解決、`media.rs` の datagram 判定、`datagram.rs` の受信タスク、
  `events.rs` の移行・再発行処理を `TrackSubscription.kind` 参照へ更新した。
  `track_map` の clone / Arc 共有では `TrackSubscription` の ID を保持する。
- `TrackKind::Discard` の doc を、PUBLISH 購読・初期化データを解決できなかった SUBSCRIBE 購読・
  `MSF_COMPRESSION` が不正な SUBSCRIBE 由来 SAP Type timeline 購読を含む「再生・録画に使わない
  購読」へ更新し、コメントとログも中立化した。
- `track_map` のフィールド doc を「Track Alias から購読エントリを引く表」へ更新し、
  `docs/multi-session-request-migration.md` の `track_map` / `alias_map` の型と `SubscriptionId` の
  一意性スコープを実装に合わせた。
- 同じ役割・別 alias の購読が別 `SubscriptionId` になる単体テストを追加した。`Discard` 同士の
  2 購読が別 ID になることも確認する。既存の SUBSCRIBE 再生・終了判定・GOAWAY 移行のテストは
  型変更に合わせて更新し、検証内容は変えていない。
