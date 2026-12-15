# Multipath QUIC 追加実機検証 (2026-12-15)

## 目的

前回の検証で残した次の項目を、moq-pub / moq-sub と test-moq の検証用 relay で確認する。

- 実際のパケット損失、経路断、migration 中の挙動
- network monitor によるパスの自動開設とインターフェースフィルター
- 64 Path ID 近辺の実機動作
- 実際のプレイヤーを使った MP4 の再生確認

## 検証環境

- この端末の 2 インターフェース (enp3s0 / enp4s0) から test-moq の relay へ接続した
- relay は sora-moq 2026.0 の一時コピーで、`quic_initial_max_path_id = 64` を設定した
- クライアントは最終リリースビルドの moq-pub / moq-sub を使った
- 経路断とパケット損失は、relay 側の UDP 4433 に対して iptables と tc で注入した
- migration は tokio-moq の公開 API と CLI に存在しないため、検証用の一時的な環境変数フックで tobi-quic の `Connection::migrate` を呼び、検証後にフックを削除した

## 1. network monitor とインターフェースフィルター

`--multipath-network-monitor-ms 500` を指定し、明示パスを指定せずに自動開設を確認した。

- `--multipath-interface enp4s0` では、path 1 が 192.168.0.240 で自動開設され検証された
- `--multipath-interface enp3s0` では追加パスは開かなかった
- フィルター未指定 (All) は `--multipath-max-paths` 2〜4 の範囲で enp4s0 のみを開設した
- `--multipath-interface-deny enp4s0,tailscale0` では、lo の 127.0.0.1 が自動開設対象になり、直後に接続が I/O error (os error 22) で閉じた

フィルター自体は物理インターフェースに対して期待どおり動いた。一方、ループバックを候補に残すと、リモートへのパス検証が成立せず接続が切れる。`docs/multipath.md` に、使う物理インターフェースを `--multipath-interface` で明示するか、`lo` を deny する注意を追加した。

## 2. 64 Path ID 近辺

- 複数の明示パスを指定すると、2 本目の開設が `path open rate limited: wait at least one PTO` (RFC 10069 Section 7.2) で失敗していた
- tokio-moq の接続処理で、パス起動のレート制限と同時検証上限のエラーを待って再試行するように修正した
- 修正後、明示パス 8 本、63 本、64 本の各ケースで、moq-pub / moq-sub とも指定本数のパスが検証され、最大 Path ID は 64 だった
- 明示パス 65 本は CLI で `require Path IDs beyond 64` として拒否され、`--multipath-initial-max-path-id 65` も拒否された

ループバックの実 QUIC テストとして、3 本の明示パスと、同時検証数を 1 にした 2 本の明示パスのテストを追加した。

## 3. パケット損失と経路断

### パケット損失

relay の入力に 5% のランダム損失を約 8 秒間注入した。

- iptables の DROP カウンタは 52 パケット
- 配信側 path 0 の損失は 35 パケット、再送は 13 パケット
- 接続は維持され、MP4 は 1020 サンプルで確定した

### 経路断

初期パス (path 0) の入力と出力を約 10 秒間すべて落とし、aggregate / handover / backup の各モードを確認した。

- 接続は閉じず、配信側は path 1 へ再送した (path 1 の送信は約 0.8〜1.0 MB)
- しかし、handover / backup で待機パスが Available に昇格して送信を引き継ぐ挙動は確認できなかった
- 購読側の下りは停止したままになり、path 0 の復旧後に受信が再開した。MP4 のサンプル数は損失試験の 1020 に対して、経路断の aggregate で 552、handover で 420、backup で 462 だった
- 購読側の path 1 受信はほぼ増えず、relay から購読側への下りも path 0 のままだった

sora-moq 側は multipath のパス管理と障害時の経路選択が未配線であり、ドキュメントにも既知の未完了項目として記載されている。今回の結果はその制限と整合する。tobi-quic 側も、黙ってパケットが消える経路を Active のまま使い続け、パス状態を変更しない挙動を示した。

経路断の注入で iptables の OUTPUT DROP を使うと、relay の `sendto` が EPERM になり relay が接続を閉じる。出力側の遮断には tc の egress フィルターを使う必要がある。

## 4. migration

tokio-moq の接続処理に一時フックを入れ、初期パス (path 0) を新しいローカルアドレスへ移行した。

- 同じインターフェースの別ポートへの移行は、クライアント、サーバーともパス検証が成功した
- 同じインターフェースへの移行後、配信側 (moq-pub) は `datagram payload 180 exceeds the limit 0 allowed by the path MTU` で接続を閉じた。移行先の PMTU が確定していない状態で DATAGRAM を送ろうとしている
- 別インターフェースへの移行は、配信側のパス検証が失敗し、購読側は成功した (1 回の実行)
- もう 1 本のパス (path 1) を保持した状態で移行すると、relay が `peer CID count 3 for path 0 exceeds active_connection_id_limit 2` (CONNECTION_ID_LIMIT_ERROR) で接続を閉じた
- 購読側は移行後も動作を続け、MP4 を確定できた

relay 側の multipath migration は、4-tuple の変更と path ID の対応付けが未実装とドキュメントに記載されている。一方、移行後の DATAGRAM の PMTU 0 はクライアント側の挙動であり、別途修正が必要である。

## 5. MP4 のプレイヤー再生

この端末にはプレイヤーがないため、検証サーバの ffplay 8.0.1 を SDL の dummy video / audio ドライバで使った。

- ベースラインとインターフェース入れ替えの MP4 は、どちらも ffplay の終了コード 0
- ffprobe では AV1 映像と Opus 音声を確認できた
- ffmpeg による全デコードも両方成功した (終了コード 0)
- ヘッドレス環境のため、実際のウィンドウ表示は行っていない

## まとめ

- パケット損失時の再送とメディア継続は確認できた
- 明示パスのレート制限を越えて 64 本のパスを開けることを確認し、複数明示パスの開設失敗を修正した
- network monitor のフィルターは動いたが、ループバックが選ばれると接続が切れる問題を見つけた
- 経路を黙ってブラックホールにすると、接続は維持されるが handover / backup の切り替えと下り方向の経路切り替えは起きなかった
- migration はパス検証自体は成功するケースがあるが、DATAGRAM の PMTU と relay の CID 上限で接続が閉じるケースを確認した
- MP4 は実プレイヤーで最後まで再生できた

検証ログと qlog は `/tmp/mp-live-verify-20261215/` に残している。
