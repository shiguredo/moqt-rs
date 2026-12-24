//! pipeline の単体テスト

use super::*;
use shiguredo_moqt::error::{PUBLISH_DONE_GOING_AWAY, PUBLISH_DONE_TRACK_ENDED};
use shiguredo_moqt::message_parameter::{
    LocationFilter, MessageParameter, MessageParameterValue, PARAM_RENDEZVOUS_TIMEOUT,
};
use shiguredo_moqt::msf::selection::select_track;
use shiguredo_moqt::msf::{MsfCatalog, MsfPackaging, parse_catalog_namespace};
use shiguredo_moqt::stream::subgroup::SubgroupIdMode;
use shiguredo_moqt::stream::subgroup::SubgroupObject;

/// テストで借用したバイト列を `Bytes` へ写す
fn bytes(data: &[u8]) -> Bytes {
    Bytes::copy_from_slice(data)
}

/// `Subscriber` 引き取りの処理分類を固定する
///
/// 検出元 (自分の再試行で `Accepted` を観測した task) は、session は受理済みの stream に
/// 対する 2 度目の SUBGROUP_HEADER を UNEXPECTED_MESSAGE (0x303) で拒否するため、
/// 常に再試行せずに復帰する。検出先は自分の再試行結果で処理を決める。
mod pending_subscriber_action_tests {
    use super::*;

    /// 検出元は再試行結果が既に定まっていない case でも復帰すること
    #[test]
    fn detected_self_resumes_without_retry() {
        assert!(
            matches!(
                pending_subscriber_action(true, None),
                PendingSubscriberAction::Resume
            ),
            "検出元は再試行せず復帰すること"
        );
    }

    /// 検出先が Accept したなら復帰すること
    #[test]
    fn cross_wake_with_accepted_resumes() {
        assert!(
            matches!(
                pending_subscriber_action(false, Some(&PendingSubscriberRetry::Accepted)),
                PendingSubscriberAction::Resume
            ),
            "自分の再試行の受理では復帰すること"
        );
    }

    /// 検出先が未知 alias なら task ローカルの保留継続になること
    #[test]
    fn cross_wake_with_unknown_alias_holds_locally() {
        assert!(
            matches!(
                pending_subscriber_action(false, Some(&PendingSubscriberRetry::UnknownTrackAlias)),
                PendingSubscriberAction::HoldLocal
            ),
            "未知 alias で保留を続けること"
        );
    }

    /// 検出先が破棄判定なら会計を閉じること
    #[test]
    fn cross_wake_with_discard_aborts() {
        assert!(
            matches!(
                pending_subscriber_action(false, Some(&PendingSubscriberRetry::Discarded)),
                PendingSubscriberAction::AbortDiscard
            ),
            "Discarded は会計を閉じて破棄すること"
        );
        assert!(
            matches!(
                pending_subscriber_action(false, Some(&PendingSubscriberRetry::FilteredOut)),
                PendingSubscriberAction::AbortDiscard
            ),
            "FilteredOut は会計を閉じて破棄すること"
        );
    }

    /// 検出先の再試行がエラーのときは会計を閉じずに破棄すること
    #[test]
    fn cross_wake_with_error_discards_quietly() {
        assert!(
            matches!(
                pending_subscriber_action(
                    false,
                    Some(&PendingSubscriberRetry::Error(
                        "subgroup header received for unknown stream id".to_string()
                    ))
                ),
                PendingSubscriberAction::DiscardQuietly
            ),
            "エラーは会計を閉じずに破棄すること (既存の Err 分岐と同じ)"
        );
    }

    /// 検出先で再試行が行われていない (誤用) のときは破棄に倒すこと
    #[test]
    fn cross_wake_without_retry_discards_quietly() {
        assert!(
            matches!(
                pending_subscriber_action(false, None),
                PendingSubscriberAction::DiscardQuietly
            ),
            "再試行の無い検出先は破棄に倒すこと"
        );
    }
}

/// 保持ループの終端観測の処理分類を固定する
///
/// FIN は保持を継続する (`draft-ietf-moq-transport-23` §3.1.3.1 の保持の目的を FIN 済み
/// stream でも果たす)。RESET_STREAM と Session の STOP_SENDING 指示は stream の内容が
/// 欠けている可能性があるため既存どおり abort する。
mod pending_hold_end_decision_tests {
    use super::*;

    /// FIN は保持を継続すること
    #[test]
    fn fin_keeps_holding() {
        assert!(
            matches!(
                pending_hold_end_decision(Some(&RequestStreamEnd::Fin)),
                PendingHoldEnd::KeepHoldingWithFin
            ),
            "FIN は保持を継続すること"
        );
    }

    /// RESET_STREAM は既存どおり abort すること
    #[test]
    fn reset_aborts() {
        assert!(
            matches!(
                pending_hold_end_decision(Some(&RequestStreamEnd::Reset {
                    error_code: None,
                    reliable_size: None,
                })),
                PendingHoldEnd::AbortDiscard
            ),
            "RESET_STREAM は abort すること"
        );
    }

    /// Session の STOP_SENDING 指示 (end が None) は既存どおり abort すること
    #[test]
    fn stop_sending_indication_aborts() {
        assert!(
            matches!(
                pending_hold_end_decision(None),
                PendingHoldEnd::AbortDiscard
            ),
            "STOP_SENDING 指示は abort すること"
        );
    }
}

use shiguredo_moqt::error::SESSION_MALFORMED_KEY_VALUE;
use shiguredo_moqt::loc::LocProperty;
use shiguredo_opus::{Application, Encoder, EncoderConfig, FrameDuration};

/// track ごとの最後の Location は最大値を残すこと
///
/// Group Order が降順の publisher や、FETCH で古い Object が後から届く場合に備え、
/// 単純な代入ではなく最大値を残す。
#[test]
fn last_received_locations_keep_the_maximum_per_track() {
    let mut locations = LastReceivedLocations::default();
    assert_eq!(
        locations.get(TrackKind::Video),
        None,
        "初期値は None であること"
    );

    locations.record(
        TrackKind::Video,
        Location {
            group_id: 3,
            object_id: 5,
        },
    );
    locations.record(
        TrackKind::Video,
        Location {
            group_id: 3,
            object_id: 2,
        },
    );
    assert_eq!(
        locations.get(TrackKind::Video),
        Some(Location {
            group_id: 3,
            object_id: 5,
        }),
        "同じ Group では Object ID の最大値を残すこと"
    );

    locations.record(
        TrackKind::Audio,
        Location {
            group_id: 1,
            object_id: 0,
        },
    );
    assert_eq!(
        locations.get(TrackKind::Audio),
        Some(Location {
            group_id: 1,
            object_id: 0,
        }),
        "track ごとに独立して記録すること"
    );
    assert_eq!(
        locations.get(TrackKind::Video),
        Some(Location {
            group_id: 3,
            object_id: 5,
        }),
        "他の track の記録で上書きしないこと"
    );
    assert_eq!(
        locations.get(TrackKind::Catalog),
        None,
        "記録していない track は None のままであること"
    );
}

/// request stream の GOAWAY が対象とする track を Request ID で判定すること
#[test]
fn goaway_request_kind_matches_the_request_id() {
    assert_eq!(
        goaway_request_kind(1, Some(1), Some(2), Some(3), Some(4)),
        Some(TrackKind::Catalog),
        "catalog の Request ID を判定できること"
    );
    assert_eq!(
        goaway_request_kind(2, Some(1), Some(2), Some(3), Some(4)),
        Some(TrackKind::Video),
        "映像の Request ID を判定できること"
    );
    assert_eq!(
        goaway_request_kind(3, Some(1), Some(2), Some(3), Some(4)),
        Some(TrackKind::Audio),
        "音声の Request ID を判定できること"
    );
    assert_eq!(
        goaway_request_kind(4, Some(1), Some(2), Some(3), Some(4)),
        Some(TrackKind::SapTimeline),
        "SAP Type timeline の Request ID を判定できること"
    );
    assert_eq!(
        goaway_request_kind(5, Some(1), Some(2), Some(3), Some(4)),
        None,
        "未知の Request ID は判定できないこと"
    );
    assert_eq!(
        goaway_request_kind(2, Some(1), None, None, None),
        None,
        "購読していない track の Request ID は判定できないこと"
    );
    assert_eq!(
        goaway_request_kind(0, None, Some(0), None, Some(4)),
        Some(TrackKind::Video),
        "catalog が恒久終了している場合は照合対象から外すこと (移行先で media request id 0 との衝突を防ぐ)"
    );
}

/// Malformed Track の終端では購読だけを恒久終了の対象にすること
///
/// FETCH の終端は同じ Track の購読の終端と別のイベントで届く。FETCH を購読として
/// 扱うと、まだ処理していない購読の終端を先に記録してしまう。
#[test]
fn malformed_track_subscription_kind_matches_only_subscriptions() {
    assert_eq!(
        malformed_track_subscription_kind(
            2,
            RequestKind::Subscribe,
            Some(1),
            Some(2),
            Some(3),
            Some(4)
        ),
        Some(TrackKind::Video),
        "購読の Request ID を判定できること"
    );
    assert_eq!(
        malformed_track_subscription_kind(
            4,
            RequestKind::Fetch,
            Some(1),
            Some(2),
            Some(3),
            Some(4)
        ),
        None,
        "FETCH は恒久終了の対象にしないこと"
    );
    assert_eq!(
        malformed_track_subscription_kind(
            9,
            RequestKind::Subscribe,
            Some(1),
            Some(2),
            Some(3),
            Some(4)
        ),
        None,
        "既に状態から外れた Request ID は対象にしないこと"
    );
}

/// request stream の GOAWAY が FETCH の Request ID も対象にできること
///
/// FETCH は応答の配送先を持たないため、購読の Request ID との照合では判定できない。
/// 再発行に必要な指定を保持する対応表で判定する。購読と FETCH の両方に同じ Request ID が
/// 現れることは Session の採番では起きないが、照合の優先順位を固定しておく。
#[test]
fn goaway_request_target_matches_fetches() {
    let fetch_request = FetchRequestTarget {
        target: SubscribeTarget {
            namespace: TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること"),
            track_name: b"video".to_vec(),
            auth_tokens: SubscribeAuthTokens::UrlTokens,
        },
        parameters: MessageParameters::new(),
    };
    let mut fetch_requests = HashMap::new();
    fetch_requests.insert(9, fetch_request);
    assert_eq!(
        goaway_request_target(1, Some(1), Some(2), Some(3), Some(4), &fetch_requests),
        Some(GoawayRequestTarget::Subscribe(TrackKind::Catalog)),
        "購読の Request ID を購読として判定すること"
    );
    assert_eq!(
        goaway_request_target(9, Some(1), Some(2), Some(3), Some(4), &fetch_requests),
        Some(GoawayRequestTarget::Fetch),
        "FETCH の Request ID を FETCH として判定すること"
    );
    assert_eq!(
        goaway_request_target(5, Some(1), Some(2), Some(3), Some(4), &fetch_requests),
        None,
        "どちらの対応表にも無い Request ID は判定できないこと"
    );
    assert_eq!(
        goaway_request_target(2, Some(1), Some(2), Some(3), Some(4), &fetch_requests),
        Some(GoawayRequestTarget::Subscribe(TrackKind::Video)),
        "購読と FETCH の両方に一致する場合は購読を優先すること"
    );
}

/// side session を共有するキーが接続先の違いを区別すること
///
/// 同じ URL を指す request だけが 1 本の side session を共有する。authority / path /
/// fragment のどれかが違えば別の session になる (`same_session_url` と同じ比較対象)。
#[test]
fn side_session_url_key_identifies_the_connection_target() {
    let base = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
        .expect("URL をパースできること");
    let same = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
        .expect("同じ URL をパースできること");
    assert_eq!(
        side_session_url_key(&base),
        side_session_url_key(&same),
        "同じ接続先は同じキーになること"
    );
    assert!(
        !side_session_url_key(&base).contains("moq-example--video"),
        "fragment の値をキーに含めないこと (cat の認可トークンをログに出さない)"
    );
    let other_fragment = parse_url("moqt://relay.example:443/live#msf:moq-example--audio")
        .expect("別 fragment の URL をパースできること");
    assert_ne!(
        side_session_url_key(&base),
        side_session_url_key(&other_fragment),
        "fragment が異なる URL は別の side session にすること"
    );
    let other_path = parse_url("moqt://relay.example:443/other#msf:moq-example--video")
        .expect("別 path の URL をパースできること");
    assert_ne!(
        side_session_url_key(&base),
        side_session_url_key(&other_path),
        "path が違えば別のキーになること"
    );
    let other_authority = parse_url("moqt://relay.example:444/live#msf:moq-example--video")
        .expect("別ポートの URL をパースできること");
    assert_ne!(
        side_session_url_key(&base),
        side_session_url_key(&other_authority),
        "authority が違えば別のキーになること"
    );
    let other_fragment = parse_url("moqt://relay.example:443/live#msf:moq-example--audio")
        .expect("別 fragment の URL をパースできること");
    assert_ne!(
        side_session_url_key(&base),
        side_session_url_key(&other_fragment),
        "fragment が違えば別のキーになること"
    );
    let no_fragment =
        parse_url("moqt://relay.example:443/live").expect("fragment 無しの URL をパースできること");
    assert_eq!(
        side_session_url_key(&no_fragment),
        "moqt://relay.example:443/live",
        "fragment が無いときは path までをキーにすること"
    );
}

/// catalog の変数置換に渡す fragment 文字列を組み立てること
#[test]
fn catalog_fragment_reconstructs_the_fragment_after_hash() {
    let url = parse_url("moqt://relay.example:443/live#msf:moq-example--catalog&cat=AQID")
        .expect("URL をパースできること");
    assert_eq!(
        catalog_fragment(&url),
        "msf:moq-example--catalog&cat=AQID",
        "fragment type と value を # 以降全体の形に戻すこと"
    );
    let with_query = parse_url(
        "moqt://relay.example:443/live?token=SECRETVALUE#msf:moq-example--catalog&cat=AQID",
    )
    .expect("query 付き URL をパースできること");
    assert_eq!(
        catalog_fragment(&with_query),
        "msf:moq-example--catalog&cat=AQID",
        "query を変数置換に含めないこと"
    );
    let no_fragment =
        parse_url("moqt://relay.example:443/live").expect("fragment 無しの URL をパースできること");
    assert_eq!(
        catalog_fragment(&no_fragment),
        "",
        "fragment が無い場合は空文字列にすること"
    );
}

/// 未サポートの MSF_COMPRESSION を拒否すること
#[test]
fn catalog_track_compression_rejects_unsupported_value() {
    use shiguredo_moqt::track_properties::{
        PROP_MSF_COMPRESSION, TrackProperty, TrackPropertyValue,
    };

    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(2),
    });
    let error = catalog_track_compression(&properties).expect_err("未サポート値はエラーになること");
    assert!(
        matches!(error, Error::Moqt(MessageError::UnsupportedCompression(2))),
        "未サポート値が UnsupportedCompression になること: {error:?}"
    );
}

/// authInfo から通常の per-track 購読経路で提示するトークンを解決すること
#[test]
fn media_track_auth_tokens_are_resolved_from_auth_info() {
    use shiguredo_moqt::msf::MsfAuthInfo;

    let namespace = test_namespace("moq-example");
    let mut video = track_with_namespace("vp8", None);
    video.width = Some(64);
    video.height = Some(48);
    let info = extract_video_info_for_test(&video, &namespace)
        .expect("authInfo が無い映像 track を取り出せること");
    assert_eq!(
        info.auth_tokens,
        TrackAuthTokens::Explicit(Vec::new()),
        "authInfo が無い track は空のトークン集合を明示すること"
    );

    video.auth_info = Some(vec![MsfAuthInfo {
        scheme: "cat".to_string(),
        value_raw: b"\"AQID\"".to_vec(),
    }]);
    let info = extract_video_info_for_test(&video, &namespace)
        .expect("有効な authInfo.cat を持つ映像 track を取り出せること");
    assert_eq!(
        info.auth_tokens,
        TrackAuthTokens::Explicit(vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])]),
        "authInfo.cat の値を CAT トークンにすること"
    );

    video.auth_info = Some(vec![MsfAuthInfo {
        scheme: "privacy-pass".to_string(),
        value_raw: b"{}".to_vec(),
    }]);
    let info = extract_video_info_for_test(&video, &namespace)
        .expect("利用可能なトークンが無い authInfo でも track 情報は取り出せること");
    assert_eq!(
        info.auth_tokens,
        TrackAuthTokens::Unavailable,
        "利用可能なトークンが無い authInfo は Unavailable にすること"
    );

    video.auth_info = Some(vec![MsfAuthInfo {
        scheme: "cat".to_string(),
        value_raw: b"123".to_vec(),
    }]);
    let info = extract_video_info_for_test(&video, &namespace)
        .expect("authInfo.cat が JSON 文字列でない場合も track 情報は取り出せること");
    assert_eq!(
        info.auth_tokens,
        TrackAuthTokens::Unavailable,
        "authInfo.cat が JSON 文字列でない場合は利用可能なトークンが無いものとすること"
    );

    let mut audio = track_with_namespace("opus", None);
    audio.samplerate = Some(48_000);
    audio.channel_config = Some("1".to_string());
    audio.auth_info = Some(vec![MsfAuthInfo {
        scheme: "cat".to_string(),
        value_raw: b"\"AQID\"".to_vec(),
    }]);
    let info = extract_audio_info_for_test(&audio, &namespace)
        .expect("有効な authInfo.cat を持つ音声 track を取り出せること");
    assert_eq!(
        info.auth_tokens,
        TrackAuthTokens::Explicit(vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])]),
        "音声 track でも authInfo.cat の値を CAT トークンにすること"
    );
}

/// query の認可トークンをキーに含めないこと
///
/// query は認可トークンを含み得るため、キーにはハッシュだけを入れる。query が異なる URL は
/// 別の side session にするため、キーも異ならせる。
#[test]
fn side_session_url_key_hides_query_tokens() {
    let base = parse_url("moqt://relay.example:443/live?token=SECRETVALUE#msf:moq-example--video")
        .expect("URL をパースできること");
    let key = side_session_url_key(&base);
    assert!(
        !key.contains("SECRETVALUE"),
        "キーに query の実値を含めないこと: {key}"
    );
    // query が無い場合との区別と、query 違いの区別
    let no_query = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
        .expect("query 無しの URL をパースできること");
    assert_ne!(
        key,
        side_session_url_key(&no_query),
        "query の有無を区別すること"
    );
    let other_query =
        parse_url("moqt://relay.example:443/live?token=OTHERVALUE#msf:moq-example--video")
            .expect("別 query の URL をパースできること");
    assert_ne!(
        key,
        side_session_url_key(&other_query),
        "query が違えば別のキーにすること"
    );
    // fragment が無く query だけの場合も実値を含めない
    let query_only = parse_url("moqt://relay.example:443/live?token=SECRETVALUE")
        .expect("fragment 無しの URL をパースできること");
    let key = side_session_url_key(&query_only);
    assert!(
        !key.contains("SECRETVALUE"),
        "fragment が無くても query の実値を含めないこと: {key}"
    );
    assert!(
        key.starts_with("moqt://relay.example:443/live?q="),
        "path は `?` より前を使うこと: {key}"
    );
    // 空の query と query 無しは別の接続先として扱う
    let empty_query =
        parse_url("moqt://relay.example:443/live?").expect("空 query の URL をパースできること");
    assert_ne!(
        side_session_url_key(&empty_query),
        side_session_url_key(&no_query),
        "空の query と query 無しを区別すること"
    );
}

/// 表示値が userinfo を除き、それ以外はキーと同じであること
///
/// userinfo はパスワードなどの機密値を含み得るため、ログには `@` より後ろだけを出す。
#[test]
fn side_session_url_display_hides_userinfo() {
    // userinfo を含まないキーは表示値も変わらない
    let plain = parse_url("moqt://relay.example:443/live?token=SECRETVALUE")
        .expect("URL をパースできること");
    let key = side_session_url_key(&plain);
    assert_eq!(
        side_session_url_display(&key),
        key,
        "userinfo を含まないキーは表示値も同じであること"
    );
    // userinfo を含むキーは `@` より前を落とし、query と fragment のハッシュは残す
    let url = parse_url(
        "moqt://alice:s3cr3t@relay.example:443/live?token=SECRETVALUE#msf:moq-example--video",
    )
    .expect("URL をパースできること");
    let key = side_session_url_key(&url);
    let display = side_session_url_display(&key);
    assert!(
        !display.contains("alice"),
        "userinfo のユーザ名を表示値に含めないこと: {display}"
    );
    assert!(
        !display.contains("s3cr3t"),
        "userinfo のパスワードを表示値に含めないこと: {display}"
    );
    assert!(
        !display.contains("SECRETVALUE"),
        "表示値に query の実値を含めないこと: {display}"
    );
    assert!(
        display.contains("relay.example:443"),
        "host と port は表示すること: {display}"
    );
    assert!(
        display.contains("?q="),
        "query のハッシュは表示値に残すこと: {display}"
    );
    assert!(
        display.contains('#'),
        "fragment のハッシュは表示値に残すこと: {display}"
    );
    // キー以外の入力は実値をそのまま返さない
    assert_eq!(
        side_session_url_display("https://alice:s3cr3t@relay.example/live?token=SECRETVALUE"),
        "moqt://<redacted>",
        "キー以外の入力は実値を返さないこと"
    );
}

/// PUBLISH_DONE の status code から disposition を判定すること
///
/// draft-ietf-moq-transport-23 §12.4 (Publish Done Codes)。`TRACK_ENDED` (0x2) は
/// 正常終端、`GOING_AWAY` (0x4) は移行に伴う終端、それ以外はエラー終結である。
/// 未知 code は §13 (Grease) の MUST に従い INTERNAL_ERROR に正規化されるため、
/// 分類はエラーとなる (UNKNOWN code 単体の分類の上限は session library が担う)。
#[test]
fn publish_done_disposition_matches_the_status_code() {
    assert_eq!(
        publish_done_kind(PUBLISH_DONE_TRACK_ENDED),
        PublishDoneKind::TrackEnded,
        "TRACK_ENDED は正常終端として扱うこと"
    );
    assert_eq!(
        publish_done_kind(PUBLISH_DONE_GOING_AWAY),
        PublishDoneKind::GoingAway,
        "GOING_AWAY は移行待ちとして扱うこと"
    );
    // その他の既知 code (INTERNAL_ERROR 0x0 / UNAUTHORIZED 0x1 / TOO_FAR_BEHIND 0x5 /
    // EXPIRED 0x6 / EXPIRED_AUTH_TOKEN 0x7 / UPDATE_FAILED 0x8 / EXCESSIVE_LOAD 0x9 /
    // MALFORMED_TRACK 0x12) はエラーとして扱う
    for code in [0x0, 0x1, 0x5, 0x6, 0x7, 0x8, 0x9, 0x12] {
        assert_eq!(
            publish_done_kind(code),
            PublishDoneKind::Error,
            "エラーの status code をエラー disposition にすること: code={code:#}"
        );
    }
    // 未知 code は §13 (Grease) MUST で INTERNAL_ERROR (0x0) に正規化される。
    // 呼び出し側は normalize_publish_done_code を先に通すため、分類はエラーになる
    assert_eq!(
        publish_done_kind(normalize_publish_done_code(0x18)),
        PublishDoneKind::Error,
        "未知 code は INTERNAL_ERROR に正規化してエラー disposition にすること"
    );
}

/// 空 URI の request stream GOAWAY だけ現在の session で再発行すること
///
/// `migration_target` は空 URI のとき現在の URL をそのまま返す。URL が同じなら同じ
/// session で再発行し、違えば専用タスクが確立した side session へ移行する。
#[test]
fn same_session_url_compares_authority_path_and_fragment() {
    let current = parse_url("moqt://relay.example:443/live#msf:moq-example--video")
        .expect("現在の URL をパースできること");
    let reused = tokio_moq::migration_target(&[], Some(1), &current)
        .expect("判断に失敗しないこと")
        .expect("移行先があること");
    assert!(
        same_session_url(&reused.url, &current),
        "空 URI は現在の URL と同じであること"
    );

    let other_path = parse_url("moqt://relay.example:443/other#msf:moq-example--video")
        .expect("別 path の URL をパースできること");
    assert!(
        !same_session_url(&other_path, &current),
        "path が違えば別の session であること"
    );
    let other_authority = parse_url("moqt://relay.example:444/live#msf:moq-example--video")
        .expect("別ポートの URL をパースできること");
    assert!(
        !same_session_url(&other_authority, &current),
        "authority が違えば別の session であること"
    );
}

/// 移行の開始判定が二重移行と連鎖を防ぐこと
///
/// 移行中に 2 回目の GOAWAY が届いても二重移行せず、時間窓内の移行回数が上限に達したら
/// 移行しない (接続の再試行ストームへの防御)。移行中は連鎖防止の記録も消費しない。
#[test]
fn begin_migration_prevents_duplicate_and_chained_migrations() {
    let now = Instant::now();
    let mut limiter = tokio_moq::MigrationLimiter::new(std::time::Duration::from_secs(600), 1);
    // 移行中は記録を消費しない
    assert_eq!(
        begin_migration(true, &mut limiter, now),
        MigrationStart::AlreadyInProgress,
        "移行中は二重移行しないこと"
    );
    assert_eq!(
        begin_migration(false, &mut limiter, now),
        MigrationStart::Start,
        "移行中に消費した記録が無いため開始できること"
    );
    // 同じ時間窓では上限に達している
    assert_eq!(
        begin_migration(false, &mut limiter, now),
        MigrationStart::RateLimited,
        "上限に達したら移行しないこと"
    );
    // 時間窓を過ぎれば再び移行できる
    assert_eq!(
        begin_migration(
            false,
            &mut limiter,
            now + std::time::Duration::from_secs(601)
        ),
        MigrationStart::Start,
        "時間窓を過ぎたら移行できること"
    );
}

/// 移行の再試行は期限が残っている間だけ続けること
///
/// 試行回数の上限は設けず、移行期限 (`MigrationDeadline`) で打ち切る。
#[test]
fn should_retry_migration_uses_the_deadline() {
    let base = Instant::now();
    let deadline = MigrationDeadline::after_goaway(base, 1000);
    assert!(
        should_retry_migration(deadline, base + std::time::Duration::from_millis(500)),
        "期限内なら再試行すること"
    );
    assert!(
        should_retry_migration(deadline, base + std::time::Duration::from_millis(999)),
        "期限の直前までは再試行すること"
    );
    assert!(
        !should_retry_migration(deadline, base + std::time::Duration::from_millis(1000)),
        "期限に達したら再試行しないこと"
    );
    assert!(
        !should_retry_migration(deadline, base + std::time::Duration::from_secs(2)),
        "期限を過ぎたら再試行しないこと"
    );
}

/// 移行の再試行の待ち時間は指数バックオフし、上限と残り時間で cap されること
///
/// タイトループを避けるため、待ち時間は必ず正になる (残り時間がある場合)。
#[test]
fn migration_retry_delay_backs_off_and_is_capped() {
    let enough = std::time::Duration::from_secs(10);
    assert_eq!(
        migration_retry_delay(0, enough),
        std::time::Duration::from_millis(200),
        "初回は 200ms 待つこと"
    );
    assert_eq!(
        migration_retry_delay(1, enough),
        std::time::Duration::from_millis(400),
        "2 回目は倍の 400ms 待つこと"
    );
    assert_eq!(
        migration_retry_delay(2, enough),
        std::time::Duration::from_millis(800),
        "3 回目は倍の 800ms 待つこと"
    );
    assert_eq!(
        migration_retry_delay(3, enough),
        std::time::Duration::from_millis(1000),
        "上限の 1 秒で頭打ちにすること"
    );
    assert_eq!(
        migration_retry_delay(u32::MAX, enough),
        std::time::Duration::from_millis(1000),
        "試行回数が大きくてもオーバーフローせず上限で頭打ちにすること"
    );
    assert_eq!(
        migration_retry_delay(0, std::time::Duration::from_millis(50)),
        std::time::Duration::from_millis(50),
        "残り時間が短ければ残り時間を上限にすること"
    );
    assert_eq!(
        migration_retry_delay(10, std::time::Duration::from_millis(300)),
        std::time::Duration::from_millis(300),
        "バックオフより残り時間が短ければ残り時間を返すこと"
    );
    assert_eq!(
        migration_retry_delay(0, std::time::Duration::ZERO),
        std::time::Duration::ZERO,
        "残り時間が無ければ待たないこと"
    );
}

/// テスト用: targetLatency 付きの track を作る
fn track_with_target_latency(target_latency: Option<u64>) -> MsfTrack {
    let mut track = MsfTrack::new(
        "video".to_string(),
        shiguredo_moqt::msf::MsfPackaging::Loc,
        true,
    );
    track.target_latency = target_latency;
    track
}

/// テスト用: render group を宣言した track を作る
fn track_in_render_group(render_group: Option<u64>, target_latency: Option<u64>) -> MsfTrack {
    let mut track = track_with_target_latency(target_latency);
    track.render_group = render_group;
    track
}

/// テスト用: 購読する track の情報を作る
fn subscribed_track(
    render_group: Option<u64>,
    target_latency: Option<u64>,
) -> SubscribedTrackLatency {
    SubscribedTrackLatency {
        render_group,
        target_latency,
    }
}

/// テスト用の namespace を v02 の `/` 区切り表現から解決する
fn test_namespace(value: &str) -> TrackNamespace {
    parse_catalog_namespace(value).expect("namespace を解決できること")
}

/// テスト用: locmaf の initDataList を持たないカタログ
fn empty_catalog() -> MsfCatalog {
    MsfCatalog::new()
}

/// テスト用: 除外されない映像 track の情報を取り出す
///
/// loc packaging の track は CMAF Header の取得を必要としないため、除外 (`Ok(None)`) は
/// 起きない。起きた場合はテストの前提が壊れている。
fn extract_video_info_for_test(
    track: &MsfTrack,
    namespace: &TrackNamespace,
) -> Result<VideoTrackInfo> {
    extract_video_info(track, namespace, &empty_catalog(), &[])?
        .ok_or_else(|| Error::Other("test video track must not be excluded".to_string()))
}

/// テスト用: 除外されない音声 track の情報を取り出す
fn extract_audio_info_for_test(
    track: &MsfTrack,
    namespace: &TrackNamespace,
) -> Result<AudioTrackInfo> {
    extract_audio_info(track, namespace, &empty_catalog(), &[])?
        .ok_or_else(|| Error::Other("test audio track must not be excluded".to_string()))
}

/// テスト用の track (codec と namespace だけを設定する)
fn track_with_namespace(codec: &str, namespace: Option<&str>) -> MsfTrack {
    let mut track = MsfTrack::new(
        "track".to_string(),
        shiguredo_moqt::msf::MsfPackaging::Loc,
        true,
    );
    track.codec = Some(codec.to_string());
    track.namespace = namespace.map(|value| value.to_string());
    track
}

/// namespace を宣言した track は宣言された namespace を購読に使う
///
/// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は track が宣言した namespace が継承した
/// namespace を上書きすると定める。MOQT の購読は Full Track Name に対して行うため
/// (draft-ietf-moq-transport-23 §2.4.1 (Track Naming))、catalog track の namespace を使うと
/// 別の track を購読するか DOES_NOT_EXIST になる。
#[test]
fn video_track_info_uses_declared_namespace() {
    let mut track = track_with_namespace("av01.0.04M.08", Some("moq-example/video"));
    track.width = Some(1920);
    track.height = Some(1080);
    let info = extract_video_info_for_test(&track, &test_namespace("moq-example"))
        .expect("トラック情報を取り出せること");
    assert_eq!(
        info.namespace,
        test_namespace("moq-example/video"),
        "宣言された namespace を使うこと"
    );
}

/// library の種別判定と example のデコード可否を組み合わせて選択すること
#[test]
fn catalog_track_selection_uses_library_classification_and_decoder_support() {
    let mut catalog = MsfCatalog::new();
    catalog
        .tracks
        .push(track_with_namespace("av01.0.08M.08", None));
    catalog.tracks.push(track_with_namespace("opus", None));
    assert!(
        select_track(
            &catalog,
            TrackRole::Video,
            decoder::is_supported_video_codec
        )
        .is_some(),
        "AV1 は映像として選ぶこと"
    );
    assert!(
        select_track(
            &catalog,
            TrackRole::Audio,
            decoder::is_supported_audio_codec
        )
        .is_some(),
        "Opus は音声として選ぶこと"
    );

    // library が video / audio と判定しても example がデコードできない codec は選ばない
    let mut catalog = MsfCatalog::new();
    catalog
        .tracks
        .push(track_with_namespace("avc3.640028", None));
    catalog.tracks.push(track_with_namespace("flac", None));
    assert!(
        select_track(
            &catalog,
            TrackRole::Video,
            decoder::is_supported_video_codec
        )
        .is_none()
    );
    assert!(
        select_track(
            &catalog,
            TrackRole::Audio,
            decoder::is_supported_audio_codec
        )
        .is_none()
    );

    // library が登録外と判定する codec は選ばない
    let mut catalog = MsfCatalog::new();
    catalog.tracks.push(track_with_namespace("av01x", None));
    catalog.tracks.push(track_with_namespace("opusx", None));
    catalog.tracks.push(track_with_namespace("opus.2", None));
    assert!(
        select_track(
            &catalog,
            TrackRole::Video,
            decoder::is_supported_video_codec
        )
        .is_none()
    );
    assert!(
        select_track(
            &catalog,
            TrackRole::Audio,
            decoder::is_supported_audio_codec
        )
        .is_none()
    );
}

/// 対応外の channelConfig を持つ音声 track を飛ばして次の候補を選ぶこと
///
/// この example のデコーダと録画器は mono / stereo だけを扱う。5.1 の track で起動全体を
/// 失敗させず、対応する音声 track があればそちらを選ぶ。
#[test]
fn audio_track_selection_skips_unsupported_channel_config() {
    let mut catalog = MsfCatalog::new();
    let mut surround = track_with_namespace("opus", None);
    surround.name = "surround".to_string();
    surround.role = Some("audio".to_string());
    surround.samplerate = Some(48_000);
    surround.channel_config = Some("6".to_string());
    catalog.tracks.push(surround);
    let mut stereo = track_with_namespace("opus", None);
    stereo.name = "stereo".to_string();
    stereo.role = Some("audio".to_string());
    stereo.samplerate = Some(48_000);
    stereo.channel_config = Some("2".to_string());
    catalog.tracks.push(stereo);

    let (info, _) = select_audio_info(&catalog, &test_namespace("moq-example"), &[]);
    let info = info.expect("対応する channelConfig の音声 track を選ぶこと");
    assert_eq!(info.track_name, "stereo");
    assert_eq!(info.channel_config, "2");
}

/// LOC 以外の packaging は media として選ばないこと
#[test]
fn catalog_track_selection_requires_loc_packaging() {
    let mut track = track_with_namespace("av01.0.04M.08", None);
    track.width = Some(1920);
    track.height = Some(1080);
    assert!(
        shiguredo_moqt::msf::selection::is_loc_packaging(&track),
        "既定の loc は選べること"
    );
    track.packaging = MsfPackaging::MediaTimeline;
    assert!(
        !shiguredo_moqt::msf::selection::is_loc_packaging(&track),
        "timeline は LOC として選ばないこと"
    );
    track.packaging = MsfPackaging::Catalog;
    assert!(
        !shiguredo_moqt::msf::selection::is_loc_packaging(&track),
        "catalog は LOC として選ばないこと"
    );
}

/// 予約 role がメディア種別と合わない track を選ばないこと
#[test]
fn catalog_track_selection_respects_reserved_roles() {
    let mut track = track_with_namespace("av01.0.04M.08", None);
    // role 無しと予約外の custom role は codec と packaging で選ぶ
    assert!(
        shiguredo_moqt::msf::selection::role_allows_video(&track)
            && shiguredo_moqt::msf::selection::role_allows_audio(&track)
    );
    track.role = Some("custom-role".to_string());
    assert!(
        shiguredo_moqt::msf::selection::role_allows_video(&track)
            && shiguredo_moqt::msf::selection::role_allows_audio(&track)
    );
    // 映像の予約 role
    for role in ["video", "signlanguage"] {
        track.role = Some(role.to_string());
        assert!(
            shiguredo_moqt::msf::selection::role_allows_video(&track),
            "映像として選ぶこと: {role}"
        );
        assert!(
            !shiguredo_moqt::msf::selection::role_allows_audio(&track),
            "音声として選ばないこと: {role}"
        );
    }
    // 音声の予約 role
    for role in ["audio", "audiodescription"] {
        track.role = Some(role.to_string());
        assert!(
            shiguredo_moqt::msf::selection::role_allows_audio(&track),
            "音声として選ぶこと: {role}"
        );
        assert!(
            !shiguredo_moqt::msf::selection::role_allows_video(&track),
            "映像として選ばないこと: {role}"
        );
    }
    // data はどちらでもない
    track.role = Some("data".to_string());
    assert!(
        !shiguredo_moqt::msf::selection::role_allows_video(&track)
            && !shiguredo_moqt::msf::selection::role_allows_audio(&track)
    );
}

/// 映像の width / height が u32 の範囲外ならエラーにすること
#[test]
fn video_track_info_rejects_out_of_range_dimensions() {
    let mut track = track_with_namespace("av01.0.04M.08", None);
    track.width = Some(u64::from(u32::MAX) + 1);
    track.height = Some(1080);
    assert!(
        extract_video_info_for_test(&track, &test_namespace("moq-example")).is_err(),
        "width の切り捨ては行わないこと"
    );
    track.width = Some(1920);
    track.height = Some(u64::from(u32::MAX) + 1);
    assert!(
        extract_video_info_for_test(&track, &test_namespace("moq-example")).is_err(),
        "height の切り捨ては行わないこと"
    );
}

/// 音声の samplerate が u32 の範囲外ならエラーにすること
#[test]
fn audio_track_info_rejects_out_of_range_samplerate() {
    let mut track = track_with_namespace("opus", None);
    track.channel_config = Some("2".to_string());
    track.samplerate = Some(u64::from(u32::MAX) + 1);
    assert!(
        extract_audio_info_for_test(&track, &test_namespace("moq-example")).is_err(),
        "samplerate の切り捨ては行わないこと"
    );
}

/// カタログの streamMapping を映像トラックの情報へ引き継ぐこと
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging
/// metadata): `streamMapping` がない場合は `group` と仮定する MUST。`object` は
/// 1 Object ごとに 1 Subgroup で届くモードである。
#[test]
fn video_track_info_reads_the_stream_mapping() {
    let mut track = track_with_namespace("av01.0.04M.08", None);
    track.width = Some(1920);
    track.height = Some(1080);
    assert_eq!(
        extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .expect("トラック情報を取り出せること")
            .stream_mapping,
        StreamMapping::Group,
        "packagingMetadata がない場合は group と仮定すること"
    );

    track.packaging_metadata = Some("streamMapping=object".to_string());
    assert_eq!(
        extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .expect("トラック情報を取り出せること")
            .stream_mapping,
        StreamMapping::Object,
        "streamMapping=object を object モードとして読むこと"
    );

    track.packaging_metadata = Some("streamMapping=group".to_string());
    assert_eq!(
        extract_video_info_for_test(&track, &test_namespace("moq-example"))
            .expect("トラック情報を取り出せること")
            .stream_mapping,
        StreamMapping::Group,
        "streamMapping=group を group モードとして読むこと"
    );
}

/// 不正な streamMapping を持つ映像トラックはエラーにすること
///
/// draft-ietf-moq-msf-02 §4.1.1 の許容値は `group` / `object` だけである。値を解釈できない
/// まま group と仮定すると、object モードの publisher を誤って group として受信する。
#[test]
fn video_track_info_with_invalid_stream_mapping_is_an_error() {
    let mut track = track_with_namespace("av01.0.04M.08", None);
    track.width = Some(1920);
    track.height = Some(1080);
    track.packaging_metadata = Some("streamMapping=spam".to_string());
    let error = extract_video_info_for_test(&track, &test_namespace("moq-example"))
        .err()
        .expect("不正な streamMapping はエラーになること");
    assert!(
        error.to_string().contains("invalid streamMapping"),
        "streamMapping の解釈失敗として分かること: {error}"
    );
}

/// namespace を宣言しない track は catalog track の namespace を継承する
///
/// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は宣言が無い場合に catalog track の
/// namespace を継承する MUST を定める。
#[test]
fn video_track_info_inherits_catalog_namespace() {
    let mut track = track_with_namespace("av01.0.04M.08", None);
    track.width = Some(1920);
    track.height = Some(1080);
    let info = extract_video_info_for_test(&track, &test_namespace("moq-example"))
        .expect("トラック情報を取り出せること");
    assert_eq!(
        info.namespace,
        test_namespace("moq-example"),
        "catalog track の namespace を継承すること"
    );
}

/// 解決できない namespace を宣言した track はエラーにする
///
/// カタログは publisher の契約であり、本 example は draft-ietf-moq-msf-02 §5.2.2 の
/// `/` 区切り表現を前提とするため、解決できない namespace を publisher のバグとして扱う。
/// 黙って catalog track の namespace を継承すると別の track を購読して気づかない誤動作になる。
#[test]
fn video_track_info_with_invalid_namespace_is_an_error() {
    let mut track = track_with_namespace("av01.0.04M.08", Some("moq-example//video"));
    track.width = Some(1920);
    track.height = Some(1080);
    let error = extract_video_info_for_test(&track, &test_namespace("moq-example"))
        .err()
        .expect("解決できない namespace はエラーになること");
    assert!(
        error.to_string().contains("invalid namespace"),
        "namespace の解決失敗として分かること: {error}"
    );
}

/// 空の namespace を宣言した映像 track はエラーにする
///
/// draft-ietf-moq-msf-02 §5.2.2 は少なくとも 1 つの空でない field を要求するため、
/// 空文字は namespace として解決できない。`tokio_moq::resolve_namespace` と同じ前提で、
/// 1 つ以上のフィールドを持つ namespace だけを扱う。
#[test]
fn video_track_info_with_empty_namespace_is_an_error() {
    let mut track = track_with_namespace("av01.0.04M.08", Some(""));
    track.width = Some(1920);
    track.height = Some(1080);
    let error = extract_video_info_for_test(&track, &test_namespace("moq-example"))
        .err()
        .expect("空の namespace はエラーになること");
    assert!(
        error.to_string().contains("MUST NOT be empty"),
        "空の namespace として分かること: {error}"
    );
}

/// 空の namespace を宣言した音声 track もエラーにする (映像と同じ扱い)
#[test]
fn audio_track_info_with_empty_namespace_is_an_error() {
    let mut track = track_with_namespace("opus", Some(""));
    track.samplerate = Some(48000);
    track.channel_config = Some("2".to_string());
    let error = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
        .err()
        .expect("空の namespace はエラーになること");
    assert!(
        error.to_string().contains("MUST NOT be empty"),
        "空の namespace として分かること: {error}"
    );
}

/// 音声 track でも宣言された namespace を購読に使う
#[test]
fn audio_track_info_uses_declared_namespace() {
    let mut track = track_with_namespace("opus", Some("moq-example/audio"));
    track.samplerate = Some(48000);
    track.channel_config = Some("2".to_string());
    let info = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
        .expect("トラック情報を取り出せること");
    assert_eq!(
        info.namespace,
        test_namespace("moq-example/audio"),
        "宣言された namespace を使うこと"
    );
}

/// 音声 track でも catalog track の namespace を継承する
#[test]
fn audio_track_info_inherits_catalog_namespace() {
    let mut track = track_with_namespace("opus", None);
    track.samplerate = Some(48000);
    track.channel_config = Some("2".to_string());
    let info = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
        .expect("トラック情報を取り出せること");
    assert_eq!(
        info.namespace,
        test_namespace("moq-example"),
        "catalog track の namespace を継承すること"
    );
}

/// 解決できない namespace を宣言した音声 track もエラーにする (映像と同じ扱い)
#[test]
fn audio_track_info_with_invalid_namespace_is_an_error() {
    let mut track = track_with_namespace("opus", Some("moq-example//audio"));
    track.samplerate = Some(48000);
    track.channel_config = Some("2".to_string());
    let error = extract_audio_info_for_test(&track, &test_namespace("moq-example"))
        .err()
        .expect("解決できない namespace はエラーになること");
    assert!(
        error.to_string().contains("invalid namespace"),
        "namespace の解決失敗として分かること: {error}"
    );
}

// カタログの targetLatency をそのまま読む
#[test]
fn catalog_target_latency_reads_the_value() {
    let tracks = [
        track_with_target_latency(Some(200)),
        track_with_target_latency(Some(200)),
    ];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
        Some(200),
        "render group を宣言していない track だけのときは全 track から値を読む"
    );
}

// targetLatency を持つ track が 1 つだけでも読む
#[test]
fn catalog_target_latency_ignores_tracks_without_the_value() {
    let tracks = [
        track_with_target_latency(None),
        track_with_target_latency(Some(150)),
    ];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
        Some(150),
        "値を持つ track だけを見る"
    );
}

// どの track も targetLatency を持たなければ None になる
#[test]
fn catalog_target_latency_is_none_without_the_value() {
    let tracks = [track_with_target_latency(None)];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
        None,
        "値が無ければ時間軸は自分の遅れだけを使う"
    );
}

// 値が食い違うときは大きい方を採る (表示の遅れを短くしないため)
#[test]
fn catalog_target_latency_takes_the_larger_value() {
    let tracks = [
        track_with_target_latency(Some(100)),
        track_with_target_latency(Some(300)),
    ];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
        Some(300),
        "食い違うときは大きい方を採る"
    );
}

// i64 に収まらない値は targetLatency として扱わない
#[test]
fn catalog_target_latency_ignores_values_out_of_range() {
    let tracks = [track_with_target_latency(Some(u64::MAX))];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(None, None)]),
        None,
        "i64 に収まらない値は無いものとして扱う"
    );
}

// 同じ render group の別の track が宣言した値を採る (購読 track 自身は値を持たなくてもよい)
#[test]
fn catalog_target_latency_reads_the_value_of_another_track_in_the_group() {
    let tracks = [
        // 購読する映像 (group 1 を宣言し targetLatency は省略)
        track_in_render_group(Some(1), None),
        // 同じ group の別の track (購読しない音声)
        track_in_render_group(Some(1), Some(500)),
    ];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(Some(1), None)]),
        Some(500),
        "同じ render group の track が宣言した値を採ること"
    );
}

// 購読 track が group を宣言しているときは、購読しない group の値に引っ張られない
#[test]
fn catalog_target_latency_ignores_unsubscribed_render_groups() {
    let tracks = [
        track_in_render_group(Some(1), Some(100)),
        track_in_render_group(None, Some(200)),
        // 購読しない group 9 のより大きい値
        track_in_render_group(Some(9), Some(900)),
    ];
    assert_eq!(
        catalog_target_latency_ms(
            &tracks,
            &[
                subscribed_track(Some(1), Some(100)),
                subscribed_track(None, Some(200)),
            ],
        ),
        Some(200),
        "購読する track が group を宣言しているときは購読しない group の値を見ないこと"
    );
}

// 購読しない track は対象から外れる
#[test]
fn subscribed_track_latencies_excludes_tracks_not_subscribed() {
    let video = subscribed_track(Some(1), Some(100));
    let audio = subscribed_track(Some(2), Some(500));
    let only_video = subscribed_track_latencies(Some(video), Some(audio), true, false);
    assert_eq!(
        only_video.len(),
        1,
        "音声を購読しないときは音声の情報を渡さないこと"
    );
    assert_eq!(
        only_video[0].render_group,
        Some(1),
        "購読する映像の情報だけを渡すこと"
    );
    let only_audio = subscribed_track_latencies(Some(video), Some(audio), false, true);
    assert_eq!(
        only_audio.len(),
        1,
        "映像を購読しないときは映像の情報を渡さないこと"
    );
    assert_eq!(
        only_audio[0].render_group,
        Some(2),
        "購読する音声の情報だけを渡すこと"
    );
}

// 購読する track の render group だけが対象になる (購読しない track の group の値は採らない)
#[test]
fn catalog_target_latency_uses_the_subscribed_render_group() {
    let tracks = [
        // 購読する映像 (group 1)
        track_in_render_group(Some(1), Some(100)),
        // --no-audio で購読しない音声 (group 2)
        track_in_render_group(Some(2), Some(500)),
    ];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(Some(1), Some(100))]),
        Some(100),
        "購読しない render group の値は採らないこと"
    );
}

// 購読する track が複数の render group にまたがるときは大きい方を採る
#[test]
fn catalog_target_latency_takes_the_larger_value_across_subscribed_groups() {
    let tracks = [
        track_in_render_group(Some(1), Some(100)),
        track_in_render_group(Some(3), Some(300)),
    ];
    assert_eq!(
        catalog_target_latency_ms(
            &tracks,
            &[
                subscribed_track(Some(1), Some(100)),
                subscribed_track(Some(3), Some(300)),
            ],
        ),
        Some(300),
        "時間軸は映像と音声で 1 つの値を使うため大きい方を採ること"
    );
}

// 片方だけが render group を宣言しているとき、宣言していない側の値も対象に残る
#[test]
fn catalog_target_latency_keeps_the_value_of_a_track_without_render_group() {
    let tracks = [
        track_in_render_group(Some(1), None),
        track_in_render_group(None, Some(200)),
    ];
    assert_eq!(
        catalog_target_latency_ms(
            &tracks,
            &[
                subscribed_track(Some(1), None),
                subscribed_track(None, Some(200)),
            ],
        ),
        Some(200),
        "render group を宣言していない購読 track の値を落とさないこと"
    );
}

// 購読する track が 1 つも render group を宣言していないときは全 track を見る (従来の挙動)
#[test]
fn catalog_target_latency_falls_back_to_all_tracks_without_render_group() {
    let tracks = [
        track_in_render_group(None, Some(100)),
        track_in_render_group(Some(2), Some(900)),
    ];
    assert_eq!(
        catalog_target_latency_ms(&tracks, &[subscribed_track(None, Some(100))]),
        Some(900),
        "group が分からないときは安全側に倒して全 track の最大値を採ること"
    );
}

// timestamp が None なら時刻は決まらない
#[test]
fn loc_timestamp_us_returns_none_when_timestamp_is_none() {
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(None, Some(48_000)),
        None,
        "timestamp が None なら時刻は決まらない"
    );
}

// timescale が 0 のときは Timescale が無いものとして扱い、Timestamp をマイクロ秒とする
#[test]
fn loc_timestamp_us_treats_zero_timescale_as_microseconds() {
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(100), Some(0)),
        Some(100),
        "timescale が 0 なら Timestamp をそのままマイクロ秒として扱う"
    );
}

// TIMESTAMP が無ければ種類も無い
#[test]
fn timestamp_kind_of_returns_none_without_a_timestamp() {
    assert_eq!(
        shiguredo_moqt::loc::timestamp_kind(None, None),
        TimestampKind::None,
        "TIMESTAMP が無ければ種類は無い"
    );
    assert_eq!(
        shiguredo_moqt::loc::timestamp_kind(None, Some(48_000)),
        TimestampKind::None,
        "TIMESTAMP が無ければ TIMESCALE があっても種類は無い"
    );
}

// TIMESCALE が無い TIMESTAMP は壁時計の時刻である
#[test]
fn timestamp_kind_of_returns_wall_clock_without_a_timescale() {
    assert_eq!(
        shiguredo_moqt::loc::timestamp_kind(Some(1_700_000_000_000_000), None),
        TimestampKind::WallClock,
        "TIMESCALE が無ければ TIMESTAMP は Unix epoch からのマイクロ秒である"
    );
}

// TIMESCALE がある TIMESTAMP は publisher のメディア時刻である
#[test]
fn timestamp_kind_of_returns_media_time_with_a_timescale() {
    assert_eq!(
        shiguredo_moqt::loc::timestamp_kind(Some(48_000), Some(48_000)),
        TimestampKind::MediaTime,
        "TIMESCALE があれば TIMESTAMP はメディア時刻である"
    );
    assert_eq!(
        shiguredo_moqt::loc::timestamp_kind(Some(100), Some(0)),
        TimestampKind::MediaTime,
        "TIMESCALE が 0 でも TIMESCALE があるものとしてメディア時刻にする"
    );
}

// timescale が None のときは Timestamp を Unix epoch からのマイクロ秒として扱う
// (draft-ietf-moq-loc-05 §2.3.1.1)
#[test]
fn loc_timestamp_us_treats_missing_timescale_as_microseconds() {
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(1_700_000_000_000_000), None),
        Some(1_700_000_000_000_000),
        "timescale が None なら Timestamp は epoch マイクロ秒である"
    );
}

// 通常の値で正しくマイクロ秒に変換する
#[test]
fn loc_timestamp_us_converts_normal_values() {
    // 1_000_000 / 1_000_000 * 1_000_000 = 1_000_000
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(1_000_000), Some(1_000_000)),
        Some(1_000_000),
        "timestamp と timescale が等しければ 1 秒 (1_000_000 us)"
    );
    // 音声のサンプル数として解釈される例: 48_000 / 48_000 = 1 秒
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(48_000), Some(48_000)),
        Some(1_000_000),
        "Timescale があるときはその時間軸の値として換算する"
    );
}

// 巨大な Timestamp でもオーバーフローせず i64::MAX に飽和する (旧実装は debug で panic した)
#[test]
fn loc_timestamp_us_saturates_on_huge_timestamp() {
    // 1e13 * 1_000_000 = 1e19 > i64::MAX (約 9.2e18) なので飽和する
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(10_000_000_000_000), Some(1)),
        Some(i64::MAX),
        "巨大な Timestamp は i64::MAX に飽和する"
    );
    // u64::MAX でも panic せず飽和する
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(u64::MAX), Some(1)),
        Some(i64::MAX),
        "u64::MAX でも panic せず飽和する"
    );
    // Timescale が無いときは換算しないため、そのまま飽和する
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(u64::MAX), None),
        Some(i64::MAX),
        "Timescale が無いときも i64::MAX に飽和する"
    );
}

// 巨大な Timescale でも符号ラップせず正しく計算する
#[test]
fn loc_timestamp_us_does_not_wrap_on_huge_timescale() {
    // u64::MAX * 1_000_000 / u64::MAX = 1_000_000 (u128 中間計算でオーバーフローしない)
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(u64::MAX), Some(u64::MAX)),
        Some(1_000_000),
        "巨大な Timescale でも符号ラップせず正しく計算する"
    );
}

// i64 範囲に収まる大きな値は飽和せずそのまま返す
#[test]
fn loc_timestamp_us_returns_large_value_without_saturation() {
    // 9e12 * 1_000_000 = 9e18 < i64::MAX (約 9.223e18) なので飽和しない
    assert_eq!(
        shiguredo_moqt::loc::timestamp_us(Some(9_000_000_000_000), Some(1)),
        Some(9_000_000_000_000_000_000),
        "i64 に収まる大きな値は飽和せずそのまま返す"
    );
}

// 壁時計の TIMESTAMP (Timescale が無い) では、到着と TIMESTAMP の差を入力の遅れとする
//
// LOC の Timestamp / Timescale から壁時計の時刻を求める `loc_wall_clock_us` と、
// 到着との差を求める `receive_input_lag_us` を合成して、Timescale 0 の遅れの値を固定する。
// 2 つの関数を別々に試すと、Timescale 0 の遅れの値が残らない。
#[test]
fn receive_input_lag_us_measures_the_wall_clock_timestamp() {
    assert_eq!(
        receive_input_lag_us(
            loc_wall_clock_us(Some(1_000_000), None, 1_000_000),
            1_250_000
        ),
        Some(250_000),
        "到着の壁時計から TIMESTAMP を引いた値をマイクロ秒で返す"
    );
    // Timescale が 0 のときも Timescale が無いものとして扱う (loc_timestamp_us と同じ規則)
    assert_eq!(
        receive_input_lag_us(
            loc_wall_clock_us(Some(1_000_000), Some(0), 1_000_000),
            1_250_000
        ),
        Some(250_000),
        "Timescale が 0 なら壁時計として測る"
    );
    // 到着が TIMESTAMP より前の音 (配信側の時計が先へ進んでいる) は負になる
    assert_eq!(
        receive_input_lag_us(
            loc_wall_clock_us(Some(2_000_000), None, 2_000_000),
            1_000_000
        ),
        Some(-1_000_000),
        "到着のほうが早いときは負の遅れになる"
    );
}

// TIMESTAMP が無い音と、Timescale がある (メディア時刻である) 音では測れない
#[test]
fn receive_input_lag_us_returns_none_when_the_timestamp_is_not_a_wall_clock() {
    assert_eq!(
        receive_input_lag_us(loc_wall_clock_us(None, None, 0), 1_250_000),
        None,
        "TIMESTAMP が無い音では測れない"
    );
    assert_eq!(
        receive_input_lag_us(loc_wall_clock_us(None, Some(48_000), 0), 1_250_000),
        None,
        "TIMESTAMP が無い音では Timescale があっても測れない"
    );
    assert_eq!(
        receive_input_lag_us(
            loc_wall_clock_us(Some(48_000), Some(48_000), 1_000_000),
            1_250_000
        ),
        None,
        "Timescale がある音はメディア時刻であり壁時計と対応しないため測れない"
    );
}

/// テスト用: OpusHead を構築する (RFC 7845 §5.1 のフォーマット)
fn build_test_opus_head(sample_rate: u32, channels: u8) -> Vec<u8> {
    shiguredo_moqt::loc::audio_config::OpusHead::new(sample_rate, channels).encode()
}

/// PROP_VIDEO_FRAME_MARKING の I ビットでキーフレームを判定できる (RFC 9626 §3.2)
#[test]
fn extract_video_keyframe_reads_i_bit() {
    use shiguredo_moqt::loc::LocProperty;

    // 1 octet 形式は |S|E|I|D|0 0 0 0| であり、I ビット (0x20) が独立フレームを表す
    for (marking, expected) in [
        (0xE0u8, true),
        (0xC0, false),
        (0x20, true),
        (0x00, false),
        (0xA0, true),
    ] {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(vec![marking]),
        });
        let bytes = props
            .encode()
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            extract_video_keyframe(Some(&bytes)),
            Ok(Some(expected)),
            "marking={marking:#04x} の I ビット判定"
        );
    }
}

/// PROP_VIDEO_FRAME_MARKING が無ければ Ok(None)、切り詰めはエラー
#[test]
fn extract_video_keyframe_handles_absent_and_truncated() {
    let props = LocProperties::new();
    let bytes = props
        .encode()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        extract_video_keyframe(Some(&bytes)),
        Ok(None),
        "持たなければ Ok(None) であること"
    );
    assert_eq!(
        extract_video_keyframe(None),
        Ok(None),
        "properties 自体が無ければ Ok(None) であること"
    );
    assert_eq!(
        extract_video_keyframe(Some(&[0xFF, 0xFF, 0xFF])),
        Err(MessageError::UnexpectedEof),
        "切り詰められた properties は UnexpectedEof であること"
    );
}

/// キーフレーム判定は PROP_VIDEO_FRAME_MARKING を優先し、無ければ PROP_VIDEO_CONFIG で代用する
///
/// 録画と復号順の判定が同じ規則を使うことを固定する。
#[test]
fn is_video_keyframe_falls_back_to_video_config() {
    use shiguredo_moqt::loc::LocProperty;

    // PROP_VIDEO_FRAME_MARKING があればその I ビットを使う (PROP_VIDEO_CONFIG の有無より優先)
    let mut marked = LocProperties::new();
    marked.push(LocProperty {
        prop_id: PROP_VIDEO_FRAME_MARKING,
        value: LocPropertyValue::Bytes(vec![0xC0]),
    });
    let marked_bytes = marked
        .encode()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        is_video_keyframe(Some(&marked_bytes), Some(&[0x01])),
        Ok(false),
        "I ビットが立っていなければキーフレームとしないこと"
    );

    // PROP_VIDEO_FRAME_MARKING が無ければ PROP_VIDEO_CONFIG の有無で代用する
    let props = LocProperties::new();
    let bytes = props
        .encode()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        is_video_keyframe(Some(&bytes), Some(&[0x01])),
        Ok(true),
        "Video Config を持つ Object をキーフレームとみなすこと"
    );
    assert_eq!(
        is_video_keyframe(Some(&bytes), None),
        Ok(false),
        "Video Config を持たなければキーフレームとしないこと"
    );
    assert_eq!(
        is_video_keyframe(None, Some(&[0x01])),
        Ok(true),
        "Properties が無くても Video Config があればキーフレームとみなすこと"
    );

    // 書式違反は「キーフレームでない」に潰さない
    assert_eq!(
        is_video_keyframe(Some(&[0xFF, 0xFF, 0xFF]), None),
        Err(MessageError::UnexpectedEof),
        "切り詰められた properties は UnexpectedEof であること"
    );
}

/// PROP_AUDIO_CONFIG の抽出: 付与されていればバイト列が取り出せる
#[test]
fn extract_audio_config_returns_bytes_when_present() {
    use shiguredo_moqt::loc::{LocProperty, LocPropertyValue, PROP_AUDIO_CONFIG};
    let head = build_test_opus_head(48_000, 1);
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_AUDIO_CONFIG,
        value: LocPropertyValue::Bytes(head.clone()),
    });
    let encoded = props.encode().expect("encode に成功すること");
    assert_eq!(
        extract_audio_config(Some(&encoded)),
        Ok(Some(head)),
        "Audio Config のバイト列が取り出せること"
    );
}

/// PROP_AUDIO_CONFIG の抽出: 無ければ Ok(None)
#[test]
fn extract_audio_config_returns_none_when_absent() {
    let props = LocProperties::new();
    let encoded = props.encode().expect("encode に成功すること");
    assert_eq!(
        extract_audio_config(Some(&encoded)),
        Ok(None),
        "Audio Config が無ければ Ok(None) であること"
    );
    assert_eq!(
        extract_audio_config(None),
        Ok(None),
        "properties 自体が無ければ Ok(None) であること"
    );
}

/// PROP_AUDIO_CONFIG の抽出: 切り詰められた properties は UnexpectedEof
///
/// `[0xFF, 0xFF, 0xFF]` は 8 バイト形 varint の途中終端であり、プロパティ無しの
/// `Ok(None)` とは区別される (呼び出し側はセッションを閉じる)。
#[test]
fn extract_audio_config_reports_eof_on_truncated_properties() {
    assert_eq!(
        extract_audio_config(Some(&[0xFF, 0xFF, 0xFF])),
        Err(MessageError::UnexpectedEof),
        "切り詰められた properties は UnexpectedEof であること"
    );
}

/// PROP_VIDEO_CONFIG の抽出: LOC の Public Properties から parameter set を取り出せる
///
/// draft-ietf-moq-loc-05 §2.2 (MOQ Object Mapping) は LOC の Public Properties を
/// MOQ Object Properties に載せると規定する。Subgroup 経路と FETCH 経路の両方が
/// この関数を通して H.264/H.265 の AVCDecoderConfigurationRecord を取り出す。
#[test]
fn extract_video_config_returns_config() {
    use shiguredo_moqt::loc::LocProperty;

    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_VIDEO_CONFIG,
        value: LocPropertyValue::Bytes(vec![0x01, 0x64, 0x00, 0x1F]),
    });
    let bytes = props
        .encode()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        extract_video_config(Some(&bytes)),
        Ok(Some(vec![0x01, 0x64, 0x00, 0x1F])),
        "PROP_VIDEO_CONFIG のバイト列を取り出せること"
    );
}

/// LOC の書式違反 (Video Frame Marking の宣言長 5) は MalformedKeyValue
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、理解している型の
/// Length/Value が定義と一致しない場合に MALFORMED_KEY_VALUE (0x6) で
/// セッションを閉じる MUST を定める。Video Frame Marking の Length は 1-4 バイト
/// (draft-ietf-moq-loc-05 §2.3.2.2 (Video Frame Marking)) である。
/// 書式違反をプロパティ無しに潰さないことを固定する。
#[test]
fn extract_video_config_reports_key_value_formatting_error() {
    // LocProperties::encode は違反値を拒否するため、生バイト列を組み立てる
    // (Properties Length = 7 = delta 1 バイト + Length 1 バイト + 値 5 バイト)
    let mut bytes = vec![0x07, 0x09, 0x05];
    bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05]);
    let err = extract_video_config(Some(&bytes)).expect_err("書式違反はエラーになること");
    assert!(
        matches!(err, MessageError::MalformedKeyValue(_)),
        "Video Frame Marking の宣言長違反は MalformedKeyValue であること: {err:?}"
    );
}

/// PROP_VIDEO_CONFIG の抽出: Properties 自体が無ければ Ok(None)
#[test]
fn extract_video_config_returns_none_when_absent() {
    assert_eq!(
        extract_video_config(None),
        Ok(None),
        "properties 自体が無ければ Ok(None) であること"
    );
}

/// PROP_VIDEO_CONFIG の抽出: 切り詰められた properties は UnexpectedEof
#[test]
fn extract_video_config_reports_eof_on_truncated_properties() {
    assert_eq!(
        extract_video_config(Some(&[0xFF, 0xFF, 0xFF])),
        Err(MessageError::UnexpectedEof),
        "切り詰められた properties は UnexpectedEof であること"
    );
}

/// PROP_VIDEO_CONFIG の抽出: 他の Bytes プロパティしか無ければ Ok(None)
///
/// PROP_AUDIO_CONFIG も奇数 ID の Bytes 値であるため、prop_id を見ずに値型だけで
/// 判定する実装でも取り出せてしまう。prop_id の判定が効いていることを固定する。
#[test]
fn extract_video_config_ignores_other_bytes_properties() {
    use shiguredo_moqt::loc::LocProperty;

    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_AUDIO_CONFIG,
        value: LocPropertyValue::Bytes(vec![0xAA, 0xBB]),
    });
    let bytes = props
        .encode()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        extract_video_config(Some(&bytes)),
        Ok(None),
        "PROP_AUDIO_CONFIG しか無ければ Ok(None) であること"
    );
}

/// PROP_VIDEO_CONFIG の抽出: 持たない場合は Ok(None)
#[test]
fn extract_video_config_returns_none_without_config() {
    use shiguredo_moqt::loc::LocProperty;

    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(1),
    });
    let bytes = props
        .encode()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        extract_video_config(Some(&bytes)),
        Ok(None),
        "VIDEO_CONFIG を持たない Properties は Ok(None) であること"
    );
}

/// LOC の書式違反 (Audio Level 256) は MalformedKeyValue
///
/// Audio Level は 8 bit 範囲 (draft-ietf-moq-loc-05 §2.3.3.2 (Audio Level)) のため、256 は
/// §8.3 (Key-Value-Pair Structure) の書式違反になる。Audio Config / Timestamp /
/// Timescale の抽出も同じ扱いであることを固定する。
#[test]
fn extract_audio_fields_report_key_value_formatting_error() {
    // Properties Length = 3 / delta=0x0C (Audio Level) / vi64 の 256 (2 バイト形)
    let mut bytes = vec![0x03, 0x0C];
    shiguredo_moqt::varint::encode(256, &mut bytes);
    assert_eq!(
        usize::from(bytes[0]),
        bytes.len() - 1,
        "宣言した Properties Length と実データ長が一致すること"
    );
    let err = extract_audio_config(Some(&bytes)).expect_err("書式違反はエラーになること");
    assert!(
        matches!(err, MessageError::MalformedKeyValue(_)),
        "Audio Level の値域違反は MalformedKeyValue であること: {err:?}"
    );
    let err = extract_timestamp_timescale(Some(&bytes)).expect_err("書式違反はエラーになること");
    assert!(
        matches!(err, MessageError::MalformedKeyValue(_)),
        "Timestamp / Timescale の抽出でも同じエラーになること: {err:?}"
    );
}

/// Timestamp / Timescale の抽出: 最上位リストに値がある場合
///
/// accessor への置き換えで、最上位リストの値と戻り値の順序 (Timestamp, Timescale) の
/// 配線が壊れていないことを固定する。
#[test]
fn extract_timestamp_timescale_reads_top_level() {
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(7_200_000),
    });
    props.push(LocProperty {
        prop_id: PROP_TIMESCALE,
        value: LocPropertyValue::VarInt(90_000),
    });
    let encoded = props.encode().expect("encode に成功すること");
    assert_eq!(
        extract_timestamp_timescale(Some(&encoded)),
        Ok((Some(7_200_000), Some(90_000))),
        "最上位リストの Timestamp / Timescale を取得できること"
    );
}

/// Timestamp / Timescale の抽出: 無ければ Ok((None, None))
#[test]
fn extract_timestamp_timescale_returns_none_when_absent() {
    let props = LocProperties::new();
    let encoded = props.encode().expect("encode に成功すること");
    assert_eq!(
        extract_timestamp_timescale(Some(&encoded)),
        Ok((None, None)),
        "Timestamp / Timescale が無ければ Ok((None, None)) であること"
    );
    assert_eq!(
        extract_timestamp_timescale(None),
        Ok((None, None)),
        "properties 自体が無ければ Ok((None, None)) であること"
    );
}

/// テスト用: IMMUTABLE_PROPERTIES (0x0B) の内側だけに値を持つ properties バイト列を
/// 組み立てる
///
/// IMMUTABLE_PROPERTIES の値は外側の Properties Length を伴わない delta-key KVP 列で
/// ある (draft-ietf-moq-transport-23 §10.7 (Immutable Properties) / §8.3
/// (Key-Value-Pair Structure))。内側のプロパティ列は `LocProperties::encode` で正規の
/// KVP 表現を作り、先頭の Properties Length だけを読み飛ばして 0x0B の値に格納する。
/// 外側の mutable リストには 0x0B だけを置く。
fn immutable_only_properties_bytes(inner: &LocProperties) -> Vec<u8> {
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    let encoded_inner = inner
        .encode()
        .expect("テストフィクスチャの内側 KVP の encode は成功する");
    let (_, length_field_len) = shiguredo_moqt::varint::decode(&encoded_inner)
        .expect("Properties Length の varint を読めること");

    let mut outer = LocProperties::new();
    outer.push(LocProperty {
        prop_id: PROP_IMMUTABLE_PROPERTIES,
        value: LocPropertyValue::Bytes(encoded_inner[length_field_len..].to_vec()),
    });
    outer
        .encode()
        .expect("テストフィクスチャの外側 KVP の encode は成功する")
}

/// IMMUTABLE_PROPERTIES (0x0B) の内側に任意のバイト列を持つ properties を組み立てる
///
/// `LocProperties::encode` はローカル入力の検証として 0x0B の内側の構造・値域を検証する
/// ため、破損した内側を意図的に持つフィクスチャは wire 形式を直接組み立てる。
/// `video_config` を渡すと最上位リストに Video Config (0x0D) も置く。
fn properties_with_inner_immutable(inner: &[u8], video_config: Option<&[u8]>) -> Vec<u8> {
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    let mut kvp = Vec::new();
    shiguredo_moqt::varint::encode(PROP_IMMUTABLE_PROPERTIES, &mut kvp);
    shiguredo_moqt::varint::encode(inner.len() as u64, &mut kvp);
    kvp.extend_from_slice(inner);
    if let Some(video_config) = video_config {
        shiguredo_moqt::varint::encode(PROP_VIDEO_CONFIG - PROP_IMMUTABLE_PROPERTIES, &mut kvp);
        shiguredo_moqt::varint::encode(video_config.len() as u64, &mut kvp);
        kvp.extend_from_slice(video_config);
    }

    let mut wire = Vec::new();
    shiguredo_moqt::varint::encode(kvp.len() as u64, &mut wire);
    wire.extend_from_slice(&kvp);
    wire
}

/// IMMUTABLE_PROPERTIES の内側だけにある Video Config を取り出せること
///
/// IMMUTABLE_PROPERTIES (0x0B) の内側だけに値がある Object を固定する。
#[test]
fn extract_video_config_reads_immutable_properties() {
    let config = vec![0x01, 0x64, 0x00, 0x1F];
    let mut inner = LocProperties::new();
    inner.push(LocProperty {
        prop_id: PROP_VIDEO_CONFIG,
        value: LocPropertyValue::Bytes(config.clone()),
    });
    let bytes = immutable_only_properties_bytes(&inner);
    assert_eq!(
        extract_video_config(Some(&bytes)),
        Ok(Some(config)),
        "IMMUTABLE_PROPERTIES の内側の Video Config を取り出せること"
    );
}

/// IMMUTABLE_PROPERTIES の内側だけにある Timestamp / Timescale を取り出せること
///
/// display time を内側だけに置く publisher の Object を固定する。
#[test]
fn extract_timestamp_timescale_reads_immutable_properties() {
    let mut inner = LocProperties::new();
    inner.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(7_200_000),
    });
    inner.push(LocProperty {
        prop_id: PROP_TIMESCALE,
        value: LocPropertyValue::VarInt(90_000),
    });
    let bytes = immutable_only_properties_bytes(&inner);
    assert_eq!(
        extract_timestamp_timescale(Some(&bytes)),
        Ok((Some(7_200_000), Some(90_000))),
        "IMMUTABLE_PROPERTIES の内側の Timestamp / Timescale を取り出せること"
    );
}

/// IMMUTABLE_PROPERTIES の内側だけにある Audio Config を取り出せること
///
/// Audio Config を内側だけに置く publisher の Object を固定する。
#[test]
fn extract_audio_config_reads_immutable_properties() {
    let head = build_test_opus_head(48_000, 1);
    let mut inner = LocProperties::new();
    inner.push(LocProperty {
        prop_id: PROP_AUDIO_CONFIG,
        value: LocPropertyValue::Bytes(head.clone()),
    });
    let bytes = immutable_only_properties_bytes(&inner);
    assert_eq!(
        extract_audio_config(Some(&bytes)),
        Ok(Some(head)),
        "IMMUTABLE_PROPERTIES の内側の Audio Config を取り出せること"
    );
}

/// IMMUTABLE_PROPERTIES の内側だけにある Video Frame Marking でキーフレーム判定できること
///
/// Video Frame Marking を内側だけに置く publisher の Object を固定する。
#[test]
fn extract_video_keyframe_reads_immutable_properties() {
    for (marking, expected) in [(0x20u8, true), (0xC0, false)] {
        let mut inner = LocProperties::new();
        inner.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(vec![marking]),
        });
        let bytes = immutable_only_properties_bytes(&inner);
        assert_eq!(
            extract_video_keyframe(Some(&bytes)),
            Ok(Some(expected)),
            "IMMUTABLE_PROPERTIES の内側の Video Frame Marking (marking={marking:#04x}) から I ビットを判定できること"
        );
    }
}

/// IMMUTABLE_PROPERTIES の内側だけにある LOC 固有の値域違反は Ok(None) になる
///
/// 内側だけにある LOC 固有の検証 (Audio Level の 8 bit 超過など) は `LocProperties` の
/// getter が `None` に写すため、抽出関数は「プロパティ無し」として `Ok(None)` を返す。
/// この既知の制約 (docs/missing-features.md §4.1) を固定し、将来のエラー分類対応で
/// 挙動が変わったときに気づけるようにする。
#[test]
fn malformed_inner_loc_property_is_reported_as_error() {
    let mut inner_bytes = Vec::new();
    shiguredo_moqt::varint::encode(PROP_AUDIO_LEVEL, &mut inner_bytes);
    shiguredo_moqt::varint::encode(256, &mut inner_bytes); // 0-255 の範囲外
    let bytes = properties_with_inner_immutable(&inner_bytes, None);

    // 内側の値域違反は LocProperties::decode が MalformedKeyValue として拒否するため、
    // どの抽出関数もエラーを返す (「値が無い」に潰さない)。
    assert!(
        extract_timestamp_timescale(Some(&bytes)).is_err(),
        "内側の値域違反は Timestamp / Timescale の取得エラーになること"
    );
    assert!(
        extract_video_config(Some(&bytes)).is_err(),
        "内側の値域違反は Video Config の取得エラーになること"
    );
    assert!(
        extract_video_keyframe(Some(&bytes)).is_err(),
        "内側の値域違反は Video Frame Marking の取得エラーになること"
    );
    assert!(
        extract_audio_config(Some(&bytes)).is_err(),
        "内側の値域違反は Audio Config の取得エラーになること"
    );
}

/// 内側の Video Frame Marking 長さ違反は取得エラーになる
///
/// 内側だけの Video Frame Marking が 1-4 バイトの長さ違反を持つ場合、
/// `LocProperties::decode` が MalformedKeyValue を返すため、`extract_video_keyframe` と
/// `is_video_keyframe` はエラーを返す。書式違反をキーフレーム代用に潰さないことを固定する。
#[test]
fn malformed_inner_video_frame_marking_is_reported_as_error() {
    let mut inner_bytes = Vec::new();
    shiguredo_moqt::varint::encode(PROP_VIDEO_FRAME_MARKING, &mut inner_bytes);
    shiguredo_moqt::varint::encode(5, &mut inner_bytes); // 1-4 バイトの範囲外
    inner_bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05]);

    let bytes = properties_with_inner_immutable(&inner_bytes, Some(&[0xAA]));

    // 内側の Video Frame Marking 長さ違反は decode 全体を失敗させるため、
    // 最上位の Video Config も含めて抽出はエラーになる。
    assert!(
        extract_video_config(Some(&bytes)).is_err(),
        "内側の長さ違反は Video Config の取得エラーになること"
    );
    assert!(
        extract_video_keyframe(Some(&bytes)).is_err(),
        "内側の長さ違反は Video Frame Marking の取得エラーになること"
    );
    assert!(
        is_video_keyframe(Some(&bytes), Some(&[0xAA])).is_err(),
        "内側の長さ違反はキーフレーム判定のエラーになること"
    );
}

/// 終了要因ごとに後始末の送信有無が決まること
#[test]
fn cleanup_decisions_follow_termination_cause() {
    // 通常終了 (peer も自側も終了していない) は STOP_SENDING と GOAWAY / 正常 close を送る
    assert!(
        should_stop_sending(false, false),
        "通常終了では STOP_SENDING を送ること"
    );
    assert!(
        should_close_gracefully(false),
        "通常終了では GOAWAY と正常 close を送ること"
    );

    // peer が終了させた場合は STOP_SENDING だけを送らない
    assert!(
        !should_stop_sending(true, false),
        "peer が終了させた場合は STOP_SENDING を送らないこと"
    );
    assert!(
        should_close_gracefully(false),
        "peer が終了させた場合も GOAWAY と正常 close は送ること"
    );

    // 自側で終了コード付きに閉じた場合はどちらも送らない
    assert!(
        !should_stop_sending(false, true),
        "自側で閉じた場合は STOP_SENDING を送らないこと"
    );
    assert!(
        !should_close_gracefully(true),
        "自側で閉じた場合は GOAWAY と正常 close を送らないこと"
    );

    // 回収経路では peer の終了と自側の終了が同時に立ち得る
    assert!(
        !should_stop_sending(true, true),
        "両方が終了した場合は STOP_SENDING を送らないこと"
    );
    assert!(
        !should_close_gracefully(true),
        "両方が終了した場合は GOAWAY と正常 close を送らないこと"
    );
}

/// shutdown 時の STOP_SENDING 対象が active な購読に絞られること
///
/// PUBLISH_DONE を受けた購読 (`active_requests` から外れた request id) と、request id
/// が残っていても active でない購読は対象外にする (library (`shiguredo_moqt`) の
/// `Session` は Terminated を拒否するため)。active な購読は送信対象に含める。
#[test]
fn stop_sending_targets_follow_active_requests() {
    let mut active_requests = HashSet::new();
    active_requests.insert(3);
    active_requests.insert(5);

    // active な request id (audio 5 / catalog 3) だけが対象になる。video 2 は active
    // から外れている (PUBLISH_DONE を受けた購読)
    let targets = stop_sending_targets(Some(2), Some(5), Some(3), None, &active_requests);
    assert_eq!(
        targets,
        vec![(TrackKind::Audio, 5), (TrackKind::Catalog, 3)],
        "active な購読だけを送信対象とすること"
    );

    // SAP Type timeline の active な購読も送信対象に含める
    active_requests.insert(7);
    let targets = stop_sending_targets(Some(2), Some(5), Some(3), Some(7), &active_requests);
    assert_eq!(
        targets,
        vec![
            (TrackKind::Audio, 5),
            (TrackKind::Catalog, 3),
            (TrackKind::SapTimeline, 7)
        ],
        "SAP Type timeline の active な購読も送信対象とすること"
    );

    // 全部の request id が active でなければ対象は空である (送らない)
    let empty: HashSet<u64> = HashSet::new();
    assert!(
        stop_sending_targets(Some(2), Some(5), Some(3), Some(7), &empty).is_empty(),
        "active でない購読は対象外とすること"
    );

    // video / audio / SAP timeline を購読していない場合 (request id が None) は対象に含まれない
    let targets = stop_sending_targets(None, None, Some(3), None, &active_requests);
    assert_eq!(
        targets,
        vec![(TrackKind::Catalog, 3)],
        "購読していない track は対象外とすること"
    );
}

/// 全 media track の終了判定が購読の有無、移行待ち、catalog を正しく扱うこと
///
/// 移行済み track の PUBLISH_DONE と main ループの tick の両方から使う判定である。
/// media の移行待ちがある間は終えない。catalog の恒久終了と移行待ちは media の判定に
/// 影響しない。購読していない track は終了済みとして扱う。
#[test]
fn all_media_tracks_ended_requires_both_media_tracks_without_migration() {
    let none: HashSet<TrackKind> = HashSet::new();

    // 両方を購読していて両方が恒久終了したら終える
    let mut ended = HashSet::new();
    ended.insert(TrackKind::Video);
    ended.insert(TrackKind::Audio);
    assert!(
        all_media_tracks_ended(true, true, &ended, &none),
        "両方の media track が恒久終了したら終えること"
    );

    // 片方だけでは終えない
    let mut video_only = HashSet::new();
    video_only.insert(TrackKind::Video);
    assert!(
        !all_media_tracks_ended(true, true, &video_only, &none),
        "片方の media track が残っている間は終えないこと"
    );

    // media の移行待ちがある間は終えない
    let mut pending = HashSet::new();
    pending.insert(TrackKind::Audio);
    assert!(
        !all_media_tracks_ended(true, true, &ended, &pending),
        "media の移行待ちがある間は終えないこと"
    );

    // catalog の恒久終了と移行待ちは media の判定に影響しない
    let mut catalog = HashSet::new();
    catalog.insert(TrackKind::Catalog);
    assert!(
        all_media_tracks_ended(true, true, &ended, &catalog),
        "catalog の状態は media の終了判定に影響しないこと"
    );

    // SAP Type timeline の終了と移行待ちは media の判定に影響しない
    let mut ended_with_sap = ended.clone();
    ended_with_sap.insert(TrackKind::SapTimeline);
    assert!(
        all_media_tracks_ended(true, true, &ended_with_sap, &none),
        "SAP Type timeline が終了しても media の終了判定は変わらないこと"
    );
    let mut sap_pending = HashSet::new();
    sap_pending.insert(TrackKind::SapTimeline);
    assert!(
        all_media_tracks_ended(true, true, &ended, &sap_pending),
        "SAP Type timeline の移行待ちは media の終了を止めないこと"
    );

    // 購読していない track は終了済みとして扱う (音声だけの購読)
    let mut audio_only = HashSet::new();
    audio_only.insert(TrackKind::Audio);
    assert!(
        all_media_tracks_ended(false, true, &audio_only, &none),
        "購読していない映像を待たずに終えること"
    );
}

/// 移行開始時の plan 組み立てと恒久終了化の対象が disposition を参照すること
///
/// 終了待ち entry の `TrackEnded` / `Error` は plan から除外し (`permanently_ended_tracks`
/// へ移す対象として返す)、`GoingAway` の entry は plan に含める。
#[test]
fn plan_for_migration_follows_pending_dispositions() {
    let base = ResubscribePlan {
        catalog_namespace: Some(
            TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること"),
        ),
        video: Some(SubscribeTarget {
            namespace: TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること"),
            track_name: b"video".to_vec(),
            auth_tokens: SubscribeAuthTokens::UrlTokens,
        }),
        audio: None,
        sap_timeline: None,
        rendezvous_timeout_ms: 10_000,
    };

    // 終了待ちが無ければ base の plan がそのまま使われる
    let empty: HashSet<TrackKind> = HashSet::new();
    let pending: HashMap<u64, (TrackKind, PublishDoneKind)> = HashMap::new();
    let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
    assert!(plan.catalog_namespace.is_some(), "catalog を含めること");
    assert!(plan.video.is_some(), "video を含めること");
    assert!(plan.audio.is_none(), "購読していない audio は含めないこと");
    assert!(resolve.is_empty(), "解消対象が無いこと");

    // video の PUBLISH_DONE(TRACK_ENDED) が終了待ちのまま移行が始まった場合:
    // plan から video を外し、恒久終了化の対象として返す
    let mut pending = HashMap::new();
    pending.insert(2, (TrackKind::Video, PublishDoneKind::TrackEnded));
    let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
    assert!(
        plan.video.is_none(),
        "恒久終了予定の video を plan から外すこと"
    );
    assert!(plan.catalog_namespace.is_some(), "catalog は維持すること");
    assert_eq!(
        resolve,
        vec![(2, TrackKind::Video)],
        "恒久終了化して entry を解消する対象として返すこと"
    );

    // PUBLISH_DONE(GOING_AWAY) は plan に含める (移行先で張り直す)。base に track が
    // ある GoingAway ケースで「含める」を固定する (外して解消もしない regress を
    // 検出できるようにする)
    let mut pending = HashMap::new();
    pending.insert(5, (TrackKind::Video, PublishDoneKind::GoingAway));
    let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
    assert!(
        plan.video.is_some(),
        "移行待ち (GoingAway) の track は plan に含めること"
    );
    assert!(resolve.is_empty(), "GoingAway は恒久終了化しないこと");

    // PUBLISH_DONE の Error disposition は TrackEnded と同じ恒久終了扱いであること
    let mut pending = HashMap::new();
    pending.insert(7, (TrackKind::Video, PublishDoneKind::Error));
    let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
    assert!(
        plan.video.is_none(),
        "エラー status の track を plan から外すこと"
    );
    assert_eq!(
        resolve,
        vec![(7, TrackKind::Video)],
        "エラー status の track を恒久終了化する対象として返すこと"
    );

    // cleanup 完了済みの恒久終了 track は plan から外れる (entry は解消済み)
    let mut ended: HashSet<TrackKind> = HashSet::new();
    ended.insert(TrackKind::Video);
    let pending: HashMap<u64, (TrackKind, PublishDoneKind)> = HashMap::new();
    let (plan, resolve) = plan_for_migration(&base, &ended, &pending);
    assert!(
        plan.video.is_none(),
        "恒久終了済みの video を plan から外すこと"
    );
    assert!(
        resolve.is_empty(),
        "既に恒久終了済みの entry は解消対象外とすること"
    );

    // SUBSCRIBE_TRACKS 由来の購読 (Discard) は移行先で張り直さないため、plan にも
    // 恒久終了化の対象にも載せない (媒体トラックの終了判定に混ざらないこと)
    let mut pending = HashMap::new();
    pending.insert(9, (TrackKind::Discard, PublishDoneKind::TrackEnded));
    let (plan, resolve) = plan_for_migration(&base, &empty, &pending);
    assert!(plan.catalog_namespace.is_some(), "catalog は維持すること");
    assert!(plan.video.is_some(), "video は維持すること");
    assert!(
        resolve.is_empty(),
        "PUBLISH 起点の購読は恒久終了化しないこと"
    );
}

/// 終端済み購読の request stream GOAWAY の再発行判定が disposition と状態を参照すること
///
/// tick の entry 解消 (恒久終了 / 移行待ち) と後着 GOAWAY の順序で
/// `publish_done_pending` が空になっても判定が崩れないこと。
#[test]
fn reissue_request_target_and_send_stop_sending_follow_states() {
    let empty: HashSet<TrackKind> = HashSet::new();

    // 終了待ち entry なし (Established の通常再発行): 再発行して STOP_SENDING を送る
    assert_eq!(
        reissue_request_target(TrackKind::Video, None, &empty),
        Some(TrackKind::Video),
        "active な購読は再発行すること"
    );
    assert!(
        reissue_send_stop_sending(None, &empty, &empty, TrackKind::Video),
        "Established の通常再発行では STOP_SENDING を送ること"
    );

    // 終了待ち entry が TrackEnded / Error: 再発行しない (STOP_SENDING も送らない)
    assert_eq!(
        reissue_request_target(TrackKind::Video, Some(PublishDoneKind::TrackEnded), &empty),
        None,
        "恒久終了予定の購読は再発行しないこと"
    );
    assert!(
        !reissue_send_stop_sending(
            Some(PublishDoneKind::TrackEnded),
            &empty,
            &empty,
            TrackKind::Video
        ),
        "Terminated 済みの購読へ STOP_SENDING を送らないこと"
    );

    // 終了待ち entry が GoingAway: 再発行するが STOP_SENDING は送らない
    assert_eq!(
        reissue_request_target(TrackKind::Audio, Some(PublishDoneKind::GoingAway), &empty),
        Some(TrackKind::Audio),
        "移行待ちの購読は同じ session で再発行すること"
    );
    assert!(
        !reissue_send_stop_sending(
            Some(PublishDoneKind::GoingAway),
            &empty,
            &empty,
            TrackKind::Audio
        ),
        "Terminated 済みの購読へ STOP_SENDING を送らないこと"
    );

    // tick 解消済みの移行待ち (entry 無し、migration_pending_tracks に載っている):
    // 再発行するが STOP_SENDING は送らない (Terminated 済み)
    let mut migration_pending: HashSet<TrackKind> = HashSet::new();
    migration_pending.insert(TrackKind::Audio);
    assert_eq!(
        reissue_request_target(TrackKind::Audio, None, &empty),
        Some(TrackKind::Audio),
        "移行待ち解消済みの購読も再発行すること"
    );
    assert!(
        !reissue_send_stop_sending(None, &empty, &migration_pending, TrackKind::Audio),
        "tick 解消済みの Terminated 済み購読へ STOP_SENDING を送らないこと"
    );

    // catalog の GoingAway (tick 解消済み) も移行待ち集合で保護される。Terminated
    // 済みのため STOP_SENDING は送らない (media と同一の規則)
    let mut catalog_pending: HashSet<TrackKind> = HashSet::new();
    catalog_pending.insert(TrackKind::Catalog);
    assert_eq!(
        reissue_request_target(TrackKind::Catalog, None, &empty),
        Some(TrackKind::Catalog),
        "tick 解消済みの catalog 移行待ちも再発行すること"
    );
    assert!(
        !reissue_send_stop_sending(None, &empty, &catalog_pending, TrackKind::Catalog),
        "tick 解消済みの Terminated 済み catalog へ STOP_SENDING を送らないこと"
    );

    // 恒久終了済みの track は再発行しない
    let mut ended: HashSet<TrackKind> = HashSet::new();
    ended.insert(TrackKind::Video);
    assert_eq!(
        reissue_request_target(TrackKind::Video, None, &ended),
        None,
        "恒久終了済みの track を再発行しないこと"
    );
    assert!(
        !reissue_send_stop_sending(None, &ended, &empty, TrackKind::Video),
        "恒久終了済みの購読へ STOP_SENDING を送らないこと"
    );
}

/// `TransportError` の接続クローズだけをセッション終了として扱う
///
/// MoqtClient の後始末 API は `Error` ではなく `TransportError` を返すため、`Error` 側の
/// 判定 (`is_transport_session_end`) とは別に variant を固定する。接続クローズ以外は
/// 異常として warn で出す。
#[test]
fn is_connection_closed_only_matches_connection_closed() {
    assert!(
        is_connection_closed(&TransportError::ConnectionClosed),
        "接続クローズはセッション終了として扱うこと"
    );

    for error in [
        TransportError::StreamClosed,
        TransportError::Quic("connection failed".to_string()),
        TransportError::ConnectFailed { status: Some(404) },
        TransportError::ProtocolNegotiationFailed {
            error_code: shiguredo_http3::webtransport::ErrorCode::AlpnError as u64,
        },
        TransportError::InvalidState("invalid state".to_string()),
        TransportError::Internal("internal".to_string()),
    ] {
        assert!(
            !is_connection_closed(&error),
            "接続クローズ以外はセッション終了として扱わないこと: {error}"
        );
    }
}

/// 接続クローズだけをセッション終了として扱い、他のエラーは異常として扱う
///
/// セッション終了として扱わないエラーは後始末 (stream task の join と録画の finalize) を
/// 終えてから `run` の戻り値として返る (終了コード 1)。
/// 判定は `Error` の variant で行うため、`WebTransport` に畳まれる他の transport エラーが
/// 混ざらないことを固定する。
#[test]
fn is_transport_session_end_only_matches_connection_closed() {
    assert!(
        is_transport_session_end(&Error::from(TransportError::ConnectionClosed)),
        "接続クローズはセッション終了として扱うこと"
    );
    assert!(
        is_transport_session_end(&Error::from(TransportError::PeerSessionClosed {
            error_code: shiguredo_moqt::error::SESSION_CONTROL_MESSAGE_TIMEOUT,
        })),
        "peer 起点のセッション終了もセッション終了として扱うこと"
    );

    for error in [
        TransportError::StreamClosed,
        TransportError::Quic("connection failed".to_string()),
        TransportError::ConnectFailed { status: Some(404) },
        // プロトコル交渉の失敗は通信の前提が揃わなかった異常終了であり、セッション終了ではない
        TransportError::ProtocolNegotiationFailed {
            error_code: shiguredo_http3::webtransport::ErrorCode::AlpnError as u64,
        },
        TransportError::InvalidState("invalid state".to_string()),
        TransportError::Internal("internal".to_string()),
    ] {
        let error = Error::from(error);
        assert!(
            !is_transport_session_end(&error),
            "transport の他のエラーはセッション終了として扱わないこと: {error}"
        );
    }

    for error in [
        // `WebTransport` に畳まれるエラーはセッション終了ではない
        Error::WebTransport("stream closed".to_string()),
        Error::Other("other".to_string()),
        Error::Io(std::io::Error::other("io failed")),
        Error::Moqt(MessageError::UnexpectedEof),
    ] {
        assert!(
            !is_transport_session_end(&error),
            "transport 以外のエラーはセッション終了として扱わないこと: {error}"
        );
    }
}

/// peer のストリーム終端だけを `is_peer_stream_reset` が真とする
///
/// 該当ストリームだけの終端でありセッションは継続するため、pipeline は致命エラーに
/// しない。セッション終了 (`ConnectionClosed`) は別扱いのままであることも固定する。
#[test]
fn is_peer_stream_reset_only_matches_stream_reset() {
    assert!(
        is_peer_stream_reset(&Error::from(TransportError::StreamReset {
            error_code: 0x1
        })),
        "peer のストリーム終端は真とすること"
    );
    for error in [
        Error::from(TransportError::ConnectionClosed),
        Error::from(TransportError::Quic("connection failed".to_string())),
        Error::Other("other".to_string()),
    ] {
        assert!(
            !is_peer_stream_reset(&error),
            "ストリーム終端以外は偽とすること: {error}"
        );
    }
}

/// 検出した書式違反が main ループへ終了依頼として届くこと
///
/// stream task は `request_session_termination` で終了コードと理由を送り、
/// main ループが `MoqtClient::close` を呼ぶ。ここでは送信までを固定する
/// (close の実行は transport を必要とするため実機確認で扱う)。
#[tokio::test]
async fn request_session_termination_sends_error_and_keeps_first_request() {
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel::<SessionError>(1);

    // 書式違反は MALFORMED_KEY_VALUE (0x6) として送られる
    let error = MessageError::MalformedKeyValue("LOC property value is out of range");
    request_session_termination(&termination_tx, &error);

    // 容量 1 のため、依頼が積まれている間の 2 件目は届かない (panic もしない)
    request_session_termination(&termination_tx, &MessageError::UnexpectedEof);

    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), termination_rx.recv())
            .await
            .expect("終了依頼が送られること"),
        Some(SessionError::new(
            SESSION_MALFORMED_KEY_VALUE,
            "LOC property value is out of range",
        )),
        "先に積まれた書式違反の依頼が届き、後続の依頼で置き換わらないこと"
    );
}

/// 検証: 整合する場合は警告が 0 件
#[test]
fn validate_audio_config_matching_values_no_warnings() {
    let head = shiguredo_moqt::loc::audio_config::OpusHead {
        channel_count: 1,
        input_sample_rate: 48_000,
        pre_skip: 0,
        output_gain: 0,
    };
    let warnings = validate_audio_config(&head, 48_000, 1);
    assert!(
        warnings.is_empty(),
        "整合する場合は警告が 0 件であること: {warnings:?}"
    );
}

/// 検証: Input Sample Rate 不一致で警告が出ること (値 0 は unspecified のため不一致としない)
#[test]
fn validate_audio_config_sample_rate_mismatch_warns() {
    let head = shiguredo_moqt::loc::audio_config::OpusHead {
        channel_count: 1,
        input_sample_rate: 44_100,
        pre_skip: 0,
        output_gain: 0,
    };
    let warnings = validate_audio_config(&head, 48_000, 1);
    assert_eq!(
        warnings.len(),
        1,
        "Sample Rate 不一致で警告が 1 件であること"
    );
    assert!(
        warnings[0].contains("input sample rate 44100")
            && warnings[0].contains("catalog sample rate 48000")
            && warnings[0].contains("does not affect playback"),
        "警告に OpusHead と catalog の両方の値と再生非影響の旨が含まれること: {}",
        warnings[0],
    );
    // unspecified (0) は不一致としない
    let head_zero = shiguredo_moqt::loc::audio_config::OpusHead {
        channel_count: 1,
        input_sample_rate: 0,
        pre_skip: 0,
        output_gain: 0,
    };
    assert!(
        validate_audio_config(&head_zero, 48_000, 1).is_empty(),
        "Input Sample Rate 0 (unspecified) は不一致としないこと"
    );
}

/// 検証: Channel Count 不一致で警告が出ること
#[test]
fn validate_audio_config_channel_mismatch_warns() {
    let head = shiguredo_moqt::loc::audio_config::OpusHead {
        channel_count: 2,
        input_sample_rate: 48_000,
        pre_skip: 0,
        output_gain: 0,
    };
    let warnings = validate_audio_config(&head, 48_000, 1);
    assert_eq!(
        warnings.len(),
        1,
        "Channel Count 不一致で警告が 1 件であること"
    );
    assert!(
        warnings[0].contains("channel count 2") && warnings[0].contains("channelConfig 1"),
        "警告に OpusHead と catalog の両方の値が含まれること: {}",
        warnings[0],
    );
}

/// 検証: Sample Rate と Channel Count の両方が不一致なら警告が 2 件
#[test]
fn validate_audio_config_both_mismatch_warns_twice() {
    let head = shiguredo_moqt::loc::audio_config::OpusHead {
        channel_count: 2,
        input_sample_rate: 44_100,
        pre_skip: 0,
        output_gain: 0,
    };
    let warnings = validate_audio_config(&head, 48_000, 1);
    assert_eq!(
        warnings.len(),
        2,
        "両方の不一致で警告が 2 件であること: {warnings:?}"
    );
}

/// FETCH 応答 stream を映像 / カタログへ振り分けること
///
/// 音声のメディア FETCH は発行しないため、対応表の値 (`FetchTarget`) に音声は無い。
/// catalog 購読の fill fetch stream はカタログとして適用する (移行後に catalog を張り
/// 直すと、FILL_PARAMETERS 付き SUBSCRIBE への fill fetch stream で完全な catalog が
/// 届く。読み捨てると移行中に更新された catalog が反映されない。
/// draft-ietf-moq-transport-23 §3.4 (Fill Semantics)。draft 由来の仕様であり将来変更
/// されうる)。
#[test]
fn fetch_stream_action_routes_media_fetches() {
    let mut fetch_targets = HashMap::new();
    fetch_targets.insert(10, FetchTarget::Video);
    fetch_targets.insert(11, FetchTarget::Catalog);
    assert_eq!(
        fetch_stream_action(10, &fetch_targets),
        FetchStreamAction::DeliverVideo,
        "映像の FETCH 応答は映像の配送経路へ流すこと"
    );
    assert_eq!(
        fetch_stream_action(11, &fetch_targets),
        FetchStreamAction::DeliverCatalog,
        "catalog 購読の fill fetch 応答はカタログへ流すこと"
    );
}

/// 対応表に無い Request ID は配送先なしとして扱うこと
///
/// `fetch_targets` は自側が発行した要求 (映像 FETCH と catalog 購読) の Request ID だけを
/// 持つ。PUBLISH 起点の初回 fill は peer の PUBLISH の Request ID を載せるため
/// (draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams))、表に
/// 現れない。`Ignore` は「このアプリに配送先が無い」ことだけを意味し、Session への登録
/// (FETCH_HEADER の受理と stream の会計) は [`handle_stream_body`] が本判定より先に
/// [`DataPlaneHandle::recv_fetch_header`] で行う。この順序により、表に無いことだけを理由に
/// PUBLISH 起点の fill を Session へ届けずに失うことはない。
#[test]
fn fetch_stream_action_ignores_unknown_request_ids() {
    let mut fetch_targets = HashMap::new();
    fetch_targets.insert(10, FetchTarget::Video);
    fetch_targets.insert(11, FetchTarget::Catalog);
    assert_eq!(
        fetch_stream_action(0, &fetch_targets),
        FetchStreamAction::Ignore,
        "対応表に無い Request ID の stream は読み捨てること"
    );
}

/// 保留待ちの間は同時処理枠を手放し、待機後に取り直すこと
///
/// fill の保留は PUBLISH の到着を最長 5 秒待つ。その間も枠を保持すると、保留が
/// `MAX_CONCURRENT_STREAMS` 本そろったときに他の stream の処理が止まる。
/// 手放している間はセマフォの空きが増え、取り直すと元に戻ることを固定する。
#[tokio::test]
async fn stream_slot_releases_and_reacquires_permit() {
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let permit = std::sync::Arc::clone(&semaphore)
        .acquire_owned()
        .await
        .expect("テストフィクスチャの前提条件を満たす");
    let mut slot = StreamSlot::new(std::sync::Arc::clone(&semaphore), permit);
    assert_eq!(semaphore.available_permits(), 0, "枠を保持していること");
    slot.release();
    assert_eq!(semaphore.available_permits(), 1, "待機の前に枠を手放すこと");
    slot.reacquire().await;
    assert_eq!(
        semaphore.available_permits(),
        0,
        "待機の後に枠を取り直すこと"
    );
}

/// テスト用: Opus の 20 ms フレームを 1 つエンコードする
///
/// 入力は無音 (全 0 サンプル) とする。エンコーダは本物 (shiguredo_opus) を使う。
fn encode_opus_silence(sample_rate: u32, channels: u8) -> Vec<u8> {
    let mut config = EncoderConfig::new(sample_rate, channels);
    config.bitrate = Some(64_000);
    config.application = Some(Application::Audio);
    config.frame_duration = Some(FrameDuration::Ms20);
    let mut encoder = Encoder::new(config).expect("Opus エンコーダを生成できること");
    let pcm = vec![0i16; encoder.frame_samples() * usize::from(channels)];
    encoder
        .encode(&pcm)
        .expect("無音の Opus フレームをエンコードできること")
}

/// テスト用: RFC 7845 §5.1 (Identification Header) の OpusHead を組み立てる
///
/// publisher が Audio Config に載せる値と同じ形式である。
fn opus_head(sample_rate: u32, channels: u8) -> Vec<u8> {
    let mut head = Vec::new();
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&0u16.to_le_bytes());
    head.extend_from_slice(&sample_rate.to_le_bytes());
    head.extend_from_slice(&0u16.to_le_bytes());
    head.push(0);
    head
}

/// テスト用: 音声 Object の LOC Properties を組み立てる
///
/// publisher は 1 audio chunk = 1 Object = 1 Group の datagram に Timestamp / Timescale を
/// 載せ、最初の Object にだけ Audio Config (OpusHead) を載せる
/// (draft-ietf-moq-loc-05 §4.1)。
fn audio_loc_properties(
    timestamp: u64,
    timescale: u64,
    audio_config: Option<&[u8]>,
) -> LocProperties {
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(timestamp),
    });
    props.push(LocProperty {
        prop_id: PROP_TIMESCALE,
        value: LocPropertyValue::VarInt(timescale),
    });
    if let Some(config) = audio_config {
        props.push(LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(config.to_vec()),
        });
    }
    props
}

/// テスト用: Timescale を載せない LOC プロパティ (壁時計の TIMESTAMP) を組み立てる
///
/// Timescale が無いときの Timestamp は Unix epoch からのマイクロ秒である
/// (draft-ietf-moq-loc-05 §2.3.1.1)。受信の入口の入力の遅れを測れる音はこの形である。
fn audio_loc_properties_without_timescale(
    timestamp: u64,
    audio_config: Option<&[u8]>,
) -> LocProperties {
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(timestamp),
    });
    if let Some(config) = audio_config {
        props.push(LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(config.to_vec()),
        });
    }
    props
}

/// テスト用: OBJECT_DATAGRAM のワイヤ表現を組み立てる
///
/// 位置は Group ID と Object ID で指定する (取り違えを検出できるようにするため)。
fn object_datagram_wire(
    track_alias: u64,
    group_id: u64,
    object_id: u64,
    properties: Option<&LocProperties>,
    payload: &[u8],
    status: Option<u64>,
) -> Vec<u8> {
    let datagram = ObjectDatagram {
        track_alias,
        group_id,
        object_id,
        publisher_priority: Some(128),
        properties_data: properties
            .map(|props| props.encode().expect("LOC プロパティを encode できること")),
        end_of_group: false,
        status,
    };
    let mut raw = datagram
        .encode()
        .expect("OBJECT_DATAGRAM を encode できること");
    raw.extend_from_slice(payload);
    raw
}

/// 再生予約を行わず、すべての復号出力を検査するためのチャネルを作る
fn test_audio_channel() -> (
    AudioFrameSender,
    std::sync::mpsc::Receiver<DecodedAudioFrame>,
) {
    let (sender, receiver) = std::sync::mpsc::channel();
    (sender.into(), receiver)
}

/// テスト用: 音声 Object を配送する `AudioDelivery` を作る
///
/// catalog は 48 kHz / 1ch の Opus を宣言しているものとする。`recorder` が `None` のときは
/// 録画しない。`delivery_order` は購読で共有する送出順の状態であり、呼び出し側が
/// `AudioDelivery` より長く保持する。`session_generation` はこの配送経路が読む session の
/// 世代であり、`audio_config_validated_generation` と比べて Audio Config の処理可否を決める。
fn test_audio_delivery<'a>(
    audio_tx: &'a AudioFrameSender,
    audio_config_validated_generation: &'a std::sync::atomic::AtomicU64,
    session_generation: u64,
    termination_tx: &'a tokio::sync::mpsc::Sender<SessionError>,
    catch_up: &'a std::sync::Mutex<AudioReceiveCatchUp>,
    delivery_order: &'a std::sync::Mutex<AudioDeliveryOrder>,
    recorder: Option<&'a RecorderSender>,
) -> AudioDelivery<'a> {
    AudioDelivery {
        audio_tx,
        audio_config_validated_generation,
        session_generation,
        codec: AudioCodecKind::Opus,
        catalog_sample_rate: 48_000,
        catalog_channels: 1,
        recorder,
        termination_tx,
        catch_up,
        delivery_order,
    }
}

/// datagram で届いた音声 Object が subgroup stream と同じ経路でデコードされること
///
/// moq-pub は `--audio-subgroup` を指定しない限り 1 audio chunk = 1 Object = 1 Group の datagram を送る
/// (draft-ietf-moq-loc-05 §4.1)。購読側は payload を decode してデコード済みフレームを
/// 送出する必要がある。
#[tokio::test]
async fn audio_datagram_object_is_decoded_into_a_frame() {
    const AUDIO_ALIAS: u64 = 7;

    let packet = encode_opus_silence(48_000, 1);
    let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
    let raw = object_datagram_wire(AUDIO_ALIAS, 0, 0, Some(&properties), &packet, None);

    // 購読では audio track の alias が Audio として登録される
    let mut track_map = HashMap::new();
    insert_track_subscription(&mut track_map, AUDIO_ALIAS, TrackKind::Audio);
    let DatagramAction::DeliverAudio { datagram, payload } =
        plan_datagram(&raw, &track_map, None, None, false)
    else {
        panic!("音声トラックの datagram は配送対象になること");
    };
    assert_eq!(
        payload,
        packet.as_slice(),
        "header の消費バイト数より後ろが payload であること"
    );

    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    let deliver = delivery
        .deliver(
            Some(Location {
                group_id: datagram.group_id,
                object_id: datagram.object_id,
            }),
            datagram.properties_data.as_deref(),
            payload,
            Some(&mut decoder),
        )
        .await;
    assert!(deliver, "デコードに成功したときは配送を継続すること");

    let frame = audio_rx
        .try_recv()
        .expect("デコード済みの音声フレームが届くこと");
    assert_eq!(
        frame.sample_rate, 48_000,
        "サンプルレートは catalog の値であること"
    );
    assert_eq!(frame.channels, 1, "チャンネル数は catalog の値であること");
    assert!(!frame.pcm.is_empty(), "PCM が空でないこと");
    // LOC の Timestamp 960 / Timescale 48000 は 20 ms である
    assert_eq!(
        frame.pts_us, 20_000,
        "LOC の Timestamp がマイクロ秒へ換算されること"
    );
    // 復号へ渡す直前の到着時刻は、復号の出力が揃った時刻以前である
    assert!(
        frame.arrival_us <= frame.decoded_us,
        "復号へ渡す直前の到着時刻は復号の完了時刻以前であること: \
         arrival_us={}, decoded_us={}",
        frame.arrival_us,
        frame.decoded_us,
    );
    // どちらも受信側の壁時計 (Unix epoch マイクロ秒) であり、このテストの実行時刻を
    // 大きく超えない
    let now_us = crate::wall_clock_us();
    assert!(
        frame.arrival_us > 0 && frame.decoded_us <= now_us,
        "到着時刻と復号の完了時刻は受信側の壁時計であること: \
         arrival_us={}, decoded_us={}, now_us={}",
        frame.arrival_us,
        frame.decoded_us,
        now_us,
    );
    assert_eq!(
        audio_config_validated_generation.load(Ordering::Acquire),
        1,
        "Audio Config を検証済みとして記録すること"
    );
    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );
}

/// Object Status のみの Object と未知の alias はメディアとして扱わないこと
///
/// Object Status のみの Object は payload を持たず (draft-ietf-moq-transport-23 §11.2.1)、
/// 未知の alias は Session が Accepted にしない。どちらも payload を decode しない。
#[test]
fn plan_datagram_ignores_objects_without_media() {
    const AUDIO_ALIAS: u64 = 7;

    let mut track_map = HashMap::new();
    insert_track_subscription(&mut track_map, AUDIO_ALIAS, TrackKind::Audio);

    // Object Status のみ (payload なし) の Object
    let status_only = object_datagram_wire(AUDIO_ALIAS, 0, 0, None, &[], Some(0x0));
    assert!(
        matches!(
            plan_datagram(&status_only, &track_map, None, None, false),
            DatagramAction::Ignore
        ),
        "Object Status のみの Object は配送しないこと"
    );

    // 購読していない alias
    let properties = audio_loc_properties(960, 48_000, None);
    let unknown_alias =
        object_datagram_wire(AUDIO_ALIAS + 1, 0, 0, Some(&properties), b"payload", None);
    assert!(
        matches!(
            plan_datagram(&unknown_alias, &track_map, None, None, false),
            DatagramAction::Ignore
        ),
        "未知の alias は配送しないこと"
    );
}

/// 映像とカタログの datagram は非対応のトラックとして報告されること
///
/// LOC の映像は 1 group = 1 unidirectional stream で配送される
/// (draft-ietf-moq-loc-05 §4.2)。moq-sub は datagram の映像 / カタログを扱わない。
#[test]
fn plan_datagram_reports_tracks_this_subscriber_does_not_handle() {
    let mut track_map = HashMap::new();
    insert_track_subscription(&mut track_map, 1, TrackKind::Video);
    insert_track_subscription(&mut track_map, 2, TrackKind::Catalog);

    let properties = audio_loc_properties(960, 48_000, None);
    for alias in [1u64, 2u64] {
        let raw = object_datagram_wire(alias, 0, 0, Some(&properties), b"payload", None);
        assert!(
            matches!(
                plan_datagram(&raw, &track_map, None, None, false),
                DatagramAction::Unsupported { track_alias } if track_alias == alias
            ),
            "映像 / カタログの datagram は非対応として報告すること: alias={alias}"
        );
    }
}

/// datagram 受信ループは空バッチのときだけ休むこと
///
/// `recv_datagrams` は QUIC と QMux では 1 件以上届くまで待つため、バッチがあるときに
/// sleep するとそのまま受信から再生までの遅延になる。WebTransport の
/// `take_buffered_datagrams` はバッファが空でも即座に返りうるため、空のときだけ sleep して
/// 空回りを防ぐ。
#[test]
fn datagram_receive_loop_sleeps_only_for_an_empty_batch() {
    assert!(
        should_sleep_after_datagram_batch(0),
        "空のバッチでは sleep して空回りを防ぐこと"
    );
    for batch_len in [1, 2, 10, 1_000] {
        assert!(
            !should_sleep_after_datagram_batch(batch_len),
            "1 件以上届いたバッチでは sleep しないこと: batch_len={batch_len}"
        );
    }
}

/// data stream の復号エラー分類: 終了対象のみ依頼されること
#[tokio::test]
async fn decode_error_requests_session_termination_only_for_terminating_errors() {
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel::<SessionError>(1);
    // 対象外: UnexpectedEof と MalformedTrack は依頼しない
    request_session_termination_for_decode_error(&termination_tx, &MessageError::UnexpectedEof);
    request_session_termination_for_decode_error(
        &termination_tx,
        &MessageError::MalformedTrack("malformed track"),
    );
    assert!(
        termination_rx.try_recv().is_err(),
        "対象外の復号エラーではセッション終了を依頼しないこと"
    );

    // 対象: ProtocolViolation は PROTOCOL_VIOLATION (0x3) で依頼する
    request_session_termination_for_decode_error(
        &termination_tx,
        &MessageError::ProtocolViolation("bad subgroup header"),
    );
    let termination = termination_rx
        .try_recv()
        .expect("セッション終了が依頼されること");
    assert_eq!(
        termination.code,
        shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION,
        "PROTOCOL_VIOLATION の終了コードであること"
    );
}

/// 途中終了の FIN だけを mid-object FIN として報告すること
#[test]
fn mid_object_fin_reports_only_fin_with_unexpected_eof() {
    use shiguredo_moqt::error::MessageError;
    assert!(
        mid_object_fin_should_report(&RequestStreamEnd::Fin, &Err(MessageError::UnexpectedEof)),
        "FIN + UnexpectedEof は報告すること"
    );
    assert!(
        !mid_object_fin_should_report(&RequestStreamEnd::Fin, &Ok(())),
        "Object 境界の FIN は報告しないこと"
    );
    assert!(
        !mid_object_fin_should_report(
            &RequestStreamEnd::Reset {
                error_code: Some(1),
                reliable_size: None,
            },
            &Err(MessageError::UnexpectedEof)
        ),
        "RESET_STREAM は §11.3.2 の正常経路であり報告しないこと"
    );
}

/// peer request の拒否コード: PUBLISH だけ UNINTERESTED になり、それ以外は NOT_SUPPORTED
#[test]
fn request_rejection_uses_uninterested_only_for_publish() {
    use shiguredo_moqt::error::{REQUEST_NOT_SUPPORTED, REQUEST_UNINTERESTED};
    use shiguredo_moqt::message::{Publish, RequestOk};
    use shiguredo_moqt::track_properties::TrackProperties;
    let publish = ControlMessage::Publish(Publish {
        request_id: 1,
        track_namespace: TrackNamespace::new(Vec::new()).expect("空の namespace を作成できること"),
        track_name: b"cam".to_vec(),
        track_alias: 700,
        parameters: MessageParameters::new(),
        track_properties: TrackProperties::new(),
    });
    assert_eq!(
        request_rejection(&publish).0,
        REQUEST_UNINTERESTED,
        "PUBLISH は UNINTERESTED で拒否すること"
    );
    let other = ControlMessage::RequestOk(RequestOk {
        parameters: MessageParameters::new(),
        track_properties: TrackProperties::new(),
    });
    assert_eq!(
        request_rejection(&other).0,
        REQUEST_NOT_SUPPORTED,
        "PUBLISH 以外は NOT_SUPPORTED で拒否すること"
    );
}

/// LOC Properties の書式違反でセッション終了を依頼すること
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は書式違反の受信を
/// セッション終了の対象とする MUST を定める。datagram 経路も stream 経路と同じ扱いにする。
#[tokio::test]
async fn audio_delivery_requests_session_termination_on_malformed_loc_properties() {
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );

    // Properties Length の宣言に対して実データが足りない壊れたバイト列
    let deliver = delivery
        .deliver_bytes(
            Some(loc(1, 0)),
            Some(&[0xFF, 0xFF, 0xFF]),
            &bytes(b"payload"),
            None,
        )
        .await;

    assert!(!deliver, "書式違反では配送を打ち切ること");
    let termination = termination_rx
        .try_recv()
        .expect("セッション終了が依頼されること");
    assert_eq!(
        termination.code,
        shiguredo_moqt::error::SESSION_MALFORMED_OBJECT,
        "Object の直列化を復号できないため MALFORMED_OBJECT であること"
    );
    assert!(
        audio_rx.try_recv().is_err(),
        "書式違反の Object はデコードしないこと"
    );
}

/// テスト用: 同じ LOC Property ID を繰り返す Properties の wire 表現を作る
///
/// LOC Properties は `Properties Length (varint) | Key-Value-Pairs...` であり、同じ ID は
/// delta=0 で表現する。単一に限られる既知 ID を繰り返すと malformed Track
/// (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1 (Malformed
/// Tracks) 条件 9)、未知 ID を繰り返すと正当な複数インスタンスになる。
fn duplicate_loc_properties(prop_id: u64, values: &[u64]) -> Vec<u8> {
    let mut inner = Vec::new();
    shiguredo_moqt::varint::encode(prop_id, &mut inner);
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            shiguredo_moqt::varint::encode(0, &mut inner);
        }
        shiguredo_moqt::varint::encode(*value, &mut inner);
    }
    let mut block = Vec::new();
    shiguredo_moqt::varint::encode(inner.len() as u64, &mut block);
    block.extend_from_slice(&inner);
    block
}

/// 音声配送は既知 LOC Property の重複をセッション終了へ変換しないこと
///
/// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1 (Malformed
/// Tracks) 条件 9 はセッション終了ではなく購読 / fetch の cancel を求める。Session の
/// data plane が同じ Object Properties を decode して cancel 済みのため、ここでは
/// セッション終了を依頼せず、この Object だけを捨てて配送を続ける。
#[tokio::test]
async fn audio_delivery_does_not_request_session_termination_on_malformed_track() {
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );

    // TIMESTAMP (0x10) を 2 インスタンス持つ Object Properties
    let properties = duplicate_loc_properties(0x10, &[1_000, 2_000]);
    let deliver = delivery
        .deliver_bytes(Some(loc(1, 0)), Some(&properties), &bytes(b"payload"), None)
        .await;

    assert!(
        deliver,
        "malformed Track はこの Object だけを捨てて配送を続けること"
    );
    assert!(
        termination_rx.try_recv().is_err(),
        "malformed Track でセッション終了を依頼しないこと"
    );
    assert!(
        audio_rx.try_recv().is_err(),
        "malformed Track の Object はデコードしないこと"
    );
}

/// 音声配送は未知 LOC Property の複数インスタンスを受理すること
///
/// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) の "MUST allow multiple
/// instances of the Property" / §16.8 (Properties) の "Endpoints MUST ignore unknown
/// Property types"。
#[tokio::test]
async fn audio_delivery_accepts_unknown_duplicate_loc_properties() {
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );

    // 未知 ID (0x1000) を同値・異値で 2 インスタンス持つ Object Properties
    let properties = duplicate_loc_properties(0x1000, &[1, 2]);
    let deliver = delivery
        .deliver_bytes(Some(loc(1, 0)), Some(&properties), &bytes(b"payload"), None)
        .await;

    assert!(deliver, "未知 ID の重複は配送を妨げないこと");
    assert!(
        termination_rx.try_recv().is_err(),
        "未知 ID の重複でセッション終了を依頼しないこと"
    );
    assert!(
        audio_rx.try_recv().is_err(),
        "デコーダが無いためフレームは送出しないこと"
    );
}

/// 映像配送は既知 LOC Property の重複をセッション終了へ変換しないこと
///
/// 音声配送と同じく、malformed Track はセッション終了ではなく配送の打ち切りになる。
#[tokio::test]
async fn video_delivery_does_not_request_session_termination_on_malformed_track() {
    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    let display_backlog = std::sync::atomic::AtomicI64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
    let delivery_order = std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
    let sink = FrameSink {
        frame_tx: &frame_tx,
        display_backlog: &display_backlog,
    };

    // VIDEO_CONFIG (0x0D) を 2 インスタンス持つ Object Properties を手組みする
    // (奇数型は長さ付きバイト列であり、`duplicate_loc_properties` は varint 値専用のため)
    let mut inner = Vec::new();
    shiguredo_moqt::varint::encode(0x0D, &mut inner);
    shiguredo_moqt::varint::encode(1, &mut inner);
    inner.push(0xAA);
    shiguredo_moqt::varint::encode(0, &mut inner);
    shiguredo_moqt::varint::encode(1, &mut inner);
    inner.push(0xBB);
    let mut properties = Vec::new();
    shiguredo_moqt::varint::encode(inner.len() as u64, &mut properties);
    properties.extend_from_slice(&inner);

    // deliver_video_object は位置の記録を行わないため、この経路では空の状態を渡す
    let last_received_locations =
        std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
    let delivery = VideoObjectDelivery {
        video_decode_order: &decode_order,
        video_delivery_order: &delivery_order,
        sink: &sink,
        recorder: None,
        last_received_locations: &last_received_locations,
        termination_tx: &termination_tx,
        track_video_config: None,
    };
    let result = deliver_video_object(
        10,
        0,
        Some(&properties),
        &bytes(b"payload"),
        None,
        &delivery,
    )
    .await;

    assert!(
        matches!(result, VideoDelivery::MalformedTrack),
        "malformed Track として配送を打ち切ること: {result:?}"
    );
    assert!(
        termination_rx.try_recv().is_err(),
        "malformed Track でセッション終了を依頼しないこと"
    );
    assert!(
        frame_rx.try_recv().is_err(),
        "malformed Track の Object は送出しないこと"
    );
}

/// FETCH 応答の映像配送が malformed Track で打ち切られたら stream を後始末すること
///
/// FETCH 応答 stream を Session の会計に残したままだと、DATA_STREAM_TIMEOUT
/// (30 秒) でセッションが閉じる。malformed Track はセッション終了ではなく
/// 購読 / fetch の cancel で扱うため、STOP_SENDING と drain で会計から外す必要がある。
/// 配送の継続とセッション終了の依頼では後始末しないことも固定する。
#[test]
fn video_fetch_stream_cleanup_follows_the_delivery_outcome() {
    assert!(
        video_fetch_stream_needs_cleanup(VideoDelivery::MalformedTrack),
        "malformed Track では STOP_SENDING と drain で stream を会計から外すこと"
    );
    assert!(
        !video_fetch_stream_needs_cleanup(VideoDelivery::Delivered(1)),
        "配送を続ける Object では stream を打ち切らないこと"
    );
    assert!(
        !video_fetch_stream_needs_cleanup(VideoDelivery::Terminated),
        "セッション終了を依頼したら stream の後始末はしないこと"
    );
}

/// datagram の音声 Object が MP4 へ保存されること
///
/// `--mp4` は受信した payload を再エンコードせずに mux する。datagram 経路も
/// stream 経路と同じ `record_audio_object` を通るため、録画対象になる。
#[tokio::test]
async fn audio_delivery_records_a_datagram_audio_object() {
    let path =
        std::env::temp_dir().join(format!("moq-sub-datagram-audio-{}.mp4", std::process::id()));
    std::fs::remove_file(&path).ok();

    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: None,
            }),
        },
    )
    .expect("録画を開始できること");
    let recorder_sender = recorder.sender();

    let packet = encode_opus_silence(48_000, 1);
    let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
    let (audio_tx, _audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        Some(&recorder_sender),
    );

    // 再生しない指定と同じくデコーダ無しでも録画は行う
    let properties_bytes = properties
        .encode()
        .expect("LOC プロパティを encode できること");
    let deliver = delivery
        .deliver(Some(loc(0, 0)), Some(&properties_bytes), &packet, None)
        .await;
    assert!(deliver, "録画のみの経路でも配送を継続すること");
    recorder.finish().expect("MP4 を finalize できること");

    // 書き出した MP4 を読み戻し、audio トラック 1 本にサンプルが 1 つ入っていることを見る
    let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
    let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(shiguredo_mp4::demux::Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    assert_eq!(
        demuxer
            .tracks()
            .expect("トラック情報を取得できること")
            .len(),
        1,
        "audio トラック 1 本の MP4 になること"
    );
    let mut samples = 0;
    while demuxer
        .next_sample()
        .expect("サンプルを読めること")
        .is_some()
    {
        samples += 1;
    }
    assert_eq!(
        samples, 1,
        "datagram で届いた音声が 1 サンプル保存されること"
    );

    std::fs::remove_file(&path).ok();
}

/// テスト用: 位置を作る
fn loc(group_id: u64, object_id: u64) -> Location {
    Location {
        group_id,
        object_id,
    }
}

/// テスト用: LOC の TIMESTAMP と位置を指定して音声 Object を 1 つ配送する
///
/// Timescale は 1_000_000 とする。Timestamp がそのままマイクロ秒になり、受信側の
/// 壁時計と比べられる値 (draft-ietf-moq-loc-05 §2.3.1.1) をそのまま渡せる。
async fn deliver_audio_at(
    delivery: &AudioDelivery<'_>,
    decoder: &mut AudioDecoder,
    location: Option<Location>,
    pts_us: i64,
    payload: &[u8],
) -> bool {
    let timestamp = u64::try_from(pts_us).expect("TIMESTAMP は 0 以上であること");
    let properties = audio_loc_properties(timestamp, 1_000_000, None);
    let properties_bytes = properties
        .encode()
        .expect("LOC プロパティを encode できること");
    delivery
        .deliver_bytes(
            location,
            Some(&properties_bytes),
            &bytes(payload),
            Some(decoder),
        )
        .await
}

/// 再生側が止まっている間も復号を続け、再開時には新しい音から鳴らせること
#[tokio::test]
async fn audio_delivery_keeps_the_newest_pcm_when_playout_falls_behind() {
    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = crate::audio_playout_queue::channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    // 取り出さないまま 20 ms の実 Opus を 10 件復号し、再生前に PCM を溜める。
    let locations: Vec<_> = (1..=10).map(|group| loc(group, 0)).collect();
    for (index, &location) in locations.iter().enumerate() {
        let pts_us = i64::try_from(index).expect("添字を変換できること") * 20_000;
        assert!(
            deliver_audio_at(&delivery, &mut decoder, Some(location), pts_us, &packet).await,
            "再生待ちの上限を超えても音声の受信を続けること"
        );
    }

    let ready: Vec<_> = std::iter::from_fn(|| audio_rx.try_recv().ok())
        .map(|(frame, _)| frame.location.expect("音声 Object の位置が残ること"))
        .collect();
    let drops = audio_rx.drops();
    assert!(ready.len() <= 8, "再生待ちに 160 ms を超えて残さないこと");
    if drops.expired == 0 {
        assert_eq!(ready, locations[2..], "古い 2 件だけを捨てること");
    } else {
        // テストの実行中にも、スレッドが一時停止されれば待ち時間超過で捨てる。
        assert!(
            ready
                .iter()
                .all(|location| locations[2..].contains(location))
                && ready.windows(2).all(|pair| pair[0] < pair[1]),
            "追加の破棄があっても、古い音へ戻らず順序を守ること"
        );
    }
    assert_eq!(
        ready.len() as u64 + drops.overflow + drops.expired,
        locations.len() as u64,
        "受け取ったか、滞留対策で捨てた音として全件を数えること"
    );
}

/// 同じ識別子の音声 Object の 2 回目は録画も復号も送出もしないこと
///
/// datagram は再送されない (RFC 9221 §3) ため、損失に備えて publisher が同じ Object を
/// 複数回送ることがある。2 回目を捨てないと同じ音を 2 回鳴らし、録画も重複する。
#[tokio::test]
async fn audio_delivery_drops_a_duplicated_object() {
    let path = std::env::temp_dir().join(format!(
        "moq-sub-duplicated-audio-{}.mp4",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();

    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: None,
            }),
        },
    )
    .expect("録画を開始できること");
    let recorder_sender = recorder.sender();

    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        Some(&recorder_sender),
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    // 同じ Object (識別子も TIMESTAMP も同じ) を 2 回配送する。冗長化した datagram の
    // 1 回目と 2 回目がこれにあたる
    let base_us = crate::wall_clock_us();
    for copy in 0..2 {
        assert!(
            deliver_audio_at(&delivery, &mut decoder, Some(loc(5, 0)), base_us, &packet).await,
            "重複した音声でも配送を継続すること: copy={copy}"
        );
    }
    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );

    // 復号と送出は 1 回だけである。2 回目も復号していれば、同じ TIMESTAMP のフレームが
    // もう 1 つ届く
    let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
        .map(|frame| frame.pts_us)
        .collect();
    assert_eq!(
        sent,
        vec![base_us],
        "同じ識別子の 2 回目は復号も送出もしないこと (送出順={sent:?})"
    );
    assert!(
        audio_rx.try_recv().is_err(),
        "2 回目で追加のフレームを送出しないこと"
    );
    // 重複として落とした 1 件を累計に残す。原因の切り分け用の内訳である
    let counters = delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .counters();
    assert_eq!(
        counters.duplicate_objects, 1,
        "重複として落とした Object を累計に数えること"
    );
    assert_eq!(
        counters.stale_objects, 0,
        "重複の経路では stale を数えないこと"
    );
    assert_eq!(
        counters.before_boundary_objects, 0,
        "境界が無いため境界以下を数えないこと"
    );

    recorder.finish().expect("MP4 を finalize できること");

    // 書き出した MP4 を読み戻し、録画も 1 サンプルだけであることを見る
    let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
    let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(shiguredo_mp4::demux::Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    let mut samples = 0;
    while demuxer
        .next_sample()
        .expect("サンプルを読めること")
        .is_some()
    {
        samples += 1;
    }
    assert_eq!(
        samples, 1,
        "同じ識別子の 2 回目は録画もしないこと (サンプル数={samples})"
    );

    std::fs::remove_file(&path).ok();
}

/// 音声配送の累計が増えたときだけログ用に更新すること
///
/// 100 ms の tick で累計を前回のログと比べ、増えたときだけ info を出す。増えていないときに
/// 同じ内容を出し続けるとログが埋もれ、原因の切り分けに使えなくなる。
#[test]
fn audio_delivery_counters_are_logged_only_when_they_increase() {
    let mut previous = AudioDeliveryCounters::default();
    log_audio_delivery_counters(&mut previous, AudioDeliveryCounters::default());
    assert_eq!(
        previous,
        AudioDeliveryCounters::default(),
        "増えていないときはログを出さず、前回の値を変えないこと"
    );

    let current = AudioDeliveryCounters {
        duplicate_objects: 2,
        stale_objects: 3,
        before_boundary_objects: 4,
    };
    log_audio_delivery_counters(&mut previous, current);
    assert_eq!(
        previous, current,
        "増えたときはログを出して前回の値を更新すること"
    );

    // 同じ累計をもう一度渡しても、ログは出さず前回の値も変えない
    log_audio_delivery_counters(&mut previous, current);
    assert_eq!(previous, current, "同じ累計では前回の値を変えないこと");
}

/// 位置の分からない音声が並び替わって届いても、送出済みの TIMESTAMP を巻き戻さないこと
///
/// live の datagram は並び替わって届きうる (draft-ietf-moq-transport-23 §2.2 (Subgroups) /
/// §2.3.1 (Group IDs))。音声の再生は TIMESTAMP の順を前提とする
/// (映像と違い、復号の出力がそのまま提示の順になる) ため、古い音声は送出しない。
///
/// 判定が無いと、遅れて届いた古い TIMESTAMP が再生経路へ流れ、送出済みの TIMESTAMP
/// から巻き戻る。
#[tokio::test]
async fn audio_delivery_does_not_send_objects_older_than_the_delivered_one() {
    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    // TIMESTAMP は受信側の壁時計と比べられる (受信側の追いつきの判定)。大きく離れていると
    // 復号器の作り直しが動くため、実際に受信するときと同じく現在時刻を基準にする
    let base_us = crate::wall_clock_us();
    // 20 ms 間隔の音声。0 から 3 が購読より前、4 以降が購読のあとである
    let pts_us = |index: i64| base_us + index * 20_000;

    // 1. live の音声 (購読後に届いた最新のもの) を送出する
    assert!(
        deliver_audio_at(&delivery, &mut decoder, None, pts_us(4), &packet).await,
        "live の音声は配送を継続すること"
    );
    // 2. 並び替わって、購読後に届いた音声より古い TIMESTAMP の音声が遅れて届く
    for index in 0..4 {
        assert!(
            deliver_audio_at(&delivery, &mut decoder, None, pts_us(index), &packet).await,
            "古い音声でも配送を継続すること"
        );
    }
    // 3. live の音声が続く
    assert!(
        deliver_audio_at(&delivery, &mut decoder, None, pts_us(5), &packet).await,
        "live の音声は配送を継続すること"
    );

    // 4. Object Status のみの Object と違反ではないため、セッション終了は依頼されない
    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );

    let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
        .map(|frame| frame.pts_us)
        .collect();
    for pair in sent.windows(2) {
        assert!(
            pair[0] <= pair[1],
            "音声の PTS が巻き戻らないこと: {} -> {}",
            pair[0],
            pair[1]
        );
    }
    assert_eq!(
        sent,
        vec![pts_us(4), pts_us(5)],
        "送出済みの TIMESTAMP より古い音声は再生経路へ流さないこと (送出順={sent:?})"
    );
    assert_eq!(
        delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .last_pts_us(),
        Some(pts_us(5)),
        "送出順の判定は datagram と subgroup stream の経路で共有すること"
    );
    // 送出済みの TIMESTAMP より古い 4 件を累計に残す
    let counters = delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .counters();
    assert_eq!(
        counters.stale_objects, 4,
        "送出済みの TIMESTAMP より古い音声を累計に数えること"
    );
    assert_eq!(
        counters.duplicate_objects, 0,
        "位置が分からない Object は重複として数えないこと"
    );
    assert_eq!(
        counters.before_boundary_objects, 0,
        "境界が無いため境界以下を数えないこと"
    );
}

/// 配送順の逆転と、配信時計の後方補正を区別すること
#[tokio::test]
async fn audio_delivery_preserves_a_backward_wall_clock_step_in_location_order() {
    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    // 送信側の壁時計が約 3 秒戻る直前の Group 11 の Object が、補正後の Group 12 の
    // Object より遅れて届く。新しい TIMESTAMP を持つ遅着を落とし、補正後の音声を通す。
    let before_step = crate::wall_clock_us();
    let after_step = before_step - 3_000_000;
    for (position, timestamp_us) in [
        (loc(10, 0), before_step),
        (loc(12, 0), after_step),
        (loc(11, 0), before_step + 20_000),
        (loc(13, 0), after_step + 20_000),
    ] {
        let timestamp = u64::try_from(timestamp_us).expect("壁時計は 0 以上であること");
        let properties = audio_loc_properties_without_timescale(timestamp, None)
            .encode()
            .expect("LOC プロパティを encode できること");
        assert!(
            delivery
                .deliver_bytes(
                    Some(position),
                    Some(&properties),
                    &bytes(&packet),
                    Some(&mut decoder)
                )
                .await,
            "位置と TIMESTAMP の順序が異なっても配送を継続すること"
        );
    }
    let sent: Vec<_> = audio_rx
        .try_iter()
        .map(|frame| (frame.location, frame.pts_us, frame.timestamp_kind))
        .collect();
    assert_eq!(
        sent,
        [
            (Some(loc(10, 0)), before_step, TimestampKind::WallClock),
            (Some(loc(12, 0)), after_step, TimestampKind::WallClock),
            (
                Some(loc(13, 0)),
                after_step + 20_000,
                TimestampKind::WallClock,
            ),
        ],
        "進んだ位置の時計補正を通し、遅着した補正前の音声を落とすこと"
    );
}

/// 購読の境界以下の音声が再生経路へ流れないこと
///
/// 購読の境界は `SUBSCRIBE_OK` の Largest Object であり、その位置の Object は live と relay の
/// replay の両方で届きうる (draft-ietf-moq-transport-23 §3.1.4)。境界以下を送出しないため、
/// どちらで届いても再生経路へは流れない。
///
/// 境界より後の live の音声は送出し、順序の判定も境界より後の分だけで働く。
/// 境界以下の音声は catch-up の観測へも渡さない。
///
/// 同じ位置を 3 回届ける手順があるが、2 回目以降は同じ識別子の重複として先に落ちる
/// (datagram の冗長化による copy と同じ扱い)。境界以下の判定そのものは、位置の異なる
/// 手順で固定する。
#[tokio::test]
async fn audio_delivery_does_not_send_objects_before_the_subscription_boundary() {
    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    // 購読の境界 (SUBSCRIBE_OK の Largest Object) は Group 100 / Object 0 とする
    delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .set_boundary(Some(Location {
            group_id: 100,
            object_id: 0,
        }));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    // TIMESTAMP は受信側の壁時計と比べられる (受信側の追いつきの判定)。実際に受信するときと
    // 同じく現在時刻を基準にする
    let base_us = crate::wall_clock_us();
    let pts_us = |index: i64| base_us + index * 20_000;

    // 1. 境界の位置の Object が relay の replay で届く
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 0)),
            pts_us(0),
            &packet
        )
        .await,
        "境界以下の音声でも配送を継続すること"
    );
    // 2. 境界より前の Group の Object が届く
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(99, 3)),
            pts_us(1),
            &packet
        )
        .await,
        "境界以下の音声でも配送を継続すること"
    );

    // 境界以下の音声は復号も送出もしないため、catch-up の観測にも渡らない
    assert_eq!(
        catch_up
            .lock()
            .expect("audio catch up の lock が poison されていないこと")
            .snapshot()
            .lag_ms,
        None,
        "境界以下の音声を catch-up の観測へ渡さないこと"
    );

    // 3. live の音声が届く
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 1)),
            pts_us(2),
            &packet
        )
        .await,
        "live の音声は配送を継続すること"
    );
    // 4. 境界の位置の Object が live でも届く (1. と同じ位置)
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 0)),
            pts_us(0),
            &packet
        )
        .await,
        "境界の位置の音声でも配送を継続すること"
    );
    // 5. live の音声が続く
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 2)),
            pts_us(3),
            &packet
        )
        .await,
        "live の音声は配送を継続すること"
    );
    // 6. 境界以下の音声が、live よりずっと古い TIMESTAMP で届く (replay が遅れた場合)。
    // 復号も観測もしないため、追いつきの遅れは live の値から動かない
    let lag_after_live = catch_up
        .lock()
        .expect("audio catch up の lock が poison されていないこと")
        .snapshot()
        .lag_ms;
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 0)),
            base_us - 5_000_000,
            &packet
        )
        .await,
        "境界以下の音声でも配送を継続すること"
    );
    assert_eq!(
        catch_up
            .lock()
            .expect("audio catch up の lock が poison されていないこと")
            .snapshot()
            .lag_ms,
        lag_after_live,
        "境界以下の音声で catch-up の遅れを更新しないこと"
    );

    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );
    let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
        .map(|frame| frame.pts_us)
        .collect();
    assert_eq!(
        sent,
        vec![pts_us(2), pts_us(3)],
        "境界以下の音声は再生経路へ流さないこと (送出順={sent:?})"
    );
    assert_eq!(
        delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .last_pts_us(),
        Some(pts_us(3)),
        "境界より後の live だけで送出順の基準を進めること"
    );
    // 落とした理由の内訳を固定する。境界の位置を 3 回届けているが、2 回目以降は重複として
    // 先に落ちるため、境界以下の累計は重複と二重に数えない
    let counters = delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .counters();
    assert_eq!(
        counters.duplicate_objects, 2,
        "同じ識別子の 2 回目を重複として数えること"
    );
    assert_eq!(
        counters.before_boundary_objects, 2,
        "境界以下と判定した Object を数えること"
    );
    assert_eq!(
        counters.stale_objects, 0,
        "境界以下の音声は送出順の判定まで至らないこと"
    );
}

/// 受信の入口の入力の遅れが、復号の出力の遅れから引かれた「復号が足している遅れ」として
/// 追いつきの観測へ渡ること
///
/// 壁時計の TIMESTAMP (Timescale なし) を持つ音では、復号へ渡す直前の到着から入力の遅れを
/// 測り、復号の出力の遅れから引いた値を統計へ残す。TIMESTAMP に Timescale がある
/// (メディア時刻である) 音では測れず、出力の遅れをそのまま使う。
#[tokio::test]
async fn audio_delivery_passes_the_input_lag_to_the_catch_up() {
    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    // 1. 壁時計の TIMESTAMP (Timescale なし) を持つ音。配送の直前に測った壁時計を
    // TIMESTAMP にするため、入力の遅れは 0 前後になる
    let base_us = crate::wall_clock_us();
    let timestamp = u64::try_from(base_us).expect("壁時計は 0 以上であること");
    let properties = audio_loc_properties_without_timescale(timestamp, None);
    let properties_bytes = properties
        .encode()
        .expect("LOC プロパティを encode できること");
    assert!(
        delivery
            .deliver_bytes(
                None,
                Some(&properties_bytes),
                &bytes(&packet),
                Some(&mut decoder)
            )
            .await,
        "壁時計の TIMESTAMP を持つ音でも配送を継続すること"
    );
    let stats = catch_up
        .lock()
        .expect("audio catch up の lock が poison されていないこと")
        .snapshot();
    let lag_ms = stats.lag_ms.expect("復号の出力の遅れを観測すること");
    let input_lag_ms = stats
        .input_lag_ms
        .expect("壁時計の TIMESTAMP では入力の遅れを測ること");
    let decode_lag_ms = stats
        .decode_lag_ms
        .expect("「復号が足している遅れ」を残すこと");
    assert!(
        (0..=1_000).contains(&input_lag_ms),
        "配送の直前の TIMESTAMP なので入力の遅れは 0 前後になること: {input_lag_ms}"
    );
    assert_eq!(
        lag_ms - input_lag_ms,
        decode_lag_ms,
        "出力の遅れから入力の遅れを引いた値が「復号が足している遅れ」であること"
    );

    // 2. Timescale がある (メディア時刻である) 音。入力の遅れは測れないため、出力の遅れを
    // そのまま使う (負の遅れは健全な状態として 0 に寄せる)
    let media_pts_us = base_us + 20_000;
    let media_timestamp = u64::try_from(media_pts_us).expect("時刻は 0 以上であること");
    let properties = audio_loc_properties(media_timestamp, 1_000_000, None);
    let properties_bytes = properties
        .encode()
        .expect("LOC プロパティを encode できること");
    assert!(
        delivery
            .deliver_bytes(
                None,
                Some(&properties_bytes),
                &bytes(&packet),
                Some(&mut decoder)
            )
            .await,
        "メディア時刻の音でも配送を継続すること"
    );
    let stats = catch_up
        .lock()
        .expect("audio catch up の lock が poison されていないこと")
        .snapshot();
    assert_eq!(
        stats.input_lag_ms, None,
        "Timescale がある音では入力の遅れを測らないこと"
    );
    assert_eq!(
        stats.decode_lag_ms,
        stats.lag_ms.map(|lag_ms| lag_ms.max(0)),
        "測れないときは出力の遅れをそのまま使い、負の遅れは 0 に寄せること"
    );

    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );
    let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
        .map(|frame| frame.pts_us)
        .collect();
    assert_eq!(
        sent,
        vec![base_us, media_pts_us],
        "どちらの音も再生経路へ流すこと (送出順={sent:?})"
    );
}

/// Largest Object を告知しない購読では、すべての音声を live として送出すること
///
/// draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) は Object が publish
/// されていれば LARGEST_OBJECT を MUST 含むと定めるため、省略は未 publish を意味する。
/// 境界が無いことを理由に無音にしない。
#[tokio::test]
async fn audio_delivery_sends_objects_when_there_is_no_boundary() {
    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    // 境界を設定しない (Largest Object が告知されなかった購読)
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    let base_us = crate::wall_clock_us();
    let pts_us = |index: i64| base_us + index * 20_000;

    // 位置が分からない Object も live として送出する
    assert!(
        deliver_audio_at(&delivery, &mut decoder, None, pts_us(0), &packet).await,
        "位置が分からない音声でも配送を継続すること"
    );
    // 位置が分かる Object も、境界が無いため live として送出する
    assert!(
        deliver_audio_at(&delivery, &mut decoder, Some(loc(1, 0)), pts_us(1), &packet).await,
        "境界が無いときの音声でも配送を継続すること"
    );

    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );
    let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
        .map(|frame| frame.pts_us)
        .collect();
    assert_eq!(
        sent,
        vec![pts_us(0), pts_us(1)],
        "境界が無いときはすべての音声を送出すること (送出順={sent:?})"
    );
}

/// 購読の境界以下の音声でも Audio Config の検証が行われること
///
/// 境界以下は送出も録画も復号もしないが、Audio Config は Properties から検証する。
/// OpusHead は publisher が最初の音声 Object にだけ載せ、その Object は購読の境界以下と
/// して落ちるためである。
#[tokio::test]
async fn audio_delivery_validates_audio_config_before_the_subscription_boundary() {
    let packet = encode_opus_silence(48_000, 1);
    let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
    let properties_bytes = properties
        .encode()
        .expect("LOC プロパティを encode できること");

    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .set_boundary(Some(Location {
            group_id: 10,
            object_id: 0,
        }));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    let deliver = delivery
        .deliver_bytes(
            Some(loc(10, 0)),
            Some(&properties_bytes),
            &bytes(&packet),
            Some(&mut decoder),
        )
        .await;

    assert!(deliver, "境界以下の音声でも配送を継続すること");
    assert_eq!(
        audio_config_validated_generation.load(Ordering::Acquire),
        1,
        "境界以下の音声でも Audio Config を検証済みとして記録すること"
    );
    assert!(
        audio_rx.try_recv().is_err(),
        "境界以下の音声は復号済みフレームを送出しないこと"
    );
    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );
}

/// 購読の境界以下の音声が MP4 へ保存されないこと
///
/// 録画は復号の可否に関わらず行うが、購読より前に publish された音声は購読の時点で
/// 不要である。境界以下を録画しないため、同じ Object が live と relay の replay の両方で
/// 届いても MP4 に重複が残らない。
#[tokio::test]
async fn audio_delivery_does_not_record_objects_before_the_subscription_boundary() {
    let path =
        std::env::temp_dir().join(format!("moq-sub-audio-boundary-{}.mp4", std::process::id()));
    std::fs::remove_file(&path).ok();

    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: None,
            }),
        },
    )
    .expect("録画を開始できること");
    let recorder_sender = recorder.sender();

    // 境界以下の音声 (relay の replay) と live の音声で TIMESTAMP と payload を変える。
    // MP4 の先頭サンプルの decode timestamp は 0 になるため、保存された Object は
    // payload で見分ける
    let boundary_below = audio_loc_properties(960, 48_000, None)
        .encode()
        .expect("LOC プロパティを encode できること");
    let live = audio_loc_properties(1_920, 48_000, None)
        .encode()
        .expect("LOC プロパティを encode できること");
    let boundary_below_payload = b"boundary-before-live";
    let live_payload = b"live";

    let (audio_tx, _audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
    delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .set_boundary(Some(Location {
            group_id: 10,
            object_id: 0,
        }));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        Some(&recorder_sender),
    );

    // 境界以下の音声は録画しない
    assert!(
        delivery
            .deliver_bytes(
                Some(loc(10, 0)),
                Some(&boundary_below),
                &bytes(boundary_below_payload),
                None
            )
            .await,
        "境界以下の音声でも配送を継続すること"
    );
    // 境界より後の live の音声は録画する
    assert!(
        delivery
            .deliver_bytes(Some(loc(10, 1)), Some(&live), &bytes(live_payload), None)
            .await,
        "live の音声でも配送を継続すること"
    );
    recorder.finish().expect("MP4 を finalize できること");

    // 書き出した MP4 を読み戻し、live の音声だけが 1 サンプル入っていることを見る
    let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
    let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(shiguredo_mp4::demux::Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    let mut samples = 0;
    let mut recorded: Vec<u8> = Vec::new();
    while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
        samples += 1;
        let start = sample.data_offset as usize;
        recorded.extend_from_slice(&bytes[start..start + sample.data_size]);
    }
    assert_eq!(
        samples, 1,
        "境界以下の音声は保存せず、live の音声だけを保存すること"
    );
    assert_eq!(
        recorded,
        live_payload.to_vec(),
        "保存された音声が live の Object であること"
    );

    std::fs::remove_file(&path).ok();
}

/// 音声 Object の位置が datagram / subgroup stream それぞれの Group ID と Object ID から
/// 取れること
///
/// 2 つの経路は位置の持ち方が異なるため、取り違えをここで固定する。位置を取り違えると、
/// 購読の境界と比べられず境界以下の音声が再生経路へ流れる。
#[test]
fn audio_object_location_comes_from_each_paths_group_and_object_id() {
    const AUDIO_ALIAS: u64 = 7;
    const GROUP_ID: u64 = 1_000;
    const OBJECT_ID: u64 = 42;

    // datagram は OBJECT_DATAGRAM のヘッダが位置を持つ
    let properties = audio_loc_properties(960, 48_000, None);
    let raw = object_datagram_wire(
        AUDIO_ALIAS,
        GROUP_ID,
        OBJECT_ID,
        Some(&properties),
        b"payload",
        None,
    );
    let mut track_map = HashMap::new();
    insert_track_subscription(&mut track_map, AUDIO_ALIAS, TrackKind::Audio);
    let DatagramAction::DeliverAudio { datagram, .. } =
        plan_datagram(&raw, &track_map, None, None, false)
    else {
        panic!("音声トラックの datagram は配送対象になること");
    };
    assert_eq!(
        datagram_object_location(&datagram),
        loc(GROUP_ID, OBJECT_ID),
        "datagram の位置はヘッダの Group ID と Object ID であること"
    );

    // subgroup stream は Group ID を Subgroup Header が持ち、Object ID はデルタ解決済みである。
    // 実エンコーダで組み立てたバイト列を実デコーダで復号した値を使う
    let header = SubgroupHeader {
        track_alias: AUDIO_ALIAS,
        group_id: GROUP_ID,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: true,
    };
    let mut bytes = header.encode();
    let object = SubgroupObject {
        object_id_delta: OBJECT_ID,
        payload_length: 1,
        status: None,
    };
    object
        .encode(false, None, &mut bytes)
        .expect("SUBGROUP_OBJECT を encode できること");
    bytes.extend_from_slice(b"x");
    let mut decoder = SubgroupStreamDecoder::new();
    decoder.push(&bytes);
    let decoded_header = decoder
        .try_decode_header()
        .expect("SUBGROUP_HEADER を decode できること")
        .expect("SUBGROUP_HEADER が揃っていること");
    let decoded_object = decoder
        .try_decode_object()
        .expect("SUBGROUP_OBJECT を decode できること")
        .expect("SUBGROUP_OBJECT が揃っていること");
    assert_eq!(
        subgroup_object_location(&decoded_header, &decoded_object),
        loc(GROUP_ID, OBJECT_ID),
        "subgroup stream の位置は Header の Group ID と解決済みの Object ID であること"
    );
}

/// 境界より後の live の音声が並び替わって届いたときも、古い位置の音声を送出しないこと
///
/// 境界の判定は購読より前の音声だけを落とすため、境界より後の並び替え
/// (draft-ietf-moq-transport-23 §2.2 (Subgroups) / §2.3.1 (Group IDs)) は
/// 位置の判定が防ぐ。GOAWAY の移行直後などに起こりうる。
#[tokio::test]
async fn audio_delivery_drops_reordered_live_objects_after_the_boundary() {
    let packet = encode_opus_silence(48_000, 1);
    let (audio_tx, audio_rx) = test_audio_channel();
    let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
    let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
    let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
    let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(Some(loc(100, 0))));
    let delivery = test_audio_delivery(
        &audio_tx,
        &audio_config_validated_generation,
        1,
        &termination_tx,
        &catch_up,
        &delivery_order,
        None,
    );
    let mut decoder =
        AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");

    let base_us = crate::wall_clock_us();
    let pts_us = |index: i64| base_us + index * 20_000;

    // 1. 境界より後の live の音声を送出する
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 2)),
            pts_us(5),
            &packet
        )
        .await,
        "live の音声は配送を継続すること"
    );
    // 2. 境界より後の live の音声が、送出済みの位置より前の位置で遅れて届く
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 1)),
            pts_us(3),
            &packet
        )
        .await,
        "並び替わった音声でも配送を継続すること"
    );
    // 3. live の音声が続く
    assert!(
        deliver_audio_at(
            &delivery,
            &mut decoder,
            Some(loc(100, 3)),
            pts_us(6),
            &packet
        )
        .await,
        "live の音声は配送を継続すること"
    );

    assert!(
        termination_rx.try_recv().is_err(),
        "書式違反が無いためセッション終了は依頼されないこと"
    );
    let sent: Vec<i64> = std::iter::from_fn(|| audio_rx.try_recv().ok())
        .map(|frame| frame.pts_us)
        .collect();
    assert_eq!(
        sent,
        vec![pts_us(5), pts_us(6)],
        "境界より後に並び替わって届いた古い音声は送出しないこと (送出順={sent:?})"
    );
    assert_eq!(
        delivery_order
            .lock()
            .expect("audio delivery order の lock が poison されていないこと")
            .last_pts_us(),
        Some(pts_us(6)),
        "送出しなかった音声で基準を戻さないこと"
    );
    // 並び替わって届いた古い 1 件を stale の累計に残す
    let counters = delivery_order
        .lock()
        .expect("audio delivery order の lock が poison されていないこと")
        .counters();
    assert_eq!(
        counters.stale_objects, 1,
        "並び替わって届いた古い音声を累計に数えること"
    );
    assert_eq!(
        counters.duplicate_objects, 0,
        "位置が異なるため重複では数えないこと"
    );
    assert_eq!(
        counters.before_boundary_objects, 0,
        "境界より後だけを届けるため境界以下では数えないこと"
    );
}

/// 音声だけの購読かどうかの判定
///
/// 映像トラックを購読しない構成で音声だけが有効なときだけ true になる。プレイヤーは
/// このときだけ到着基準の再生の遅れに下限を足し、目標の時刻を守らない。
#[test]
fn audio_only_subscription_requires_audio_without_video() {
    assert!(
        is_audio_only_subscription(false, true),
        "映像を購読せず音声だけを購読するときは音声だけの再生であること"
    );
    assert!(
        !is_audio_only_subscription(true, true),
        "映像も購読しているときは音声だけの再生ではないこと"
    );
    assert!(
        !is_audio_only_subscription(false, false),
        "何も購読していないときは音声だけの再生ではないこと"
    );
    assert!(
        !is_audio_only_subscription(true, false),
        "映像だけを購読しているときは音声だけの再生ではないこと"
    );
}

/// 映像の購読境界の判定を固定する
///
/// 購読より前に publish された映像は relay の replay や FETCH の応答で届く。境界以下の
/// 映像は復号はするが表示しない、という規則を実デコーダと MP4 の読み戻しで確認する。
/// モックやスタブは使わない。
mod video_delivery_boundary_tests {
    use super::*;

    /// テスト用: 購読境界の状態を共有する `Arc` を作る
    fn delivery_order_with_boundary(
        boundary: Option<Location>,
    ) -> std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>> {
        std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(boundary)))
    }

    /// テスト用: 映像 Object の LOC Properties を組み立てる
    ///
    /// `video_config` を渡すと PROP_VIDEO_CONFIG を載せる。キーフレームは
    /// PROP_VIDEO_FRAME_MARKING の I ビット (0x20) で示す (RFC 9626 §3.2)。
    fn video_loc_properties(
        timestamp: u64,
        timescale: u64,
        video_config: Option<&[u8]>,
        is_keyframe: bool,
    ) -> LocProperties {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(timestamp),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESCALE,
            value: LocPropertyValue::VarInt(timescale),
        });
        props.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(vec![if is_keyframe { 0x20 } else { 0x00 }]),
        });
        if let Some(config) = video_config {
            props.push(LocProperty {
                prop_id: PROP_VIDEO_CONFIG,
                value: LocPropertyValue::Bytes(config.to_vec()),
            });
        }
        props
    }

    /// object モードで到着順が入れ替わっても Object ID 順に復号し、復号器を共有すること
    ///
    /// publisher が 1 Object を 1 Subgroup に載せる object モードでは、Group 内の
    /// Subgroup が到着順に入れ替わる。並べ替えバッファが Object ID 順に配送し、
    /// 購読で共有する 1 つの復号器でキーフレームと delta を続けて復号できることを
    /// 実 VP8 エンコーダ / デコーダで確かめる。Object ごとに復号器を作ると、先に届いた
    /// delta は参照フレームを持たず復号できない。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn object_mode_reorders_objects_and_shares_one_decoder() {
        let (keyframe, inter) = encode_vp8_frames();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let video_decode_order =
            std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let video_delivery_order = delivery_order_with_boundary(None);
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations {
                catalog: None,
                video: None,
                audio: None,
                sap_timeline: None,
            }));
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let object_mode_video =
            ObjectModeVideo::new(StreamMapping::Object, true, Some("vp8"), None);
        let delivery = VideoObjectDelivery {
            video_decode_order: &video_decode_order,
            video_delivery_order: &video_delivery_order,
            sink: &sink,
            recorder: None,
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let group_id = 7;

        // 後ろの Object (delta) を先に届ける。キーフレームが届くまで保留する。保留の期限
        // (受信から 20 ms) がテストの実行時間で切れないよう、受信時刻を 10 秒先にする
        let inter_properties = video_loc_properties(1_000, 1_000, None, false)
            .encode()
            .expect("LOC プロパティを encode できること");
        let result = object_mode_video
            .deliver_object(
                ObjectModeVideoObject {
                    group_id,
                    object_id: 1,
                    properties_bytes: Some(inter_properties),
                    payload: inter.into(),
                    received_at_us: crate::wall_clock_us() + 10_000_000,
                    cmaf_segments: None,
                },
                &delivery,
            )
            .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(0),
            "キーフレームが届くまでは復号せず保留すること"
        );
        assert!(
            frame_rx.try_recv().is_err(),
            "保留中の Object を先に復号しないこと"
        );

        // キーフレームが届くと、同じ復号器で Object 0 → 1 の順に復号する
        let keyframe_properties = video_loc_properties(0, 1_000, None, true)
            .encode()
            .expect("LOC プロパティを encode できること");
        let result = object_mode_video
            .deliver_object(
                ObjectModeVideoObject {
                    group_id,
                    object_id: 0,
                    properties_bytes: Some(keyframe_properties),
                    payload: keyframe.into(),
                    received_at_us: crate::wall_clock_us(),
                    cmaf_segments: None,
                },
                &delivery,
            )
            .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(2),
            "キーフレームが揃ったら Object ID 順に 2 フレームを復号すること"
        );
        let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
        assert_eq!(
            frames.len(),
            2,
            "キーフレームと delta の 2 フレームが送出されること"
        );
        assert_eq!(
            frames[0].timestamp_us,
            Some(0),
            "先頭のキーフレームが先に送出されること"
        );
        assert_eq!(
            frames[1].timestamp_us,
            Some(1_000_000),
            "後続の delta が後に送出されること"
        );
        assert!(
            frames.iter().all(|frame| frame.decoded_us > 0),
            "媒体時刻と別に、復号の完了を観測した壁時計の時刻を載せること"
        );
        assert_eq!(
            last_received_locations
                .lock()
                .expect("last locations の lock が poison されていないこと")
                .video,
            Some(Location {
                group_id,
                object_id: 1,
            }),
            "配送した最後の Object の位置を記録すること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );
    }

    /// object モードの FETCH 応答とライブを同じ復号器で続けて復号すること
    ///
    /// FETCH で Group の先頭 (キーフレーム) を取得し、その続きの delta がライブの Subgroup で
    /// 届く場合を確かめる。ライブの delta が FETCH より先に届いても、FETCH で参照が揃った
    /// 時点で FETCH の Object の後に復号する。FETCH を別の復号器で復号すると、ライブの
    /// delta は参照フレームを持たない。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn object_mode_continues_live_objects_after_the_fetched_prefix() {
        let (keyframe, inter) = encode_vp8_frames();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let video_decode_order =
            std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let video_delivery_order = delivery_order_with_boundary(None);
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations {
                catalog: None,
                video: None,
                audio: None,
                sap_timeline: None,
            }));
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let object_mode_video =
            ObjectModeVideo::new(StreamMapping::Object, true, Some("vp8"), None);
        let delivery = VideoObjectDelivery {
            video_decode_order: &video_decode_order,
            video_delivery_order: &video_delivery_order,
            sink: &sink,
            recorder: None,
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let group_id = 9;

        // ライブの delta が FETCH より先に届く。参照 (Object 0) が揃うまで保留する。保留の
        // 期限 (受信から 20 ms) がテストの実行時間で切れないよう、受信時刻を 10 秒先にする
        let inter_properties = video_loc_properties(1_000, 1_000, None, false)
            .encode()
            .expect("LOC プロパティを encode できること");
        let result = object_mode_video
            .deliver_object(
                ObjectModeVideoObject {
                    group_id,
                    object_id: 1,
                    properties_bytes: Some(inter_properties),
                    payload: inter.into(),
                    received_at_us: crate::wall_clock_us() + 10_000_000,
                    cmaf_segments: None,
                },
                &delivery,
            )
            .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(0),
            "参照が揃うまではライブの delta を復号しないこと"
        );

        // FETCH 応答でキーフレームが届くと、同じ復号器でキーフレーム → ライブの delta の
        // 順に復号する
        let keyframe_properties = video_loc_properties(0, 1_000, None, true)
            .encode()
            .expect("LOC プロパティを encode できること");
        let result = object_mode_video
            .deliver_fetched_object(
                group_id,
                0,
                Some(&keyframe_properties),
                &bytes(&keyframe),
                &delivery,
            )
            .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(2),
            "FETCH のキーフレームと、その続きのライブの delta を復号すること"
        );
        let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
        assert_eq!(frames.len(), 2, "2 フレームが送出されること");
        assert_eq!(
            frames[0].timestamp_us,
            Some(0),
            "FETCH のキーフレームが先に送出されること"
        );
        assert_eq!(
            frames[1].timestamp_us,
            Some(1_000_000),
            "ライブの delta が後に送出されること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );
    }

    /// テスト用: 実エンコーダで VP8 のキーフレームと後続の inter frame を 1 つずつ作る
    ///
    /// 実デコーダで復号できる本物のフレームを使う。
    pub(super) fn encode_vp8_frames() -> (Vec<u8>, Vec<u8>) {
        use std::num::NonZeroUsize;

        use shiguredo_libvpx::{
            CodecConfig, EncodeOptions, Encoder, EncoderConfig, ImageData, ImageFormat, Vp8Config,
        };

        const WIDTH: usize = 64;
        const HEIGHT: usize = 48;
        // 単色ではなく位置に応じて値を変え、実デコーダを通ったことを確かめられるようにする
        let mut y = vec![0u8; WIDTH * HEIGHT];
        for row in 0..HEIGHT {
            for col in 0..WIDTH {
                y[row * WIDTH + col] = ((row + col) % 200) as u8;
            }
        }
        let u = vec![96u8; WIDTH / 2 * (HEIGHT / 2)];
        let v = vec![160u8; WIDTH / 2 * (HEIGHT / 2)];
        let mut config = EncoderConfig::new(
            WIDTH,
            HEIGHT,
            ImageFormat::I420,
            CodecConfig::Vp8(Vp8Config::default()),
        );
        // 2 フレーム目を inter frame にするため、キーフレームの自動挿入を止める
        config.keyframe_interval = NonZeroUsize::new(300);
        config.lag_in_frames = NonZeroUsize::new(1);
        let mut encoder = Encoder::new(config).expect("テスト用エンコーダを作成できること");
        let image = ImageData::I420 {
            y: &y,
            u: &u,
            v: &v,
        };
        encoder
            .encode(
                &image,
                &EncodeOptions {
                    force_keyframe: true,
                },
            )
            .expect("テスト用キーフレームをエンコードできること");
        // 次の encode の前に、next_frame が None を返すまで取り出す
        let mut keyframe = None;
        while let Some(frame) = encoder.next_frame() {
            if keyframe.is_none() {
                assert!(
                    frame.is_keyframe(),
                    "テスト用フレームがキーフレームであること"
                );
                keyframe = Some(frame.data().to_vec());
            }
        }
        let keyframe = keyframe.expect("キーフレームのエンコード結果が得られること");
        encoder
            .encode(
                &image,
                &EncodeOptions {
                    force_keyframe: false,
                },
            )
            .expect("テスト用 inter frame をエンコードできること");
        let mut inter_frame = None;
        while let Some(frame) = encoder.next_frame() {
            if inter_frame.is_none() {
                assert!(
                    !frame.is_keyframe(),
                    "2 つ目のテスト用フレームが inter frame であること"
                );
                inter_frame = Some(frame.data().to_vec());
            }
        }
        let inter_frame = inter_frame.expect("inter frame のエンコード結果が得られること");
        (keyframe, inter_frame)
    }

    /// テスト用: MP4 を読み戻し、(timestamp, payload) の列を返す
    fn read_mp4_samples(path: &std::path::Path) -> Vec<(u64, Vec<u8>)> {
        let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
        let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(shiguredo_mp4::demux::Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let mut samples = Vec::new();
        while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
            let start = sample.data_offset as usize;
            samples.push((
                sample.timestamp,
                bytes[start..start + sample.data_size].to_vec(),
            ));
        }
        samples
    }

    /// テスト用: 映像 Object を 1 つ配送経路へ流した結果を返す
    ///
    /// `deliver_video_object` の引数が多いため、テストで位置・時刻・ペイロードだけを
    /// 変えて呼べるようにまとめる。再生するテストでは実デコーダを渡し、録画だけの
    /// テストでは `None` を渡す。
    #[expect(clippy::too_many_arguments)]
    pub(super) async fn deliver_video_at(
        delivery_order: &std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
        decode_order: &std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
        decoder: Option<&mut decoder::VideoDecoder>,
        recorder: Option<&RecorderSender>,
        sink: &FrameSink<'_>,
        termination_tx: &tokio::sync::mpsc::Sender<SessionError>,
        location: Location,
        timestamp: u64,
        timescale: u64,
        video_config: Option<&[u8]>,
        is_keyframe: bool,
        payload: &[u8],
    ) -> VideoDelivery {
        let properties = video_loc_properties(timestamp, timescale, video_config, is_keyframe)
            .encode()
            .expect("LOC プロパティを encode できること");
        // deliver_video_object は位置の記録を行わないため、この経路では空の状態を渡す
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let delivery = VideoObjectDelivery {
            video_decode_order: decode_order,
            video_delivery_order: delivery_order,
            sink,
            recorder,
            last_received_locations: &last_received_locations,
            termination_tx,
            track_video_config: None,
        };
        deliver_video_object(
            location.group_id,
            location.object_id,
            Some(&properties),
            &bytes(payload),
            decoder,
            &delivery,
        )
        .await
    }

    /// 映像配送の累計が増えたときだけログ用に更新すること
    ///
    /// 100 ms の tick で累計を前回のログと比べ、増えたときだけ info を出す。増えていない
    /// ときに同じ内容を出し続けるとログが埋もれ、原因の切り分けに使えなくなる。
    #[test]
    fn video_boundary_counter_is_logged_only_when_it_increases() {
        let mut previous = 0;
        log_video_boundary_counter(&mut previous, 0);
        assert_eq!(previous, 0, "増えていないときは前回の値を変えないこと");

        log_video_boundary_counter(&mut previous, 3);
        assert_eq!(previous, 3, "増えたときは前回の値を更新すること");

        // 同じ累計をもう一度渡しても、前回の値は変えない
        log_video_boundary_counter(&mut previous, 3);
        assert_eq!(previous, 3, "同じ累計では前回の値を変えないこと");
    }

    /// session 移行の映像の境界は再読み値を選ぶこと
    ///
    /// 再購読の開始時に Location Filter へ渡したスナップショットを使うと、移行中に
    /// 旧 session で受信した Object を新しい購読の再送分として送出し直す。
    #[test]
    fn session_migration_uses_the_reread_location_as_the_video_boundary() {
        let snapshot = loc(10, 1);
        let reread = loc(10, 7);
        assert_eq!(
            select_video_subscription_boundary(
                ResubscribeRoute::SessionMigration,
                VideoBoundaryCandidates {
                    snapshot: Some(snapshot),
                    reread: Some(reread),
                },
            ),
            Some(reread),
            "session 移行では切り替え直前に読み直した値を候補にすること"
        );
        assert_eq!(
            select_video_subscription_boundary(
                ResubscribeRoute::SessionMigration,
                VideoBoundaryCandidates {
                    snapshot: None,
                    reread: Some(reread),
                },
            ),
            Some(reread),
            "スナップショットが無くても再読み値を候補にすること"
        );
        assert_eq!(
            select_video_subscription_boundary(
                ResubscribeRoute::SessionMigration,
                VideoBoundaryCandidates {
                    snapshot: Some(snapshot),
                    reread: None,
                },
            ),
            None,
            "再読み値が無ければ候補が無いこと"
        );
    }

    /// request stream 単位の再発行の映像の境界はスナップショットを選ぶこと
    ///
    /// `record_last_location` は Object の送出前に記録するため、再発行の完了後に
    /// 読み直した値を境界にすると、記録済みだがまだ送出していない Object を境界以下
    /// として落とす競合がある。
    #[test]
    fn request_reissue_uses_the_snapshot_location_as_the_video_boundary() {
        let snapshot = loc(10, 1);
        let reread = loc(10, 7);
        assert_eq!(
            select_video_subscription_boundary(
                ResubscribeRoute::RequestReissue,
                VideoBoundaryCandidates {
                    snapshot: Some(snapshot),
                    reread: Some(reread),
                },
            ),
            Some(snapshot),
            "request 単位の再発行では再発行前のスナップショットを候補にすること"
        );
        assert_eq!(
            select_video_subscription_boundary(
                ResubscribeRoute::RequestReissue,
                VideoBoundaryCandidates {
                    snapshot: Some(snapshot),
                    reread: None,
                },
            ),
            Some(snapshot),
            "再読み値が無くてもスナップショットを候補にすること"
        );
        assert_eq!(
            select_video_subscription_boundary(
                ResubscribeRoute::RequestReissue,
                VideoBoundaryCandidates {
                    snapshot: None,
                    reread: Some(reread),
                },
            ),
            None,
            "スナップショットが無ければ候補が無いこと"
        );
    }

    /// 購読の境界以下の映像が `frame_tx` へ送出されないこと
    ///
    /// live の Subgroup stream と FETCH 応答 stream が共有する `deliver_video_object` を
    /// 実 VP8 エンコーダと実デコーダで通す。境界以下でも復号は行う (境界以降のフレームが
    /// 参照しうるため) が、表示経路へは送らない。
    #[tokio::test(flavor = "multi_thread")]
    async fn video_delivery_does_not_send_objects_before_the_subscription_boundary() {
        let (payload, _) = encode_vp8_frames();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
        let mut decoder =
            decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };

        let result = deliver_video_at(
            &delivery_order,
            &decode_order,
            Some(&mut decoder),
            None,
            &sink,
            &termination_tx,
            loc(10, 0),
            960,
            48_000,
            None,
            true,
            &payload,
        )
        .await;

        assert!(
            matches!(result, VideoDelivery::Delivered(0)),
            "境界以下の映像は送出しないこと"
        );
        assert!(
            frame_rx.try_recv().is_err(),
            "境界以下の映像は frame_tx へ送出しないこと"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
        assert_eq!(
            display_backlog.load(Ordering::Relaxed),
            0,
            "表示待ちへ積まないこと"
        );
        assert_eq!(
            decode_order.lock().await.decoding_group_id(),
            Some(10),
            "境界以下でも復号するため復号順の状態は進むこと"
        );
        assert_eq!(
            delivery_order
                .lock()
                .expect("映像の購読境界のロックが毒されていないこと")
                .before_boundary_objects(),
            1,
            "境界以下として落とした Object の累計に残すこと"
        );
    }

    /// 購読の境界以下の映像を復号していること
    ///
    /// 境界以下のキーフレームを復号しないと、境界より後の inter frame を復号できない。
    /// 境界判定を復号の前に移す誤りを検出するため、境界以下のキーフレームと、その直後の
    /// 境界より後の inter frame を実エンコーダと実デコーダで通す。
    #[tokio::test(flavor = "multi_thread")]
    async fn video_delivery_decodes_objects_before_the_subscription_boundary() {
        let (keyframe, inter_frame) = encode_vp8_frames();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
        let mut decoder =
            decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };

        // 境界以下のキーフレームは表示しないが復号する
        let below = deliver_video_at(
            &delivery_order,
            &decode_order,
            Some(&mut decoder),
            None,
            &sink,
            &termination_tx,
            loc(10, 0),
            960,
            48_000,
            None,
            true,
            &keyframe,
        )
        .await;
        assert!(
            matches!(below, VideoDelivery::Delivered(0)),
            "境界以下のキーフレームは送出しないこと"
        );
        assert!(
            frame_rx.try_recv().is_err(),
            "境界以下のキーフレームは frame_tx へ送出しないこと"
        );

        // 境界より後の inter frame は、境界以下のキーフレームを復号していなければ復号できない
        let above = deliver_video_at(
            &delivery_order,
            &decode_order,
            Some(&mut decoder),
            None,
            &sink,
            &termination_tx,
            loc(10, 1),
            1_920,
            48_000,
            None,
            false,
            &inter_frame,
        )
        .await;
        assert!(
            matches!(above, VideoDelivery::Delivered(1)),
            "境界以下のキーフレームを復号していれば inter frame を送出できること: {above:?}"
        );
        assert!(
            frame_rx.try_recv().is_ok(),
            "境界より後の inter frame が frame_tx へ送出されること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
    }

    /// 購読の境界より後の live の映像が従来どおり送出されること
    #[tokio::test(flavor = "multi_thread")]
    async fn video_delivery_sends_live_objects_after_the_subscription_boundary() {
        let (payload, _) = encode_vp8_frames();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
        let mut decoder =
            decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };

        // TIMESCALE 48000 の 1920 は 40 ms である
        let result = deliver_video_at(
            &delivery_order,
            &decode_order,
            Some(&mut decoder),
            None,
            &sink,
            &termination_tx,
            loc(10, 1),
            1_920,
            48_000,
            None,
            true,
            &payload,
        )
        .await;

        assert!(
            matches!(result, VideoDelivery::Delivered(1)),
            "境界より後の映像は 1 フレーム送出すること: {result:?}"
        );
        let frame = frame_rx
            .try_recv()
            .expect("境界より後の映像は frame_tx へ送出されること");
        assert_eq!(
            frame.timestamp_us,
            Some(40_000),
            "TIMESTAMP と TIMESCALE から求めた表示時刻を載せること"
        );
        assert_eq!(
            frame.timestamp_kind,
            TimestampKind::MediaTime,
            "TIMESCALE がある映像はメディア時刻であること"
        );
        assert_eq!(
            display_backlog.load(Ordering::Relaxed),
            1,
            "表示待ちを 1 つ増やすこと"
        );
    }

    /// 購読の境界が無い場合は映像を送出すること
    #[tokio::test(flavor = "multi_thread")]
    async fn video_delivery_sends_objects_when_there_is_no_boundary() {
        let (payload, _) = encode_vp8_frames();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order = delivery_order_with_boundary(None);
        let mut decoder =
            decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };

        let result = deliver_video_at(
            &delivery_order,
            &decode_order,
            Some(&mut decoder),
            None,
            &sink,
            &termination_tx,
            loc(10, 0),
            960,
            48_000,
            None,
            true,
            &payload,
        )
        .await;

        assert!(
            matches!(result, VideoDelivery::Delivered(1)),
            "境界が無ければ映像を送出すること: {result:?}"
        );
        assert!(
            frame_rx.try_recv().is_ok(),
            "境界が無ければ frame_tx へ送出すること"
        );
    }

    /// Track Property の Video Config を Object Property が無い場合の補完に使うこと
    ///
    /// Shaka Player は LOC の Video Config を Object Property と Track Property の
    /// 両方から読み、Object Property を優先する。Object に Video Config と Frame
    /// Marking が無くても、Track Property の Video Config があればキーフレームと
    /// 判定して復号できる。
    #[tokio::test(flavor = "multi_thread")]
    async fn track_video_config_is_used_when_the_object_has_no_video_config() {
        let (keyframe, _) = encode_vp8_frames();
        let mut properties = LocProperties::new();
        properties.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(0),
        });
        properties.push(LocProperty {
            prop_id: PROP_TIMESCALE,
            value: LocPropertyValue::VarInt(1_000_000),
        });
        let properties_bytes = properties
            .encode()
            .expect("テスト用の LOC Properties を encode できること");

        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order = delivery_order_with_boundary(None);
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let mut decoder =
            decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: None,
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: Some(b"track-video-config"),
        };
        let result = deliver_video_object(
            0,
            0,
            Some(&properties_bytes),
            &bytes(&keyframe),
            Some(&mut decoder),
            &delivery,
        )
        .await;
        assert!(
            matches!(result, VideoDelivery::Delivered(1)),
            "Track Property の Video Config でキーフレームを判定して送出すること: {result:?}"
        );
        assert!(
            frame_rx.try_recv().is_ok(),
            "Track Property の Video Config から復号したフレームを送出すること"
        );
    }

    /// 購読の境界以下の映像も録画の対象になること
    ///
    /// 録画は境界の判定より前に行う。replay が運ぶキーフレームを録画の基準にする現在の
    /// 挙動を、MP4 の先頭サンプルが replay の Object であることで固定する。再生しない
    /// 指定 (`--no-play`) と同じく、復号器が無くても録画は行う。
    #[tokio::test]
    async fn video_delivery_records_objects_before_the_subscription_boundary() {
        // shiguredo_mp4 のテストデータと同じ AV1 の Sequence Header OBU。MP4 の sample
        // entry を作るために必要である (VP8 は MP4 録画に対応していない)
        const AV1_CONFIG_OBUS: &[u8] = &[
            0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
        ];
        const REPLAY_PAYLOAD: &[u8] = b"replay";
        const LIVE_PAYLOAD: &[u8] = b"live";

        let path =
            std::env::temp_dir().join(format!("moq-sub-video-boundary-{}.mp4", std::process::id()));
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "av01.0.08M.08".to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: None,
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let (frame_tx, _frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order = delivery_order_with_boundary(Some(loc(10, 0)));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };

        // 境界以下の replay のキーフレームを録画する
        let replay_result = deliver_video_at(
            &delivery_order,
            &decode_order,
            None,
            Some(&recorder_sender),
            &sink,
            &termination_tx,
            loc(10, 0),
            960,
            48_000,
            Some(AV1_CONFIG_OBUS),
            true,
            REPLAY_PAYLOAD,
        )
        .await;
        assert!(
            matches!(replay_result, VideoDelivery::Delivered(0)),
            "再生しない指定では復号も送出もしないこと"
        );
        // 境界より後の live のキーフレームを録画する
        deliver_video_at(
            &delivery_order,
            &decode_order,
            None,
            Some(&recorder_sender),
            &sink,
            &termination_tx,
            loc(10, 1),
            1_920,
            48_000,
            Some(AV1_CONFIG_OBUS),
            true,
            LIVE_PAYLOAD,
        )
        .await;
        recorder.finish().expect("MP4 を finalize できること");

        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
        let samples = read_mp4_samples(&path);
        assert_eq!(
            samples.len(),
            2,
            "境界以下と境界より後の 2 サンプルを録画すること"
        );
        assert_eq!(
            samples[0].1,
            REPLAY_PAYLOAD.to_vec(),
            "先頭サンプルは replay のキーフレームであり、録画の基準になること"
        );
        assert_eq!(
            samples[1].1,
            LIVE_PAYLOAD.to_vec(),
            "境界より後の live の Object も録画すること"
        );
        // MP4 のトラックの timescale は 1,000,000 であり、TIMESTAMP の差 (20 ms) が
        // サンプル時刻の差になる。先頭サンプルはトラック内の 0 から始まる
        assert_eq!(
            samples[0].0, 0,
            "先頭サンプルはトラック内の 0 から始まること"
        );
        assert_eq!(
            samples[1].0 - samples[0].0,
            20_000,
            "replay と live の TIMESTAMP の差がサンプル時刻の差になること"
        );

        std::fs::remove_file(&path).ok();
    }
}

/// Group の切り替え gate の配線のテスト
///
/// stream task 間の結線 (`begin_stream` / `end_stream` の呼び出し) は
/// `crate::group_switch` の協調テストと、`decode_video_stream` の戻りで `end_stream` を
/// 呼ぶことのコード確認で担保する。ここでは、保留が解除されるまで配送せず、解除後に
/// キーフレーム → inter frame の順で `frame_tx` へ送出することを固定する。
mod group_switch_tests {
    use super::super::*;
    use super::loc;
    use super::video_delivery_boundary_tests::{deliver_video_at, encode_vp8_frames};

    /// 保留中は配送せず、解除後にキーフレームから順に配送すること
    ///
    /// 実エンコーダで作ったキーフレームと inter frame を、live と同じ `deliver_video_at`
    /// 経由で `frame_tx` へ流す。保留中は `frame_tx` に何も届かず、解除後にキーフレーム、
    /// inter frame の順で 1 枚ずつ届くことを確かめる。
    #[tokio::test(flavor = "multi_thread")]
    async fn held_video_object_is_delivered_in_order_after_release() {
        let (keyframe, inter_frame) = encode_vp8_frames();
        let gate = std::sync::Arc::new(SharedGroupSwitchGate::new());
        // stream task と同じく、購読の世代を固定したハンドルで操作する
        let handle = GroupSwitchHandle::new(std::sync::Arc::clone(&gate));
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };

        // 前の Group 10 の Object を配送して復号を始め、その stream を開いたままにする
        handle.begin_stream(10, 100);
        handle.wait_until_deliver(10).await;
        let mut decoder =
            decoder::build_video_decoder("vp8").expect("VP8 デコーダを生成できること");

        // 次の Group 11 の stream を開き、キーフレームを保留する。保留中は、この
        // キーフレームを読んだ stream task が復号せずに待つ
        handle.begin_stream(11, 110);
        let waiter = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.wait_until_deliver(11).await })
        };
        // 前の Group の stream が終端したら解除し、キーフレーム → inter frame の順に
        // live と同じ配送経路へ流す。保留中の待機は、時計を止めた
        // held_video_object_is_not_recorded_before_release で固定する
        handle.end_stream(10, 100);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("前の Group の stream が終端したら保留を解除すること")
            .expect("待機 task が panic しないこと");
        let key_result = deliver_video_at(
            &delivery_order,
            &decode_order,
            Some(&mut decoder),
            None,
            &sink,
            &termination_tx,
            loc(11, 0),
            960,
            48_000,
            None,
            true,
            &keyframe,
        )
        .await;
        assert!(
            matches!(key_result, VideoDelivery::Delivered(1)),
            "解除後にキーフレームを 1 枚送出すること"
        );
        let inter_result = deliver_video_at(
            &delivery_order,
            &decode_order,
            Some(&mut decoder),
            None,
            &sink,
            &termination_tx,
            loc(11, 1),
            1_000,
            48_000,
            None,
            false,
            &inter_frame,
        )
        .await;
        assert!(
            matches!(inter_result, VideoDelivery::Delivered(1)),
            "キーフレームの後に inter frame を 1 枚送出すること"
        );

        // 送出順を固定する。キーフレームを復号していなければ inter frame は復号できない
        let first = frame_rx.try_recv().expect("キーフレームが送出されること");
        let second = frame_rx.try_recv().expect("inter frame が送出されること");
        assert!(
            frame_rx.try_recv().is_err(),
            "送出するのは 2 枚だけであること"
        );
        assert!(
            first.timestamp_us < second.timestamp_us,
            "キーフレーム → inter frame の順に送出すること: first={:?} second={:?}",
            first.timestamp_us,
            second.timestamp_us
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反が無いためセッション終了は依頼されないこと"
        );
        assert_eq!(
            display_backlog.load(Ordering::Relaxed),
            2,
            "表示待ちへ 2 枚積むこと"
        );
    }

    /// 保留した Object の位置を、解除されるまで「最後に受信した位置」に記録しないこと
    ///
    /// 記録が解除より前だと、session 移行で保留を捨てたときに新しい購読の Location
    /// Filter がその位置から取り直せない。
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn held_video_object_is_not_recorded_before_release() {
        let gate = std::sync::Arc::new(SharedGroupSwitchGate::new());
        let handle = GroupSwitchHandle::new(std::sync::Arc::clone(&gate));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));

        // 前の Group 10 の Object を配送して復号を始め、その stream を開いたままにする
        handle.begin_stream(10, 100);
        handle.wait_until_deliver(10).await;
        handle.begin_stream(11, 110);

        let mut waiter = {
            let handle = handle.clone();
            let last_received_locations = std::sync::Arc::clone(&last_received_locations);
            tokio::spawn(async move {
                wait_until_video_deliverable(&handle, 11, 0, &last_received_locations).await
            })
        };
        let still_waiting =
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut waiter).await;
        assert!(still_waiting.is_err(), "保留中は記録しないこと");
        assert_eq!(
            last_received_locations
                .lock()
                .expect("last locations の lock が poison されていないこと")
                .video,
            None,
            "保留中の Object を「最後に受信した位置」に記録しないこと"
        );

        handle.end_stream(10, 100);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("前の Group の stream が終端したら保留を解除すること")
            .expect("待機 task が panic しないこと");
        assert_eq!(
            last_received_locations
                .lock()
                .expect("last locations の lock が poison されていないこと")
                .video,
            Some(Location {
                group_id: 11,
                object_id: 0,
            }),
            "解除後に「最後に受信した位置」を記録すること"
        );
    }
}

/// SUBSCRIBE_TRACKS 由来の PUBLISH の受理判定を固定する
mod subscribe_tracks_publish_tests {
    use super::*;
    use shiguredo_moqt::message::Publish;
    use shiguredo_moqt::message_parameter::PARAM_SUBSCRIBE_TRACKS_ID;
    use shiguredo_moqt::track_properties::TrackProperties;

    /// PUBLISH を組み立てる
    ///
    /// `subscribe_tracks_id` が `Some` のときだけ SUBSCRIBE_TRACKS_ID (0x36) を載せる。
    /// 値 `None` は「SUBSCRIBE_TRACKS に起因しない PUBLISH」を表す。
    fn publish(subscribe_tracks_id: Option<u64>) -> Publish {
        let mut parameters = MessageParameters::new();
        if let Some(value) = subscribe_tracks_id {
            parameters.push(MessageParameter {
                param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                value: MessageParameterValue::VarInt(value),
            });
        }
        Publish {
            request_id: 5,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テスト用の namespace を作れること"),
            track_name: b"video".to_vec(),
            track_alias: 3,
            parameters,
            track_properties: TrackProperties::new(),
        }
    }

    /// 送信した SUBSCRIBE_TRACKS の Request ID と一致する PUBLISH を受理すること
    #[test]
    fn matching_subscribe_tracks_id_is_accepted() {
        assert!(
            accepts_subscribe_tracks_publish(&publish(Some(9)), Some(9)),
            "SUBSCRIBE_TRACKS_ID が送信した Request ID と一致する PUBLISH は受理すること"
        );
    }

    /// Request ID が一致しない PUBLISH は受理しないこと
    #[test]
    fn different_subscribe_tracks_id_is_rejected() {
        assert!(
            !accepts_subscribe_tracks_publish(&publish(Some(10)), Some(9)),
            "SUBSCRIBE_TRACKS_ID が一致しない PUBLISH は拒否すること"
        );
    }

    /// SUBSCRIBE_TRACKS を送っていない状態では PUBLISH を受理しないこと
    #[test]
    fn publish_is_rejected_without_a_tracks_request() {
        assert!(
            !accepts_subscribe_tracks_publish(&publish(Some(9)), None),
            "SUBSCRIBE_TRACKS を送っていない状態では PUBLISH を拒否すること"
        );
    }

    /// SUBSCRIBE_TRACKS_ID を持たない PUBLISH は受理しないこと
    #[test]
    fn publish_without_subscribe_tracks_id_is_rejected() {
        assert!(
            !accepts_subscribe_tracks_publish(&publish(None), Some(9)),
            "SUBSCRIBE_TRACKS_ID を持たない PUBLISH は拒否すること"
        );
    }

    /// SUBSCRIBE 済みの Full Track Name を重複として判定すること
    #[test]
    fn subscribed_full_track_name_is_a_duplicate() {
        let target = publish(Some(9));
        let subscribed = vec![
            (
                TrackNamespace::new(vec![b"live".to_vec()])
                    .expect("テスト用の namespace を作れること"),
                b"video".to_vec(),
            ),
            (
                TrackNamespace::new(vec![b"live".to_vec()])
                    .expect("テスト用の namespace を作れること"),
                b"audio".to_vec(),
            ),
        ];
        assert!(
            is_already_subscribed_publish(&target, &subscribed),
            "namespace と track 名の両方が一致する PUBLISH は重複と判定すること"
        );
    }

    /// track 名だけが一致しても、namespace が違えば重複ではないこと
    #[test]
    fn different_namespace_is_not_a_duplicate() {
        let target = publish(Some(9));
        let subscribed = vec![(
            TrackNamespace::new(vec![b"other".to_vec()])
                .expect("テスト用の namespace を作れること"),
            b"video".to_vec(),
        )];
        assert!(
            !is_already_subscribed_publish(&target, &subscribed),
            "namespace が異なる PUBLISH は重複と判定しないこと"
        );
    }

    /// 購読一覧が空なら重複ではないこと
    #[test]
    fn empty_subscriptions_have_no_duplicate() {
        assert!(
            !is_already_subscribed_publish(&publish(Some(9)), &[]),
            "購読一覧が空のときは重複と判定しないこと"
        );
    }
}

/// 移行をまたぐ Audio Config の処理を session の世代で固定する
mod audio_config_generation_tests {
    use super::*;

    /// 同じ世代では 1 回だけ処理し、新しい世代では処理し直すこと
    ///
    /// `fetch_max` の戻り値で判定するため、低い世代の遅延配送が高い世代の記録を
    /// 巻き戻さないことも同時に固定する。
    #[test]
    fn claim_audio_config_generation_is_monotonic() {
        let validated = std::sync::atomic::AtomicU64::new(0);
        assert!(
            claim_audio_config_generation(&validated, 1),
            "最初の session の Audio Config は処理すること"
        );
        assert!(
            !claim_audio_config_generation(&validated, 1),
            "同じ session の Audio Config は 1 回だけ処理すること"
        );
        assert!(
            claim_audio_config_generation(&validated, 2),
            "移行後の session の Audio Config は処理し直すこと"
        );
        assert!(
            !claim_audio_config_generation(&validated, 1),
            "旧 session の Audio Config で検証済み世代を巻き戻さないこと"
        );
        assert!(
            !claim_audio_config_generation(&validated, 2),
            "移行後の session の Audio Config は 1 回だけ処理すること"
        );
    }

    /// 旧 session の Audio Config が移行後の session の記録を巻き戻さないこと
    ///
    /// 配送経路から `AudioDelivery::deliver` を通しても、旧世代の遅延 Object が
    /// 検証済み世代を進めないことを確認する。移行分岐から世代を進める配線は統合テストで
    /// 確認する。
    #[tokio::test]
    async fn old_session_audio_config_does_not_validate_the_new_generation() {
        let (audio_tx, _audio_rx) = test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up = std::sync::Mutex::new(AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let packet = encode_opus_silence(48_000, 1);
        let properties = audio_loc_properties(960, 48_000, Some(&opus_head(48_000, 1)));
        let properties_bytes = properties
            .encode()
            .expect("LOC プロパティを encode できること");

        // 世代 1 の session で Audio Config を処理する
        let delivery = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        assert!(
            delivery
                .deliver_bytes(
                    Some(loc(0, 0)),
                    Some(&properties_bytes),
                    &bytes(&packet),
                    None
                )
                .await,
            "Audio Config 付きの音声 Object は配送を継続すること"
        );
        assert_eq!(
            audio_config_validated_generation.load(Ordering::Acquire),
            1,
            "世代 1 の Audio Config を処理済みとして記録すること"
        );

        // 新しい session (世代 2) の Audio Config を処理し直す
        let migrated = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            2,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        assert!(
            migrated
                .deliver_bytes(
                    Some(loc(1, 0)),
                    Some(&properties_bytes),
                    &bytes(&packet),
                    None
                )
                .await,
            "移行後の Audio Config 付き Object も配送を継続すること"
        );
        assert_eq!(
            audio_config_validated_generation.load(Ordering::Acquire),
            2,
            "移行後の session の Audio Config を処理済みとして記録すること"
        );

        // 移行後に旧 session (世代 1) の遅延 Object が届いても記録は巻き戻らない
        let stale = test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        assert!(
            stale
                .deliver_bytes(
                    Some(loc(2, 0)),
                    Some(&properties_bytes),
                    &bytes(&packet),
                    None
                )
                .await,
            "旧 session の Audio Config 付き Object も配送を継続すること"
        );
        assert_eq!(
            audio_config_validated_generation.load(Ordering::Acquire),
            2,
            "旧 session の Audio Config で検証済み世代を巻き戻さないこと"
        );
    }
}

mod peer_harness_integration_tests;

mod locmaf_delivery_tests {
    use super::super::*;
    use super::*;
    use crate::locmaf::test_support::{
        SAMPLE_DURATION, TEST_CODEC, TIMESCALE, build_init_and_chunks,
        build_init_and_chunks_with_kind, build_init_and_multi_sample_chunks, build_track,
        full_object_payload, locmaf_payloads, opus_sample_entry, vp8_sample_entry,
    };
    use crate::locmaf::{LocmafGroupReceiver, LocmafUnsupportedTrack};
    use shiguredo_moqt::msf::selection::select_track;
    use shiguredo_moqt::msf::{MsfInitData, MsfInitDataKind, MsfPackaging};

    /// テスト用の映像 sample データ (キーフレーム)
    const KEYFRAME: &[u8] = b"keyframe";

    /// テスト用: MP4 を読み戻し、(timestamp, payload, sample entry 名) の列を返す
    fn read_mp4_samples(path: &std::path::Path) -> Vec<(u64, Vec<u8>, Option<String>)> {
        let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
        let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(shiguredo_mp4::demux::Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let mut samples = Vec::new();
        while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
            let start = sample.data_offset as usize;
            samples.push((
                sample.timestamp,
                bytes[start..start + sample.data_size].to_vec(),
                sample.sample_entry.map(|entry| match entry {
                    shiguredo_mp4::boxes::SampleEntry::Vp08(_) => "vp08".to_string(),
                    shiguredo_mp4::boxes::SampleEntry::Vp09(_) => "vp09".to_string(),
                    shiguredo_mp4::boxes::SampleEntry::Mp4a(_) => "mp4a".to_string(),
                    shiguredo_mp4::boxes::SampleEntry::Opus(_) => "Opus".to_string(),
                    other => format!("{other:?}"),
                }),
            ));
        }
        samples
    }

    /// テスト用の LOCMAF のカタログを作る
    fn locmaf_catalog(init: &[u8]) -> MsfCatalog {
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::Inline,
            data: Base64::encode_string(init),
        });
        catalog
    }

    /// テスト用の LOCMAF の映像 track を作る
    fn locmaf_video_track() -> MsfTrack {
        let mut track = MsfTrack::new("video".to_string(), MsfPackaging::Locmaf, true);
        track.codec = Some(TEST_CODEC.to_string());
        track.role = Some("video".to_string());
        track.width = Some(64);
        track.height = Some(48);
        track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
        track.init_ref = Some("init".to_string());
        track
    }

    /// loc / cmaf 以外の packaging では streamMapping を解釈しないこと
    ///
    /// draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata) は「未定義のキーを無視する」を
    /// MUST とする。moqlog の track に不正な streamMapping を載せても、
    /// `extract_video_info` は失敗せず group mapping として扱う。
    #[test]
    fn non_loc_packaging_ignores_stream_mapping() {
        // CMAF Header を持たない packaging (moqlog) は streamMapping だけを無視する
        let mut track = MsfTrack::new("video".to_string(), MsfPackaging::MoqLog, true);
        track.codec = Some(TEST_CODEC.to_string());
        track.role = Some("video".to_string());
        track.width = Some(64);
        track.height = Some(48);
        track.packaging_metadata = Some("streamMapping=bogus".to_string());
        let info = extract_video_info(
            &track,
            &test_namespace("moq-example"),
            &MsfCatalog::new(),
            &[],
        )
        .expect("loc 以外では streamMapping を解釈しないこと")
        .expect("必須のフィールドが揃っていれば購読対象に残ること");
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Group,
            "loc 以外の packaging は group mapping として扱うこと"
        );

        // locmaf は streamMapping を定義しないため、不正な値でも解釈しない
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let catalog = locmaf_catalog(&init);
        let mut locmaf = MsfTrack::new("video".to_string(), MsfPackaging::Locmaf, true);
        locmaf.codec = Some(TEST_CODEC.to_string());
        locmaf.role = Some("video".to_string());
        locmaf.width = Some(64);
        locmaf.height = Some(48);
        locmaf.packaging_metadata = Some(format!("version={LOCMAF_VERSION};streamMapping=bogus"));
        locmaf.init_ref = Some("init".to_string());
        let info = extract_video_info(&locmaf, &test_namespace("moq-example"), &catalog, &[])
            .expect("locmaf では streamMapping を解釈しないこと")
            .expect("initRef が inline なので購読対象に残ること");
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Group,
            "locmaf の track は group mapping として扱うこと"
        );
    }

    /// cmaf の track は streamMapping を解釈すること
    ///
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) / §3.7.3 (Packaging metadata):
    /// cmaf は group (既定) と object を定義する。object では 1 Object ごとに独立した
    /// Subgroup で届く。不正な値は `extract_video_info` がエラーにする。
    #[test]
    fn cmaf_video_info_reads_the_stream_mapping() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let catalog = locmaf_catalog(&init);
        let make_cmaf = |packaging_metadata: Option<&str>| {
            let mut cmaf = MsfTrack::new("video".to_string(), MsfPackaging::Cmaf, true);
            cmaf.codec = Some(TEST_CODEC.to_string());
            cmaf.role = Some("video".to_string());
            cmaf.width = Some(64);
            cmaf.height = Some(48);
            cmaf.packaging_metadata = packaging_metadata.map(str::to_string);
            cmaf.init_ref = Some("init".to_string());
            cmaf
        };

        let info = extract_video_info(
            &make_cmaf(None),
            &test_namespace("moq-example"),
            &catalog,
            &[],
        )
        .expect("streamMapping 省略の cmaf を受理すること")
        .expect("initRef が inline なので購読対象に残ること");
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Group,
            "streamMapping が無い cmaf は group と仮定すること"
        );

        let info = extract_video_info(
            &make_cmaf(Some("streamMapping=object")),
            &test_namespace("moq-example"),
            &catalog,
            &[],
        )
        .expect("streamMapping=object の cmaf を受理すること")
        .expect("initRef が inline なので購読対象に残ること");
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Object,
            "cmaf の streamMapping=object を object モードとして読むこと"
        );

        let error = extract_video_info(
            &make_cmaf(Some("streamMapping=bogus")),
            &test_namespace("moq-example"),
            &catalog,
            &[],
        )
        .err()
        .expect("cmaf の不正な streamMapping はエラーになること");
        assert!(
            error.to_string().contains("invalid streamMapping"),
            "streamMapping の解釈失敗として分かること: {error}"
        );
    }

    /// cmaf の音声 track は streamMapping=object を購読対象として受理すること
    ///
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) は subscriber に両方の mapping の
    /// 対応を要求する。object モードの音声 Object は Group 内の複数 Subgroup を
    /// Object ID 順に並べ替えて配送する。
    #[test]
    fn cmaf_audio_object_stream_mapping_is_accepted() {
        let (init, _) = build_init_and_chunks_with_kind(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[(true, KEYFRAME)],
        );
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::Inline,
            data: Base64::encode_string(&init),
        });
        let mut track = MsfTrack::new("audio".to_string(), MsfPackaging::Cmaf, true);
        track.codec = Some("opus".to_string());
        track.role = Some("audio".to_string());
        track.bitrate = Some(64_000);
        track.samplerate = Some(48_000);
        track.channel_config = Some("1".to_string());
        track.init_ref = Some("init".to_string());
        track.packaging_metadata = Some("streamMapping=object".to_string());
        let info = extract_audio_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .expect("cmaf の音声 object mapping を受理すること")
            .expect("initRef が inline なので購読対象に残ること");
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Object,
            "cmaf の音声 streamMapping=object を object モードとして読むこと"
        );
        assert!(
            info.init.is_some(),
            "CMAF Header を inline の initData から取り出すこと"
        );
    }

    /// LOCMAF の track の情報が inline の initDataList から組み立てられること
    ///
    /// draft-einarsson-moq-locmaf-02 §5 / §6: `locmaf` の track は initRef の inline entry から
    /// CMAF Header を得る。LOCMAF は streamMapping を定義しないため、catalog に値があっても
    /// 解釈せず group モードとして扱う。
    #[test]
    fn locmaf_video_info_reads_the_inline_init_segment() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let catalog = locmaf_catalog(&init);
        let mut track = locmaf_video_track();
        // LOCMAF は streamMapping を定義しない (LOCMAF-02 §5)。packaging が loc ではない
        // ため accessor は値を解釈せず None を返す (draft-ietf-moq-msf-02 §5.2.5)
        track.packaging_metadata = Some(format!("version={LOCMAF_VERSION};streamMapping=object"));
        assert_eq!(
            track
                .stream_mapping()
                .expect("カタログとしては受理されること"),
            None,
            "loc 以外の packaging では streamMapping を解釈しないこと"
        );
        let info = extract_video_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .expect("LOCMAF の情報を取り出せること")
            .expect("initRef が inline なので購読対象に残ること");
        assert_eq!(
            info.init
                .as_ref()
                .expect("再構成情報を持つこと")
                .track_defaults()
                .timescale,
            TIMESCALE,
            "packagingMetadata は version を保ったままであること"
        );
        let locmaf = info.init.as_ref().expect("再構成情報を持つこと");
        assert_eq!(
            locmaf.track_defaults().timescale,
            TIMESCALE,
            "CMAF Header の timescale を取り出すこと"
        );
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Group,
            "LOCMAF の track は streamMapping を解釈せず group モードにすること"
        );
    }

    /// inline 以外の initRef を指す LOCMAF の track は購読対象から外れること
    #[test]
    fn locmaf_video_info_excludes_a_non_inline_init_data_entry() {
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::TrackProperty,
            data: "0x01".to_string(),
        });
        let track = locmaf_video_track();
        let info = extract_video_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .expect("inline 以外はエラーにせず除外すること");
        assert!(
            info.is_none(),
            "CMAF Header を取得できない track は購読しないこと"
        );
    }

    /// initRef が initDataList に無い LOCMAF の track は購読対象から外れること
    #[test]
    fn locmaf_video_info_excludes_a_dangling_init_ref() {
        let catalog = MsfCatalog::new();
        let track = locmaf_video_track();
        let info = extract_video_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .expect("initDataList に無い initRef はエラーにせず除外すること");
        assert!(info.is_none());
    }

    /// CMAF Header の前提を満たさない LOCMAF の track は起動を失敗させること
    #[test]
    fn locmaf_video_info_fails_on_a_broken_cmaf_header() {
        // VP8 の sample entry を catalog の codec (vp09) と食い違わせる
        let mut catalog = MsfCatalog::new();
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::Inline,
            data: Base64::encode_string(&init),
        });
        let mut track = locmaf_video_track();
        track.codec = Some("vp09.00.10.08".to_string());
        let error = extract_video_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .err()
            .expect("codec と sample entry の不一致は起動を失敗させること");
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    /// 対応する version を持たない LOCMAF の track を購読しないこと
    ///
    /// 選別は `select_track` の述語が行い、警告は `receive_catalog` が 1 回だけ出す。
    #[test]
    fn locmaf_tracks_without_a_supported_version_are_not_selected() {
        let mut catalog = MsfCatalog::new();
        let mut unsupported = locmaf_video_track();
        unsupported.packaging_metadata = Some("version=0.3".to_string());
        let mut missing = locmaf_video_track();
        missing.name = "video-missing".to_string();
        missing.packaging_metadata = None;
        catalog.tracks.push(unsupported);
        catalog.tracks.push(missing);
        assert!(
            select_track(
                &catalog,
                TrackRole::Video,
                decoder::is_supported_video_codec
            )
            .is_none(),
            "未対応の version と version の無い track を購読候補にしないこと"
        );
    }

    /// LOCMAF の映像 sample を 1 sample ずつ復号し、実デコーダと実録画器で処理すること
    ///
    /// draft-einarsson-moq-locmaf-02 §16: 表示時刻は DTS を CMAF Header の timescale で
    /// マイクロ秒に換算し、キーフレームは demux した sample の値を使う。録画は sample ごとに
    /// 1 sample として書き、sample entry は CMAF Header のものをそのまま使う。
    #[tokio::test(flavor = "multi_thread")]
    async fn locmaf_video_samples_are_decoded_and_recorded() {
        let (keyframe, inter) = super::video_delivery_boundary_tests::encode_vp8_frames();
        let chunks = [(true, keyframe.as_slice()), (false, inter.as_slice())];
        let (track, _) = build_track(&chunks);
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let track = std::sync::Arc::new(track);

        let path =
            std::env::temp_dir().join(format!("moq-sub-locmaf-video-{}.mp4", std::process::id()));
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: TEST_CODEC.to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: Some(track.sample_entry().clone()),
                }),
                audio: None,
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: Some(&recorder_sender),
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let unsupported = LocmafUnsupportedTrack::new();
        let mut video_decoder =
            decoder::build_video_decoder(TEST_CODEC).expect("VP8 デコーダを生成できること");
        let mut receiver = LocmafGroupReceiver::new(std::sync::Arc::clone(&track));

        let first = deliver_locmaf_video_object(
            Location {
                group_id: 10,
                object_id: 0,
            },
            None,
            &bytes(&payloads[0]),
            LocmafVideoReceiver {
                receiver: &mut receiver,
                unsupported: &unsupported,
                decryption: None,
            },
            Some(&mut video_decoder),
            &delivery,
        )
        .await;
        assert_eq!(
            first,
            VideoDelivery::Delivered(1),
            "full chunk から 1 フレームを復号すること"
        );
        let second = deliver_locmaf_video_object(
            Location {
                group_id: 10,
                object_id: 1,
            },
            None,
            &bytes(&payloads[1]),
            LocmafVideoReceiver {
                receiver: &mut receiver,
                unsupported: &unsupported,
                decryption: None,
            },
            Some(&mut video_decoder),
            &delivery,
        )
        .await;
        assert_eq!(
            second,
            VideoDelivery::Delivered(1),
            "delta chunk から 1 フレームを復号すること"
        );
        let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
        assert_eq!(frames.len(), 2, "2 フレームを送出すること");
        assert_eq!(
            frames[0].timestamp_us,
            Some(0),
            "先頭 sample の DTS をマイクロ秒に換算すること"
        );
        assert_eq!(
            frames[1].timestamp_us,
            Some(i64::from(SAMPLE_DURATION) * 1_000_000 / i64::from(TIMESCALE)),
            "delta sample の DTS をマイクロ秒に換算すること"
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.timestamp_kind == TimestampKind::MediaTime),
            "LOCMAF の sample の時刻はメディア時刻であること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );

        recorder.finish().expect("MP4 を finalize できること");
        let samples = read_mp4_samples(&path);
        assert_eq!(samples.len(), 2, "2 sample を録画すること");
        assert_eq!(samples[0].1, keyframe, "キーフレームを録画すること");
        assert_eq!(samples[1].1, inter, "delta を録画すること");
        assert_eq!(
            samples[0].2.as_deref(),
            Some("vp08"),
            "CMAF Header の VP8 sample entry をそのまま使うこと"
        );
        assert_eq!(
            samples[1].0 - samples[0].0,
            i64::from(SAMPLE_DURATION) as u64 * 1_000_000 / u64::from(TIMESCALE),
            "DTS の差をマイクロ秒で書くこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 0 でない composition time offset を検出したら映像を放棄し、音声の待ちを解くこと
    ///
    /// draft-einarsson-moq-locmaf-02 §16 の B フレーム (composition time offset) は本実装の
    /// 対応範囲外である。映像 track を放棄したことを録画器へ伝え、映像のキーフレームを
    /// 待っていた音声を録画できるようにする。
    #[tokio::test(flavor = "multi_thread")]
    async fn unsupported_composition_offset_abandons_video_and_unblocks_audio() {
        let chunks = [(true, KEYFRAME)];
        let (track, _) = build_track(&chunks);
        let payload = full_object_payload(&track, KEYFRAME, 0, -1);
        let track = std::sync::Arc::new(track);

        let path =
            std::env::temp_dir().join(format!("moq-sub-locmaf-abandon-{}.mp4", std::process::id()));
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: TEST_CODEC.to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: Some(track.sample_entry().clone()),
                }),
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();
        // 映像のキーフレームを待つ音声は破棄される
        recorder_sender.audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: b"audio-before".to_vec().into(),
        });

        let (frame_tx, _frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: Some(&recorder_sender),
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let unsupported = LocmafUnsupportedTrack::new();
        let mut receiver = LocmafGroupReceiver::new(std::sync::Arc::clone(&track));

        let result = deliver_locmaf_video_object(
            Location {
                group_id: 10,
                object_id: 0,
            },
            None,
            &bytes(&payload),
            LocmafVideoReceiver {
                receiver: &mut receiver,
                unsupported: &unsupported,
                decryption: None,
            },
            None,
            &delivery,
        )
        .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(0),
            "composition time offset を持つ track は配送しないこと"
        );
        assert!(unsupported.is_marked(), "track を対応外にすること");
        assert!(
            termination_rx.try_recv().is_err(),
            "composition time offset はセッション終了の理由にしないこと"
        );

        // 映像の放棄が伝わり、音声の録画が始まる
        recorder_sender.audio(AudioSample {
            timestamp: Some(20_000),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: b"audio-after".to_vec().into(),
        });
        recorder.finish().expect("MP4 を finalize できること");
        let samples = read_mp4_samples(&path);
        assert_eq!(samples.len(), 1, "放棄後の音声だけを録画すること");
        assert_eq!(samples[0].1, b"audio-after");
        std::fs::remove_file(&path).ok();
    }

    /// Prior Object ID Gap を持つ Properties が無ければ 0 として扱うこと
    ///
    /// draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap): LOCMAF の publisher は
    /// Object Properties を載せないため (`has_properties: false`)、欠落の判定は 0 を
    /// 既定値として行う。Object ID の飛びそのものは `LocmafGroupReceiver` が検出する。
    #[test]
    fn missing_prior_object_id_gap_is_zero() {
        assert_eq!(
            prior_object_id_gap_of(None).expect("Properties が無ければ 0 を返すこと"),
            0,
            "Prior Object ID Gap の無い Object は 0 として扱うこと"
        );
    }

    /// LOCMAF の track の datagram は破棄すること
    ///
    /// draft-einarsson-moq-locmaf-02 §3 は LOCMAF の track に Datagram Delivery Mode を
    /// 使うことを禁じている (MUST NOT)。datagram で届いた Object はメディアとして扱わない。
    #[test]
    fn locmaf_datagrams_are_rejected() {
        let raw = super::object_datagram_wire(42, 1, 0, None, b"payload", None);
        let mut track_map = HashMap::new();
        insert_track_subscription(&mut track_map, 42, TrackKind::Audio);
        assert!(
            matches!(
                plan_datagram(&raw, &track_map, None, Some(MsfPackaging::Locmaf), false),
                DatagramAction::Locmaf { track_alias: 42 }
            ),
            "LOCMAF の音声 track の datagram を破棄すること"
        );
        // loc packaging の音声 track は従来どおり配送する
        assert!(
            matches!(
                plan_datagram(&raw, &track_map, None, None, false),
                DatagramAction::DeliverAudio { .. }
            ),
            "平文の loc packaging の購読挙動を変えないこと"
        );

        let raw = super::object_datagram_wire(7, 1, 0, None, b"payload", None);
        let mut track_map = HashMap::new();
        insert_track_subscription(&mut track_map, 7, TrackKind::Video);
        assert!(
            matches!(
                plan_datagram(&raw, &track_map, Some(MsfPackaging::Locmaf), None, false),
                DatagramAction::Locmaf { track_alias: 7 }
            ),
            "LOCMAF の映像 track の datagram を破棄すること"
        );
    }

    /// cmaf の音声 datagram は group mapping では cmaf の前段へ流し、object mapping では
    /// 無視し、映像は扱わないこと
    ///
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) は cmaf Object の datagram 配送を
    /// 定義していないが、本実装は互換のため音声を subgroup stream と同じ経路へ流す。
    /// 映像の datagram はこの example が配送経路を持たないため扱わない。
    #[test]
    fn cmaf_audio_datagrams_are_delivered_to_the_cmaf_parser() {
        let raw = super::object_datagram_wire(42, 1, 0, None, b"payload", None);
        let mut track_map = HashMap::new();
        insert_track_subscription(&mut track_map, 42, TrackKind::Audio);
        assert!(
            matches!(
                plan_datagram(&raw, &track_map, None, Some(MsfPackaging::Cmaf), false),
                DatagramAction::CmafAudio { .. }
            ),
            "cmaf の音声 datagram を cmaf の前段へ流すこと"
        );
        assert!(
            matches!(
                plan_datagram(&raw, &track_map, None, Some(MsfPackaging::Cmaf), true),
                DatagramAction::CmafAudioObjectMode { track_alias: 42 }
            ),
            "cmaf 音声の object mapping は datagram を Subgroup stream の並べ替えに混ぜずに無視すること"
        );

        let raw = super::object_datagram_wire(7, 1, 0, None, b"payload", None);
        let mut track_map = HashMap::new();
        insert_track_subscription(&mut track_map, 7, TrackKind::Video);
        assert!(
            matches!(
                plan_datagram(&raw, &track_map, Some(MsfPackaging::Cmaf), None, false),
                DatagramAction::Unsupported { track_alias: 7 }
            ),
            "cmaf の映像 datagram は扱わないこと"
        );
    }

    /// LOCMAF の音声 sample を 1 sample ずつ復号すること
    ///
    /// draft-einarsson-moq-locmaf-02 §16: 音声も mdat payload が sample の列であり、
    /// 1 sample ずつデコーダへ渡す。実 Opus エンコーダの出力と実デコーダを使う。
    #[tokio::test]
    async fn locmaf_audio_samples_are_decoded() {
        let opus_frame = super::encode_opus_silence(48_000, 1);
        let chunks = [(true, opus_frame.as_slice())];
        let (init, _) = build_init_and_chunks_with_kind(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &chunks,
        );
        let track = crate::locmaf::decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
            .expect("Opus の CMAF Header を解析できること");
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let track = std::sync::Arc::new(track);

        let (audio_tx, audio_rx) = super::test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up =
            std::sync::Mutex::new(shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = super::test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");
        let mut receiver = LocmafGroupReceiver::new(track);
        let samples = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("LOCMAF の音声 Object から sample を取り出せること: {other:?}"),
        };
        let location = Location {
            group_id: 1,
            object_id: 0,
        };
        let ok = delivery
            .deliver_locmaf_object(location, &samples, TIMESCALE, Some(&mut decoder), None)
            .await;
        assert!(ok, "音声の配送を継続すること");
        let frame = audio_rx
            .try_recv()
            .expect("1 オブジェクト分の音声フレームを送出すること");
        assert_eq!(frame.pts_us, 0, "DTS をマイクロ秒に換算すること");
        assert_eq!(
            frame.timestamp_kind,
            TimestampKind::MediaTime,
            "LOCMAF の音声の時刻はメディア時刻であること"
        );
        assert!(!frame.pcm.is_empty(), "実デコーダの出力を持つこと");
        // 壁時計の時刻を持たない LOCMAF の sample は、従来どおり遅れを観測しない
        let stats = catch_up
            .lock()
            .expect("audio catch up の lock が poison されていないこと")
            .snapshot();
        assert_eq!(
            stats.lag_ms,
            Some(0),
            "LOCMAF の sample は出力の遅れを 0 として観測すること"
        );
        assert_eq!(
            stats.input_lag_ms, None,
            "LOCMAF の sample は入力の遅れを観測しないこと"
        );
        assert_eq!(
            stats.decode_lag_ms,
            Some(0),
            "LOCMAF の sample は復号が足している遅れを 0 として観測すること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );
    }

    /// cmaf の track-property initData は購読まで初期化を保留すること
    ///
    /// draft-ietf-moq-cmsf-02 §3.1 (Initialization data): cmaf の `initRef` が
    /// `track-property` を指す場合、CMAF Header は SUBSCRIBE_OK の Track Property で届く。
    /// カタログの時点では CMAF Header が無いため、`extract_video_info` は初期化を保留し、
    /// 購読後に解決する。Track Property が欠落・不正なら平文として扱わず購読対象から外す。
    #[test]
    fn cmaf_track_property_video_init_is_resolved_after_subscription() {
        let (init, _) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, KEYFRAME)]],
        );
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::TrackProperty,
            data: "0x0D".to_string(),
        });
        let mut track = MsfTrack::new("video".to_string(), MsfPackaging::Cmaf, true);
        track.codec = Some(TEST_CODEC.to_string());
        track.role = Some("video".to_string());
        track.bitrate = Some(500_000);
        track.framerate = Some(30.0);
        track.init_ref = Some("init".to_string());
        let info = extract_video_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .expect("track-property の cmaf を受理すること")
            .expect("initRef が track-property でも購読候補に残ること");
        assert!(info.init.is_none(), "購読前は CMAF Header を持たないこと");
        assert!(
            info.deferred_init.is_some(),
            "購読後に Track Property から初期化すること"
        );
        assert_eq!(info.width, 0, "catalog に無い幅は解決後に埋めること");
        assert_eq!(info.height, 0, "catalog に無い高さは解決後に埋めること");

        let deferred = info
            .deferred_init
            .as_ref()
            .expect("deferred_init を持つこと");
        let resolved = resolve_deferred_cmaf_init(
            deferred,
            Some(&init),
            &catalog,
            TrackRole::Video,
            TEST_CODEC,
            &[],
        )
        .expect("Track Property の CMAF Header を解決できること");
        assert!(
            resolved.init.is_some(),
            "CMAF Header から track の情報を作ること"
        );
        assert!(
            !resolved.protection.protected,
            "保護されていない cmaf として扱うこと"
        );
        assert!(
            resolve_deferred_cmaf_init(
                deferred,
                None,
                &catalog,
                TrackRole::Video,
                TEST_CODEC,
                &[],
            )
            .is_none(),
            "Track Property が欠落した track は平文として扱わず購読対象から外すこと"
        );
        assert!(
            resolve_deferred_cmaf_init(
                deferred,
                Some(b"not a cmaf header"),
                &catalog,
                TrackRole::Video,
                TEST_CODEC,
                &[],
            )
            .is_none(),
            "Track Property が不正な track は平文として扱わず購読対象から外すこと"
        );
    }

    /// cmaf の音声でも track-property initData を購読後に解決すること
    #[test]
    fn cmaf_track_property_audio_init_is_resolved_after_subscription() {
        let (init, _) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[&[(true, b"opus")]],
        );
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::TrackProperty,
            data: "0x0F".to_string(),
        });
        let mut track = MsfTrack::new("audio".to_string(), MsfPackaging::Cmaf, true);
        track.codec = Some("opus".to_string());
        track.role = Some("audio".to_string());
        track.bitrate = Some(64_000);
        track.samplerate = Some(48_000);
        track.channel_config = Some("1".to_string());
        track.init_ref = Some("init".to_string());
        track.packaging_metadata = Some("streamMapping=object".to_string());
        let info = extract_audio_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .expect("音声の track-property の cmaf を受理すること")
            .expect("initRef が track-property でも購読候補に残ること");
        assert!(info.init.is_none(), "購読前は CMAF Header を持たないこと");
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Object,
            "音声の object mapping を保持すること"
        );
        let deferred = info
            .deferred_init
            .as_ref()
            .expect("deferred_init を持つこと");
        let resolved = resolve_deferred_cmaf_init(
            deferred,
            Some(&init),
            &catalog,
            TrackRole::Audio,
            "opus",
            &[],
        )
        .expect("音声の Track Property の CMAF Header を解決できること");
        assert!(
            resolved.init.is_some(),
            "音声の CMAF Header から track の情報を作ること"
        );
        assert!(
            resolve_deferred_cmaf_init(deferred, None, &catalog, TrackRole::Audio, "opus", &[],)
                .is_none(),
            "音声でも Track Property が欠落したら購読対象から外すこと"
        );
    }
}

mod cmaf_delivery_tests {
    use std::sync::Arc;

    use super::super::*;
    use super::*;
    use crate::locmaf::test_support::{
        SAMPLE_DURATION, TEST_CODEC, TIMESCALE, build_init_and_chunk_with_composition_offset,
        build_init_and_multi_sample_chunks, capture_prft_box_with, opus_sample_entry,
        vp8_sample_entry,
    };
    use crate::locmaf::{
        CmafObjectReceiver, CmafPrftState, LocmafUnsupportedTrack, decode_cmaf_init_segment,
    };
    use moq_codec::emsg::{EventMessage, EventMessagePresentationTime};
    use shiguredo_moqt::msf::selection::select_track;
    use shiguredo_moqt::msf::{MsfInitData, MsfInitDataKind, MsfPackaging};
    use tracing::instrument::WithSubscriber;

    /// テスト用の映像 sample データ (キーフレーム)
    const KEYFRAME: &[u8] = b"keyframe";

    /// テストで Event Message のログを受け取る writer
    struct CapturedLogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("テストのログバッファの lock が poison されていないこと")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// テストで Event Message のログを受け取る MakeWriter
    struct CapturedLogMakeWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogMakeWriter {
        type Writer = CapturedLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            CapturedLogWriter(Arc::clone(&self.0))
        }
    }

    /// future の実行中に出たログを集める
    ///
    /// テストは multi-thread runtime で動くため、thread-local の subscriber ではなく
    /// `WithSubscriber` で future の poll に subscriber を付ける。集めたログは配送経路が
    /// Event Message をどの順序で出したかの確認に使う。
    async fn capture_logs<F: std::future::Future>(future: F) -> (F::Output, String) {
        let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturedLogMakeWriter(Arc::clone(&buffer)))
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let output = future.with_subscriber(subscriber).await;
        let bytes = buffer
            .lock()
            .expect("テストのログバッファの lock が poison されていないこと")
            .clone();
        let text = String::from_utf8(bytes).expect("テストのログが UTF-8 であること");
        (output, text)
    }

    /// テスト用の Event Message Box (`emsg`) を組み立てる
    fn event_message_box(scheme_id_uri: &str, message_data: &[u8]) -> Vec<u8> {
        EventMessage {
            flags: 0,
            scheme_id_uri: scheme_id_uri.to_string(),
            value: "value".to_string(),
            timescale: TIMESCALE,
            presentation_time: EventMessagePresentationTime::Absolute(1_000),
            event_duration: 2_000,
            id: 7,
            message_data: message_data.to_vec(),
        }
        .encode_box()
        .expect("テスト用の emsg を組み立てられること")
    }

    /// テスト用: MP4 を読み戻し、(track 種別, timestamp, payload, sample entry 名) を返す
    ///
    /// 実録画器が書いたファイルを `Mp4FileDemuxer` で読み戻す。sample entry の名前は
    /// cmaf の init segment の sample entry がそのまま使われたことを確かめるために返す。
    fn read_mp4_samples_with_kind(
        path: &std::path::Path,
    ) -> Vec<(shiguredo_mp4::TrackKind, u64, Vec<u8>, Option<String>)> {
        let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
        let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(shiguredo_mp4::demux::Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let mut samples = Vec::new();
        while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
            let start = sample.data_offset as usize;
            samples.push((
                sample.track.kind,
                sample.timestamp,
                bytes[start..start + sample.data_size].to_vec(),
                sample.sample_entry.map(|entry| match entry {
                    shiguredo_mp4::boxes::SampleEntry::Vp08(_) => "vp08".to_string(),
                    shiguredo_mp4::boxes::SampleEntry::Opus(_) => "Opus".to_string(),
                    other => format!("{other:?}"),
                }),
            ));
        }
        samples
    }

    /// テスト用の cmaf の映像 track を持つ catalog を作る
    fn cmaf_video_catalog(init: &[u8]) -> MsfCatalog {
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::Inline,
            data: Base64::encode_string(init),
        });
        let mut track = MsfTrack::new("video".to_string(), MsfPackaging::Cmaf, true);
        track.codec = Some(TEST_CODEC.to_string());
        track.role = Some("video".to_string());
        track.width = Some(64);
        track.height = Some(48);
        track.init_ref = Some("init".to_string());
        catalog.tracks.push(track);
        catalog
    }

    /// CMAF Header の前提を満たさない cmaf の track は起動を失敗させること
    ///
    /// draft-ietf-moq-cmsf-02 §3.1 / §3.3: init segment の stsd の sample entry は catalog の
    /// codec と一致しなければならない。満たさない場合は英語のエラーで起動を失敗させる。
    #[test]
    fn cmaf_video_info_fails_on_a_broken_cmaf_header() {
        // VP8 の sample entry を catalog の codec (vp09) と食い違わせる
        let (init, _) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, KEYFRAME)]],
        );
        let mut catalog = cmaf_video_catalog(&init);
        catalog.tracks[0].codec = Some("vp09.00.10.08".to_string());
        let error = extract_video_info(
            &catalog.tracks[0],
            &test_namespace("moq-example"),
            &catalog,
            &[],
        )
        .err()
        .expect("codec と sample entry の不一致は起動を失敗させること");
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    /// initRef を持たない cmaf の track は起動を失敗させること
    ///
    /// draft-ietf-moq-cmsf-02 §3.1: cmaf の track は initRef を必須とする。
    #[test]
    fn cmaf_video_info_fails_without_an_init_ref() {
        let (init, _) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, KEYFRAME)]],
        );
        let mut catalog = cmaf_video_catalog(&init);
        catalog.tracks[0].init_ref = None;
        let error = extract_video_info(
            &catalog.tracks[0],
            &test_namespace("moq-example"),
            &catalog,
            &[],
        )
        .err()
        .expect("initRef の無い cmaf は起動を失敗させること");
        assert!(error.to_string().contains("initRef"), "{error}");
    }

    /// catalog に width / height が無い cmaf は init segment の解像度で補うこと
    ///
    /// MSF-02 §5.2.27 / §5.2.28 (Width / Height) は SHOULD であり、catalog は省略し得る。
    /// CMAF Header の visual sample entry が解像度を持つため、そこから補う。
    #[test]
    fn cmaf_video_info_fills_dimensions_from_the_init_segment() {
        let (init, _) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, KEYFRAME)]],
        );
        let mut catalog = cmaf_video_catalog(&init);
        catalog.tracks[0].width = None;
        catalog.tracks[0].height = None;
        let info = extract_video_info(
            &catalog.tracks[0],
            &test_namespace("moq-example"),
            &catalog,
            &[],
        )
        .expect("init segment の解像度で補えること")
        .expect("購読対象に残ること");
        assert_eq!((info.width, info.height), (64, 48));
    }

    /// cmaf の初期化に失敗しても、同じ catalog の次の映像 track を選ぶこと
    ///
    /// Shaka Player は 1 本の track の初期化失敗で他の track の再生を止めない。壊れた
    /// cmaf を飛ばして loc の track を選び、targetLatency も選んだ track の値を使う。
    #[test]
    fn broken_cmaf_falls_back_to_the_next_video_track() {
        let (init, _) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, KEYFRAME)]],
        );
        let mut catalog = cmaf_video_catalog(&init);
        // sample entry (VP8) と catalog の codec (VP9) を食い違わせ、cmaf の初期化を失敗させる
        catalog.tracks[0].codec = Some("vp09.00.10.08".to_string());
        let mut fallback = MsfTrack::new("video-loc".to_string(), MsfPackaging::Loc, true);
        fallback.codec = Some("vp09.00.10.08".to_string());
        fallback.role = Some("video".to_string());
        fallback.width = Some(64);
        fallback.height = Some(48);
        fallback.render_group = Some(2);
        fallback.target_latency = Some(150);
        catalog.tracks.push(fallback);

        let (info, latency) = select_video_info(&catalog, &test_namespace("moq-example"), &[]);
        let info = info.expect("壊れた cmaf を飛ばして loc を選ぶこと");
        assert_eq!(info.track_name, "video-loc");
        let latency = latency.expect("選んだ track の targetLatency の材料を返すこと");
        assert_eq!(latency.render_group, Some(2));
        assert_eq!(latency.target_latency, Some(150));
    }

    /// cmaf の `encryptionScheme` は平文の根拠にしないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.1 (Relationship to MSF encryption fields): cmaf の track は
    /// `encryptionScheme` と `contentProtectionRefIDs` の両方が無いときだけ平文である。
    /// `encryptionScheme` は object-level 暗号化を示すが、本実装はその解除に対応していない
    /// ため、平文として再生・録画してはならない。
    #[test]
    fn cmaf_track_with_encryption_scheme_is_not_treated_as_unprotected() {
        let (init, _) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, KEYFRAME)]],
        );
        let mut catalog = cmaf_video_catalog(&init);
        catalog.tracks[0].encryption_scheme = Some("moq-secure-objects".to_string());
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を decode できること");
        let error = classify_cmaf_protection(&catalog.tracks[0], &catalog, &track)
            .expect_err("encryptionScheme を持つ cmaf を平文として扱わないこと");
        assert!(
            error.contains("object-level"),
            "object-level 暗号化に対応していない理由を示すこと: {error}"
        );
    }

    /// テスト用の映像の配送状態を組み立てる
    fn video_test_delivery<'a>(
        sink: &'a FrameSink<'a>,
        termination_tx: &'a tokio::sync::mpsc::Sender<SessionError>,
        decode_order: &'a std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
        delivery_order: &'a std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
        last_received_locations: &'a std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
        recorder: Option<&'a RecorderSender>,
    ) -> VideoObjectDelivery<'a> {
        VideoObjectDelivery {
            video_decode_order: decode_order,
            video_delivery_order: delivery_order,
            sink,
            recorder,
            last_received_locations,
            termination_tx,
            track_video_config: None,
        }
    }

    /// cmaf の track を catalog から選び、init segment の sample entry で復号・録画すること
    ///
    /// draft-ietf-moq-cmsf-02 §3: cmaf の track は initRef の inline entry から CMAF Header を
    /// 得る。1 Object に複数の sample が載るため、sample ごとに復号し、録画器には sample
    /// entry を init segment から渡す。実エンコーダの出力、実デコーダ、実録画器を使う。
    /// Event Message Box を付けた Object では、配送が確定した後に info ログを出す。
    #[tokio::test(flavor = "multi_thread")]
    async fn cmaf_video_track_is_selected_decoded_and_recorded() {
        let (keyframe, inter) = super::video_delivery_boundary_tests::encode_vp8_frames();
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, keyframe.as_slice()), (false, inter.as_slice())]],
        );
        let catalog = cmaf_video_catalog(&init);

        // catalog から cmaf の track を選び、CMAF Header を取り出す
        let selected = select_track(
            &catalog,
            TrackRole::Video,
            decoder::is_supported_video_codec,
        )
        .expect("cmaf の映像 track を選ぶこと");
        let info = extract_video_info(selected, &test_namespace("moq-example"), &catalog, &[])
            .expect("cmaf の映像情報を取り出せること")
            .expect("initRef が inline なので購読対象に残ること");
        assert!(
            matches!(info.packaging, MsfPackaging::Cmaf),
            "cmaf packaging として解決すること"
        );
        assert_eq!(
            info.stream_mapping,
            StreamMapping::Group,
            "cmaf の streamMapping 省略時は Group と仮定すること"
        );
        let track = Arc::clone(
            info.init
                .as_ref()
                .expect("CMAF Header から track の情報を作ること"),
        );
        assert!(
            matches!(
                track.sample_entry(),
                shiguredo_mp4::boxes::SampleEntry::Vp08(_)
            ),
            "init segment の stsd から sample entry を取り出すこと"
        );

        let path = super::protected_locmaf_tests::output_path("cmaf-video");
        std::fs::remove_file(&path).ok();
        let config = super::protected_locmaf_tests::test_config_with_mp4(&path);
        let (recorder, recorder_sender) =
            start_media_recorder(&config, true, &Some(info), &None, None, None)
                .expect("録画を開始できること");
        let recorder = recorder.expect("録画器があること");
        let recorder_sender = recorder_sender.expect("送り口があること");

        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let delivery = video_test_delivery(
            &sink,
            &termination_tx,
            &decode_order,
            &delivery_order,
            &last_received_locations,
            Some(&recorder_sender),
        );
        let unsupported = LocmafUnsupportedTrack::new();
        let prft = CmafPrftState::new();
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let mut video_decoder =
            decoder::build_video_decoder(TEST_CODEC).expect("VP8 デコーダを生成できること");
        let mut payload = event_message_box("urn:example:video-group", b"secret-video-data");
        payload.extend_from_slice(&chunks[0]);
        let (result, logs) = capture_logs(deliver_cmaf_video_object(
            Location {
                group_id: 1,
                object_id: 0,
            },
            None,
            &bytes(&payload),
            CmafVideoReceiver {
                receiver: &mut receiver,
                unsupported: &unsupported,
                prft: &prft,
                decryption: None,
            },
            Some(&mut video_decoder),
            &delivery,
        ))
        .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(2),
            "1 Object の 2 sample から 2 フレームを復号すること"
        );
        assert!(
            logs.contains("track=video")
                && logs.contains("group_id=1")
                && logs.contains("object_id=0")
                && logs.contains("scheme_id_uri=\"urn:example:video-group\"")
                && logs.contains("message_data_len=17"),
            "配送した映像 Object の Event Message をログに出すこと: {logs}"
        );
        assert!(
            !logs.contains("secret-video-data"),
            "Event Message の message_data の内容をログに出さないこと"
        );

        let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
        assert_eq!(frames.len(), 2, "2 フレームを送出すること");
        assert_eq!(
            frames[0].timestamp_us,
            Some(0),
            "先頭 sample の DTS をマイクロ秒に換算すること"
        );
        assert_eq!(
            frames[1].timestamp_us,
            Some(i64::from(SAMPLE_DURATION) * 1_000_000 / i64::from(TIMESCALE)),
            "2 つ目の sample の DTS をマイクロ秒に換算すること"
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.timestamp_kind == TimestampKind::MediaTime),
            "cmaf の sample の時刻はメディア時刻であること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );

        recorder.finish().expect("MP4 を finalize できること");
        let samples = read_mp4_samples_with_kind(&path);
        assert_eq!(samples.len(), 2, "2 sample を録画すること");
        assert_eq!(
            samples[0].0,
            shiguredo_mp4::TrackKind::Video,
            "映像 track として録画すること"
        );
        assert_eq!(samples[0].2, keyframe, "キーフレームを録画すること");
        assert_eq!(samples[1].2, inter, "inter frame を録画すること");
        assert_eq!(
            samples[0].3.as_deref(),
            Some("vp08"),
            "init segment の sample entry をそのまま使うこと"
        );
        assert_eq!(
            samples[1].1 - samples[0].1,
            i64::from(SAMPLE_DURATION) as u64 * 1_000_000 / u64::from(TIMESCALE),
            "sample ごとの DTS の差をマイクロ秒で書くこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 購読境界以下の cmaf 映像では Event Message をログに出さないこと
    ///
    /// 購読境界以下の Object は復号するが表示経路へは送らない。Event Message のログも
    /// 配送対象として確定した Object だけで出し、境界以下では出さない。
    #[tokio::test(flavor = "multi_thread")]
    async fn cmaf_video_events_are_not_logged_before_the_subscription_boundary() {
        let (keyframe, _) = super::video_delivery_boundary_tests::encode_vp8_frames();
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, keyframe.as_slice())]],
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を decode できること"),
        );
        let (frame_tx, _frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let decode_order = Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let location = Location {
            group_id: 1,
            object_id: 0,
        };
        let delivery_order = Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(Some(
            location,
        ))));
        let last_received_locations = Arc::new(std::sync::Mutex::new(LastReceivedLocations {
            catalog: None,
            video: None,
            audio: None,
            sap_timeline: None,
        }));
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: None,
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let unsupported = LocmafUnsupportedTrack::new();
        let prft = CmafPrftState::new();
        let mut receiver = CmafObjectReceiver::new(track);
        let mut decoder =
            decoder::build_video_decoder(TEST_CODEC).expect("VP8 デコーダを生成できること");
        let mut payload = event_message_box("urn:example:boundary-event", b"secret-boundary-data");
        payload.extend_from_slice(&chunks[0]);
        let (result, logs) = capture_logs(deliver_cmaf_video_object(
            location,
            None,
            &bytes(&payload),
            CmafVideoReceiver {
                receiver: &mut receiver,
                unsupported: &unsupported,
                prft: &prft,
                decryption: None,
            },
            Some(&mut decoder),
            &delivery,
        ))
        .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(0),
            "購読境界以下の映像は送出しないこと"
        );
        assert!(
            !logs.contains("urn:example:boundary-event"),
            "購読境界以下の Event Message をログに出さないこと"
        );
    }

    /// cmaf の音声 Object を sample 単位で復号・録画すること
    ///
    /// 音声も Object 単位で 1 回 admit し、sample ごとに復号・送出・録画する。sample entry は
    /// init segment の Opus entry をそのまま使う。Event Message Box を付けた Object では、
    /// 配送を確定した後に 1 イベント 1 回の info ログを出し、重複した Object では出さない。
    #[tokio::test(flavor = "multi_thread")]
    async fn cmaf_audio_object_is_decoded_and_recorded() {
        let opus_frame = super::encode_opus_silence(48_000, 1);
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[&[(true, opus_frame.as_slice()), (true, opus_frame.as_slice())]],
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
                .expect("Opus の CMAF Header を解析できること"),
        );

        let path = super::protected_locmaf_tests::output_path("cmaf-audio");
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: Some(track.sample_entry().clone()),
                }),
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let (audio_tx, audio_rx) = super::test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, _termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up =
            std::sync::Mutex::new(shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = super::test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            Some(&recorder_sender),
        );
        let unsupported = LocmafUnsupportedTrack::new();
        let prft = CmafPrftState::new();
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");
        let location = Location {
            group_id: 1,
            object_id: 0,
        };
        let mut payload = event_message_box("urn:example:audio-event", b"secret-audio-data");
        payload.extend_from_slice(&chunks[0]);
        let (ok, logs) = capture_logs(deliver_cmaf_audio_object(
            location,
            &bytes(&payload),
            CmafAudioReceiver {
                receiver: &mut receiver,
                unsupported: Some(&unsupported),
                prft: &prft,
                decryption: None,
            },
            &delivery,
            Some(&mut decoder),
        ))
        .await;
        assert!(ok, "音声の配送を継続すること");
        assert!(
            logs.contains("track=audio")
                && logs.contains("group_id=1")
                && logs.contains("object_id=0")
                && logs.contains("scheme_id_uri=\"urn:example:audio-event\"")
                && logs.contains("value=\"value\"")
                && logs.contains("timescale=90000")
                && logs.contains("presentation_time_kind=absolute")
                && logs.contains("presentation_time=1000")
                && logs.contains("id=7")
                && logs.contains("message_data_len=17"),
            "配送した音声 Object の Event Message をログに出すこと: {logs}"
        );
        assert!(
            !logs.contains("secret-audio-data"),
            "Event Message の message_data の内容をログに出さないこと"
        );
        // 同じ位置の Object を重複として配送しても、イベントを二度ログへ出さない
        let mut duplicate_receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let (duplicate_ok, duplicate_logs) = capture_logs(deliver_cmaf_audio_object(
            location,
            &bytes(&payload),
            CmafAudioReceiver {
                receiver: &mut duplicate_receiver,
                unsupported: Some(&unsupported),
                prft: &prft,
                decryption: None,
            },
            &delivery,
            Some(&mut decoder),
        ))
        .await;
        assert!(duplicate_ok, "重複した音声 Object でも配送を継続すること");
        assert!(
            !duplicate_logs.contains("urn:example:audio-event"),
            "重複した音声 Object の Event Message をログへ出さないこと"
        );
        assert!(
            !unsupported.is_marked(),
            "composition time offset が 0 なので対応外にしないこと"
        );

        let first = audio_rx
            .try_recv()
            .expect("1 つ目の sample の音声フレームを送出すること");
        let second = audio_rx
            .try_recv()
            .expect("2 つ目の sample の音声フレームを送出すること");
        assert_eq!(first.pts_us, 0, "先頭 sample の DTS を使うこと");
        assert_eq!(
            second.pts_us,
            i64::from(SAMPLE_DURATION) * 1_000_000 / i64::from(TIMESCALE),
            "2 つ目の sample の DTS を使うこと"
        );
        assert_eq!(
            first.timestamp_kind,
            TimestampKind::MediaTime,
            "cmaf の音声の時刻はメディア時刻であること"
        );
        assert!(!first.pcm.is_empty(), "実デコーダの出力を持つこと");

        recorder.finish().expect("MP4 を finalize できること");
        let samples = read_mp4_samples_with_kind(&path);
        assert_eq!(samples.len(), 2, "2 sample を録画すること");
        assert_eq!(
            samples[0].0,
            shiguredo_mp4::TrackKind::Audio,
            "音声 track として録画すること"
        );
        assert_eq!(
            samples[0].2, opus_frame,
            "demux した sample のデータを録画すること"
        );
        assert_eq!(
            samples[0].3.as_deref(),
            Some("Opus"),
            "init segment の Opus sample entry をそのまま使うこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// prft 付きの cmaf の音声が壁時計の時刻で配送され、入力の遅れが観測されること
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5: prft は media time と UTC の対応を伝える。
    /// moq-sub は対応を保持し、sample の時刻を壁時計へ換算して
    /// `TimestampKind::WallClock` にする。受信の入口の入力の遅れを catch-up の観測へ
    /// 渡し、復号が足している遅れで復号器を作り直す判定に使えるようにする。
    #[tokio::test(flavor = "multi_thread")]
    async fn cmaf_audio_object_with_prft_is_delivered_as_wall_clock() {
        let opus_frame = super::encode_opus_silence(48_000, 1);
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[&[(true, opus_frame.as_slice())]],
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
                .expect("Opus の CMAF Header を解析できること"),
        );
        // prft の media_time は track の timescale 単位である。この track の先頭 sample の
        // DTS は 0 であり、media_time を 0 にすると壁時計の時刻は ntp_timestamp になる
        let ntp_us = crate::wall_clock_us() - 100_000;
        let mut payload = capture_prft_box_with(1, ntp_us, 0);
        payload.extend_from_slice(&chunks[0]);

        let (audio_tx, audio_rx) = super::test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up =
            std::sync::Mutex::new(shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = super::test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let unsupported = LocmafUnsupportedTrack::new();
        let prft = CmafPrftState::new();
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");
        let location = Location {
            group_id: 1,
            object_id: 0,
        };
        let ok = deliver_cmaf_audio_object(
            location,
            &bytes(&payload),
            CmafAudioReceiver {
                receiver: &mut receiver,
                unsupported: Some(&unsupported),
                prft: &prft,
                decryption: None,
            },
            &delivery,
            Some(&mut decoder),
        )
        .await;
        assert!(ok, "音声の配送を継続すること");
        assert!(
            !unsupported.is_marked(),
            "composition time offset が 0 なので対応外にしないこと"
        );

        let first = audio_rx.try_recv().expect("音声フレームを送出すること");
        assert_eq!(
            first.pts_us, ntp_us,
            "prft の対応で換算した壁時計の時刻を PTS にすること"
        );
        assert_eq!(
            first.timestamp_kind,
            TimestampKind::WallClock,
            "prft 付きの cmaf の音声は壁時計の時刻であること"
        );
        assert!(!first.pcm.is_empty(), "実デコーダの出力を持つこと");

        let stats = catch_up
            .lock()
            .expect("audio catch up の lock が poison されていないこと")
            .snapshot();
        let lag_ms = stats.lag_ms.expect("出力の遅れを観測すること");
        let input_lag_ms = stats
            .input_lag_ms
            .expect("prft 付きの音では入力の遅れを測ること");
        let decode_lag_ms = stats
            .decode_lag_ms
            .expect("「復号が足している遅れ」を残すこと");
        assert_eq!(
            decode_lag_ms,
            (lag_ms - input_lag_ms).max(0),
            "出力の遅れから入力の遅れを引いた値が「復号が足している遅れ」であること"
        );
        assert!(
            (90..=1_000).contains(&input_lag_ms),
            "prft の時刻より後に届いた音なので入力の遅れは 100ms 前後になること: {input_lag_ms}"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );
    }

    /// prft 付きの cmaf の映像が壁時計の時刻で配送されること
    ///
    /// 映像も音声と同じく prft の対応で sample の時刻を壁時計へ換算し、
    /// `TimestampKind::WallClock` にする。1 Object に複数の sample がある場合は sample ごとに
    /// 換算する。
    #[tokio::test(flavor = "multi_thread")]
    async fn cmaf_video_object_with_prft_is_delivered_as_wall_clock() {
        let (keyframe, inter) = super::video_delivery_boundary_tests::encode_vp8_frames();
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, keyframe.as_slice()), (false, inter.as_slice())]],
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("VP8 の CMAF Header を解析できること"),
        );
        // 先頭 sample の DTS は 0 であるため、media_time を 0 にすると先頭 sample の
        // 壁時計の時刻は ntp_timestamp になる
        let ntp_us = crate::wall_clock_us() - 100_000;
        let mut payload = capture_prft_box_with(1, ntp_us, 0);
        payload.extend_from_slice(&chunks[0]);

        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let delivery = video_test_delivery(
            &sink,
            &termination_tx,
            &decode_order,
            &delivery_order,
            &last_received_locations,
            None,
        );
        let unsupported = LocmafUnsupportedTrack::new();
        let prft = CmafPrftState::new();
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let mut video_decoder =
            decoder::build_video_decoder(TEST_CODEC).expect("VP8 デコーダを生成できること");
        let result = deliver_cmaf_video_object(
            Location {
                group_id: 1,
                object_id: 0,
            },
            None,
            &bytes(&payload),
            CmafVideoReceiver {
                receiver: &mut receiver,
                unsupported: &unsupported,
                prft: &prft,
                decryption: None,
            },
            Some(&mut video_decoder),
            &delivery,
        )
        .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(2),
            "1 Object の 2 sample から 2 フレームを復号すること"
        );
        let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
        assert_eq!(frames.len(), 2, "2 フレームを送出すること");
        assert_eq!(
            frames[0].timestamp_us,
            Some(ntp_us),
            "prft の対応で換算した壁時計の時刻を載せること"
        );
        assert_eq!(
            frames[1].timestamp_us,
            Some(ntp_us + i64::from(SAMPLE_DURATION) * 1_000_000 / i64::from(TIMESCALE)),
            "2 つ目の sample も prft の対応で換算すること"
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.timestamp_kind == TimestampKind::WallClock),
            "prft 付きの cmaf の映像は壁時計の時刻であること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );
    }

    /// 映像が対応外になっても音声を録画し、セッションを閉じないこと
    ///
    /// B フレーム (0 でない composition time offset) は CMSF の違反ではないため、
    /// PROTOCOL_VIOLATION で session を閉じず、その track の Object だけを破棄する。
    /// 録画器には映像の放棄を伝え、キーフレームを待っていた音声を録画する。
    #[tokio::test(flavor = "multi_thread")]
    async fn unsupported_composition_offset_abandons_video_and_keeps_recording_audio() {
        let (video_init, video_chunk) = build_init_and_chunk_with_composition_offset(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            true,
            b"keyframe",
            Some(-3_000),
        );
        let video_track = Arc::new(
            decode_cmaf_init_segment(&video_init, TrackRole::Video, TEST_CODEC)
                .expect("cmaf の映像の CMAF Header を解析できること"),
        );
        let opus_frame = super::encode_opus_silence(48_000, 1);
        let (audio_init, audio_chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[&[(true, opus_frame.as_slice())]],
        );
        let audio_track = Arc::new(
            decode_cmaf_init_segment(&audio_init, TrackRole::Audio, "opus")
                .expect("cmaf の音声の CMAF Header を解析できること"),
        );

        let path = super::protected_locmaf_tests::output_path("cmaf-abandon");
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: TEST_CODEC.to_string(),
                    fps: 30.0,
                    width: 64,
                    height: 48,
                    sample_entry: Some(video_track.sample_entry().clone()),
                }),
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: Some(audio_track.sample_entry().clone()),
                }),
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();
        // 映像のキーフレームを待つ音声は、対応外の通知まで破棄される
        recorder_sender.audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: b"audio-before".to_vec().into(),
        });

        let (frame_tx, _frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let delivery = video_test_delivery(
            &sink,
            &termination_tx,
            &decode_order,
            &delivery_order,
            &last_received_locations,
            Some(&recorder_sender),
        );
        let video_unsupported = LocmafUnsupportedTrack::new();
        let video_prft = CmafPrftState::new();
        let mut video_receiver = CmafObjectReceiver::new(Arc::clone(&video_track));
        let result = deliver_cmaf_video_object(
            Location {
                group_id: 1,
                object_id: 0,
            },
            None,
            &bytes(&video_chunk),
            CmafVideoReceiver {
                receiver: &mut video_receiver,
                unsupported: &video_unsupported,
                prft: &video_prft,
                decryption: None,
            },
            None,
            &delivery,
        )
        .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(0),
            "対応外の Object は配送しないこと"
        );
        assert!(
            video_unsupported.is_marked(),
            "0 でない composition time offset で track を対応外にすること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "B フレームでセッション終了を依頼しないこと"
        );

        // 映像の放棄でキーフレーム待ちが解け、音声が録画される
        let (audio_tx, _audio_rx) = super::test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let catch_up =
            std::sync::Mutex::new(shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new());
        let audio_delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let audio_delivery = super::test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &audio_delivery_order,
            Some(&recorder_sender),
        );
        let audio_unsupported = LocmafUnsupportedTrack::new();
        let audio_prft = CmafPrftState::new();
        let mut audio_receiver = CmafObjectReceiver::new(Arc::clone(&audio_track));
        let mut decoder =
            AudioDecoder::build("opus", 48_000, 1).expect("Opus デコーダを生成できること");
        let ok = deliver_cmaf_audio_object(
            Location {
                group_id: 1,
                object_id: 0,
            },
            &bytes(&audio_chunks[0]),
            CmafAudioReceiver {
                receiver: &mut audio_receiver,
                unsupported: Some(&audio_unsupported),
                prft: &audio_prft,
                decryption: None,
            },
            &audio_delivery,
            Some(&mut decoder),
        )
        .await;
        assert!(ok, "音声の配送を継続すること");

        recorder.finish().expect("MP4 を finalize できること");
        let samples = read_mp4_samples_with_kind(&path);
        assert_eq!(samples.len(), 1, "音声だけを録画すること");
        assert_eq!(
            samples[0].0,
            shiguredo_mp4::TrackKind::Audio,
            "映像の track は録画されないこと"
        );
        assert_eq!(
            samples[0].2, opus_frame,
            "demux した音声 sample のデータを録画すること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// object モードの cmaf 映像を並べ替え、1 つの復号器で復号すること
    ///
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): object モードでは 1 Group の各 Object が
    /// Object ID と等しい Subgroup ID の独立した Subgroup で届く。到着順が入れ替わっても
    /// Object ID 順に並べ替え、cmaf の Object を demux して sample 単位で同じ復号器へ流す。
    /// 保留中の Object の Event Message は配送前にログへ出さず、配送時は Object ID 順に出す。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cmaf_object_mode_reorders_objects_and_shares_one_decoder() {
        let (keyframe, inter) = super::video_delivery_boundary_tests::encode_vp8_frames();
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, keyframe.as_slice())], &[(false, inter.as_slice())]],
        );
        let mut object_0_payload =
            event_message_box("urn:example:object-0", b"secret-object-0-data");
        object_0_payload.extend_from_slice(&chunks[0]);
        let mut object_1_payload =
            event_message_box("urn:example:object-1", b"secret-object-1-data");
        object_1_payload.extend_from_slice(&chunks[1]);
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を decode できること"),
        );
        let object_mode_video = ObjectModeVideo::new(
            StreamMapping::Object,
            true,
            Some(TEST_CODEC),
            Some(ObjectModeCmaf {
                track,
                unsupported: Arc::new(LocmafUnsupportedTrack::new()),
                prft: Arc::new(CmafPrftState::new()),
                decryption: None,
            }),
        );
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let decode_order = Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order = Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations = Arc::new(std::sync::Mutex::new(LastReceivedLocations {
            catalog: None,
            video: None,
            audio: None,
            sap_timeline: None,
        }));
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: None,
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let group_id = 3;

        // Object 1 (delta) を先に届ける。Object 0 のキーフレームを待つ。
        let (result, logs_before_object_0) = capture_logs(object_mode_video.deliver_object(
            ObjectModeVideoObject {
                group_id,
                object_id: 1,
                properties_bytes: None,
                payload: object_1_payload.into(),
                received_at_us: crate::wall_clock_us() + 10_000_000,
                cmaf_segments: None,
            },
            &delivery,
        ))
        .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(0),
            "キーフレームが届くまで復号せず保留すること"
        );
        assert!(
            frame_rx.try_recv().is_err(),
            "保留中の Object を先に復号しないこと"
        );
        assert!(
            !logs_before_object_0.contains("urn:example:object-1"),
            "保留中の Object の Event Message を配送前にログへ出さないこと"
        );

        // Object 0 (keyframe) が届くと、Object 0 → 1 の順に同じ復号器で復号する
        let (result, logs_after_object_0) = capture_logs(object_mode_video.deliver_object(
            ObjectModeVideoObject {
                group_id,
                object_id: 0,
                properties_bytes: None,
                payload: object_0_payload.into(),
                received_at_us: crate::wall_clock_us(),
                cmaf_segments: None,
            },
            &delivery,
        ))
        .await;
        assert_eq!(
            result,
            VideoDelivery::Delivered(2),
            "キーフレームが揃ったら Object ID 順に 2 フレームを復号すること"
        );
        let object_0_position = logs_after_object_0
            .find("urn:example:object-0")
            .expect("Object 0 の Event Message がログに出ること");
        let object_1_position = logs_after_object_0
            .find("urn:example:object-1")
            .expect("Object 1 の Event Message がログに出ること");
        assert!(
            object_0_position < object_1_position,
            "Event Message が Object ID 順にログへ出ること"
        );
        assert!(
            !logs_after_object_0.contains("secret-object-0-data")
                && !logs_after_object_0.contains("secret-object-1-data"),
            "message_data の内容をログに出さないこと"
        );
        let frames: Vec<DecodedVideoFrame> = frame_rx.try_iter().collect();
        assert_eq!(
            frames.len(),
            2,
            "cmaf の 2 sample から 2 フレームを送出すること"
        );
        assert!(
            frames.iter().all(|frame| frame.decoded_us > 0),
            "復号の完了を観測した壁時計の時刻を載せること"
        );
        assert_eq!(
            last_received_locations
                .lock()
                .expect("last locations の lock が poison されていないこと")
                .video,
            Some(Location {
                group_id,
                object_id: 1,
            }),
            "配送した最後の Object の位置を記録すること"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );
    }
}

mod protected_locmaf_tests {
    use std::sync::Arc;

    use shiguredo_moqt::msf::{
        CmsfContentProtection, CmsfDrmSystem, CmsfScheme, MsfCatalog, MsfInitData, MsfInitDataKind,
        MsfPackaging, MsfTrack,
    };
    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::boxes::{SampleEncryptionInfo, SampleEntry};

    use super::super::*;
    use super::*;
    use crate::locmaf::test_support::{
        PLAYREADY_SYSTEM_ID, SAMPLE_DURATION, TEST_CODEC, TEST_KID, TIMESCALE, WIDEVINE_SYSTEM_ID,
        build_init_and_chunks, build_init_and_chunks_with_kind, build_protected_track,
        locmaf_cenc_from_encryption_infos, opus_sample_entry, protected_locmaf_payloads,
        protected_opus_sample_entry, protected_vp8_sample_entry, read_fmp4_file, subsample,
        tenc_box, test_pssh,
    };

    /// テスト用のキーフレームのデータ
    const KEYFRAME: &[u8] = b"keyframe";
    /// テスト用の delta sample のデータ
    const DELTA: &[u8] = b"delta";
    /// テストで使う音声の timescale (48 kHz)
    const AUDIO_TIMESCALE: u32 = 48_000;
    /// テストで使う音声の 1 sample の尺 (20 ms)
    const AUDIO_DURATION: u32 = 960;

    /// テストごとに一意な出力パスを作る
    pub(super) fn output_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "moq-sub-protected-{name}-{}.mp4",
            std::process::id()
        ))
    }

    /// テスト用の Config (`--mp4` 指定、再生なし)
    pub(super) fn test_config_with_mp4(path: &std::path::Path) -> Config {
        Config {
            url: parse_url("moqt://127.0.0.1:4443/").expect("テスト用の URL をパースできること"),
            transport: Transport::Quic,
            cert: None,
            insecure: true,
            multipath: tokio_moq::multipath::MultipathOptions::default(),
            namespace: test_namespace("moq-example"),
            video_enabled: true,
            audio_enabled: true,
            audio_output_device: crate::cli::AudioOutputDevice::None,
            audio_min_delay_ms: 50,
            mp4: Some(path.to_string_lossy().to_string()),
            clear_keys: Vec::new(),
            no_play: true,
            subscribe_tracks: false,
            rendezvous_timeout_ms: 10_000,
        }
    }

    /// テスト用の Content Protection エントリ
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): root の配列に置き、track は
    /// `contentProtectionRefIDs` で参照する。
    pub(super) fn protection_entry(
        scheme: CmsfScheme,
        system_id: [u8; 16],
    ) -> CmsfContentProtection {
        CmsfContentProtection {
            ref_id: "drm".to_string(),
            default_kids: vec![uuid_string(&TEST_KID)],
            scheme,
            drm_system: CmsfDrmSystem {
                system_id: uuid_string(&system_id),
                la_url: None,
                cert_url: None,
                pssh: None,
                authz_url: None,
                robustness: None,
            },
        }
    }

    /// テスト用のカタログ (inline の initData と Content Protection を持つ)
    pub(super) fn catalog_with(init: &[u8], protections: Vec<CmsfContentProtection>) -> MsfCatalog {
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::Inline,
            data: Base64::encode_string(init),
        });
        catalog.content_protections = protections;
        catalog
    }

    /// テスト用の LOCMAF の映像 track を作る
    pub(super) fn video_track() -> MsfTrack {
        let mut track = MsfTrack::new("video".to_string(), MsfPackaging::Locmaf, true);
        track.codec = Some(TEST_CODEC.to_string());
        track.role = Some("video".to_string());
        track.width = Some(64);
        track.height = Some(48);
        track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
        track.init_ref = Some("init".to_string());
        track
    }

    /// テスト用の LOCMAF の音声 track を作る
    pub(super) fn audio_track() -> MsfTrack {
        let mut track = MsfTrack::new("audio".to_string(), MsfPackaging::Locmaf, true);
        track.codec = Some("opus".to_string());
        track.role = Some("audio".to_string());
        track.samplerate = Some(48_000);
        track.channel_config = Some("1".to_string());
        track.packaging_metadata = Some(format!("version={LOCMAF_VERSION}"));
        track.init_ref = Some("init".to_string());
        track
    }

    /// テスト用の VideoTrackInfo を作る
    fn video_info(init: Option<Arc<CmafTrack>>, protected: bool) -> VideoTrackInfo {
        video_info_with_decryption(init, protected, None)
    }

    /// テスト用の復号状態を持つ VideoTrackInfo を作る
    fn video_info_with_decryption(
        init: Option<Arc<CmafTrack>>,
        protected: bool,
        decryption: Option<Arc<CencDecryption>>,
    ) -> VideoTrackInfo {
        VideoTrackInfo {
            namespace: test_namespace("moq-example"),
            track_name: "video".to_string(),
            auth_tokens: TrackAuthTokens::Explicit(Vec::new()),
            codec: TEST_CODEC.to_string(),
            width: 64,
            height: 48,
            fps: 30.0,
            stream_mapping: StreamMapping::Group,
            packaging: MsfPackaging::Locmaf,
            init,
            protected,
            decryption,
            reinit_deferred_init: None,
            deferred_init: None,
        }
    }

    /// テスト用の AudioTrackInfo を作る
    fn audio_info(init: Option<Arc<CmafTrack>>, protected: bool) -> AudioTrackInfo {
        audio_info_with_decryption(init, protected, None)
    }

    /// テスト用の復号状態を持つ AudioTrackInfo を作る
    fn audio_info_with_decryption(
        init: Option<Arc<CmafTrack>>,
        protected: bool,
        decryption: Option<Arc<CencDecryption>>,
    ) -> AudioTrackInfo {
        AudioTrackInfo {
            namespace: test_namespace("moq-example"),
            track_name: "audio".to_string(),
            auth_tokens: TrackAuthTokens::Explicit(Vec::new()),
            codec: "opus".to_string(),
            samplerate: 48_000,
            channel_config: "1".to_string(),
            packaging: MsfPackaging::Locmaf,
            stream_mapping: StreamMapping::Group,
            init,
            protected,
            decryption,
            reinit_deferred_init: None,
            deferred_init: None,
        }
    }

    /// テスト用の暗号化情報 (per-sample IV のみ) を作る
    pub(super) fn encrypted_info(
        iv: Vec<u8>,
        subsamples: Vec<shiguredo_mp4::boxes::Subsample>,
    ) -> SampleEncryptionInfo {
        SampleEncryptionInfo {
            iv,
            subsamples,
            kid: None,
            constant_iv: None,
        }
    }

    /// 保護された映像の init segment と、その暗号化情報を作る
    pub(super) fn protected_video_init() -> (Vec<u8>, Vec<SampleEncryptionInfo>) {
        let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![encrypted_info(vec![1; 8], Vec::new())];
        let (init, _) = build_init_and_chunks_with_encryption_for_test(
            TrackKind::Video,
            &entry,
            vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[(true, KEYFRAME)],
            &infos,
        );
        (init, infos)
    }

    /// 保護された音声の init segment を作る
    fn protected_audio_init() -> (Vec<u8>, Vec<SampleEncryptionInfo>) {
        let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![encrypted_info(vec![2; 8], Vec::new())];
        let (init, _) = build_init_and_chunks_with_encryption_for_test(
            TrackKind::Audio,
            &entry,
            vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
            &[(true, b"audio")],
            &infos,
        );
        (init, infos)
    }

    /// 保護された fMP4 を組み立てる (test_support の関数の薄い別名)
    fn build_init_and_chunks_with_encryption_for_test(
        kind: TrackKind,
        entry: &SampleEntry,
        pssh_boxes: Vec<shiguredo_mp4::boxes::PsshBox>,
        chunks: &[(bool, &[u8])],
        infos: &[SampleEncryptionInfo],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        crate::locmaf::test_support::build_init_and_chunks_with_encryption(
            kind, entry, pssh_boxes, chunks, infos,
        )
    }

    /// 保護された LOCMAF の映像 track を組み立てる
    pub(super) fn build_protected_video_track()
    -> (Arc<CmafTrack>, Vec<Vec<u8>>, Vec<SampleEncryptionInfo>) {
        let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![
            encrypted_info(vec![1; 8], vec![subsample(2, 6)]),
            encrypted_info(vec![2; 8], vec![subsample(1, 4)]),
        ];
        let chunks = [(true, KEYFRAME), (false, DELTA)];
        let (track, _, source) = build_protected_track(
            TrackRole::Video,
            TrackKind::Video,
            TEST_CODEC,
            &entry,
            vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
            &chunks,
            &infos,
        );
        let cencs: Vec<Option<shiguredo_moqt::locmaf::LocmafCenc>> = source
            .iter()
            .map(|info| locmaf_cenc_from_encryption_infos(std::slice::from_ref(info)))
            .collect();
        let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
        (Arc::new(track), payloads, source)
    }

    /// カタログの `contentProtectionRefIDs` と CMAF Header の tenc の両方が保護を示す
    /// track だけを購読すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.2 / §5.3: カタログと init data の片方だけが保護を
    /// 示す track は食い違っているため購読しない。`scheme` と `schm.scheme_type` の
    /// 不一致も購読対象から外す。
    #[test]
    fn protected_locmaf_track_requires_catalog_and_header_protection() {
        let namespace = test_namespace("moq-example");
        // 両方が保護を示す
        let (protected_init, _) = protected_video_init();
        let catalog = catalog_with(
            &protected_init,
            vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
        );
        let mut track = video_track();
        track.content_protection_ref_ids = Some(vec!["drm".to_string()]);
        let info = extract_video_info(&track, &namespace, &catalog, &[])
            .expect("保護された LOCMAF の情報を取り出せること")
            .expect("両方が保護を示す track は購読対象に残ること");
        assert!(info.protected, "保護された track であること");
        assert!(
            info.init
                .as_ref()
                .expect("再構成情報を持つこと")
                .is_protected(),
            "CMAF Header も保護を示すこと"
        );

        // カタログだけが保護を示す (init data は平文)
        let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let catalog = catalog_with(
            &plain_init,
            vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
        );
        assert!(
            extract_video_info(&track, &namespace, &catalog, &[])
                .expect("食い違いは起動の失敗にしないこと")
                .is_none(),
            "カタログだけが保護を示す track は購読しないこと"
        );

        // CMAF Header だけが保護を示す (カタログに contentProtectionRefIDs が無い)
        let catalog = catalog_with(
            &protected_init,
            vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
        );
        let plain_track = video_track();
        assert!(
            extract_video_info(&plain_track, &namespace, &catalog, &[])
                .expect("食い違いは起動の失敗にしないこと")
                .is_none(),
            "CMAF Header だけが保護を示す track は購読しないこと"
        );

        // scheme と schm.scheme_type が一致しない
        let catalog = catalog_with(
            &protected_init,
            vec![protection_entry(CmsfScheme::Cbcs, WIDEVINE_SYSTEM_ID)],
        );
        assert!(
            extract_video_info(&track, &namespace, &catalog, &[])
                .expect("scheme の不一致は起動の失敗にしないこと")
                .is_none(),
            "scheme が一致しない track は購読しないこと"
        );

        // どちらも保護を示さない平文の track は従来どおり購読する
        let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let catalog = catalog_with(&plain_init, Vec::new());
        let info = extract_video_info(&plain_track, &namespace, &catalog, &[])
            .expect("平文の LOCMAF の情報を取り出せること")
            .expect("平文の track は購読対象に残ること");
        assert!(!info.protected, "平文の track は protected でないこと");
    }

    /// カタログと CMAF Header の食い違いを購読対象から外す理由として返すこと
    ///
    /// `resolve_cmaf_protection` は判定結果につき 1 回だけ警告するため、判定を
    /// ログを出さない `classify_cmaf_protection` として取り出し、購読対象から外す
    /// 条件と理由を直接固定する。
    #[test]
    fn one_sided_protection_is_rejected_with_a_reason() {
        let (protected_init, _) = protected_video_init();
        let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let mut protected_track = video_track();
        protected_track.content_protection_ref_ids = Some(vec!["drm".to_string()]);

        // 両方が保護を示す
        let catalog = catalog_with(
            &protected_init,
            vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
        );
        let protected_video =
            crate::locmaf::decode_cmaf_init_segment(&protected_init, TrackRole::Video, TEST_CODEC)
                .expect("保護された映像の CMAF Header を解析できること");
        assert_eq!(
            classify_cmaf_protection(&protected_track, &catalog, &protected_video)
                .expect("両方が保護を示す track は購読対象に残ること"),
            CmafProtectionFacts::Protected {
                scheme: "cenc",
                system_ids: vec![uuid_string(&WIDEVINE_SYSTEM_ID)],
            },
            "カタログの scheme と systemID を取り出すこと"
        );

        // カタログだけが保護を示す (init data は平文)
        let catalog = catalog_with(
            &plain_init,
            vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
        );
        let plain_video =
            crate::locmaf::decode_cmaf_init_segment(&plain_init, TrackRole::Video, TEST_CODEC)
                .expect("平文の映像の CMAF Header を解析できること");
        let reason = classify_cmaf_protection(&protected_track, &catalog, &plain_video)
            .expect_err("カタログだけが保護を示す track は購読対象から外すこと");
        assert!(
            reason.contains("not CENC-protected"),
            "食い違いの理由を英語で返すこと: {reason}"
        );

        // CMAF Header だけが保護を示す
        let catalog = catalog_with(
            &protected_init,
            vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
        );
        let plain_track = video_track();
        let reason = classify_cmaf_protection(&plain_track, &catalog, &protected_video)
            .expect_err("CMAF Header だけが保護を示す track は購読対象から外すこと");
        assert!(
            reason.contains("no contentProtectionRefIDs"),
            "食い違いの理由を英語で返すこと: {reason}"
        );

        // scheme と schm.scheme_type が一致しない
        let catalog = catalog_with(
            &protected_init,
            vec![protection_entry(CmsfScheme::Cbcs, WIDEVINE_SYSTEM_ID)],
        );
        let reason = classify_cmaf_protection(&protected_track, &catalog, &protected_video)
            .expect_err("scheme が一致しない track は購読対象から外すこと");
        assert!(
            reason.contains("do not match"),
            "scheme の不一致の理由を英語で返すこと: {reason}"
        );

        // どちらも保護を示さない平文の track
        let catalog = catalog_with(&plain_init, Vec::new());
        assert_eq!(
            classify_cmaf_protection(&plain_track, &catalog, &plain_video)
                .expect("平文の track は購読対象に残ること"),
            CmafProtectionFacts::Unprotected,
            "平文の track は保護されていないこと"
        );
    }

    /// 保護された音声の LOCMAF track も購読対象になること
    #[test]
    fn protected_locmaf_audio_track_is_subscribed() {
        let (init, _) = protected_audio_init();
        let catalog = catalog_with(
            &init,
            vec![protection_entry(CmsfScheme::Cenc, PLAYREADY_SYSTEM_ID)],
        );
        let mut track = audio_track();
        track.content_protection_ref_ids = Some(vec!["drm".to_string()]);
        let info = extract_audio_info(&track, &test_namespace("moq-example"), &catalog, &[])
            .expect("保護された音声の情報を取り出せること")
            .expect("保護された音声の track は購読対象に残ること");
        assert!(info.protected, "保護された track であること");
        assert!(
            info.init
                .as_ref()
                .expect("再構成情報を持つこと")
                .pssh_boxes()
                .first()
                .is_some_and(|pssh| pssh.system_id == PLAYREADY_SYSTEM_ID),
            "CMAF Header の pssh を保持すること"
        );
    }

    /// loc packaging の AAC-LC の音声を録画対象にすること
    ///
    /// `start_media_recorder` は catalog の codec が `mp4a.40.2` (AAC-LC) のときも
    /// `AudioSetup` を作る。Audio Config (AudioSpecificConfig) を持たない音声でも
    /// catalog の samplerate / channelConfig から ASC を合成して `mp4a` を書く。
    #[test]
    fn start_media_recorder_accepts_loc_aac_lc_audio() {
        let path = output_path("loc-aac");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            false,
            &None,
            &None,
            Some((48_000, 1)),
            Some("mp4a.40.2"),
        )
        .expect("録画を開始できること");
        let recorder = recorder.expect("録画器があること");
        let sender = sender.expect("送り口があること");
        assert!(
            !sender.is_fragmented(),
            "保護が無ければ非 fragmented MP4 の経路を使うこと"
        );
        // 2 件目が届いて先頭サンプルの duration が確定するとファイルが作られる
        for timestamp in [0u64, 20_000] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(1_000_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 16].into(),
            });
        }
        recorder.finish().expect("録画を確定できること");

        let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
        let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(shiguredo_mp4::demux::Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let sample = demuxer
            .next_sample()
            .expect("サンプルを読めること")
            .expect("サンプルがあること");
        let Some(SampleEntry::Mp4a(mp4a)) = sample.sample_entry else {
            panic!("AAC-LC の sample entry が書かれること");
        };
        assert_eq!(mp4a.audio.channelcount, 1, "catalog の 1 チャンネル");
        assert_eq!(mp4a.audio.samplerate.integer, 48_000, "catalog の 48 kHz");
        std::fs::remove_file(&path).ok();
    }

    /// 保護された track を含む場合だけ fragmented MP4 で録画すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13: CENC の per-sample 情報は非 fragmented MP4 では
    /// 表現できない。保護が 1 つも含まれない場合は従来の非 fragmented の経路を使う。
    #[test]
    fn fragmented_mp4_is_used_only_when_a_protected_track_is_recorded() {
        // 平文の locmaf の映像と音声だけを録画する
        let (plain_init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let plain_video = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&plain_init, TrackRole::Video, TEST_CODEC)
                .expect("平文の映像の CMAF Header を解析できること"),
        );
        let (plain_audio_init, _) = build_init_and_chunks_with_kind(
            TrackKind::Audio,
            &opus_sample_entry(),
            &[(true, b"audio")],
        );
        let plain_audio = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&plain_audio_init, TrackRole::Audio, "opus")
                .expect("平文の音声の CMAF Header を解析できること"),
        );
        let path = output_path("plain");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            true,
            &Some(video_info(Some(plain_video), false)),
            &Some(audio_info(Some(plain_audio), false)),
            Some((48_000, 1)),
            Some("opus"),
        )
        .expect("録画を開始できること");
        assert!(
            !sender.expect("送り口があること").is_fragmented(),
            "保護が無ければ非 fragmented MP4 の経路を使うこと"
        );
        recorder
            .expect("録画器があること")
            .finish()
            .expect("録画を確定できること");

        // 保護された映像だけを録画する
        let (init, _) = protected_video_init();
        let protected_video = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("保護された映像の CMAF Header を解析できること"),
        );
        let path = output_path("protected");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            true,
            &Some(video_info(Some(protected_video), true)),
            &None,
            None,
            None,
        )
        .expect("録画を開始できること");
        assert!(
            sender.expect("送り口があること").is_fragmented(),
            "保護された track を含む場合は fragmented MP4 で書くこと"
        );
        recorder
            .expect("録画器があること")
            .finish()
            .expect("録画を確定できること");

        // 保護された映像と平文の音声 (どちらも locmaf) は両方を fragmented で録画する
        let (plain_audio_init, _) = build_init_and_chunks_with_kind(
            TrackKind::Audio,
            &opus_sample_entry(),
            &[(true, b"audio")],
        );
        let plain_audio = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&plain_audio_init, TrackRole::Audio, "opus")
                .expect("平文の音声の CMAF Header を解析できること"),
        );
        let (init, _) = protected_video_init();
        let protected_video = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("保護された映像の CMAF Header を解析できること"),
        );
        let path = output_path("mixed");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            true,
            &Some(video_info(Some(protected_video), true)),
            &Some(audio_info(Some(plain_audio), false)),
            Some((48_000, 1)),
            Some("opus"),
        )
        .expect("録画を開始できること");
        assert!(
            sender.expect("送り口があること").is_fragmented(),
            "保護された track が 1 つでも含まれれば fragmented MP4 で書くこと"
        );
        recorder
            .expect("録画器があること")
            .finish()
            .expect("録画を確定できること");
    }

    /// 保護された音声 track では音声デコーダを作らないこと
    ///
    /// 保護された track は復号できないため再生しない。デコーダの生成を試みないことを
    /// 資源の準備結果で確かめる。
    #[test]
    fn protected_audio_track_does_not_build_an_audio_decoder() {
        let (init, _) = protected_audio_init();
        let protected_audio = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
                .expect("保護された音声の CMAF Header を解析できること"),
        );
        let path = output_path("decoder");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let resources = prepare_recorders_and_decoders(RecorderSetup {
            config: &config,
            playback: true,
            recording_requested: true,
            subscribe_video: false,
            video_info: &None,
            audio_info: &Some(audio_info(Some(protected_audio), true)),
            audio_params: Some((48_000, 1)),
            audio_codec: Some("opus"),
        })
        .expect("再生と録画の資源を準備できること");
        assert!(
            resources.audio_decoder.is_none(),
            "保護された track では音声デコーダを作らないこと"
        );
        if let Some(recorder) = resources.recorder {
            recorder.finish().expect("録画を確定できること");
        }
    }

    /// 鍵の無い保護された映像 track では復号しないこと
    ///
    /// draft-einarsson-moq-locmaf-02 §13: 保護された sample は暗号化されており、鍵が無ければ
    /// 復号できない。映像の stream task はこの判定でデコーダを作らない。
    #[test]
    fn protected_video_track_without_a_key_skips_decoding() {
        let (track, _, _) = build_protected_video_track();
        assert!(track.is_protected(), "保護された track であること");
        let setup = MediaTrackSetup::new(MsfPackaging::Locmaf, Some(track), None);
        assert!(
            !setup.video_decoding_enabled(),
            "鍵の無い保護された映像 track は再生しないこと"
        );
    }

    /// fragmented 録画では loc の track を外し、pssh を和集合にすること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.5: pssh は init segment に引き継ぐ。録画する
    /// track が複数ある場合は、CMAF Header の pssh を映像、音声の順に和集合にする。
    #[test]
    fn fragmented_recording_excludes_loc_tracks_and_unions_pssh_boxes() {
        let (audio_init, _) = protected_audio_init();
        let protected_audio = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&audio_init, TrackRole::Audio, "opus")
                .expect("保護された音声の CMAF Header を解析できること"),
        );
        // loc packaging の映像は fragmented 経路に載せられないため録画対象から外れる
        let path = output_path("loc-mixed");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            true,
            &Some(video_info(None, false)),
            &Some(audio_info(Some(protected_audio), true)),
            Some((48_000, 1)),
            Some("opus"),
        )
        .expect("録画を開始できること");
        let sender = sender.expect("送り口があること");
        assert!(sender.is_fragmented(), "fragmented MP4 で書くこと");
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: AUDIO_DURATION,
                keyframe: true,
                data: b"audio".to_vec().into(),
                encryption_info: Some(encrypted_info(vec![2; 8], Vec::new())),
            }],
        );
        recorder
            .expect("録画器があること")
            .finish()
            .expect("録画を確定できること");
        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Audio],
            "loc packaging の映像を録画対象から外すこと"
        );
        assert_eq!(
            recorded.pssh_boxes,
            vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
            "録画する track の pssh を引き継ぐこと"
        );
        std::fs::remove_file(&path).ok();

        // 両方保護で、異なる pssh を持つ track を両方録画する
        let (video_init, _) = protected_video_init();
        let protected_video = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&video_init, TrackRole::Video, TEST_CODEC)
                .expect("保護された映像の CMAF Header を解析できること"),
        );
        let (audio_init, _) = protected_audio_init();
        let protected_audio = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&audio_init, TrackRole::Audio, "opus")
                .expect("保護された音声の CMAF Header を解析できること"),
        );
        let path = output_path("union");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            true,
            &Some(video_info(Some(protected_video), true)),
            &Some(audio_info(Some(protected_audio), true)),
            Some((48_000, 1)),
            Some("opus"),
        )
        .expect("録画を開始できること");
        let sender = sender.expect("送り口があること");
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: SAMPLE_DURATION,
                keyframe: true,
                data: KEYFRAME.to_vec().into(),
                encryption_info: Some(encrypted_info(vec![1; 8], Vec::new())),
            }],
        );
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: AUDIO_DURATION,
                keyframe: true,
                data: b"audio".to_vec().into(),
                encryption_info: Some(encrypted_info(vec![2; 8], Vec::new())),
            }],
        );
        recorder
            .expect("録画器があること")
            .finish()
            .expect("録画を確定できること");
        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Video, TrackKind::Audio],
            "保護された映像と音声の両方を録画すること"
        );
        assert_eq!(
            recorded.pssh_boxes,
            vec![
                test_pssh(WIDEVINE_SYSTEM_ID, b"widevine"),
                test_pssh(PLAYREADY_SYSTEM_ID, b"playready"),
            ],
            "pssh を映像、音声の順の和集合にすること"
        );
        // 音声の CMAF Header の sample entry と tenc も引き継ぐ
        let audio = recorded
            .samples
            .iter()
            .find(|sample| sample.kind == TrackKind::Audio)
            .expect("音声の sample を読めること");
        let entry = audio
            .sample_entry
            .as_ref()
            .expect("音声の最初の sample は sample entry を持つこと");
        let SampleEntry::Enca(enca_box) = entry else {
            panic!("保護された音声の sample entry は enca であること: {entry:?}");
        };
        let tenc = enca_box
            .sinf_box
            .schi_box
            .as_ref()
            .and_then(|schi_box| schi_box.tenc_box.as_ref())
            .expect("tenc を持つこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 8,
            "音声の per-sample IV サイズを引き継ぐこと"
        );
        assert_eq!(tenc.default_kid, TEST_KID, "音声の KID を引き継ぐこと");
        std::fs::remove_file(&path).ok();

        // 同一の pssh を持つ track が複数ある場合は、box の bytes が同じものを重複させない
        let (video_init, _) = protected_video_init();
        let protected_video = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&video_init, TrackRole::Video, TEST_CODEC)
                .expect("保護された映像の CMAF Header を解析できること"),
        );
        let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![encrypted_info(vec![2; 8], Vec::new())];
        let (audio_init, _) = build_init_and_chunks_with_encryption_for_test(
            TrackKind::Audio,
            &entry,
            vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[(true, b"audio")],
            &infos,
        );
        let protected_audio = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&audio_init, TrackRole::Audio, "opus")
                .expect("保護された音声の CMAF Header を解析できること"),
        );
        let path = output_path("dedupe");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            true,
            &Some(video_info(Some(protected_video), true)),
            &Some(audio_info(Some(protected_audio), true)),
            Some((48_000, 1)),
            Some("opus"),
        )
        .expect("録画を開始できること");
        let sender = sender.expect("送り口があること");
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: SAMPLE_DURATION,
                keyframe: true,
                data: KEYFRAME.to_vec().into(),
                encryption_info: Some(encrypted_info(vec![1; 8], Vec::new())),
            }],
        );
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: AUDIO_DURATION,
                keyframe: true,
                data: b"audio".to_vec().into(),
                encryption_info: Some(encrypted_info(vec![2; 8], Vec::new())),
            }],
        );
        recorder
            .expect("録画器があること")
            .finish()
            .expect("録画を確定できること");
        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.pssh_boxes,
            vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
            "同一の pssh を重複させないこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 保護された LOCMAF の映像を CENC のメタデータ付きで録画すること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.8: 再構成した `senc` / `saiz` / `saio` を demux
    /// した `Sample::encryption_info` をそのまま録画に使う。録画した fMP4 を読み戻し、
    /// IV と sub-sample map、sample entry の `tenc` が入力と同じであることを確かめる。
    #[tokio::test(flavor = "multi_thread")]
    async fn protected_locmaf_video_samples_are_recorded_with_cenc_metadata() {
        let (track, payloads, source) = build_protected_video_track();
        let pssh = test_pssh(WIDEVINE_SYSTEM_ID, b"widevine");
        let path = output_path("video-cenc");
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                video: Some(VideoSetup {
                    codec: TEST_CODEC.to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: Some(track.sample_entry().clone()),
                }),
                audio: None,
                fragmented: true,
                pssh_boxes: vec![pssh.clone()],
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: Some(&recorder_sender),
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let unsupported = crate::locmaf::LocmafUnsupportedTrack::new();
        let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));

        assert!(
            track.is_protected(),
            "この fixture が保護された track であること"
        );
        // 保護された track は復号器を作らず (呼び出し側がデコーダを渡さない)、
        // 復号も frame の送出も行わない。ここでは配送関数に `None` のデコーダを渡して
        // 録画と frame 非送出を固定し、デコーダを作らないこと自体は
        // `protected_video_track_skips_the_decoder` で固定する
        for (index, payload) in payloads.iter().enumerate() {
            let result = deliver_locmaf_video_object(
                Location {
                    group_id: 10,
                    object_id: index as u64,
                },
                None,
                &bytes(payload),
                LocmafVideoReceiver {
                    receiver: &mut receiver,
                    unsupported: &unsupported,
                    decryption: None,
                },
                None,
                &delivery,
            )
            .await;
            assert_eq!(
                result,
                VideoDelivery::Delivered(0),
                "保護された track はフレームを送出しないこと"
            );
        }
        assert!(
            frame_rx.try_iter().next().is_none(),
            "保護された track のフレームを frame_tx へ送出しないこと"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );

        recorder.finish().expect("録画を確定できること");
        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Video],
            "映像を録画すること"
        );
        assert_eq!(recorded.pssh_boxes, vec![pssh], "pssh を引き継ぐこと");
        assert_eq!(recorded.samples.len(), 2, "2 sample を録画すること");
        assert_eq!(
            recorded.samples[0].encryption_info.as_ref(),
            Some(&source[0]),
            "1 つ目の sample の IV と sub-sample map が入力と同じであること"
        );
        assert_eq!(
            recorded.samples[1].encryption_info.as_ref(),
            Some(&source[1]),
            "2 つ目の sample の IV と sub-sample map が入力と同じであること"
        );
        let entry = recorded.samples[0]
            .sample_entry
            .as_ref()
            .expect("最初の sample は CMAF Header の sample entry を持つこと");
        let SampleEntry::Encv(encv_box) = entry else {
            panic!("保護された映像の sample entry は encv であること: {entry:?}");
        };
        let tenc = encv_box
            .sinf_box
            .schi_box
            .as_ref()
            .and_then(|schi_box| schi_box.tenc_box.as_ref())
            .expect("tenc を持つこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 8,
            "入力の tenc の per-sample IV サイズを引き継ぐこと"
        );
        assert_eq!(tenc.default_kid, TEST_KID, "入力の KID を引き継ぐこと");
        std::fs::remove_file(&path).ok();
    }

    /// 保護された LOCMAF の音声を CENC のメタデータ付きで録画すること
    #[tokio::test(flavor = "multi_thread")]
    async fn protected_locmaf_audio_samples_are_recorded_with_cenc_metadata() {
        let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![encrypted_info(vec![3; 8], Vec::new())];
        let chunks: [(bool, &[u8]); 1] = [(true, b"audio")];
        let (track, _, source) = build_protected_track(
            TrackRole::Audio,
            TrackKind::Audio,
            "opus",
            &entry,
            vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
            &chunks,
            &infos,
        );
        let cencs: Vec<Option<shiguredo_moqt::locmaf::LocmafCenc>> = source
            .iter()
            .map(|info| locmaf_cenc_from_encryption_infos(std::slice::from_ref(info)))
            .collect();
        let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
        let track = Arc::new(track);

        let path = output_path("audio-cenc");
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                video: None,
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: Some(track.sample_entry().clone()),
                }),
                fragmented: true,
                pssh_boxes: vec![test_pssh(PLAYREADY_SYSTEM_ID, b"playready")],
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let (audio_tx, audio_rx) = super::test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up =
            std::sync::Mutex::new(shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = super::test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            Some(&recorder_sender),
        );
        let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));
        let samples = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("LOCMAF の音声 Object から sample を取り出せること: {other:?}"),
        };
        // 保護された track は復号器を持たない。録画だけを行う
        let ok = delivery
            .deliver_locmaf_object(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                &samples,
                TIMESCALE,
                None,
                None,
            )
            .await;
        assert!(ok, "音声の配送を継続すること");
        assert!(
            audio_rx.try_recv().is_err(),
            "保護された track の音声フレームを送出しないこと"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );

        recorder.finish().expect("録画を確定できること");
        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Audio],
            "音声を録画すること"
        );
        assert_eq!(
            recorded.samples[0].encryption_info.as_ref(),
            Some(&source[0]),
            "音声の IV が入力と同じであること"
        );
        let entry = recorded.samples[0]
            .sample_entry
            .as_ref()
            .expect("最初の sample は CMAF Header の sample entry を持つこと");
        assert!(
            matches!(entry, SampleEntry::Enca(_)),
            "保護された音声の sample entry は enca であること: {entry:?}"
        );
        std::fs::remove_file(&path).ok();
    }
    /// 保護された cmaf の映像と音声を fragmented MP4 に録画できること
    ///
    /// cmaf の Object も demux 後の sample 列と per-sample の暗号化情報を持つため、
    /// LOCMAF と同じ fragmented MP4 の経路で録画できる。録画したサンプルは復号せず、
    /// 暗号化情報を保持したまま書く。
    #[test]
    fn fragmented_recording_includes_cmaf_tracks() {
        let (video_init, video_infos) = protected_video_init();
        let cmaf_video = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&video_init, TrackRole::Video, TEST_CODEC)
                .expect("保護された映像の CMAF Header を解析できること"),
        );
        let (audio_init, audio_infos) = protected_audio_init();
        let protected_audio = Arc::new(
            crate::locmaf::decode_cmaf_init_segment(&audio_init, TrackRole::Audio, "opus")
                .expect("保護された音声の CMAF Header を解析できること"),
        );
        let mut video = video_info(Some(cmaf_video), true);
        video.packaging = MsfPackaging::Cmaf;
        let path = output_path("cmaf-mixed");
        std::fs::remove_file(&path).ok();
        let config = test_config_with_mp4(&path);
        let (recorder, sender) = start_media_recorder(
            &config,
            true,
            &Some(video),
            &Some(audio_info(Some(protected_audio), true)),
            Some((48_000, 1)),
            Some("opus"),
        )
        .expect("録画を開始できること");
        let sender = sender.expect("送り口があること");
        assert!(sender.is_fragmented(), "fragmented MP4 で書くこと");
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: SAMPLE_DURATION,
                keyframe: true,
                data: b"video".to_vec().into(),
                encryption_info: Some(video_infos[0].clone()),
            }],
        );
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: AUDIO_DURATION,
                keyframe: true,
                data: b"audio".to_vec().into(),
                encryption_info: Some(audio_infos[0].clone()),
            }],
        );
        recorder
            .expect("録画器があること")
            .finish()
            .expect("録画を確定できること");
        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Video, TrackKind::Audio],
            "fragmented MP4 に cmaf の映像と音声の両方を載せること"
        );
        assert_eq!(
            recorded.samples.len(),
            2,
            "cmaf の映像と音声の sample をそれぞれ録画すること"
        );
        assert!(
            recorded
                .samples
                .iter()
                .all(|sample| sample.encryption_info.is_some()),
            "保護された cmaf の sample は暗号化情報を保持すること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 音声デコーダを生成できないとき、映像を購読していれば映像再生を続けること
    ///
    /// 音声だけで起動全体を失敗させない。音声デコーダの生成は sample rate 0 で確実に
    /// 失敗させ、映像の情報だけがある状態で準備処理が成功することを確かめる。
    #[test]
    fn audio_decoder_failure_continues_with_video() {
        let mut config = test_config_with_mp4(std::path::Path::new("unused"));
        config.mp4 = None;
        config.no_play = false;
        let video = video_info(None, false);
        let audio = audio_info(None, false);
        let resources = prepare_recorders_and_decoders(RecorderSetup {
            config: &config,
            playback: true,
            recording_requested: false,
            subscribe_video: true,
            video_info: &Some(video),
            audio_info: &Some(audio),
            audio_params: Some((0, 1)),
            audio_codec: Some("opus"),
        })
        .expect("音声デコーダが失敗しても映像再生を続けること");
        assert!(
            resources.audio_decoder.is_none(),
            "音声デコーダを持たずに映像再生へ進むこと"
        );
        assert!(resources.recorder.is_none(), "録画器を作らないこと");
    }
}

/// ClearKey による保護された LOCMAF の復号と再生
///
/// 暗号化はテストの中で `moq-cenc` を使って実際に行う。固定のバイト列をモックとして
/// 差し替えることはしない。
mod clearkey_locmaf_tests {
    use std::sync::Arc;

    use shiguredo_moqt::msf::{CmsfScheme, MsfPackaging, MsfTrack};
    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::boxes::{EncvBox, SampleEncryptionInfo, SampleEntry, Subsample};

    use crate::locmaf::LocmafUnsupportedTrack;

    use super::super::*;
    use super::protected_locmaf_tests::{
        build_protected_video_track, catalog_with, encrypted_info, output_path,
        protected_video_init, protection_entry, video_track,
    };
    use super::*;
    use crate::locmaf::test_support::{
        TEST_CODEC, TEST_KID, TIMESCALE, WIDEVINE_SYSTEM_ID, build_protected_track,
        locmaf_cenc_from_encryption_infos, protected_locmaf_payloads, protected_opus_sample_entry,
        protected_vp8_sample_entry, sinf_box, subsample, tenc_box, visual_fields,
    };

    /// テストで使う ClearKey の DRM system ID
    ///
    /// DASH-IF Clear Key の DRM system ID (`e2719d58-a985-b3c9-781a-b030af78d30e`) である
    /// (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4)。PSSH box に載せる W3C Common
    /// SystemID (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`) とは別物である。
    const CLEAR_KEY_SYSTEM_ID: [u8; 16] = [
        0xe2, 0x71, 0x9d, 0x58, 0xa9, 0x85, 0xb3, 0xc9, 0x78, 0x1a, 0xb0, 0x30, 0xaf, 0x78, 0xd3,
        0x0e,
    ];

    /// テストで使う W3C Common SystemID (PSSH box の `system_id`)
    const COMMON_SYSTEM_ID: [u8; 16] = [
        0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb,
        0x4b,
    ];

    /// テストで使うコンテンツ鍵
    const CONTENT_KEY: [u8; 16] = [0x22; 16];

    /// テストで使う ClearKey を作る
    fn test_clear_key() -> ClearKey {
        ClearKey::new(TEST_KID, CONTENT_KEY)
    }

    /// テストで使う復号の状態を作る
    ///
    /// `iv_size` は `tenc.default_per_sample_IV_size` である。
    fn test_decryption(iv_size: u8) -> Arc<CencDecryption> {
        Arc::new(CencDecryption::new(
            test_clear_key(),
            TrackEncryption::cenc(TEST_KID, iv_size).expect("テスト用の tenc を作れること"),
        ))
    }

    /// sample を `moq-cenc` で実際に暗号化する
    ///
    /// 暗号化は配信側 (`moq-pub`) が行う処理と同じであり、復号のテストではこの暗号文を
    /// LOCMAF の mdat として流す。
    fn encrypt_sample_data(iv: &[u8], subsamples: &[Subsample], plaintext: &[u8]) -> Vec<u8> {
        let iv_size = u8::try_from(iv.len()).expect("IV の長さが u8 に収まること");
        let track = TrackEncryption::cenc(TEST_KID, iv_size).expect("テスト用の tenc を作れること");
        let sample = CencSampleEncryption {
            iv: iv.to_vec(),
            subsamples: subsamples.to_vec(),
        };
        moq_cenc::cenc::encrypt_sample(&test_clear_key(), &track, &sample, plaintext)
            .expect("テスト用の sample を暗号化できること")
    }

    /// 保護された映像の CMAF Header を組み立てる
    fn protected_video_init_with(entry: &SampleEntry, infos: &[SampleEncryptionInfo]) -> Vec<u8> {
        let chunks: Vec<(bool, &[u8])> =
            infos.iter().map(|_| (true, b"sample".as_slice())).collect();
        let (init, _) = crate::locmaf::test_support::build_init_and_chunks_with_encryption(
            TrackKind::Video,
            entry,
            Vec::new(),
            &chunks,
            infos,
        );
        init
    }

    /// カタログの `contentProtectionRefIDs` を保護にした映像 track を作る
    fn protected_video_track_entry() -> MsfTrack {
        let mut track = video_track();
        track.content_protection_ref_ids = Some(vec!["drm".to_string()]);
        track
    }

    /// 保護された映像の sample を LOCMAF の Object から取り出す
    fn take_locmaf_samples(track: Arc<CmafTrack>, payload: &[u8]) -> Vec<LocmafSample> {
        let mut receiver = LocmafGroupReceiver::new(track);
        match receiver.accept_object(0, payload) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("LOCMAF の Object から sample を取り出せること: {other:?}"),
        }
    }

    /// 映像の sub-sample 暗号化を LOCMAF の Object から復号できること
    ///
    /// 映像は NAL 単位の sub-sample 暗号化を使う。clear の範囲が暗号化されず、
    /// protected の範囲だけが復号されることを確かめる。
    #[test]
    fn encrypted_video_sample_is_decrypted_from_a_locmaf_object() {
        // clear 3 + protected 9 と clear 2 + protected 10 の 24 バイト
        let plaintext = b"VP8-frame-plaintext-data";
        let subsamples = vec![subsample(3, 9), subsample(2, 10)];
        let iv = vec![0x42; 8];
        let ciphertext = encrypt_sample_data(&iv, &subsamples, plaintext);
        assert_ne!(ciphertext, plaintext, "暗号文が平文と異なること");
        assert_eq!(&ciphertext[..3], &plaintext[..3], "clear の範囲が残ること");

        let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![encrypted_info(iv, subsamples)];
        let chunks: [(bool, &[u8]); 1] = [(true, &ciphertext)];
        let (track, _, _) = build_protected_track(
            TrackRole::Video,
            TrackKind::Video,
            TEST_CODEC,
            &entry,
            Vec::new(),
            &chunks,
            &infos,
        );
        let cencs = vec![locmaf_cenc_from_encryption_infos(&infos)];
        let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
        let samples = take_locmaf_samples(Arc::new(track), &payloads[0]);
        assert_eq!(
            samples.len(),
            1,
            "1 つの Object から 1 sample を取り出すこと"
        );
        assert_eq!(
            samples[0].data, ciphertext,
            "LOCMAF の mdat は暗号化されたまま保持されること"
        );

        let decrypted = test_decryption(8)
            .decrypt(&samples[0])
            .expect("sub-sample 暗号化の sample を復号できること");
        assert_eq!(decrypted, plaintext, "復号すると平文に戻ること");
    }

    /// 音声の full-sample 暗号化を LOCMAF の Object から復号できること
    #[test]
    fn encrypted_audio_sample_is_decrypted_from_a_locmaf_object() {
        let plaintext = b"opus-packet-plaintext";
        let iv = vec![0x33; 8];
        let ciphertext = encrypt_sample_data(&iv, &[], plaintext);
        assert_ne!(ciphertext, plaintext, "暗号文が平文と異なること");

        let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![encrypted_info(iv, Vec::new())];
        let chunks: [(bool, &[u8]); 1] = [(true, &ciphertext)];
        let (track, _, _) = build_protected_track(
            TrackRole::Audio,
            TrackKind::Audio,
            "opus",
            &entry,
            Vec::new(),
            &chunks,
            &infos,
        );
        let cencs = vec![locmaf_cenc_from_encryption_infos(&infos)];
        let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
        let samples = take_locmaf_samples(Arc::new(track), &payloads[0]);
        assert_eq!(
            samples.len(),
            1,
            "1 つの Object から 1 sample を取り出すこと"
        );

        let decrypted = test_decryption(8)
            .decrypt(&samples[0])
            .expect("full-sample 暗号化の sample を復号できること");
        assert_eq!(decrypted, plaintext, "復号すると平文に戻ること");
    }

    /// 実際の Opus パケットを暗号化し、復号して再生できること
    ///
    /// 鍵がある保護された音声 track は、復号したデータをデコーダへ渡してフレームを
    /// 送出する。暗号文のままではデコードできないため、送出されたフレームは復号が
    /// 再生経路に届いていることを表す。
    #[tokio::test]
    async fn encrypted_opus_packet_is_decrypted_and_played() {
        // 実際の Opus パケットを作る (440 Hz の 20 ms の音)
        let sample_rate = 48_000;
        let pcm: Vec<i16> = (0..960)
            .map(|index| {
                let t = index as f32 / sample_rate as f32;
                (8000.0 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()) as i16
            })
            .collect();
        let mut encoder =
            shiguredo_opus::Encoder::new(shiguredo_opus::EncoderConfig::new(sample_rate, 1))
                .expect("Opus エンコーダを生成できること");
        let opus_packet = encoder
            .encode(&pcm)
            .expect("Opus パケットをエンコードできること");
        assert!(!opus_packet.is_empty(), "Opus パケットが空でないこと");

        let iv = vec![0x44; 8];
        let ciphertext = encrypt_sample_data(&iv, &[], &opus_packet);
        let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
        let infos = vec![encrypted_info(iv, Vec::new())];
        let chunks: [(bool, &[u8]); 1] = [(true, &ciphertext)];
        let (track, _, _) = build_protected_track(
            TrackRole::Audio,
            TrackKind::Audio,
            "opus",
            &entry,
            Vec::new(),
            &chunks,
            &infos,
        );
        let cencs = vec![locmaf_cenc_from_encryption_infos(&infos)];
        let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
        let samples = take_locmaf_samples(Arc::new(track), &payloads[0]);
        assert_eq!(
            samples.len(),
            1,
            "1 つの Object から 1 sample を取り出すこと"
        );

        let (audio_tx, audio_rx) = super::test_audio_channel();
        let audio_config_validated_generation = std::sync::atomic::AtomicU64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let catch_up =
            std::sync::Mutex::new(shiguredo_moqt::playout::catch_up::AudioReceiveCatchUp::new());
        let delivery_order = std::sync::Mutex::new(AudioDeliveryOrder::new(None));
        let delivery = super::test_audio_delivery(
            &audio_tx,
            &audio_config_validated_generation,
            1,
            &termination_tx,
            &catch_up,
            &delivery_order,
            None,
        );
        let decryption = test_decryption(8);
        let mut decoder =
            AudioDecoder::build("opus", sample_rate, 1).expect("Opus デコーダを生成できること");
        let ok = delivery
            .deliver_locmaf_object(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                &samples,
                TIMESCALE,
                Some(&mut decoder),
                Some(decryption.as_ref()),
            )
            .await;
        assert!(ok, "音声の配送を継続すること");
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );
        let frame = audio_rx
            .try_recv()
            .expect("鍵があるため復号して再生すること");
        assert_eq!(frame.pcm.len(), 960, "20 ms の音声フレームを復号すること");
        assert_eq!(
            frame.sample_rate, sample_rate,
            "catalog のサンプルレートを使うこと"
        );
        assert_eq!(frame.channels, 1, "catalog のチャンネル数を使うこと");
        assert!(
            !decryption.is_failed(),
            "復号に成功した track を復号不可にしないこと"
        );
    }

    /// 鍵の有無と scheme で再生の可否が決まること
    ///
    /// 再生できるのは、カタログが ClearKey を宣言し、`cenc` で、`tenc.default_KID` に
    /// 一致する鍵が渡されている場合だけである。`cbcs` は復号せず録画だけを行う。
    #[test]
    fn clear_key_and_scheme_decide_playback() {
        let namespace = test_namespace("moq-example");
        let (init, _) = protected_video_init();
        let track = protected_video_track_entry();
        let clear_key_catalog = || {
            catalog_with(
                &init,
                vec![protection_entry(CmsfScheme::Cenc, CLEAR_KEY_SYSTEM_ID)],
            )
        };

        // ClearKey と一致する鍵がある場合は復号して再生する
        let info = extract_video_info(
            &track,
            &namespace,
            &clear_key_catalog(),
            &[test_clear_key()],
        )
        .expect("保護された映像 track の情報を取り出せること")
        .expect("保護された track は購読対象に残ること");
        assert!(info.protected, "保護された track であること");
        assert!(info.decodable(), "鍵があるため再生できること");
        let setup =
            MediaTrackSetup::new(info.packaging, info.init.clone(), info.decryption.clone());
        assert!(setup.video_decoding_enabled(), "復号器を作ること");

        // 鍵が無い場合は録画だけを行う
        let info = extract_video_info(&track, &namespace, &clear_key_catalog(), &[])
            .expect("鍵が無くても購読対象に残ること")
            .expect("保護された track は購読対象に残ること");
        assert!(info.protected, "保護された track であること");
        assert!(!info.decodable(), "鍵が無ければ再生しないこと");
        let setup =
            MediaTrackSetup::new(info.packaging, info.init.clone(), info.decryption.clone());
        assert!(!setup.video_decoding_enabled(), "復号器を作らないこと");

        // KID が一致しない鍵では復号しない
        let wrong_key = ClearKey::new([0x33; 16], CONTENT_KEY);
        let info = extract_video_info(&track, &namespace, &clear_key_catalog(), &[wrong_key])
            .expect("KID が違いも購読対象に残ること")
            .expect("保護された track は購読対象に残ること");
        assert!(info.decryption.is_none(), "KID が違う鍵では復号しないこと");

        // ClearKey 以外の DRM system を宣言するカタログでは復号しない
        let other_system = catalog_with(
            &init,
            vec![protection_entry(CmsfScheme::Cenc, WIDEVINE_SYSTEM_ID)],
        );
        let info = extract_video_info(&track, &namespace, &other_system, &[test_clear_key()])
            .expect("ClearKey 以外でも購読対象に残ること")
            .expect("保護された track は購読対象に残ること");
        assert!(
            info.decryption.is_none(),
            "ClearKey を宣言しないカタログでは復号しないこと"
        );

        // PSSH の Common SystemID をカタログの systemID に書いても ClearKey と判定しない
        let common_system = catalog_with(
            &init,
            vec![protection_entry(CmsfScheme::Cenc, COMMON_SYSTEM_ID)],
        );
        let info = extract_video_info(&track, &namespace, &common_system, &[test_clear_key()])
            .expect("Common SystemID の entry でも購読対象に残ること")
            .expect("保護された track は購読対象に残ること");
        assert!(
            info.decryption.is_none(),
            "PSSH の Common SystemID を ClearKey の根拠にしないこと"
        );

        // cmaf packaging の保護された track も ClearKey で復号して再生する
        let mut cmaf_track = protected_video_track_entry();
        cmaf_track.packaging = MsfPackaging::Cmaf;
        let info = extract_video_info(
            &cmaf_track,
            &namespace,
            &clear_key_catalog(),
            &[test_clear_key()],
        )
        .expect("cmaf の情報を取り出せること")
        .expect("保護された cmaf の track は購読対象に残ること");
        assert!(info.protected, "保護された track であること");
        assert!(
            info.decodable(),
            "cmaf も ClearKey で復号して再生できること"
        );
    }

    /// 保護された cmaf は ClearKey で復号できるときだけ映像トラックとして選ぶこと
    ///
    /// 鍵が無い保護 cmaf は、同じ catalog に別の映像候補があればそちらへ進む必要がある。
    #[test]
    fn protected_cmaf_is_selected_only_when_clear_key_can_decrypt() {
        let namespace = test_namespace("moq-example");
        let (init, _) = protected_video_init();
        let mut catalog = catalog_with(
            &init,
            vec![protection_entry(CmsfScheme::Cenc, CLEAR_KEY_SYSTEM_ID)],
        );
        let mut track = protected_video_track_entry();
        track.packaging = MsfPackaging::Cmaf;
        catalog.tracks.push(track);

        let (info, _) = select_video_info(&catalog, &namespace, &[test_clear_key()]);
        assert!(
            info.expect("鍵がある保護 cmaf は選ぶこと").decodable(),
            "鍵がある保護 cmaf は再生できること"
        );

        let (info, _) = select_video_info(&catalog, &namespace, &[]);
        assert!(
            info.is_none(),
            "鍵が無い保護 cmaf は次の候補が無いため選ばないこと"
        );
    }

    /// `cbcs` の保護された track は復号しないこと
    ///
    /// `cbcs` は constant IV とパターン暗号を使うため、`cenc` の per-sample IV を使う
    /// 復号では扱えない。録画だけを行う。
    #[test]
    fn cbcs_track_is_not_decrypted() {
        let namespace = test_namespace("moq-example");
        let constant_iv = vec![0x55; 16];
        let entry = protected_vp8_sample_entry(
            *b"cbcs",
            tenc_box(0, Some(constant_iv.clone()), Some((1, 9))),
        );
        let infos = vec![SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: Some(constant_iv),
        }];
        let init = protected_video_init_with(&entry, &infos);
        let catalog = catalog_with(
            &init,
            vec![protection_entry(CmsfScheme::Cbcs, CLEAR_KEY_SYSTEM_ID)],
        );
        let track = protected_video_track_entry();
        let info = extract_video_info(&track, &namespace, &catalog, &[test_clear_key()])
            .expect("cbcs の情報を取り出せること")
            .expect("保護された track は購読対象に残ること");
        assert!(info.protected, "保護された track であること");
        assert!(
            info.decryption.is_none(),
            "cbcs は復号せず録画だけを行うこと"
        );
    }

    /// パラメータセットを in-band のみで運ぶ `hev1` を録画だけの購読で起動できること
    ///
    /// `hev1` はパラメータセットを in-band で運べるため、保護された sample entry に
    /// hvcC が無くても仕様に適合する (ISO/IEC 14496-15:2022 §8.4.1)。この入力を購読の
    /// 起動で失敗させず、デコーダを初期化できないため再生だけを見送る。録画は hvcC を
    /// 使わないため続けられる。
    #[test]
    fn protected_hev1_without_hvcc_starts_recording_only() {
        let namespace = test_namespace("moq-example");
        let entry = SampleEntry::Encv(EncvBox {
            visual: visual_fields(64, 48),
            sinf_box: sinf_box(*b"hev1", *b"cenc", tenc_box(8, None, None)),
            unknown_boxes: Vec::new(),
        });
        let init = protected_video_init_with(&entry, &[encrypted_info(vec![1; 8], Vec::new())]);
        let catalog = catalog_with(
            &init,
            vec![protection_entry(CmsfScheme::Cenc, CLEAR_KEY_SYSTEM_ID)],
        );
        // catalog の codec は `frma` の `hev1` と一致させる
        let mut track = protected_video_track_entry();
        track.codec = Some("hev1.1.6.L120.90".to_string());

        // 鍵を渡しても hvcC が無いため復号せず、購読の起動は失敗させない
        let info = extract_video_info(&track, &namespace, &catalog, &[test_clear_key()])
            .expect("hvcC の無い保護された track でも起動を失敗させないこと")
            .expect("録画だけの購読対象に残ること");
        assert!(info.protected, "保護された track であること");
        assert!(
            info.decryption.is_none(),
            "hvcC が無くデコーダを初期化できないため復号しないこと"
        );
        let init = info.init.as_ref().expect("再構成情報を持つこと");
        assert!(
            init.lacks_video_decoder_config(),
            "hvcC を取り出せなかったことを表すこと"
        );
    }

    /// 復号に失敗した track は復号不可として記録され、録画だけを続けること
    ///
    /// 失敗の記録は track ごとに 1 回であり、以後の sample は復号しない。録画には
    /// 暗号化された sample がそのまま残る。
    #[tokio::test(flavor = "multi_thread")]
    async fn decryption_failure_keeps_recording() {
        let (track, payloads, source) = build_protected_video_track();
        // IV のサイズが sample (8 バイト) と食い違う復号状態を作り、復号を失敗させる
        let decryption = test_decryption(16);

        let path = output_path("clearkey-failure");
        std::fs::remove_file(&path).ok();
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                video: Some(VideoSetup {
                    codec: TEST_CODEC.to_string(),
                    fps: 30.0,
                    width: 64,
                    height: 48,
                    sample_entry: Some(track.sample_entry().clone()),
                }),
                audio: None,
                fragmented: true,
                pssh_boxes: Vec::new(),
            },
        )
        .expect("録画を開始できること");
        let recorder_sender = recorder.sender();

        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let display_backlog = std::sync::atomic::AtomicI64::new(0);
        let (termination_tx, mut termination_rx) = tokio::sync::mpsc::channel(1);
        let decode_order = std::sync::Arc::new(tokio::sync::Mutex::new(VideoDecodeOrder::new()));
        let delivery_order =
            std::sync::Arc::new(std::sync::Mutex::new(VideoDeliveryOrder::new(None)));
        let last_received_locations =
            std::sync::Arc::new(std::sync::Mutex::new(LastReceivedLocations::default()));
        let sink = FrameSink {
            frame_tx: &frame_tx,
            display_backlog: &display_backlog,
        };
        let delivery = VideoObjectDelivery {
            video_decode_order: &decode_order,
            video_delivery_order: &delivery_order,
            sink: &sink,
            recorder: Some(&recorder_sender),
            last_received_locations: &last_received_locations,
            termination_tx: &termination_tx,
            track_video_config: None,
        };
        let unsupported = LocmafUnsupportedTrack::new();
        let mut decoder =
            decoder::build_video_decoder(TEST_CODEC).expect("VP8 デコーダを生成できること");
        let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));

        for (index, payload) in payloads.iter().enumerate() {
            let result = deliver_locmaf_video_object(
                Location {
                    group_id: 10,
                    object_id: index as u64,
                },
                None,
                &bytes(payload),
                LocmafVideoReceiver {
                    receiver: &mut receiver,
                    unsupported: &unsupported,
                    decryption: Some(decryption.as_ref()),
                },
                Some(&mut decoder),
                &delivery,
            )
            .await;
            assert_eq!(
                result,
                VideoDelivery::Delivered(0),
                "復号できない sample を送出しないこと"
            );
        }
        assert!(decryption.is_failed(), "復号不可として記録すること");
        // 復号に失敗した track は、以後の stream task もデコーダを作らない
        let setup = MediaTrackSetup::new(
            MsfPackaging::Locmaf,
            Some(Arc::clone(&track)),
            Some(Arc::clone(&decryption)),
        );
        assert!(
            !setup.video_decoding_enabled(),
            "復号に失敗した track は再生しないこと"
        );
        assert!(
            frame_rx.try_iter().next().is_none(),
            "復号できない sample のフレームを送出しないこと"
        );
        assert!(
            termination_rx.try_recv().is_err(),
            "書式違反としてセッション終了を依頼しないこと"
        );

        recorder.finish().expect("録画を確定できること");
        let recorded = crate::locmaf::test_support::read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Video],
            "復号に失敗しても録画を続けること"
        );
        assert_eq!(recorded.samples.len(), 2, "2 sample を録画すること");
        assert_eq!(
            recorded.samples[0].encryption_info.as_ref(),
            Some(&source[0]),
            "録画には暗号化された sample と CENC のメタデータをそのまま渡すこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// sample ごとの KID が `tenc.default_KID` と違う場合は復号しないこと
    ///
    /// `seig` などで sample ごとに鍵を切り替える track は、`--clear-key` で渡された
    /// 1 つの鍵では復号できない。黙って誤った鍵で復号しないよう、復号の対象外にする。
    #[test]
    fn per_sample_kid_is_rejected() {
        let info = SampleEncryptionInfo {
            iv: vec![0x66; 8],
            subsamples: Vec::new(),
            kid: Some([0x77; 16]),
            constant_iv: None,
        };
        let sample = LocmafSample {
            data: vec![0xAA; 16].into(),
            decode_time: 0,
            duration: 960,
            keyframe: true,
            composition_time_offset: None,
            encryption_info: Some(info),
            wall_clock_us: None,
        };
        let error = test_decryption(8)
            .decrypt(&sample)
            .expect_err("sample ごとの KID を持つ sample を復号しないこと");
        assert!(
            error.contains("per-sample KID"),
            "理由が分かるエラーにすること: {error}"
        );
    }

    /// AV1 と VP9 の subsample map でも復号できること
    ///
    /// 復号は `senc` / `saiz` の subsample map だけを使うため codec に依存しない。
    /// `moq-cenc` の AV1 / VP9 の走査で作った map を `moq-cenc` の暗号化に通し、
    /// それを復号すると元のサンプルに戻ることを確かめる。
    #[test]
    fn decrypts_av1_and_vp9_subsamples() {
        let decryption = test_decryption(8);
        // AV1: タイル手前 4 バイトとタイル先頭の端数 4 バイトが clear、16 バイトが protected
        let av1_plaintext: Vec<u8> = (0..40u8).collect();
        let av1_subsamples = [
            Subsample {
                bytes_of_clear_data: 8,
                bytes_of_protected_data: 16,
            },
            Subsample {
                bytes_of_clear_data: 16,
                bytes_of_protected_data: 0,
            },
        ];
        // VP9: uncompressed header 20 バイトの後、34 バイトの clear と 16 バイトの保護
        let vp9_plaintext: Vec<u8> = (0..70u8).collect();
        let vp9_subsamples = [Subsample {
            bytes_of_clear_data: 54,
            bytes_of_protected_data: 16,
        }];
        for (case, plaintext, subsamples) in [
            ("AV1", av1_plaintext.as_slice(), av1_subsamples.as_slice()),
            ("VP9", vp9_plaintext.as_slice(), vp9_subsamples.as_slice()),
        ] {
            let iv = vec![0x5a; 8];
            let encrypted = encrypt_sample_data(&iv, subsamples, plaintext);
            let sample = LocmafSample {
                data: encrypted.into(),
                decode_time: 0,
                duration: 3_000,
                keyframe: true,
                composition_time_offset: None,
                encryption_info: Some(encrypted_info(iv, subsamples.to_vec())),
                wall_clock_us: None,
            };
            let decrypted = decrypt_sample_for_decoder(Some(decryption.as_ref()), &sample)
                .unwrap_or_else(|e| panic!("{case} の sample を復号できること: {e}"))
                .unwrap_or_else(|| panic!("{case} の sample は復号されること"));
            assert_eq!(decrypted, plaintext, "{case}: 復号すると平文に戻ること");
        }
    }

    /// 復号の対象外の sample は復号せず、そのままデコーダへ渡すデータとして扱うこと
    #[test]
    fn unprotected_sample_is_passed_through() {
        let sample = LocmafSample {
            data: b"plaintext".to_vec().into(),
            decode_time: 0,
            duration: 960,
            keyframe: true,
            composition_time_offset: None,
            encryption_info: None,
            wall_clock_us: None,
        };
        assert!(
            decrypt_sample_for_decoder(None, &sample)
                .expect("保護されていない sample はそのまま扱うこと")
                .is_none(),
            "復号しない sample はそのままデコーダへ渡すこと"
        );
    }

    /// cmaf の track-property init でも保護の判定を購読後に正しく行うこと
    ///
    /// draft-ietf-moq-cmsf-02 §3.1 (Initialization data): track-property の CMAF Header は
    /// SUBSCRIBE_OK の Track Property で届くため、保護の判定も購読後に行う。鍵がある保護
    /// track は復号できると判定し、鍵の無い保護 track と `encryptionScheme` を持つ track は
    /// 平文として扱わず購読対象から外す。
    #[test]
    fn cmaf_track_property_protection_is_resolved_after_subscription() {
        let (init, _) = protected_video_init();
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(MsfInitData {
            id: "init".to_string(),
            kind: MsfInitDataKind::TrackProperty,
            data: "0x0D".to_string(),
        });
        catalog.content_protections = vec![protection_entry(CmsfScheme::Cenc, CLEAR_KEY_SYSTEM_ID)];
        let mut track = video_track();
        track.packaging = MsfPackaging::Cmaf;
        track.packaging_metadata = None;
        track.content_protection_ref_ids = Some(vec!["drm".to_string()]);
        let info = extract_video_info(
            &track,
            &test_namespace("moq-example"),
            &catalog,
            &[test_clear_key()],
        )
        .expect("track-property の保護 cmaf を受理すること")
        .expect("initRef が track-property でも購読候補に残ること");
        assert!(
            info.deferred_init.is_some(),
            "購読後に Track Property から初期化すること"
        );
        let deferred = info
            .deferred_init
            .as_ref()
            .expect("deferred_init を持つこと");
        let resolved = resolve_deferred_cmaf_init(
            deferred,
            Some(&init),
            &catalog,
            TrackRole::Video,
            TEST_CODEC,
            &[test_clear_key()],
        )
        .expect("保護された cmaf を鍵で解決できること");
        assert!(
            resolved.protection.protected,
            "保護された cmaf と判定すること"
        );
        assert!(
            resolved.protection.decryption.is_some(),
            "一致する ClearKey があれば復号できること"
        );
        assert!(
            resolve_deferred_cmaf_init(
                deferred,
                Some(&init),
                &catalog,
                TrackRole::Video,
                TEST_CODEC,
                &[],
            )
            .is_none(),
            "鍵の無い保護 cmaf は購読対象から外すこと"
        );

        let mut object_encrypted = track;
        object_encrypted.encryption_scheme = Some("moq-secure-objects".to_string());
        let info = extract_video_info(
            &object_encrypted,
            &test_namespace("moq-example"),
            &catalog,
            &[test_clear_key()],
        )
        .expect("encryptionScheme を持つ track-property cmaf を受理すること")
        .expect("initRef が track-property でも購読候補に残ること");
        let deferred = info
            .deferred_init
            .as_ref()
            .expect("deferred_init を持つこと");
        assert!(
            resolve_deferred_cmaf_init(
                deferred,
                Some(&init),
                &catalog,
                TrackRole::Video,
                TEST_CODEC,
                &[test_clear_key()],
            )
            .is_none(),
            "encryptionScheme を持つ track は平文として扱わず購読対象から外すこと"
        );
    }
}

/// SAP Type timeline track の選択と受信状態のテスト
mod sap_timeline_tests {
    use super::*;
    use shiguredo_moqt::msf::{
        CmsfSapTypeTimelineOutcome, MsfDependency, MsfEventTimeline, encode_event_timeline,
    };

    /// package=eventtimeline、eventType=org.ietf.moq.cmsf.sap、depends=[video] の track を作る
    fn sap_catalog_track(name: &str) -> MsfTrack {
        let mut track = MsfTrack::new(name.to_string(), MsfPackaging::EventTimeline, true);
        track.event_type = Some("org.ietf.moq.cmsf.sap".to_string());
        track.depends = vec![MsfDependency::TrackName("video".to_string())];
        track
    }

    /// 選択した映像 track に対応する SAP Type timeline track を選ぶこと
    #[test]
    fn selects_the_sap_timeline_for_the_selected_video() {
        let mut video = track_with_namespace("av01.0.04M.08", None);
        video.name = "video".to_string();
        video.width = Some(1920);
        video.height = Some(1080);
        let mut timeline = sap_catalog_track("sap-timeline");
        timeline.namespace = Some("moq-example/timeline".to_string());
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(video.clone());
        catalog.tracks.push(timeline);

        let info = extract_video_info_for_test(&video, &test_namespace("moq-example"))
            .expect("映像 track の情報を取り出せること");
        let selected =
            select_sap_timeline_for_video(&catalog, Some(&info), &test_namespace("moq-example"))
                .expect("選択した映像 track に対応する SAP timeline を選ぶこと");
        assert_eq!(selected.track_name, "sap-timeline");
        assert_eq!(
            selected.namespace,
            test_namespace("moq-example/timeline"),
            "timeline track が宣言した namespace を購読に使うこと"
        );
        assert!(
            select_sap_timeline_for_video(&catalog, None, &test_namespace("moq-example")).is_none(),
            "映像 track を選択していない場合は SAP timeline を購読しないこと"
        );
    }

    /// eventType、depends、packaging の不一致や track 不在では SAP timeline を選ばないこと
    #[test]
    fn rejects_sap_timeline_tracks_with_mismatched_event_type_depends_or_packaging() {
        let namespace = test_namespace("moq-example");
        let mut other_event = sap_catalog_track("other-event");
        other_event.event_type = Some("com.example.cue".to_string());
        let mut other_depends = sap_catalog_track("other-depends");
        other_depends.depends = vec![MsfDependency::TrackName("audio".to_string())];
        let mut two_depends = sap_catalog_track("two-depends");
        two_depends.depends = vec![
            MsfDependency::TrackName("video".to_string()),
            MsfDependency::TrackName("audio".to_string()),
        ];
        let mut wrong_packaging = sap_catalog_track("wrong-packaging");
        wrong_packaging.packaging = MsfPackaging::MediaTimeline;
        let mut catalog = MsfCatalog::new();
        for track in [other_event, other_depends, two_depends, wrong_packaging] {
            catalog.tracks.push(track);
        }
        assert!(
            select_sap_timeline_info(&catalog, "video", &namespace).is_none(),
            "条件を満たす SAP timeline だけを選ぶこと"
        );
        assert!(
            select_sap_timeline_info(&MsfCatalog::new(), "video", &namespace).is_none(),
            "SAP timeline track が無いカタログでは選ばないこと"
        );

        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(sap_catalog_track("sap-timeline"));
        assert!(
            select_sap_timeline_info(&catalog, "other-media", &namespace).is_none(),
            "depends の media track 名と一致しない場合は選ばないこと"
        );
        assert!(
            select_sap_timeline_info(&catalog, "video", &namespace).is_some(),
            "一致する SAP timeline を選ぶこと"
        );
    }

    /// 独立 timeline と incremental update を順に適用し、record 列を保持すること
    #[test]
    fn applies_independent_and_incremental_sap_timelines() {
        let mut state = SapTimelineState::new();
        let independent = br#"[{"L":[0,0],"data":[1,0]},{"L":[0,1],"data":[3,1000]}]"#;
        let incremental = br#"[{"L":[1,0],"data":[1,2000]}]"#;

        assert_eq!(
            state
                .apply_object(
                    Location {
                        group_id: 10,
                        object_id: 0,
                    },
                    independent,
                )
                .expect("独立 timeline を適用できること"),
            CmsfSapTypeTimelineOutcome::Replaced,
            "Object ID 0 は独立 timeline として扱うこと"
        );
        assert_eq!(
            state.records().len(),
            2,
            "独立 timeline の 2 record を保持すること"
        );
        assert_eq!(state.records()[0].sap_type, 1);
        assert_eq!(state.records()[1].time_ms, 1000);

        assert_eq!(
            state
                .apply_object(
                    Location {
                        group_id: 10,
                        object_id: 1,
                    },
                    incremental,
                )
                .expect("incremental update を適用できること"),
            CmsfSapTypeTimelineOutcome::IncrementalApplied,
            "Object ID 1 以上は incremental update として扱うこと"
        );
        assert_eq!(
            state.records().len(),
            3,
            "incremental の record を追加すること"
        );
        assert_eq!(state.records()[2].group_id, 1);
        assert_eq!(state.records()[2].time_ms, 2000);
    }

    /// 重複・逆順の Object と不正 payload は状態を変更しないこと
    #[test]
    fn ignores_duplicate_or_out_of_order_objects_and_keeps_state_on_errors() {
        let mut state = SapTimelineState::new();
        let independent = br#"[{"L":[0,0],"data":[1,0]}]"#;
        state
            .apply_object(
                Location {
                    group_id: 10,
                    object_id: 0,
                },
                independent,
            )
            .expect("独立 timeline を適用できること");
        let records = state.records().to_vec();

        assert!(
            matches!(
                state.apply_object(
                    Location {
                        group_id: 10,
                        object_id: 0,
                    },
                    independent,
                ),
                Ok(CmsfSapTypeTimelineOutcome::Ignored(_))
            ),
            "同じ Location の timeline Object は重複として無視すること"
        );
        assert!(
            matches!(
                state.apply_object(
                    Location {
                        group_id: 9,
                        object_id: 0,
                    },
                    independent,
                ),
                Ok(CmsfSapTypeTimelineOutcome::Ignored(_))
            ),
            "適用済みの最新 Group より前の timeline Object は無視すること"
        );
        assert_eq!(
            state.records(),
            records.as_slice(),
            "無視した Object は record 列を変更しないこと"
        );

        assert!(
            state
                .apply_object(
                    Location {
                        group_id: 11,
                        object_id: 0,
                    },
                    b"not json",
                )
                .is_err(),
            "JSON として不正な payload はエラーにすること"
        );
        assert!(
            state
                .apply_object(
                    Location {
                        group_id: 11,
                        object_id: 0,
                    },
                    br#"[{"L":[0,0],"data":[9,0]}]"#,
                )
                .is_err(),
            "SAP type が範囲外の record はエラーにすること"
        );
        assert_eq!(
            state.records(),
            records.as_slice(),
            "解析・検証に失敗した Object は record 列を変更しないこと"
        );

        let replaced = state
            .apply_object(
                Location {
                    group_id: 11,
                    object_id: 0,
                },
                br#"[{"L":[5,0],"data":[1,5000]}]"#,
            )
            .expect("新しい Group の独立 timeline を適用できること");
        assert_eq!(
            replaced,
            CmsfSapTypeTimelineOutcome::Replaced,
            "新しい Group の Object ID 0 は record 列を置き換えること"
        );
        assert_eq!(state.records().len(), 1);
        assert_eq!(state.records()[0].group_id, 5);
    }

    /// MSF_COMPRESSION に従って payload を decode すること
    #[test]
    fn decodes_sap_timeline_payload_with_track_property_compression() {
        let timeline = MsfEventTimeline::decode(br#"[{"L":[0,0],"data":[1,0]}]"#)
            .expect("テスト用の SAP timeline を decode できること");
        let compressed =
            encode_event_timeline(&timeline, MsfCompression::Gzip).expect("gzip にできること");
        let mut state = SapTimelineState::new();
        state.set_compression(Some(MsfCompression::Gzip));
        assert_eq!(
            state
                .apply_object(
                    Location {
                        group_id: 10,
                        object_id: 0,
                    },
                    &compressed,
                )
                .expect("gzip の timeline を適用できること"),
            CmsfSapTypeTimelineOutcome::Replaced
        );
        state.set_compression(None);
        assert!(
            state
                .apply_object(
                    Location {
                        group_id: 10,
                        object_id: 1,
                    },
                    &compressed,
                )
                .is_err(),
            "MSF_COMPRESSION が無い場合は gzip の payload を受理しないこと"
        );
        assert_eq!(
            state.records().len(),
            1,
            "失敗した適用は record を変更しないこと"
        );
    }
}

/// 同じ役割の購読でも alias が違えば別の SubscriptionId を持つこと
#[test]
fn track_subscriptions_same_kind_have_distinct_ids() {
    let mut track_map = HashMap::new();
    let video_a = insert_track_subscription(&mut track_map, 1, TrackKind::Video);
    let video_b = insert_track_subscription(&mut track_map, 2, TrackKind::Video);
    let discard_a = insert_track_subscription(&mut track_map, 3, TrackKind::Discard);
    let discard_b = insert_track_subscription(&mut track_map, 4, TrackKind::Discard);
    assert_ne!(
        video_a, video_b,
        "同じ映像役割でも購読ごとに別 ID であること"
    );
    assert_ne!(
        discard_a, discard_b,
        "同じ Discard 役割の別 alias が別 ID であること"
    );
    assert_eq!(track_map[&1].id, video_a);
    assert_eq!(track_map[&2].id, video_b);
    assert_eq!(track_map[&3].id, discard_a);
    assert_eq!(track_map[&4].id, discard_b);
    assert_eq!(track_map[&3].kind, TrackKind::Discard);
}
