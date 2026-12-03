# CMSF の Content Protection をカタログで扱う

- Created: 2026-11-23
- Completed: 2026-12-04
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: 2026-12-03

## 目的

CMSF-01 §4 は、CMAF の media に Common Encryption (CENC) を使う場合の signaling を定めている。カタログの root には `contentProtections` を置き、track には `contentProtectionRefIDs` を置く。

現行実装はどちらも未知フィールドとして捨てるので、次の 2 つが起きる。

- CMSF の保護付きカタログを往復できない。
- 購読側が保護 track を判別できない。0472 で moq-sub が cmaf を選べるようにすると、復号できない track を選んでしまう。

本 issue では、Content Protection の signaling を型として扱う。CENC の暗号化・復号そのものは範囲外とする。前提は 0467 (cmaf packaging) と 0475 (locmaf packaging、closed) である。CMSF 対応全体の方針は 0467 を参照すること。

対象 packaging は cmaf と locmaf である。LOCMAF-02 §5 は、DRM を cmaf と同じく CMSF の root の `contentProtections` と track の `contentProtectionRefIDs` で通知すると定めており、LOCMAF 固有のカタログフィールドを追加しない。そのため本 issue では、0467 が導入した SAP starting type の共通判定 (0475 で cmaf / locmaf に拡張済み) と同じく、cmaf / locmaf を 1 つの scope として扱う。

## 現状

- `src/msf.rs` の `MsfCatalog` / `MsfTrack` / `MsfCloneTrack` には、`contentProtections` / `contentProtectionRefIDs` に当たるフィールドがない。decode では未知フィールドとして無視され (MSF-02 §5 の MUST ignore)、encode では出力できない。
- `decode_delta` は、delta update に含まれる `version` / `isComplete` / `tracks` / `publishTracks` / `initDataList` を拒否する (MSF-02 §5.3)。`contentProtections` は一覧になく、無視される。
- `MsfTrack` の `Debug` は、`connection_uri` と `track_base_key` の値を伏せ、バイト長だけを表示する。

## CMSF-01 と MSF-02 のずれ

| 項目 | CMSF-01 | MSF-02 | 本実装の扱い |
| --- | --- | --- | --- |
| 暗号化の参照 | §4: `[MSF] Section 4.3` | MSF-02 では §4.4 (Content protection and encryption) | MSF-02 §4.4 を参照する |
| delta update と root field | §4.1.1: `contentProtections` は root (Location: R) | §5.3: delta update は他の Root Catalog fields を含めてはならない | `contentProtections` を root field として扱い、delta update に含まれていれば拒否する。変更は独立カタログでだけ行える |
| key 名 | §4.1.1.4.4 (Authorization URL) と §4.1.1.4.6 (Robustness) は JSON key 名を定めない (Authorization URL の object 内の `url` / `type` は定めている) | - | `drmSystem` 直下の外側 key 名が決まらないので、Authorization URL と Robustness は実装しない。未知 key として無視する |

key 名の出典は次のとおりである。

- §4.3 本文: `systemID` / `laURL` / `pssh`
- §4.1.1.4.2〜§4.1.1.4.4 本文: `url` / `type`
- §5.2 / §5.3 の例: `refID` / `defaultKID` / `scheme` / `drmSystem` / `certURL`

## 設計方針

- `MsfCatalog` に `content_protections: Vec<CmsfContentProtection>` を追加する。
  - CMSF の型には `Cmsf` の接頭辞を付ける (0469 と同じ規則)。
- `CmsfContentProtection` は次を持つ。
  - `ref_id` (`refID`、必須、カタログ内で一意)
  - `default_kids` (`defaultKID`、必須)。CMSF は要素数を定めていないが、1 要素以上を要求する。default_KID を 1 つも示さない entry は意味を持たないためである。
  - `scheme` (`cenc` / `cbcs`、必須)
  - `drm_system` (`drmSystem`、必須)
