//! 入力 CMAF の CENC 情報からカタログの Content Protection を組み立てる
//!
//! draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections) / §5.2.2 (Content Protection
//! Reference IDs): publisher はカタログ root の `contentProtections` に DRM システムごとの
//! entry を載せ、保護された track の `contentProtectionRefIDs` から参照する。`pssh` は
//! §5.2.1.4.5 の Base64 の PSSH box であり、Widevine のように初期化データを必要とする DRM
//! システムでは SHOULD で載せる。
//!
//! ClearKey は §5.4 のとおり、カタログの `drmSystem.systemID` を DASH-IF Clear Key の
//! `e2719d58-a985-b3c9-781a-b030af78d30e` に固定する。PSSH box には W3C Common SystemID
//! `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` を使う。この 2 つは別物であり、混同しない。
//! `laURL` と version 1 の KID リストを持つ `pssh` を SHOULD で持つ。pssh を省略した
//! 入力でも `tenc.default_kid` から PSSH box を合成できるため、`--drm-system clearkey` を
//! 指定したときだけ合成する。
//!
//! FairPlay は §5.2.1.4.3 で `certURL` を REQUIRED とする。`certURL` は入力の `pssh` から
//! 得られないため、`--drm-cert-url` が指定されたときだけ FairPlay の entry を組み立てる。
//! FairPlay の `pssh` は §5.2.1.4.5 で Optional であり、pssh を持たない entry も作れる。
//!
//! 組み立ては映像 / 音声の track 種別に依存させない。`ref_id_prefix` だけを呼び出し側が
//! 決め、映像と音声で `refID` が衝突しないようにする。

use base64ct::{Base64, Encoding};
use shiguredo_moqt::locmaf::LocmafTencDefaults;
use shiguredo_moqt::msf::{CmsfContentProtection, CmsfDrmSystem, CmsfDrmUrl, CmsfScheme};

use crate::cli::DrmSystem;
use shiguredo_mp4::Encode;
use shiguredo_mp4::boxes::PsshBox;

use crate::error::{Error, Result};

/// ClearKey の DRM system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4)
///
/// §5.4 はカタログの `drmSystem.systemID` を DASH-IF Clear Key のこの値に MUST で固定する。
/// PSSH box に載せる [`COMMON_SYSTEM_ID`] とは別の値である。
const CLEARKEY_SYSTEM_ID: [u8; 16] = [
    0xe2, 0x71, 0x9d, 0x58, 0xa9, 0x85, 0xb3, 0xc9, 0x78, 0x1a, 0xb0, 0x30, 0xaf, 0x78, 0xd3, 0x0e,
];

/// ClearKey の PSSH box に載せる W3C Common SystemID
/// (draft-ietf-moq-cmsf-02 §5.4 (ClearKey content protection))
///
/// PSSH 形式を識別する値であり、ClearKey という DRM システムの ID ではない。
const COMMON_SYSTEM_ID: [u8; 16] = [
    0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb, 0x4b,
];

/// Widevine の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
const WIDEVINE_SYSTEM_ID: [u8; 16] = [
    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21, 0xed,
];

/// FairPlay の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
const FAIRPLAY_SYSTEM_ID: [u8; 16] = [
    0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96, 0x8c, 0xa2,
];

impl DrmSystem {
    /// カタログの `drmSystem.systemID` に載せる CMSF の system ID のバイト列を返す
    ///
    /// ClearKey は §5.4 の MUST、Widevine は §5.2.1.4.1 Table 12 の値である。
    fn system_id(self) -> [u8; 16] {
        match self {
            Self::ClearKey => CLEARKEY_SYSTEM_ID,
            Self::Widevine => WIDEVINE_SYSTEM_ID,
        }
    }

    /// オプションとエラーメッセージに使う名前を返す
    fn name(self) -> &'static str {
        match self {
            Self::ClearKey => "clearkey",
            Self::Widevine => "widevine",
        }
    }
}

/// 入力 PSSH box の `system_id` を、カタログの `drmSystem.systemID` へ写す
///
/// draft-ietf-moq-cmsf-02 §5.4: ClearKey の PSSH box は W3C Common SystemID
/// (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) を持つが、カタログの `systemID` は
/// DASH-IF Clear Key の `e2719d58-a985-b3c9-781a-b030af78d30e` である。入力の PSSH が
/// Common SystemID を持つ場合も、カタログには ClearKey の DRM systemID を載せる。
fn catalog_drm_system_id_for_pssh(pssh_system_id: &[u8; 16]) -> [u8; 16] {
    if *pssh_system_id == COMMON_SYSTEM_ID || *pssh_system_id == CLEARKEY_SYSTEM_ID {
        CLEARKEY_SYSTEM_ID
    } else {
        *pssh_system_id
    }
}

/// 入力 CMAF に適用する DRM の設定
///
/// `--drm-la-url` と `--drm-cert-url` の値はカタログとして全購読者に配信され、認証トークンを
/// 含み得る。値を伏せた `Debug` を書くより、この型をログに出さない方針にしている。
#[derive(Clone, Copy, Default)]
pub(crate) struct DrmOptions<'a> {
    /// 入力の DRM システム (`--drm-system` の指定)
    pub(crate) system: Option<DrmSystem>,
    /// カタログの `laURL` に載せる URL (`--drm-la-url` の指定)
    pub(crate) la_url: Option<&'a str>,
    /// カタログの FairPlay の `certURL` に載せる URL (`--drm-cert-url` の指定)
    pub(crate) cert_url: Option<&'a str>,
}

impl DrmOptions<'_> {
    /// `--drm-system` / `--drm-la-url` / `--drm-cert-url` が指定されたか
    fn is_specified(&self) -> bool {
        self.system.is_some() || self.la_url.is_some() || self.cert_url.is_some()
    }
}

/// Content Protection の組み立て結果
///
/// 保護されていない track でも呼べるよう、警告ではなくフラグを返す。
#[derive(Debug)]
pub(crate) struct ContentProtectionOutcome {
    /// カタログ root に載せる entry
    pub(crate) content_protections: Vec<CmsfContentProtection>,
    /// track に載せる `contentProtectionRefIDs`
    pub(crate) content_protection_ref_ids: Option<Vec<String>>,
    /// 保護されていない track に DRM オプションが指定されたか
    ///
    /// 映像と音声の両方を走査した後に 1 回だけ警告するため、呼び出し側へ返す。
    pub(crate) ignored_options: bool,
}

