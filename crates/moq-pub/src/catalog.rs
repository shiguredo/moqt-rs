//! MSF カタログの送信と FETCH 応答
//!
//! ライブラリが組み立てた MSF カタログを catalog track に送信し、subscriber からの
//! FETCH に応答する。組み立ては `shiguredo_moqt::msf::catalog_builder` が担う。
//! draft-ietf-moq-msf-02 §5 (Catalog) に準拠する。

use shiguredo_moqt::loc::LocProperties;
use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::message_parameter::{LocationFilter, LocationFilterContext};
use shiguredo_moqt::msf::CmsfContentProtection;
use shiguredo_moqt::msf::catalog_builder::{
    AudioTrackParams, CATALOG_PUBLISHER_PRIORITY, CatalogSyncParams, VideoTrackParams,
    build_catalog_json,
};
use shiguredo_moqt::stream::subgroup::SubgroupIdMode;

use crate::error::{Error, Result};
use crate::stream_writer::{SubgroupWriter, WriteObjectResult};
use bytes::Bytes;
use tokio_moq::moqt_client::{DataPlaneHandle, ObjectFilterOutcome};
use tokio_moq::transport;

/// カタログ送信用パラメータ
pub struct CatalogParams<'a> {
    pub handle: &'a transport::StreamHandle,
    pub data_plane: &'a DataPlaneHandle,
    pub catalog_request_id: u64,
    pub catalog_alias: u64,
    /// カタログ最初の Object を載せる Group ID
    ///
    /// draft-ietf-moq-msf-02 §6.1 (Group numbering): Track の Group ID は一意で単調増加が
    /// MUST であり、publisher が再起動したときは以前に publish したどの Group ID よりも
    /// 大きい値から始めなければならない。Group ID を 0 に固定してはならない。
    pub group_id: u64,
    /// カタログ track の購読の Start Location (`MoqtClient::subscription_filter_start`)
    ///
    /// カタログは 1 Subgroup = 1 Object なので終端方法の判定結果は変わらない (省略があれば
    /// `SUBGROUP_HEADER` 未送信で RESET、配送すれば FIN)。複数 Object を持つ Subgroup と同じ
    /// 形で呼び出し側から値を渡しておく。
    pub start_location: Option<Location>,
    /// 音声・映像で共通の同期用メタデータ
    pub sync: CatalogSyncParams,
    /// URL の MSF fragment の `cat` から取り出した C4M 認可トークン
    ///
    /// SETUP の AUTHORIZATION TOKEN (0x03) として送るトークンであり、空でないときは
    /// 映像 / 音声の track に authInfo を載せる (draft-ietf-moq-msf-02 §5.2.42)。
    pub cat_tokens: &'a [Vec<u8>],
    /// カタログ root に載せる Content Protection
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): 保護された track を持つ配信は、
    /// root の配列に DRM システムごとの entry を載せる。平文の配信では空。
    pub content_protections: &'a [CmsfContentProtection],
    pub video: Option<VideoTrackParams<'a>>,
    pub audio: Option<AudioTrackParams<'a>>,
}

/// MSF カタログを構築して送信する
///
/// カタログトラックとして `params.group_id` の Object 0 に Full カタログを送信する。
/// 戻り値は送信したカタログの JSON バイト列である。MOQT relay が subscriber の
/// FETCH を転送してきた場合、publisher は同じバイト列を FETCH 応答として返すため、
/// 呼び出し側で保持する。
/// C4M 認可トークンで接続する配信は、映像 / 音声の track に authInfo を載せ、
/// 視聴側に同じ方式のトークンの提示を求める (draft-ietf-moq-msf-02 §5.2.42)。
/// draft-ietf-moq-msf-02 §5 (Catalog)
pub async fn send_catalog(params: CatalogParams<'_>) -> Result<Vec<u8>> {
    // 組み立ては `build_catalog_json` に任せ、移行後の再構築と同じ経路を通す
    let catalog_json = build_catalog_json(
        params.video.as_ref(),
        params.audio.as_ref(),
        params.sync,
        params.cat_tokens,
        params.content_protections,
    )?;
    // ログは URL と pssh を出さない helper に一本化する
    log_catalog_sent(&catalog_json);

    let result = publish_catalog_object(
        params.handle,
        params.data_plane,
        params.catalog_request_id,
        params.catalog_alias,
        params.group_id,
        &catalog_json,
        params.start_location,
    )
    .await;
    if let Some(error) = result.error {
        return Err(error);
    }
    if result.filter == Some(ObjectFilterOutcome::Skip) {
        // カタログがフィルタ不通過で届かないと subscriber は起動できないため、
        // 静かに飲み込まずエラーとして報告する
        return Err(Error::Other(
            "catalog object skipped by subscription filter".to_string(),
        ));
    }

    Ok(catalog_json)
}

