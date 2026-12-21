# moq-pub が SUBSCRIBE_TRACKS の Track 追加 / 終了 / REQUEST_UPDATE に追随する

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0526, 0528

## 目的

SUBSCRIBE_TRACKS の初期受理だけでは、後から publish された Track へ PUBLISH を送れず、
終了した Track や SUBSCRIBE_TRACKS の prefix 更新・取消しに追随できない。devtools publisher
は公開済み Track の registry と SUBSCRIBE_TRACKS ごとの送信済み / skipped を持ち、変化に
合わせて PUBLISH / PUBLISH_SKIPPED / PUBLISH_DONE を送る。

## 現状

- moq-pub は Track の publish 状態を `PublishedTrack` と config から判定し、中央の registry を
  持たない。
- SUBSCRIBE_TRACKS の初期受理の実装後も、受理時点の Track へ PUBLISH を送るだけでは、
  後から追加された Track や Track 終了に追随できない。
- core は SUBSCRIBE_TRACKS の REQUEST_UPDATE を内部で適用し、アプリへ通知しない。
- SUBSCRIBE_TRACKS の終了を publisher アプリへ通知する経路がない。

## 設計方針

- moq-pub に published track registry を置き、catalog / video / audio / SAP timeline の
  Full Track Name、Track Properties、PUBLISH の状態を管理する。
- 新しい Track が publish されたら、active な SUBSCRIBE_TRACKS の prefix とフィルタに一致する
  要求へ PUBLISH を送る。
- Track が終了したら、その Track から派生した PUBLISH 購読へ PUBLISH_DONE を送る。
- SUBSCRIBE_TRACKS の更新通知を受けたら、prefix の変化に応じて新しく一致した Track へ
  PUBLISH を送る。PAUSED / TRACK_PROPERTY_FILTER の変化に応じて送信対象を更新する。
- SUBSCRIBE_TRACKS の終了を観測したら、その要求からの新規 PUBLISH を止め、要求ごとの状態を
  破棄する。既に確立した PUBLISH 購読は仕様上残るため、個別の終了まで維持する。
- GOAWAY 移行後は新しい session の SUBSCRIBE_TRACKS 要求を待ち、旧 session の状態を破棄する。
- 初期受理の実装で追加する、要求ごとの送信済み / skipped の記録と下流購読の一般化を利用する。

## 完了条件

- 後から publish された Track に PUBLISH が送られること。
- Track 終了で PUBLISH_DONE が送られること。
- prefix 更新で新しく一致した Track に PUBLISH が送られること。
- PAUSED / TRACK_PROPERTY_FILTER の更新が送信に反映されること。
- SUBSCRIBE_TRACKS 終了後に新規 PUBLISH を送らないこと。
- 既存の受信 SUBSCRIBE の配信が非退行であること。
- 上記のテストと doc の更新があること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` が通ること。

## 範囲外

- SUBSCRIBE_TRACKS の初期受理と PUBLISH の送信。
- SUBSCRIBE_NAMESPACE への対応。

## 解決方法

本 issue は前提が現行の moq-pub と一致しないため closed にする。

- moq-pub は接続確立時に catalog / video / audio / SAP timeline の PUBLISH を固定で送り、
  セッション中に Track を追加・終了する経路がない。Track 単位の終了もなく、入力終了は
  パイプライン全体の終了になる。`docs/missing-features.md` にも「ライブ中の track 追加への
  追随」が未対応として記載されている。
- 0528 の受理条件では、受理された SUBSCRIBE_TRACKS の prefix は moq-pub が PUBLISH する
  全 Track の namespace に一致する。受理時点で全 Track へ PUBLISH 済みであり、prefix 更新で
  新しく一致する Track は生じない。既に PUBLISH した Track への再 PUBLISH は
  draft-ietf-moq-transport-23 §9.5.2 の MUST NOT に当たる。
- draft-ietf-moq-transport-23 §9.19.18 は、SUBSCRIBE_TRACKS の REQUEST_UPDATE の PAUSED を
  「prefix に一致する将来の購読が paused になるか」と定義し、既存の購読は影響を受けないと
  している。PAUSED の更新で送信対象を更新するという本 issue の記述は仕様とずれている。
- moq-pub は `MAX_FILTER_RANGES` を SETUP で宣言しないため、TRACK_PROPERTY_FILTER 付きの
  SUBSCRIBE_TRACKS は core が `INVALID_FILTER` で拒否する。フィルタの追随は本 issue の
  範囲内では実装できない。

後続を次の issue に分ける。

- 0534: moq-pub に接続中の Track 追加・終了と catalog 更新を追加する (前提)。
- 0535: moq-pub が SUBSCRIBE_TRACKS の Track 追加 / 終了 / REQUEST_UPDATE に追随する
  (0534 / 0526 / 0528 に依存)。
- 0536: moq-pub が MAX_FILTER_RANGES を宣言し TRACK_PROPERTY_FILTER を扱う。

0529 の目的である SUBSCRIBE_TRACKS のライフサイクル対応は 0535 に引き継ぐ。
