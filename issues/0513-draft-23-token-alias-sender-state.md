# 送信側の Authorization Token Alias 状態を管理する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression) は、送信側に次の MUST NOT を課す。

- 別の control stream で登録した Alias を、REGISTER を含むメッセージへの応答を受信する前に、別の control stream の USE_ALIAS で参照してはならない。
- USE_ALIAS を使ったメッセージへの応答を受信する前に、その Alias の DELETE を送ってはならない。

§8.9 はまた、一度登録した Token Alias を DELETE なしに再登録できないと定め、receiver は既に登録済みの Alias の REGISTER を受信すると `DUPLICATE_AUTH_TOKEN_ALIAS` でセッションを閉じる。現行の Session は受信側の `peer_token_cache` だけを管理し、送信側の Alias 登録、USE_ALIAS、DELETE の状態を持たない。アプリが `AuthorizationToken` を直接 `MessageParameters` に載せるため、上記の
MUST NOT をライブラリが検出できない。

## 現状

- `src/session/core.rs` の `AuthState` は `peer_token_cache` だけを持ち、送信側の Token Alias を管理する状態がない。
- `Session::new` は自側 SETUP の重複 REGISTER を検証するために `AuthTokenCache` を使うが、検証後は使い捨てにし、自側 SETUP で登録した Alias を送信側状態として保持しない。
- `src/session/core.rs` の `Session::apply_peer_message_auth_tokens` は受信した AUTHORIZATION_TOKEN を検証して `peer_token_cache` に反映するが、送信するメッセージの AUTHORIZATION_TOKEN を検査しない。
- `src/message_parameter.rs` の `AuthorizationToken` と `MessageParameterValue::AuthorizationToken` は公開型で、アプリが任意の Alias Type (REGISTER、USE_ALIAS、DELETE、USE_VALUE)、Token Alias、Token Type、Token Value を指定できる。
- 送信するメッセージは `Session::send_subscribe`、`Session::send_publish`、`Session::send_fetch`、`Session::send_request_update` などの API で組み立てられ、`MessageParameters` に AUTHORIZATION_TOKEN が含まれうる。Session は送信側の Alias の登録状態と応答待ちを追跡していない。
- [0019](closed/0019-draft-21-auth-token-cache-musts.md) は、peer の `MAX_AUTH_TOKEN_CACHE_SIZE` に基づく登録失敗時の purge をアプリの責務とし、自側 SETUP の Alias を peer max と突き合わせる公開 API を追加した。本 issue は purge の実行主体を変えず、送信する USE_ALIAS と DELETE の順序検証を扱う。

## 設計方針

- Session に送信側の Token Alias 状態を追加する。登録した Token Alias ごとに、登録元の stream と登録メッセージの応答待ちを保持する。Token Type と Token Value は、送信側の順序検証に不要なら保持しない。保持する場合は、`AuthTokenCache` と同様に `Debug` で実値を表示しない型にする。
- `AuthorizationToken` の Alias Type が REGISTER の場合、同じ Token Alias が既に登録済みなら、そのメッセージを送出する前に拒否する。未登録の Alias を USE_ALIAS で参照するメッセージも送出前に拒否する。USE_VALUE は登録状態に関係なく許可する。
- §8.9 の "control stream" は、専用の control stream と、制御メッセージを運ぶ bidi request stream の両方を含む。ある request stream で REGISTER を送った場合、その request の応答 (SUBSCRIBE_OK / PUBLISH_OK / FETCH_OK / REQUEST_OK / REQUEST_ERROR など) を受信するまでは別の stream で同じ Alias の USE_ALIAS を送れない。同じ stream での USE_ALIAS
  は応答を待たずに送れる。USE_ALIAS を送ったメッセージの応答が届くまで、同じ Alias の DELETE を送れない。
- 自側 SETUP に含まれる AUTHORIZATION_TOKEN の REGISTER は、セッション確立後に登録済みの初期状態として取り込む。SETUP には個別の応答メッセージがない。§8.9 の MUST NOT を SETUP に適用する場合の「REGISTER を含むメッセージへの応答」が何を指すかは明示されていないため、本実装では peer SETUP の受信とセッション確立を同期点とみなす。SETUP 由来の Alias を別の stream で USE_ALIAS できるのは、peer SETUP を受信してセッションが確立した後とする。この解釈を doc に記す。
- メッセージの応答は、request stream 上の request と REQUEST_UPDATE の応答として Session が受け取る。応答を受信したら、そのメッセージに含まれた REGISTER と USE_ALIAS の応答待ちを解消する。request が REQUEST_ERROR やキャンセルで終端した場合も、未解消の応答待ちをその時点で解消し、不要な状態を残さない。
- 送信 API は、違反するメッセージをイベントとして積まずにエラーを返す。セッションを閉じるのではなく、アプリが正しい順序で送信できるようにする。
- 既存の受信側の `peer_token_cache` の登録、解決、DELETE、重複検出の挙動は変更しない。
- peer の `MAX_AUTH_TOKEN_CACHE_SIZE` に基づく purge は、0019 のとおりアプリの責務を維持する。Session は、アプリが purge した Token Alias を送信側状態から削除する API を提供し、purge された Alias の以後の USE_ALIAS を未登録として拒否できるようにする。

## 完了条件

- 同じ Token Alias の REGISTER を 2 回送ろうとした場合に、2 回目が送出前に拒否されること。
- REGISTER の応答前に別の control stream で USE_ALIAS を送ろうとした場合に拒否され、同じ request stream または同じ control stream では許可されること。
- USE_ALIAS の応答待ちがある間に同じ Alias の DELETE を送ろうとした場合に拒否され、応答の受信後に許可されること。
- 未登録の Token Alias の USE_ALIAS が送出前に拒否されること。
- 自側 SETUP で登録した Token Alias を、セッション確立後の後続メッセージから参照できること。SETUP の重複 REGISTER は検出されること。
- 自側 SETUP で登録した Token Alias を、peer SETUP の受信とセッション確立の前に別の stream で USE_ALIAS しようとした場合は拒否されること。
- Token Type と Token Value を送信側状態に保持する場合、その実値が `Debug` 出力に現れないこと。
- request の REQUEST_OK / REQUEST_ERROR と、REQUEST_UPDATE の応答の受信後に、対応する REGISTER と USE_ALIAS の応答待ちが解消されること。
- アプリが purge した Token Alias を状態から削除でき、以後の USE_ALIAS が未登録として拒否されること。
- 上記の送信側のテストがあること。受信側の `peer_token_cache` の既存テストが変わらないこと。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- 受信側の Token Cache と Alias 解決の変更。
- Token の期限切れ判定と、peer の MAX_AUTH_TOKEN_CACHE_SIZE に基づく purge の実行主体の変更。
- Token Type ごとの Token Value の意味検証。