- `CmsfDrmSystem` は次を持つ。
  - `system_id` (`systemID`、必須)
  - `la_url` (`laURL`、`Option<CmsfDrmUrl>`)
  - `cert_url` (`certURL`、`Option<CmsfDrmUrl>`)
  - `pssh` (`Option<String>`、Base64 の PSSH box。CMSF §4.1.1.4.5 では Optional なので、§5.2 の FairPlay entry のように省略され得る)

  `laURL` / `certURL` の object は `CmsfDrmUrl { url: String, kind: Option<String> }` とする。`url` は必須、JSON key `type` は任意である。`type` は Rust の予約語なので、既存の `MsfInitData` と同じくフィールド名を `kind` にする。
- 値の検証は次のとおりにする。
  - UUID (`defaultKID` の各要素と `systemID`) は `8-4-4-4-12` の 16 進表記であることを検証する。大文字小文字は問わない (実装判断)。
  - `pssh` は Base64 として decode できることを検証する。
  - CMSF §4.1.1.4.3 は certURL を「REQUIRED for DRM systems that require a server certificate (e.g., FairPlay Streaming)」と定める。`systemID` が FairPlay (`94ce86fb-07ff-4f43-adb8-93d2fa968ca2`、Table 4) で `certURL` がなければ `InvalidCatalog` にする。
    - FairPlay かどうかの判定でも、UUID の検証と同じく大文字小文字を区別せずに比べる。大文字で書いた systemID でこの検査をすり抜けられないようにするためである。
    - それ以外の DRM がサーバー証明書を要するかは、カタログからは判定できない。CMSF も対象を「e.g.」で示すだけで列挙していないので、検証しない。
- 上記の entry 単位の検証 (必須フィールド、`defaultKID` の空、`scheme` の値域、UUID の書式、`pssh` の Base64、FairPlay の `certURL`) は、完全カタログの decode と encode の両方で行う。
  - 手組みの `MsfCatalog` の encode でも検査し、ライブラリが自分で decode できないカタログを出力しない。
  - delta update は `contentProtections` を持てないため、この検証の対象外である。
- `MsfTrack` に `content_protection_ref_ids: Option<Vec<String>>` (`contentProtectionRefIDs`) を追加する。
  - CMSF §4.1.2 は「When this field is present, the track content is encrypted」としている。そのため、key がない状態と空配列を区別する。
  - cmaf / locmaf の track の空配列は `InvalidCatalog` にする。空配列は「暗号化されているが、どの Content Protection entry も参照しない」状態になる。ライセンスを取得する手がかりがなく、`defaultKID` の空配列と同じく意味を持たないためである。
  - 各要素は root の `refID` に解決できなければならない。解決できない catalog は `InvalidCatalog` にする。
  - 解決と空配列の検証は、initRef と同じく、完全カタログの decode / encode と delta 適用後に行う。対象は `tracks` と `publishTracks` の両方である。clone / update の断片では、packaging が cmaf / locmaf と明示されている場合だけ断片の時点で空配列を検証する。
- `contentProtectionRefIDs` は、cmaf / locmaf 以外の track では解釈しない。0467 の SAP starting type の規則 (0475 で cmaf / locmaf に拡張済み) と同じ共通の判定関数を使う。
  - 判定の順序: packaging による判定を先に行う。cmaf / locmaf 以外の track では、型・空配列・解決のいずれも検証せずに捨てる (decode)。
  - 読み取りの位置: `CommonTrackFields` に `content_protection_ref_ids` を追加し、既存の `maxGrpSapStartingType` / `maxObjSapStartingType` と同じく `cmsf_scope` で読む。`decode_common_track_fields` は既に `cmsf_scope` を受け取るので、`CmsfFieldScope::PackagingUnknown` (clone / update で packaging を省略した断片) では値を保持する。
  - decode では捨てる。encode では拒否する。
  - clone / update の `MsfCloneTrack` には `content_protection_ref_ids: Option<Vec<String>>` を追加し、`None` を親からの継承とする。packaging が明示されていて cmaf / locmaf 以外のときだけ、捨てる / 拒否する。
  - 継承の解決後に cmaf / locmaf でなければ落とす。
- clone / update の断片での空配列も、packaging が cmaf / locmaf と明示されている場合は `InvalidCatalog` にする。decode / encode の時点で拒否する。
  - packaging を省略した断片では値を保持し、継承を解決した後に判定する。0467 の SAP starting type と同じ扱いである。解決後の track が cmaf / locmaf なら空配列を `InvalidCatalog` にし、cmaf / locmaf 以外なら捨てる。
  - 空配列は「保護を外す」上書きとしては受け付けない。保護の有無を変えたいときは、`contentProtectionRefIDs` を持たない track を add する。
  - packaging が cmaf / locmaf 以外と明示されている場合は、上の順序のとおり検証せずに捨てる。
