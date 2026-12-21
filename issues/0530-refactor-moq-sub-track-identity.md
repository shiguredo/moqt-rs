# moq-sub の TrackKind と track_map を購読単位の識別へ広げる

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

moq-sub が SUBSCRIBE_TRACKS 由来の PUBLISH 購読を再生・録画へ流すには、同じ役割
(Video / Audio) に新旧の購読が同時に存在する状態を扱う必要がある。現行の `TrackKind` は
固定の役割で、`track_map` は alias -> `TrackKind` のため、同じ役割の複数購読を区別できない。

## 現状

- `crates/moq-sub/src/pipeline/session.rs` の `TrackKind` は Video / Audio / Catalog /
  SapTimeline / Discard の固定である。
- `track_map` は `HashMap<u64, TrackKind>` で、alias から役割だけを引く。
- `permanently_ended_tracks`、`last_received_locations`、`ResubscribePlan` も `TrackKind` を
  キーにしており、購読単位の識別がない。
- SUBSCRIBE_TRACKS 由来の PUBLISH 購読は `TrackKind::Discard` として扱われている。

## 設計方針

- `TrackKind` を固定の役割から、購読インスタンスを表す識別子 (役割 + 世代、または購読 ID) へ
  広げる。
- `track_map` は alias -> 購読識別子とし、同じ役割の複数購読を区別できるようにする。
- 既存の SUBSCRIBE 購読の挙動を変えない。終了判定、GOAWAY 移行、再生の既存テストを維持する。
- この issue では PUBLISH 起点の再生そのものは実装しない。後続の PUBLISH 再生 issue が
  使える土台を作る。
- `TrackKind::Discard` を残すか、PUBLISH 購読用の識別子へ置き換えるかを決め、コードと doc に
  反映する。

## 完了条件

- 同じ役割の複数購読を別々に `track_map` で識別できること。
- 既存の SUBSCRIBE 再生、終了判定、GOAWAY 移行のテストが非退行であること。
- `TrackKind::Discard` の扱いを決めて実装と doc に反映すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- PUBLISH 起点の再生。
- publisher 再接続後の引き継ぎ。
