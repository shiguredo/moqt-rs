# moq-sub が publisher 再接続後の新しい PUBLISH へ再生を引き継ぐ

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-21
- Deps-Closed: 0531

## 目的

publisher が再接続すると、relay は下流の SUBSCRIBE_TRACKS へ同じ Full Track Name の新しい
PUBLISH を送ることがある (draft-ietf-moq-transport-23 §3.6.3 の MAY)。0531 は同じ役割に
複数の PUBLISH が届いた場合、選択済み Full Track Name に一致する最初の 1 つだけを再生に
使い、2 つ目以降を `TrackKind::Discard` とする。この規則を、publisher 再接続後の新しい
PUBLISH を同じ役割の再生へ引き継ぐ規則に置き換える。PUBLISH_DONE の役割単位の終了判定は
SUBSCRIBE 由来の購読に限定し、PUBLISH 由来の購読は新しい PUBLISH を待つ。

## 現状

- 0531 は `publish_subscriptions` を導入し、選択済み video / audio の PUBLISH を
  `TrackKind::Video` / `Audio` へ写像する。同じ役割の 2 つ目以降の PUBLISH は
  `TrackKind::Discard` とする。
- 0531 は PUBLISH 由来の購読の PUBLISH_DONE を `permanently_ended_tracks` に入れず、既存の
  無視経路を維持する。`record_ended_track` が `permanently_ended_tracks` に入れるのは
  SUBSCRIBE 由来の Video / Audio / Catalog / SapTimeline である。
- `handle_publish_done_received` は `publish_done_pending` に記録するだけで、
  `permanently_ended_tracks` を直接変更しない。恒久終了の集合を更新するのは
  `record_ended_track` である。
- `all_media_tracks_ended` は `permanently_ended_tracks` の Video / Audio を見て
  パイプライン終了を判断する。SUBSCRIBE 由来の video / audio が両方とも恒久終了した場合に
  真になる。
- `resend_subscribe_tracks_on_migrated_session` は GOAWAY 移行後に SUBSCRIBE_TRACKS を
  送り直し、新しい PUBLISH を受理する。ただし PUBLISH 由来の再生購読は移行先で張り直さない。
- `src/msf.rs` の `MsfCatalog` は `is_complete` を、`MsfTrack` は `is_live` を持ち、
  `src/msf/receiver.rs` の `MsfCatalogReceiver::catalog()` から取得できる。
  `crates/moq-sub/src/pipeline/catalog.rs` の `CatalogResolution` は
  `MsfCatalogReceiver` を保持する。MSF draft-02 §11.4 は配信の恒久終了を
  `isComplete=true` と空の Tracks、または `isLive=false` と duration で通知すると定める。
- `--subscribe-tracks` が有効でも、catalog と SAP timeline は SUBSCRIBE で取得し、
  video / audio は条件付きで SUBSCRIBE へフォールバックする (0531)。

## 設計方針

- `publish_subscriptions` の PUBLISH 由来 video / audio 購読だけを handoff の対象にする。
  catalog、SAP timeline、SUBSCRIBE へフォールバックした video / audio は従来の SUBSCRIBE
  購読として扱い、PUBLISH_DONE で `permanently_ended_tracks` に入れる既存の終了判定を
  変えない。
- PUBLISH 由来 video / audio の PUBLISH_DONE では、`permanently_ended_tracks` に入れず、
  役割の恒久終了にもしない。デコーダ、再生位置、遅延制御、録画器を保持し、同じ Full Track
  Name の新しい PUBLISH を待つ。
- 同じ Full Track Name の新しい PUBLISH が届いたら、同じ役割の再生へ引き継ぐ。
  0531 の「2 つ目以降は `TrackKind::Discard`」を、同じ Full Track Name の PUBLISH に限って
  引き継ぎへ変更する。異なる Full Track Name の PUBLISH は従来どおり `TrackKind::Discard`
  とする。
- 引き継ぎは moqt-js の `devtools/src/hooks/useSubscriber.ts` と
  `src/mediaSubscriber/publishedTrackHandoff.ts` の `PublishedTrackHandoff` に合わせる。
  旧 PUBLISH 購読の drain 完了を待ち、旧 PUBLISH がまだ生きている間に届いた新しい PUBLISH の
  Object は待機バッファに保持する。旧 PUBLISH はキャンセルしない。
