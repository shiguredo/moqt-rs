//! 入力 CMAF の CENC 情報からカタログの Content Protection を組み立てる
//!
//! draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections) / §4.1.2 (Content Protection
//! Reference IDs): publisher はカタログ root の `contentProtections` に DRM システムごとの
//! entry を載せ、保護された track の `contentProtectionRefIDs` から参照する。`pssh` は
//! §4.1.1.4.5 の Base64 の PSSH box であり、Widevine のように初期化データを必要とする DRM
//! システムでは SHOULD で載せる。
//!
//! ClearKey は §4.3 のとおり system ID を `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b` に固定し、
//! `laURL` と version 1 の KID リストを持つ `pssh` を SHOULD で持つ。pssh を省略した
//! 入力でも `tenc.default_kid` から PSSH box を合成できるため、`--drm-system clearkey` を
//! 指定したときだけ合成する。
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

/// ClearKey の system ID (draft-ietf-moq-cmsf-01 §4.1.1.4.1 Table 4 / §4.3)
///
/// §4.3 は ClearKey の systemID をこの値に MUST で固定する。
const CLEARKEY_SYSTEM_ID: [u8; 16] = [
    0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb, 0x4b,
];

/// Widevine の system ID (draft-ietf-moq-cmsf-01 §4.1.1.4.1 Table 4)
const WIDEVINE_SYSTEM_ID: [u8; 16] = [
    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21, 0xed,
];

/// FairPlay の system ID (draft-ietf-moq-cmsf-01 §4.1.1.4.1 Table 4)
const FAIRPLAY_SYSTEM_ID: [u8; 16] = [
    0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96, 0x8c, 0xa2,
];

impl DrmSystem {
    /// CMSF の system ID のバイト列を返す
    ///
    /// ClearKey は §4.3 の MUST、Widevine は §4.1.1.4.1 Table 4 の値である。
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

/// 入力 CMAF に適用する DRM の設定
///
/// `--drm-la-url` の値はカタログとして全購読者に配信され、認証トークンを含み得る。
/// 値を伏せた `Debug` を書くより、この型をログに出さない方針にしている。
#[derive(Clone, Copy, Default)]
pub(crate) struct DrmOptions<'a> {
    /// 入力の DRM システム (`--drm-system` の指定)
    pub(crate) system: Option<DrmSystem>,
    /// カタログの `laURL` に載せる URL (`--drm-la-url` の指定)
    pub(crate) la_url: Option<&'a str>,
}

