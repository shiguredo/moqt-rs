use base64ct::{Base64, Base64Unpadded, Base64Url, Base64UrlUnpadded, Encoding};
use pbt::common::test_runner;
use shiguredo_moqt::locmaf::LOCMAF_VERSION;
use shiguredo_moqt::msf::{
    CmsfContentProtection, CmsfDrmSystem, CmsfDrmUrl, CmsfEmsg, CmsfSapTypeRecord, CmsfScheme,
    MSF_VERSION, MsfAccessibility, MsfAuthInfo, MsfBuffers, MsfCatalog, MsfCatalogDocument,
    MsfCloneTrack, MsfCompression, MsfDeltaOperation, MsfDeltaUpdate, MsfDependency, MsfEventIndex,
    MsfEventTimeline, MsfEventTimelineEntry, MsfInitData, MsfInitDataKind, MsfMediaTimeline,
    MsfMediaTimelineEntry, MsfPackaging, MsfRemoveTrack, MsfTemplate, MsfTrack, StreamMapping,
    decode_event_timeline, decode_media_timeline, encode_event_timeline, encode_media_timeline,
    is_audio_codec, is_video_codec, parse_catalog_namespace, serialize_catalog_namespace,
};

// ─── 生成ヘルパー ─────────────────────────────────────────────────────────────

/// 有効な lang 文字列を生成する
///
/// draft-ietf-moq-msf-02 §5.2.33 (Language): BCP 47 言語タグ。
/// primary 2〜3 文字 + 任意個の `-` 区切り英数字サブタグを基本とし、
/// 1/8 の重みで RFC 5646 §2.1 (Syntax) の grandfathered タグ
/// (`i-klingon` のように primary subtag が 1 文字の irregular タグを含む) を返す。
/// None:Some = 3:2 の重みのため、全体に占める割合は約 1/20 (Some のうち 1/8)。
fn sample_lang(ctx: &mut noprop::TestCaseContext) -> Option<String> {
    if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 5)) {
        return None;
    }
    // grandfathered タグ (irregular / regular) も往復させる
    if noprop::sample_ratio(ctx, noprop::Ratio::new(1, 8)) {
        return Some(
            noprop::sample_choice(
                ctx,
                &[
                    "i-klingon",
                    "I-AMI",
                    "i-default",
                    "en-GB-oed",
                    "zh-min-nan",
                    "art-lojban",
                ],
            )
            .to_string(),
        );
    }
    // RFC 5646 §2.1 の ABNF に一致する primary + 1 サブタグを生成する
    let primary_len = noprop::sample_usize_in(ctx, 2..=3);
    let mut s: String = (0..primary_len)
        .map(|_| {
            noprop::sample_choice(ctx, b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ")
                as char
        })
        .collect();
    let suffix = noprop::sample_choice(
        ctx,
        &[
            "Latn",         // script
            "US",           // region (2ALPHA)
            "419",          // region (3DIGIT)
            "1901",         // variant (DIGIT 3alphanum)
            "rozaj",        // variant (5*8alphanum)
            "a-bbb",        // extension
            "u-ca-gregory", // extension
            "x-private",    // privateuse
            "X-FOO",        // privateuse (大文字)
        ],
    );
    s.push('-');
    s.push_str(suffix);
    Some(s)
}

/// 有効な ASCII 識別子文字列を生成する ([a-z][a-z0-9\-]{0,15})
fn sample_name(ctx: &mut noprop::TestCaseContext) -> String {
    let mut s = String::new();
    s.push(noprop::sample_choice(ctx, b"abcdefghijklmnopqrstuvwxyz") as char);
    let tail_len = noprop::sample_usize_in(ctx, 0..=15);
    s.extend(
        (0..tail_len)
            .map(|_| noprop::sample_choice(ctx, b"abcdefghijklmnopqrstuvwxyz0123456789-") as char),
    );
    s
}

/// MsfPackaging を生成する
///
/// draft-ietf-moq-msf-02 §5.2.4 (Packaging): 許容値は loc / mediatimeline / eventtimeline / moqlog / moqmetrics / catalog
/// draft-ietf-moq-cmsf-02 §3.7.1 (CMAF packaging type): cmaf を追加する
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling) の Table 1: locmaf を追加する
fn sample_packaging(ctx: &mut noprop::TestCaseContext) -> MsfPackaging {
    noprop::sample_choice(
        ctx,
        &[
            MsfPackaging::Loc,
            MsfPackaging::MediaTimeline,
            MsfPackaging::EventTimeline,
            MsfPackaging::MoqLog,
            MsfPackaging::MoqMetrics,
            MsfPackaging::Catalog,
            MsfPackaging::Cmaf,
            MsfPackaging::Locmaf,
        ],
    )
}

/// None/Some を 1:1 で生成する
fn sample_optional_u32(ctx: &mut noprop::TestCaseContext) -> Option<u32> {
    if noprop::sample_bool(ctx) {
        Some(noprop::sample_u32(ctx))
    } else {
        None
    }
}

/// cmaf の `emsg` を生成する (draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages))
///
/// 空配列と重複・重なりは decode / encode が拒否するため、schemeIdUri の異なる entry を
/// 1〜3 個生成する。値は None / 空文字列 / 通常の文字列を混ぜる。
fn sample_cmaf_emsg(ctx: &mut noprop::TestCaseContext) -> Option<Vec<CmsfEmsg>> {
    if !noprop::sample_bool(ctx) {
        return None;
    }
    let count = noprop::sample_usize_in(ctx, 1..=3);
    let entries = (0..count)
        .map(|index| {
            let value = match noprop::sample_usize_in(ctx, 0..=2) {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("v{index}")),
            };
            CmsfEmsg {
                scheme_id_uri: format!("urn:example:{index}"),
                value,
            }
        })
        .collect();
    Some(entries)
}

/// MsfBuffers を生成する (None:Some = 3:1 の重み)
fn sample_buffers(ctx: &mut noprop::TestCaseContext) -> Option<MsfBuffers> {
    if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
        return None;
    }
    Some(MsfBuffers {
        target: sample_optional_u32(ctx).map(|v| v as u64),
        min: sample_optional_u32(ctx).map(|v| v as u64),
        max: sample_optional_u32(ctx).map(|v| v as u64),
    })
}

/// packagingMetadata を生成する (None:Some = 1:1)
///
/// draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata): `;` 区切りの `key=value`。
/// 既知の `streamMapping` と未知の key を混ぜ、先頭優先の解釈も往復させる。
fn sample_packaging_metadata(ctx: &mut noprop::TestCaseContext) -> Option<String> {
    if !noprop::sample_bool(ctx) {
        return None;
    }
    Some(
        noprop::sample_choice(
            ctx,
            &[
                "streamMapping=group",
                "streamMapping=object",
                "unknown=value;streamMapping=group",
                "a=b;c=d;a=first",
            ],
        )
        .to_string(),
    )
}

/// MSF の codec 文字列を生成する
///
/// 登録済みの audio / video codec、登録外 codec、codec 無しを混ぜる。
fn sample_codec(ctx: &mut noprop::TestCaseContext) -> Option<String> {
    noprop::sample_choice(
        ctx,
        &[
            None,
            Some("opus"),
            Some("mp4a.40.2"),
            Some("pcm-s16"),
            Some("av01.0.08M.08"),
            Some("avc1.640028"),
            Some("vp8"),
            Some("vp09.00.40.08"),
            Some("ac-3"),
            Some("custom-codec"),
        ],
    )
    .map(str::to_string)
}

/// MSF の予約 role を生成する
fn sample_role(ctx: &mut noprop::TestCaseContext) -> Option<String> {
    noprop::sample_choice(
        ctx,
        &[
            None,
            Some("video"),
            Some("signlanguage"),
            Some("audio"),
            Some("audiodescription"),
        ],
    )
    .map(str::to_string)
}