- 切り替え境界は、旧 PUBLISH の最後の Location と、新しい PUBLISH の独立して復号できる位置
  とする。映像は次のキーフレーム (Group 境界)、音声は旧 PUBLISH の最後の Location より後の
  Object で切り替え、境界より前の新しい PUBLISH の Object は破棄する。`video_decode_order`、
  `audio_delivery_order`、`ObjectModeVideo` など、切り替えでリセットが必要な状態を明記して
  リセットする。
- 新しい PUBLISH の Track Properties や初期化データが変わった場合は、同じ役割のデコーダと
  録画器を再初期化する。変わらない場合は再生位置と遅延制御を保つ。
- 同じ Track Alias を共有する並行 PUBLISH は 0530 / 0531 と同じく範囲外とする。新しい
  PUBLISH は旧 PUBLISH と異なる Track Alias で届く前提とし、`alias_taken` による
  `UNINTERESTED` 拒否を維持する。draft-ietf-moq-transport-23 §3.1 は同一 Track の並行購読で
  Track Alias を共有し得るとし、§3.1.3 は同じ Track Alias を同時に別 Track に使うことを
  禁じている。
- 恒久終了と一時切断は、PUBLISH_DONE の status code ではなく MSF draft-02 §11.4 の catalog で
  判定する。PUBLISH 由来 video / audio の PUBLISH_DONE は、status code が `TRACK_ENDED` でも
  `UNAUTHORIZED` / `INTERNAL_ERROR` などでも、catalog の恒久終了シグナルが届くまで一時切断と
  して新しい PUBLISH を待つ。catalog の `isComplete=true` を受けた場合は、その時点で
  パイプラインを終了する。`--subscribe-tracks` が有効で、選択した PUBLISH 由来の media Track
  すべての `isLive=false` を受けた場合も、その選択 Track の再生終了としてパイプラインを
  終了する。audio-only / video-only の場合は選択した 1 Track の `isLive=false` で終了する。
  この catalog による終了判定は `--subscribe-tracks` 有効時だけに行い、通常 SUBSCRIBE
  モードの終了挙動は変えない。
- 新しい PUBLISH が来ない間に catalog の恒久終了シグナルが届いた場合は、その時点でパイプライン
  を終了する。タイムアウト用の CLI オプションは追加しない。既存の
  `--rendezvous-timeout-ms` は SUBSCRIBE の `RENDEZVOUS_TIMEOUT` 用であり、
  SUBSCRIBE_TRACKS には載せられない (§3.6.2)。
- GOAWAY 移行後は既存の `resend_subscribe_tracks_on_migrated_session` で SUBSCRIBE_TRACKS を
  再送し、移行先の新しい PUBLISH を同じ handoff 経路で再生へ引き継ぐ。旧 session の PUBLISH
  購読は破棄し、デコーダ、再生位置、遅延制御は保持する。
- `publish_subscriptions`、`accept_subscribe_tracks_publish`、`handle_publish_done_received`、
  `record_ended_track`、`all_media_tracks_ended`、`resend_subscribe_tracks_on_migrated_session`、
  `StreamTaskContext`、`runtime.rs` の復号器・録画器の準備、`media.rs` の配送順と境界を
  変更する。catalog の恒久終了シグナルを終了へ伝えるため、`handle_catalog_object` と
  catalog 受信を処理する main loop も変更する。`crates/moq-sub/src/cli.rs` は変更しない。

## 完了条件

- PUBLISH 由来 video / audio の PUBLISH_DONE でパイプライン全体が終了せず、同じ Full Track
  Name の新しい PUBLISH が届いたときに同じ役割の再生へ引き継がれること。
- 旧 PUBLISH が生きている間に新しい PUBLISH が届いた場合、新しい PUBLISH の Object が待機
  バッファに保持され、旧 PUBLISH の drain 完了後に映像は次のキーフレーム、音声は旧 PUBLISH
  の最後の Location より後の Object で切り替わること。Object の混在や二重再生が起きないこと。
- 異なる Full Track Name の PUBLISH が従来どおり `TrackKind::Discard` になること。
- 同じ Track Alias の並行 PUBLISH が従来どおり `UNINTERESTED` で拒否されること。
- `--subscribe-tracks` 有効時に catalog の `isComplete=true` を受けた場合、または選択した
  PUBLISH 由来 media Track すべての `isLive=false` を受けた場合にパイプラインが終了すること。
  audio-only / video-only では選択した 1 Track の `isLive=false` で終了すること。
  PUBLISH_DONE の status code だけでは終了しないこと。
