# moq-pub の LOCMAF で FairPlay の certURL を扱う

- Created: 2026-12-03
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

CMSF-01 §4.1.1.4.3 は、サーバー証明書を必要とする DRM システム (例: FairPlay Streaming) では `certURL` を REQUIRED と定める。§4.1.1.4.5 は `pssh` を Optional とし、Widevine / PlayReady では SHOULD とする。§5.2 の例でも、FairPlay の entry は `laURL` と `certURL` を持ち、`pssh` を持たない。FairPlay は `certURL` で宣言できる。

0470 は FairPlay の `certURL` を必須としてカタログの decode / encode で検証する。0484 は ClearKey / Widevine の entry を組み立て、`--drm-la-url` で `laURL` を載せられるようにするが、FairPlay は対象外である。

0477 は入力 CMAF の `pssh` から `CmsfContentProtection` を作るため、`certURL` を入力から得られず、FairPlay の `pssh` を英語のエラーにしている。この状態では、moq-pub は FairPlay の Content Protection を catalog に載せられない。

本 issue では、`--drm-cert-url <URL>` を追加し、FairPlay の `CmsfContentProtection` を catalog に載せられるようにする。暗号化・復号と DRM のライセンス取得は範囲外とし、既存の暗号化済み CMAF chunk をそのまま配信する。

前提は 0470 / 0476 / 0477 / 0480 / 0481 / 0484 と、E2E の購読側の 0479 である。実装順は 0470 → 0476 → 0477 → (0480 と 0484 は相互に独立) → 0481 → 本 issue とする。0477 は映像 (`Encv`) だけを扱うため、本 issue も映像だけを対象にする。

## 現状

- 0470 / 0476 / 0477 / 0484 は未実装である。現行の `src/msf.rs` に `CmsfContentProtection` / `CmsfDrmSystem` / `CmsfDrmUrl` はなく、`crates/moq-pub/src/cli.rs` の `Config` に DRM の設定もない。
- 0470 の完了後、カタログの decode / encode は、`systemID` が FairPlay (`94ce86fb-07ff-4f43-adb8-93d2fa968ca2`、CMSF-01 Table 4) で `certURL` がなければ `InvalidCatalog` にする。
- 0477 の完了後、`--input-cmaf` は保護された track の入力 `pssh` ごとに 1 つの `CmsfContentProtection` を作り、`la_url` / `cert_url` は常に `None` にする。FairPlay の `pssh` は英語のエラー、`pssh` を持たない保護 track も英語のエラーである。
- 0484 の完了後、`--drm-system <clearkey|widevine>` と `--drm-la-url <URL>` が加わり、entry の組み立ては `crates/moq-pub/src/drm.rs` の関数に集約される。
  - `--drm-la-url` は ClearKey / Widevine の entry にだけ載り、それ以外のシステムへの指定と、複数システムで `--drm-system` 未指定のときは英語のエラーになる。
  - FairPlay の `pssh` は引き続き英語のエラーであり、`pssh` が無い入力は `--drm-system clearkey` のときだけ ClearKey として扱う。
- 0477 は、保護された track の init data に `sinf` / `schm` / `schi` / `tenc` があることを要求する (CMSF-01 §4.2)。`tenc` と `schm` から `LocmafTencDefaults` を組み立てる経路は 0477 のものを使う (0481 も同じ経路を使う)。
- LOCMAF-02 §13 は DRM の signaling を CMSF の `contentProtections` / `contentProtectionRefIDs` で行い、per-fragment の `pssh` は対象外とする。0477 は per-fragment の `pssh` を英語のエラーで拒否する。

## 設計方針

### CLI オプション