impl DrmOptions<'_> {
    /// `--drm-system` / `--drm-la-url` が指定されたか
    fn is_specified(&self) -> bool {
        self.system.is_some() || self.la_url.is_some()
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
/// 保護されていない track では両方を作らない (draft-ietf-moq-cmsf-01 §4.1.2 は
/// 暗号化されていない track に `contentProtectionRefIDs` を載せてはならない)。
///
/// `pssh` ごとに 1 つの entry を作り、同じ system ID の `pssh` が複数ある場合は先頭を使う。
/// `refID` は `{ref_id_prefix}{index}` であり、entry の並び順に払い出す。
///
/// # Errors
///
/// - 保護された track の保護スキームが `cenc` / `cbcs` 以外
/// - FairPlay の `pssh` を持つ
/// - `pssh` が無く、ClearKey として合成できない (`--drm-system` が未指定 / `widevine`)
/// - `--drm-system` で選んだシステムの `pssh` が無い
/// - `--drm-la-url` を 1 つのシステムに決められない (複数システムで未選択、または
///   ClearKey / Widevine 以外のシステムしかない)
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
    // draft-ietf-moq-cmsf-01 §4.1.1.4.3 (Certificate URL): FairPlay は certURL が
    // REQUIRED だが、pssh からは得られないため通知できない。
    for pssh_box in pssh_boxes {
        if pssh_box.system_id == FAIRPLAY_SYSTEM_ID {
            return Err(Error::Other(format!(
                "CMAF Header signals FairPlay (system ID {}); its certURL is not available from the input",
                uuid_string(&pssh_box.system_id)
            )));
        }
    }
    if pssh_boxes.is_empty() {
        return build_content_protection_without_pssh(tenc, scheme, options, ref_id_prefix);
    }

    let default_kid = uuid_string(&tenc.default_kid);
    let mut system_ids: Vec<[u8; 16]> = Vec::new();
    let mut entries = Vec::new();
    for pssh_box in pssh_boxes {
        if system_ids.contains(&pssh_box.system_id) {
            tracing::warn!(
                "Ignoring a duplicate pssh box for DRM system {}; the first box is used",
                uuid_string(&pssh_box.system_id)
            );
            continue;
        }
        system_ids.push(pssh_box.system_id);
        entries.push(CmsfContentProtection {
            ref_id: format!("{ref_id_prefix}{}", entries.len()),
            default_kids: vec![default_kid.clone()],
            scheme,
            drm_system: CmsfDrmSystem {
                system_id: uuid_string(&pssh_box.system_id),
                // laURL は下で 1 つのシステムにだけ載せる
                la_url: None,
                cert_url: None,
                pssh: Some(pssh_base64(pssh_box)?),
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
    if let Some(url) = options.la_url {
        // draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): laURL は 1 つの DRM システムに
        // 対するライセンスサーバーである。複数システムへ同じ URL を割り当てない。
        let target = match options.system {
            Some(system) => system,
            None => {
                if entries.len() > 1 {
                    return Err(Error::Other(
                        "--drm-la-url cannot be assigned because the input signals multiple DRM systems; specify --drm-system to select the DRM system that receives the license URL"
                            .to_string(),
                    ));
                }
                let system_id = system_ids.first().ok_or_else(|| {
                    Error::Other("the input has no usable pssh box for --drm-la-url".to_string())
                })?;
                drm_system_of_system_id(*system_id).ok_or_else(|| {
                    Error::Other(format!(
                        "--drm-la-url is supported only for the ClearKey and Widevine DRM systems; the input signals {}",
                        uuid_string(system_id)
                    ))
                })?
            }
        };
        // 直前の検査で対象システムの pssh があることを確かめているため、ここでは見つかる
        let entry = entries
            .iter_mut()
            .find(|entry| entry.drm_system.system_id == uuid_string(&target.system_id()))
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
    }
    let ref_ids = entries.iter().map(|entry| entry.ref_id.clone()).collect();
    Ok(ContentProtectionOutcome {
        content_protections: entries,
        content_protection_ref_ids: Some(ref_ids),
        ignored_options: false,
    })
}

/// `pssh` を持たない保護 track の Content Protection を組み立てる
///
/// `pssh` が無い保護 track を英語のエラーにしていた従来の挙動を、ClearKey だけ緩める。
/// ClearKey は §4.3 で `pssh` を SHOULD とするだけであり省略できるため、
/// `--drm-system clearkey` を明示したときだけ
/// `tenc.default_kid` から version 1 の PSSH box を合成し、Widevine と未指定はエラーにする
/// (§4.1.1.4.5 はライセンス取得に必要な初期化データを持つ DRM システムの `pssh` を SHOULD
/// とし、そのデータは `tenc` から導けない)。
fn build_content_protection_without_pssh(
    tenc: &LocmafTencDefaults,
    scheme: CmsfScheme,
    options: DrmOptions<'_>,
    ref_id_prefix: &str,
) -> Result<ContentProtectionOutcome> {
    match options.system {
        Some(DrmSystem::ClearKey) => {}
        Some(DrmSystem::Widevine) => {
            return Err(Error::Other(
                "CMAF Header has a protected track but no pssh box; the Widevine DRM system requires a pssh box"
                    .to_string(),
            ));
        }
        None => {
            return Err(Error::Other(
                "CMAF Header has a protected track but no pssh box; the catalog cannot signal the DRM system (specify --drm-system clearkey to synthesize a ClearKey pssh box from tenc.default_kid)"
                    .to_string(),
            ));
        }
    }
    // draft-ietf-moq-cmsf-01 §4.3: ClearKey の pssh は version 1、Common System ID、KID リストを
    // 持つ SHOULD の値である。§4.3 は system ID と KID リストだけを求めるため data は空にする。
    let pssh_box = PsshBox {
        version: 1,
        system_id: CLEARKEY_SYSTEM_ID,
        kids: vec![tenc.default_kid],
        data: Vec::new(),
    };
    let entry = CmsfContentProtection {
        ref_id: format!("{ref_id_prefix}0"),
        default_kids: vec![uuid_string(&tenc.default_kid)],
        scheme,
        drm_system: CmsfDrmSystem {
            system_id: uuid_string(&CLEARKEY_SYSTEM_ID),
            la_url: options.la_url.map(|url| CmsfDrmUrl {
                url: url.to_string(),
                kind: None,
            }),
            cert_url: None,
            pssh: Some(pssh_base64(&pssh_box)?),
        },
    };
    let ref_ids = vec![entry.ref_id.clone()];
    Ok(ContentProtectionOutcome {
        content_protections: vec![entry],
        content_protection_ref_ids: Some(ref_ids),
        ignored_options: false,
    })
}

/// 映像と音声の Content Protection entry を 1 つのカタログ用の配列に連結する
///
/// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections): `contentProtections` はカタログ
/// root に 1 つだけ置き、各 track は自分の `refID` だけを参照する。映像は `cp-{index}`、
/// 音声は `cp-audio-{index}` を払い出すため (§4.1.1.1 の一意性)、連結しても衝突しない。
///
/// `--drm-system` を指定しない `--drm-la-url` は、1 つのライセンスサーバーを 1 つの DRM
/// システムに割り当てる (§4.1.1.4.2)。track 単位の組み立てではもう一方の track の
/// システムを見られないため、連結後に 2 つ以上のシステムが並ぶ場合をここで英語のエラーに
/// する。両方の track が同じシステムなら、entry が 2 つでも URL の割り当て先は 1 つである。
///
/// # Errors
///
/// - `--drm-system` 未指定で `--drm-la-url` が指定され、連結後の entry に 2 つ以上の
///   DRM システムが並ぶ
pub(crate) fn concatenate_content_protections(
    video: &[CmsfContentProtection],
    audio: &[CmsfContentProtection],
    options: DrmOptions<'_>,
) -> Result<Vec<CmsfContentProtection>> {
    if options.system.is_none() && options.la_url.is_some() {
        let mut system_ids: Vec<&str> = Vec::new();
        for entry in video.iter().chain(audio.iter()) {
            if !system_ids.contains(&entry.drm_system.system_id.as_str()) {
                system_ids.push(&entry.drm_system.system_id);
            }
        }
        if system_ids.len() > 1 {
            return Err(Error::Other(
                "--drm-la-url cannot be assigned because the protected video and audio tracks signal different DRM systems; specify --drm-system to select the DRM system that receives the license URL"
                    .to_string(),
            ));
        }
    }
    let mut merged = video.to_vec();
    merged.extend_from_slice(audio);
    Ok(merged)
}

/// `tenc` の `schm.scheme_type` を CMSF の scheme に変換する
///
/// draft-ietf-moq-cmsf-01 §4.1.1.3 (Scheme): 許容するのは `cenc` / `cbcs` だけである。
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

/// system ID に対応する DRM システムを返す (未対応のシステムは `None`)
fn drm_system_of_system_id(system_id: [u8; 16]) -> Option<DrmSystem> {
    if system_id == CLEARKEY_SYSTEM_ID {
        Some(DrmSystem::ClearKey)
    } else if system_id == WIDEVINE_SYSTEM_ID {
        Some(DrmSystem::Widevine)
    } else {
        None
    }
}

/// PSSH box を Base64 にする
///
/// draft-ietf-moq-cmsf-01 §4.1.1.4.5 (PSSH): カタログの `pssh` は Base64 の PSSH box である。
/// 入力の box は version も KID リストも書き換えずに再エンコードする。
fn pssh_base64(pssh_box: &PsshBox) -> Result<String> {
    let bytes = pssh_box
        .encode_to_vec()
        .map_err(|e| Error::Other(format!("failed to encode a pssh box for the catalog: {e}")))?;
    Ok(Base64::encode_string(&bytes))
}

/// 16 バイトの値を CMSF の UUID 表記 (`8-4-4-4-12`) にする
///
/// draft-ietf-moq-cmsf-01 §4.1.1.2 (Default KIDs) / §4.1.1.4.1 (System ID): KID と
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

    /// ClearKey の pssh を持つ入力では、その PSSH box を再エンコードした Base64 を使うこと
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.5 (PSSH) / §4.3 (ClearKey content protection):
    /// 入力の box は version も KID リストも書き換えず、そのままカタログの `pssh` に載せる。
    #[test]
    fn clearkey_uses_the_input_pssh_box() {
        let kid = test_kid();
        let input = pssh(CLEARKEY_SYSTEM_ID, 1, vec![kid], b"clearkey-data");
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
    /// draft-ietf-moq-cmsf-01 §4.3: ClearKey の pssh は version 1、Common System ID、KID リストを
    /// 持ち、`tenc.default_kid` から合成できる。`data` は空にする。
    #[test]
    fn clearkey_synthesizes_a_version_1_pssh_box_from_tenc() {
        let kid = test_kid();
        let options = DrmOptions {
            system: Some(DrmSystem::ClearKey),
            la_url: Some(TEST_LA_URL),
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

        // 合成した Base64 を PsshBox に戻し、§4.3 の形になっていることを確かめる
        let pssh_base64 = entry
            .drm_system
            .pssh
            .as_deref()
            .expect("合成した pssh を持つこと");
        let bytes = Base64::decode_vec(pssh_base64).expect("pssh が Base64 であること");
        let (decoded, _) = PsshBox::decode(&bytes).expect("pssh を PSSH box に戻せること");
        assert_eq!(decoded.version, 1, "version 1 であること");
        assert_eq!(
            decoded.system_id, CLEARKEY_SYSTEM_ID,
            "systemID が ClearKey であること"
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
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL) / §4.1.1.4.5 (PSSH): Widevine の
    /// `pssh` はライセンス取得に必要な初期化データを持つため、tenc から合成できない。
    #[test]
    fn widevine_uses_the_input_pssh_box_and_the_license_url() {
        let kid = test_kid();
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine-data");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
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
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): laURL は Optional である。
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
    /// draft-ietf-moq-cmsf-01 §4.1.1 (Content Protections): root の配列の各要素は単一の
    /// DRM システムを表す。§4.1.1.3 (Scheme): scheme は `tenc` の `schm.scheme_type` を写す。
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
            },
            "cp-audio-",
        )
        .expect("音声用の prefix で entry を組み立てられること");
        let entries = outcome.content_protections;
        assert_eq!(entries[0].ref_id, "cp-audio-0", "渡した prefix を使うこと");
    }

    /// 同じ DRM システムの映像と音声を連結しても、両方の entry と laURL を残すこと
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): laURL の割り当て先は DRM システムで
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
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): laURL は 1 つの DRM システムに
    /// 対するライセンスサーバーである。track 単位の組み立てではもう一方の track の
    /// システムを見られないため、連結後にシステムが 2 つ並ぶ場合をここで拒否する。
    #[test]
    fn concatenation_rejects_different_systems_with_a_license_url() {
        let kid = test_kid();
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
        };
        let video = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            &[pssh(CLEARKEY_SYSTEM_ID, 1, vec![kid], b"clearkey")],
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
            },
        )
        .expect("laURL が無ければ異なるシステムを連結できること");
        assert_eq!(merged.len(), 2, "異なるシステムの entry を連結すること");
    }

    /// 音声の entry の laURL が `url` だけを持ち、`type` を持たないこと
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): `type` は Optional であり、この
    /// publisher は `--drm-la-url` から URL だけを受け取る。
    #[test]
    fn the_audio_entry_license_url_has_no_type() {
        let kid = test_kid();
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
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
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.5 (PSSH): Widevine は `pssh` を必要とする。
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
        let clearkey = pssh(CLEARKEY_SYSTEM_ID, 1, vec![kid], b"clearkey");
        let error = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&clearkey),
            DrmOptions {
                system: Some(DrmSystem::Widevine),
                la_url: None,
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
            },
            "cp-",
        )
        .expect_err("Widevine の pssh だけがある入力で ClearKey はエラーになること");
        assert!(
            format!("{error}").contains("clearkey"),
            "エラーが選択したシステムを示すこと: {error}"
        );
    }

    /// FairPlay の pssh を英語のエラーにすること
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.3 (Certificate URL): FairPlay は certURL が REQUIRED
    /// だが、入力の pssh からは得られない。
    #[test]
    fn fairplay_is_rejected() {
        let kid = test_kid();
        let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
        let error = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&fairplay),
            DrmOptions::default(),
            "cp-",
        )
        .expect_err("FairPlay の pssh はエラーになること");
        assert!(
            format!("{error}").contains("FairPlay"),
            "エラーが FairPlay を示すこと: {error}"
        );
    }

    /// `--drm-la-url` は 1 つのシステムにだけ載せること
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): laURL は 1 つのライセンスサーバーを
    /// 指す。複数システムの入力では `--drm-system` で選ばずに URL を割り当てない。
    #[test]
    fn la_url_requires_a_single_selected_system() {
        let kid = test_kid();
        let clearkey = pssh(CLEARKEY_SYSTEM_ID, 1, vec![kid], b"clearkey");
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: None,
            la_url: Some(TEST_LA_URL),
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
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): laURL は `--drm-system` で選んだ
    /// 1 つのシステムにだけ載せる。
    #[test]
    fn la_url_is_attached_only_to_the_selected_system() {
        let kid = test_kid();
        let clearkey = pssh(CLEARKEY_SYSTEM_ID, 1, vec![kid], b"clearkey");
        let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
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
    /// draft-ietf-moq-cmsf-01 §4.1.1.4.2 (License URL): この publisher が laURL を扱えるのは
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
        };
        let error = build_content_protections(
            Some(&tenc(kid, *b"cenc")),
            std::slice::from_ref(&playready),
            options,
            "cp-",
        )
        .expect_err("ClearKey / Widevine 以外への --drm-la-url はエラーになること");
        let message = format!("{error}");
        assert!(
            message.contains("ClearKey") && message.contains("Widevine"),
            "エラーが対応するシステムを示すこと: {message}"
        );
    }

    /// 保護されていない track では DRM オプションを無視し、entry も refID も作らないこと
    ///
    /// draft-ietf-moq-cmsf-01 §4.1.2 (Content Protection Reference IDs): 暗号化されていない
    /// track に `contentProtectionRefIDs` を載せてはならない。入力が pssh を持つ平文の track でも
    /// 同じく無視する。警告そのものは、映像と音声の両方を見たうえで 1 回だけ出すために
    /// 呼び出し側が担う (`ContentProtectionOutcome::ignored_options`)。
    #[test]
    fn an_unprotected_track_ignores_the_drm_options() {
        let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
        let options = DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: Some(TEST_LA_URL),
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
}
