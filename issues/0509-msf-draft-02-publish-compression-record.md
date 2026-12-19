# PUBLISH で MSF_COMPRESSION を記録し Object Property との併用を拒否する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-msf-02 §12.1 (Compression Signaling) は、MSF_COMPRESSION の Track Property と Object Property を同じ track で併用してはならない MUST NOT を定める。§12.1.1 (MSF_COMPRESSION Track Property) は、publisher が PUBLISH でこの Track Property を使う場合、PUBLISH に必ず含めると定める。

現行実装は、SUBSCRIBE_OK と FETCH_OK で MSF_COMPRESSION の Track Property を記録し、Object Property との併用を検出するが、PUBLISH の送信では記録しない。そのため、publisher が PUBLISH に MSF_COMPRESSION を付けてから、Object に MSF_COMPRESSION の Object Property を付けて送信しても、Session が MUST NOT 違反を検出しない。

## 現状

- `src/session/subscription/send.rs` の `Session::send_publish` は、`Session::record_local_msf_compression` を呼ばず、`self.local_msf_compression` に PUBLISH の MSF_COMPRESSION を記録しない。
- `Session::send_subscribe_ok` と `src/session/fetch.rs` の `Session::send_fetch_ok` は、Track Properties の MSF_COMPRESSION を記録している。
- `src/session/data.rs` の `Session::send_subgroup_object`、`Session::send_object_datagram`、`Session::send_fetch_object_with_context` は、`Session::has_local_msf_compression` を使って Track Property と Object Property の併用を拒否する。PUBLISH の記録がないため、PUBLISH 起点の購読ではこの判定が効かない。
- 関連する [0002](closed/0002-msf-draft-02-compression-signaling.md) は MSF_COMPRESSION の符号化を導入した。本 issue は Session の送信側記録の欠落を扱う。

## 設計方針

- `Session::send_publish` が PUBLISH で送る Track Properties から MSF_COMPRESSION を記録し、`Session::record_local_msf_compression` と同じ正規化と検証を適用する。
- INCLUDE_PROPERTIES=0 で Track Properties を空化する場合も、wire に残す MSF_COMPRESSION の値を記録する。MSF draft-02 §12.1.1 はトラックに付けた MSF_COMPRESSION を残す MUST であり、空化の対象から外す既存処理と整合させる。
- PUBLISH の送信が失敗した場合や subscription を登録しない場合は記録を残さない。`Session::forget_subscription` で `local_msf_compression` が除去される既存の経路を維持する。
- 送信側の既存の Object Property 併用検査と同じ `PROTOCOL_VIOLATION` を返し、セッションを閉じずに送信を拒否する。既存の SUBSCRIBE_OK / FETCH_OK 経路の挙動を変えない。

## 完了条件

- MSF_COMPRESSION の Track Property を含む PUBLISH を送信した後、その購読で MSF_COMPRESSION の Object Property を持つ Object を送信すると、既存の併用検査と同じエラーで拒否されること。
- MSF_COMPRESSION の Object Property が無い Object、または MSF_COMPRESSION の Track Property が無い PUBLISH では、既存どおり送信できること。
- INCLUDE_PROPERTIES=0 で Track Properties を空化した場合にも、PUBLISH の MSF_COMPRESSION が記録され、Object Property との併用が検出されること。
- SUBSCRIBE_OK と FETCH_OK の既存の記録と併用検査が変わらないこと。
- 上記の送信側のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- MSF_COMPRESSION の Track Property を自動的に PUBLISH へ追加すること。アプリが Track Properties を指定する責務は変えない。
- 受信側の MSF_COMPRESSION の判定。