- CMSF §4.1.1 は「Content protection information MUST NOT be duplicated at the track level」と定めている。
  - cmaf / locmaf の track object に `contentProtections` key があれば、`InvalidCatalog` にする。この key は本実装が理解する root field なので、MSF-02 §5 の MUST ignore とは衝突しない。
  - 対象は次のとおりである。
    - `tracks` / `publishTracks`
    - delta の add
    - delta の clone / update
  - delta の clone / update は、packaging が cmaf / locmaf と明示された断片と、packaging を省略した断片を、断片の時点で拒否する。track-level の `contentProtections` は CMSF が root 以外で禁止している key であり、断片を decode した時点で継承後の packaging を知る手段がないためである。
    - packaging を省略した断片に限り、MSF-02 §5 の MUST ignore とは意図的にずれる。省略した断片が最終的に cmaf / locmaf 以外になる場合、仕様上は未知フィールドとして捨てられる余地がある。
    - それでも省略した断片を断片の時点で拒否するのは、key の存在を保持して継承解決後まで判定するには公開型 `MsfCloneTrack` にフィールドを追加する必要があり、その API 追加に見合う用途がないためである。publisher は track ではなく root に `contentProtections` を置くべきである。
  - packaging が cmaf / locmaf 以外と明示された track object では、CMSF のフィールドを解釈しない規則に従い、未知フィールドとして無視する。
- `decode_delta` の root field 拒否一覧に `contentProtections` を加える。
- `Debug` では、`laURL` / `certURL` の `url` と `pssh` の値を伏せ、バイト長だけを表示する。URL は token を含み得るためで、既存の `connection_uri` / `track_base_key` と同じ扱いである。
  - 伏せる処理は、値を持つ型自身の手書きの `Debug` に置く。既存の `MsfAuthInfo` と同じ流儀である。
    - `CmsfDrmUrl` の `Debug` は `url` を伏せる。
    - `CmsfDrmSystem` の `Debug` は `pssh` を伏せる。
  - `CmsfDrmUrl` を単独で `Debug` 出力しても値が漏れないようにするため、`derive(Debug)` は使わない。
- 次は検証しない。
  - ClearKey (§4.3) の laURL: SHOULD である。サーバーが EME ClearKey を実装しているかどうかも、カタログからは判定できない。
  - ClearKey (§4.3) の version 1 の PSSH: PSSH box の version を読むには ISO BMFF の解析が要る。
  - 保護 track の init data に sinf / schm / schi / tenc を含める MUST (§4.2): ISO BMFF の解析が要る。
- CENC による暗号化・復号と、DRM のライセンス取得は範囲外とする。
- `docs/msf.md` の CMSF の節に、次を追記する。
  - Content Protection の扱い
  - 上記の「ずれ」の判断。具体的には、delta update で `contentProtections` を拒否すること、Authorization URL と Robustness を実装しないこと
  - 範囲外の項目

## 完了条件

- `contentProtections` と `contentProtectionRefIDs` を含む完全カタログが、decode / encode で往復一致すること。
  - CMSF-01 §5.2 / §5.3 の例も同様であること。ただし例は version を `"draft-02"` にし、`...` で省略された `data` / `pssh` を有効な Base64 に置き換えたものとする。
- 次の不正が `InvalidCatalog` になること。
  - `refID` の重複
  - 必須フィールドの欠如
  - `defaultKID` が空
  - `scheme` が `cenc` / `cbcs` 以外
  - UUID の書式違反
  - `pssh` が Base64 でない
  - `systemID` が FairPlay で `certURL` がない (大文字の systemID を含む)
  - `contentProtectionRefIDs` が空配列 (cmaf / locmaf の `tracks` / `publishTracks` / delta の add、packaging が cmaf / locmaf と明示された clone / update、および継承解決後に cmaf / locmaf になる clone / update)
  - `contentProtectionRefIDs` が解決できない
  - cmaf / locmaf の track object の `contentProtections` (`tracks` / `publishTracks` / delta の add と、packaging が cmaf / locmaf と明示された clone / update)
  - packaging を省略した delta の clone / update の `contentProtections`
