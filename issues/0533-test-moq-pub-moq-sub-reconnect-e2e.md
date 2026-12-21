# moq-pub / moq-sub の publisher 再接続 E2E テストを追加する

- Created: 2026-12-21
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}
- Deps-Open: 0527, 0528, 0531, 0532, 0535
- Deps-Closed: 0529

## 目的

moq-pub と moq-sub が実 relay を介して publisher 再接続後も再生を継続することを E2E で
固定する。既存の `e2e-tests/tests/roundtrip.rs` は publisher と subscriber を同一プロセスで
起動し、publisher の再接続を扱っていない。

## 現状

- `e2e-tests/tests/roundtrip.rs` は publisher と subscriber を同一プロセスで起動し、
  再接続を扱わない。
- sora-moq 側には moqt-js devtools の publisher 再接続を確認する E2E があるが、
  moq-pub / moq-sub では確認していない。
- moqt-rs の e2e-tests は実 relay を環境変数 `MOQT_E2E_URL` で指定し、`#[ignore]` で実行する。

## 設計方針

- 実 relay を前提に、moq-pub のパイプラインを停止して再接続し、moq-sub が SUBSCRIBE_TRACKS
  モードで再生を続けることを検証する。
- publisher の再接続は、1 つ目の publisher を停止して同じ namespace / track で 2 つ目の
  publisher を起動する。所有解放の待ちを含める。
- 再接続後の subscriber が video / audio の Object を受け取り、MP4 に記録し、PTS が進むことを
  確認する。
- 既存の E2E と同様に `#[ignore]` を付け、CI の relay ジョブで実行する。
- テストの前提は、PUBLISH_NAMESPACE、SUBSCRIBE_TRACKS の受理、SUBSCRIBE_TRACKS の更新追随、
  moq-sub の PUBLISH 再生、再接続後の引き継ぎである。

## 完了条件

- publisher 停止・再接続後も moq-sub が video / audio を受信し、再生 / 録画を継続する E2E
  テストがあること。
- 既存の e2e-tests が非退行であること。
- テストの実行方法と必要な環境変数を `e2e-tests/README.md` に追記すること。

## 範囲外

- sora-moq 側の relay 実装変更。
- moqt-js の devtools の E2E 変更。
