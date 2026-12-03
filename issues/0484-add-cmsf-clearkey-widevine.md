# moq-pub の LOCMAF で ClearKey と Widevine の Content Protection を扱う

- Created: 2026-12-03
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

0477 は、入力 CMAF の `pssh` から `CmsfContentProtection` を組み立てて LOCMAF のカタログに載せる。ただし `la_url` / `cert_url` を `None` に固定し、`pssh` を持たない保護 track を英語のエラーにする。

CMSF-01 §4.3 は ClearKey について、`systemID` を `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` に MUST で固定し、`laURL` を SHOULD で持ち、`pssh` を version 1 / Common System ID / KID リストで SHOULD で持つと定めている。§4.1.1.4.5 は PSSH を必要とする DRM システム (例: Widevine, PlayReady) で `pssh` を SHOULD とする。

そのため、0477 の経路のままでは次の 2 つが起きる。

- ClearKey の `laURL` をカタログに出せない。
- `pssh` を省略した ClearKey の track を配信できない。ClearKey は `pssh` を省略できるため、0477 の「`pssh` が無ければエラー」は ClearKey には厳しすぎる。

本 issue では、publisher 側で ClearKey と Widevine の DRM システムを扱えるようにする。FairPlay は 0485 で扱う。対象は 0477 が作る保護された映像 track (`Encv`) であり、音声 (`Enca`) の保護 track は 0481 が同じヘルパーを使う。

### 前提と関連 issue

| issue | 内容 | 本 issue での扱い |
| --- | --- | --- |
| 0470 | CMSF の Content Protection をカタログで扱う | 前提。`CmsfContentProtection` / `CmsfDrmSystem` / `CmsfDrmUrl` を使う |
| 0476 | moq-pub の LOCMAF 配信 | 前提。`--input-cmaf` の入力走査と `LocmafTrackDefaults` を使う |
| 0477 | moq-pub の LOCMAF + CENC 配信 | 前提。`--input-cmaf` の保護 track と `pssh` の経路を使う |
| 0478 / 0479 | moq-sub の LOCMAF 購読 / CENC 録画 | E2E の購読側。保護 track の購読と録画は 0479 を使う |
| 0480 / 0481 | moq-pub の音声 LOCMAF / 音声 CENC | 0481 の音声保護 track が本 issue のヘルパーを使う。0480 は平文の音声である |
| 0485 | FairPlay | 本 issue では FairPlay を英語のエラーのままにする |

実装順は 0470 → 0476 → 0477 → (0480 と 0484 は相互に独立) → 0481 とする。0481 が音声経路に同じオプションと組み立て関数を配線する。E2E は 0478 / 0479 の完了後に実施する。

## 現状

- 0470 は未実装であり、`src/msf.rs` に `CmsfContentProtection` / `CmsfDrmSystem` / `CmsfDrmUrl` はまだない。0470 の完了後、`CmsfDrmSystem` は `la_url: Option<CmsfDrmUrl>` を持ち、`CmsfDrmUrl` は `url` と任意の `kind` を持つ。
- 0477 は未実装である。0477 は入力 CMAF の `pssh` から `CmsfContentProtection` を作り、`la_url` / `cert_url` を `None` にし、`pssh` が無い保護 track と FairPlay の `pssh` を英語のエラーにする。
- `src/msf/catalog_builder.rs` の `build_catalog` は `contentProtections` をまだ持たない。0477 が `build_catalog` / `build_catalog_json` に `content_protections: &[CmsfContentProtection]` を渡す設計にする。
- `crates/moq-pub/src/cli.rs` の `Config` に DRM の設定はない。`crates/moq-pub/src/pipeline.rs` の `CatalogContext` にも `content_protections` はまだない。`content_protections` は 0477 が追加し、DRM の設定は本 issue が追加する。
- `shiguredo_mp4` 2026.6.0-canary.3 の `boxes::PsshBox` は `version` (0 / 1) / `system_id` / `kids` / `data` を持ち、`Encode` / `Decode` できる。`PsshBox::encode` は version 0 では `kids` が空であることを要求し、version 1 では KID 数と各 KID を書く。
- `crates/moq-pub/src/pipeline.rs` の `CatalogContext` は起動時と GOAWAY 移行後の両方でカタログを再構築するため、DRM の値も `Config` から `CatalogContext` へ渡して保持する必要がある。
- 0480 が `--input-cmaf-audio` を追加し、0481 がその経路で保護された音声 track (`Enca`) を扱う。本 issue の DRM 組み立てはトラック種別に依存させ、0481 からも同じ関数を呼べるようにする。