/// 通常トラック (tracks / publishTracks / addTracks 用) を生成する
///
/// - parentName は含めない (tracks/addTracks では禁止)
/// - isLive/targetLatency/trackDuration/buffers の相互制約を守る
/// - mediatimeline/eventtimeline は depends + mimeType 必須
fn sample_track(ctx: &mut noprop::TestCaseContext) -> MsfTrack {
    let name = sample_name(ctx);
    let packaging = sample_packaging(ctx);
    let event_type_val = sample_name(ctx); // eventType 用の値
    let is_live = noprop::sample_bool(ctx);
    let target_latency = sample_optional_u32(ctx);
    let buffers = sample_buffers(ctx);
    let track_duration = sample_optional_u32(ctx);
    let render_group = sample_optional_u32(ctx);
    let bitrate = sample_optional_u32(ctx);
    let avg_bitrate = sample_optional_u32(ctx);
    let max_gop_duration = sample_optional_u32(ctx);
    let max_group_duration = sample_optional_u32(ctx);
    let depends_count = noprop::sample_usize_in(ctx, 0..=3);
    let depends_raw = (0..depends_count)
        .map(|_| MsfDependency::TrackName(sample_name(ctx)))
        .collect::<Vec<_>>();
    let lang = sample_lang(ctx);

    let mut t = MsfTrack::new(name, packaging, is_live);
    t.packaging_metadata = sample_packaging_metadata(ctx);
    // draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): locmaf の track は
    // packagingMetadata に version キーを必須とする。encode が version なしを拒否するため、
    // locmaf を生成したときは version=0.4 を必ず入れる (値そのものは検査されない)。
    if matches!(packaging, MsfPackaging::Locmaf) {
        t.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
    }
    t.keyframe_spacing = sample_optional_u32(ctx).map(|v| v as u64);
    // v02 の `/` 区切り namespace を一定確率で明示し、継承と明示の両方を往復させる
    if noprop::sample_bool(ctx) {
        t.namespace = Some(sample_catalog_namespace(ctx));
    }

    // eventtimeline なら eventType 必須
    if matches!(packaging, MsfPackaging::EventTimeline) {
        t.event_type = Some(event_type_val);
    }

    // mediatimeline / eventtimeline は depends 必須 + mimeType=application/json 必須
    let is_timeline = matches!(
        packaging,
        MsfPackaging::MediaTimeline | MsfPackaging::EventTimeline
    );
    if is_timeline {
        t.depends = if depends_raw.is_empty() {
            vec![MsfDependency::TrackName("default".to_string())]
        } else {
            depends_raw
        };
        t.mime_type = Some("application/json".to_string());
    } else {
        t.depends = depends_raw;
    }
    t.template = sample_template(ctx);

    // 生成器は正規形 (isLive=false なら None) を作る。encode 側も decode の正規化に合わせるため
    // (draft-ietf-moq-msf-02 §5.2.9 / §5.2.10 は受信側の無視規則)、roundtrip が成立する
    t.target_latency = if is_live {
        target_latency.map(|v| v as u64)
    } else {
        None
    };
    t.buffers = if is_live { buffers } else { None };
    // isLive=true なら trackDuration 禁止
    t.track_duration = if is_live {
        None
    } else {
        track_duration.map(|v| v as u64)
    };
    // isLive=true なら targetLatency と buffers は相互排他
    if t.target_latency.is_some() {
        t.buffers = None;
    }

    t.render_group = render_group.map(|v| v as u64);
    t.bitrate = bitrate.map(|v| v as u64);
    t.avg_bitrate = avg_bitrate.map(|v| v as u64);
    t.max_gop_duration = max_gop_duration.map(|v| v as u64);
    t.max_group_duration = max_group_duration.map(|v| v as u64);
    // codec / role を持つトラックも生成し、種別に応じた MUST を満たす値を揃える。
    // codec の登録名判定に依存せず、media の必須フィールドをすべて生成する。
    t.codec = sample_codec(ctx);
    t.role = sample_role(ctx);
    if t.role.is_some() && t.codec.is_none() {
        t.codec = Some("custom-codec".to_string());
    }
    // draft-ietf-moq-msf-02 §5.2.21 (Framerate) / §5.2.25 (Maximum GOP Duration) /
    // §5.2.27 / §5.2.28 (Width / Height) / §5.2.31 / §5.2.32 (Display width / Display height):
    // 適用外の track に含めない SHOULD NOT。生成器は audio-only の track と media 以外の
    // packaging の track に framerate / maxGopDuration を付けない。
    let role_audio = matches!(t.role.as_deref(), Some("audio" | "audiodescription"));
    let role_video = matches!(t.role.as_deref(), Some("video" | "signlanguage"));
    let codec_audio = t.codec.as_deref().is_some_and(is_audio_codec);
    let codec_video = t.codec.as_deref().is_some_and(is_video_codec);
    let mime_audio = t
        .mime_type
        .as_deref()
        .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("audio/"));
    let mime_video = t
        .mime_type
        .as_deref()
        .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("video/"));
    let require_audio = role_audio || codec_audio || mime_audio;
    let require_video = role_video || codec_video || mime_video;
    let audio_only = require_audio && !require_video;
    let video_only = require_video && !require_audio;
    let non_media_packaging = matches!(
        packaging,
        MsfPackaging::MediaTimeline
            | MsfPackaging::EventTimeline
            | MsfPackaging::MoqLog
            | MsfPackaging::MoqMetrics
            | MsfPackaging::Catalog
    );
    let media_fields = t.codec.is_some() || t.role.is_some();
    if media_fields {
        t.bitrate = Some(u64::from(noprop::sample_u32(ctx)).max(1));
        // draft-ietf-moq-msf-02 §5.2.4.1 (Required fields per packaging and track type):
        // "Fields with no meaning for a given pair SHOULD NOT be included" と、同 §5.2.29
        // (Audio sample rate) / §5.2.30 (Channel configuration) の音声 codec の track への
        // MUST。video-only の track と media 以外の packaging の track には音声向けの
        // フィールドを付けない。ただし音声 codec / role / mimeType を持つ track は MUST が
        // SHOULD NOT より優先するため付け、種別を判定できない media track にも付ける。
        let audio_fields_applicable = require_audio || (!video_only && !non_media_packaging);
        if audio_fields_applicable {
            t.samplerate = Some(u64::from(noprop::sample_u32(ctx)).max(1));
            t.channel_config = Some("2".to_string());
        }
    }
    if audio_only || non_media_packaging {
        t.max_gop_duration = None;
    }
    if role_video && !non_media_packaging {
        t.framerate = Some(30.0);
    } else {
        t.framerate = None;
    }
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): cmaf の track だけで生成する
    if matches!(packaging, MsfPackaging::Cmaf) {
        t.emsg = sample_cmaf_emsg(ctx);
    }
    // connectionURI は MOQT endpoint URI として検証されるため、有効な URI 形状を生成する
    // (JSON エスケープ要文字の頑健性は sample_catalog_namespace の field で担保)
    t.connection_uri = if noprop::sample_bool(ctx) {
        Some(sample_uri_like(ctx))
    } else {
        None
    };
    t.auth_info = sample_auth_info(ctx);
    t.accessibility = sample_accessibility(ctx);
    // 暗号化 signaling は充足形でのみ生成する
    // (encryptionScheme ありの欠如形は decode reject のため。cipherSuite 単独等の orphan は受理される)
    if noprop::sample_bool(ctx) {
        t.encryption_scheme = Some("moq-secure-objects".to_string());
        t.cipher_suite = Some("aes-128-gcm-sha256".to_string());
        t.key_id = Some("key-1".to_string());
        t.track_base_key = Some("AAEC".to_string());
    }
    t.lang = lang;
    if t.role.as_deref() == Some("audiodescription") {
        t.lang = Some("en".to_string());
    }
    // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): cmaf / locmaf の track でだけ
    // 生成する。locmaf の track は cmaf と同じ packaging に従うため同じフィールドが意味を
    // 持つ (draft-einarsson-moq-locmaf-02 §5)。cmaf / locmaf 以外の track は decode で
    // 捨てられ encode で拒否されるため、往復できる正規形として cmaf / locmaf のときだけ
    // 値を入れる。
    if matches!(packaging, MsfPackaging::Cmaf | MsfPackaging::Locmaf) {
        // §3.4 の MUST から maxGrpSapStartingType は 1〜2、maxObjSapStartingType は
        // 1 以上かつ maxGrpSapStartingType 以上という関係を守る
        let grp = 1 + u64::from(noprop::sample_u32(ctx) % 2);
        let obj = grp + u64::from(noprop::sample_u32(ctx) % 3);
        t.max_grp_sap_starting_type = if noprop::sample_bool(ctx) {
            Some(grp)
        } else {
            None
        };
        t.max_obj_sap_starting_type = if noprop::sample_bool(ctx) {
            Some(obj)
        } else {
            None
        };
    }
    t
}