/// 送信するカタログのログを出す
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2〜§5.2.1.4.5 の `laURL` / `certURL` / `pssh` と、
/// draft-ietf-moq-msf-02 §5.2.42 の authInfo は認証トークンを含み得る。値をログへ反射
/// させず、カタログ JSON のバイト長だけを残す。
fn log_catalog_sent(catalog_json: &[u8]) {
    tracing::info!("Sending MSF catalog ({} bytes)", catalog_json.len());
}

/// MSF カタログの JSON を 1 Object (Object ID 0) として Group に送信する
///
/// draft-ietf-moq-msf-02 §5 (Catalog): 各 Group の最初の Object (Object ID 0) は独立した
/// 完全なカタログでなければならず、独立した更新は新しい Group の先頭に置く。カタログの
/// 送り直しは新しい Group ID でこの関数を呼ぶ。
/// draft-ietf-moq-msf-02 §5 (Catalog) は「配信網の cache から落ちうる時間が過ぎたら
/// publish し直す」を SHOULD とするため、呼び出し側が間隔を決める。
///
/// 戻り値は購読フィルタの評価結果とワイヤ送信のエラーを分けた [`CatalogObjectResult`] で
/// ある。`ObjectFilterOutcome::Skip` はどの購読にも届かなかったことを示す
/// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §3.3.3 (Combining Filters))。
/// 送り直しでは Skip を正常系として扱い、同じ Location を再送しないために Group ID だけを
/// 進める。フィルタが Pass でも書き込みに失敗した場合、フィルタを通過した事実は
/// 購読者の Largest Object の記録条件に影響するため、`filter` と `error` を分けて返す。
pub async fn publish_catalog_object(
    handle: &transport::StreamHandle,
    data_plane: &DataPlaneHandle,
    catalog_request_id: u64,
    catalog_alias: u64,
    group_id: u64,
    catalog_json: &[u8],
    start_location: Option<Location>,
) -> CatalogObjectResult {
    // カタログを Subgroup Stream として送信する。Subgroup ID は 0 でなければならない
    // (draft-ietf-moq-msf-02 §5: すべてのカタログ更新は MOQT sub-group 0 に置く MUST)
    let writer = SubgroupWriter::new(
        handle,
        data_plane,
        catalog_request_id,
        catalog_alias,
        group_id,
        SubgroupIdMode::Zero,
        0,
        CATALOG_PUBLISHER_PRIORITY,
        false,
        start_location,
    )
    .await;
    let mut writer = match writer {
        Ok(writer) => writer,
        Err(error) => {
            return CatalogObjectResult {
                filter: None,
                error: Some(error),
            };
        }
    };
    let empty_props = LocProperties::new();
    // カタログ JSON は小さく、送信ごとに `Bytes` へ写す。SubgroupWriter 側で
    // 連結していたコピーをここへ移しただけで、コピー回数は変わらない。
    let catalog_bytes = Bytes::copy_from_slice(catalog_json);
    let write_result: WriteObjectResult = writer
        .write_object_with_result(&catalog_bytes, &empty_props)
        .await;
    // 書き込みが成功した場合だけ `finish` する (従来の挙動と同じ)。書き込みに失敗した
    // stream は Session へ終端を通知済みであり、ここで `finish` を呼ぶと別の失敗が重なる
    let finish_error = match write_result.error {
        Some(_) => None,
        None => writer.finish(start_location).await.err(),
    };
    CatalogObjectResult {
        filter: write_result.outcome,
        error: write_result.error.or(finish_error),
    }
}

