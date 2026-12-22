# moq-sub が catalog の authInfo を参照して認可要件を判断しトークンを提示する

- Created: 2026-12-22
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-22
- Deps-Closed: 0539

## 目的

draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) は、track の `authInfo` の存在がその track へのアクセスに認可が必要であることを示すと定める。§11.5.1 (Discovering Authorization Requirements) は、購読者が track ごとに `authInfo` を見て認可要件を判断すると定める。
§11.5.3 (Presenting Authorization) は、track に紐づくトークンを、その track に関係する AUTHORIZATION TOKEN パラメータを受け付けるすべての制御メッセージへ MUST で付与すると定める。

moq-sub は現在 `authInfo` を参照せず、`MoqtClient` が URL の `cat_tokens` を `with_auth_parameters` を通る制御メッセージへ付けている。track ごとの認可要件の判断と、`authInfo` に基づくトークン選択ができていない。

## 現状

- `MsfTrack.auth_info` は `Option<Vec<MsfAuthInfo>>` として実装済みで、`MsfAuthInfo` は `scheme` と scheme 固有の生 JSON 値 `value_raw` を持つ。moq-sub には `auth_info` を参照するコードが無い。
- moq-sub の track 選択 (`select_video_info` / `select_audio_info` / `select_sap_timeline_info`) は `authInfo` を見ない。
- `MoqtClient` は URL の `cat_tokens` から `AuthorizationToken` を組み立て、`with_auth_parameters` で PUBLISH / PUBLISH_NAMESPACE / SUBSCRIBE / FETCH / REQUEST_UPDATE に全トークンを付ける。`subscribe_namespace` と `subscribe_tracks` は `with_auth_parameters` を通らず、URL の `cat_tokens` を付けない。要求ごとに提示するトークンを選ぶ API は無い。
- `--subscribe-tracks` モードでは、通常は media track に SUBSCRIBE / FETCH / REQUEST_UPDATE を送らず、SUBSCRIBE_TRACKS で namespace を購読して PUBLISH を受理する。SUBSCRIBE_TRACKS の応答失敗や PUBLISH の不達時は `fallback_publish_track` が SUBSCRIBE / FETCH / REQUEST_UPDATE にフォールバックする。
- control GOAWAY と request stream GOAWAY の移行では、`resubscribe_tracks` / `reissue_request` / `reissue_fetch` が既存 API で SUBSCRIBE / FETCH を再発行する。選択した認可トークンを保持して再発行に使う経路が無い。
- `src/moqt_uri.rs` の `decode_cat_token` は URI の `cat` パラメータを Base64 / base64url、パディング有無でデコードし、空トークンを拒否する。`ServerUrl::cat_tokens` はこの規則で作られる。
- moq-pub は `cat` が指定された配信で `authInfo` に `{"cat":"%cat%"}` を書く。変数置換が配線されると、値は URI fragment の `cat` の Base64 トークンになる。
- `docs/missing-features.md` の 6.4 は、moq-sub が `authInfo` を参照せず認可要件を判定しない現状を記録している。

## 設計方針

- 以下でいう通常の per-track 購読経路とは、`--subscribe-tracks` モード以外で、catalog から選んだ track を SUBSCRIBE / FETCH / REQUEST_UPDATE で購読する経路を指す。`--subscribe-tracks` モードの track 選択、SAP Type timeline の購読、フォールバック経路とその移行再発行は通常の per-track 購読経路に含めない。
- moq-sub は track 選択時に `MsfTrack.auth_info` を確認し、認可が必要な track かどうかと、提示できる scheme を判断する。SAP Type timeline track の選択でも `authInfo` を確認する。`--subscribe-tracks` モードはこの判定の対象外とし、既存の track 選択を維持する。
- 通常の per-track 購読経路で、`authInfo` が無い track は認可不要として扱い、その track の SUBSCRIBE / FETCH / REQUEST_UPDATE には per-track の認可トークンを提示しない。URL の `cat_tokens` をこの経路へ自動で付けない。`authInfo` がある track は、対応する scheme とトークンが揃う場合だけ購読する。利用可能なトークンが無い track は購読せず、英語の警告を出して次の候補へ進む。
- 通常の per-track 購読経路で、`cat` scheme は、変数置換後の `value_raw` を JSON 文字列として読み、URI の `cat` パラメータと同じ復号規則でバイト列にして C4M の CAT トークンとして `AuthorizationToken` に変換する。
  Base64 / base64url とパディング有無の受理範囲を `ServerUrl::cat_tokens` と揃え、復号処理は共通のヘルパにまとめる。`value_raw` が JSON 文字列でない場合は利用可能なトークンが無いものとして扱う。`privacy-pass` など未対応の scheme は認可方式として扱い、対応できない場合は購読しない。