/// `tenc` と `pssh` からカタログの Content Protection を組み立てる
///
/// 戻り値 [`ContentProtectionOutcome`] は root の `contentProtections`、track の
/// `contentProtectionRefIDs`、DRM オプションを無視したかを持つ。
/// 保護されていない track では両方を作らない (draft-ietf-moq-cmsf-02 §5.2.2 は
/// 暗号化されていない track に `contentProtectionRefIDs` を載せてはならない)。
///
/// `pssh` ごとに 1 つの entry を作り、同じ system ID の `pssh` が複数ある場合は先頭を使う。
/// `refID` は `{ref_id_prefix}{index}` であり、entry の並び順に払い出す。
///
/// `--drm-cert-url` が指定されたときは FairPlay の entry を必ず 1 つ作る。FairPlay の
/// `pssh` が入力にある場合はその entry に `certURL` を載せ、無い場合は `pssh` を持たない
/// entry を追加する (§5.2.1.4.5 は FairPlay の `pssh` を Optional とする)。
///
/// # Errors
///
/// - 保護された track の保護スキームが `cenc` / `cbcs` 以外
/// - FairPlay の `pssh` を持つ入力に `--drm-cert-url` が無い
/// - `pssh` が無く、ClearKey として合成できない (`--drm-system` が `widevine`、または
///   `--drm-system` も `--drm-cert-url` も無い)
/// - `--drm-system` で選んだシステムの `pssh` が無い
/// - `--drm-la-url` を 1 つのシステムに決められない (track の中で ClearKey / Widevine が
///   複数)。適用先が無い場合は、連結後の [`concatenate_content_protections`] が決める
/// - PSSH box をエンコードできない
pub(crate) fn build_content_protections(
    tenc: Option<&LocmafTencDefaults>,
    pssh_boxes: &[PsshBox],
    options: DrmOptions<'_>,
    ref_id_prefix: &str,
) -> Result<ContentProtectionOutcome> {
    let Some(tenc) = tenc.filter(|tenc| tenc.default_is_protected) else {
        // 保護されていない track は Content Protection を持たない。pssh を持つ平文の入力も
        // 従来の平文経路を変えないため無視する。DRM オプションを指定されていても、track が
        // 保護されていない以上は通知する entry が無い。警告は呼び出し側が、すべての track を
        // 見たうえで 1 回だけ出す (映像と音声で二重に警告しないため)
        return Ok(ContentProtectionOutcome {
            content_protections: Vec::new(),
            content_protection_ref_ids: None,
            ignored_options: options.is_specified(),
        });
    };
    let scheme = cmsf_scheme(tenc)?;
    // draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): FairPlay は certURL が REQUIRED
    // であり、入力の pssh からは得られない。指定が無ければ通知できないため、英語のエラーで
    // --drm-cert-url の指定を促す
    if options.cert_url.is_none()
        && let Some(pssh_box) = pssh_boxes
            .iter()
            .find(|pssh_box| pssh_box.system_id == FAIRPLAY_SYSTEM_ID)
    {
        return Err(Error::Other(format!(
            "CMAF Header signals FairPlay (system ID {}); FairPlay requires a certificate URL (--drm-cert-url applies to the --input-cmaf video track)",
            uuid_string(&pssh_box.system_id)
        )));
    }
    if pssh_boxes.is_empty() {
        return build_content_protection_without_pssh(tenc, scheme, options, ref_id_prefix);
    }

    let default_kid = uuid_string(&tenc.default_kid);
    let mut system_ids: Vec<[u8; 16]> = Vec::new();
    let mut entries = Vec::new();
    for pssh_box in pssh_boxes {
        // 入力 PSSH の system_id は、カタログの DRM systemID に写してから重複判定と
        // エントリの組み立てに使う。ClearKey の PSSH が Common SystemID を持っていても、
        // カタログの systemID は DASH-IF Clear Key の値になる (§5.2.1.4.1 / §5.4)。
        let catalog_system_id = catalog_drm_system_id_for_pssh(&pssh_box.system_id);
        if system_ids.contains(&catalog_system_id) {
            tracing::warn!(
                "Ignoring a duplicate pssh box for DRM system {}; the first box is used",
                uuid_string(&catalog_system_id)
            );
            continue;
        }
        system_ids.push(catalog_system_id);
        // FairPlay の entry にだけ certURL を載せる (§5.2.1.4.3)。他の systemID の entry には
        // certURL を要求されないため載せない
        let cert_url = if catalog_system_id == FAIRPLAY_SYSTEM_ID {
            options.cert_url.map(drm_url)
        } else {
            None
        };
        entries.push(CmsfContentProtection {
            ref_id: format!("{ref_id_prefix}{}", entries.len()),
            default_kids: vec![default_kid.clone()],
            scheme,
            drm_system: CmsfDrmSystem {
                system_id: uuid_string(&catalog_system_id),
                // laURL は下で 1 つのシステムにだけ載せる
                la_url: None,
                cert_url,
                authz_url: None,
                pssh: Some(pssh_base64(pssh_box)?),
                robustness: None,
            },
        });
    }

    if let Some(system) = options.system
        && !system_ids.contains(&system.system_id())
    {
        return Err(Error::Other(format!(
            "the input has no pssh box for the DRM system given by --drm-system ({}); the selected DRM system must be signaled by the input",
            system.name()
        )));
    }
    // FairPlay の pssh が無い入力でも、--drm-cert-url は FairPlay の宣言として扱う。
    // §5.2.1.4.5 は FairPlay の pssh を Optional とするため、certURL だけで通知できる
    if options.cert_url.is_some() && !system_ids.contains(&FAIRPLAY_SYSTEM_ID) {
        entries.push(CmsfContentProtection {
            ref_id: format!("{ref_id_prefix}{}", entries.len()),
            default_kids: vec![default_kid],
            scheme,
            drm_system: CmsfDrmSystem {
                system_id: uuid_string(&FAIRPLAY_SYSTEM_ID),
                la_url: None,
                cert_url: options.cert_url.map(drm_url),
                authz_url: None,
                pssh: None,
                robustness: None,
            },
        });
    }
    // laURL は track 単位で 1 つのシステムに決まる場合だけ載せる。適用先が無い場合は、
    // もう一方の track の entry と連結した後に決まるため、ここではエラーにしない
    assign_track_la_url(&mut entries, options)?;
    let ref_ids = entries.iter().map(|entry| entry.ref_id.clone()).collect();
    Ok(ContentProtectionOutcome {
        content_protections: entries,
        content_protection_ref_ids: Some(ref_ids),
        ignored_options: false,
    })
}

/// `pssh` を持たない保護 track の Content Protection を組み立てる
///
/// `pssh` が無い保護 track を英語のエラーにしていた従来の挙動を、ClearKey と FairPlay だけ
/// 緩める。ClearKey は §5.4 で `pssh` を SHOULD とするだけであり省略できるため、
/// `--drm-system clearkey` を明示したときだけ `tenc.default_kid` から version 1 の PSSH box を
/// 合成する。FairPlay は §5.2.1.4.5 で `pssh` を Optional とするため、`--drm-cert-url` だけで
/// `pssh` を持たない entry を宣言できる。Widevine は `pssh` が無ければエラーにする
/// (§5.2.1.4.5 はライセンス取得に必要な初期化データを持つ DRM システムの `pssh` を SHOULD
/// とし、そのデータは `tenc` から導けない)。
fn build_content_protection_without_pssh(
    tenc: &LocmafTencDefaults,
    scheme: CmsfScheme,
    options: DrmOptions<'_>,
    ref_id_prefix: &str,
) -> Result<ContentProtectionOutcome> {
    match options.system {
        Some(DrmSystem::Widevine) => {
            return Err(Error::Other(
                "CMAF Header has a protected track but no pssh box; the Widevine DRM system requires a pssh box"
                    .to_string(),
            ));
        }
        Some(DrmSystem::ClearKey) => {}
        // --drm-cert-url が指定されていれば、FairPlay の pssh を持たない entry を作れる
        None if options.cert_url.is_some() => {}
        None => {
            return Err(Error::Other(
                "CMAF Header has a protected track but no pssh box; the catalog cannot signal the DRM system (specify --drm-system clearkey to synthesize a ClearKey pssh box from tenc.default_kid, or --drm-cert-url to signal FairPlay)"
                    .to_string(),
            ));
        }
    }
    let default_kid = uuid_string(&tenc.default_kid);
    let mut entries = Vec::new();
    // draft-ietf-moq-cmsf-02 §5.4: ClearKey の pssh は version 1、W3C Common SystemID、
    // KID リストを持つ SHOULD の値である。§5.4 は Common SystemID と KID リストだけを求める
    // ため data は空にする。カタログの drmSystem.systemID は DASH-IF Clear Key の値にする。
    if options.system == Some(DrmSystem::ClearKey) {
        let pssh_box = PsshBox {
            version: 1,
            system_id: COMMON_SYSTEM_ID,
            kids: vec![tenc.default_kid],
            data: Vec::new(),
        };
        entries.push(CmsfContentProtection {
            ref_id: format!("{ref_id_prefix}0"),
            default_kids: vec![default_kid.clone()],
            scheme,
            drm_system: CmsfDrmSystem {
                system_id: uuid_string(&CLEARKEY_SYSTEM_ID),
                // laURL は assign_la_url で載せる
                la_url: None,
                cert_url: None,
                authz_url: None,
                pssh: Some(pssh_base64(&pssh_box)?),
                robustness: None,
            },
        });
    }
    // FairPlay の pssh は Optional である (§5.2.1.4.5)。certURL だけを持つ entry を作る
    if let Some(url) = options.cert_url {
        entries.push(CmsfContentProtection {
            ref_id: format!("{ref_id_prefix}{}", entries.len()),
            default_kids: vec![default_kid],
            scheme,
            drm_system: CmsfDrmSystem {
                system_id: uuid_string(&FAIRPLAY_SYSTEM_ID),
                la_url: None,
                cert_url: Some(drm_url(url)),
                authz_url: None,
                pssh: None,
                robustness: None,
            },
        });
    }
    // laURL は track 単位で 1 つのシステムに決まる場合だけ載せる (適用先が無い場合は
    // 連結後の `concatenate_content_protections` が決める)
    assign_track_la_url(&mut entries, options)?;
    let ref_ids = entries.iter().map(|entry| entry.ref_id.clone()).collect();
    Ok(ContentProtectionOutcome {
        content_protections: entries,
        content_protection_ref_ids: Some(ref_ids),
        ignored_options: false,
    })
}

/// `--drm-la-url` を載せられる DRM システム (ClearKey / Widevine) を重複なく返す
///
/// FairPlay は `certURL` で宣言し、`laURL` の適用先にしない。PlayReady などこの publisher が
/// `laURL` を扱わないシステムも数えない。入力の entry に適用先の候補がいくつ並ぶかを数える。
fn assignable_la_url_systems<'a>(
    entries: impl Iterator<Item = &'a CmsfContentProtection>,
) -> Vec<DrmSystem> {
    let mut systems: Vec<DrmSystem> = Vec::new();
    for entry in entries {
        if let Some(system) = drm_system_of_system_id_text(&entry.drm_system.system_id)
            && !systems.contains(&system)
        {
            systems.push(system);
        }
    }
    systems
}