- `crates/moq-pub/src/cli.rs` の `Config` に `drm_cert_url: Option<String>` を追加し、`--drm-cert-url <URL>` を noargs で定義する。doc は英語で書き、FairPlay の証明書 URL であり `--input-cmaf` と併用することを示す。
- `--drm-cert-url` は `--input-cmaf` の経路だけで使う。`--input-mp4` / `--input-mp4-reencode` / live capture と併用した場合は英語のエラーにする。DRM の signaling を作らない経路で指定を受け付けると、指定したのに保護されていない catalog が出るためである。
- `--input-cmaf-audio` (0480 / 0481) は音声だけの経路なので、`--drm-cert-url` との併用は英語のエラーにする。`--input-cmaf` と `--input-cmaf-audio` を併用した場合は、`--drm-cert-url` を映像 track にだけ適用し、音声経路には `drm_cert_url` を渡さない (0481 の `cert_url: None` のまま)。
- 空文字列は英語のエラーにする。URL の形式は 0470 と同じく検証しない。カタログの decode / encode が URL の形式を検証しないため、CLI だけ厳しくしない。
- `--drm-system` (0484) に `fairplay` を追加しない。FairPlay は `--drm-cert-url` で宣言する。`--drm-cert-url` と `--drm-system` は独立であり、0484 の `--drm-system` と `pssh` の一致検査を通る入力で、`--drm-system` が選ぶ entry と FairPlay の entry を並べる。
- `--drm-la-url` (0484) は ClearKey / Widevine の entry にだけ載る。FairPlay の entry には載せない。`laURL` は CMSF-01 §4.1.1.4.2 で Optional であり、FairPlay の `laURL` は本 issue の範囲外とする (§5.2 の例は `laURL` も持つが、本 issue は `certURL` だけを扱う)。
- `--drm-cert-url` の値はログとエラーメッセージに出さない。証明書 URL は token を含み得るためである。0470 の `CmsfDrmUrl` の `Debug` だけでは、カタログ JSON 全体を出す既存のログを守れない (後述)。

### `--drm-system` / `--drm-la-url` との関係

- 0484 の「複数のシステムがあり `--drm-system` が無ければ `--drm-la-url` はエラー」の判定から FairPlay を除外する。FairPlay は `--drm-la-url` の適用先にしないため、残りの ClearKey / Widevine のシステム数だけで判定する。0481 が映像と音声を連結した後のシステム数検査でも同じく FairPlay を除外し、残りの ClearKey / Widevine のシステム数だけで判定する。
- FairPlay の entry は `--drm-la-url` の適用先にしない。`--drm-cert-url` と `--drm-la-url` を指定し、ClearKey / Widevine の entry が 1 つもできない場合は、適用先なしの英語のエラーにする。FairPlay の entry に `laURL` を載せて回避しない。
- 入力が FairPlay と Widevine の `pssh` を持ち、`--drm-cert-url` と `--drm-la-url` が指定された場合は成功させる。Widevine の entry に `laURL`、FairPlay の entry に `certURL` を載せる。
- `pssh` が無く `--drm-system clearkey` と `--drm-cert-url` を指定した場合は、0484 が組み立てる ClearKey の entry と FairPlay の entry を並べる。
- `pssh` が無く `--drm-cert-url` だけを指定した場合は、0484 の「`pssh` なし + `--drm-system` なしはエラー」を適用せず、FairPlay の entry を作る。

### FairPlay の entry の組み立て