/// Content Protection のエントリを生成する (draft-ietf-moq-cmsf-02 §5.2.1)
///
/// 正規形だけを生成する。refID の重複、defaultKID の空、UUID の書式違反、FairPlay の
/// certURL の欠如、pssh の Base64 違反は decode / encode が拒否するため、往復できる
/// 組み合わせだけを作る。
fn sample_content_protection(
    ctx: &mut noprop::TestCaseContext,
    index: usize,
) -> CmsfContentProtection {
    // UUID は 8-4-4-4-12 を満たす固定の生成器で作る (実在の鍵ではない)
    let kid = format!(
        "{:08x}-0000-4000-8000-{:012x}",
        noprop::sample_u32(ctx),
        noprop::sample_u32(ctx)
    );
    let system_id = match noprop::sample_choice(ctx, &[0u8, 1, 2, 3]) {
        0 => "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed".to_string(),
        1 => "9a04f079-9840-4286-ab92-e65be0885f95".to_string(),
        2 => "94ce86fb-07ff-4f43-adb8-93d2fa968ca2".to_string(),
        _ => format!(
            "{:08x}-0000-4000-8000-{:012x}",
            noprop::sample_u32(ctx),
            noprop::sample_u32(ctx)
        ),
    };
    // FairPlay は certURL が必須である (§5.2.1.4.3)。生成器は常に certURL を付ける
    let is_fairplay = system_id == "94ce86fb-07ff-4f43-adb8-93d2fa968ca2";
    let la_url = if noprop::sample_bool(ctx) {
        Some(CmsfDrmUrl {
            url: "https://example.com/license".to_string(),
            kind: if noprop::sample_bool(ctx) {
                Some("EME-1.0".to_string())
            } else {
                None
            },
        })
    } else {
        None
    };
    let cert_url = if is_fairplay || noprop::sample_bool(ctx) {
        Some(CmsfDrmUrl {
            url: "https://example.com/cert".to_string(),
            kind: None,
        })
    } else {
        None
    };
    let authz_url = if noprop::sample_bool(ctx) {
        Some(CmsfDrmUrl {
            url: "https://example.com/authz".to_string(),
            kind: if noprop::sample_bool(ctx) {
                Some("OAuth2".to_string())
            } else {
                None
            },
        })
    } else {
        None
    };
    // draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): "This field SHOULD be present for DRM systems
    // that require PSSH data (e.g., Widevine, PlayReady)." 生成器は Widevine と PlayReady に
    // pssh を必須とし、他の DRM システムは pssh の有無を混ぜる。
    let pssh_required = system_id == "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"
        || system_id == "9a04f079-9840-4286-ab92-e65be0885f95";
    let pssh = if pssh_required || noprop::sample_bool(ctx) {
        Some("AAEC".to_string())
    } else {
        None
    };
    let robustness = match noprop::sample_usize_in(ctx, 0..=2) {
        0 => None,
        1 => Some(String::new()),
        _ => Some("HW_SECURE_ALL".to_string()),
    };
    CmsfContentProtection {
        ref_id: format!("cp-{index}"),
        default_kids: if noprop::sample_bool(ctx) {
            vec![kid.clone(), kid]
        } else {
            vec![kid]
        },
        scheme: if noprop::sample_bool(ctx) {
            CmsfScheme::Cenc
        } else {
            CmsfScheme::Cbcs
        },
        drm_system: CmsfDrmSystem {
            system_id,
            la_url,
            cert_url,
            authz_url,
            pssh,
            robustness,
        },
    }
}

/// draft-ietf-moq-msf-02 §5.2.2 の制約を満たす namespace 文字列を生成する
///
/// 1 〜 3 個の非空 field を `/` で連結する。field が空にならず 32 fields を超えないため、
/// `parse_catalog_namespace` が受理する。JSON エスケープの往復も検証できるよう、ときどき
/// 引用符、backslash、制御文字、非 ASCII を含む field を混ぜる (NUL と `/` は §5.2.2 /
/// §11.2.1 が禁止するため含めない)。
fn sample_catalog_namespace(ctx: &mut noprop::TestCaseContext) -> String {
    let count = noprop::sample_usize_in(ctx, 1..=3);
    let fields = (0..count)
        .map(|_| {
            if noprop::sample_ratio(ctx, noprop::Ratio::new(1, 4)) {
                noprop::sample_choice(
                    ctx,
                    &[
                        "café",
                        "a\u{feff}b",
                        "日本語",
                        "a\"b",
                        "a\\b",
                        "a\nb",
                        "a\u{1}b",
                    ],
                )
                .to_string()
            } else {
                sample_name(ctx)
            }
        })
        .collect::<Vec<_>>();
    fields.join("/")
}

/// clone operation 用トラックを生成する (parentName 必須)
///
/// draft-ietf-moq-msf-02 §5.1.6 (Delta update): clone track は親の属性を継承し、
/// 再定義された属性のみ上書きする。packaging/isLive は省略可。
fn sample_clone_track(ctx: &mut noprop::TestCaseContext) -> MsfCloneTrack {
    let name = sample_name(ctx);
    let parent = sample_name(ctx);
    let include_pkg = noprop::sample_bool(ctx);
    let pkg = sample_packaging(ctx);
    let include_live = noprop::sample_bool(ctx);
    let is_live = noprop::sample_bool(ctx);
    let bitrate = sample_optional_u32(ctx);
    let avg_bitrate = sample_optional_u32(ctx);
    let max_gop_duration = sample_optional_u32(ctx);
    let max_group_duration = sample_optional_u32(ctx);
    let width = sample_optional_u32(ctx);
    let lang = sample_lang(ctx);
    // 暗号化 signaling は充足形と cipherSuite 欠如の代表形を生成する
    // (clone は欠如 reject を行わないため受理される。代表形のみで十分)
    let encrypted = noprop::sample_bool(ctx);
    let partial = noprop::sample_bool(ctx);
    // parent_namespace も draft-ietf-moq-msf-02 §5.2.2 の `/` 区切り namespace 制約を
    // 満たす必要があるため、有効な namespace だけを生成する
    let parent_namespace = if noprop::sample_bool(ctx) {
        Some(sample_catalog_namespace(ctx))
    } else {
        None
    };
    // draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): packaging と packagingMetadata の
    // 両方を明示した断片は version キーを必要とする。packaging を locmaf と明示するときは
    // version=0.4 を必ず入れる。packaging を省略した断片は親から継承し得るため検査されない。
    let packaging_metadata = if include_pkg && matches!(pkg, MsfPackaging::Locmaf) {
        Some(format!("version={LOCMAF_VERSION}"))
    } else {
        sample_packaging_metadata(ctx)
    };

    MsfCloneTrack {
        name,
        parent_name: parent,
        parent_namespace,
        packaging: if include_pkg { Some(pkg) } else { None },
        packaging_metadata,
        is_live: if include_live { Some(is_live) } else { None },
        namespace: None,
        event_type: None,
        role: None,
        target_latency: None,
        buffers: None,
        label: None,
        render_group: None,
        alt_group: None,
        accessible_window_time: None,
        keyframe_spacing: sample_optional_u32(ctx).map(|v| v as u64),
        init_ref: None,
        depends: None,
        template: sample_template(ctx),
        temporal_id: None,
        spatial_id: None,
        codec: None,
        mime_type: None,
        framerate: None,
        timescale: None,
        bitrate: bitrate.map(|v| v as u64),
        avg_bitrate: avg_bitrate.map(|v| v as u64),
        max_gop_duration: max_gop_duration.map(|v| v as u64),
        max_group_duration: max_group_duration.map(|v| v as u64),
        width: width.map(|v| v as u64),
        height: None,
        samplerate: None,
        channel_config: None,
        display_width: None,
        display_height: None,
        lang,
        track_duration: None,
        connection_uri: if noprop::sample_bool(ctx) {
            Some(sample_uri_like(ctx))
        } else {
            None
        },
        encryption_scheme: if encrypted {
            Some("moq-secure-objects".to_string())
        } else {
            None
        },
        // partial 時は cipherSuite のみ欠如させる (clone は欠如 reject しないため受理される)
        cipher_suite: if encrypted && !partial {
            Some("aes-128-gcm-sha256".to_string())
        } else {
            None
        },
        key_id: if encrypted {
            Some("key-1".to_string())
        } else {
            None
        },
        track_base_key: if encrypted {
            Some("AAEC".to_string())
        } else {
            None
        },
        auth_info: sample_auth_info(ctx),
        accessibility: if noprop::sample_bool(ctx) {
            Some(sample_accessibility(ctx))
        } else {
            None
        },
        // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): packaging を cmaf / locmaf と
        // 明示した断片だけ値を生成する。locmaf の断片は cmaf と同じ packaging に従うため
        // 同じフィールドが意味を持つ (draft-einarsson-moq-locmaf-02 §5)。cmaf / locmaf 以外と
        // 明示した断片は encode で拒否され、packaging 省略時は親の継承解決まで値域が確定
        // しないため、往復の対象にしない。値域 (maxGrp は 1〜2、maxObj は 1 以上) と
        // 大小関係を満たす組だけを作る。
        max_grp_sap_starting_type: if include_pkg
            && matches!(pkg, MsfPackaging::Cmaf | MsfPackaging::Locmaf)
        {
            Some(1 + u64::from(noprop::sample_u32(ctx) % 2))
        } else {
            None
        },
        max_obj_sap_starting_type: if include_pkg
            && matches!(pkg, MsfPackaging::Cmaf | MsfPackaging::Locmaf)
        {
            // maxGrpSapStartingType が 2 でも下回らないよう 2 以上にする
            Some(2 + u64::from(noprop::sample_u32(ctx) % 2))
        } else {
            None
        },
        content_protection_ref_ids: None,
        emsg: None,
    }
}

