# MOQT Streaming Format (MSF)

[draft-ietf-moq-msf-02](https://datatracker.ietf.org/doc/html/draft-ietf-moq-msf-02)、
[draft-ietf-moq-cmsf-02](https://datatracker.ietf.org/doc/html/draft-ietf-moq-cmsf-02) (CMSF の節)、
[draft-einarsson-moq-locmaf-02](https://datatracker.ietf.org/doc/html/draft-einarsson-moq-locmaf-02) (LOCMAF の節) の実装状況です。

## Catalog

- Catalog (`MsfCatalog`)
  - version / generatedAt / isComplete / contentProtections / tracks / publishTracks / initDataList
  - `removed_tracks`：削除済みトラックの履歴 (JSON には出力しない内部状態。delta update の適用時に isLive の false→true 検査へ使う。削除のたびに最新値で上書きする。キーは解決できる場合は解決済みの `(TrackNamespace, Track Name のバイト列)`、基準 namespace が不明な場合は `None` を含む `(Option<TrackNamespace>, Track Name のバイト列)`)
- Delta Update (`MsfDeltaUpdate`)
  - deltaUpdate (operation object の配列：`op` = "add" / "remove" / "clone" / "update") / generatedAt (必須)。delta update は他の Root Catalog フィールド (`version` / `isComplete` / `contentProtections` / `tracks` / `publishTracks` / `initDataList`) を持たず、未知フィールドは無視する
  - Full / Delta の判別は `MsfCatalogDocument` が行う
  - Catalog の encode / decode は `MsfCompression` を引数に取る。`Gzip` のときだけ gzip 圧縮 / 展開し、`None` では magic byte があっても自動展開しない (§5.5 / §12.1.1)
  - `msf::receiver::MsfCatalogObject::decode_with_compression` は、呼び出し側が渡す `MsfCompression` と catalog を取得した URI の fragment を受け取り、圧縮展開の後に `msf::resolve_catalog_variables` で変数置換してから decode する
  - `msf::receiver::MsfCatalogObject::decode_with_object_properties` は、Track Property と Object Property の併用を §12.1 の MUST NOT として拒否する (`MalformedTrack`)。fragment は `decode_with_compression` へ渡す
  - INCLUDE_PROPERTIES=0 の OK 応答でも、publisher は MSF_COMPRESSION Track Property を残す (§12.1.1 の MUST include を §9.19.22 の SHOULD より優先する)。SUBSCRIBE_OK / FETCH_OK / TRACK_STATUS_OK / PUBLISH が対象であり、IMMUTABLE_PROPERTIES の内側に置かれた MSF_COMPRESSION を残すため IMMUTABLE_PROPERTIES 自体も残す
- Delta 適用 (`MsfCatalog::apply_delta`)
  - clone の継承解決 (`MsfCloneTrack::into_track`) と add / remove / clone / update の順次適用
  - 途中で失敗した場合は適用済みの変更を逆順に巻き戻し、呼び出し前のカタログ (tracks / removedTracks / generatedAt) を保つ
  - update は `name` = `parentName` を必須とし、`parentNamespace` 省略時は catalog namespace を使う。名前 / namespace の変更と isLive の false→true を拒否し、マージ後の track を通常の MUST で検証する (§5.1.6)。§5.6.4 の name 省略例は非規範として扱う
  - clone 以外の track は、namespace を省略すると catalog track の MOQT Track Namespace を継承する。clone は clone 固有の規則 (§5.1.6) により、namespace を明示すればそれを使い、省略すれば親トラックの namespace を継承する。clone の parentNamespace を省略した場合は catalog namespace を親の namespace と仮定する (§5.2.35)。名前の比較はカタログの `/` 区切り文字列ではなく、§11.2 の写像後のバイト値で行う
  - add するトラックは適用時点で §5.2 各フィールドの MUST を検証し、add 操作内の全トラックを検証してから追加する
  - 適用後の Full Track Name の一意性と、宣言された targetLatency / buffers のグループ内一致を再検証する (省略は player の裁量のため比較対象外、isLive=false は無視)
  - 削除済みの同じ Full Track Name の再追加は属性変更を許可し、isLive の false から true への変更だけを拒否する (§5.2.8)。v02 は v01 の属性不変 MUST を削除した
- カタログトラック名 (`MSF_CATALOG_TRACK_NAME` = "catalog")
- Track (`MsfTrack`)：Codec / Video / Audio は draft 上の論理的な分類で、実体は単一の `MsfTrack` のフィールド
  - 共通：name / namespace / packaging / packagingMetadata / eventType / role / isLive / label / lang / targetLatency / buffers / trackDuration / renderGroup / altGroup / initRef / depends / parentName / template / maxGopDuration / maxGroupDuration
  - cmaf 専用：emsg (§3.7.5)。詳細は CMSF 節を参照する
  - `packagingMetadata` は `;` 区切りの `key=value`。key / value の whitespace、`=`、`;`、空要素、空の key / value を拒否する (§5.2.5)。`packaging_metadata_value(key)` で最初の出現を取得する
  - `streamMapping` は `group` / `object` を表し、`MsfTrack::stream_mapping()` で解釈する (MSF-02 §4.1.1 / CMSF-02 §3.5)。キーがない場合は `group`。`loc` と `cmaf` の packaging で解釈し、それ以外の packaging では §5.2.5 の「現在の packaging に定義されていないキーは無視する」に従い解釈しない (`stream_mapping()` は `Ok(None)` を返す)。
    cmaf は `packagingMetadata` に `streamMapping` を定義し、`object` のときはキーの明示が MUST である (§3.7.3)。moq-pub は cmaf の映像 track に選択した mapping を常に明示し、音声 track は既定の `group` として省略する。
    object モードは 1 Object を 1 Subgroup に載せ、Subgroup ID を Object ID と等しくする (§3.5)。subscriber は Group 内の複数 Subgroup の到着順の入れ替わりを `video_object_reorder` で回復して同じ復号器へ流す。
    キーフレームと連続する delta は待たず、欠けは最初に保留した Object の受信から 20 ms (32 個 / 4 MiB) までだけ待ち、間に合わなければ次のキーフレームから再開する。
    映像の FETCH 応答もライブと同じ復号器で復号し、FETCH で渡した位置からライブを続ける。cmaf の音声も
    `group` / `object` の両方を moq-sub が受信し、object では Object ID 順に並べ替えて配送する。
  - `keyframeSpacing` は keyframe 間隔を保持する (§5.2.46)。cmaf では 1 Group 内の MOQT Object 数を表し、
    各 Group はちょうどその数の Object を持ち、altGroup 内の全 Object の media duration は同じでなければ
    ならない (§3.6)。multi-variant switching の publisher 検証 API は
    `msf::variant::validate_multi_variant_packaging` にあり、全 variant の keyframeSpacing (> 0)、共有開始 Group ID、
    Group ID の +1、Group 先頭のキーフレームと 1 Group 1 キーフレーム、各 Group の Object 数が
    keyframeSpacing と一致することを検証する。Object 境界の time-alignment は複数 variant encoder が未実装のため
    対象外であり、altGroup 内の全 Object の media duration の一致は `VariantObject` も catalog も media duration を
    持たないため検証しない。catalog 単体から multi-variant switching の利用有無は判定できないため、catalog の
    検証では keyframeSpacing を必須にしない
  - `accessibleWindowTime` は DVR ウィンドウを wallclock ms で表す (§5.2.45)。同じ altGroup の track は、すべて値を持たないか、
    すべて同じ値を持つこと。isLive による例外はない。SAP Type timeline の moq-pub 経路は media_cache の保持窓と
    `accessibleWindowTime` の小さい方で record を刈る (現状 moq-pub は `accessibleWindowTime` を設定しないため
    保持窓だけを使う)。一般の Media Timeline の trim と subscriber の取得制約は timeline 経路の実装に依存するため未実装である
  - `depends` は track name (JSON String) または renderGroup (JSON Number) の配列 (§5.2.15)。String は依存元以外の
    track にちょうど 1 つ、Number はカタログ内の renderGroup に一致しなければならず、未解決、同名複数、自己参照を
    拒否する。公開型は `MsfDependency` で、`Vec<String>` からの破壊的変更である。`eventType` が
    `org.ietf.moq.cmsf.sap` の SAP Type timeline track は、`depends` に media track 名ちょうど 1 要素を MUST で
    持つ (§3.8.2)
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
    (§5.1.3) と `isLive` の False → True (§5.2.8)、同じ Full Track Name の template の変更
    (§7.4.2) を拒否する。template 属性の有無 (None) も変更として扱い、履歴のメモリ上限には
    template の保持分も含める
- 関連型
  - clone 用 `MsfCloneTrack` (parentNamespace / packagingMetadata の継承に対応)
  - `MsfAuthInfo::cat_token_value`：`cat` scheme の `value_raw` を JSON 文字列として読み、
    URI の `cat` と同じ Base64 / base64url・パディング有無の規則で認可トークンのバイト列へ
    デコードする。percent-encoding は `cat_token_value` に渡された値に対して受理するが、
    URL fragment の変数値は `%` を含めない制約があるため、`%cat%` 経由では
    percent-encoded な `cat` を渡せない。JSON 文字列でない場合、Base64 として不正な場合、
    percent-encoding が不正な場合は `None`（draft-ietf-moq-msf-02 §5.2.42 / §5.2.43、
    draft-ietf-moq-c4m-02 §8.2.1。draft 由来であり将来変更されうる）
  - media timeline は depends 必須で、renderGroup 内の全 track が対象なら renderGroup を参照し個別名を併記しない (§7.2)
  - event timeline の depends は index が MediaPtsMs (M) を参照する場合だけ必須で、
    `validate_event_timeline_depends(catalog, timeline)` (catalog 全体) と
    `validate_event_timeline_depends_for_track(catalog, track, timeline)` (track 単位) で検証する (§8.3)。
    T (wallclock) / L (Location) index は Media Timeline track を参照しないため depends を要求しない。
    複数の event timeline track がある場合は per-track API を使う。CMSF の SAP Type timeline track は
    eventType が `org.ietf.moq.cmsf.sap` の場合に media track 名ちょうど 1 要素の depends を MUST とし、
    完全カタログと depends を明示した clone / update の断片で検証する (§3.8.2)
  - 両 timeline とも mimeType の値を要求しない。renderGroup の一部だけが対象という判定は catalog からできないため publisher の責務である
  - 削除用 `MsfRemoveTrack`
  - `MsfInitData` / `MsfBuffers` / `MsfPackaging` (loc / mediatimeline / eventtimeline / moqlog / moqmetrics / catalog / cmaf / locmaf)
- multi-variant switching: `msf::variant` の `select_initial_variant` が帯域と keyframeSpacing から初期購読先を選び、
  `switch_target` が `(G - G0) * S + N` の switch point 判定と target Group ID を返す。`TrackSwitchState::switch_to` は
  旧購読の解除、target の Object 0 からの受信、decoder 再初期化を含む action を返す (§6.3)。MSF §6.3.2 の式は
  `(G * S + N) / T` と G0 を引かないが、§4.3 が alternate group 内の共有開始 Group ID を許すため、実装は開始 Group ID G0 を
  引いた式を使う (仕様の式が G0 = 0 を暗黙前提にしていると解釈している)
- 優先度: カタログの publisher priority は 64、カタログ購読の SUBSCRIBER_PRIORITY は 64 とし、media の既定値 128 より高くする (Appendix A.1.3 の SHOULD)
- 検証規則
  - targetLatency / buffers のグループ内一致 (宣言値のみ。isLive=false は無視)
  - isComplete=false 禁止
  - template は同じ Full Track Name の track で変更禁止 (§7.4.2)。catalog 更新をまたぐ変更は `MsfCatalogTracker::observe` が拒否する
  - framerate / maxGopDuration / width / height / displayWidth / displayHeight は audio-only の track と media 以外の packaging の track で拒否する (§5.2.21 / §5.2.25 / §5.2.27 / §5.2.28 / §5.2.31 / §5.2.32 の SHOULD NOT)。種別を判定できない track では判定しない
  - samplerate / channelConfig は video-only の track と media 以外の packaging の track で拒否する (§5.2.4.1 の SHOULD NOT)。ただし §5.2.29 / §5.2.30 は audio codec の track に samplerate / channelConfig を MUST とするため、audio と判定できる track では拒否しない (§5.2.4.1 の「個別フィールドの厳しい制約が優先する」に従う)。種別を判定できない media track では判定しない
  - Event Timeline の record は同じ index reference type (T / L / M) を使う (§8.2 の SHOULD)。混在する timeline は decode と encode で拒否する
  - timeline の depends / mimeType 必須
  - initRef の initDataList 参照整合性
  - initDataList の type は `inline` / `track-property` / `object-property`。property 型の data は `0x` + 1〜16 桁の hex (2^62 - 1 以下) で、inline の Base64 検証は 0342 が担当する。cmaf の initRef は `inline` または `track-property` だけを許し、`object-property` と role に対応しない `track-property` を拒否する (§3.1)。locmaf の initRef は type を問わない
  - codec が audio / video と判定できるトラック、または mimeType が `audio/` / `video/` を示すトラックは bitrate 必須 (audio は samplerate / channelConfig も)
  - codec の判定は WEBCODECS-CODEC-REGISTRY (Registry Draft, 2026-02-12) §3 / §4 の登録表記に基づく。VP8 は登録名 `vp8` に加え、ISO BMFF の sample entry から導いた `vp08` / `vp08.*` も video として扱う
  - mimeType の判定は RFC 6838 §4.2 に従い大文字小文字を区別せず、`audio/` / `video/` の接頭辞で行う。登録外 codec でも mimeType が種別を示せば MUST を課し、codec も必須とする
  - role (`video` / `audio` / `audiodescription`) は codec が無い場合も従来どおり codec / bitrate (audio は samplerate / channelConfig) を要求する
  - role `signlanguage` は §5.2.7 Table 7 の visual track のため video として扱い、codec / bitrate を要求する
  - cmaf は §3.7.2 Table 3 の role 別必須フィールドも課す (video と signlanguage の framerate、audiodescription の lang など)
  - codec / role / mimeType の判定が食い違う場合は両方の要求を満たす
  - codec なし / 登録外 codec は mimeType が種別を示さない限り codec に基づく要求を行わない
  - `moq-secure-objects` の cipherSuite は `aes-128-gcm-sha256` / `aes-256-gcm-sha512` / `aes-128-ctr-hmac-sha256-80` のみ
  - authInfo の scheme は重複禁止
  - encode 時は version が `draft-02` であり、framerate が有限値であること
  - `initDataList` の `inline` data と `trackBaseKey` は Base64 (RFC 4648 §4) であること
  - lang は RFC 5646 §2.1 の Language-Tag ABNF 全体で検証し、IANA Language Subtag Registry との照合は行わない (RFC 5646 §2.1 の grandfathered タグを含む。`irregular` は固定リスト、`regular` は langtag 規則で受理する)

## CMSF

[draft-ietf-moq-cmsf-02](https://datatracker.ietf.org/doc/html/draft-ietf-moq-cmsf-02) への対応状況である。CMSF は MSF を拡張し、CMAF でパッケージしたメディアを MSF のカタログ・タイムライン・ABR の枠組みで運ぶ。

CMSF の型と定数には `Cmsf` / `CMSF_` の接頭辞を付ける。

CMSF-02 は MSF-02 / MoQT-23 / LOC-05 を規範参照している。本実装も同じ版に準拠している。CMSF が MSF と異なる点は CMSF-02 §2 に列挙されており、cmaf の Object が 1 つ以上の CMAF Chunk を運ぶこと (§3.3) と、`encryptionScheme` の不在だけでは暗号化されていないと判断できないこと (§5.1) である。

CMSF カタログを参照する URL は MSF の `msf` fragment を使う (§4)。`msf::uri` がこの fragment を扱う。

### track フィールド

- packaging
  - `MsfPackaging::Cmaf` (`"cmaf"`)：CMSF-02 §3.7.1 の Table 2 が MSF の許容値に追加した値。decode と encode の両方向で扱う
  - `"packaging": "cmaf"` / `"packaging": "locmaf"` の track が 1 つでも含まれるカタログを decode できる
- cmaf の role 別必須フィールド (§3.7.2 Table 3)
  - audio：codec / bitrate / samplerate / channelConfig / initRef
  - video：codec / bitrate / framerate / initRef
  - audiodescription：codec / samplerate / channelConfig / lang / initRef
  - signlanguage：codec / framerate / initRef
  - initRef は上記の表に無い role を含む全 cmaf track で必須 (§3.1)。multi-variant track switching では keyframeSpacing も必須 (§3.6)
  - role / codec / mimeType から導く条件付き必須も重ねて適用する
- cmaf / locmaf の track の initRef (CMSF-02 §3.1 / LOCMAF-02 §5, §6)
  - initRef を必須とする。無ければ `InvalidCatalog` にする
  - cmaf の参照先は `inline` または `track-property` でなければならず、`object-property` を参照したら `InvalidCatalog` にする
  - `track-property` は role が `video` なら VIDEO_CONFIG (0x0D)、`audio` なら AUDIO_CONFIG (0x0F) の Track property を指し、initDataList entry の `data` はその property type と一致しなければならない。video / audio 以外の role の cmaf track は `inline` を使わなければならない。locmaf は参照先の type を問わない (LOCMAF-02 §5 / §6)
  - `tracks` と `publishTracks` の両方を対象にする
  - 完全カタログの decode / encode と、delta 適用後のいずれでも検証する。delta update 単体は基底カタログの initDataList を持たないため、参照の解決と type の判定はできない。initRef の欠如も、delta の add は継承しない完全な track であるにもかかわらず、この段階では検証せず delta 適用後に検出する
  - 複数の track が同じ initDataList entry を参照してよい。CMAF Header が track の寿命の間変わらないことと、publisher が MSF-02 §12.2 の Track property を送ることはカタログから検証できない
  - init segment の中身 (ftyp / moov) はコアでは検証しない。コアの `shiguredo_moqt` は ISO BMFF に依存していないためである
  - moq-pub は cmaf の映像 / 音声 track の CMAF Header を inline の initDataList entry で運ぶ。moq-sub は
    inline に加えて track-property も購読でき、track-property では SUBSCRIBE_OK の Track Property
    (video は 0x0D、audio は 0x0F) から CMAF Header を取得する。Track Property の欠落・不正、CMAF Header の
    不正、保護判定や解像度補完の失敗時は英語の警告を残して購読をキャンセルし、同じ catalog の次の候補へ進む
- streamMapping (§3.5 / §3.7.3)
  - `packagingMetadata` の `streamMapping` キーは `group` / `object` を取り、キーが無い場合は `group` とする。`object` のときはキーを明示しなければならない
  - `MsfTrack::stream_mapping()` は `loc` と `cmaf` で `Some` を返し、キーが無ければ `Some(Group)`、`group` / `object` 以外は `InvalidCatalog` にする。それ以外の packaging では `Ok(None)` を返す
  - 同じ altGroup の cmaf track は同じ streamMapping を使わなければならず、完全カタログで検証する
  - group では 1 Group の全 Object を 1 Subgroup (Subgroup 0 が SHOULD) に載せる。object では 1 Object を 1 Subgroup に載せ、Subgroup ID を Object ID と一致させる
  - 購読者は両方の mapping をサポートしなければならない。同じ内容を両方の mapping で提供する publisher は、mapping ごとに別の altGroup を使う。この版は cmaf Object の datagram 配送を定義しない
  - moq-pub は cmaf の映像 track で `--stream-mapping group|object` を選び、カタログの `packagingMetadata` に常に `streamMapping=...` を明示する。cmaf の音声 track は常に group で送り、`packagingMetadata` を載せない。object モードの cmaf 映像は PUBLISH と受信 SUBSCRIBE の両方で 1 Object = 1 Subgroup (Subgroup ID = Object ID) とする
  - moq-sub は cmaf の映像で group / object の両方を受信する。object では Group 内の Subgroup の到着順を
    並べ替えて 1 つの復号器へ流す。cmaf の音声も group / object の両方を受信し、object では Object ID 順に
    並べ替えて配送する。途中参加で Object 0 が無い場合は 20 ms の期限後に届いている Object を Object ID 順に流す
- emsg (§3.7.5)
  - `MsfTrack` と `MsfCloneTrack` に `emsg: Option<Vec<CmsfEmsg>>` を持ち、JSON のキーは `emsg`。`CmsfEmsg` は `schemeIdUri` (必須) と `value` (任意) を持つ
  - cmaf の track だけが持てる。cmaf 以外の track の `emsg` は decode では未知フィールドとして捨て、encode では拒否する
  - 空配列、同じ `schemeIdUri` と `value` を持つ entry の重複、`value` 無しの entry と同じ `schemeIdUri` を持つ別 entry の併用を拒否する。これは hint であり網羅リストではない (§3.7.5.1)
  - clone / update は継承を解決したうえで同じ規則を適用する
  - `CmsfEmsg::matches(scheme_id_uri, value)` は `scheme_id_uri` を完全一致で比較し、`value` が `None` の宣言は
    任意の値、`Some("")` は空の値だけ、それ以外は完全一致で照合する (§3.7.5.1)
  - Event Message box の codec は `moq-codec` の `moq_codec::emsg` にある。`EventMessage` と
    `EventMessagePresentationTime` (`Delta` が version 0、`Absolute` が version 1) を持ち、`encode_box` で完全な
    box を組み立て、`decode_box` で先頭の 1 個を解析する
  - moq-pub は `--emsg-scheme-uri` 指定時に cmaf 映像のキーフレーム Object へ Event Message box を 1 つ生成し、
    カタログの映像 track に `emsg` を宣言する。`--emsg-value` / `--emsg-data-base64` を省略すると box の
    `value` と `message_data` は空、catalog の `value` は省略する。version 1、絶対時刻 (track の timescale)、
    `event_duration` 0、`flags` 0、`id` は 0 から単調増加とする
  - moq-sub は cmaf Object の `moof` より前の Event Message box を出現順に解析し、実際に配送する Object に
    ついてだけ `tracing::info!` で英語ログを出す。不正な box は警告して読み飛ばし、media の復号・録画・
    時刻付けは続ける。`message_data` は長さだけを出す。公開 API のイベントチャネルは未実装であり、カタログの
    `emsg` による絞り込みもしない
  - `msf::catalog_builder::build_catalog_json_with_emsg` は `CatalogEmsgParams` で cmaf 映像 track の `emsg` を
    設定する入口であり、既存の `build_catalog_json` のシグネチャは変えない
- SAP starting type (§3.7.4)
  - `MsfTrack` と `MsfCloneTrack` に `max_grp_sap_starting_type` / `max_obj_sap_starting_type` (`Option<u64>`) を持つ。JSON のキーは `maxGrpSapStartingType` / `maxObjSapStartingType`
  - 値域は CMSF が定めないため、本実装が §3.4 の MUST (Group は SAP type 1 か 2 で始まる) から決める。`maxGrpSapStartingType` は 1〜2、`maxObjSapStartingType` は 1 以上とする。上限は課さない。SAP type の値域を定める ISO/IEC 14496-12 は `refs/` に無く、根拠のない上限を設けると他の publisher のカタログを丸ごと拒否してしまうためである。§3.8.1 の「0,1,2 or 3」は SAP Type timeline の data の値域であり、このフィールドの値域ではない
  - 両方あるときは `maxObjSapStartingType` ≥ `maxGrpSapStartingType` を要求する。Group 先頭の Object は track の Object の一部だからである
  - 値域と大小関係は decode と `validate_full_track` で検証する。`validate_full_track` は delta の add (適用時と encode 時)、`MsfCloneTrack::into_track` の結果、update のマージ結果、完全カタログの encode に適用されるため、継承を解決した後の track にも同じ検証がかかる
  - clone / update の断片 (`decode_clone_track` / `validate_clone_track_fragment`) では、packaging を cmaf / locmaf と明示したときだけ値域を検証する。packaging を省略した断片では値域を検証しない。親が cmaf / locmaf 以外なら値が継承の解決後に捨てられるためである
  - 大小関係は片方の値を親から継承し得るため断片では検証せず、継承の解決後だけ判定する
- cmaf / locmaf 以外の track の SAP starting type
  - 2 つのフィールドは cmaf / locmaf 以外の track では意味を持たない (MSF-02 §5.2.4.1 の SHOULD NOT)
  - decode では未知フィールドとして捨てる (MSF-02 §5 の MUST ignore)。値の型が数値でない場合も同様に捨て、カタログを拒否しない。encode では値があれば `InvalidCatalog` にする。こうすると decode → encode の往復が崩れない
  - clone / update の断片では、packaging を明示して cmaf / locmaf 以外としたときだけ値を捨てる。packaging を省略した場合は親が cmaf / locmaf かどうか分からないので値を保持し、継承を解決した後の track が cmaf / locmaf でなければ継承した値も明示した値も捨てる。cmaf の親を `packaging: "loc"` で clone する delta を、継承した CMSF フィールドを理由に拒否しないためである

### Content Protection (§5)

CENC の signaling を型として扱う。signaling に加えて、ライブ LOCMAF / cmaf の ClearKey / CENC による暗号化
(moq-pub) と復号 (moq-sub)、保護された cmaf の ClearKey 復号 (moq-sub) を実装済みである。`--input-cmaf` /
`--input-cmaf-audio` は入力の暗号化をそのまま配信するパススルーであり、配信側での再暗号化は行わない。
詳細は [docs/drm.md](drm.md) を参照する。

- `MsfCatalog` に `content_protections: Vec<CmsfContentProtection>` を持つ。JSON のキーは `contentProtections`。空のときは出力しない
- `CmsfContentProtection` は `ref_id` (`refID`) / `default_kids` (`defaultKID`) / `scheme` / `drm_system` (`drmSystem`) を持つ
  - `scheme` は `CmsfScheme` (`Cenc` / `Cbcs`)。CMSF-02 §5.2.1.3 Table 10 の許容値は `cenc` / `cbcs` だけであり、`cbc1` / `cens` は拒否する
  - 同じ `altGroup` を持つ switching set の track 群は、`contentProtectionRefIDs` が参照する `scheme` を揃えなければならない (§5.2.1.3)。full catalog の decode / encode と delta 適用後で検証し、異なる scheme が混在する場合は `InvalidCatalog` で拒否する
  - `defaultKID` は 1 要素以上を要求する (実装判断。要素が無い entry は既定の鍵を 1 つも示さず意味を持たないためである)
  - `refID` はカタログ内で一意でなければならない
- `CmsfDrmSystem` は `system_id` (`systemID`) / `la_url` (`laURL`) / `cert_url` (`certURL`) / `authz_url`
  (`authzURL`) / `pssh` / `robustness` を持つ。`laURL` / `certURL` / `authzURL` は `CmsfDrmUrl { url, kind }` で、
  JSON key `type` は Rust の予約語のためフィールド名を `kind` にしている (`MsfInitData` と同じ)。
  `robustness` (§5.2.1.4.6) は DRM システム固有の文字列であり、空文字列を含め値の制約を課さない
- 値の検証 (decode と完全カタログの encode の両方)
  - `defaultKID` の各要素と `systemID` は `8-4-4-4-12` の 16 進表記であること。大文字小文字は問わない
  - `pssh` は Base64 として decode できること
  - §5.2.1.4.5 の「ライセンス取得に PSSH データを要する DRM システム (e.g., Widevine, PlayReady) では `pssh` が SHOULD」は、仕様が名指しする Widevine (`edef8ba9-79d6-4ace-a3c8-27dcd51d21ed`) と PlayReady (`9a04f079-9840-4286-ab92-e65be0885f95`) の entry で `pssh` の欠落と空文字列を拒否する。他の DRM システム (FairPlay など) の `pssh` 欠落は受理する
  - `refID` と `drmSystem` の `URL` (`laURL` / `certURL` / `authzURL`) は空文字列でないこと (実装判断。空の ID は
    識別子として意味を持たず、空の URL は取得先を示さないためである)
  - §5.2.1.4.3 の「サーバー証明書を要する DRM (e.g., FairPlay Streaming) では `certURL` が REQUIRED」は、仕様が名指しする FairPlay (`CMSF_FAIRPLAY_SYSTEM_ID`) だけを検査する。他の DRM が証明書を要するかはカタログから判定できない
- `MsfTrack` と `MsfCloneTrack` に `content_protection_ref_ids: Option<Vec<String>>` (`contentProtectionRefIDs`) を持つ (§5.2.2)
  - key があること自体が Common Encryption で暗号化されていることを表すため、キーなしと空配列を区別する
  - cmaf / locmaf の track の空配列は拒否する (実装判断。暗号化されているのに参照先が無い状態は、ライセンスを取得する手がかりを持たない)
  - 各要素は root の `refID` に解決できなければならない。完全カタログの decode / encode と delta 適用後 (tracks と publishTracks の両方) に検証する
  - cmaf / locmaf 以外の track では解釈しない。decode では型・空配列・解決のいずれも検証せずに捨て、encode では値があれば拒否する。clone / update の断片では、packaging を明示して cmaf / locmaf 以外としたときだけ捨て、省略した断片は継承の解決後に判定する
  - cmaf では Common Encryption の signaling を `contentProtectionRefIDs` だけで行う。`encryptionScheme` は object-level 暗号化 (例: MoQ Secure Objects) のためのフィールドであり、Common Encryption の signaling に使ってはならない。両者は独立して併用でき、track が暗号化されていないと言えるのは両方が無いときだけである (§5.1)。ライブラリは両方を持つ track を拒否しない
- track-level の `contentProtections` は拒否する。§5.2.1 の "Content protection information MUST NOT be duplicated at the track level" による
  - 対象は `tracks` / `publishTracks`、delta の add、packaging を cmaf / locmaf と明示した clone / update、packaging を省略した clone / update である
  - packaging を省略した断片も断片の時点で拒否する。この key は本実装が理解する root field であり、MSF-02 §5 の MUST ignore とは衝突しない。継承の解決後まで key の存在を保持するには公開型にフィールドを足す必要があり、その用途がないためである
  - packaging を明示して cmaf / locmaf 以外とした track では、他の CMSF フィールドと同じく未知フィールドとして無視する
- delta update の root に `contentProtections` があるカタログは拒否する。§5.2.1 はこれを root field とし、MSF-02 §5.3 は delta update に他の Root Catalog fields を含めることを禁じている。delta は root の `contentProtections` を持てないため、適用後のカタログは基底カタログの `contentProtections` を `validate_after_delta` で再検証する
- `Debug` は `laURL` / `certURL` / `authzURL` の `url` と `pssh` の値を伏せ、バイト長だけを表示する。URL は認証トークンを含み得るためで、`connectionURI` / `trackBaseKey` / `authInfo` と同じ扱いである

#### moq-sub の受信側の判断

ライブラリは CENC の signaling を型として扱い、保護された track の購読可否は購読側が決める。moq-sub は次の判断をする。

- 保護された LOCMAF と cmaf の track を購読候補に含める。カタログの `contentProtectionRefIDs` と CMAF Header の
  `tenc.default_is_protected` の両方が保護を示す track だけを購読し、片方だけが保護を示す track と、
  `scheme` が `schm.scheme_type` と一致しない track は購読対象から外して英語の警告を 1 回出す。`scheme` の
  許容値は §5.2.1.3 の `cenc` / `cbcs` だけである。initRef が track-property を指す cmaf の track は、
  購読の確立後に Track Property の CMAF Header を解析して同じ保護判定を行う
- LOCMAF と cmaf の track で `encryptionScheme` がある場合は、object-level 暗号化を解除できないため購読対象から外して英語の警告を 1 回出す。平文として扱うのは `encryptionScheme` と `contentProtectionRefIDs` の両方が無いときだけである (§5.1)
- 保護された track は、`--clear-key` で一致する KID の鍵が渡されたときだけ復号して再生する。鍵が無い場合、LOCMAF はデコーダを生成せず、フレームも送出せず、購読と `--mp4` 録画だけを行い、cmaf は再生も録画もできないため購読せず次の候補へ進む
- ClearKey の判定は、カタログの `contentProtections` の `drmSystem.systemID` が `CMSF_CLEARKEY_SYSTEM_ID` (`e2719d58-a985-b3c9-781a-b030af78d30e`) であることで行う。PSSH box の Common SystemID (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) は ClearKey の判定に使わない (§5.4)
- CMAF Header の `pssh` の systemID が Common SystemID の場合は、カタログの `contentProtections` に同じ値が無くても警告しない。Common SystemID は特定の DRM システムの ID ではなく、任意の DRM システムが共通形式の PSSH を運ぶために使う (§5.4)
- 復号するときは、`senc` / `saiz` / `saio` から得た per-sample の `iv` / `subsamples` を使って復号してからデコーダへ渡す。`--mp4` 録画は復号せず、暗号化情報を fragmented MP4 の moof にそのまま書き、`tenc` と sample entry (`Encv` / `Enca`) は CMAF Header の stsd をそのまま使う
- `pssh` は CMAF Header のものだけを init segment に引き継ぐ。複数 track がある場合は box の bytes が同一のものだけを除いた和集合にする。カタログの `pssh` は Base64 文字列であり init segment の box と同一とは限らないため使わない
- 録画する track に保護されたものが含まれる場合だけ fragmented MP4 にし、含まれない場合は非 fragmented MP4 の
  経路を変えない。fragmented MP4 に載せられるのは CMAF Header の sample entry と per-sample の暗号化情報を
  持つ LOCMAF と cmaf の track であり、`loc` packaging の track は録画対象から外す。保護された cmaf の
  track も sample entry (`Encv` / `Enca`)、PSSH、sample の暗号化情報を保持して fragmented MP4 に録画される

#### moq-pub の送信側の判断

publisher は保護された CMAF 映像 / 音声 track の `contentProtections` entry を、入力の `pssh` と `tenc` から組み立てる。組み立ては moq-pub の DRM モジュールの関数が担い、track 種別に依存せず、`refID` の prefix だけを呼び出し側から受け取る。映像は `cp-`、音声は `cp-audio-` を渡し、1 つのカタログに両方の track が載っても `refID` が衝突しないようにする。

- 入力の `pssh` は `moov` 内のものだけを扱う。media segment のトップレベル / `moof` / `traf` の `pssh` は per-fragment の `pssh` として拒否する (LOCMAF-02 §13.2)
- `pssh` ごとに 1 entry を作り、正規化後の system ID が同じ場合は先頭だけを使う。`defaultKID` は `tenc.default_kid`、`scheme` は `schm.scheme_type` を写す
- ClearKey はカタログの `systemID` を `CMSF_CLEARKEY_SYSTEM_ID` (`e2719d58-a985-b3c9-781a-b030af78d30e`) に固定する
  (§5.2.1.4.1 Table 12 / §5.4)。合成する PSSH box には Common SystemID `CMSF_COMMON_SYSTEM_ID`
  (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) を使う。入力 PSSH の system ID が Common SystemID または ClearKey の
  system ID のときは、カタログの `systemID` を ClearKey の値に正規化する。`pssh` を持たない入力では
  `tenc.default_kid` から version 1、Common SystemID、KID リストの PSSH box を合成する。合成は
  `--drm-system clearkey` を指定したときだけで、`pssh` が無い保護 track を `widevine` で受けた場合と、
  `--drm-system` も `--drm-cert-url` も指定しない場合は英語のエラーにする。Widevine は入力の `pssh` を必須とする
  (§5.2.1.4.5)
- `--drm-la-url` を指定したときだけ `laURL` を `{ "url": ... }` で載せる。値は全購読者に配信されるためログとエラーメッセージに出さない。適用先は ClearKey / Widevine の entry だけであり、`--drm-system` が無いときは、映像と音声の entry を連結したうえで適用先が 1 システムに決まる場合だけ載せる。適用先が無い場合と、複数並ぶ場合は英語のエラーにする。FairPlay は `laURL` の適用先にせず、適用先のシステム数にも数えない
- FairPlay は `--drm-cert-url` を指定したときだけ entry を作る。§5.2.1.4.3 が `certURL` を REQUIRED とするため、入力の FairPlay の `pssh` を再エンコードして Base64 にした `pssh` を残し、`pssh` が無ければ `pssh` を持たない entry にする (§5.2.1.4.5)。`systemID` は Table 12 の値、`defaultKID` は `tenc.default_kid`、`scheme` は `schm.scheme_type` を写す
  - `certURL` は `{ "url": ... }` で、FairPlay の entry にだけ載せる。FairPlay 以外の entry には載せず、FairPlay の entry に `laURL` は載せない
  - `--drm-cert-url` は `--input-cmaf` 専用であり、映像 track にだけ適用する。`--input-cmaf-audio` 単独、`--input-mp4`、`--input-mp4-reencode`、入力の指定が無い場合は英語のエラーにする。`--input-cmaf` と `--input-cmaf-audio` を併用した場合は映像 track にだけ適用する
  - FairPlay の `pssh` があり `--drm-cert-url` が無い入力は英語のエラーにし、`--drm-cert-url` の指定を案内する。FairPlay は `--drm-system` の値にせず、`--drm-la-url` のシステム数にも数えない
- 映像と音声のどちらも保護されていない入力に DRM のオプション (`--drm-system` / `--drm-la-url` / `--drm-cert-url`) を指定した場合は、警告を 1 回出して無視する。§5.2.2 により暗号化されていない track に `contentProtectionRefIDs` を載せない。`--drm-cert-url` は映像 track にだけ適用するため、映像 track が保護されていなければ音声 track が保護されていても警告して無視する
- 音声 (`--input-cmaf-audio`) の保護 track も同じ規則で扱う。`enca` は `sinf` の `schm` と `schi.tenc` を持ち、`tenc.default_is_protected` が 1 であることを要求する。内側のコーデックは `sinf.frma` が示す `Opus` / `mp4a` に限る
- 映像と音声の両方が保護されている場合、root の `contentProtections` は両方の entry を連結したものになる。各 track は自分の entry だけを参照する。同じ DRM システムなら `--drm-la-url` を両方の entry に載せられるが、`--drm-system` を指定せずに 2 つ以上の ClearKey / Widevine のシステムが並ぶ場合は英語のエラーにする (FairPlay はシステム数に数えない)
- `--packaging locmaf` または `--packaging cmaf` と `--clear-key` を指定すると、live capture、`--input-mp4`、
  `--input-mp4-reencode` のサンプルを配信側で CENC 暗号化する。cmaf の chunk は `senc` / `saiz` / `saio` を
  `moof` の `traf` に持ち、sample entry を `encv` / `enca` に置き換え、init segment に ClearKey の PSSH を入れる。
  カタログには ClearKey の `contentProtections` と track の `contentProtectionRefIDs` を載せる
- cmaf の暗号化は `--stream-mapping group` / `object` の両方で動作する。`--input-cmaf` / `--input-cmaf-audio` は既にパッケージ済みの入力をパススルーするため `--clear-key` と併用できない。暗号化できるのは ClearKey だけで、映像は VP8 を除く H.264 / H.265 / AV1 / VP9、音声は full-sample 暗号化である

### SAP Type timeline (§3.8)

SAP Type timeline は Event Timeline の特別な形で、各 Object の SAP type と、SAP type に対応する media presentation time を通知する。

- eventType の定数 `CMSF_SAP_TYPE_EVENT_TYPE` (`"org.ietf.moq.cmsf.sap"`)。track の `packaging` は `eventtimeline` とし、`depends` に対象 media track 名ちょうど 1 要素を持たなければならない (§3.8.1 / §3.8.2)
- record 型 `CmsfSapTypeRecord { group_id, object_id, sap_type, time_ms }` と、次の双方向変換を持つ。どちらも違反は `InvalidCatalog` にする
  - `Vec<CmsfSapTypeRecord>::try_from(&MsfEventTimeline)`
  - `MsfEventTimeline::try_from(&[CmsfSapTypeRecord])`
- record の規則 (§3.8.1)
  - index は `L` (Location) だけを許す
  - `data` は 2 要素の整数配列とし、1 要素目を SAP type、2 要素目を media presentation time (ms 単位の floor) とする。整数値の JSON number (`2.0` など) は整数として受理する
  - SAP type 1〜3 のとき、2 要素目は T_SAP ([ISOBMFF] Annex I) である。SAP type 0 のときは Object 内の全 media sample の最も早い presentation time である (§3.8.1)
  - SAP type は 0〜3。Group の先頭 Object (Object ID 0、MSF-02 §6.2) では 1 か 2 を要求する
- index key は CMSF-02 §3.8.1 が大文字 `L` を MUST とする。小文字 `l` は受理しない
- eventType が `org.ietf.moq.cmsf.sap` の track は `depends` に対象 media track 名ちょうど 1 要素を MUST で持ち、ライブラリは完全カタログと depends を明示した clone / update の断片で検証する (§3.8.2)
- 圧縮された payload は `decode_event_timeline` で展開してから `MsfEventTimeline` に渡す。変換は timeline 単位で行い、バイト列からの decode は既存の関数に任せる
- publisher は各 Group の最初の Object に独立した timeline を置く SHOULD がある。2 番目以降の Object に増分更新を置いてもよい (MAY)。media track に `accessibleWindowTime` がある場合、窓の外の Object の record を含めない SHOULD がある (§3.8.3)
- 逐次適用の状態型 `CmsfSapTypeTimeline` を持つ。`apply_independent` / `apply_incremental` は payload だけを適用し、
  `apply_object` は timeline track の Object Location から適用する。`apply_object` は Object ID 0 を independent、
  2 番目以降を incremental として扱い、適用済みの最新 Group より前の Object と重複・逆順の Object は
  `CmsfSapTypeTimelineOutcome::Ignored` にし、成功時は `Replaced` / `IncrementalApplied` を返す。incremental の
  record は既存の最大 Location より後でなければならない。失敗時は record 列と適用済み Location を変更しない。
  `accessibleWindowTime` による record の除外は呼び出し側の責務である
- `msf::selection::select_event_timeline_track` は eventType と対象 media track 名から event timeline track を選び、
  `select_sap_type_timeline_track` は SAP Type timeline 用の wrapper である。`msf::catalog_builder::EventTimelineTrackParams` と
  `build_catalog_json_with_event_timelines` は event timeline track を含むカタログを組み立てる。SAP Type timeline では
  `event_type` に `CMSF_SAP_TYPE_EVENT_TYPE`、`depends` に対象 media track 名 1 要素を渡す
- `MSF_EVENT_TIMELINE_HEADER` Track property の accessor はあるが、ライブラリは header の内容を解釈しない。
  moq-pub も header を設定せず、moq-sub も読まない
- moq-pub は `--sap-timeline` で cmaf 映像の SAP Type timeline track を発行する。`--packaging cmaf` かつ映像有効時だけ
  受理し、`--input-cmaf` / `--input-cmaf-audio`、loc / locmaf、`--no-video` ではエラーになる。固定 track 名
  `sap-timeline` (映像 track 名が `sap-timeline` の場合は衝突エラー)、Track Alias 3 を使う。カタログには
  `packaging=eventtimeline`、`eventType=CMSF_SAP_TYPE_EVENT_TYPE`、`depends=[映像 track 名]`、`isLive=true` の
  track を追加する。映像・音声・カタログと合わせて 4 track になる (音声無効時は 3 track)。`--emsg-*`、`--clear-key`、
  `--stream-mapping group` / `object` と併用でき、カタログは
  `build_catalog_json_with_event_timelines_and_emsg` で emsg と同時に組み立てる
- moq-pub は cmaf 映像の各 Object と同じ Group ID / Object ID で timeline Object を 1 つ生成する。Object ID 0 は
  independent timeline で、その時点でアクセス可能な全 record を Location 昇順に載せる。Object ID 1 以降は
  incremental update で、その Object の record 1 件だけを載せる。record は Group 先頭 Object が SAP type 1、
  それ以降が SAP type 0、`time_ms` は Object の timestamp を track の timescale からミリ秒へ floor 換算した値である。
  履歴は `SapTimelineRecords` が保持し、media_cache の保持窓 (`cache_duration_ms`) と、指定があれば
  `accessibleWindowTime` の小さい方で窓外の record を捨てる。実装上の防御的上限として 16,384 件を超えたら
  古い record から捨てる。timeline Object は Subgroup ID 0 の 1 本の stream で送り、PUBLISH、受信 SUBSCRIBE、
  FETCH、FILL fetch、media_cache、shutdown、PUBLISH_DONE、GOAWAY migration (session / request) の経路に載せる。
  Track Properties は `MAX_CACHE_DURATION` を告知する。timeline track は暗号化対象外であり、`--clear-key` は映像・
  音声の cmaf Object だけを暗号化する
- moq-pub の SAP Type timeline は Group の途中で stream を開き直さない。GOAWAY migration 後は次の Group の先頭から
  再開する。session 全体の GOAWAY migration は配管を実装しているが SAP timeline 固有の session migration の実 stream
  テストは無く、request 単位の GOAWAY migration は実 stream テストで確認している
- moq-sub は映像 track を選んだあと、その track 名を `depends` に持つ SAP Type timeline track を
  `select_sap_type_timeline_track` で探して namespace を解決し、自動で SUBSCRIBE する。映像 track を選ばない場合は
  購読しない。timeline Object は Track Property と Object Property の `MSF_COMPRESSION` から解決した圧縮方式で
  `decode_event_timeline` で decode し、
  `CmsfSapTypeTimeline::apply_object` で適用する。成功時は `tracing::info!`、解析・検証失敗は警告、古い Group・重複・
  逆順は debug ログを出す。record 列は `SapTimelineState` に保持するが再生には使わず、公開 API やイベントチャネルは
  追加していない。`MSF_EVENT_TIMELINE_HEADER` は読まず、SAP timeline の datagram は無視し、明示 FETCH も発行しない
- SAP Type timeline でも Track Property と Object Property の `MSF_COMPRESSION` の併用は §12.1 の MUST NOT であり、
  Session が Malformed Track として購読を cancel する。未サポートの値を持つ Object の payload は処理しない
- moq-sub は timeline の購読に失敗しても、または `MSF_COMPRESSION` が不正でも、警告を出して SAP timeline なしで
  映像 / 音声の再生を続ける。移行時は record を保持したまま最後に受信した Location から再購読し、incremental を
  追加する。独立 timeline を受け取っていない空状態でも Object ID 1 以上の incremental を適用し、途中参加では購読前の
  timeline を取得しない

### cmaf packaging の配信 (§3.1 / §3.2 / §3.3 / §3.4 / §3.5 / §3.6 / §3.7.2 / §3.7.3 / §3.7.5)

moq-pub は `--packaging cmaf` で cmaf packaging の track を配信する。

- 1 sample = 1 CMAF chunk = 1 Object とし、各 Object は `moof` + `mdat` にする (§3.3)。live capture の Object は `moof` の前に `prft` を置く (「prft による壁時計の時刻」を参照)。1 chunk に複数の sample を入れないため、§3.3 の「at least one Movie Fragment Box (moof)」と「MUST contain a single track」を満たす。
- 映像は 1 GOP = 1 Group とし、Group はキーフレーム (SAP type 1 か 2) で始める (§3.4)。音声は 1 sample = 1 Group とする。
- 映像と音声は別の MOQT track にする (§3.2)。
- group mapping では、1 Group の全 Object を 1 Subgroup (Subgroup 0) に置く。object mapping では、1 Object を 1 Subgroup に置き、Subgroup ID を Object ID と一致させる (§3.5)。どちらも Subgroup の PROPERTIES ビットを 0 にして Object に Properties Length を載せない (MoQT-23 §11.3.1)。cmaf の Object は LOC のコンテナ形式ではないため LOC property を付けない (LOC-05 §2.2)。
- カタログには init segment (ftyp + moov) を `initDataList` の inline entry として載せ、`initRef` から参照する
  (§3.1)。cmaf は inline または track-property を指せるが、moq-pub は inline を使い、object-property の initRef は
  載せない。映像 track は `packagingMetadata` に `streamMapping` を明示し、音声 track は既定の group として
  `packagingMetadata` を載せない (§3.5 / §3.7.3)。
- `--stream-mapping` で `group` / `object` を選べる (既定は group)。`--packaging cmaf` と併用でき、object モードでは PUBLISH と受信 SUBSCRIBE の両方で 1 Object = 1 Subgroup (Subgroup ID = Object ID) として送る。音声は常に group で、datagram を使わず subgroup で送る。
- `--clear-key` を指定すると cmaf の映像 / 音声を ClearKey で暗号化して配信する。対象は live capture、
  `--input-mp4`、`--input-mp4-reencode` であり、`--input-cmaf` / `--input-cmaf-audio` はパススルーのため
  併用できない。cmaf chunk の `traf` に `senc` / `saiz` / `saio` を出力し、sample entry を `encv` / `enca`、
  init segment に ClearKey の PSSH、カタログに `contentProtections` と `contentProtectionRefIDs` を載せる。
  `--stream-mapping group` / `object` の両方で動作する
- `--emsg-scheme-uri` を指定すると、cmaf 映像のキーフレーム Object に Event Message box を 1 つ生成し、
  カタログの映像 track に `emsg` を宣言する (§3.7.5)。`--emsg-value` は省略でき、その場合 box の `value` は
  空、カタログの `value` は省略して任意の value に一致する宣言になる。`--emsg-data-base64` は `message_data` に
  なり、省略時は空である。box は version 1、絶対時刻 (track の timescale)、`event_duration` 0、`flags` 0、
  `id` は track 内で 0 から単調増加とする。chunk 内の順序は `emsg` → `prft` (live capture のみ) → `moof` →
  `mdat` である。`--emsg-scheme-uri` は `--input-cmaf` / `--input-cmaf-audio`、cmaf 以外の packaging、
  `--no-video` では指定できない
- `--sap-timeline` を指定すると、cmaf 映像の各 Object に対応する SAP Type timeline track を追加して配信する。
  詳細と制限は「SAP Type timeline」節を参照する
- multi-variant track switching は moq-pub / moq-sub が実装しない (§3.6)。`keyframeSpacing` は `msf::variant::validate_multi_variant_packaging` が正値と Group 内の Object 数一致を検証するが、altGroup 内の Object の media duration 一致は検証しない
- tfdt は live capture では capture の Unix epoch マイクロ秒 (timescale 1,000,000)、`--input-mp4` / `--input-mp4-reencode` では入力 track のメディア時刻 (入力 track の timescale) とする。track ごとに tfdt を逆行させない。live capture の chunk は tfdt を `media_time` とした `prft` を `moof` の前に置く (「prft による壁時計の時刻」を参照)。
- カタログは、配信する track の最初の sample が揃うまで送らない。初期化に必要な sample entry がその時点で決まるためである。それまでの sample は保持し、保持量が上限を超えたらメディアを公開せずにエラーにする。
- カタログの確定前に届いた SUBSCRIBE は処理し、メディアの FETCH には INVALID_RANGE を返す (MoQT-23 §3.2)。確定後も、完全カタログの初回送出が完了するまではメディアの Object を採番・送出しない。

### cmaf packaging の受信

moq-sub は cmaf packaging の映像 / 音声 track を購読し、デコードと `--mp4` 録画に載せる。受信側の判断は次のとおりである。

- Object の payload をトップレベルの box の境界で分割し、`moof` + `mdat` の組ごとに `Fmp4SegmentDemuxer` で sample を取り出す。1 Object に複数の CMAF Chunk を載せる publisher も受理する (§3.3)。
- `moof` の `traf` / `tfhd` の track_ID が init segment の media trak と一致することを、`MoofBox` を直接 decode して確かめる。
  `Fmp4SegmentDemuxer` は init segment で読み飛ばした track の `traf` をエラーにせず捨てるため、demux の結果だけでは
  「1 Object が単一の track だけを運ぶ」ことを確かめられない。`traf` が 0 個の `moof` は CMSF-02 §3.3 の MUST に反する
  ため拒否し、複数ある場合はすべての `track_ID` が一致することを要求する (ISO/IEC 14496-12 は同じ track の `traf` を
  複数置くことを認めている)。
- Group の先頭 Object の先頭 sample がキーフレームであることを確かめる (§3.4)。満たさない Object は破棄する。
- group mapping では 1 Group = 1 Subgroup (Subgroup 0) を受信する。group mapping で 1 Group を複数の Subgroup に
  分ける publisher には対応しない。moq-sub の group 経路は stream ごとに復号器を作るため、Subgroup をまたぐ参照が
  切れる。object mapping の映像では 1 Object = 1 Subgroup (Subgroup ID = Object ID) を受信し、Group 内の Subgroup の
  到着順を並べ替えて 1 つの復号器へ流す (§3.5)。cmaf の音声も group / object の両方を受信し、object では
  Group 内の Subgroup の到着順を Object ID 順に並べ替えて音声を配送する。途中参加で Object 0 が無い場合は、
  届いた Object を 20 ms の期限まで保留してから Object ID 順に流す。Group が切り替わったときは旧 Group の保留を
  先に流し、重複・stale の Object は破棄する。
- initData は inline の entry と track-property の entry の両方から CMAF Header を取り出す。track-property では
  購読の確立後に SUBSCRIBE_OK の Track Property (video は 0x0D、audio は 0x0F) から CMAF Header を取得し、
  保護判定 (`contentProtectionRefIDs` / `tenc` / `encryptionScheme`) と解像度の補完を行う。Track Property の
  欠落・不正、CMAF Header の不正、保護判定や解像度補完の失敗時は購読をキャンセルし、英語の警告を残して同じ
  カタログの次の候補へ進む。inline の cmaf は従来どおりカタログの initDataList から解決する
- 表示時刻は、`prft` を読んでいない track では sample の DTS を init segment の `mdhd` の timescale でマイクロ秒に換算したメディア時刻とする。catalog の `timescale` は使わない。`prft` を読んだ track では `prft` の対応で壁時計へ換算する (「prft による壁時計の時刻」を参照)。
- composition time offset (B フレーム) は対応範囲外である。0 でない sample を検出したら、その track を対応外にして以後の Object を破棄する。B フレームは CMSF の違反ではないため、session は閉じない。
- `streamMapping` は cmaf でも解釈し、`group` / `object` の両方を受信する。キーが無い場合は group とする (§3.5 / §3.7.3)。
- cmaf Object の `moof` より前の Event Message box (`emsg`) を `moq_codec::emsg` で解析し、出現順に保持する。
  1 つの組に複数の `emsg` を置ける。不正な box は警告して読み飛ばし、media の復号・録画・時刻付けは続ける。
  実際に配送する Object についてだけ `tracing::info!` で英語ログを出し、購読境界以下・重複・stale・復号順で
  skip した Object では出さない。対象は group / object モードの映像、group / object / datagram の音声、
  映像の FETCH 応答である。ログには track、Group ID、Object ID、`scheme_id_uri`、`value`、`timescale`、
  presentation time の種別 (`delta` / `absolute`) と値、`id`、`message_data_len` を含め、`message_data` の内容は
  出さない。公開 API のイベントチャネルは未実装であり、受信イベントはログでのみ観測できる。カタログの
  `emsg` によるイベントの絞り込みもしない
- `contentProtectionRefIDs` を持つ cmaf の track も購読候補にする。`--clear-key` に `tenc.default_KID` と一致する
  KID の鍵があり、scheme が `cenc` のときだけ sample を復号して再生する。ClearKey の判定はカタログの
  `contentProtections` の systemID が `CMSF_CLEARKEY_SYSTEM_ID` (`e2719d58-a985-b3c9-781a-b030af78d30e`) である
  ことで行い、PSSH の Common SystemID (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) では行わない (§5.4)。鍵が無い
  cmaf は再生も録画もできないため次の候補へ進む。保護された locmaf の track は鍵が無くても暗号化されたまま録画
  できるため候補に残す (§5.2.2 / §5.3)。
- LOCMAF と cmaf の track で `encryptionScheme` がある場合は、object-level 暗号化を解除できないため購読対象から外して英語の警告を 1 回出す。平文として扱うのは `encryptionScheme` と `contentProtectionRefIDs` の両方が無いときだけである (§5.1)。
- CMSF-02 §3.5 はこの版で cmaf Object の datagram 配送を定義しない。moq-sub は group mapping の cmaf 音声に
  ついて subgroup stream と datagram の両方を受信する。object mapping の cmaf 音声では、datagram を Subgroup
  stream の並べ替えに混ぜないため無視し、英語の警告を alias ごとに 1 回出す。映像の datagram には対応しない
- 保護された cmaf の track も fragmented MP4 に録画される。sample entry (`Encv` / `Enca`)、PSSH、
  sample の暗号化情報を保持する。cmaf の録画は保護 track を含む場合 fragmented MP4、含まない場合
  非 fragmented MP4 になる

### prft による壁時計の時刻 (§3.3 / ISO/IEC 14496-12 §8.16.5)

cmaf の `tfdt` は media time であり、それ自体には壁時計の情報が無い。moq-pub は live capture の cmaf の chunk に `prft` (Producer Reference Time Box) を 1 つ付け、media time と壁時計の対応を伝える。moq-sub はそれを読んで sample の時刻を壁時計へ換算し、LOC の壁時計の Timestamp と同じ時間軸へ載せる。

- 付ける対象は live capture の cmaf の chunk だけである。`--input-mp4` / `--input-mp4-reencode` の cmaf には付けない (`tfdt` が入力 track の media time であり、壁時計ではないため)。`--input-cmaf` / `--input-cmaf-audio` は LOCMAF であり、入力由来の `prft` をそのまま運ぶ (LOCMAF の時刻は media time のまま扱う)。
- `prft` は `moof` の直前に置く (ISO/IEC 14496-12:2022 §8.16.5.1)。`styp` / `sidx` がある場合はその後になる。
- 値は `tfdt` から決める。`reference_track_ID` は track の ID、`media_time` はその chunk の `tfdt` (version 1 の 64 bit)、`ntp_timestamp` は `tfdt` の Unix epoch マイクロ秒を RFC 5905 §6 の NTP 形式にした値、`flags` は 24 (「UTC 時刻が撮影体験の実時間と一貫した小さなずれに収まる」) である。`tfdt` を track ごとに逆行させないため、`prft` の対応も track ごとに逆行しない。
- 受信側は `flags` が 24 の `prft` だけを受理する。長さや version が構造に合わない `prft`、`reference_track_ID` が media trak と一致しない `prft` も不正として扱い、英語の debug ログを出して `prft` が無いものとして続ける (Object の破棄や track の対応外にはしない)。
- 受信側は track ごとに `(media_time, ntp_timestamp)` の対応を保持し、`prft` のない組は保持している対応で換算する。状態は `media_time` がより大きい `prft` でだけ更新するため、FETCH の応答や重複した古い Object で対応が戻らず、壁時計から media time に戻ることもない。換算式は `wall_us = ntp_us + (pts - media_time) × 1,000,000 / timescale` であり、除算は床関数、中間計算は 128 bit、結果は i64 に飽和させる。
- 録画は換算した壁時計ではなく、従来どおり sample の decode time と `mdhd` の timescale で media time として書く。
- MSF-02 §7 の Media Timeline track は使わない。Media Timeline はすでに publish された Group を記述する別の track であり、ライブの先頭の Object より後に届き得る。`prft` は Object payload の中で chunk ごとに対応を運ぶため、最初の Object から使える。Media Timeline との併用は範囲外である。

### 実装しない CMSF の項目

- ClearKey (§5.4) の `laURL` は SHOULD である。サーバーが EME ClearKey を実装しているかはカタログから判定できないため検証しない
- ClearKey (§5.4) の version 1 の PSSH は、PSSH box の version を読むのに ISO BMFF の解析が要るためコアでは検証しない。moq-pub は ClearKey の PSSH を version 1 で生成する
- §5.3 の protection scheme specific data (CMAF Header に `sinf` / `schm` / `schi` / `tenc` を含める MUST) は、CMAF Header が inline / track-property のどちらで運ばれても、コアでは同じ理由で検証しない。moq-sub の受信側は CMAF Header を解析して検証する
- SAP Type timeline (§3.8) は moq-pub の `--sap-timeline` による発行と moq-sub による自動購読まで実装するが、受信した
  record は再生・表示に使わず、公開 API やイベントチャネルへも出さない。`MSF_EVENT_TIMELINE_HEADER` の内容は
  ライブラリが解釈しない。`accessibleWindowTime` の窓による record 除外は moq-pub の `SapTimelineRecords` が行い、
  ライブラリの `CmsfSapTypeTimeline` は行わない
- `emsg` (§3.7.5) はカタログの track フィールド、`CmsfEmsg::matches`、Event Message box の codec を実装する。
  moq-pub は cmaf 映像のキーフレーム Object にだけ Event Message box を生成し、音声の Object や任意のイベントには
  対応しない。moq-sub は受信した Event Message box をログに出すだけで、利用者向けのイベントチャネル API を
  持たない
- multi-variant track switching (§3.6) は `msf::variant` の検証と switch point 判定があるが、moq-pub / moq-sub は
  multi-variant の配信・切替を実装しない。`validate_multi_variant_packaging` は `keyframeSpacing` > 0 と各 Group の
  Object 数 = `keyframeSpacing` を入力メタデータから検証する。altGroup 内の全 Object の media duration 一致は、
  入力メタデータにも catalog にも Object の media duration が無いため検証しない
- cmaf / locmaf の track で `encryptionScheme` がある場合は、moq-sub が object-level 暗号化を解除できないため
  購読対象から外す。平文として扱うのは `encryptionScheme` と `contentProtectionRefIDs` の両方が無いときだけである
  (§5.1)。moq-pub は `encryptionScheme` を出力せず、ClearKey による Common Encryption だけに対応する
- ClearKey は試験と開発の用途に限り、商用の content protection には使わない (§8)

### ライブラリが検証しない CMSF の規則

次の規則はカタログから判定できないため、ライブラリでは検証しない。

- §3.1 の CMAF Header が track の寿命の間変わらないこと、および publisher が MSF-02 §12.2 の Track property を送ること
- §3.2 の switching set：altGroup を共有し、Group 番号を media time で揃えること。altGroup 内の streamMapping と content protection scheme の一致は別途検証する
- §3.3 の Object Packaging：Object が moof と mdat を持ち、単一 track であること
- §3.4 の Group Packaging：Group が SAP type 1 か 2 で始まり、Group 境界が CMAF Fragment 境界に揃うこと
- §3.5 の group mapping で Subgroup 0 に置く SHOULD、object mapping で Subgroup ID を Object ID と一致させること、mapping ごとに altGroup を分けること
- §3.6 の altGroup 内の Object の media duration の一致 (Object 数と `keyframeSpacing` の一致は `validate_multi_variant_packaging` が入力メタデータから検証する)
- §3.8.1 の T_SAP の値の正しさ、§3.8.3 の更新規則のうち `accessibleWindowTime` の窓による record 除外
  (更新規則の逐次適用は `CmsfSapTypeTimeline` が担い、moq-sub が受信時に適用する。moq-pub の `SapTimelineRecords` は record 除外を行う)
- §5.1 の `encryptionScheme` が Common Encryption の signaling に使われていないこと

## LOCMAF

[draft-einarsson-moq-locmaf-02](https://datatracker.ietf.org/doc/html/draft-einarsson-moq-locmaf-02) への対応状況である。
LOCMAF は Informational な individual draft であり、CMAF chunk の moof ヘッダを小さな tagged field に変え、
mdat payload を MOQT Object の payload として運ぶ低遅延向けの packaging である。
CMSF カタログでは packaging 値 `locmaf` で通知する (§5)。

### カタログ (§5)

- `MsfPackaging::Locmaf` (`"locmaf"`) は CMSF カタログ専用の packaging 値であり、素の MSF カタログでは使わない (§5)
- track は `"packaging": "locmaf"` と `"packagingMetadata": "version=0.4"` を持つ。ライブラリはカタログの version から CMSF かどうかを判定できないため、「素の MSF カタログでは使わない」ことは検証しない。`version` キーは全 role で必須であり、LOCMAF-02 が定める version は `0.4` である。ライブラリの `LOCMAF_VERSION` は `"0.4"` である
- 受信側は、未対応の version、または `version` キーを持たない locmaf の track を購読してはならない (MUST NOT)。同じ source を別の packaging でも提供している場合は、そちらを選んでもよい (MAY)
- `MsfTrack::locmaf_version()` は packaging が locmaf のときだけ `version` の値を返す。decode は version の有無や値でカタログを拒否しない。encode は完全カタログと delta の add で version キーを持たない locmaf の track を `InvalidCatalog` にし、clone / update の断片では `packaging` と `packagingMetadata` の両方を明示した場合だけ検査する。購読可否の判定は受信側のアプリケーションの責務である
- `initRef` は全 role で必須であり、参照先の `initDataList` entry の type は問わず、`inline` が一般的である (§5, §6)。カタログの検証は type を問わないが、`select_track` とサンプルは CMAF Header を `inline` の Base64 からしか取り出せないため `inline` だけに対応する
- ライブラリは locmaf の track に initRef を要求し、参照先を検証するが、CMAF Header の中身は検証しない。検証の詳細は CMSF 節の「cmaf / locmaf の track の initRef」を参照する
- LOCMAF は `streamMapping` を定義しない (§5)。ライブラリは locmaf の track に `streamMapping` を要求せず、購読の可否にも使わない
- DRM は CMSF の `contentProtections` / `contentProtectionRefIDs` で通知し、LOCMAF は catalog フィールドを追加しない (§5)
- `msf::selection::select_track_candidates` は未対応の version を持つか `inline` 以外の `initRef` を持つ locmaf の track を候補から外し、条件を満たす track をカタログ順に返す。`select_track` はその先頭を返す。`is_locmaf_packaging` は version 一致、`locmaf_init_ref_is_inline` は inline 参照かを判定する
- 初期化や保護の判定で使えない track は呼び出し側の moq-sub が飛ばして次の候補へ進む

### Group / Object (§3, §7, §9)

- 1 MOQT group = 1 CMAF segment、1 MOQT Object = 1 CMAF chunk である。group の境界は random access point に揃える
- 1 group の全 Object を単一の subgroup に載せなければならない (MUST)。Datagram Delivery Mode を使ってはならない (MUST NOT)
- group の最初の moof を持つ Object は full header でなければならない (MUST)。その Object より前に置けるのは rawBoxes Object だけである
- Object の欠落 (Object ID の飛び、subgroup stream の reset) を検出したら、以降の delta を適用してはならない (MUST NOT)。次の full chunk、次の rawBoxes Object、または次の group から再開する。欠落の検出と state の reset は session / application の責務である
- Object の形は 2 つある。moof を持つ形は `genBox* → locmafHeader → mdat raw payload`、もう 1 つは Object 全体が単一の rawBoxes 要素になる形である (§7)
- element_type は 1 = genBox、2 = locmafFullHeader、3 = locmafDeltaHeader、4 = rawBoxes である (§7.1 Table 2)。full と delta の区別は element_type だけで行い、Object の位置から推測してはならない
- 未知の先頭 element_type は malformed として拒否する。未知の要素は自己区切りではないため読み飛ばせない。rawBoxes が先頭以外に現れる Object は拒否する。header の property block より後ろのバイト列は mdat payload として扱う (§7.1)。仕様 §7.1 は header の後に genBox が続く Object を malformed とするが、mdat payload は任意バイト列であり、実装は header 以降を mdat payload として扱うため genBox の混入を検出しない
- rawBoxes Object は in-group の delta state を reset する (§9.3)。直後の moof を持つ Object は full header でなければならない
- sample を持たない event-only track の full header は、`trunSampleCount = 0`、`tfdtBaseMediaDecodeTime`、対象 chunk の `emsg` genBox、空の mdat payload で表す (§14)
- field ID は LOC-05 の Properties ではなく、LOCMAF-02 §10 が独自に定める (§7.3)。偶奇の framing だけを LOC と共有する。未知の field ID は偶奇の framing で読み飛ばし、同じ field ID の重複は拒否する

### CMAF Header (§6)

- CMAF Header (ftyp + moov) は initDataList の entry で運び、track の initRef から参照する。moov は単一の trak を持たなければならない (§4.1, §6)
- コアの `shiguredo_moqt` は ISO BMFF に依存しないため、CMAF Header の解析は呼び出し側が行い、track_ID / timescale / trex / tenc / hdlr / elst から `LocmafTrackDefaults` を組み立てる

### CENC (§10.4, §13, §15.8)

- `senc` の per-sample IV と subsample map は locmafHeader の field 9 / 11 / 13 / 15 / 16 で運ぶ (§13.2)
- `saiz` / `saio` は運ばず、受信側が再構成する (§13.2, §15.8)
- `tenc` は CMAF Header にそのまま入る (§13.2)。保護スキームは `tenc` の default_isProtected と `schm.scheme_type` で示す (§13.1)
- `sgpd` / `sbgp` による KID 変更、per-fragment の `pssh`、`subs` は対象外であり、これらを要する source は素の CMAF packaging を使わなければならない (MUST, §13.2)
- 保護されていない track が CENC の field を持つ chunk は拒否し (§10.4)、`aux_size` が 255 を超える chunk も拒否する (§15.8)

### 正規化再構成 (§15)

- 同じ effective 値、genBox 列、mdat payload、CMAF Header からは、byte 単位で同一の CMAF chunk を再構成できなければならない (§15)。`LocmafChunk::reconstruct` がこの正規形を返す
- 再構成順は genBox* → moof → mdat で、moof の中は mfhd → traf、traf の中は tfhd → tfdt → trun (CENC metadata がある場合は続けて saiz → saio → senc) である (§15.2)。`tfhd` の flag、`trun` の version、`data_offset`、`mdat` のヘッダ、`saio` の offset は §15.4〜§15.8 のとおりに固定する
- 受信側は、full header のリストを trunSampleCount から、delta header のリストを参照状態の trunSampleCount と sencSubsampleCount の合計から、要素を確保する前に境界する (§10.3, §18)。full header のリストは decode 時に、delta header のリストは apply 時に復号する
- rawBoxes Object の正規形は運ばれた box の bytes そのものである (§9.4, §15)。再構成した box の ISO BMFF 構造の検証は呼び出し側の責務である (§18)

### API の使い方

- 受信側は `LocmafGroupState::new(track_defaults)` → `LocmafObject::decode` → `LocmafGroupState::apply` → `LocmafChunk::reconstruct` の順に使う。`LocmafGroupState::reset` は group の開始時と Object 欠落時に呼ぶ。rawBoxes Object は `raw_boxes()` の bytes をそのまま CMAF chunk として使う
- 送信側は `LocmafGroupState::encode_full` / `encode_delta` で `LocmafObject` を作り、`LocmafObject::encode` で Object のバイト列にする。`has_reference` が偽のとき `encode_delta` は `LocmafError::DeltaWithoutReference` を返す
- BMDT の導出と合わない chunk では `encode_delta` が `LocmafError::ChunkMismatch` を返すため、full header に切り替える。rawBoxes は `LocmafObject::new_raw_boxes` で作る
- frame interface 用に `LocmafChunk::sample_byte_range` / `sample_duration_at` / `sample_flags_at` / `sample_composition_time_offset` / `sample_initialization_vector` / `sample_subsample_range` がある (§16)
- 全 sample を順に扱う場合は `sample_byte_ranges` / `sample_subsample_ranges` の iterator を使う (個別 accessor は index に比例するコストを持つ)
- 型は `shiguredo_moqt::locmaf` から import する (`LOCMAF_VERSION` / `LocmafObject` / `LocmafGroupState` / `LocmafChunk` / `LocmafTrackDefaults` / `LocmafError` など)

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
  - Catalog Header の `version` は `CATALOG_FORMAT_VERSION` (= 1) だけを受理し、decode と encode の両方で他の version を `InvalidMsfPayload` として拒否する (§5.3: "Version: The catalog format version. This document defines version 1.")。現行仕様が version 1 だけを定義するため未対応 version を拒否する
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
- publishTracks への配置、role の MUST ペア検証、example への統合は未対応。MOQLOG-04 §5.2 の
  End of Group Object Status / 単一 Subgroup 0 / Datagram 禁止、§5.4 の Track Properties、
  MOQMETRICS-03 §5.3 の catalog group 先行 / §5.4 の Prior Object ID Gap / End of Group も未実装
- Track Namespace / Track Name / payload / Group / Object 規則は MOQLOG-04 / MOQMETRICS-03 を
  一次資料とし、MSF-02 §9.1 / §9.3 / §10.1 / §10.3 / §5.6.17 の食い違う記述は使わない。

## Timeline

- Media Timeline (`[[pts_ms, [group_id, object_id], wallclock_ms], ...]` 形式)。pts_ms は i64 の整数ミリ秒 (負値を許す) で非降順、`validate_media_timeline_format` が template 属性との併用を拒否する。`2002.0` / `2.002e3` のような整数値表現は受理し、`2002.5` は拒否する。encode は整数リテラルに正規化する
- Event Timeline (`{T / L / M + data}` 形式、`data` は任意の JSON 値の生バイト列)。record 間で
  index reference type (T / L / M) が混在する場合は decode と encode で拒否する (§8.2 の SHOULD)。
  index が M (MediaPtsMs) の場合、track の depends が catalog 内の Media Timeline track (track name または renderGroup) を参照することを `validate_event_timeline_depends_for_track` で検証する (§8.3)。T (wallclock) / L (Location) は Media Timeline track を参照しないため depends を要求しない。
  header data は MSF_EVENT_TIMELINE_HEADER (0x7B) Track property で運び、track の寿命を通じて不変である。
  `TrackProperties::event_timeline_header` で取得し、`MsfEventTimeline::decode_with_header` は
  header を解釈せず entry 列だけを decode する
- Gzip 圧縮と signal に基づく展開 (`msf::MsfCompression` / `encode_media_timeline` 等)
  - Timeline の encode / decode 関数は `MsfCompression` を引数に取る。これは MSF_COMPRESSION property (0x78) の値であり、`Gzip` のときだけ gzip 圧縮 / 展開する
  - property が無い場合 (`MsfCompression::None`) は payload を非圧縮として扱い、gzip の magic byte があっても自動展開しない (draft-ietf-moq-msf-02 §12.1.1)

## ライブラリが提供する構築と選択

- `msf::catalog_builder` が publisher 側のカタログ組み立て (`build_catalog_json`) を持つ。サンプル側は送信だけを行う
- `msf::receiver::MsfCatalogReceiver` が受信したカタログ Object の適用状態を持つ。Group / Object の配置規則と Location の重複・逆戻りの判定を 1 箇所に閉じる
  - `MsfCatalogReceiver::apply` は `MsfCatalogObject` を所有権で受け取り、カタログ全体を複製せずに適用する。呼び出し側が Object を再利用する場合は必要に応じて複製を渡す
- `msf::selection` が loc / locmaf / cmaf の packaging、予約 role、namespace 継承、renderGroup と targetLatency の規則を持つ。保護された cmaf (`contentProtectionRefIDs` を持つ track) も候補に含め、復号できるかどうかは呼び出し側が判定する
- `msf::delivery_order` が受信した音声 / 映像 Object の配送順と購読境界の判定を持つ。`AudioDeliveryOrder` は重複、購読境界以下、送出済みの位置と TIMESTAMP からの古い音声 Object を、`VideoDeliveryOrder` は購読境界以下を判定する。どちらも時計と I/O を持たない状態機械である
- `msf::variant` が §4.3 の packaging 検証と §6.3 の switch point 判定を持つ
- `msf::group` が GOP の境界 (`NEW_GROUP_REQUEST` を含む) と Group ID の採番規則を持つ

## URI

- MSF URI / fragment のパース (`msf::uri`)
  - `parse_msf_uri` / `parse_msf_fragment`
  - authority / path / query は RFC 3986 の構文で検証し、authority の userinfo は拒否する
  - 空の query (`?` の直後が空) は `parse_msf_uri` / `validate_moqt_endpoint_uri` / `moqt_uri::parse_url` で拒否する (§11.1: "If the query is absent, the ? separator MUST be omitted.")。SETUP の PATH option は RFC 3986 の規則のまま空の query を受理する
  - track-identifier の Track Name は 1 バイト以上を必須とする (draft-ietf-moq-transport-23 §2.4.1)
  - track name のパーセントエンコーディングは、MSF §11.1.2 の MUST (a-z / A-Z / 0-9 / _ 以外を
    `.` + 小文字 hex にエスケープ) と §11.1 ABNF (生 pchar を許す) が食い違う。実装は ABNF 側の
    生 pchar を受理する (`parse_name_with_percent_encoding`)
  - 予約パラメータ (`connection` / `wallclock-range` / `mediatime-range` / `location-range` / `cat`) の値型アクセサ
    - `wallclock-range` / `mediatime-range` / `location-range` は
      `wallclock_range_union` / `mediatime_range_union` / `location_range_union` で
      同一 URL 内の複数範囲を union できる (§11.1.1)
- カタログの変数置換 (`msf::resolve_catalog_variables`)
  - JSON の文字列リテラルの内側 (catalog field value) だけを置換する
  - 文字列の外、オブジェクトのキー、JSON エスケープの `\u0025` に現れる `%` は拒否する (§5.4.1)
  - `MsfCatalogDocument::encode` / `decode` 単体でも、変数参照でない `%` を `InvalidCatalog` で拒否する
  - `MsfCatalogDocument::decode_with_variables` は圧縮展開の後に変数置換してから decode する
  - moq-sub は `MsfCatalogObject::decode_with_object_properties` / `decode_with_compression` 経由で `decode_with_variables` を使い、その session の URL の fragment を渡す
  - fragment は `#` 以降全体 (`msf:` を含む) を渡し、無い場合は空文字列を渡す。percent-decode は行わない
  - 置換後の出力が展開後サイズと同じ 16 MiB の上限を超える場合は拒否する

## 未対応

- §9 / §10 (Log / Metrics track)：payload codec (`msf::log` / `msf::metrics`) は実装済み。
  publishTracks への配置、role の MUST ペア検証、example への統合は未実装。MOQLOG-04 §5.2 の
  End of Group Object Status / 単一 Subgroup 0 / Datagram 禁止、§5.4 の Track Properties、
  MOQMETRICS-03 §5.3 の catalog group 先行 / §5.4 の Prior Object ID Gap / End of Group も未実装
- §4.4 (Content protection and encryption)：catalog の signaling と、ライブ LOCMAF / cmaf の ClearKey / CENC による暗号化 (moq-pub) と復号 (moq-sub) を実装済みである。moq-pub の cmaf 暗号化は ClearKey 限定で、映像は VP8 を除く H.264 / H.265 / AV1 / VP9、音声は full-sample である。未実装なのは `cbcs`、VP8 の暗号化、ブラウザ EME、ライセンスサーバーである