- 0484 が追加する `crates/moq-pub/src/drm.rs` の entry 組み立て関数に `drm_cert_url` を渡す。0484 は FairPlay の `pssh` を英語のエラーにするため、`--drm-cert-url` がある場合だけ FairPlay の entry を組み立てる分岐を足す。
- 入力 `pssh` の `system_id` は 16 バイトである。FairPlay の判定は、CMSF-01 Table 4 の `94ce86fb-07ff-4f43-adb8-93d2fa968ca2` を 16 バイトにした値と直接比べる。0470 のカタログ検証は UUID 文字列を大文字小文字を区別せずに比べるが、ここはバイト列の比較なので表記の揺れは問題にならない。
- 保護された track (`Encv` と `tenc`) で `--drm-cert-url` が指定されたとき、FairPlay の `CmsfContentProtection` を 1 つ作る。
- 入力の init segment に FairPlay の `pssh` がある場合は、0477 の `pssh` の扱いと同じく `PsshBox` を `Decode` して `Encode` し直し、Base64 にした値を使う。
  - `CmsfDrmSystem::cert_url` に `CmsfDrmUrl { url: <CLI の値>, kind: None }` を載せる。
  - 0477 は FairPlay の `pssh` を英語のエラーにしているため、この entry は 0484 の組み立て関数に `--drm-cert-url` の分岐を足して作る。FairPlay の entry を二重に作らない。
  - FairPlay の `pssh` がない場合は、`pssh: None` の FairPlay の entry を 1 つ足す。`system_id` は Table 4 の値、`default_kids` は `tenc.default_kid` の UUID 表記、`scheme` は `schm.scheme_type` から作る (0477 と同じ)。
- 入力に systemID を示す `pssh` がない場合、`--drm-cert-url` を FairPlay の宣言として扱う。この経路で作る entry の `systemID` は Table 4 の FairPlay の値にする。
- `CmsfDrmSystem::cert_url` は FairPlay の entry にだけ載せる。systemID が FairPlay でない entry には載せない。0470 は FairPlay 以外のシステムに `certURL` を要求しないため、他の entry の `cert_url` は `None` のままにする。指定した `certURL` が FairPlay 以外の entry に載らないことを「無視」の実装とする。指定自体は FairPlay の entry として使われるため、警告は出さない。
- 入力の `pssh` が Widevine などの FairPlay 以外だけで `--drm-cert-url` が指定された場合も、FairPlay の entry を 1 つ足す。FairPlay は `pssh` を必須としない (CMSF-01 §4.1.1.4.5) ため、`certURL` だけで宣言できる。track の `contentProtectionRefIDs` は、0477 の全 entry の `refID` に FairPlay の entry の `refID` を加えたものにする。
- `refID` は 0477 の採番 (`cp-{index}`) をそのまま使う。FairPlay の entry を足す場合は、既存の entry の数 (0 の場合も含む) を開始 index として次の index を使い、カタログ内で一意にする。
- `CmsfDrmUrl` の `kind` (JSON の `type`) は指定しない。CLI は URL だけを受け付け、MIME type は入力から得られないためである。

### 失敗時の扱い

- 入力に FairPlay の `pssh` があり `--drm-cert-url` が指定されていない場合は、0484 の英語のエラーを維持する。メッセージで `--drm-cert-url` の指定を案内する。
- 入力に `pssh` が無く、`--drm-cert-url` も `--drm-system` も指定されていない場合は、0484 の英語のエラー (pssh なし + --drm-system なし) のままにする。
- 入力に FairPlay の `pssh` があり `--drm-cert-url` と `--drm-la-url` が指定され、ClearKey / Widevine の entry が 1 つもできない場合は、0484 の `--drm-la-url` のエラー (適用先なし) にする。
- 保護されていない track に `--drm-cert-url` が指定された場合は、英語の警告を 1 回出して無視する。暗号化されていない track に `contentProtectionRefIDs` を載せると CMSF-01 §4.1.2 に反するため、`contentProtections` も `contentProtectionRefIDs` も作らない。
- 上記以外の 0484 の拒否 (`--drm-system` と `pssh` の不一致、Widevine の `pssh` なしなど) と、0477 の入力の拒否 (`sgpd` / `sbgp` / `subs`、per-fragment `pssh`、`tenc` や `schm` の欠如など) は、それぞれの挙動を変えない。
- 生成したカタログは 0470 の decode / encode の検証を通るようにする。FairPlay の entry は常に `certURL` を持つため、0470 の「FairPlay で `certURL` がない」検証には掛からない。

### カタログへの反映