/// 映像と音声の Content Protection entry を 1 つのカタログ用の配列に連結する
///
/// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): `contentProtections` はカタログ
/// root に 1 つだけ置き、各 track は自分の `refID` だけを参照する。映像は `cp-{index}`、
/// 音声は `cp-audio-{index}` を払い出すため (§5.2.1.1 の一意性)、連結しても衝突しない。
///
/// `--drm-system` を指定しない `--drm-la-url` は、1 つのライセンスサーバーを 1 つの DRM
/// システムに割り当てる (§5.2.1.4.2)。track 単位の組み立てではもう一方の track の
/// システムを見られないため、連結後に 2 つ以上のシステムが並ぶ場合をここで英語のエラーに
/// する。両方の track が同じシステムなら、entry が 2 つでも URL の割り当て先は 1 つである。
/// FairPlay は `certURL` で宣言し `laURL` の適用先にしないため (§5.2.1.4.3)、システム数に
/// 数えない。
///
/// # Errors
///
/// - `--drm-la-url` が指定され、連結後の entry に `laURL` を載せられる DRM システム
///   (ClearKey / Widevine) が 1 つも無い
/// - `--drm-la-url` が指定され、連結後の entry に `laURL` を載せられる DRM システムが
///   2 つ以上並ぶ (`--drm-system` 未指定)
/// - `--drm-system` で選んだシステムの entry が連結後の entry に無い
pub(crate) fn concatenate_content_protections(
    video: &[CmsfContentProtection],
    audio: &[CmsfContentProtection],
    options: DrmOptions<'_>,
) -> Result<Vec<CmsfContentProtection>> {
    if options.system.is_none()
        && options.la_url.is_some()
        && assignable_la_url_systems(video.iter().chain(audio.iter())).len() > 1
    {
        return Err(Error::Other(
            "--drm-la-url cannot be assigned because the protected video and audio tracks signal different DRM systems; specify --drm-system to select the DRM system that receives the license URL"
                .to_string(),
        ));
    }
    let mut merged = video.to_vec();
    merged.extend_from_slice(audio);
    // 保護された track が 1 つも無ければ Content Protection も laURL も作らない。DRM の
    // オプションは呼び出し側が警告して無視する
    if merged.is_empty() {
        return Ok(merged);
    }
    // laURL は映像と音声の entry を並べた後に 1 つのシステムへ割り当てる。track 単位で
    // 割り当てると、FairPlay だけの映像 track が Widevine の音声 track と組になったときに
    // 適用先を見つけられない
    assign_catalog_la_url(&mut merged, options)?;
    Ok(merged)
}

/// track 1 本ぶんの entry に `--drm-la-url` を載せる
///
/// 適用先が 1 システムに決まるときだけ載せる。適用先が無い場合は、もう一方の track の
/// entry と連結した後でないと決まらないため、エラーにせず [`concatenate_content_protections`]
/// に委ねる。
fn assign_track_la_url(
    entries: &mut [CmsfContentProtection],
    options: DrmOptions<'_>,
) -> Result<()> {
    let Some(url) = options.la_url else {
        return Ok(());
    };
    let target = match options.system {
        Some(system) => system,
        None => match assignable_la_url_systems(entries.iter()).as_slice() {
            [] => return Ok(()),
            [system] => *system,
            _ => {
                return Err(Error::Other(
                    "--drm-la-url cannot be assigned because the input signals multiple DRM systems; specify --drm-system to select the DRM system that receives the license URL"
                        .to_string(),
                ));
            }
        },
    };
    set_la_url(entries, target, url)
}

/// カタログ全体の entry に `--drm-la-url` を載せる
///
/// 映像と音声を連結した後に呼ぶ。適用先が 1 システムに決まらない場合は、カタログとして
/// 通知できないため英語のエラーにする。
fn assign_catalog_la_url(
    entries: &mut [CmsfContentProtection],
    options: DrmOptions<'_>,
) -> Result<()> {
    let Some(url) = options.la_url else {
        return Ok(());
    };
    let target = match options.system {
        Some(system) => system,
        None => match assignable_la_url_systems(entries.iter()).as_slice() {
            [] => {
                return Err(Error::Other(
                    "--drm-la-url has no applicable DRM system; the license URL applies only to a ClearKey or Widevine entry, and the input signals neither"
                        .to_string(),
                ));
            }
            [system] => *system,
            _ => {
                return Err(Error::Other(
                    "--drm-la-url cannot be assigned because the input signals multiple DRM systems; specify --drm-system to select the DRM system that receives the license URL"
                        .to_string(),
                ));
            }
        },
    };
    set_la_url(entries, target, url)
}

/// 指定したシステムの entry に `laURL` を載せる
fn set_la_url(entries: &mut [CmsfContentProtection], target: DrmSystem, url: &str) -> Result<()> {
    let system_id = uuid_string(&target.system_id());
    let entry = entries
        .iter_mut()
        .find(|entry| entry.drm_system.system_id == system_id)
        .ok_or_else(|| {
            Error::Other(format!(
                "the input has no pssh box for the DRM system given by --drm-system ({}); the selected DRM system must be signaled by the input",
                target.name()
            ))
        })?;
    entry.drm_system.la_url = Some(CmsfDrmUrl {
        url: url.to_string(),
        // --drm-la-url は URL だけを受け取る。ライセンスプロトコルの種別は指定できない
        kind: None,
    });
    Ok(())
}

/// `tenc` の `schm.scheme_type` を CMSF の scheme に変換する
///
/// draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme): 許容するのは `cenc` / `cbcs` だけである。
/// `build_tenc_defaults` が入力の時点で他の値を拒否するため、ここに来る値は 2 つに限られる。
fn cmsf_scheme(tenc: &LocmafTencDefaults) -> Result<CmsfScheme> {
    match &tenc.scheme_type {
        b"cenc" => Ok(CmsfScheme::Cenc),
        b"cbcs" => Ok(CmsfScheme::Cbcs),
        other => Err(Error::Other(format!(
            "CMAF Header uses an unsupported protection scheme '{}'; the catalog can signal only 'cenc' or 'cbcs'",
            String::from_utf8_lossy(other)
        ))),
    }
}

/// systemID の UUID 表記に対応する DRM システムを返す (未対応のシステムは `None`)
fn drm_system_of_system_id_text(system_id: &str) -> Option<DrmSystem> {
    if system_id.eq_ignore_ascii_case(&uuid_string(&CLEARKEY_SYSTEM_ID)) {
        Some(DrmSystem::ClearKey)
    } else if system_id.eq_ignore_ascii_case(&uuid_string(&WIDEVINE_SYSTEM_ID)) {
        Some(DrmSystem::Widevine)
    } else {
        None
    }
}

/// DRM システムの URL を、CLI の URL だけから作る
///
/// `--drm-la-url` / `--drm-cert-url` は URL だけを受け取る。JSON の `type` は MIME type
/// などであり、入力から得られないため指定しない (§5.2.1.4.2 / §5.2.1.4.3)。
fn drm_url(url: &str) -> CmsfDrmUrl {
    CmsfDrmUrl {
        url: url.to_string(),
        kind: None,
    }
}

/// PSSH box を Base64 にする
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): カタログの `pssh` は Base64 の PSSH box である。
/// 入力の box は version も KID リストも書き換えずに再エンコードする。
fn pssh_base64(pssh_box: &PsshBox) -> Result<String> {
    let bytes = pssh_box
        .encode_to_vec()
        .map_err(|e| Error::Other(format!("failed to encode a pssh box for the catalog: {e}")))?;
    Ok(Base64::encode_string(&bytes))
}

