# Native QUIC の ClientHello で MOQT ALPN と h3 を同時に提示する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §6.1.2 (Dereferencing a MOQT URI) は、クライアントが QUIC を使う場合、対応する MOQT の ALPN と `h3` を好きな組み合わせで、優先順に TLS ClientHello で提示すると定める。サーバーが MOQT の ALPN を選べば §6.2.2 の native QUIC、`h3` を選べば WebTransport を確立する。

現行の実装は、接続前にトランスポートを選び、1 本の QUIC 接続の ClientHello には 1 つの ALPN だけを載せる。`Transport::Auto` は `quic`、`wt-h3`、`qmux`、`wt-h2` の候補を別々の接続として競争させるため、同じ QUIC 接続上でサーバーが MOQT と `h3` を選ぶことはできない。draft が定める「ClientHello に複数のアプリケーションプロトコルを提示し、サーバーの選択に従う」経路になっていない。

この方式は [0139](closed/0139-add-alpn-transport-selection.md) が draft-21 の時点で ALPN の選択結果から経路を決める方式を採用せず、`--transport` で経路を固定する方式を選んだことと相反する。draft-23 の §6.1.2 の記述は draft-21 と同じである。現行実装が直ちに仕様違反とは言えないため、本 issue はバグ修正ではなく、0139 の設計判断を見直し、draft-23 の記述との差分を解消する設計変更として扱う。

## 現状

- `crates/tokio-moq/src/tls.rs` の `build_client_config` と `build_quic_client_config` は、1 つの ALPN バイト列だけを受け取り、`ClientConfig::alpn_protocols` に 1 要素だけを設定する。
- `crates/tokio-moq/src/lib.rs` の `MOQT_PROTOCOL` は `moqt-23` であり、native QUIC の接続はこの 1 要素だけを提示する。WebTransport over HTTP/3 の接続は `h3` を提示する。
- `crates/tokio-moq/src/lib.rs` の `Transport::Auto` は、`connection` が無い場合に `quic`、`wt-h3`、`qmux`、`wt-h2` を候補として別々の接続を作り、最初に確立した候補を採用する。`connect_transport` がトランスポートごとに `crate::quic::connect` または `webtransport_h3::WtClient::connect` を呼ぶ。
- `crates/tokio-moq/src/lib.rs` の `connect_resolved` は候補ごとに接続を作り、MOQT の SETUP は最初に確立した接続だけで交換する。SETUP の失敗による別候補へのフォールバックは行わない。
- 明示的な `Transport::Quic` と `Transport::WtH3` は、それぞれ `moqt-23` と `h3` だけを提示するテストと経路を持つ。
- `crates/tokio-moq/src/quic/connection.rs` の `connect` は、接続後に `verify_alpn` で選択結果を検証し、`moqt-23` 以外を拒否する。`h3` が選択された場合に接続を WebTransport へ引き継ぐ経路はない。
- `crates/tokio-moq/src/webtransport_h3.rs` のクライアントは、自ら QUIC 接続を作成する `WtClient::connect` を使う。既存の QUIC 接続を WebTransport に引き渡す API はない。
- [0139](closed/0139-add-alpn-transport-selection.md) は、ALPN の選択結果から経路を決める方式を採用せず、`--transport` で経路を確定する方式を選んだ。そのため現在の実装には、サーバーが `h3` を選んだときに `moqt://` から WebTransport へ進む経路がない。

## 設計方針

