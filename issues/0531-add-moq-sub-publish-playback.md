# moq-sub が SUBSCRIBE_TRACKS 由来の PUBLISH を再生・録画へ流す

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0530

## 目的

moq-sub は SUBSCRIBE_TRACKS で PUBLISH を受理して PUBLISH_OK を返すが、Object を
`TrackKind::Discard` として捨てている。devtools subscriber と同じく、PUBLISH 起点の Object を
再生・録画に使えるようにする。

## 現状

- `crates/moq-sub/src/pipeline/events.rs` の `accept_subscribe_tracks_publish` は alias を
  `TrackKind::Discard` に登録し、PUBLISH_OK を返す。
- `crates/moq-sub/src/pipeline/stream.rs` の `handle_subgroup_stream` は
  `TrackKind::Discard` の Object を読み捨てる。
- `crates/moq-sub/src/pipeline/media.rs` の `plan_datagram` は `TrackKind::Discard` を無視する。
- 通常の catalog / video / audio は SUBSCRIBE で確立し、SUBSCRIBE_OK の Track Properties を
  使って復号器を初期化する。
- `--subscribe-tracks` は既定無効で、受理した PUBLISH を再生に使わない。

## 設計方針

- 購読単位の識別を使い、PUBLISH の Full Track Name を catalog の役割 (catalog / video /
  audio / SAP timeline) へ結び付ける。
- catalog は従来どおり SUBSCRIBE で取得する。media (video / audio / SAP timeline) は
  SUBSCRIBE_TRACKS の PUBLISH で受けるモードを追加するか、`--subscribe-tracks` の意味を
  再生用に変える。SUBSCRIBE_TRACKS が拒否された relay では従来の SUBSCRIBE にフォールバック
  する。
- PUBLISH の Track Properties とパラメータから、既存の復号器・再生経路を初期化する。
  初期化データの解決 (cmaf の initRef など) は SUBSCRIBE_OK と同じ規則を使う。
- PUBLISH の alias の Object を既存の media ハンドラへ流す。datagram と subgroup の両方を
  扱う。
- PUBLISH_SKIPPED はログに残し、既存の再生を止めない。
- この issue では publisher 再接続後の継続と handoff は扱わない。ただし PUBLISH_DONE で
  パイプライン全体を止めない最小限の扱いは、後続 issue と整合させる。
- CLI、README、docs を更新する。

## 完了条件

- SUBSCRIBE_TRACKS モードで、PUBLISH 由来の video / audio の Object がデコードされ、
  MP4 へ録画できること。
- PUBLISH の Track Properties と catalog の情報から復号器を初期化できること。
- 既存の SUBSCRIBE 再生が非退行であること。
- SUBSCRIBE_TRACKS を拒否する relay では従来の SUBSCRIBE 再生にフォールバックすること。
- 上記のテストと doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- publisher 再接続後の継続と handoff。
- 通常 SUBSCRIBE モードの自動再購読。