- 0484 の `crates/moq-pub/src/drm.rs` の関数が返す `content_protections` に FairPlay の entry を加え、`CatalogVideoTrack::content_protection_ref_ids` に `refID` を加える。`CatalogContext` と `CatalogVideoTrack` の持ち方は 0484 / 0477 のまま変えない。
- カタログの `contentProtections` の `drmSystem` に `certURL` の object が入り、`url` だけを持つ。`type` は載せない (0470 の `CmsfDrmUrl::kind` を `None` にする)。
- `certURL` の値はログに出さない。0470 の `CmsfDrmUrl` の `Debug` だけでは足りない。`crates/moq-pub/src/catalog.rs` の `send_catalog` がカタログ JSON 全体を `tracing::info!` で出しており、ここに `certURL` / `laURL` / `pssh` が現れるためである。`send_catalog` のログを、カタログ JSON 全体ではなく URL と `pssh` を伏せた要約に変更する。この変更は 0477 / 0484 の値にも効く。

### ドキュメント

- `crates/moq-pub/README.md` の CLI オプション表に `--drm-cert-url` を追加し、`--input-cmaf` 専用であること、FairPlay の `pssh` がなくても `certURL` だけで宣言できることを書く。`--input-mp4` / `--input-mp4-reencode` と併用できないオプションの注意事項にも加える。`certURL` はカタログとして全購読者に配信されるため、認証トークンを含む URL を指定しないことを書く。
- `docs/msf.md` の CMSF の節に、moq-pub の FairPlay の扱いを追記する。`certURL` が必須であること、FairPlay の `pssh` は Optional であり省略できること、`certURL` を指定しない場合のエラー、FairPlay 以外の entry に `certURL` を載せないこと、`--drm-la-url` を FairPlay の entry に載せないことを書く。0484 が追記する「FairPlay を範囲外とする判断」は削除するか、FairPlay 対応の記述に置き換える。

## テスト

- `shiguredo_mp4` の `Fmp4SegmentMuxer` で作った実際の保護 CMAF chunk を入力にする (モックは使わない)。`Encv` の sample entry に `sinf` / `schm` / `schi` / `tenc` を組み立て、init segment の `pssh` は `SegmentMuxerOptions::pssh_boxes` で渡す。FairPlay の `pssh` は `system_id` を Table 4 の値にした `PsshBox` で作る。
- 単体テストで次のケースを固定する。
  - FairPlay の `pssh` と `--drm-cert-url` の入力: catalog の entry が `systemID` / `certURL.url` / `pssh` / `scheme` / `defaultKID` を持ち、`certURL` に `type` がなく、track の `contentProtectionRefIDs` がその `refID` を参照すること。
  - FairPlay の `pssh` がなく `--drm-cert-url` だけの入力: `pssh` を持たない FairPlay の entry ができ、`certURL` が載ること。0484 の「`pssh` なし + `--drm-system` なしはエラー」にならないこと。
  - Widevine の `pssh` と `--drm-cert-url` の入力: Widevine の entry (`pssh` あり、`certURL` なし) と FairPlay の entry (`pssh` なし、`certURL` あり) の 2 つができ、track が両方を参照すること。
  - `pssh` が無く `--drm-system clearkey` と `--drm-cert-url` を指定した入力: ClearKey の entry と FairPlay の entry の 2 つができること。
  - Widevine の `pssh` を持つ入力に `--drm-system widevine` と `--drm-cert-url` を指定した場合: Widevine の entry と FairPlay の entry の 2 つができること。
  - FairPlay と Widevine の `pssh` に `--drm-cert-url` と `--drm-la-url` を指定した入力: Widevine の entry に `laURL`、FairPlay の entry に `certURL` が載り、両方が成功すること。
  - FairPlay の `pssh` と `--drm-cert-url` と `--drm-la-url` を指定した入力: `laURL` の適用先が無いため英語のエラーになること。
  - FairPlay の `pssh` があり `--drm-cert-url` がない入力: 0484 の英語のエラーになり、メッセージが `--drm-cert-url` を案内すること。
  - `pssh` が無く `--drm-cert-url` も `--drm-system` もない入力: 0484 の英語のエラーになること。
  - 保護されていない入力に `--drm-cert-url` を指定: 英語の警告が 1 回出て、`contentProtections` と `contentProtectionRefIDs` が作られないこと。
  - `--input-cmaf` 以外の入力との併用、空文字列の `--drm-cert-url` が英語のエラーになること。
  - `--input-cmaf-audio` 単独での `--drm-cert-url` が英語のエラーになり、`--input-cmaf` との併用では映像 track にだけ FairPlay の entry が付き、音声 track には付かないこと。
  - `--input-cmaf` (Widevine + FairPlay) と `--input-cmaf-audio` (Widevine) に `--drm-cert-url` と `--drm-la-url` を指定し、`--drm-system` を省略した場合、FairPlay をシステム数に数えずに成功し、Widevine の entry に `laURL`、FairPlay の entry に `certURL` が載ること。
  - `send_catalog` のログに `certURL` / `laURL` / `pssh` の実値が出ないこと。