/// URI らしい文字列を生成する (`:` / `/` / `.` を含む)
fn sample_uri_like(ctx: &mut noprop::TestCaseContext) -> String {
    let host = sample_name(ctx);
    let port = noprop::sample_u32(ctx) % 65536;
    format!("moqt://{host}.example.com:{port}")
}

/// authInfo を生成する (None:Some = 3:1 の重み。値は string / object / 数値等を混ぜる)
fn sample_auth_info(ctx: &mut noprop::TestCaseContext) -> Option<Vec<MsfAuthInfo>> {
    if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
        return None;
    }
    // scheme は登録名・ RDNN 形・生成名を混ぜる
    fn sample_scheme(ctx: &mut noprop::TestCaseContext) -> String {
        match noprop::sample_usize_in(ctx, 0..=2) {
            0 => "cat".to_string(),
            1 => "com.example.custom-auth".to_string(),
            _ => sample_name(ctx),
        }
    }
    let count = noprop::sample_usize_in(ctx, 1..=2);
    let mut entries: Vec<MsfAuthInfo> = Vec::new();
    for _ in 0..count {
        // string / object / 数値 / 真偽値 / null / 配列 / エスケープ付きを混ぜる
        let value_raw = match noprop::sample_usize_in(ctx, 0..=6) {
            0 => b"\"x\"".to_vec(),
            1 => b"{}".to_vec(),
            2 => b"123".to_vec(),
            3 => b"true".to_vec(),
            4 => b"null".to_vec(),
            5 => b"[1,\"a\"]".to_vec(),
            _ => b"{\"token\":\"%id%\"}".to_vec(),
        };
        // authInfo の scheme は一意でなければならない (RFC 8259 §4)
        let mut scheme = sample_scheme(ctx);
        if entries.iter().any(|entry| entry.scheme == scheme) {
            scheme = format!("{scheme}-{}", entries.len());
        }
        entries.push(MsfAuthInfo { scheme, value_raw });
    }
    Some(entries)
}

/// accessibility 記述子列を生成する (空の場合あり。608 / 708 の実形状を混ぜる)
fn sample_accessibility(ctx: &mut noprop::TestCaseContext) -> Vec<MsfAccessibility> {
    // scheme は実 URN と生成名を混ぜる。値は実形状 2 種を混ぜる
    fn sample_scheme(ctx: &mut noprop::TestCaseContext) -> String {
        match noprop::sample_usize_in(ctx, 0..=2) {
            0 => "urn:scte:dash:cc:cea-608:2015".to_string(),
            1 => "urn:scte:dash:cc:cea-708:2015".to_string(),
            _ => sample_name(ctx),
        }
    }
    fn sample_access_value(ctx: &mut noprop::TestCaseContext) -> String {
        match noprop::sample_usize_in(ctx, 0..=2) {
            0 => "CC1=eng;CC3=spa".to_string(),
            1 => "1=lang:eng;2=lang:spa;3=lang:fra".to_string(),
            _ => "a\"b\\c".to_string(),
        }
    }
    let count = noprop::sample_usize_in(ctx, 0..=2);
    (0..count)
        .map(|_| MsfAccessibility {
            scheme: sample_scheme(ctx),
            value: sample_access_value(ctx),
        })
        .collect()
}

/// MsfTemplate を生成する (None:Some = 3:1 の重み)
fn sample_template(ctx: &mut noprop::TestCaseContext) -> Option<MsfTemplate> {
    if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
        return None;
    }
    Some(MsfTemplate {
        start_media_time: i64::from(noprop::sample_u32(ctx)),
        delta_media_time: i64::from(noprop::sample_u32(ctx)),
        start_group_id: noprop::sample_u32(ctx) as u64,
        start_object_id: noprop::sample_u32(ctx) as u64,
        delta_group_id: noprop::sample_u32(ctx) as u64,
        delta_object_id: noprop::sample_u32(ctx) as u64,
        start_wallclock: noprop::sample_u32(ctx) as u64,
        delta_wallclock: noprop::sample_u32(ctx) as u64,
    })
}

/// MsfInitDataKind を生成する
fn sample_init_data_kind(ctx: &mut noprop::TestCaseContext) -> MsfInitDataKind {
    noprop::sample_choice(ctx, &[MsfInitDataKind::Inline])
}

/// Base64 (RFC 4648 §4) として有効な文字列を生成する
fn sample_base64ish(ctx: &mut noprop::TestCaseContext) -> String {
    noprop::sample_choice(ctx, &["", "AAEC", "QUJD", "YWJjZA==", "AQIDBA=="]).to_string()
}

/// MsfInitData を生成する
fn sample_init_data(ctx: &mut noprop::TestCaseContext) -> MsfInitData {
    MsfInitData {
        id: sample_name(ctx),
        kind: sample_init_data_kind(ctx),
        data: sample_base64ish(ctx),
    }
}

/// initDataList を生成する (id の重複を除去する)
fn sample_init_data_list(ctx: &mut noprop::TestCaseContext) -> Vec<MsfInitData> {
    let count = noprop::sample_usize_in(ctx, 0..=3);
    let list = (0..count)
        .map(|_| sample_init_data(ctx))
        .collect::<Vec<_>>();
    let mut seen = std::collections::HashSet::new();
    list.into_iter()
        .filter(|e| seen.insert(e.id.clone()))
        .collect()
}

/// MsfRemoveTrack を生成する
fn sample_remove_track(ctx: &mut noprop::TestCaseContext) -> MsfRemoveTrack {
    MsfRemoveTrack {
        name: sample_name(ctx),
        namespace: None,
    }
}

/// MsfMediaTimelineEntry を生成する
fn sample_media_timeline_entry(ctx: &mut noprop::TestCaseContext) -> MsfMediaTimelineEntry {
    MsfMediaTimelineEntry {
        pts_ms: i64::from(noprop::sample_u32(ctx)),
        group_id: noprop::sample_u32(ctx) as u64,
        object_id: noprop::sample_u32(ctx) as u64,
        wallclock_ms: noprop::sample_u32(ctx) as u64,
    }
}

/// MsfEventIndex の種別 (0 = Location, 1 = WallclockMs, 2 = MediaPtsMs) を生成する
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): "Event timelines SHOULD use the
/// same index reference type for each record." 1 つの timeline の全 record で同じ種別を使う。
fn sample_event_index_kind(ctx: &mut noprop::TestCaseContext) -> u8 {
    let kind = noprop::sample_usize_in(ctx, 0..=2);
    u8::try_from(kind).expect("0..=2 は u8 に収まる")
}

/// 指定した種別の MsfEventIndex を生成する
fn sample_event_index(ctx: &mut noprop::TestCaseContext, kind: u8) -> MsfEventIndex {
    match kind {
        0 => MsfEventIndex::Location(
            noprop::sample_u32(ctx) as u64,
            noprop::sample_u32(ctx) as u64,
        ),
        1 => MsfEventIndex::WallclockMs(noprop::sample_u32(ctx) as u64),
        _ => MsfEventIndex::MediaPtsMs(i64::from(noprop::sample_u32(ctx))),
    }
}