## 設計方針

### CLI オプション

次の 2 オプションを追加する。

- `--drm-system <SYSTEM>`: `clearkey` / `widevine`。入力の DRM システムを明示する。
- `--drm-la-url <URL>`: カタログの `drmSystem.laURL` に載せるライセンスサーバーの URL。JSON は `{ "url": ... }` であり、0470 の `CmsfDrmUrl` の `kind` は `None` にする。

本 issue では `--input-cmaf` の経路に配線する。0480 が追加する `--input-cmaf-audio` は同じヘルパーを呼び、DRM オプションの配線は 0481 側で行う。

`Config` に `drm_system: Option<DrmSystem>` と `drm_la_url: Option<String>` を足す。本 issue の配線では、`--input-cmaf` 以外の入力で指定した場合、空の `--drm-la-url`、未知の `--drm-system` は英語のエラーにする。

`--drm-system` を追加する理由は、`pssh` が無い入力では `systemID` を入力から得られないためである。ClearKey は `pssh` を省略できるが、Widevine の `pssh` 無し入力を ClearKey と誤って通知してはならない。`--drm-system clearkey` を明示したときだけ `pssh` 無しを ClearKey として扱う。

`--drm-la-url` の値はカタログとして全購読者に配信される。認証トークンなどを含む URL を指定しないことを README に書く。値はログとエラーメッセージに出さない。

### DRM システムの決定

- 入力に `pssh` がある場合、各 `PsshBox::system_id` から DRM システムを決める。`--drm-system` がある場合は、そのシステムの `pssh` が 1 つ以上あることを要求し、無ければ英語のエラーにする。`pssh` が 1 つも無い入力は次の項目で扱う。
- 入力に `pssh` が無く、保護された track (`tenc` が `Some`) の場合、`--drm-system clearkey` のときだけ ClearKey として扱い、`tenc.default_kid` から `pssh` を組み立てる。`--drm-system widevine` または未指定なら英語のエラーにする。
- `systemID` が FairPlay (`94ce86fb-07ff-4f43-adb8-93d2fa968ca2`) の `pssh` は、0477 と同じく英語のエラーにする。0485 で扱う。
- `--drm-la-url` は、ClearKey または Widevine の entry にだけ載せる。それ以外のシステムに指定した場合と、複数の DRM システムがあり `--drm-system` も無い場合は、1 つの URL を複数のシステムに割り当てないため英語のエラーにする。
- `pssh` は moov 内に置かれたものだけを扱う。トップレベルの `pssh` は 0476 / 0477 の入力走査の対象外であり、本 issue も扱わない。

### 保護されていない track

- `tenc` が `None` の track は保護されていない。`--drm-system` / `--drm-la-url` が指定されていても、英語の警告を 1 回出して無視し、`contentProtections` も `contentProtectionRefIDs` も作らない。CMSF-01 §4.1.2 により、暗号化されていない track に `contentProtectionRefIDs` を載せてはならないためである。0485 の `--drm-cert-url` と同じ扱いにする。
- 保護されていない track が入力に `pssh` を持つ場合も、その `pssh` は無視する。0477 の平文経路を変えない。

### ClearKey