/// カタログ Object 1 つを送った結果
///
/// `filter` は購読フィルタの評価結果 (判定まで進まなかった場合は `None`) であり、
/// `error` はワイヤ送信 (`finish` を含む) のエラーである。
pub struct CatalogObjectResult {
    /// 購読フィルタの評価結果
    pub filter: Option<ObjectFilterOutcome>,
    /// ワイヤ送信のエラー
    pub error: Option<Error>,
}

/// FETCH に応答するときの方針
///
/// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.2.1 (Fetch Object Delivery) /
/// §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER Parameter) に基づく。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogFetchResponse {
    /// 要求 range にカタログの Object が含まれる。FETCH_OK の応答範囲の終端は
    /// カタログ自身の Location (この track の Largest Object) になり、Object を 1 つ返す
    Object { end_location: Location },
    /// 要求 range にカタログの Object が含まれない。FETCH_OK の応答範囲の終端は
    /// 要求 range の終端になり、Object を返さずに FIN する
    Empty { end_location: Location },
    /// 開始 Location が Largest Object を超える、または range が空である。
    /// REQUEST_ERROR (INVALID_RANGE) を返す
    InvalidRange,
}

/// FETCH の Location Filter とカタログの Location から応答方針を決める
///
/// - フィルタ省略時は `{0, 0}` から Largest Object までを要求されたものとして扱う
///   (draft-ietf-moq-transport-23 §3.2)
/// - 開始 Location が Largest Object を超える場合は INVALID_RANGE が MUST (§3.2)
/// - range に Object が無い場合は空の FETCH 応答を返す (§3.2.1)
/// - 要求 range の外の Object を送ってはならない (§3.3.1)
///
/// `catalog` はこの publisher が publish 済みのカタログの Location であり、この track の
/// Largest Object でもある。
pub fn catalog_fetch_response(
    filter: Option<&LocationFilter>,
    catalog: Option<Location>,
) -> CatalogFetchResponse {
    // draft-ietf-moq-transport-23 §3.2: Object が 1 つも publish されていない track への
    // FETCH は INVALID_RANGE で拒否する。cmaf ではカタログ確定前がこの状態になる
    let Some(catalog) = catalog else {
        return CatalogFetchResponse::InvalidRange;
    };
    // フィルタ省略時は既定の start `{0, 0}` と End = Largest Object を使う (§3.2)
    let default_start = Location {
        group_id: 0,
        object_id: 0,
    };
    let start = match filter {
        None => default_start,
        Some(filter) => match filter.effective_start_location(Some(&catalog)) {
            Some(start) => start,
            None => return CatalogFetchResponse::InvalidRange,
        },
    };
    let end = match filter {
        None => catalog,
        Some(filter) => filter
            .effective_end_location(Some(&catalog), LocationFilterContext::Fetch)
            .unwrap_or(catalog),
    };
    // 開始 Location が Largest Object を超える、または range が空の場合は INVALID_RANGE
    if start > catalog || start > end {
        return CatalogFetchResponse::InvalidRange;
    }
    // カタログが要求 range に含まれるときだけ Object を返す
    if start <= catalog && catalog <= end {
        return CatalogFetchResponse::Object {
            end_location: catalog,
        };
    }
    CatalogFetchResponse::Empty { end_location: end }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// フィルタ省略の FETCH は `{0, 0}` から Largest Object までを要求したものとして扱うこと
    ///
    /// draft-ietf-moq-transport-23 §3.2 (Fetch): フィルタ省略時の range は `{0, 0}` と
    /// Largest Object。カタログがその範囲にあるため Object を返す。
    #[test]
    fn catalog_fetch_without_filter_serves_the_object() {
        let catalog = Location {
            group_id: 1_760_000_000_000,
            object_id: 0,
        };
        assert_eq!(
            catalog_fetch_response(None, Some(catalog)),
            CatalogFetchResponse::Object {
                end_location: catalog
            }
        );
    }

    /// カタログを含む絶対 range の FETCH は Object を返すこと
    ///
    /// draft-ietf-moq-transport-23 §3.5.1 (Dynamically Starting New Groups) の
    /// "observe the Largest Object in the response" パターンが要求する範囲である。
    #[test]
    fn catalog_fetch_with_range_containing_the_catalog_serves_the_object() {
        let catalog = Location {
            group_id: 1_760_000_000_000,
            object_id: 0,
        };
        let filter = LocationFilter::AbsoluteRangeWithEnd {
            start: Location {
                group_id: catalog.group_id,
                object_id: 0,
            },
            end_group_delta: 0,
            end_object: 0,
        };
        assert_eq!(
            catalog_fetch_response(Some(&filter), Some(catalog)),
            CatalogFetchResponse::Object {
                end_location: catalog
            }
        );
    }

    /// range の外にある FETCH は Object を返さず、要求 range の終端で空応答にすること
    ///
    /// draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery): 要求 range に Object が
    /// 無いときは uni stream を開いて FETCH_HEADER だけを送り FIN する。§3.3.1
    /// (Location Filters): publisher は要求 range の外の Object を送ってはならない。
    /// Group ID を 0 に固定して要求する古い形の FETCH がこれに該当する。
    #[test]
    fn catalog_fetch_outside_the_range_is_empty() {
        let catalog = Location {
            group_id: 1_760_000_000_000,
            object_id: 0,
        };
        let filter = LocationFilter::AbsoluteRangeWithEnd {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_delta: 0,
            end_object: 1,
        };
        assert_eq!(
            catalog_fetch_response(Some(&filter), Some(catalog)),
            CatalogFetchResponse::Empty {
                end_location: Location {
                    group_id: 0,
                    object_id: 1,
                }
            }
        );
    }

    /// 開始 Location が Largest Object を超える FETCH は INVALID_RANGE にすること
    ///
    /// draft-ietf-moq-transport-23 §3.2 (Fetch): "If no Objects have been published for the
    /// track or Start Location is greater than the Largest Object the publisher MUST return
    /// FETCH_ERROR with error code INVALID_RANGE."
    #[test]
    fn catalog_fetch_starting_after_the_catalog_is_invalid_range() {
        let catalog = Location {
            group_id: 1_760_000_000_000,
            object_id: 0,
        };
        let filter = LocationFilter::AbsoluteStart {
            start: Location {
                group_id: catalog.group_id + 1,
                object_id: 0,
            },
        };
        assert_eq!(
            catalog_fetch_response(Some(&filter), Some(catalog)),
            CatalogFetchResponse::InvalidRange
        );
    }

    /// カタログがまだ 1 つも publish されていない場合は INVALID_RANGE にすること
    ///
    /// draft-ietf-moq-transport-23 §3.2 (Fetch): "If no Objects have been published for the
    /// track ... the publisher MUST return FETCH_ERROR with error code INVALID_RANGE."
    /// cmaf ではカタログの確定前がこの状態になる。
    #[test]
    fn catalog_fetch_without_a_published_catalog_is_invalid_range() {
        assert_eq!(
            catalog_fetch_response(None, None),
            CatalogFetchResponse::InvalidRange
        );
        let filter = LocationFilter::AbsoluteStart {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
        };
        assert_eq!(
            catalog_fetch_response(Some(&filter), None),
            CatalogFetchResponse::InvalidRange
        );
    }

    /// 絶対 range の終端がカタログより手前の FETCH は空応答にすること
    ///
    /// 開始 Location は Largest Object 以下だが、終端がカタログに届かない範囲である。
    #[test]
    fn catalog_fetch_ending_before_the_catalog_is_empty() {
        let catalog = Location {
            group_id: 1_760_000_000_000,
            object_id: 0,
        };
        let filter = LocationFilter::AbsoluteRangeWithEnd {
            start: Location {
                group_id: 1_759_999_999_999,
                object_id: 0,
            },
            end_group_delta: 0,
            end_object: 0,
        };
        assert_eq!(
            catalog_fetch_response(Some(&filter), Some(catalog)),
            CatalogFetchResponse::Empty {
                end_location: Location {
                    group_id: 1_759_999_999_999,
                    object_id: 0,
                }
            }
        );
    }

    /// カタログの送信ログの helper が `certURL` / `laURL` / `pssh` の実値出さないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.2〜§5.2.1.4.5 の URL と PSSH は認証トークンを含み
    /// 得るため、カタログ JSON 全体ではなくバイト長だけをログに残す。`send_catalog` は
    /// この helper だけを使ってログを出す。カタログ JSON 自体には実値が入ることも確かめ、
    /// ログ側だけが伏せていることを固定する。
    #[test]
    fn the_catalog_log_helper_does_not_contain_urls_or_pssh_values() {
        use shiguredo_moqt::msf::{
            CMSF_FAIRPLAY_SYSTEM_ID, CmsfContentProtection, CmsfDrmSystem, CmsfDrmUrl, CmsfScheme,
            MSF_VERSION, MsfCatalog, MsfCatalogDocument, MsfCompression,
        };

        // 実在の KID をリテラルで書かないため、テストコード内で生成する
        let mut kid = [0u8; 16];
        for (index, byte) in kid.iter_mut().enumerate() {
            *byte = 0x30 + u8::try_from(index).expect("index が 16 未満であること");
        }
        let kid_text = {
            let mut text = String::new();
            for (index, byte) in kid.iter().enumerate() {
                if matches!(index, 4 | 6 | 8 | 10) {
                    text.push('-');
                }
                text.push_str(&format!("{byte:02x}"));
            }
            text
        };
        let cert_url = "https://example.com/fairplay/cert";
        let la_url = "https://example.com/license";
        let pssh = "ZmFpcnBsYXktcHNzaC1kYXRh";
        let catalog = MsfCatalog {
            version: MSF_VERSION.to_string(),
            generated_at: None,
            is_complete: false,
            tracks: Vec::new(),
            publish_tracks: Vec::new(),
            init_data_list: Vec::new(),
            content_protections: vec![CmsfContentProtection {
                ref_id: "cp-0".to_string(),
                default_kids: vec![kid_text],
                scheme: CmsfScheme::Cenc,
                drm_system: CmsfDrmSystem {
                    system_id: CMSF_FAIRPLAY_SYSTEM_ID.to_string(),
                    la_url: Some(CmsfDrmUrl {
                        url: la_url.to_string(),
                        kind: None,
                    }),
                    cert_url: Some(CmsfDrmUrl {
                        url: cert_url.to_string(),
                        kind: None,
                    }),
                    authz_url: None,
                    pssh: Some(pssh.to_string()),
                    robustness: None,
                },
            }],
            removed_tracks: Default::default(),
        };
        let json = MsfCatalogDocument::Full(catalog)
            .encode(MsfCompression::None)
            .expect("カタログを JSON にできること");
        let text = String::from_utf8(json.clone()).expect("カタログ JSON が UTF-8 であること");
        // 前提: カタログ JSON 自体には実値が載る
        assert!(
            text.contains(cert_url) && text.contains(la_url) && text.contains(pssh),
            "カタログ JSON が URL と pssh を持つこと: {text}"
        );

        let logs = capture_logs(|| log_catalog_sent(&json));
        assert!(
            logs.contains("Sending MSF catalog") && logs.contains(&format!("{} bytes", json.len())),
            "ログがカタログの送信とバイト長を示すこと: {logs}"
        );
        for value in [cert_url, la_url, pssh, text.as_str()] {
            assert!(!logs.contains(value), "ログに実値を出さないこと: {value}");
        }
    }

    /// テスト中に出力されたログを集める
    ///
    /// スレッドローカルの subscriber を設定するため、同期関数のログだけを集められる。
    fn capture_logs(f: impl FnOnce()) -> String {
        use std::sync::{Arc, Mutex};

        /// ログの出力先 (メモリ上のバッファ)
        #[derive(Clone, Default)]
        struct LogBuffer(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for LogBuffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .expect("ログの出力先を壊さないこと")
                    .extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buffer = LogBuffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = buffer.0.lock().expect("ログの出力先を壊さないこと").clone();
        String::from_utf8(bytes).expect("ログが UTF-8 であること")
    }
}