- SUBSCRIBE へフォールバックした video / audio の PUBLISH_DONE が従来どおり
  `permanently_ended_tracks` に入り、`all_media_tracks_ended` の終了判定に使われること。
  catalog / SAP timeline の PUBLISH_DONE は `permanently_ended_tracks` に入るが、
  `all_media_tracks_ended` の終了判定には使われないこと。
- GOAWAY 移行後に SUBSCRIBE_TRACKS が再送され、移行先の新しい PUBLISH へ再生が引き継がれる
  こと。
- 既存の通常 SUBSCRIBE モードの終了挙動が非退行であること。
- 上記のテストを `crates/moq-sub/src/pipeline/tests/peer_harness_integration_tests.rs` に
  置くこと。
- `crates/moq-sub/README.md` と `docs/missing-features.md` §5.7.1 / §6.11 を更新すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- 通常 SUBSCRIBE モードの自動再購読。
- publisher 側の SUBSCRIBE_TRACKS 対応。
- 同じ Track Alias を共有する並行 PUBLISH の扱い。
- 新しい PUBLISH が来ない場合の CLI タイムアウト。

## 解決方法

- PUBLISH 由来 video / audio の PUBLISH_DONE では `permanently_ended_tracks` に入れず、
  同じ Full Track Name の新しい PUBLISH を待つ。新しい PUBLISH は旧 PUBLISH の drain 完了まで
  `handoff_pending` に保留し、PUBLISH_OK を送ってから同じ役割へ引き継ぐ。
- 引き継ぎの境界は、旧 PUBLISH の最後の Location とする。映像は次のキーフレーム
  (Group 境界)、音声は旧 PUBLISH の最後の Location より後の Object で切り替える。
  `video_decode_order`、`video_delivery_order`、`audio_delivery_order`、`ObjectModeVideo`、
  audio object mode を切り替え時にリセットする。
- 新しい PUBLISH の Track Properties が変わった場合は、同じ役割のデコーダと録画器を
  再初期化する。変わらない役割のデコーダは維持する。待機中の stream task と datagram task は
  共有状態を通じて再初期化後の設定を読む。
- 待機中の新しい PUBLISH の Subgroup stream は `HandoffSignal` で待機し、datagram は
  待機バッファに保持して、handoff の activate 後に配送する。異なる Full Track Name の
  PUBLISH は従来どおり `TrackKind::Discard`、同じ Track Alias は `UNINTERESTED` とする。
- `--subscribe-tracks` 有効時は catalog の `isComplete=true`、または選択した PUBLISH 由来
  media Track すべての `isLive=false` でパイプラインを終了する。audio-only / video-only では
  選択した 1 Track の `isLive=false` で終了する。PUBLISH_DONE の status code だけでは終了しない。
- SUBSCRIBE へフォールバックした video / audio の PUBLISH_DONE は従来どおり
  `permanently_ended_tracks` に入る。catalog / SAP timeline の PUBLISH_DONE は恒久終了の集合に
  入るが、`all_media_tracks_ended` の終了判定には使わない。
- GOAWAY 移行時は旧 session の PUBLISH 購読と待機中の handoff を破棄し、移行先で
  SUBSCRIBE_TRACKS を再送する。移行先の新しい PUBLISH は `handoff_roles` を通じて同じ
  handoff 経路で再生へ引き継ぐ。旧 session の待機 datagram は世代が変わるため破棄する。
- request stream の FIN / RESET で終端した PUBLISH 購読は Draining として回収し、
  同じ Full Track Name の新しい PUBLISH を handoff する。
- `TrackKeySet::remove` で空になった prefix bucket を削除し、`total_bytes` を正しく更新する。
- テストを `crates/moq-sub/src/pipeline/tests/peer_harness_integration_tests.rs` に追加した。
  handoff、待機中の datagram、request stream reset、GOAWAY 移行後の handoff、catalog の
  `isComplete` / `isLive` 終了、SUBSCRIBE フォールバックの PUBLISH_DONE 非退行、audio object mode
  の reset、Track Properties 変更後の再初期化、待機中 PUBLISH の終端を検証する。
- `crates/moq-sub/README.md` と `docs/missing-features.md` §5.7.1 / §6.11 を更新した。