- 生成したカタログを 0470 の `MsfCatalogDocument` の decode / encode に通し、往復一致すること。FairPlay の `certURL` を落としたカタログが `InvalidCatalog` になることも確かめる。
- `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きの E2E テストを追加する。0484 の E2E と同じく `shiguredo_mp4` などで保護 CMAF 入力を組み立て、0479 の moq-sub で購読・録画する。
  - FairPlay の `pssh` あり / なしの 2 ケースを publish する。`--drm-cert-url` には `https://example.com/fairplay/cert` を渡す。
  - 0484 が追加する catalog track を購読するヘルパーを使い、`contentProtections` の FairPlay の entry の `systemID` と `certURL` を確かめる。
  - E2E は `certURL` の signaling だけを対象にし、証明書の取得と復号は行わない。実在の証明書 URL と鍵は使わない。

## 完了条件

- `--input-cmaf` と `--drm-cert-url` で、FairPlay の `CmsfContentProtection` を含む catalog を publish できること。
  - FairPlay の `pssh` が入力にある場合、その entry に `certURL` が載り、`pssh` が 0477 の作る Base64 の値のまま残ること。
  - FairPlay の `pssh` がない場合、`pssh` を持たない FairPlay の entry ができ、`certURL` が載ること。
  - `systemID` が CMSF-01 Table 4 の FairPlay の値であり、`certURL` の object が `url` だけを持つこと。