- `systemID` は CMSF §4.3 の MUST に従い `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` に固定する。カタログの表記は 0470 の UUID 形式にする。
- 入力に ClearKey の `pssh` がある場合、0477 の経路で `PsshBox` を再エンコードし、Base64 にする。version や KID リストは書き換えない。§4.3 の version 1 / KID リストは SHOULD であり、満たさない入力もそのまま通す。
- 入力に `pssh` が無く `--drm-system clearkey` の場合は、`PsshBox { version: 1, system_id: <ClearKey の systemID>, kids: vec![tenc.default_kid], data: Vec::new() }` を組み立て、`Encode` で box のバイト列にして Base64 にする。`data` は空にする (§4.3 は system ID と KID リストだけを求める)。
- `laURL` は `--drm-la-url` があるときだけ `Some(CmsfDrmUrl { url, kind: None })` にする。§4.3 の SHOULD は強制せず、未指定なら `None` にする。
- `defaultKID` / `scheme` / `refID` は 0477 の値 (それぞれ `tenc.default_kid` の UUID 表記、`schm.scheme_type`、`cp-{index}`) をそのまま使う。

### Widevine

- Widevine は入力の `pssh` を必須とし、0477 の経路でそのまま使う。`systemID` は `--drm-system widevine` で通知できるが、`pssh` がライセンス取得に必要な DRM 固有の初期化データを含み (CMSF §4.1.1.4.5)、`tenc` から合成できないため、`pssh` が無い場合は英語のエラーにする。`systemID` は `edef8ba9-79d6-4ace-a3c8-27dcd51d21ed` (Table 4) である。
- `--drm-la-url` を指定でき、`laURL` に載せる。`laURL` は CMSF §4.1.1.4.2 で Optional であり、未指定なら `None` にする。
- `tenc` / `schm` / `defaultKID` / `scheme` の扱いは 0477 のまま変えない。

### カタログの組み立て

- 0477 が追加する `CatalogContext::content_protections` の組み立てを、新しいモジュール (`crates/moq-pub/src/drm.rs`) の関数に集約する。入力は `LocmafTrackDefaults` の `tenc`、init segment の `pssh_boxes`、`--drm-system`、`--drm-la-url`、`ref_id_prefix` とする。
- 映像 / 音声のトラック種別に依存しない関数にし、0481 の音声経路からも呼べるようにする。
- `refID` は `ref_id_prefix` を使って払い出す。映像は `cp-`、0481 の音声は `cp-audio-` を渡す。映像と音声で `refID` が衝突しないようにするためである。
- 各 `PsshBox` を 1 つの `CmsfContentProtection` にする 0477 の規則 (同じ system ID は 1 つにまとめる) を維持する。合成した ClearKey の entry も同じ規則で `refID` を払い出す。
- `src/msf/catalog_builder.rs` の `build_catalog` / `build_catalog_json` は 0477 の signature のままで、DRM システムごとの分岐を持たない。publisher 側で entry を完成させてから渡す。
- `--input-cmaf` を開いた時点で `LocmafTrackDefaults` と `pssh_boxes` が得られるため、その時点で entry を組み立て、`CatalogContext` に保持する。GOAWAY 移行後のカタログ再構築でも同じ値を使う。
- `pssh` の Base64 化に `base64ct` を使うため、`crates/moq-pub/Cargo.toml` に `base64ct` を追加する。

## テスト