/// 指定した index 種別の MsfEventTimelineEntry を生成する
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): data は任意の JSON 値。
fn sample_event_timeline_entry(
    ctx: &mut noprop::TestCaseContext,
    index_kind: u8,
) -> MsfEventTimelineEntry {
    let index = sample_event_index(ctx, index_kind);
    let data_raw = match noprop::sample_usize_in(ctx, 0..=5) {
        0 => {
            let v = noprop::sample_u32(ctx);
            format!(r#"{{"v":{v}}}"#).into_bytes()
        }
        1 => b"{}".to_vec(),
        2 => b"[1,2,3]".to_vec(),
        3 => br#""text""#.to_vec(),
        4 => b"42".to_vec(),
        _ => b"null".to_vec(),
    };
    MsfEventTimelineEntry { index, data_raw }
}

// ─── PBT (プロパティベーステスト) ─────────────────────────────────────────────────────────────────────

/// cmaf / locmaf の track の contentProtectionRefIDs を生成済みの entry に解決させる
///
/// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 各要素は root の
/// refID に解決できなければならず、cmaf / locmaf の track では空配列も拒否される。
/// 生成器は「値なし」「全 entry を参照」「一部の entry を参照」の 3 形態を作る。
fn satisfy_content_protection_refs(
    tracks: &mut [MsfTrack],
    publish_tracks: &mut [MsfTrack],
    entries: &[CmsfContentProtection],
    ctx: &mut noprop::TestCaseContext,
) {
    for track in tracks.iter_mut().chain(publish_tracks.iter_mut()) {
        if !matches!(track.packaging, MsfPackaging::Cmaf | MsfPackaging::Locmaf) {
            continue;
        }
        if entries.is_empty() {
            track.content_protection_ref_ids = None;
            continue;
        }
        match noprop::sample_choice(ctx, &[0u8, 1, 2]) {
            // 全 entry を参照する
            0 => {
                track.content_protection_ref_ids =
                    Some(entries.iter().map(|e| e.ref_id.clone()).collect());
            }
            // 一部の entry だけを参照する
            1 => {
                let index = noprop::sample_usize_in(ctx, 0..entries.len());
                track.content_protection_ref_ids = Some(vec![entries[index].ref_id.clone()]);
            }
            // 保護されていない track
            _ => {
                track.content_protection_ref_ids = None;
            }
        }
    }
}

/// cmaf / locmaf の track の initRef を、inline の initDataList entry へ揃える
///
/// draft-ietf-moq-cmsf-02 §3.1 (Initialization headers): cmaf の track は initRef を
/// 必須とし、参照先の initDataList entry は type が inline でなければならない。
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling) / §6 (CMAF Header Delivery):
/// locmaf の track も全 role で initRef を必須とするが、参照先の type は問わない。
/// PBT の生成器は track と initDataList を独立に作るため、カタログ全体ができた後に
/// cmaf / locmaf の track へ専用の inline entry を割り当てる。
fn satisfy_cmaf_or_locmaf_init_refs(
    tracks: &mut [MsfTrack],
    publish_tracks: &mut [MsfTrack],
    init_data_list: &mut Vec<MsfInitData>,
) {
    // cmaf / locmaf の track だけを対象に、既存の entry と衝突しない id を 1 件ずつ作る。
    // sample_name は [a-z][a-z0-9-]* しか生成しないため、`_` を含む接頭辞なら
    // 既存の id と衝突しない。
    for (index, track) in tracks
        .iter_mut()
        .chain(publish_tracks.iter_mut())
        .enumerate()
    {
        let prefix = match track.packaging {
            MsfPackaging::Cmaf => "_cmaf_init",
            MsfPackaging::Locmaf => "_locmaf_init",
            _ => continue,
        };
        let id = format!("{prefix}_{index}");
        init_data_list.push(MsfInitData {
            id: id.clone(),
            kind: MsfInitDataKind::Inline,
            data: "AAEC".to_string(),
        });
        track.init_ref = Some(id);
    }
}

/// depends を、生成済みカタログ内で解決できる track name / renderGroup に置き換える
///
/// draft-ietf-moq-msf-02 §5.2.15 (Dependencies): track name は依存元以外の track に
/// ちょうど 1 つ一致し、renderGroup はカタログ内に存在しなければならない。PBT の生成器は
/// 独立に track を作るため、カタログ全体ができた後に参照先を実在する値へ差し替える。
/// timeline は depends 非空が必須のため、候補が無ければ専用の renderGroup を足す。
fn rewrite_dependencies(
    tracks: &mut [MsfTrack],
    publish_tracks: &mut [MsfTrack],
    ctx: &mut noprop::TestCaseContext,
) {
    let all_names = tracks
        .iter()
        .chain(publish_tracks.iter())
        .map(|track| track.name.clone())
        .collect::<Vec<_>>();
    let mut render_groups = tracks
        .iter()
        .chain(publish_tracks.iter())
        .filter_map(|track| track.render_group)
        .collect::<Vec<_>>();
    // media timeline が個別名を列挙した後に別の track へ renderGroup が付くと参照規則に
    // 反するため、renderGroup が 1 つも無ければ先頭 track に作っておく
    if render_groups.is_empty()
        && let Some(first) = tracks.first_mut()
    {
        first.render_group = Some(0);
        render_groups.push(0);
    }

    let rewrite_one = |source: &mut MsfTrack, ctx: &mut noprop::TestCaseContext| {
        let source_name = source.name.clone();
        let valid_names = all_names
            .iter()
            .filter(|name| {
                name.as_str() != source_name
                    && all_names
                        .iter()
                        .filter(|candidate| *candidate == *name)
                        .count()
                        == 1
            })
            .cloned()
            .collect::<Vec<_>>();

        let is_media_timeline = source.packaging == MsfPackaging::MediaTimeline;
        let is_timeline = is_media_timeline || source.packaging == MsfPackaging::EventTimeline;
        let count = noprop::sample_usize_in(ctx, if is_timeline { 1..=2 } else { 0..=2 });
        let mut depends = Vec::new();
        for _ in 0..count {
            // media timeline が renderGroup を参照するときは所属 track の個別名を併記しない
            // (draft-ietf-moq-msf-02 §7.2)。renderGroup がある場合はグループ参照だけにする。
            if is_media_timeline && !render_groups.is_empty() {
                depends.push(MsfDependency::RenderGroup(noprop::sample_choice(
                    ctx,
                    &render_groups,
                )));
            } else if !valid_names.is_empty()
                && (render_groups.is_empty() || noprop::sample_bool(ctx))
            {
                depends.push(MsfDependency::TrackName(
                    noprop::sample_choice(ctx, &valid_names).clone(),
                ));
            } else if !render_groups.is_empty() {
                depends.push(MsfDependency::RenderGroup(noprop::sample_choice(
                    ctx,
                    &render_groups,
                )));
            }
        }
        if is_timeline && depends.is_empty() {
            // 既存の renderGroup と衝突しない値を足し、そのグループへの依存にする
            let fresh = render_groups.iter().max().map_or(0, |max| max + 1);
            source.render_group = Some(fresh);
            depends.push(MsfDependency::RenderGroup(fresh));
        }
        source.depends = depends;
    };

    for track in tracks.iter_mut() {
        rewrite_one(track, ctx);
    }
    for track in publish_tracks.iter_mut() {
        rewrite_one(track, ctx);
    }
}

/// カタログ内のグループ割当を一貫させる
///
/// renderGroup ごとに targetLatency 形と buffers 形のどちらかに揃え、同じグループの
/// トラックには同じ値を宣言させる。宣言する側と省略する側を混ぜ、省略が比較対象外で
/// あることも往復で確かめられるようにする (draft-ietf-moq-msf-02 §5.2.8 / §5.2.9)。
fn normalize_group_members(tracks: &mut [MsfTrack]) {
    let count = tracks.len();
    if count < 2 {
        return;
    }
    let split = count.div_ceil(2);
    for (index, track) in tracks.iter_mut().enumerate() {
        track.is_live = true;
        track.track_duration = None;
        let (render_group, alt_group, buffers_form) = if index < split {
            (Some(0), Some(2), false)
        } else {
            (Some(1), Some(3), true)
        };
        track.render_group = render_group;
        track.alt_group = alt_group;
        let local_index = if index < split { index } else { index - split };
        // グループの先頭は必ず宣言し、以降は宣言と省略を交互にする
        let declare = local_index == 0 || local_index % 2 == 0;
        if declare {
            if buffers_form {
                track.target_latency = None;
                track.buffers = Some(MsfBuffers {
                    target: Some(100),
                    min: None,
                    max: None,
                });
            } else {
                track.target_latency = Some(100);
                track.buffers = None;
            }
        } else {
            track.target_latency = None;
            track.buffers = None;
        }
    }
}

/// 同じ altGroup の cmaf track の streamMapping を揃える
///
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): 同じ altGroup の値を持つ track は同じ
/// streamMapping を使わなければならない。PBT の生成器は track ごとに独立して
/// packagingMetadata を作るため、カタログ全体ができた後に cmaf の track を揃える。
fn normalize_cmaf_stream_mapping(tracks: &mut [MsfTrack], publish_tracks: &mut [MsfTrack]) {
    let mut mappings: std::collections::HashMap<u64, StreamMapping> =
        std::collections::HashMap::new();
    for track in tracks.iter().chain(publish_tracks.iter()) {
        if !matches!(track.packaging, MsfPackaging::Cmaf) {
            continue;
        }
        let Some(group) = track.alt_group else {
            continue;
        };
        let mapping = track
            .stream_mapping()
            .expect("生成器の packagingMetadata は構文と値域を満たすこと")
            .unwrap_or(StreamMapping::Group);
        mappings.entry(group).or_insert(mapping);
    }
    for track in tracks.iter_mut().chain(publish_tracks.iter_mut()) {
        if !matches!(track.packaging, MsfPackaging::Cmaf) {
            continue;
        }
        let Some(group) = track.alt_group else {
            continue;
        };
        let mapping = mappings
            .get(&group)
            .copied()
            .expect("altGroup を集計した cmaf track が必ず存在すること");
        track.packaging_metadata = Some(format!("streamMapping={}", mapping.as_str()));
    }
}

