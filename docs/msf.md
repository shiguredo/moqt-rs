# MOQT Streaming Format (MSF)

[draft-ietf-moq-msf-02](https://datatracker.ietf.org/doc/html/draft-ietf-moq-msf-02) の実装状況です。

## Catalog

- Catalog (`MsfCatalog`)
  - version / generatedAt / isComplete / contentProtections / tracks / publishTracks / initDataList
  - `removed_tracks`：削除済みトラックの履歴 (JSON には出力しない内部状態。delta update の適用時に isLive の false→true 検査へ使う。削除のたびに最新値で上書きする。キーは解決できる場合は解決済みの `(TrackNamespace, Track Name のバイト列)`、基準 namespace が不明な場合は `None` を含む `(Option<TrackNamespace>, Track Name のバイト列)`)
- Delta Update (`MsfDeltaUpdate`)
  - deltaUpdate (operation object の配列：`op` = "add" / "remove" / "clone" / "update") / generatedAt (必須)。delta update は他の Root Catalog フィールド (`version` / `isComplete` / `contentProtections` / `tracks` / `publishTracks` / `initDataList`) を持たず、未知フィールドは無視する
  - Full / Delta の判別は `MsfCatalogDocument` が行う
  - Catalog の encode / decode は `MsfCompression` を引数に取る。`Gzip` のときだけ gzip 圧縮 / 展開し、`None` では magic byte があっても自動展開しない (§5.5 / §12.1.1)
  - `msf::receiver::MsfCatalogObject::decode_with_compression` は、購読の Track Property から解決した `MsfCompression` を catalog Object のデコードへ渡す
  - `msf::receiver::MsfCatalogObject::decode_with_object_properties` は、Track Property と Object Property の併用を §12.1 の MUST NOT として拒否する (`MalformedTrack`)
- Delta 適用 (`MsfCatalog::apply_delta`)
  - clone の継承解決 (`MsfCloneTrack::into_track`) と add / remove / clone / update の順次適用
  - 途中で失敗した場合は適用済みの変更を逆順に巻き戻し、呼び出し前のカタログ (tracks / removedTracks / generatedAt) を保つ
  - update は `name` = `parentName` を必須とし、`parentNamespace` 省略時は catalog namespace を使う。名前 / namespace の変更と isLive の false→true を拒否し、マージ後の track を通常の MUST で検証する (§5.1.6)。§5.6.4 の name 省略例は非規範として扱う
  - clone 以外の track は、namespace を省略すると catalog track の MOQT Track Namespace を継承する。clone は clone 固有の規則 (§5.1.6) により、namespace を明示すればそれを使い、省略すれば親トラックの namespace を継承する。clone の parentNamespace を省略した場合は catalog namespace を親の namespace と仮定する (§5.2.35)。名前の比較はカタログの `/` 区切り文字列ではなく、§11.2 の写像後のバイト値で行う
  - add するトラックは適用時点で §5.2 各フィールドの MUST を検証し、add 操作内の全トラックを検証してから追加する
  - 適用後の Full Track Name の一意性と、宣言された targetLatency / buffers のグループ内一致を再検証する (省略は player の裁量のため比較対象外、isLive=false は無視)
  - 削除済みの同じ Full Track Name の再追加は属性変更を許可し、isLive の false から true への変更だけを拒否する (§5.2.7)。v02 は v01 の属性不変 MUST を削除した
- カタログトラック名 (`MSF_CATALOG_TRACK_NAME` = "catalog")
- Track (`MsfTrack`)：Codec / Video / Audio は draft 上の論理的な分類で、実体は単一の `MsfTrack` のフィールド
  - 共通：name / namespace / packaging / packagingMetadata / eventType / role / isLive / label / lang / targetLatency / buffers / trackDuration / renderGroup / altGroup / initRef / depends / parentName / template / maxGopDuration / maxGroupDuration
  - `packagingMetadata` は `;` 区切りの `key=value`。key / value の whitespace、`=`、`;`、空要素、空の key / value を拒否する (§5.2.5)。`packaging_metadata_value(key)` で最初の出現を取得する
  - `streamMapping` は `group` / `object` を表し、`MsfTrack::stream_mapping()` で解釈する (§4.1.1)。キーがない場合は `group`。moq-pub は `--stream-mapping` で選択し、カタログの `packagingMetadata` に明示する。
    object モードは 1 Object を 1 Subgroup に載せ、subscriber は Group 内の複数 Subgroup の到着順の入れ替わりを `video_object_reorder` で回復して同じ復号器へ流す。
    キーフレームと連続する delta は待たず、欠けは最初に保留した Object の受信から 20 ms (32 個 / 4 MiB) までだけ待ち、間に合わなければ次のキーフレームから再開する。
    映像の FETCH 応答もライブと同じ復号器で復号し、FETCH で渡した位置からライブを続ける
  - `keyframeSpacing` は keyframe 間隔 (フレーム数) を保持する (§5.2.46)。multi-variant switching の publisher 検証 API は `msf::variant::validate_multi_variant_packaging` にあり、全 variant の keyframeSpacing、共有開始 Group ID、Group ID の +1、Group 先頭のキーフレームと 1 Group 1 キーフレームを検証する。Object 境界の time-alignment は複数 variant encoder が未実装のため対象外である
  - `accessibleWindowTime` は DVR ウィンドウを wallclock ms で表す (§5.2.45)。同じ altGroup の track は、すべて値を持たないか、すべて同じ値を持つこと。isLive による例外はない。timeline の trim と subscriber の取得制約は timeline 経路の実装に依存するため未実装である
  - `depends` は track name (JSON String) または renderGroup (JSON Number) の配列 (§5.2.15)。String は依存元以外の track にちょうど 1 つ、Number はカタログ内の renderGroup に一致しなければならず、未解決、同名複数、自己参照を拒否する。公開型は `MsfDependency` で、`Vec<String>` からの破壊的変更である
  - `name` は空文字列と NUL を拒否する (§5.2.3 / §11.2.1)。`depends` の String 要素、`parentName`、`parentNamespace` も同じ写像規則で検証する
  - `namespace` は draft-ietf-moq-msf-02 §5.2.2 の `/` 区切り文字列。各 field は UTF-8 で、空文字列、空 field、NUL、32 fields 超、4096 バイト超、先頭や末尾や連続する `/` を拒否する
  - namespace と name の合計 (Full Track Name) は 4,096 バイト以下でなければならない (draft-ietf-moq-transport-23 §8.7)。namespace が省略され継承先が不明な場合は name 単体だけを検証する
  - Codec：codec / mimeType
  - Video：width / height / displayWidth / displayHeight / framerate / timescale / bitrate / avgBitrate / temporalId / spatialId
  - Audio：samplerate / channelConfig
  - 保護 / アクセシビリティ：connectionURI / encryptionScheme / cipherSuite / keyId / trackBaseKey / authInfo / accessibility
    - `connectionURI` は `msf::uri::validate_moqt_endpoint_uri` で MOQT endpoint URI として検証する
      (§5.2.37 / MOQT §6.1)。指定 URI への新規接続は transport / example 層の責務である
- 名前の変換 API
  - `parse_catalog_namespace`：`/` 区切りのカタログ namespace を `TrackNamespace` に写像する
  - `serialize_catalog_namespace`：`TrackNamespace` を `/` 区切りのカタログ namespace に写像する (UTF-8 でない field、NUL、`/` を含む field は表現できない)
  - `catalog_track_name_bytes`：カタログの track name を MOQT のバイト列に写像する
  - `MsfCatalog::validate_track_names`：基準 namespace を渡して Full Track Name の一意性と 4,096 バイト制限を検証する
  - `MsfCatalogTracker::observe`：独立した Full catalog を順に観測し、`isComplete` の削除
    (§5.1.3) と `isLive` の False → True (§5.2.8) を拒否する
- 関連型
  - clone 用 `MsfCloneTrack` (parentNamespace / packagingMetadata の継承に対応)
  - media timeline は depends 必須で、renderGroup 内の全 track が対象なら renderGroup を参照し個別名を併記しない (§7.2)
  - event timeline の depends は index が MediaPtsMs を参照する場合だけ必須で、`validate_event_timeline_depends(catalog, timeline)` で検証する (§8.3)
  - 両 timeline とも mimeType の値を要求しない。renderGroup の一部だけが対象という判定は catalog からできないため publisher の責務である
  - 削除用 `MsfRemoveTrack`
  - `MsfInitData` / `MsfBuffers` / `MsfPackaging` (loc / mediatimeline / eventtimeline / moqlog / moqmetrics / catalog / cmaf / locmaf)
- multi-variant switching: `msf::variant` の `select_initial_variant` が帯域と keyframeSpacing から初期購読先を選び、`switch_target` が `(G - G0) * S + N` の switch point 判定と target Group ID を返す。`TrackSwitchState::switch_to` は旧購読の解除、target の Object 0 からの受信、decoder 再初期化を含む action を返す (§6.3)
- 優先度: カタログの publisher priority は 64、カタログ購読の SUBSCRIBER_PRIORITY は 64 とし、media の既定値 128 より高くする (Appendix A.1.3 の SHOULD)
- 検証規則
  - targetLatency / buffers のグループ内一致 (宣言値のみ。isLive=false は無視)
  - isComplete=false 禁止
  - timeline の depends / mimeType 必須
  - initRef の initDataList 参照整合性
  - initDataList の type は `inline` / `track-property` / `object-property`。property 型の data は `0x` + 1〜16 桁の hex (2^62 - 1 以下) で、inline の Base64 検証は 0342 が担当する。initRef の type と property scope の整合は catalog から判定できないため検証しない
  - codec が audio / video と判定できるトラック、または mimeType が `audio/` / `video/` を示すトラックは bitrate 必須 (audio は samplerate / channelConfig も)
  - codec の判定は WEBCODECS-CODEC-REGISTRY (Registry Draft, 2026-02-12) §3 / §4 の登録表記に基づく。VP8 は登録名 `vp8` に加え、ISO BMFF の sample entry から導いた `vp08` / `vp08.*` も video として扱う
  - mimeType の判定は RFC 6838 §4.2 に従い大文字小文字を区別せず、`audio/` / `video/` の接頭辞で行う。登録外 codec でも mimeType が種別を示せば MUST を課し、codec も必須とする
  - role (`video` / `audio` / `audiodescription`) は codec が無い場合も従来どおり codec / bitrate (audio は samplerate / channelConfig) を要求する
  - role `signlanguage` は §5.2.7 Table 7 の visual track のため video として扱い、codec / bitrate を要求する
  - codec / role / mimeType の判定が食い違う場合は両方の要求を満たす
  - codec なし / 登録外 codec は mimeType が種別を示さない限り codec に基づく要求を行わない
  - `moq-secure-objects` の cipherSuite は `aes-128-gcm-sha256` / `aes-256-gcm-sha512` / `aes-128-ctr-hmac-sha256-80` のみ
  - authInfo の scheme は重複禁止
  - encode 時は version が `draft-02` であり、framerate が有限値であること
  - `initDataList` の `inline` data と `trackBaseKey` は Base64 (RFC 4648 §4) であること
  - lang は RFC 5646 §2.1 の Language-Tag ABNF 全体で検証し、IANA Language Subtag Registry との照合は行わない (RFC 5646 §2.1 の grandfathered タグを含む。`irregular` は固定リスト、`regular` は langtag 規則で受理する)

## CMSF

[draft-ietf-moq-cmsf-01](https://datatracker.ietf.org/doc/html/draft-ietf-moq-cmsf-01) への対応状況である。CMSF は MSF を拡張し、CMAF でパッケージしたメディアを MSF のカタログ・タイムライン・ABR の枠組みで運ぶ。

CMSF の型と定数には `Cmsf` / `CMSF_` の接頭辞を付ける。

CMSF-01 が規範参照しているのは MSF-01 / MoQT-18 / LOC-02 だが、本実装は MSF-02 / MoQT-23 / LOC-05 に準拠している。CMSF-01 の記述をそのまま実装すると MSF-02 と矛盾する箇所や古い節番号を参照する箇所が出るため、そのような箇所では MSF-02 / MoQT-23 を優先する。判断は次の表に固定する。

### CMSF-01 と MSF-02 / MoQT-23 のずれ

| 項目 | CMSF-01 | MSF-02 / MoQT-23 | 本実装の扱い |
| --- | --- | --- | --- |
| カタログの version | §5 の例は `"version": "1"` | §5.1.1: `"draft-XX"` 形式 | CMSF のカタログも `MSF_VERSION` (`"draft-02"`) を名乗る。§5 の例は非規範として扱う |
| MOQT Track の参照 | §3.2: `[MoQTransport] Sect 2.3` | MoQT-23 では §2.3 が Groups、§2.4 が Track | doc / コメントでは MoQT-23 §2.4 を参照する |
| Table 6 の行 | cmaf の行を定義しない | §5.2.4.1: 新しい packaging を定義する仕様が role ごとの行を追加する | Table 6 由来の追加必須フィールドは cmaf / locmaf に課さない。role / codec / mimeType から導く条件付き必須 (bitrate など) はこれまでどおり課す。initRef は cmaf が CMSF §3.1 の MUST、locmaf が LOCMAF-02 §5 の MUST として必須にする |

### track フィールド

- packaging
  - `MsfPackaging::Cmaf` (`"cmaf"`)：CMSF §3.5.1 の Table 1 が MSF の許容値に追加した値。decode と encode の両方向で扱う
  - `"packaging": "cmaf"` / `"packaging": "locmaf"` の track が 1 つでも含まれるカタログを decode できる
- cmaf / locmaf の track の initRef (CMSF §3.1 / LOCMAF-02 §5, §6)
  - initRef を必須とする。無ければ `InvalidCatalog` にする
  - 参照先の initDataList entry の type が `inline` でなければ `InvalidCatalog` にする。cmaf だけの規則であり、locmaf は参照先の type を問わない (LOCMAF-02 §5 / §6)
  - `tracks` と `publishTracks` の両方を対象にする
  - 完全カタログの decode / encode と、delta 適用後のいずれでも検証する。delta update 単体は基底カタログの initDataList を持たないため、参照の解決と `inline` の判定はできない。initRef の欠如も、delta の add は継承しない完全な track であるにもかかわらず、この段階では検証せず delta 適用後に検出する
  - init segment の中身 (ftyp / moov) はコアでは検証しない。コアの `shiguredo_moqt` は ISO BMFF に依存していないためである
- SAP starting type (§3.5.2)
  - `MsfTrack` と `MsfCloneTrack` に `max_grp_sap_starting_type` / `max_obj_sap_starting_type` (`Option<u64>`) を持つ。JSON のキーは `maxGrpSapStartingType` / `maxObjSapStartingType`
  - 値域は CMSF が定めないため、本実装が §3.4 の MUST (Group は SAP type 1 か 2 で始まる) から決める。`maxGrpSapStartingType` は 1〜2、`maxObjSapStartingType` は 1 以上とする。上限は課さない。SAP type の値域を定める ISO/IEC 14496-12 は `refs/` に無く、根拠のない上限を設けると他の publisher のカタログを丸ごと拒否してしまうためである。§3.6.1 の「0,1,2 or 3」は SAP Type timeline の data の値域であり、このフィールドの値域ではない
  - 両方あるときは `maxObjSapStartingType` ≥ `maxGrpSapStartingType` を要求する。Group 先頭の Object は track の Object の一部だからである
  - 値域と大小関係は decode と `validate_full_track` で検証する。`validate_full_track` は delta の add (適用時と encode 時)、`MsfCloneTrack::into_track` の結果、update のマージ結果、完全カタログの encode に適用されるため、継承を解決した後の track にも同じ検証がかかる
  - clone / update の断片 (`decode_clone_track` / `validate_clone_track_fragment`) では、packaging を cmaf / locmaf と明示したときだけ値域を検証する。packaging を省略した断片では値域を検証しない。親が cmaf / locmaf 以外なら値が継承の解決後に捨てられるためである
  - 大小関係は片方の値を親から継承し得るため断片では検証せず、継承の解決後だけ判定する
- cmaf / locmaf 以外の track の SAP starting type
  - 2 つのフィールドは cmaf / locmaf 以外の track では意味を持たない (MSF-02 §5.2.4.1 の SHOULD NOT)
  - decode では未知フィールドとして捨てる (MSF-02 §5 の MUST ignore)。値の型が数値でない場合も同様に捨て、カタログを拒否しない。encode では値があれば `InvalidCatalog` にする。こうすると decode → encode の往復が崩れない
  - clone / update の断片では、packaging を明示して cmaf / locmaf 以外としたときだけ値を捨てる。packaging を省略した場合は親が cmaf / locmaf かどうか分からないので値を保持し、継承を解決した後の track が cmaf / locmaf でなければ継承した値も明示した値も捨てる。cmaf の親を `packaging: "loc"` で clone する delta を、継承した CMSF フィールドを理由に拒否しないためである

### Content Protection (§4)

CENC の signaling を型として扱う。暗号化・復号そのものは範囲外である。

- `MsfCatalog` に `content_protections: Vec<CmsfContentProtection>` を持つ。JSON のキーは `contentProtections`。空のときは出力しない
- `CmsfContentProtection` は `ref_id` (`refID`) / `default_kids` (`defaultKID`) / `scheme` / `drm_system` (`drmSystem`) を持つ
  - `scheme` は `CmsfScheme` (`Cenc` / `Cbcs`)。CMSF §4.1.1.3 Table 3 の許容値は `cenc` / `cbcs` だけであり、`cbc1` / `cens` は拒否する
  - `defaultKID` は 1 要素以上を要求する (実装判断。要素が無い entry は既定の鍵を 1 つも示さず意味を持たないためである)
  - `refID` はカタログ内で一意でなければならない
- `CmsfDrmSystem` は `system_id` (`systemID`) / `la_url` (`laURL`) / `cert_url` (`certURL`) / `pssh` を持つ。`laURL` / `certURL` は `CmsfDrmUrl { url, kind }` で、JSON key `type` は Rust の予約語のためフィールド名を `kind` にしている (`MsfInitData` と同じ)
- 値の検証 (decode と完全カタログの encode の両方)
  - `defaultKID` の各要素と `systemID` は `8-4-4-4-12` の 16 進表記であること。大文字小文字は問わない
  - `pssh` は Base64 として decode できること
  - `refID` と `drmSystem` の `url` は空文字列でないこと (実装判断。空の ID は識別子として意味を持たず、空の URL は取得先を示さないためである)
  - §4.1.1.4.3 の「サーバー証明書を要する DRM (e.g., FairPlay Streaming) では `certURL` が REQUIRED」は、仕様が名指しする FairPlay (`CMSF_FAIRPLAY_SYSTEM_ID`) だけを検査する。他の DRM が証明書を要するかはカタログから判定できない
- `MsfTrack` と `MsfCloneTrack` に `content_protection_ref_ids: Option<Vec<String>>` (`contentProtectionRefIDs`) を持つ (§4.1.2)
  - key があること自体が「暗号化されている」を表すため、キーなしと空配列を区別する
  - cmaf / locmaf の track の空配列は拒否する (実装判断。暗号化されているのに参照先が無い状態は、ライセンスを取得する手がかりを持たない)
  - 各要素は root の `refID` に解決できなければならない。完全カタログの decode / encode と delta 適用後 (tracks と publishTracks の両方) に検証する
  - cmaf / locmaf 以外の track では解釈しない。decode では型・空配列・解決のいずれも検証せずに捨て、encode では値があれば拒否する。clone / update の断片では、packaging を明示して cmaf / locmaf 以外としたときだけ捨て、省略した断片は継承の解決後に判定する
- track-level の `contentProtections` は拒否する。§4.1.1 の "Content protection information MUST NOT be duplicated at the track level" による
  - 対象は `tracks` / `publishTracks`、delta の add、packaging を cmaf / locmaf と明示した clone / update、packaging を省略した clone / update である
  - packaging を省略した断片も断片の時点で拒否する。この key は本実装が理解する root field であり、MSF-02 §5 の MUST ignore とは衝突しない。継承の解決後まで key の存在を保持するには公開型にフィールドを足す必要があり、その用途がないためである
  - packaging を明示して cmaf / locmaf 以外とした track では、他の CMSF フィールドと同じく未知フィールドとして無視する
- delta update の root に `contentProtections` があるカタログは拒否する。§4.1.1 はこれを root field とし、MSF-02 §5.3 は delta update に他の Root Catalog fields を含めることを禁じている
- `Debug` は `laURL` / `certURL` の `url` と `pssh` の値を伏せ、バイト長だけを表示する。URL は認証トークンを含み得るためで、`connectionURI` / `trackBaseKey` / `authInfo` と同じ扱いである

#### moq-sub の受信側の判断

ライブラリは CENC の signaling を型として扱い、保護された track の購読可否は購読側が決める。moq-sub は次の判断をする。

- 保護された LOCMAF の track を購読対象に含める。カタログの `contentProtectionRefIDs` と CMAF Header の `tenc.default_is_protected` の両方が保護を示す track だけを購読し、片方だけが保護を示す track と、`scheme` が `schm.scheme_type` と一致しない track は購読対象から外して英語の警告を 1 回出す。`scheme` の許容値は §4.1.1.3 の `cenc` / `cbcs` だけである
- 保護された track は復号できないため再生しない。デコーダを生成せず、フレームも送出しない。購読と `--mp4` 録画だけを行う
- `senc` / `saiz` / `saio` は、再構成した CMAF chunk を `Fmp4SegmentDemuxer` で demux した per-sample の暗号化情報 (`iv` / `subsamples`) を fragmented MP4 の moof にそのまま書く。`tenc` と sample entry (`Encv` / `Enca`) は CMAF Header の stsd をそのまま使う
- `pssh` は CMAF Header のものだけを init segment に引き継ぐ。複数 track がある場合は box の bytes が同一のものだけを除いた和集合にする。カタログの `pssh` は Base64 文字列であり init segment の box と同一とは限らないため使わない
- 録画する track に保護されたものが含まれる場合だけ fragmented MP4 にし、含まれない場合は非 fragmented MP4 の経路を変えない。fragmented MP4 に載せられるのは LOCMAF の track だけであり、`loc` packaging の track が混ざる場合はその track を録画対象から外す

#### moq-pub の送信側の判断

publisher は保護された CMAF 映像 / 音声 track の `contentProtections` entry を、入力の `pssh` と `tenc` から組み立てる。組み立ては moq-pub の DRM モジュールの関数が担い、track 種別に依存せず、`refID` の prefix だけを呼び出し側から受け取る。映像は `cp-`、音声は `cp-audio-` を渡し、1 つのカタログに両方の track が載っても `refID` が衝突しないようにする。

- 入力の `pssh` は `moov` 内のものだけを扱う。media segment のトップレベル / `moof` / `traf` の `pssh` は per-fragment の `pssh` として拒否する (LOCMAF-02 §13.2)
- `pssh` ごとに 1 entry を作り、同じ system ID は先頭だけを使う。`defaultKID` は `tenc.default_kid`、`scheme` は `schm.scheme_type` を写す
- ClearKey は `systemID` を `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` に固定し、`pssh` を持たない入力では `tenc.default_kid` から version 1 の PSSH box を合成する。合成は `--drm-system clearkey` を指定したときだけで、`pssh` が無い保護 track を `widevine` で受けた場合と、`--drm-system` も `--drm-cert-url` も指定しない場合は英語のエラーにする。Widevine は入力の `pssh` を必須とする (§4.1.1.4.5)
- `--drm-la-url` を指定したときだけ `laURL` を `{ "url": ... }` で載せる。値は全購読者に配信されるためログとエラーメッセージに出さない。適用先は ClearKey / Widevine の entry だけであり、`--drm-system` が無いときは、映像と音声の entry を連結したうえで適用先が 1 システムに決まる場合だけ載せる。適用先が無い場合と、複数並ぶ場合は英語のエラーにする。FairPlay は `laURL` の適用先にせず、適用先のシステム数にも数えない
- FairPlay は `--drm-cert-url` を指定したときだけ entry を作る。§4.1.1.4.3 が `certURL` を REQUIRED とするため、入力の FairPlay の `pssh` を再エンコードして Base64 にした `pssh` を残し、`pssh` が無ければ `pssh` を持たない entry にする (§4.1.1.4.5)。`systemID` は Table 4 の値、`defaultKID` は `tenc.default_kid`、`scheme` は `schm.scheme_type` を写す
  - `certURL` は `{ "url": ... }` で、FairPlay の entry にだけ載せる。FairPlay 以外の entry には載せず、FairPlay の entry に `laURL` は載せない
  - `--drm-cert-url` は `--input-cmaf` 専用であり、映像 track にだけ適用する。`--input-cmaf-audio` 単独、`--input-mp4`、`--input-mp4-reencode`、入力の指定が無い場合は英語のエラーにする。`--input-cmaf` と `--input-cmaf-audio` を併用した場合は映像 track にだけ適用する
  - FairPlay の `pssh` があり `--drm-cert-url` が無い入力は英語のエラーにし、`--drm-cert-url` の指定を案内する。FairPlay は `--drm-system` の値にせず、`--drm-la-url` のシステム数にも数えない
- 映像と音声のどちらも保護されていない入力に DRM のオプション (`--drm-system` / `--drm-la-url` / `--drm-cert-url`) を指定した場合は、警告を 1 回出して無視する。§4.1.2 により暗号化されていない track に `contentProtectionRefIDs` を載せない。`--drm-cert-url` は映像 track にだけ適用するため、映像 track が保護されていなければ音声 track が保護されていても警告して無視する
- 音声 (`--input-cmaf-audio`) の保護 track も同じ規則で扱う。`enca` は `sinf` の `schm` と `schi.tenc` を持ち、`tenc.default_is_protected` が 1 であることを要求する。内側のコーデックは `sinf.frma` が示す `Opus` / `mp4a` に限る
- 映像と音声の両方が保護されている場合、root の `contentProtections` は両方の entry を連結したものになる。各 track は自分の entry だけを参照する。同じ DRM システムなら `--drm-la-url` を両方の entry に載せられるが、`--drm-system` を指定せずに 2 つ以上の ClearKey / Widevine のシステムが並ぶ場合は英語のエラーにする (FairPlay はシステム数に数えない)

### 実装しない CMSF のフィールド

- §4.1.1.4.4 (Authorization URL) と §4.1.1.4.6 (Robustness) は JSON key 名を定めていないため実装しない。未知 key として無視する
- ClearKey (§4.3) の `laURL` は SHOULD である。サーバーが EME ClearKey を実装しているかはカタログから判定できないため検証しない
- ClearKey (§4.3) の version 1 の PSSH は、PSSH box の version を読むのに ISO BMFF の解析が要るため検証しない
- §4.2 の protection scheme specific data (保護 track の init data に `sinf` / `schm` / `schi` / `tenc` を含める MUST) は、同じ理由で検証しない

### ライブラリが検証しない CMSF の規則

次の規則はカタログから判定できないため、ライブラリでは検証しない。

- §3.2 の switching set：altGroup を共有し、Group 番号を media time で揃えること
- §3.3 の Object Packaging：Object が moof と mdat を持ち、単一 track であること
- §3.4 の Group Packaging：Group が SAP type 1 か 2 で始まり、Group 境界が CMAF Fragment 境界に揃うこと

## Log / Metrics payload

- MOQLOG (`msf::log`)
  - Log Record (`LogRecord`) の encode / decode (draft-jennings-moq-log-04 §5.3)
  - Timestamp Offset は Group ID (秒) からのナノ秒オフセットで、1,000,000,000 未満。
    Facility は 0〜23。Timestamp Offset / Facility / ASCII でない Hostname・App Name・
    Proc ID・Msg ID / UTF-8 でない Message・Attribute は encode / decode で拒否する
  - Track Namespace は `("logs.moq.arpa", "v1", <resourceID>)`、Track Name は severity の
    1 桁 ASCII 数字。MSF catalog の namespace 文字列には `/` 区切りで写像する
    (`log_track_namespace` / `log_track_namespace_string` / `LogSeverity`)
  - MSF catalog の packaging / role 値 (`LOG_TRACK_PACKAGING` = moqlog /
    `LOG_TRACK_ROLE` = log、draft-ietf-moq-msf-02 §9.4)
- MOQMETRICS (`msf::metrics`)
  - Catalog Header (`CatalogHeader`) と Metric Description (`MetricDescription`) の
    encode / decode (draft-jennings-moq-metrics-03 §5.3)。Metric Index は catalog group の
    Object ID であり payload には含めない
  - Capture Info (`CaptureInfo`) と Metric Value (`MetricValue`) の encode / decode (§5.4)。
    Value Representation は unsigned (vi64) / signed (64-bit two's complement) /
    float (IEEE 754 binary64)。Capture Timestamp Offset は Group ID (ミリ秒) からの
    ナノ秒オフセットで、1,000,000 未満
  - Metric Type (Gauge / Counter) と Value Representation の未知値、Metric Index 0、
    metric 名の文字種違反は decode で拒否し、encode でも手組みの不正値を拒否する
  - Track Namespace は `("metrics.moq.arpa", "v1", <resourceID>)`。data track は
    granularity の 1 桁 ASCII 数字、catalog track は "catalog"
    (`metrics_track_namespace` / `metrics_track_namespace_string` / `MetricGranularity`)
  - MSF catalog の packaging / role 値 (`METRICS_TRACK_PACKAGING` = moqmetrics /
    `METRICS_TRACK_ROLE` = metrics、draft-ietf-moq-msf-02 §10.4)
- publishTracks への配置、role の MUST ペア検証、example への統合は未対応
- Track Namespace / Track Name / payload / Group / Object 規則は MOQLOG-04 / MOQMETRICS-03 を
  一次資料とし、MSF-02 §9.1 / §9.3 / §10.1 / §10.3 / §5.6.17 の食い違う記述は使わない。

## Timeline

- Media Timeline (`[[pts_ms, [group_id, object_id], wallclock_ms], ...]` 形式)。pts_ms は i64 の整数ミリ秒 (負値を許す) で非降順、`validate_media_timeline_format` が template 属性との併用を拒否する。`2002.0` / `2.002e3` のような整数値表現は受理し、`2002.5` は拒否する。encode は整数リテラルに正規化する
- Event Timeline (`{T / L / M + data}` 形式、`data` は任意の JSON 値の生バイト列)。header data は MSF_EVENT_TIMELINE_HEADER (0x7B) Track property で運び、track の寿命を通じて不変である。`TrackProperties::event_timeline_header` で取得し、`MsfEventTimeline::decode_with_header` は header を解釈せず entry 列だけを decode する
- Gzip 圧縮と signal に基づく展開 (`msf::MsfCompression` / `encode_media_timeline` 等)
  - Timeline の encode / decode 関数は `MsfCompression` を引数に取る。これは MSF_COMPRESSION property (0x78) の値であり、`Gzip` のときだけ gzip 圧縮 / 展開する
  - property が無い場合 (`MsfCompression::None`) は payload を非圧縮として扱い、gzip の magic byte があっても自動展開しない (draft-ietf-moq-msf-02 §12.1.1)

## ライブラリが提供する構築と選択

- `msf::catalog_builder` が publisher 側のカタログ組み立て (`build_catalog_json`) を持つ。サンプル側は送信だけを行う
- `msf::receiver::MsfCatalogReceiver` が受信したカタログ Object の適用状態を持つ。Group / Object の配置規則と Location の重複・逆戻りの判定を 1 箇所に閉じる
- `msf::selection` が LOC packaging / 予約 role / namespace 継承 / renderGroup と targetLatency の規則を持つ
- `msf::variant` が §4.3 の packaging 検証と §6.3 の switch point 判定を持つ
- `msf::group` が GOP の境界 (`NEW_GROUP_REQUEST` を含む) と Group ID の採番規則を持つ

## URI

- MSF URI / fragment のパース (`msf::uri`)
  - `parse_msf_uri` / `parse_msf_fragment`
  - authority / path / query は RFC 3986 の構文で検証し、authority の userinfo は拒否する
  - track-identifier の Track Name は 1 バイト以上を必須とする (draft-ietf-moq-transport-23 §2.4.1)
  - 予約パラメータ (`connection` / `wallclock-range` / `mediatime-range` / `location-range` / `cat`) の値型アクセサ
    - `wallclock-range` / `mediatime-range` / `location-range` は
      `wallclock_range_union` / `mediatime_range_union` / `location_range_union` で
      同一 URL 内の複数範囲を union できる (§11.1.1)
- カタログの変数置換 (`msf::resolve_catalog_variables`)
  - JSON の文字列リテラルの内側 (catalog field value) だけを置換する
  - 文字列の外、オブジェクトのキー、JSON エスケープの `\u0025` に現れる `%` は拒否する (§5.4.1)

## 未対応

- §9 / §10 (Log / Metrics track)：payload codec (`msf::log` / `msf::metrics`) は実装済み。publishTracks への配置、role の MUST ペア検証、example への統合は未実装
- §4.4 (Content protection and encryption)：catalog の signaling は扱うが、Secure Objects による暗号化と復号は未実装