- `MoqtClient` に、その要求で提示する認可トークンを呼び出し側が指定できる API を追加する。呼び出し側がトークン集合を明示した場合は URL 由来の `cat_tokens` を自動付与せず、明示したトークンだけを付ける。既存 API の挙動は変えない。
- moq-sub は、通常の per-track 購読経路で track ごとに選んだトークンを、その track に関係する SUBSCRIBE / FETCH / REQUEST_UPDATE で一貫して提示する。`authInfo` が無い track には空のトークン集合を渡す。SETUP は従来どおり URL の `cat_tokens` を使う。
- catalog track の購読は、catalog 自体の `authInfo` を持たないため従来どおり URL の `cat_tokens` を使う。
- 通常の per-track 購読経路で、control GOAWAY と request stream GOAWAY の移行で再発行する SUBSCRIBE / FETCH / REQUEST_UPDATE には、選択時に保持したトークンを使う。
  `VideoTrackInfo` / `AudioTrackInfo` / `SapTimelineInfo` と `SubscribeTarget` / `FetchRequestTarget` にトークンを保持し、再発行経路で新しい API を使う。
  移行先の新しい catalog の `authInfo` に基づく track の再選択は本 issue の範囲外とする。`--subscribe-tracks` モードのフォールバック経路の移行再発行は、既存 API と URL の `cat_tokens` を使う。
- catalog の delta update で追加された track の購読は本 issue の範囲外とする。既存の track 選択と購読の経路を対象にする。
- `docs/missing-features.md` の 6.4 を実装に合わせて更新し、移行先 catalog の `authInfo` 再評価を範囲外とする制約を 6.6 に追記する。

## 範囲外

- `--subscribe-tracks` モード全体。SUBSCRIBE_TRACKS と SUBSCRIBE_NAMESPACE への認可トークン付与に加え、`authInfo` に基づく track 選択、SAP Type timeline の選択と購読、フォールバック経路の per-track トークン提示、その移行再発行も本 issue の対象外とする。
  SUBSCRIBE_NAMESPACE は moq-sub が送らず、SUBSCRIBE_TRACKS は track 単位の要求ではないため、本 issue の per-track トークン選択の対象外とする。現状の挙動を変えない。
- catalog の delta update で追加された track の購読と、その `authInfo` の再評価。
- control GOAWAY / side session 移行後の新しい catalog の `authInfo` に基づく track の再選択。移行時の再発行には選択済みのトークンを使う。

## 完了条件

- 通常の per-track 購読経路で、`authInfo` が無い track と、対応するトークンがある `cat` の track と、トークンが無い `cat` の track を区別して扱うこと。
- 通常の per-track 購読経路で、`authInfo` が無い media track の SUBSCRIBE / FETCH / REQUEST_UPDATE には per-track の認可トークンを付けず、URL の `cat_tokens` も付けないこと。
- 通常の per-track 購読経路で、トークンが無い、または未対応の scheme しかない track を購読せず、警告を出すこと。
- 通常の per-track 購読経路で、`authInfo.cat` のトークンが `AuthorizationToken` (Token Type CAT) として SUBSCRIBE / FETCH / REQUEST_UPDATE に付くこと。Base64 / base64url とパディング有無の受理範囲が URI の `cat` パラメータと一致すること。
- 通常の per-track 購読経路で、`authInfo.cat` の `value_raw` が JSON 文字列でない場合は、利用可能なトークンが無いものとして扱うこと。
- 通常の per-track 購読経路で、SAP Type timeline track も `authInfo` を確認すること。
- トークンを明示した要求には、URL 由来の `cat_tokens` が重複して付かないこと。
- 既存の URL `cat_tokens` を使う API の挙動が変わらないこと。
- 通常の per-track 購読経路で、control GOAWAY と request stream GOAWAY の移行後の再発行でも、選択済みのトークンが SUBSCRIBE / FETCH / REQUEST_UPDATE に付くこと。
- `--subscribe-tracks` モード (track 選択、SUBSCRIBE_TRACKS、フォールバックの SUBSCRIBE / FETCH / REQUEST_UPDATE を含む) と SUBSCRIBE_NAMESPACE の既存挙動が変わらないこと。
- `docs/missing-features.md` の 6.4 と 6.6 が実装と一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。