/// 16 バイトの値を CMSF の UUID 表記 (`8-4-4-4-12`) にする
///
/// draft-ietf-moq-cmsf-02 §5.2.1.2 (Default KIDs) / §5.2.1.4.1 (System ID): KID と
/// system ID は `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` 形式の UUID 文字列で通知する。
fn uuid_string(bytes: &[u8; 16]) -> String {
    let mut text = String::new();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

#[cfg(test)]
mod tests {

    use shiguredo_moqt::msf::MsfCatalogDocument;
    use shiguredo_moqt::msf::{CmsfDrmUrl, CmsfScheme, MSF_VERSION, MsfCompression};
    use shiguredo_mp4::Decode;

    use super::*;

    /// テスト用の KID を生成する
    ///
    /// 実在の KID をリテラルで書かないため、テストコード内で毎回生成する。
    fn test_kid() -> [u8; 16] {
        let mut kid = [0u8; 16];
        for (index, byte) in kid.iter_mut().enumerate() {
            *byte = 0x40 + u8::try_from(index).expect("index が 16 未満であること");
        }
        kid
    }

    /// テスト用の保護された track の tenc の既定値を作る
    fn tenc(default_kid: [u8; 16], scheme_type: [u8; 4]) -> LocmafTencDefaults {
        LocmafTencDefaults {
            default_is_protected: true,
            default_per_sample_iv_size: 8,
            default_constant_iv: Vec::new(),
            default_kid,
            scheme_type,
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
        }
    }

    /// テスト用の PSSH box を作る
    fn pssh(system_id: [u8; 16], version: u8, kids: Vec<[u8; 16]>, data: &[u8]) -> PsshBox {
        PsshBox {
            version,
            system_id,
            kids,
            data: data.to_vec(),
        }
    }

    /// 入力の PSSH box を Base64 にした値
    fn expected_base64(pssh_box: &PsshBox) -> String {
        Base64::encode_string(
            &pssh_box
                .encode_to_vec()
                .expect("pssh box をエンコードできること"),
        )
    }

    /// テストで使うライセンスサーバーの URL
    ///
    /// 実在の URL をテストに書かないため、`example.com` だけを使う。
    const TEST_LA_URL: &str = "https://example.com/license";

    /// テストで使う FairPlay の証明書サーバーの URL
    ///
    /// 実在の証明書 URL をテストに書かないため、`example.com` だけを使う。
    const TEST_CERT_URL: &str = "https://example.com/fairplay/cert";

    /// ClearKey の pssh を持つ入力では、その PSSH box を再エンコードした Base64 を使うこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH) / §5.4 (ClearKey content protection):
    /// 入力の box は version も KID リストも書き換えず、そのままカタログの `pssh` に載せる。
    #[test]
    fn clearkey_uses_the_input_pssh_box() {
        let kid = test_kid();
        let input = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey-data");
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            DrmOptions::default(),
            "cp-",
        )
        .expect("Content Protection を組み立てられること");
        let entries = outcome.content_protections.clone();
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(entries.len(), 1, "pssh ごとに 1 entry を作ること");
        let entry = &entries[0];
        assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
        assert_eq!(
            entry.drm_system.system_id,
            uuid_string(&CLEARKEY_SYSTEM_ID),
            "systemID が ClearKey の UUID 表記であること"
        );
        assert_eq!(
            entry.default_kids,
            vec![uuid_string(&kid)],
            "defaultKID が tenc の KID の UUID 表記であること"
        );
        assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
        assert_eq!(
            entry.drm_system.pssh.as_deref(),
            Some(expected_base64(&input).as_str()),
            "入力の PSSH box を Base64 にした値を使うこと"
        );
        assert!(
            entry.drm_system.la_url.is_none(),
            "laURL の指定が無ければ載せないこと"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string()]),
            "track が全 entry の refID を参照すること"
        );
    }

    /// ClearKey の pssh が無く `--drm-system clearkey` のとき、version 1 の PSSH box を合成すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.4: ClearKey の pssh は version 1、Common System ID、KID リストを
    /// 持ち、`tenc.default_kid` から合成できる。`data` は空にする。
    #[test]
    fn clearkey_synthesizes_a_version_1_pssh_box_from_tenc() {
        let kid = test_kid();
        let options = DrmOptions {
            system: Some(DrmSystem::ClearKey),
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
            .expect("pssh なしの ClearKey を組み立てられること");
        let entries = outcome.content_protections.clone();
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(entries.len(), 1, "合成した entry が 1 つであること");
        let entry = &entries[0];
        assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
        assert_eq!(
            entry.drm_system.system_id,
            uuid_string(&CLEARKEY_SYSTEM_ID),
            "systemID が ClearKey の UUID 表記であること"
        );
        assert_eq!(
            entry.default_kids,
            vec![uuid_string(&kid)],
            "defaultKID が tenc の KID であること"
        );
        assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
        assert_eq!(
            entry.drm_system.la_url,
            Some(CmsfDrmUrl {
                url: TEST_LA_URL.to_string(),
                kind: None,
            }),
            "指定した laURL を載せること"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string()]),
            "track が合成した entry の refID を参照すること"
        );

        // 合成した Base64 を PsshBox に戻し、§5.4 の形になっていることを確かめる
        let pssh_base64 = entry
            .drm_system
            .pssh
            .as_deref()
            .expect("合成した pssh を持つこと");
        let bytes = Base64::decode_vec(pssh_base64).expect("pssh が Base64 であること");
        let (decoded, _) = PsshBox::decode(&bytes).expect("pssh を PSSH box に戻せること");
        assert_eq!(decoded.version, 1, "version 1 であること");
        assert_eq!(
            decoded.system_id, COMMON_SYSTEM_ID,
            "pssh の systemID が W3C Common SystemID であること"
        );
        assert_eq!(
            decoded.kids,
            vec![kid],
            "KID リストが tenc の KID であること"
        );
        assert!(
            decoded.data.is_empty(),
            "system ID と KID リストだけを持つこと"
        );
    }

    /// Widevine の pssh を持つ入力では、入力の PSSH box と指定した laURL を使うこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.1.4.5 (PSSH): Widevine の
    /// `pssh` はライセンス取得に必要な初期化データを持つため、tenc から合成できない。
    #[test]
    fn widevine_uses_the_input_pssh_box_and_the_license_url() {
        let kid = test_kid();
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine-data");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            options,
            "cp-",
        )
        .expect("Content Protection を組み立てられること");
        let entries = outcome.content_protections.clone();
        let ref_ids = outcome.content_protection_ref_ids;

        let entry = &entries[0];
        assert_eq!(
            entry.drm_system.system_id,
            uuid_string(&WIDEVINE_SYSTEM_ID),
            "systemID が Widevine の UUID 表記であること"
        );
        assert_eq!(
            entry.drm_system.pssh.as_deref(),
            Some(expected_base64(&input).as_str()),
            "入力の PSSH box を Base64 にした値を使うこと"
        );
        assert_eq!(
            entry.drm_system.la_url,
            Some(CmsfDrmUrl {
                url: TEST_LA_URL.to_string(),
                kind: None,
            }),
            "laURL が url だけを持つこと"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string()]),
            "track が全 entry の refID を参照すること"
        );
    }

    /// `--drm-la-url` を指定しない場合、laURL を載せないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は Optional である。
    #[test]
    fn la_url_is_absent_when_not_specified() {
        let kid = test_kid();
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine-data");
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            DrmOptions::default(),
            "cp-",
        )
        .expect("laURL なしの entry を組み立てられること");
        let entries = outcome.content_protections;
        assert!(
            entries[0].drm_system.la_url.is_none(),
            "laURL の指定が無ければ載せないこと"
        );
    }

    /// 複数の pssh のうち同じシステムは 1 つにまとめ、cbcs も scheme に写すこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): root の配列の各要素は単一の
    /// DRM システムを表す。§5.2.1.3 (Scheme): scheme は `tenc` の `schm.scheme_type` を写す。
    #[test]
    fn duplicates_are_collapsed_and_the_scheme_is_copied() {
        let kid = test_kid();
        let first = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"first");
        let second = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"second");
        let playready = pssh(
            [
                0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88,
                0x5f, 0x95,
            ],
            0,
            Vec::new(),
            b"playready",
        );
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cbcs")),
            &[first.clone(), second, playready],
            DrmOptions::default(),
            "cp-",
        )
        .expect("Content Protection を組み立てられること");
        let entries = outcome.content_protections.clone();
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(entries.len(), 2, "同じ system ID は 1 つにまとめること");
        assert_eq!(entries[0].ref_id, "cp-0", "先頭の refID であること");
        assert_eq!(entries[1].ref_id, "cp-1", "2 番目の refID であること");
        assert_eq!(
            entries[0].drm_system.pssh.as_deref(),
            Some(expected_base64(&first).as_str()),
            "同じ system ID では先頭の pssh を使うこと"
        );
        assert_eq!(
            entries[0].scheme,
            CmsfScheme::Cbcs,
            "schm の scheme_type が scheme に載ること"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
            "track が複数の entry を参照すること"
        );
    }

    /// 映像と音声で refID が衝突しないよう、渡した prefix で払い出すこと
    #[test]
    fn ref_ids_use_the_given_prefix() {
        let kid = test_kid();
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine-data");
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            DrmOptions {
                system: Some(DrmSystem::Widevine),
                la_url: None,
                cert_url: None,
            },
            "cp-audio-",
        )
        .expect("音声用の prefix で entry を組み立てられること");
        let entries = outcome.content_protections;
        assert_eq!(entries[0].ref_id, "cp-audio-0", "渡した prefix を使うこと");
    }

    /// 同じ DRM システムの映像と音声を連結しても、両方の entry と laURL を残すこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL の割り当て先は DRM システムで
    /// 決まり、entry の数ではない。映像と音声が同じ Widevine なら、entry が 2 つ並んでも
    /// 両方に同じ URL を載せられる。
    #[test]
    fn the_same_system_can_be_concatenated_with_a_license_url() {
        let kid = test_kid();
        let video_pssh = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"video-widevine");
        let audio_pssh = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"audio-widevine");
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let video = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&video_pssh),
            options,
            "cp-",
        )
        .expect("映像の Content Protection を組み立てられること")
        .content_protections;
        let audio = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&audio_pssh),
            options,
            "cp-audio-",
        )
        .expect("音声の Content Protection を組み立てられること")
        .content_protections;

        let merged = concatenate_content_protections(&video, &audio, options)
            .expect("同じシステムの映像と音声を連結できること");
        assert_eq!(merged.len(), 2, "映像と音声の entry を連結すること");
        assert_eq!(
            merged[0].ref_id, "cp-0",
            "映像の refID が規則どおりであること"
        );
        assert_eq!(
            merged[1].ref_id, "cp-audio-0",
            "音声の refID が映像と衝突しないこと"
        );
        for entry in &merged {
            assert_eq!(
                entry.drm_system.la_url,
                Some(CmsfDrmUrl {
                    url: TEST_LA_URL.to_string(),
                    kind: None,
                }),
                "同じシステムの両方の entry に laURL を載せること"
            );
        }
    }

    /// 映像と音声で DRM システムが異なるとき、`--drm-system` 未指定の `--drm-la-url` を
    /// 連結時点で英語のエラーにすること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は 1 つの DRM システムに
    /// 対するライセンスサーバーである。track 単位の組み立てではもう一方の track の
    /// システムを見られないため、連結後にシステムが 2 つ並ぶ場合をここで拒否する。
    #[test]
    fn concatenation_rejects_different_systems_with_a_license_url() {
        let kid = test_kid();
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let video = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey")],
            options,
            "cp-",
        )
        .expect("映像の Content Protection を組み立てられること")
        .content_protections;
        let audio = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine")],
            options,
            "cp-audio-",
        )
        .expect("音声の Content Protection を組み立てられること")
        .content_protections;

        let error = concatenate_content_protections(&video, &audio, options)
            .expect_err("システムの異なる映像と音声への laURL はエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("different DRM systems") && message.contains("--drm-system"),
            "エラーがシステムの選択を求めること: {message}"
        );

        // laURL を指定しなければ、システムが 2 つ並ぶカタログを作れる
        let merged = concatenate_content_protections(
            &video,
            &audio,
            DrmOptions {
                system: None,
                la_url: None,
                cert_url: None,
            },
        )
        .expect("laURL が無ければ異なるシステムを連結できること");
        assert_eq!(merged.len(), 2, "異なるシステムの entry を連結すること");
    }

    /// 音声の entry の laURL が `url` だけを持ち、`type` を持たないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): `type` は Optional であり、この
    /// publisher は `--drm-la-url` から URL だけを受け取る。
    #[test]
    fn the_audio_entry_license_url_has_no_type() {
        let kid = test_kid();
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            options,
            "cp-audio-",
        )
        .expect("音声の entry を組み立てられること");
        let entries = outcome.content_protections;
        assert_eq!(
            entries[0].ref_id, "cp-audio-0",
            "音声の refID が規則どおりであること"
        );

        let catalog = shiguredo_moqt::msf::MsfCatalog {
            version: MSF_VERSION.to_string(),
            generated_at: None,
            is_complete: false,
            tracks: Vec::new(),
            publish_tracks: Vec::new(),
            init_data_list: Vec::new(),
            content_protections: entries,
            removed_tracks: Default::default(),
        };
        let json = MsfCatalogDocument::Full(catalog)
            .encode(MsfCompression::None)
            .expect("音声の entry を持つカタログを JSON にできること");
        let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
        assert!(
            text.contains(r#""laURL":{"url":"https://example.com/license"}"#),
            "音声の laURL の JSON が url だけを持つこと: {text}"
        );
        assert!(
            !text.contains(r#""laURL":{"url":"https://example.com/license","type""#),
            "音声の laURL に type が入らないこと: {text}"
        );
    }

    /// pssh が無く ClearKey として扱えない入力を英語のエラーにすること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): Widevine は `pssh` を必要とする。
    /// `--drm-system` が無い入力を ClearKey と誤って通知しない。
    #[test]
    fn a_protected_track_without_pssh_needs_an_explicit_clearkey_system() {
        let kid = test_kid();
        let tenc = tenc(kid, *b"cenc");

        let error = build_content_protections(Some(&tenc), &[], DrmOptions::default(), "cp-")
            .expect_err("pssh なしで DRM システム未指定はエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("no pssh box"),
            "エラーが pssh の欠如を示すこと: {message}"
        );
        assert!(
            message.contains("--drm-system clearkey"),
            "エラーが ClearKey の指定方法を示すこと: {message}"
        );

        let error = build_content_protections(
            Some(&tenc),
            &[],
            DrmOptions {
                system: Some(DrmSystem::Widevine),
                la_url: None,
                cert_url: None,
            },
            "cp-",
        )
        .expect_err("pssh なしの Widevine はエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("Widevine") && message.contains("pssh"),
            "エラーが Widevine に pssh が必要であることを示すこと: {message}"
        );
    }

    /// 選択した DRM システムの pssh が無い入力を英語のエラーにすること
    ///
    /// `--drm-system` は入力の pssh が示すシステムと一致しなければならない。ClearKey の
    /// pssh しか無い入力を Widevine として通知すると、購読者はライセンスを取得できない。
    #[test]
    fn the_selected_drm_system_must_be_signaled_by_the_input() {
        let kid = test_kid();
        let clearkey = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
        let error = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&clearkey),
            DrmOptions {
                system: Some(DrmSystem::Widevine),
                la_url: None,
                cert_url: None,
            },
            "cp-",
        )
        .expect_err("ClearKey の pssh だけがある入力で Widevine はエラーになること");
        assert!(
            format!("{error}").contains("widevine"),
            "エラーが選択したシステムを示すこと: {error}"
        );

        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let error = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&widevine),
            DrmOptions {
                system: Some(DrmSystem::ClearKey),
                la_url: None,
                cert_url: None,
            },
            "cp-",
        )
        .expect_err("Widevine の pssh だけがある入力で ClearKey はエラーになること");
        assert!(
            format!("{error}").contains("clearkey"),
            "エラーが選択したシステムを示すこと: {error}"
        );
    }

    /// FairPlay の pssh に `--drm-cert-url` が無い入力を英語のエラーにすること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): FairPlay は certURL が REQUIRED
    /// だが、入力の pssh からは得られない。エラーで --drm-cert-url の指定を案内する。
    #[test]
    fn fairplay_without_a_certificate_url_is_rejected() {
        let kid = test_kid();
        let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
        let error = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&fairplay),
            DrmOptions::default(),
            "cp-",
        )
        .expect_err("FairPlay の pssh は --drm-cert-url 無しではエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("FairPlay") && message.contains("--drm-cert-url"),
            "エラーが FairPlay と --drm-cert-url の指定を示すこと: {message}"
        );
    }

    /// FairPlay の pssh と `--drm-cert-url` の入力では、入力の PSSH box と certURL を持つこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL) / §5.2.1.4.5 (PSSH): FairPlay の
    /// entry は certURL を REQUIRED とし、pssh は Optional である。入力の box は version も
    /// KID リストも書き換えずに再エンコードする。
    #[test]
    fn fairplay_uses_the_input_pssh_box_and_the_certificate_url() {
        let kid = test_kid();
        let input = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
        let options = DrmOptions {
            system: None,
            la_url: None,
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            options,
            "cp-",
        )
        .expect("FairPlay の Content Protection を組み立てられること");
        let entries = outcome.content_protections;
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(entries.len(), 1, "FairPlay の entry を 1 つだけ作ること");
        let entry = &entries[0];
        assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
        assert_eq!(
            entry.drm_system.system_id,
            uuid_string(&FAIRPLAY_SYSTEM_ID),
            "systemID が FairPlay の UUID 表記であること"
        );
        assert_eq!(
            entry.default_kids,
            vec![uuid_string(&kid)],
            "defaultKID が tenc の KID の UUID 表記であること"
        );
        assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
        assert_eq!(
            entry.drm_system.cert_url,
            Some(CmsfDrmUrl {
                url: TEST_CERT_URL.to_string(),
                kind: None,
            }),
            "certURL が url だけを持つこと"
        );
        assert_eq!(
            entry.drm_system.pssh.as_deref(),
            Some(expected_base64(&input).as_str()),
            "入力の PSSH box を Base64 にした値を使うこと"
        );
        assert!(
            entry.drm_system.la_url.is_none(),
            "laURL の指定が無ければ載せないこと"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string()]),
            "track が FairPlay の entry を参照すること"
        );

        // FairPlay 以外の entry に certURL を載せないことも確かめる
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[input, widevine],
            options,
            "cp-",
        )
        .expect("FairPlay と Widevine の Content Protection を組み立てられること");
        let entries = outcome.content_protections;
        assert_eq!(entries.len(), 2, "2 つのシステムの entry を作ること");
        for entry in &entries {
            if entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID) {
                assert!(
                    entry.drm_system.cert_url.is_some(),
                    "FairPlay の entry に certURL を載せること"
                );
            } else {
                assert!(
                    entry.drm_system.cert_url.is_none(),
                    "FairPlay 以外の entry に certURL を載せないこと"
                );
            }
        }
    }

    /// FairPlay の pssh が無く `--drm-cert-url` だけの入力では、pssh を持たない entry を作ること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): FairPlay の pssh は Optional であるため、
    /// certURL だけで宣言できる。pssh が無い保護 track の従来のエラーにもならない。
    #[test]
    fn fairplay_without_pssh_is_declared_by_the_certificate_url() {
        let kid = test_kid();
        let options = DrmOptions {
            system: None,
            la_url: None,
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
            .expect("certURL だけで FairPlay の entry を組み立てられること");
        let entries = outcome.content_protections;
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(entries.len(), 1, "FairPlay の entry を 1 つだけ作ること");
        let entry = &entries[0];
        assert_eq!(
            entry.drm_system.system_id,
            uuid_string(&FAIRPLAY_SYSTEM_ID),
            "systemID が FairPlay であること"
        );
        assert_eq!(
            entry.drm_system.cert_url,
            Some(CmsfDrmUrl {
                url: TEST_CERT_URL.to_string(),
                kind: None,
            }),
            "certURL を載せること"
        );
        assert!(
            entry.drm_system.pssh.is_none(),
            "pssh を持たない entry であること"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string()]),
            "track が FairPlay の entry を参照すること"
        );
    }

    /// FairPlay 以外の `pssh` だけの入力に `--drm-cert-url` を指定すると FairPlay の entry を
    /// 別に足すこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL) / §5.2.1.4.5 (PSSH): FairPlay は
    /// pssh を必須としないため、Widevine などの `pssh` しか無い入力でも certURL だけで宣言
    /// できる。他のシステムの entry には certURL を載せない。
    #[test]
    fn fairplay_is_added_alongside_the_pssh_systems() {
        let kid = test_kid();
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: None,
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&widevine),
            options,
            "cp-",
        )
        .expect("Widevine と FairPlay の entry を組み立てられること");
        let entries = outcome.content_protections;
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(
            entries.len(),
            2,
            "Widevine と FairPlay の 2 entry を作ること"
        );
        assert_eq!(
            entries[0].drm_system.system_id,
            uuid_string(&WIDEVINE_SYSTEM_ID),
            "1 番目が Widevine であること"
        );
        assert_eq!(
            entries[0].drm_system.pssh.as_deref(),
            Some(expected_base64(&widevine).as_str()),
            "Widevine の pssh を残すこと"
        );
        assert!(
            entries[0].drm_system.cert_url.is_none(),
            "Widevine に certURL を載せないこと"
        );
        assert_eq!(
            entries[1].drm_system.system_id,
            uuid_string(&FAIRPLAY_SYSTEM_ID),
            "2 番目が FairPlay であること"
        );
        assert!(
            entries[1].drm_system.pssh.is_none(),
            "FairPlay の pssh は入力に無いため持たないこと"
        );
        assert_eq!(
            entries[1].drm_system.cert_url,
            Some(CmsfDrmUrl {
                url: TEST_CERT_URL.to_string(),
                kind: None,
            }),
            "FairPlay に certURL を載せること"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
            "track が両方の entry を参照すること"
        );
    }

    /// `pssh` が無く `--drm-system clearkey` と `--drm-cert-url` のとき、ClearKey と FairPlay の
    /// entry を並べること
    ///
    /// draft-ietf-moq-cmsf-02 §5.4 (ClearKey) / §5.2.1.4.3 (Certificate URL): ClearKey は
    /// `tenc.default_kid` から pssh を合成し、FairPlay は certURL だけで宣言する。
    #[test]
    fn clearkey_and_fairplay_are_built_without_pssh() {
        let kid = test_kid();
        let options = DrmOptions {
            system: Some(DrmSystem::ClearKey),
            la_url: Some(TEST_LA_URL),
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
            .expect("ClearKey と FairPlay の entry を組み立てられること");
        let entries = outcome.content_protections;
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(
            entries.len(),
            2,
            "ClearKey と FairPlay の 2 entry を作ること"
        );
        assert_eq!(
            entries[0].drm_system.system_id,
            uuid_string(&CLEARKEY_SYSTEM_ID),
            "1 番目が ClearKey であること"
        );
        assert_eq!(
            entries[0].drm_system.la_url,
            Some(CmsfDrmUrl {
                url: TEST_LA_URL.to_string(),
                kind: None,
            }),
            "ClearKey に laURL を載せること"
        );
        assert_eq!(
            entries[1].drm_system.system_id,
            uuid_string(&FAIRPLAY_SYSTEM_ID),
            "2 番目が FairPlay であること"
        );
        assert_eq!(
            entries[1].drm_system.cert_url,
            Some(CmsfDrmUrl {
                url: TEST_CERT_URL.to_string(),
                kind: None,
            }),
            "FairPlay に certURL を載せること"
        );
        assert!(
            entries[1].drm_system.la_url.is_none(),
            "FairPlay に laURL を載せないこと"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
            "track が両方の entry を参照すること"
        );
    }

    /// FairPlay と Widevine の pssh に `--drm-cert-url` と `--drm-la-url` を指定すると、
    /// Widevine に laURL、FairPlay に certURL を載せること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.1.4.3 (Certificate URL):
    /// laURL の適用先は Widevine だけであり、FairPlay には laURL を載せない。
    #[test]
    fn fairplay_and_widevine_receive_their_own_urls() {
        let kid = test_kid();
        let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[fairplay, widevine],
            options,
            "cp-",
        )
        .expect("FairPlay と Widevine の entry を組み立てられること");
        let entries = outcome.content_protections;

        assert_eq!(entries.len(), 2, "2 つのシステムの entry を作ること");
        let fairplay_entry = entries
            .iter()
            .find(|entry| entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID))
            .expect("FairPlay の entry を持つこと");
        assert_eq!(
            fairplay_entry.drm_system.cert_url,
            Some(CmsfDrmUrl {
                url: TEST_CERT_URL.to_string(),
                kind: None,
            }),
            "FairPlay に certURL を載せること"
        );
        assert!(
            fairplay_entry.drm_system.la_url.is_none(),
            "FairPlay に laURL を載せないこと"
        );
        let widevine_entry = entries
            .iter()
            .find(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
            .expect("Widevine の entry を持つこと");
        assert_eq!(
            widevine_entry.drm_system.la_url,
            Some(CmsfDrmUrl {
                url: TEST_LA_URL.to_string(),
                kind: None,
            }),
            "Widevine に laURL を載せること"
        );
        assert!(
            widevine_entry.drm_system.cert_url.is_none(),
            "Widevine に certURL を載せないこと"
        );
    }

    /// FairPlay の pssh だけの入力に `--drm-cert-url` と `--drm-la-url` を指定すると、
    /// laURL の適用先が無いため英語のエラーになること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): FairPlay の entry に laURL を
    /// 載せて回避しない。
    #[test]
    fn a_certificate_url_does_not_give_the_license_url_a_target() {
        let kid = test_kid();
        let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&fairplay),
            options,
            "cp-",
        )
        .expect("track 1 本では laURL の適用先を決めずに entry を組み立てること");
        let error = concatenate_content_protections(&outcome.content_protections, &[], options)
            .expect_err("FairPlay だけへの --drm-la-url はエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("--drm-la-url")
                && message.contains("ClearKey")
                && message.contains("Widevine"),
            "エラーが laURL の適用先を示すこと: {message}"
        );
    }

    /// FairPlay だけの映像 track と Widevine の音声 track でも laURL を割り当てられること
    ///
    /// track 1 本では適用先が決まらないため、`build_content_protections` は laURL を載せずに
    /// entry を返し、連結後の `concatenate_content_protections` が音声側の Widevine を見て
    /// 割り当てる。
    #[test]
    fn a_license_url_is_assigned_after_concatenation() {
        let kid = test_kid();
        let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: Some(TEST_CERT_URL),
        };
        let video = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&fairplay),
            options,
            "cp-",
        )
        .expect("映像 track の entry を組み立てられること");
        assert!(
            video.content_protections[0].drm_system.la_url.is_none(),
            "track 1 本では laURL を載せないこと"
        );
        let audio = build_content_protections(
            Some(&tenc(kid, *b"cbcs")),
            std::slice::from_ref(&widevine),
            DrmOptions {
                system: None,
                la_url: None,
                cert_url: None,
            },
            "cp-audio-",
        )
        .expect("音声 track の entry を組み立てられること");

        let merged = concatenate_content_protections(
            &video.content_protections,
            &audio.content_protections,
            options,
        )
        .expect("連結後の entry に laURL を割り当てられること");
        assert_eq!(
            merged.len(),
            2,
            "FairPlay と Widevine の 2 entry になること"
        );
        let fairplay_entry = merged
            .iter()
            .find(|entry| entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID))
            .expect("FairPlay の entry があること");
        assert!(
            fairplay_entry.drm_system.la_url.is_none(),
            "FairPlay の entry に laURL を載せないこと"
        );
        let widevine_entry = merged
            .iter()
            .find(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
            .expect("Widevine の entry があること");
        assert_eq!(
            widevine_entry
                .drm_system
                .la_url
                .as_ref()
                .map(|url| url.url.as_str()),
            Some(TEST_LA_URL),
            "音声側の Widevine に laURL を載せること"
        );
    }

    /// laURL は適用先が 1 システムに決まれば、未対応システムが混在していても載せられること
    ///
    /// ClearKey / Widevine 以外のシステムは laURL の適用先にしないため、適用先の数には
    /// 数えない。
    #[test]
    fn unrelated_systems_do_not_block_the_license_url() {
        /// PlayReady の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
        const PLAYREADY_SYSTEM_ID: [u8; 16] = [
            0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88,
            0x5f, 0x95,
        ];

        let kid = test_kid();
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let playready = pssh(PLAYREADY_SYSTEM_ID, 0, Vec::new(), b"playready");
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[widevine, playready],
            options,
            "cp-",
        )
        .expect("2 つの pssh から entry を組み立てられること");
        let merged = concatenate_content_protections(&outcome.content_protections, &[], options)
            .expect("適用先が Widevine 1 つに決まること");
        let widevine_entry = merged
            .iter()
            .find(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
            .expect("Widevine の entry があること");
        assert!(
            widevine_entry.drm_system.la_url.is_some(),
            "Widevine に laURL を載せること"
        );
        let playready_entry = merged
            .iter()
            .find(|entry| entry.drm_system.system_id == uuid_string(&PLAYREADY_SYSTEM_ID))
            .expect("PlayReady の entry があること");
        assert!(
            playready_entry.drm_system.la_url.is_none(),
            "適用先でない entry に laURL を載せないこと"
        );
    }

    /// Widevine の `pssh` だけに `--drm-cert-url` を指定すると FairPlay の entry が加わること
    ///
    /// `--drm-system` を指定しない場合でも、入力の `pssh` から Widevine の entry を作り、
    /// `certURL` から FairPlay の entry を別に作る (draft-ietf-moq-cmsf-02 §5.2.1.4.3)。
    #[test]
    fn widevine_without_a_selected_system_gets_a_fairplay_entry() {
        let kid = test_kid();
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: None,
            la_url: None,
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&widevine),
            options,
            "cp-",
        )
        .expect("Widevine と FairPlay の entry を組み立てられること");
        let entries = concatenate_content_protections(&outcome.content_protections, &[], options)
            .expect("カタログの entry を連結できること");
        assert_eq!(
            entries.len(),
            2,
            "Widevine と FairPlay の 2 entry になること"
        );
        assert_eq!(
            entries[0].drm_system.system_id,
            uuid_string(&WIDEVINE_SYSTEM_ID),
            "入力の pssh の entry が先になること"
        );
        assert!(
            entries[0].drm_system.cert_url.is_none(),
            "FairPlay 以外の entry に certURL を載せないこと"
        );
        assert_eq!(
            entries[1].drm_system.system_id,
            uuid_string(&FAIRPLAY_SYSTEM_ID),
            "FairPlay の entry が加わること"
        );
        assert!(
            entries[1].drm_system.pssh.is_none(),
            "FairPlay の pssh は無いこと"
        );
        assert_eq!(
            outcome.content_protection_ref_ids.as_deref(),
            Some(&["cp-0".to_string(), "cp-1".to_string()][..]),
            "track が 2 つの entry を参照すること"
        );
    }

    /// `--drm-la-url` は 1 つのシステムにだけ載せること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は 1 つのライセンスサーバーを
    /// 指す。複数システムの入力では `--drm-system` で選ばずに URL を割り当てない。
    #[test]
    fn la_url_requires_a_single_selected_system() {
        let kid = test_kid();
        let clearkey = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let error = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[clearkey, widevine],
            options,
            "cp-",
        )
        .expect_err("複数システムで --drm-system が無い --drm-la-url はエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("multiple DRM systems") && message.contains("--drm-system"),
            "エラーがシステムの選択を求めること: {message}"
        );
    }

    /// ClearKey と Widevine の両方の pssh に `--drm-system widevine` を指定した場合、
    /// 両方の entry が残り、laURL は Widevine の entry にだけ載ること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は `--drm-system` で選んだ
    /// 1 つのシステムにだけ載せる。
    #[test]
    fn la_url_is_attached_only_to_the_selected_system() {
        let kid = test_kid();
        let clearkey = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[clearkey, widevine],
            options,
            "cp-",
        )
        .expect("Content Protection を組み立てられること");
        let entries = outcome.content_protections.clone();
        let ref_ids = outcome.content_protection_ref_ids;

        assert_eq!(entries.len(), 2, "両方の entry が残ること");
        assert_eq!(
            entries[0].drm_system.system_id,
            uuid_string(&CLEARKEY_SYSTEM_ID),
            "1 番目が ClearKey であること"
        );
        assert!(
            entries[0].drm_system.la_url.is_none(),
            "選択していない ClearKey には laURL を載せないこと"
        );
        assert_eq!(
            entries[1].drm_system.system_id,
            uuid_string(&WIDEVINE_SYSTEM_ID),
            "2 番目が Widevine であること"
        );
        assert_eq!(
            entries[1].drm_system.la_url,
            Some(CmsfDrmUrl {
                url: TEST_LA_URL.to_string(),
                kind: None,
            }),
            "選択した Widevine にだけ laURL を載せること"
        );
        assert_eq!(
            ref_ids,
            Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
            "track が両方の entry を参照すること"
        );
    }

    /// ClearKey / Widevine 以外のシステムしかない入力への `--drm-la-url` を英語のエラーにすること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): この publisher が laURL を扱えるのは
    /// ClearKey と Widevine だけである。
    #[test]
    fn la_url_is_rejected_for_other_drm_systems() {
        let kid = test_kid();
        let playready = pssh(
            [
                0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88,
                0x5f, 0x95,
            ],
            0,
            Vec::new(),
            b"playready",
        );
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&playready),
            options,
            "cp-",
        )
        .expect("track 1 本では laURL の適用先を決めずに entry を組み立てること");
        let error = concatenate_content_protections(&outcome.content_protections, &[], options)
            .expect_err("ClearKey / Widevine 以外への --drm-la-url はエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("ClearKey") && message.contains("Widevine"),
            "エラーが対応するシステムを示すこと: {message}"
        );
    }

    /// 保護されていない track では DRM オプションを無視し、entry も refID も作らないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 暗号化されていない
    /// track に `contentProtectionRefIDs` を載せてはならない。入力が pssh を持つ平文の track でも
    /// 同じく無視する。警告そのものは、映像と音声の両方を見たうえで 1 回だけ出すために
    /// 呼び出し側が担う (`ContentProtectionOutcome::ignored_options`)。
    #[test]
    fn an_unprotected_track_ignores_the_drm_options() {
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(None, std::slice::from_ref(&input), options, "cp-")
            .expect("保護されていない track はエラーにならないこと");
        assert!(
            outcome.content_protections.is_empty(),
            "contentProtections を作らないこと"
        );
        assert!(
            outcome.content_protection_ref_ids.is_none(),
            "contentProtectionRefIDs を作らないこと"
        );
        assert!(
            outcome.ignored_options,
            "DRM オプションを無視したことを呼び出し側へ伝えること"
        );
    }

    /// 保護されていない track では DRM オプションが無ければ無視したことを伝えないこと
    #[test]
    fn an_unprotected_track_without_drm_options_reports_nothing() {
        let outcome = build_content_protections(None, &[], DrmOptions::default(), "cp-")
            .expect("保護されていない track はエラーにならないこと");
        assert!(outcome.content_protections.is_empty());
        assert!(
            !outcome.ignored_options,
            "DRM オプションが無ければ通知しないこと"
        );
    }

    /// 組み立てた entry がカタログ JSON の decode / encode を往復すること
    ///
    /// `laURL` の JSON に `url` だけが入り、`type` が入らないことも確かめる。
    #[test]
    fn the_entry_round_trips_through_the_catalog_json() {
        let kid = test_kid();
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
            cert_url: None,
        };
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            options,
            "cp-",
        )
        .expect("entry を組み立てられること");
        let entries = outcome.content_protections;

        // Content Protection だけを持つ最小のカタログを組み立て、JSON の形を確かめる
        let catalog = shiguredo_moqt::msf::MsfCatalog {
            version: MSF_VERSION.to_string(),
            generated_at: None,
            is_complete: false,
            tracks: Vec::new(),
            publish_tracks: Vec::new(),
            init_data_list: Vec::new(),
            content_protections: entries.clone(),
            removed_tracks: Default::default(),
        };
        let json = MsfCatalogDocument::Full(catalog)
            .encode(MsfCompression::None)
            .expect("カタログを JSON にできること");
        let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
        assert!(
            text.contains(r#""laURL":{"url":"https://example.com/license"}"#),
            "laURL の JSON が url だけを持つこと: {text}"
        );
        assert!(
            !text.contains(r#""laURL":{"url":"https://example.com/license","type""#),
            "laURL に type が入らないこと: {text}"
        );

        let decode = MsfCatalogDocument::decode(text.as_bytes(), MsfCompression::None)
            .expect("生成したカタログを decode できること");
        let MsfCatalogDocument::Full(decoded) = decode else {
            panic!("完全カタログであること");
        };
        assert_eq!(
            decoded.content_protections, entries,
            "contentProtections が往復で保たれること"
        );
    }

    /// 保護されていない track では `--drm-cert-url` だけでも無視すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 暗号化されていない
    /// track に `contentProtectionRefIDs` を載せてはならない。FairPlay の entry も作らない。
    #[test]
    fn an_unprotected_track_ignores_the_certificate_url() {
        let options = DrmOptions {
            system: None,
            la_url: None,
            cert_url: Some(TEST_CERT_URL),
        };
        let outcome = build_content_protections(None, &[], options, "cp-")
            .expect("保護されていない track はエラーにならないこと");
        assert!(
            outcome.content_protections.is_empty(),
            "contentProtections を作らないこと"
        );
        assert!(
            outcome.content_protection_ref_ids.is_none(),
            "contentProtectionRefIDs を作らないこと"
        );
        assert!(
            outcome.ignored_options,
            "DRM オプションを無視したことを呼び出し側へ伝えること"
        );
    }

    /// 映像と音声を連結するとき、FairPlay を `--drm-la-url` のシステム数に数えないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.1.4.3 (Certificate URL):
    /// FairPlay は `certURL` で宣言し `laURL` の適用先にしない。映像が FairPlay と Widevine、
    /// 音声が Widevine でも、適用先の Widevine は 1 つであるため連結できる。
    #[test]
    fn concatenation_ignores_fairplay_for_the_license_url() {
        let kid = test_kid();
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
            cert_url: Some(TEST_CERT_URL),
        };
        let video = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[
                pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay"),
                pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"video-widevine"),
            ],
            options,
            "cp-",
        )
        .expect("映像の Content Protection を組み立てられること")
        .content_protections;
        // 音声の走査には --drm-cert-url を渡さない (FairPlay は映像 track だけを対象にする)
        let audio = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"audio-widevine")],
            DrmOptions {
                cert_url: None,
                ..options
            },
            "cp-audio-",
        )
        .expect("音声の Content Protection を組み立てられること")
        .content_protections;

        let merged = concatenate_content_protections(&video, &audio, options)
            .expect("FairPlay を数えなければ Widevine だけで連結できること");
        assert_eq!(
            merged.len(),
            3,
            "映像 2 entry と音声 1 entry を連結すること"
        );
        let fairplay_entry = merged
            .iter()
            .find(|entry| entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID))
            .expect("FairPlay の entry を持つこと");
        assert!(
            fairplay_entry.drm_system.cert_url.is_some(),
            "FairPlay の entry に certURL を載せること"
        );
        assert!(
            fairplay_entry.drm_system.la_url.is_none(),
            "FairPlay の entry に laURL を載せないこと"
        );
        for entry in merged
            .iter()
            .filter(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
        {
            assert_eq!(
                entry.drm_system.la_url,
                Some(CmsfDrmUrl {
                    url: TEST_LA_URL.to_string(),
                    kind: None,
                }),
                "Widevine の entry に laURL を載せること"
            );
        }
    }

    /// FairPlay の entry がカタログ JSON を往復し、certURL を落とすと拒否されること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): FairPlay の entry は certURL を
    /// REQUIRED とする。JSON には `url` だけを載せ、`type` は載せない。
    #[test]
    fn the_fairplay_entry_round_trips_and_requires_the_certificate_url() {
        let kid = test_kid();
        let options = DrmOptions {
            system: None,
            la_url: None,
            cert_url: Some(TEST_CERT_URL),
        };
        let entries = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
            .expect("FairPlay の entry を組み立てられること")
            .content_protections;

        let catalog = shiguredo_moqt::msf::MsfCatalog {
            version: MSF_VERSION.to_string(),
            generated_at: None,
            is_complete: false,
            tracks: Vec::new(),
            publish_tracks: Vec::new(),
            init_data_list: Vec::new(),
            content_protections: entries.clone(),
            removed_tracks: Default::default(),
        };
        let json = MsfCatalogDocument::Full(catalog)
            .encode(MsfCompression::None)
            .expect("カタログを JSON にできること");
        let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
        assert!(
            text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert"}"#),
            "certURL の JSON が url だけを持つこと: {text}"
        );
        assert!(
            !text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert","type""#),
            "certURL に type が入らないこと: {text}"
        );
        let decode = MsfCatalogDocument::decode(text.as_bytes(), MsfCompression::None)
            .expect("生成したカタログを decode できること");
        let MsfCatalogDocument::Full(decoded) = decode else {
            panic!("完全カタログであること");
        };
        assert_eq!(
            decoded.content_protections, entries,
            "contentProtections が往復で保たれること"
        );

        // certURL を落としたカタログは decode でも encode でも拒否される
        let without_cert_url = text.replace(
            r#","certURL":{"url":"https://example.com/fairplay/cert"}"#,
            "",
        );
        assert_ne!(
            text, without_cert_url,
            "テストがカタログ JSON から certURL を落とせていること"
        );
        let error = MsfCatalogDocument::decode(without_cert_url.as_bytes(), MsfCompression::None)
            .expect_err("certURL の無い FairPlay の entry は decode できないこと");
        assert!(
            format!("{error}").contains("certURL"),
            "エラーが certURL の欠如を示すこと: {error}"
        );

        let mut invalid_entries = entries;
        invalid_entries[0].drm_system.cert_url = None;
        let catalog = shiguredo_moqt::msf::MsfCatalog {
            version: MSF_VERSION.to_string(),
            generated_at: None,
            is_complete: false,
            tracks: Vec::new(),
            publish_tracks: Vec::new(),
            init_data_list: Vec::new(),
            content_protections: invalid_entries,
            removed_tracks: Default::default(),
        };
        let error = MsfCatalogDocument::Full(catalog)
            .encode(MsfCompression::None)
            .expect_err("certURL の無い FairPlay の entry は encode できないこと");
        assert!(
            format!("{error}").contains("certURL"),
            "エラーが certURL の欠如を示すこと: {error}"
        );
    }

    /// W3C Common SystemID の PSSH を持つ入力を `--drm-system clearkey` で選択できること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4: 入力の ClearKey PSSH は
    /// Common SystemID を持ち、カタログの DRM systemID は DASH-IF Clear Key の値になる。
    #[test]
    fn clearkey_selection_accepts_a_common_system_id_pssh() {
        let kid = test_kid();
        let input = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
        let outcome = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&input),
            DrmOptions {
                system: Some(DrmSystem::ClearKey),
                la_url: None,
                cert_url: None,
            },
            "cp-",
        )
        .expect("Common SystemID の PSSH を ClearKey として選択できること");
        let entries = outcome.content_protections;
        assert_eq!(entries.len(), 1, "ClearKey の entry を 1 つ作ること");
        assert_eq!(
            entries[0].drm_system.system_id,
            uuid_string(&CLEARKEY_SYSTEM_ID),
            "カタログの systemID が DASH-IF Clear Key の値になること"
        );
        assert_eq!(
            entries[0].drm_system.pssh.as_deref(),
            Some(expected_base64(&input).as_str()),
            "入力の PSSH box をそのまま Base64 にすること"
        );
    }
}