/// 同じ altGroup の track が参照する contentProtection の scheme を揃える
///
/// draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme): "All tracks of a switching set MUST use
/// the same scheme." PBT の生成器は track ごとに独立して refID を選ぶため、カタログ全体が
/// できた後に altGroup ごとに最初の scheme へ揃える。scheme が合わない refID は外し、
/// 1 つも残らなければ保護されていない track として contentProtectionRefIDs を None にする。
fn normalize_alt_group_content_protection_scheme(
    tracks: &mut [MsfTrack],
    publish_tracks: &mut [MsfTrack],
    entries: &[CmsfContentProtection],
) {
    let mut group_scheme: std::collections::HashMap<u64, CmsfScheme> =
        std::collections::HashMap::new();
    for track in tracks.iter().chain(publish_tracks.iter()) {
        let Some(group) = track.alt_group else {
            continue;
        };
        let Some(ref ids) = track.content_protection_ref_ids else {
            continue;
        };
        for id in ids {
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry.ref_id.as_str() == id.as_str())
            {
                group_scheme.entry(group).or_insert(entry.scheme);
            }
        }
    }
    for track in tracks.iter_mut().chain(publish_tracks.iter_mut()) {
        let Some(group) = track.alt_group else {
            continue;
        };
        let Some(scheme) = group_scheme.get(&group).copied() else {
            continue;
        };
        let Some(ref ids) = track.content_protection_ref_ids else {
            continue;
        };
        let filtered: Vec<String> = ids
            .iter()
            .filter(|id| {
                entries
                    .iter()
                    .any(|entry| entry.ref_id.as_str() == id.as_str() && entry.scheme == scheme)
            })
            .cloned()
            .collect();
        track.content_protection_ref_ids = if filtered.is_empty() {
            None
        } else {
            Some(filtered)
        };
    }
}

/// グループの宣言値が異なるカタログを JSON で組み立てる
fn conflicting_group_catalog_json(group_field: &str, buffers_form: bool, publish: bool) -> Vec<u8> {
    let value_a = if buffers_form {
        r#""buffers":{"target":100}"#
    } else {
        r#""targetLatency":100"#
    };
    let value_b = if buffers_form {
        r#""buffers":{"target":200}"#
    } else {
        r#""targetLatency":200"#
    };
    let tracks = format!(
        r#"[{{"name":"a","packaging":"loc","isLive":true,"{group_field}":1,{value_a}}},{{"name":"b","packaging":"loc","isLive":true,"{group_field}":1,{value_b}}}]"#
    );
    let body = if publish {
        format!(r#""tracks":[],"publishTracks":{tracks}"#)
    } else {
        format!(r#""tracks":{tracks}"#)
    };
    format!(r#"{{"version":"{MSF_VERSION}",{body}}}"#).into_bytes()
}

/// グループ内で片方だけが値を宣言するカタログを JSON で組み立てる
fn omitted_group_catalog_json(group_field: &str, buffers_form: bool, publish: bool) -> Vec<u8> {
    let value = if buffers_form {
        r#""buffers":{"target":100}"#
    } else {
        r#""targetLatency":100"#
    };
    let tracks = format!(
        r#"[{{"name":"a","packaging":"loc","isLive":true,"{group_field}":1,{value}}},{{"name":"b","packaging":"loc","isLive":true,"{group_field}":1}}]"#
    );
    let body = if publish {
        format!(r#""tracks":[],"publishTracks":{tracks}"#)
    } else {
        format!(r#""tracks":{tracks}"#)
    };
    format!(r#"{{"version":"{MSF_VERSION}",{body}}}"#).into_bytes()
}

/// グループの宣言値が異なるカタログは encode と decode の両方が拒否する
#[test]
fn group_declaration_conflicts_are_rejected() {
    for group_field in ["renderGroup", "altGroup"] {
        for buffers_form in [false, true] {
            for publish in [false, true] {
                let json = conflicting_group_catalog_json(group_field, buffers_form, publish);
                assert!(
                    MsfCatalogDocument::decode(&json, MsfCompression::None).is_err(),
                    "decode は {group_field} の宣言値の不一致を拒否すること (buffers={buffers_form}, publish={publish})"
                );

                let a = {
                    let mut track = MsfTrack::new("a".to_string(), MsfPackaging::Loc, true);
                    if group_field == "renderGroup" {
                        track.render_group = Some(1);
                    } else {
                        track.alt_group = Some(1);
                    }
                    if buffers_form {
                        track.buffers = Some(MsfBuffers {
                            target: Some(100),
                            min: None,
                            max: None,
                        });
                    } else {
                        track.target_latency = Some(100);
                    }
                    track
                };
                let b = {
                    let mut track = MsfTrack::new("b".to_string(), MsfPackaging::Loc, true);
                    if group_field == "renderGroup" {
                        track.render_group = Some(1);
                    } else {
                        track.alt_group = Some(1);
                    }
                    if buffers_form {
                        track.buffers = Some(MsfBuffers {
                            target: Some(200),
                            min: None,
                            max: None,
                        });
                    } else {
                        track.target_latency = Some(200);
                    }
                    track
                };
                let mut catalog = MsfCatalog {
                    version: MSF_VERSION.to_string(),
                    generated_at: None,
                    is_complete: false,
                    tracks: Vec::new(),
                    publish_tracks: Vec::new(),
                    removed_tracks: Default::default(),
                    content_protections: Vec::new(),
                    init_data_list: Vec::new(),
                };
                if publish {
                    catalog.publish_tracks = vec![a, b];
                } else {
                    catalog.tracks = vec![a, b];
                }
                let document = MsfCatalogDocument::Full(catalog);
                assert!(
                    document.encode(MsfCompression::None).is_err(),
                    "encode は {group_field} の宣言値の不一致を拒否すること (buffers={buffers_form}, publish={publish})"
                );
            }
        }
    }
}

/// グループ内の省略は比較対象外として受理する
#[test]
fn group_omissions_are_accepted() {
    for group_field in ["renderGroup", "altGroup"] {
        for buffers_form in [false, true] {
            for publish in [false, true] {
                let json = omitted_group_catalog_json(group_field, buffers_form, publish);
                eprintln!("JSON の内容={:?}", String::from_utf8_lossy(&json));
                let decoded = MsfCatalogDocument::decode(&json, MsfCompression::None)
                    .unwrap_or_else(|e| {
                        panic!(
                            "省略との混在は受理すること: {e}; json={}",
                            String::from_utf8_lossy(&json)
                        )
                    });
                let encoded = decoded
                    .encode(MsfCompression::None)
                    .expect("省略との混在は encode できること");
                let redecoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                    .expect("encode したカタログを decode できること");
                assert_eq!(redecoded, decoded);
            }
        }
    }
}

/// Full catalog の encode → decode ラウンドトリップ
///
/// - トラック名は catalog 通して (tracks / publishTracks) namespace ごとに一意でなければならない (draft-ietf-moq-msf-02 §5.2.3 (Track name))
/// - isComplete: false はエンコード時に省略され、デコードで false に戻る
#[test]
fn full_catalog_roundtrip() -> noprop::TestResult {
    let locmaf_seen = std::cell::Cell::new(false);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let track_count = noprop::sample_usize_in(ctx, 4..=8);
        let tracks = (0..track_count)
            .map(|_| sample_track(ctx))
            .collect::<Vec<_>>();
        // トラック名の一意性を保証する (namespace, name) の組で重複排除
        let mut seen = std::collections::HashSet::new();
        let unique_tracks: Vec<_> = tracks
            .into_iter()
            .filter(|t| seen.insert((t.namespace.clone(), t.name.clone())))
            .collect();
        let mut init_data_list = sample_init_data_list(ctx);
        let generated_at = if noprop::sample_bool(ctx) {
            Some(noprop::sample_u32(ctx) as u64)
        } else {
            None
        };

        // publish_tracks も tracks と同じ (namespace, name) 重複排除を適用する (seen を共有)
        let publish_count = noprop::sample_usize_in(ctx, 2..=4);
        let mut publish_tracks: Vec<_> = (0..publish_count)
            .map(|_| sample_track(ctx))
            .filter(|t| seen.insert((t.namespace.clone(), t.name.clone())))
            .collect();
        let mut unique_tracks = unique_tracks;
        normalize_group_members(&mut unique_tracks);
        normalize_group_members(&mut publish_tracks);
        // draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): altGroup 内の cmaf track は
        // 同じ streamMapping を使う MUST がある。
        normalize_cmaf_stream_mapping(&mut unique_tracks, &mut publish_tracks);
        rewrite_dependencies(&mut unique_tracks, &mut publish_tracks, ctx);
        // draft-ietf-moq-cmsf-02 §3.1 (Initialization headers) / draft-einarsson-moq-locmaf-02
        // §5 (Catalog Signaling): cmaf / locmaf の track は initRef が必須である。
        // track を生成したら、inline の entry を用意して initRef を揃える。
        satisfy_cmaf_or_locmaf_init_refs(
            &mut unique_tracks,
            &mut publish_tracks,
            &mut init_data_list,
        );
        // draft-ietf-moq-cmsf-02 §5.2.1 / §5.2.2: contentProtections を生成し、
        // cmaf / locmaf の track の contentProtectionRefIDs を必ずその refID に解決させる。
        let content_protections = vec![
            sample_content_protection(ctx, 0),
            sample_content_protection(ctx, 1),
        ];
        satisfy_content_protection_refs(
            &mut unique_tracks,
            &mut publish_tracks,
            &content_protections,
            ctx,
        );
        // draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme): altGroup が同じ track 群は同じ
        // content protection scheme を使わなければならない。
        normalize_alt_group_content_protection_scheme(
            &mut unique_tracks,
            &mut publish_tracks,
            &content_protections,
        );
        if unique_tracks
            .iter()
            .chain(publish_tracks.iter())
            .any(|track| matches!(track.packaging, MsfPackaging::Locmaf))
        {
            locmaf_seen.set(true);
        }
        let doc = MsfCatalogDocument::Full(MsfCatalog {
            version: MSF_VERSION.to_string(),
            generated_at,
            // isComplete: false はフィールド未出力 → デコード後も false なのでラウンドトリップ可
            is_complete: false,
            tracks: unique_tracks,
            publish_tracks,
            removed_tracks: Default::default(),
            content_protections,
            init_data_list,
        });
        let encoded = doc
            .encode(shiguredo_moqt::msf::MsfCompression::None)
            .expect("encode に成功すること");
        let decoded =
            MsfCatalogDocument::decode(&encoded, shiguredo_moqt::msf::MsfCompression::None)
                .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded, doc);
        Ok(())
    })?;
    assert!(
        locmaf_seen.get(),
        "locmaf packaging の track が 1 つも生成されなかった\n{runner}"
    );
    Ok(())
}

/// isComplete: true の Full catalog ラウンドトリップ
#[test]
fn full_catalog_is_complete_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let generated_at = if noprop::sample_bool(ctx) {
            Some(noprop::sample_u32(ctx) as u64)
        } else {
            None
        };
        let doc = MsfCatalogDocument::Full(MsfCatalog {
            version: MSF_VERSION.to_string(),
            generated_at,
            is_complete: true,
            tracks: vec![],
            publish_tracks: Vec::new(),
            removed_tracks: Default::default(),
            content_protections: Vec::new(),
            init_data_list: Vec::new(),
        });
        let encoded = doc
            .encode(shiguredo_moqt::msf::MsfCompression::None)
            .expect("encode に成功すること");
        let decoded =
            MsfCatalogDocument::decode(&encoded, shiguredo_moqt::msf::MsfCompression::None)
                .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded, doc);
        Ok(())
    })?;
    Ok(())
}