- track の `contentProtectionRefIDs` が FairPlay の entry の `refID` を参照し、0470 の `MsfCatalogDocument` の decode / encode で往復できること。
- Widevine などの FairPlay 以外の `pssh` だけの入力に `--drm-cert-url` を指定した場合、FairPlay 以外の entry には `certURL` が載らず、FairPlay の entry が別に作られて track から両方が参照されること。
- `--drm-cert-url` と `--drm-system` を同時に指定し、0484 の `--drm-system` と `pssh` の一致検査を通る入力を与えた場合、`--drm-system` の entry と FairPlay の entry が並ぶこと。
- FairPlay と Widevine の `pssh` に `--drm-cert-url` と `--drm-la-url` を指定した場合、Widevine の entry に `laURL`、FairPlay の entry に `certURL` が載ること。
- 入力が FairPlay の `pssh` だけで、`--drm-cert-url` と `--drm-la-url` を指定した場合は、適用先が無いため英語のエラーになること。FairPlay の entry に `laURL` を載せないこと。
- 入力に FairPlay の `pssh` があり `--drm-cert-url` がない場合は英語のエラーになり、`--drm-cert-url` の指定が案内されること。
- 入力に `pssh` が無く `--drm-cert-url` だけを指定した場合は FairPlay の entry ができ、`--drm-cert-url` も `--drm-system` も無い場合は 0484 の英語のエラーになること。
- 保護されていない track に `--drm-cert-url` を指定した場合は英語の警告が 1 回出て、`contentProtections` と `contentProtectionRefIDs` が作られないこと。
- `--drm-cert-url` を `--input-cmaf` 以外の入力 (`--input-cmaf-audio` 単独を含む) と併用した場合、および空文字列を指定した場合に英語のエラーになること。
- 生成した catalog の FairPlay の entry から `certURL` を落とした場合に、0470 の decode / encode が `InvalidCatalog` にすること。
- `e2e-tests/tests/roundtrip.rs` の `#[ignore]` 付き E2E テストが、`https://example.com/fairplay/cert` を使って FairPlay の `pssh` あり / なしの 2 ケースで通ること。
- `crates/moq-pub/README.md` と `docs/msf.md` に上記の方針が追記され、`docs/msf.md` に 0484 が書く「FairPlay を範囲外とする判断」が残っていないこと。
- `send_catalog` のログに `certURL` / `laURL` / `pssh` の実値が出ないこと。
- 上記を `crates/moq-pub` の単体テストと CLI のテストに追加し、含めて `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 範囲外

- CENC による暗号化・復号と、DRM のライセンス取得。暗号化済みの payload をそのまま配信する。
- 実際の FairPlay 証明書と鍵の取得・管理。E2E は `https://example.com/` 配下のプレースホルダ URL だけを使う。
- `--drm-la-url` を FairPlay の entry に載せること。0484 の ClearKey / Widevine の entry にだけ載せ、FairPlay の entry は `certURL` だけを持つ。
- `--drm-system` に `fairplay` を追加すること。FairPlay は `--drm-cert-url` で宣言する。
- cmaf packaging の publisher 経路での Content Protection (0471)。本 issue は `--input-cmaf` の LOCMAF だけを対象にする。
- per-fragment の `pssh`、`sgpd` / `sbgp`、`subs` (0477 の対象外)。
- 音声 (`Enca`) の FairPlay の signaling。0481 は音声経路で `cert_url` を `None` のままにする。`--input-cmaf-audio` 単独での `--drm-cert-url` はエラーにする。
- `certURL` の `type` (MIME type) の指定。CLI は URL だけを受け付ける。
- 複数の証明書ベース DRM システムに対する複数の `certURL`。本 issue は FairPlay の 1 つだけを扱う。

## 解決方法

moq-pub が FairPlay の Content Protection をカタログに載せられるようにした。

- `--drm-cert-url <URL>` を追加した。`--input-cmaf` が必須で、`--input-cmaf-audio` 単独や他の入力との併用、空文字列は英語のエラーにする。値はログとエラーメッセージに出さない
- 保護された映像 track で `--drm-cert-url` が指定されたとき、FairPlay の entry を 1 つ作る。入力の FairPlay の `pssh` があればその Base64 を残し、無ければ `pssh` を持たない entry にする。`certURL` は `{ "url": ... }` だけを持ち、FairPlay 以外の entry には載せない
- `refID` は既存の entry の次の index を払い出し、track の `contentProtectionRefIDs` が FairPlay の entry も参照する
- `--drm-la-url` の適用先の判定から FairPlay を除外し、適用先が無い場合は英語のエラーにする。`--drm-la-url` の割り当ては映像と音声の entry を連結した後に行い、FairPlay だけの映像 track と Widevine の音声 track の組でも適用先を決められるようにした
- `--drm-cert-url` は映像 track にだけ適用する。映像 track が保護されていなければ、音声 track が保護されていても警告して無視する
- `send_catalog` のログが URL と `pssh` の実値を出さないことをテストで固定した
- 実 fMP4 を使う単体テストと、`#[ignore]` 付きの E2E テスト (FairPlay の `pssh` あり / なし) を追加し、README と `docs/msf.md` を更新した