- `Transport::Auto` の QUIC 系の接続では、1 本の QUIC ClientHello に、サポートする MOQT の ALPN (`moqt-23`) と `h3` を優先順で提示する。サーバーが MOQT の ALPN を選んだ場合は native QUIC、`h3` を選んだ場合は同じ QUIC 接続上で WebTransport を確立する。
- 0139 の決定を見直し、本 issue は ALPN の選択結果で native QUIC と WebTransport を分岐させる方式を採用する。`--transport` の明示指定は維持し、`Transport::Auto` のときだけ ALPN の選択結果を使う。
- WebTransport を既存の QUIC 接続で確立するため、`webtransport_h3` のクライアントに、確立済みの QUIC 接続や H3 の接続状態を受け取る経路を追加する。ALPN の選択結果は、QUIC の接続確立後に取得し、native QUIC と WebTransport のどちらへ進むかを決める。
- `crates/tokio-moq/src/quic.rs` の `verify_alpn` と、`crates/tokio-moq/src/quic/connection.rs` の `connect` を、`moqt-23` と `h3` の両方を受け付け、選択された ALPN を呼び出し元へ返すようにする。`h3` が選択された場合は WebTransport の確立へ進み、native QUIC の MOQT セッションとして扱わない。
- 明示的な `Transport::Quic` と `Transport::WtH3` は、利用者がトランスポートを固定する指定として、従来どおり 1 つの ALPN だけを提示する。`Transport::Auto` は QUIC の候補についてこの 1 接続の ALPN 選択経路を使い、QMux (TCP+TLS) と WebTransport over HTTP/2 (TCP+TLS) は従来の候補競争を維持する。
- `Transport::Auto` の `connection` が無い場合の候補集合を、QUIC の 1 接続 (ALPN で native QUIC / WebTransport を選択)、QMux、WebTransport over HTTP/2 の 3 系統に整理する。`quic` と `wt-h3` を別々の接続として競争させる現行の候補集合は使わない。`connection=q` では `h3` を提示せず、`connection=wt` では `moqt-23` を提示しない。
- `connection=q` と `connection=wt` の MSF の制約は変えない。`connection=q` は native QUIC を必須とし、`connection=wt` は WebTransport を必須とする。
- `connection=q` のように native QUIC が必須の経路では `h3` を提示せず、`connection=wt` のように WebTransport が必須の経路では `moqt-23` を提示しない。`Transport::Auto` が 1 本の QUIC 接続で両方を提示するのは、URL の `connection` と明示的なトランスポート指定のどちらも接続種別を強制しない場合に限る。
- サーバーが ALPN を選択しなかった場合、または双方が対応しない ALPN を選択した場合は、現在の ALPN 検証と同じく接続を失敗させる。
- `crates/tokio-moq/src/lib.rs` の `connect` と `Transport` の doc、および `crates/tokio-moq/src/tls.rs` の ALPN の doc を新しい提示規則に合わせる。
- `docs/happy-eyeballs.md` の `Transport::Auto` の候補表と説明を、`quic` と `wt-h3` が 1 本の QUIC 接続上の ALPN 選択に統合される形に更新する。
- `crates/tokio-moq/README.md` のトランスポート選択と ALPN の説明を更新する。

## 完了条件

- `Transport::Auto` で QUIC 接続を試すとき、ClientHello の ALPN の列に `moqt-23` と `h3` が優先順で含まれること。
- サーバーが `moqt-23` を選択した場合に native QUIC の MOQT セッションが確立し、`h3` を選択した場合に同じ QUIC 接続上で WebTransport の MOQT セッションが確立すること。
- `Transport::Quic` は `moqt-23` だけ、`Transport::WtH3` は `h3` だけを提示すること。
- サーバーが対応しない ALPN を選択した場合、または ALPN を選択しない場合に接続が失敗すること。
- `verify_alpn` と `connect` が `moqt-23` と `h3` の両方を受理し、選択結果に応じて native QUIC と WebTransport に分岐すること。
- QMux と WebTransport over HTTP/2 のトランスポート選択と、`connection=q` / `connection=wt` の制約が変わらないこと。
- `crates/tokio-moq` のテストで、ALPN の提示内容と、MOQT / WebTransport の分岐を固定すること。
- `docs/happy-eyeballs.md` の `Transport::Auto` の候補表が新しい接続経路と一致すること。
- `Transport::Auto` の候補集合が、QUIC の 1 接続と TCP 系の候補に整理されていること。
- `crates/tokio-moq/README.md` のトランスポート選択と ALPN の説明が新しい経路と一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- QMux と WebTransport over HTTP/2 の ALPN の組み合わせ提示。
- SVCB / HTTPS レコードによるエンドポイントと ALPN の事前取得。
- MSF の `connection` パラメータの意味の変更。