/// authInfo.cat の Base64 / base64url とパディング有無のラウンドトリップ
///
/// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) と §5.2.43 (Token Delivery via URI) は
/// `authInfo.cat` と URI fragment の変数置換によるトークン配送を定め、
/// draft-ietf-moq-c4m-02 §8.2.1 (CAT Token Type) は CAT トークンの型を定める。
/// §11.1.1 (Reserved fragment parameters) は `cat` を "A base64 encoded C4M token" と定め、
/// RFC 4648 §4 / §5 の Base64 と base64url、パディングの有無を区別しない。
/// 任意のトークンバイト列をそれぞれの形式で JSON 文字列へ埋め込み、
/// `MsfAuthInfo::cat_token_value` が元のバイト列へ戻すことを確認する。
#[test]
fn auth_info_cat_token_value_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let len = noprop::sample_usize_in(ctx, 1..=64);
        let bytes: Vec<u8> = (0..len).map(|_| noprop::sample_u8(ctx)).collect();
        let encoded_values = [
            Base64::encode_string(&bytes),
            Base64Unpadded::encode_string(&bytes),
            Base64Url::encode_string(&bytes),
            Base64UrlUnpadded::encode_string(&bytes),
        ];
        for encoded in encoded_values {
            let info = MsfAuthInfo {
                scheme: "cat".to_string(),
                value_raw: format!("\"{encoded}\"").into_bytes(),
            };
            assert_eq!(
                info.cat_token_value(),
                Some(bytes.clone()),
                "authInfo.cat は {encoded} を元のトークンへデコードすること"
            );
        }
        Ok(())
    })?;
    Ok(())
}

/// Delta update の encode → decode ラウンドトリップ
///
/// add_tracks/remove_tracks/clone_tracks のうち少なくとも 1 つは非空にする
/// (draft-ietf-moq-msf-02 §5.3 (Delta updates))。
#[test]
fn delta_roundtrip() -> noprop::TestResult {
    // 3 操作すべてが空 (1/64 の確率) はデルタとして無効なため reject する
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let add_count = noprop::sample_usize_in(ctx, 0..=3);
        let remove_count = noprop::sample_usize_in(ctx, 0..=3);
        let clone_count = noprop::sample_usize_in(ctx, 0..=3);
        let add_tracks = (0..add_count)
            .map(|_| sample_track(ctx))
            .collect::<Vec<_>>();
        let remove_tracks = (0..remove_count)
            .map(|_| sample_remove_track(ctx))
            .collect::<Vec<_>>();
        let clone_tracks = (0..clone_count)
            .map(|_| sample_clone_track(ctx))
            .collect::<Vec<_>>();
        if add_tracks.is_empty() && remove_tracks.is_empty() && clone_tracks.is_empty() {
            ctx.reject_case();
        }
        let generated_at = noprop::sample_u32(ctx) as u64;
        // 操作を add → remove → clone の順で 1 つの operation object ずつ構築する
        let mut operations = Vec::new();
        if !add_tracks.is_empty() {
            operations.push(MsfDeltaOperation::Add { tracks: add_tracks });
        }
        if !remove_tracks.is_empty() {
            operations.push(MsfDeltaOperation::Remove {
                tracks: remove_tracks,
            });
        }
        if !clone_tracks.is_empty() {
            operations.push(MsfDeltaOperation::Clone {
                tracks: clone_tracks,
            });
        }
        let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
            generated_at,
            operations,
        });
        let encoded = doc
            .encode(shiguredo_moqt::msf::MsfCompression::None)
            .expect("encode に成功すること");
        let decoded =
            MsfCatalogDocument::decode(&encoded, shiguredo_moqt::msf::MsfCompression::None)
                .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded, doc);
        Ok(())
    })?;
    Ok(())
}

/// MsfMediaTimeline の encode → decode ラウンドトリップ
#[test]
fn media_timeline_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let entry_count = noprop::sample_usize_in(ctx, 0..=20);
        let mut entries = (0..entry_count)
            .map(|_| sample_media_timeline_entry(ctx))
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.pts_ms);
        let tl = MsfMediaTimeline(entries);
        let encoded = tl.encode();
        let decoded =
            MsfMediaTimeline::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded, tl);
        Ok(())
    })?;
    Ok(())
}

/// CmsfSapTypeRecord を生成する
///
/// draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline): SAP type は 0〜3、Group の最初の
/// Object (Object ID 0) では 1 か 2 である。生成器もこの値域を守る。
fn sample_cmsf_sap_type_record(ctx: &mut noprop::TestCaseContext) -> CmsfSapTypeRecord {
    let object_id = u64::from(noprop::sample_u32(ctx));
    let sap_type = if object_id == 0 {
        // Object ID 0 では 1 か 2 だけを許す
        if noprop::sample_weighted_index(ctx, &[1, 1]) == 0 {
            1
        } else {
            2
        }
    } else {
        u8::try_from(noprop::sample_usize_in(ctx, 0..=3)).expect("0..=3 は u8 に収まる")
    };
    CmsfSapTypeRecord {
        group_id: u64::from(noprop::sample_u32(ctx)),
        object_id,
        sap_type,
        time_ms: i64::from(noprop::sample_u32(ctx)),
    }
}

