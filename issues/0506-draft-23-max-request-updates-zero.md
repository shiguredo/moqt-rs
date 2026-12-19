# MAX_REQUEST_UPDATES の広告値と REQUEST_UPDATE の受入上限を一致させる

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES) は、MAX_REQUEST_UPDATES を、endpoint が受け入れられる 1 本の request stream あたりの未応答 REQUEST_UPDATE の最大数と定める。値が 0 の場合は「endpoint が REQUEST_UPDATE の同時実行数を制限しない」ことを意味し、オプションが存在しない場合の既定値も 0 である。広告した値を超える REQUEST_UPDATE を受けた場合は
`TOO_MANY_REQUEST_UPDATES` でセッションを閉じる MUST がある。

現行実装は、自側の MAX_REQUEST_UPDATES が 0 のときにも、実装独自の `MAX_PENDING_UPDATE_GROUPS = 256` に達した時点で `TOO_MANY_REQUEST_UPDATES` でセッションを閉じる。peer には制限がないと宣言しているため、この終了は広告と矛盾する。また、`MAX_PENDING_UPDATE_GROUPS` は合体後の未応答更新グループ数であり、未応答 REQUEST_UPDATE 数そのものではない。

## 現状

- `src/session/core.rs` の `Session::local_max_request_updates` は、自側の SETUP Options に MAX_REQUEST_UPDATES がない場合に 0 を返す。クライアントの SETUP を組み立てる `src/parameter.rs` の `build_client_setup_options` も、このオプションを追加しない。
- `src/session/subscription/recv.rs` の `Session::handle_peer_request_update` は、`local_max > 0` のときに未応答 REQUEST_UPDATE 数を数え、広告値を超えたら `TOO_MANY_REQUEST_UPDATES` で閉じる。`local_max == 0` のときはこの数による制限をしない。
- 同ファイルの `Session::push_pending_update_group` は、`local_max_request_updates() == 0` のときだけ `MAX_PENDING_UPDATE_GROUPS` を適用し、超過時に `TOO_MANY_REQUEST_UPDATES` でセッションを閉じる。`local_max > 0` のときは、広告値を超える未応答更新数の比較で閉じる。
- `MAX_PENDING_UPDATE_GROUPS` は、連続する合体可能な REQUEST_UPDATE を 1 つの pending group にまとめる実装の上限である。通常の REQUEST_UPDATE を 257 通送ってもグループ数は 1 のままになる。閉じるのは、FILL_PARAMETERS を含む更新などで 257 個のグループが溜まった場合である。
- `MAX_PENDING_UPDATE_GROUPS` の判定は `local_max == 0` のときにだけ有効である。既定値を 256 にすると、この実装上限は実質的に使われなくなる。
- `build_client_setup_options` は MAX_REQUEST_UPDATES を指定する引数を持たず、`MoqtClient` の接続経路はこの関数が作った SETUP Options を使う。`Session::new_client` / `Session::new_server` に `SetupOptions` を直接渡す低レベル API では、0 を含む任意の値を指定できる。
- `tests/test_session/subscription/request_update.rs` の既存テストは、MAX_REQUEST_UPDATES=0 の状態で pending group が 256 を超えると `TOO_MANY_REQUEST_UPDATES` になることを固定している。
- 資源保護のために実装上限を設けること自体は必要である。問題は、広告していない上限を `TOO_MANY_REQUEST_UPDATES` というプロトコル違反の終了コードで適用している点にある。

## 設計方針

- 既定値として 256 を広告する。`Session::new_client` と `Session::new_server` が受け取った `SetupOptions` に MAX_REQUEST_UPDATES がない場合、Session の SETUP 構築時に 256 を補う。`build_client_setup_options` は呼び出し側が指定した値をそのまま作るだけにし、既定値の注入は Session の 1 か所で行う。これにより、クライアントとサーバーの双方で同じ既定値がワイヤに載る。
- Session の自側上限も、同じ既定値関数を使って 256 を返す。SETUP のワイヤ値と `Session::local_max_request_updates` の判定が一致するようにする。アプリが 0 を含む値を明示した場合は、その値を優先する。
- 256 を広告した場合、未応答 REQUEST_UPDATE 数が 256 までは受理し、257 で `TOO_MANY_REQUEST_UPDATES` で閉じる。この判定は既存の `handle_peer_request_update` の計数を使う。
- `MAX_PENDING_UPDATE_GROUPS` を理由にした `TOO_MANY_REQUEST_UPDATES` の終了を削除する。未応答 REQUEST_UPDATE 数の上限は、広告した MAX_REQUEST_UPDATES でだけ適用する。pending group は合体処理の内部構造であり、プロトコル上の同時実行数と一致しないものを上限の根拠にしない。
- アプリが 0 を明示した場合は、§9.1.7 の定義どおり無制限として扱い、pending group の数や MAX_PENDING_UPDATE_GROUPS を理由に `TOO_MANY_REQUEST_UPDATES` で閉じない。0 を明示できるのは低レベル API に限ることを doc に明記する。高レベル API が 0 を指定する必要がある場合は、別 issue で指定経路を追加する。
- 高レベル API が既定の 256 を固定することを doc に明記し、低レベル API との差を利用者が判断できるようにする。
- SETUP の既定値の変更によって既存のテストと example の SETUP 内容が変わるため、MAX_REQUEST_UPDATES を明示しない経路のテスト期待値を更新する。

## 完了条件

- MAX_REQUEST_UPDATES を指定しないクライアントとサーバーの SETUP に、0x08 と 256 が含まれること。
- 自側の MAX_REQUEST_UPDATES が未指定のとき、`Session::local_max_request_updates` が 256 を返し、SETUP の広告値と一致すること。
- 未応答の REQUEST_UPDATE が 256 のときは受理し、257 のときに `TOO_MANY_REQUEST_UPDATES` でセッションを閉じること。
- MAX_REQUEST_UPDATES に 0 を明示した場合、257 以上の pending group が溜まっても `TOO_MANY_REQUEST_UPDATES` でセッションを閉じないこと。
- MAX_REQUEST_UPDATES に 256 より大きい値を指定した場合、広告値に達するまでは `MAX_PENDING_UPDATE_GROUPS` を理由として `TOO_MANY_REQUEST_UPDATES` で閉じないこと。
- クライアントとサーバーの Session が生成する SETUP が既定の 256 を含み、高レベル API から 0 を指定できないこと、低レベル API では 0 を指定できることを doc に明記すること。
- 低レベル API から 0 を指定した場合の扱いと、SETUP の既定値、上限値のテストがあること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 他の SETUP Option の既定値。
- REQUEST_UPDATE の 1 メッセージあたりのパラメータ数上限。
- 高レベル API から MAX_REQUEST_UPDATES に 0 を指定するための引数追加。
- 0 を明示した場合のメモリ消費を制限するための別の仕組み。