- CLI のテストで、`--drm-system clearkey` / `widevine` の解釈、未知の値、空の `--drm-la-url`、`--input-cmaf` 以外での指定が英語のエラーになることを固定する。`--input-cmaf` との併用で `Config` に値が載ることも固定する。
- DRM entry の組み立ての単体テストを `crates/moq-pub` に追加する。KID はテストコード内で `[u8; 16]` を生成し、実在の KID をリテラルで書かない。
  - ClearKey の `pssh` あり: 入力の `PsshBox` を再エンコードした Base64 が使われること。
  - ClearKey の `pssh` なし: 生成した Base64 を `PsshBox::decode` で戻し、version 1 / ClearKey の systemID / KID リスト = `tenc.default_kid` / `data` が空であることを確かめる。
  - Widevine の `pssh` あり: 入力の `PsshBox` を使うこと。`laURL` が `CmsfDrmUrl { url, kind: None }` になること。
  - `--drm-la-url` の未指定で `laURL` が `None` になること。
  - 次の英語のエラー: `pssh` なしで `--drm-system` 未指定 / `widevine`、ClearKey の `pssh` だけがある入力で `--drm-system widevine`、Widevine の `pssh` だけがある入力で `--drm-system clearkey`、FairPlay、複数システムで `--drm-system` なしの `--drm-la-url`、ClearKey / Widevine 以外への `--drm-la-url`。
  - ClearKey と Widevine の両方の `pssh` を持つ入力に `--drm-system widevine` を指定した場合、両方の entry が残り、`laURL` は Widevine の entry にだけ載ること。
  - 保護されていない track に `--drm-system` / `--drm-la-url` を指定した場合、英語の警告が 1 回出て無視され、entry も `contentProtectionRefIDs` も作られないこと。
- カタログの JSON を `MsfCatalogDocument::decode` で戻し、`contentProtections` の `systemID` / `defaultKID` / `scheme` / `laURL` / `pssh` と、track の `contentProtectionRefIDs` を確かめる。`laURL` の JSON に `url` だけが入り、`type` が入らないことも確かめる。
- E2E テストを `e2e-tests/tests/roundtrip.rs` に `#[ignore]` 付きで追加する。実際の保護 CMAF は `shiguredo_mp4` の `Fmp4SegmentMuxer` で組み立て、モックは使わない。
  - ClearKey の `pssh` あり + `--drm-la-url`
  - ClearKey の `pssh` なし + `--drm-system clearkey` + `--drm-la-url`
  - Widevine の `pssh` あり + `--drm-la-url`
  - 0477 の `--input-cmaf` 経路で配信し、0478 / 0479 の moq-sub (保護 track の購読と録画は 0479) で購読・`--mp4` 録画する。
  - catalog track を購読して `MsfCatalogDocument::decode` するヘルパーを e2e-tests に追加し、`contentProtections` を確かめる。`tokio-moq` を dev-dependency に加える。
  - 録画した MP4 を `Fmp4FileDemuxer` で読み、`Encv` の `sinf` の `schm` と `schi.tenc` が入力と一致することを確かめる。`shiguredo_mp4` を dev-dependency に加える。
  - `pssh` の Base64 を戻すために `base64ct` を dev-dependency に加える。
  - KID は E2E でもテストコード内で生成し、実在の KID をリテラルで書かない。

## 完了条件