/// CmsfSapTypeRecord の列 → MsfEventTimeline → バイト列 → MsfEventTimeline → record の往復
#[test]
fn cmsf_sap_type_timeline_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let record_count = noprop::sample_usize_in(ctx, 0..=20);
        let records: Vec<CmsfSapTypeRecord> = (0..record_count)
            .map(|_| sample_cmsf_sap_type_record(ctx))
            .collect();
        let timeline = MsfEventTimeline::try_from(records.as_slice())
            .expect("record を timeline にできること");
        let encoded = timeline.encode().expect("timeline を encode できること");
        let decoded = MsfEventTimeline::decode(&encoded).expect("timeline を decode できること");
        assert_eq!(decoded, timeline, "encode / decode が一致すること");
        let roundtripped =
            Vec::<CmsfSapTypeRecord>::try_from(&decoded).expect("record に戻せること");
        assert_eq!(roundtripped, records, "record の往復が一致すること");
        Ok(())
    })?;
    Ok(())
}

/// MsfEventTimeline の encode → decode ラウンドトリップ
#[test]
fn event_timeline_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let entry_count = noprop::sample_usize_in(ctx, 0..=20);
        let index_kind = sample_event_index_kind(ctx);
        let entries = (0..entry_count)
            .map(|_| sample_event_timeline_entry(ctx, index_kind))
            .collect();
        let tl = MsfEventTimeline(entries);
        let encoded = tl.encode().expect("テストフィクスチャの前提条件を満たす");
        let decoded =
            MsfEventTimeline::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded, tl);
        Ok(())
    })?;
    Ok(())
}

// 「encode 結果が UTF-8」は JSON encoder が String から構築される以上ほぼ自明で、
// 値の正しさは roundtrip 系が実際の一致で検証しているため、独立した property としては持たない。

/// MsfMediaTimeline の gzip ラウンドトリップ
#[test]
fn media_timeline_gzip_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let entry_count = noprop::sample_usize_in(ctx, 0..=20);
        let mut entries = (0..entry_count)
            .map(|_| sample_media_timeline_entry(ctx))
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.pts_ms);
        let tl = MsfMediaTimeline(entries);
        let encoded = encode_media_timeline(&tl, MsfCompression::Gzip)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(&encoded[..2], &[0x1F, 0x8B]);
        let decoded = decode_media_timeline(&encoded, MsfCompression::Gzip)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded, tl);
        Ok(())
    })?;
    Ok(())
}

/// MsfEventTimeline の gzip ラウンドトリップ
#[test]
fn event_timeline_gzip_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let entry_count = noprop::sample_usize_in(ctx, 0..=20);
        let index_kind = sample_event_index_kind(ctx);
        let entries = (0..entry_count)
            .map(|_| sample_event_timeline_entry(ctx, index_kind))
            .collect();
        let tl = MsfEventTimeline(entries);
        let encoded = encode_event_timeline(&tl, MsfCompression::Gzip)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(&encoded[..2], &[0x1F, 0x8B]);
        let decoded = decode_event_timeline(&encoded, MsfCompression::Gzip)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded, tl);
        Ok(())
    })?;
    Ok(())
}

/// カタログ namespace の parse / serialize 往復
///
/// draft-ietf-moq-msf-02 §5.2.2 / §11.2: `/` 区切りの正規形を書いた文字列は、Track Namespace
/// に写像して戻すと同じ文字列になる。JSON エスケープを要する field も往復させる。
#[test]
fn catalog_namespace_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let value = sample_catalog_namespace(ctx);
        let namespace =
            parse_catalog_namespace(&value).expect("生成した namespace を解決できること");
        assert_eq!(
            serialize_catalog_namespace(&namespace).expect("カタログ形式に戻せること"),
            value,
            "parse / serialize が往復すること"
        );
        Ok(())
    })?;
    Ok(())
}

/// Media Timeline の depends 規則を単純な参照モデルで判定する
///
/// 各 renderGroup について、source 自身を除いた所属トラックを名前で参照した集合を調べ、
/// 「全所属を個別名で参照していて renderGroup を参照していない」場合と、
/// 「renderGroup を参照していて所属の一部を個別名で参照している」場合に違反とする。
fn media_timeline_rule_violated(tracks: &[MsfTrack]) -> bool {
    let mut groups: Vec<u64> = tracks
        .iter()
        .filter_map(|track| track.render_group)
        .collect();
    groups.sort_unstable();
    groups.dedup();
    for (source_index, source) in tracks.iter().enumerate() {
        if source.packaging != MsfPackaging::MediaTimeline {
            continue;
        }
        let referenced_names: std::collections::HashSet<&str> = source
            .depends
            .iter()
            .filter_map(|dependency| match dependency {
                MsfDependency::TrackName(name) => Some(name.as_str()),
                MsfDependency::RenderGroup(_) => None,
            })
            .collect();
        let referenced_groups: std::collections::HashSet<u64> = source
            .depends
            .iter()
            .filter_map(|dependency| match dependency {
                MsfDependency::RenderGroup(group) => Some(*group),
                MsfDependency::TrackName(_) => None,
            })
            .collect();
        for group in &groups {
            let members: Vec<usize> = tracks
                .iter()
                .enumerate()
                .filter(|(index, track)| {
                    *index != source_index && track.render_group == Some(*group)
                })
                .map(|(index, _)| index)
                .collect();
            if members.is_empty() {
                continue;
            }
            let all_members_referenced = members
                .iter()
                .all(|index| referenced_names.contains(tracks[*index].name.as_str()));
            let any_member_referenced = members
                .iter()
                .any(|index| referenced_names.contains(tracks[*index].name.as_str()));
            let group_referenced = referenced_groups.contains(group);
            if (all_members_referenced && !group_referenced)
                || (group_referenced && any_member_referenced)
            {
                return true;
            }
        }
    }
    false
}

/// Media Timeline の depends 検証が参照モデルと一致すること
///
/// 索引化した検証が、renderGroup の全所属を個別名で列挙する違反と、renderGroup 参照と
/// 個別名参照を併存させる違反を、単純な参照モデルと同じく検出することを検証する。
/// 生成する catalog は依存先の名前と group が必ず解決できるようにする。
#[test]
fn media_timeline_dependency_validation_matches_reference_model() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let mut tracks: Vec<MsfTrack> = Vec::new();
        let group_count = noprop::sample_usize_in(ctx, 0..=4);
        let mut group_ids: Vec<u64> = Vec::new();
        let mut group_track_names: Vec<String> = Vec::new();
        for group in 0..group_count {
            let group_id = noprop::sample_u64(ctx) % 1_000;
            group_ids.push(group_id);
            let member_count = noprop::sample_usize_in(ctx, 1..=3);
            for member in 0..member_count {
                let name = format!("g{group}_{member}");
                let mut track = MsfTrack::new(name.clone(), MsfPackaging::Loc, true);
                track.render_group = Some(group_id);
                tracks.push(track);
                group_track_names.push(name);
            }
        }
        // 依存先が存在しない場合は timeline を作らない (依存解決の検証は別の規則のため)
        if !tracks.is_empty() {
            let timeline_count = noprop::sample_usize_in(ctx, 1..=2);
            for timeline in 0..timeline_count {
                let mut depends: Vec<MsfDependency> = Vec::new();
                for name in &group_track_names {
                    if noprop::sample_bool(ctx) {
                        depends.push(MsfDependency::TrackName(name.clone()));
                    }
                }
                for group in &group_ids {
                    if noprop::sample_bool(ctx) {
                        depends.push(MsfDependency::RenderGroup(*group));
                    }
                }
                // media timeline は depends が必須。空なら先頭の group を参照する
                if depends.is_empty() {
                    depends.push(MsfDependency::RenderGroup(group_ids[0]));
                }
                let mut track =
                    MsfTrack::new(format!("tl{timeline}"), MsfPackaging::MediaTimeline, true);
                track.depends = depends;
                tracks.push(track);
            }
        }
        let expected_violation = media_timeline_rule_violated(&tracks);
        let mut catalog = MsfCatalog::new();
        catalog.tracks = tracks;
        let result = MsfCatalogDocument::Full(catalog).encode(MsfCompression::None);
        assert_eq!(
            result.is_err(),
            expected_violation,
            "Media Timeline の depends 検証が参照モデルと一致すること: {result:?}"
        );
        if let Err(error) = result {
            assert!(
                matches!(
                    error,
                    shiguredo_moqt::error::MessageError::InvalidCatalog(_)
                ),
                "違反は InvalidCatalog になること: {error:?}"
            );
        }
        Ok(())
    })?;
    Ok(())
}
