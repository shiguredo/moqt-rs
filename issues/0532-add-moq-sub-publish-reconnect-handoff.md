# moq-sub が publisher 再接続後の新しい PUBLISH へ再生を引き継ぐ

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0531

## 目的

publisher が再接続すると relay は下流の SUBSCRIBE_TRACKS へ新しい PUBLISH を送る。
moq-sub が PUBLISH_DONE を恒久終了として扱うと、新しい PUBLISH が届いても再生を続けられない。
devtools subscriber と同じく、PUBLISH_DONE 後も同じ役割の再生状態を保ち、新しい PUBLISH へ
引き継ぐ。

## 現状

- `crates/moq-sub/src/pipeline/events.rs` の `handle_publish_done_received` は
  `TrackEnded` / `Error` を `permanently_ended_tracks` に入れ、`record_ended_track` が
  恒久終了として扱う。
- `crates/moq-sub/src/pipeline/session.rs` の `all_media_tracks_ended` は、恒久終了した役割を
  見てパイプライン終了を判断する。
- SUBSCRIBE_TRACKS 由来の PUBLISH は再生対象になった後も PUBLISH_DONE の扱いを変えないと、
  再接続後に再生が止まる。
- devtools subscriber は `PublishedTrackHandoff` で旧購読の終了を待ち、同じ Track の新しい
  PUBLISH へ再生を引き継ぐ。

## 設計方針

- SUBSCRIBE_TRACKS モードでは、PUBLISH_DONE を役割の恒久終了にしない。SUBSCRIBE_TRACKS の
  興味が残っている限り、次の PUBLISH を待つ。
- 新しい PUBLISH が届いたら、同じ役割のデコーダ、再生位置、遅延制御を保ったまま引き継ぐ。
  Track Properties や初期化データが変わった場合は再初期化する。
- 旧 PUBLISH がまだ生きている間に新しい PUBLISH が届く場合の順序を定める。devtools
  subscriber の `PublishedTrackHandoff` と同じく、旧購読の終了を待ってから新しい PUBLISH を
  再生へ載せるか、旧購読をキャンセルして載せるかを決める。
- 恒久終了 (Track が本当に終わった) と一時切断を区別する方法を定める。relay は publisher
  切断で `PUBLISH_DONE(TRACK_ENDED)` を送るため、status code だけでは区別できない。
  SUBSCRIBE_TRACKS モードでは再接続を前提に待つか、CLI のオプションで待機時間を定める。
- GOAWAY 移行後も SUBSCRIBE_TRACKS を送り直し、新しい PUBLISH を受理する。
- 通常 SUBSCRIBE モードの挙動は変えない。

## 完了条件

- publisher を停止・再接続したとき、moq-sub の SUBSCRIBE_TRACKS モードで video / audio の
  再生が新しい PUBLISH へ引き継がれること。
- PUBLISH_DONE でパイプライン全体が終了しないこと。
- 旧 PUBLISH と新 PUBLISH が重なる場合も Object の混在や二重再生が起きないこと。
- 既存の通常 SUBSCRIBE モードの終了挙動が非退行であること。
- 上記のテストと doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- 通常 SUBSCRIBE モードの自動再購読。
- publisher 側の SUBSCRIBE_TRACKS 対応。