- ClearKey の入力で、`systemID` が `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` の `contentProtections` entry がカタログに出ること。
- ClearKey の入力に `pssh` があるとき、その `PsshBox` を Base64 にした値が `pssh` に出ること。
- ClearKey の入力に `pssh` が無く `--drm-system clearkey` のとき、version 1 で `systemID` が ClearKey、KID リストが `tenc.default_kid` の `pssh` が生成され、Base64 で出ること。
- ClearKey の入力に `pssh` が無く `--drm-system` が無い、または `widevine` のとき、英語のエラーになること。
- ClearKey の `pssh` だけがある入力で `--drm-system widevine`、Widevine の `pssh` だけがある入力で `--drm-system clearkey` が英語のエラーになること。両方の `pssh` を持つ入力では、選択したシステムの entry にだけ `laURL` が載り、他のシステムの entry も残ること。
- Widevine の入力で、入力の `pssh` をそのまま使った `contentProtections` entry がカタログに出ること。
- `pssh` は moov 内に置かれたものを扱い、トップレベルの `pssh` は対象外であること。
- `--drm-la-url` を指定したとき、対象の entry の `laURL` が `{ "url": <指定値> }` になり、`defaultKID` / `scheme` / `systemID` が 0477 の値と一致すること。
- `contentProtectionRefIDs` が、合成した ClearKey の entry も含めて全 entry の `refID` を参照すること。
- FairPlay の `pssh` が引き続き英語のエラーになること。
- 設計方針に挙げた `--drm-system` / `--drm-la-url` の不正 (空の URL、`--input-cmaf` 以外での指定、複数システムで `--drm-system` を指定しない `--drm-la-url`、ClearKey / Widevine 以外への `--drm-la-url`) が英語のエラーになること。
- 0477 の平文 track と、DRM オプションを指定しない保護 track の挙動が変わらないこと。
- 保護されていない track に `--drm-system` / `--drm-la-url` を指定した場合、英語の警告が 1 回出て無視され、`contentProtections` も `contentProtectionRefIDs` も作られないこと。
- E2E の 3 ケースで、カタログの `contentProtections` と録画 MP4 の `tenc` が入力と一致すること。ただし `pssh` なし ClearKey は、カタログの `pssh` が `tenc.default_kid` から合成した値であることを確かめる。
- `crates/moq-pub/README.md` に `--drm-system` / `--drm-la-url` と `--input-cmaf` の DRM の制約を追記し、`docs/msf.md` の CMSF の節に publisher 側の ClearKey / Widevine の扱いと FairPlay を範囲外とする判断を追記すること。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 範囲外

- FairPlay。0485 で扱う。
- CENC の暗号化 / 復号と DRM ライセンスの取得。
- 音声 (`Enca`) の保護 track の E2E。0481 が同じヘルパーを使い、E2E は 0481 側で追加する。
- per-fragment `pssh`、`sgpd` / `sbgp` による KID 変更、`subs`。LOCMAF-02 §13.2 のとおり対象外であり、0477 が拒否する。
- ClearKey の入力 `pssh` が version 0 のときの version 1 への書き換え。§4.3 は SHOULD であり、入力をそのまま使う。
- 複数の DRM システムに別々の `laURL` を割り当てること。`--drm-system` で選んだ 1 つのシステムにだけ `--drm-la-url` を載せる。
- PlayReady など ClearKey / Widevine 以外の DRM の `laURL`。0477 の `pssh` 経路だけを使う。
- 映像と音声で異なる DRM システムを同時に配信する構成。本 issue の `--drm-system` / `--drm-la-url` は publisher 全体で 1 つだけ持つ。

## 解決方法

moq-pub の LOCMAF 配信で ClearKey と Widevine の Content Protection を扱えるようにした。

- `--drm-system <clearkey|widevine>` と `--drm-la-url <URL>` を追加した。未知のシステム、空の URL、`--input-cmaf` 以外での指定は英語のエラーにし、URL の値はログとエラーメッセージに出さない
- `crates/moq-pub/src/drm.rs` を追加し、`tenc` / `pssh_boxes` / DRM オプション / `refID` の prefix から `CmsfContentProtection` の列を組み立てるトラック種別に依存しない関数に集約した。映像は `cp-`、音声は `cp-audio-` の prefix を使う
- ClearKey は system ID を CMSF §4.3 の値に固定し、`pssh` が無い入力でも `--drm-system clearkey` のときは `tenc.default_kid` から version 1 の PSSH box を合成する。Widevine は `pssh` を必須とし、`--drm-la-url` を `laURL` に載せる。FairPlay は引き続き英語のエラーにする
- 保護されていない track では DRM オプションを無視し、entry も `contentProtectionRefIDs` も作らない。警告は映像と音声の両方を見た後に 1 回だけ出す
- `CatalogContext` に配線し、GOAWAY 移行後のカタログ再構築でも同じ値を使う。カタログ本文をログに出さないよう変更した
- 単体テスト・CLI テスト・カタログ JSON の往復・`#[ignore]` 付きの E2E テスト (ClearKey の pssh あり / なし、Widevine) を追加した
