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
mod tests;