- 上記の entry 単位の不正 (`refID` の重複から FairPlay の `certURL` まで) が、decode と完全カタログの encode の両方で `InvalidCatalog` になること。
- `contentProtections` を含む delta update が拒否されること。delta で追加した cmaf / locmaf の track の `contentProtectionRefIDs` が、既存カタログに対して解決されること。
- packaging が cmaf / locmaf 以外と明示された track object の `contentProtections` が無視されること。
- packaging が cmaf / locmaf 以外の track の `contentProtectionRefIDs` について、次のとおりになること。clone / update では、packaging を cmaf / locmaf 以外と明示した断片だけが対象である。packaging を省略した断片は値を保持し、継承の解決後に判定する。
  - decode では捨てられること。空配列、配列でない値、文字列でない要素も、検証せずに捨てられること
  - encode では拒否されること
  - clone / update の継承規則が 0467 の SAP starting type の規則 (0475 で cmaf / locmaf に拡張済み) と同じであること
- `Debug` 出力に、`laURL` / `certURL` の `url` と `pssh` の値が出ないこと。`CmsfDrmUrl` を単独で `Debug` 出力した場合も同様であること。
- 上記を `tests/test_msf` で固定し、`pbt/tests/prop_msf.rs` の生成器に `contentProtections` と `contentProtectionRefIDs` を加え、参照解決を満たす組み合わせを生成すること。
- `docs/msf.md` の CMSF の節に、Content Protection の扱い、delta update で root の `contentProtections` を拒否する判断、clone / update 断片の track-level `contentProtections` の扱い (cmaf / locmaf と明示した断片と packaging を省略した断片は拒否し、それ以外は無視する)、Authorization URL と Robustness を実装しない判断、範囲外の項目を追記すること。
  - 既存の SAP starting type と Content Protection の scope に関する cmaf 限定の記述は cmaf / locmaf に揃えること。initRef の inline 必須など cmaf 固有の規則は locmaf に広げないこと。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo fmt --all -- --check` が通ること。

## 解決方法

CMSF-01 §4 の Content Protection を `src/msf.rs` の型として実装した。

- `CmsfContentProtection` / `CmsfDrmSystem` / `CmsfDrmUrl` / `CmsfScheme` を追加し、`MsfCatalog::content_protections` と `MsfTrack` / `MsfCloneTrack` の `content_protection_ref_ids` を持たせた
- `refID` の一意性、必須フィールド、`defaultKID` の非空、`scheme` の値域 (`cenc` / `cbcs`)、UUID の `8-4-4-4-12` 表記、`pssh` の Base64、FairPlay の `certURL` 必須を decode と完全カタログの encode の両方で検証する。追加で空の `refID` と空の `drmSystem.url` も拒否する (実装判断)
- `contentProtectionRefIDs` は cmaf / locmaf の track でだけ解釈する。空配列と解決できない参照は完全カタログの decode / encode と delta 適用後 (tracks / publishTracks) に拒否する。cmaf / locmaf 以外の track では decode で捨て、encode で拒否する。clone / update の断片は packaging を省略した場合に継承の解決後まで判断を保留する
- track-level の `contentProtections` と delta update の root の `contentProtections` を拒否する
- `CmsfDrmUrl` と `CmsfDrmSystem` の `Debug` を手書きし、`url` と `pssh` の値を伏せてバイト長だけを表示する
- `tests/test_msf/content_protection.rs` を新設し、CMSF-01 §5.2 / §5.3 の例の往復を含む 44 件で固定した。`pbt/tests/prop_msf.rs` の生成器に `contentProtections` と `contentProtectionRefIDs` を追加し、参照解決を満たす組み合わせを生成する
- `docs/msf.md` の CMSF の節に Content Protection の扱い、delta update で root の `contentProtections` を拒否する判断、clone / update 断片の扱い、Authorization URL / Robustness を実装しない判断、範囲外を追記した。SAP starting type と Content Protection の cmaf 限定の記述を cmaf / locmaf に揃え、initRef の `inline` 必須は cmaf に限定した
