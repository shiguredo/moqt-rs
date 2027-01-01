//! DPoP proof (draft-nandakumar-moq-generic-dpop-proof-00) の property テスト
//!
//! - Authorization Context (actx) のデコードと検証が仕様のモデルと一致すること
//! - DPoP proof の JWT のデコードが、ヘッダとペイロードの内容から導いたモデルと
//!   一致すること
//! - 暗号を必要としない検証 (actx / 鮮度 / リプレイ) がモデルと一致すること
//!
//! 署名の検証は `CoseCrypto` を必要とするため `tests/test_c4m/` 側で固定する。

use std::collections::BTreeMap;

use pbt::common::{sample_bytes, sample_nonempty_bytes, test_runner};
use shiguredo_moqt::c4m::MoqtAction;
use shiguredo_moqt::c4m::cbor;
use shiguredo_moqt::c4m::cbor::Value;
use shiguredo_moqt::c4m::cose::Algorithm;
use shiguredo_moqt::c4m::dpop::{
    AuthorizationContext, CwtAuthorizationContext, CwtDpopProofClaims, CwtDpopProofCodec,
    CwtDpopReplayCache, DPOP_PROOF_JWT_TYPE, DpopError, DpopProof, DpopProofClaims,
    DpopReplayCache, MOQT_AUTHORIZATION_CONTEXT_TYPE,
};
use shiguredo_moqt::c4m::jwt::JwtError;
use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::name;

use super::common::{base64url_encode, json_object, json_string, sample_safe_text};

/// 時刻とウィンドウの境界値 (非有限値を含む)
const TIME_BOUNDARIES: &[f64] = &[
    0.0,
    -0.0,
    1.0,
    -1.0,
    50.0,
    100.0,
    f64::NAN,
    f64::INFINITY,
    f64::NEG_INFINITY,
];

/// Track Namespace を生成する (フィールドは 0 〜 4 個)
fn sample_namespace(ctx: &mut noprop::TestCaseContext) -> TrackNamespace {
    let count = noprop::sample_usize_in(ctx, 0..=4);
    let fields = (0..count)
        .map(|_| sample_nonempty_bytes(ctx, 4))
        .collect::<Vec<Vec<u8>>>();
    TrackNamespace::new(fields).expect("テストフィクスチャの前提条件を満たす")
}

/// actx の生成結果と、その検証に使うモデル
#[derive(Debug, Clone)]
struct GeneratedContext {
    /// actx の JSON
    text: String,
    /// `type` (コンテキスト種別)
    context_type: String,
    /// `action` (アクションコード)
    action_value: String,
    /// `tns` (Track Namespace を表す)
    tns_value: String,
    /// `tn` (Track Name を表す)
    tn_value: Option<String>,
    /// `resource` (対象リソース)
    resource: Option<String>,
    /// `resource` に含めた重複パラメータのモデル上の分類
    resource_duplicate: ResourceDuplicateModel,
    /// 重複メンバーを含むかどうか
    duplicate: bool,
}

/// resource 検証の action の分類 (モデル側)
///
/// draft-ietf-moq-c4m-01 §3.1.3 は action ごとに resource の形を定める。接続確立は
/// `moqt://<relay-endpoint>`、namespace 操作は `moqt://<relay-endpoint>?tns=<namespace>`、
/// track 操作は `moqt://<relay-endpoint>?tns=<namespace>&tn=<track>` である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceModelKind {
    /// SETUP。クエリを持たない形式だけを整合とする
    Setup,
    /// namespace 操作。`tns` を必須とし、actx に `tn` がありクエリにも `tn` が
    /// ある場合だけ比較する
    Namespace,
    /// track 操作。`tns` を必須とし、actx に `tn` があれば `tn` も必須とする
    Track,
}

/// action を resource 検証の分類へ変換するモデル (draft-ietf-moq-c4m-01 §3.1.3)
fn resource_model_kind(action: MoqtAction) -> ResourceModelKind {
    match action {
        MoqtAction::Setup => ResourceModelKind::Setup,
        MoqtAction::PublishNamespace
        | MoqtAction::SubscribeNamespace
        | MoqtAction::SubscribeTracks => ResourceModelKind::Namespace,
        MoqtAction::Subscribe
        | MoqtAction::RequestUpdate
        | MoqtAction::Publish
        | MoqtAction::Fetch
        | MoqtAction::TrackStatus => ResourceModelKind::Track,
    }
}

/// §3.1.3 の resource 形式として読んだ `moqt://<relay-endpoint>` の後続部分
#[derive(Debug, Clone, Copy)]
enum ResourceForm<'a> {
    /// クエリを持たない。接続確立の resource だけがこの形を取る
    WithoutQuery,
    /// `?` に続くクエリを持つ。namespace / track 操作の resource
    WithQuery(&'a str),
}

/// resource を §3.1.3 の `moqt://<relay-endpoint>[?<query>]` として読むモデル
///
/// §3.1.3 は resource を小文字の `moqt://` で始まる URI として定義する。
/// `<relay-endpoint>` は空でなく、URI の区切り (`/` `?` `#`)、userinfo (`@`)、
/// 空白、制御文字を含まないものとする。パーセントエンコーディングは解釈しない。
fn parse_resource_form(resource: &str) -> Option<ResourceForm<'_>> {
    let rest = resource.strip_prefix("moqt://")?;
    let (authority, query) = match rest.split_once('?') {
        Some((authority, query)) => (authority, Some(query)),
        None => (rest, None),
    };
    let authority_is_valid = !authority.is_empty()
        && !authority.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '#' | '/' | '@' | '?')
        });
    if !authority_is_valid {
        return None;
    }
    Some(match query {
        Some(query) => ResourceForm::WithQuery(query),
        None => ResourceForm::WithoutQuery,
    })
}

/// クエリから指定した名前のパラメータ値をすべて取り出すモデル
///
/// §3.1.3 はクエリを `tns=<namespace>` と `&` 区切りの `tn=<track>` として示す。
/// 名前と値はパーセントデコードせず、文字列のまま比較する。`=` を含まない
/// パラメータは名前と値の組として解釈しない。
fn query_parameter_values<'a>(query: &'a str, name: &str) -> Vec<&'a str> {
    query
        .split('&')
        .filter_map(|parameter| {
            let (parameter_name, value) = parameter.split_once('=')?;
            (parameter_name == name).then_some(value)
        })
        .collect()
}

/// 各クエリパラメータのすべての値が期待値と一致するかを返すモデル
///
/// §3.1.2 は resource の `tns` / `tn` が actx の対応フィールドと整合することを MUST
/// とする。重複したパラメータの意味を仕様は明示していないため、出現するすべての値が
/// 一致する場合だけ整合とする保守的な解釈を採る。値が 1 つも無い場合は整合しない。
fn resource_parameter_matches(values: &[&str], expected: &str) -> bool {
    !values.is_empty() && values.iter().all(|value| *value == expected)
}

/// 仕様 (draft-ietf-moq-c4m-01 §3.1.2 / §3.1.3) の規則で `resource` の整合を判定するモデル
///
/// - SETUP: クエリを持たない `moqt://<relay-endpoint>` だけを整合とする。`tns` / `tn`
///   は比較しない (§3.1.3 の接続確立用 resource はクエリを持たない)
/// - namespace 操作: クエリのすべての `tns` が actx の `tns` と一致することを要求する。
///   actx に `tn` があり、クエリにも `tn` がある場合だけ、すべての `tn` の一致を要求する
///   (§3.1.3 の namespace 用 resource は `tn` を持たない)
/// - track 操作: クエリのすべての `tns` の一致を要求し、actx に `tn` がある場合は
///   クエリのすべての `tn` の一致も要求する
///
/// `resource` が無い場合は任意のため整合とする。パーセントエンコーディングは解釈しない。
fn resource_consistent(
    action: MoqtAction,
    resource: &Option<String>,
    tns: &str,
    tn: &Option<String>,
) -> bool {
    let Some(resource) = resource else {
        return true;
    };
    let Some(form) = parse_resource_form(resource) else {
        return false;
    };

    match resource_model_kind(action) {
        ResourceModelKind::Setup => matches!(form, ResourceForm::WithoutQuery),
        ResourceModelKind::Namespace => {
            let ResourceForm::WithQuery(query) = form else {
                return false;
            };
            if !resource_parameter_matches(&query_parameter_values(query, "tns"), tns) {
                return false;
            }
            let Some(tn) = tn else {
                return true;
            };
            // §3.1.3 の namespace 用 resource は tn を持たない。actx に tn があり
            // クエリにも tn がある場合だけ §3.1.2 の一致要求を適用する
            let tn_values = query_parameter_values(query, "tn");
            tn_values.is_empty() || resource_parameter_matches(&tn_values, tn)
        }
        ResourceModelKind::Track => {
            let ResourceForm::WithQuery(query) = form else {
                return false;
            };
            if !resource_parameter_matches(&query_parameter_values(query, "tns"), tns) {
                return false;
            }
            let Some(tn) = tn else {
                return true;
            };
            // track 用 resource は tn を持つ。actx に tn がある場合は必須であり、
            // クエリに tn が無い場合も整合しない
            resource_parameter_matches(&query_parameter_values(query, "tn"), tn)
        }
    }
}

/// resource に含めた重複パラメータのモデル上の分類
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceDuplicateModel {
    /// 比較対象のパラメータに重複が無い
    None,
    /// 比較対象のパラメータに同じ値の重複がある (すべて一致するため整合)
    SameValue,
    /// 比較対象のパラメータに異なる値の重複がある (一致しないため不整合)
    DifferentValue,
}

/// resource の生成結果
///
/// `duplicate` は、生成した resource がモデルのどの重複分岐を踏むかを表す。
struct GeneratedResource {
    /// 生成した resource。`None` は resource を省略する
    resource: Option<String>,
    /// 比較対象の重複パラメータの分類
    duplicate: ResourceDuplicateModel,
}

impl GeneratedResource {
    /// 重複の無い resource を作る
    fn new(resource: String) -> Self {
        Self {
            resource: Some(resource),
            duplicate: ResourceDuplicateModel::None,
        }
    }

    /// 比較対象のパラメータに同じ値の重複を持つ resource を作る
    fn same_value_duplicate(resource: String) -> Self {
        Self {
            resource: Some(resource),
            duplicate: ResourceDuplicateModel::SameValue,
        }
    }

    /// 比較対象のパラメータに異なる値の重複を持つ resource を作る
    fn different_value_duplicate(resource: String) -> Self {
        Self {
            resource: Some(resource),
            duplicate: ResourceDuplicateModel::DifferentValue,
        }
    }

    /// resource を省略する
    fn absent() -> Self {
        Self {
            resource: None,
            duplicate: ResourceDuplicateModel::None,
        }
    }
}

/// 文字列と確実に異なる文字列を作る (重複の「異なる値」生成用)
fn different_text(value: &str) -> String {
    format!("{value}x")
}

/// §3.1.3 の形式に合わない resource を生成する
///
/// scheme の不一致、空の authority、パス、フラグメント、userinfo、空白、制御文字を
/// 混ぜる。クエリを付けてもこれらの誤りは解消しない。
fn sample_invalid_resource(ctx: &mut noprop::TestCaseContext) -> String {
    let base = noprop::sample_choice(
        ctx,
        &[
            String::from("https://relay.example"),
            String::from("MOQT://relay.example"),
            String::from("moqt://"),
            String::from("moqt://relay.example/path"),
            String::from("moqt://relay.example#fragment"),
            String::from("moqt://user@relay.example"),
            String::from("moqt://relay example"),
            String::from("moqt://relay.example\u{7f}"),
        ],
    );
    if noprop::sample_bool(ctx) {
        format!("{base}?tns=example&tn=track")
    } else {
        base
    }
}

/// SETUP の resource として不正な形式を生成する
///
/// §3.1.3 の接続確立用 resource はクエリを持たない。scheme の不一致、空の authority、
/// クエリ、フラグメント、パス、userinfo、空白、制御文字を混ぜる。
fn sample_invalid_setup_resource(ctx: &mut noprop::TestCaseContext) -> String {
    // `sample_choice` の引数を組み立てる前に乱数を使う (借用の衝突を避ける)
    let garbage = sample_safe_text(ctx, 12);
    noprop::sample_choice(
        ctx,
        &[
            String::from("https://relay.example"),
            String::from("MOQT://relay.example"),
            String::from("moqt://"),
            String::from("moqt://relay.example?tns=example.2ecom"),
            String::from("moqt://relay.example#fragment"),
            String::from("moqt://relay.example/path"),
            String::from("moqt://user@relay.example"),
            String::from("moqt://relay example"),
            String::from("moqt://relay.example\u{7f}"),
            garbage,
        ],
    )
}

/// namespace 操作の resource を生成する
///
/// §3.1.3 の `moqt://<relay-endpoint>?tns=<namespace>` を基本に、同じ値 / 異なる値の
/// 重複、追加パラメータ、`tn` の有無、パラメータの欠落、不正な形式を生成する。
fn sample_namespace_resource(
    ctx: &mut noprop::TestCaseContext,
    tns: &str,
    tn: Option<&str>,
) -> GeneratedResource {
    let different_tns = different_text(tns);
    let any_tn = tn.map_or_else(|| sample_safe_text(ctx, 8), String::from);
    let different_tn = tn.map_or_else(|| sample_safe_text(ctx, 8), different_text);
    let endpoint = "moqt://relay.example";
    match noprop::sample_weighted_index(ctx, &[4, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1]) {
        // §3.1.3 の namespace 形式。actx の tn は比較しない
        0 => GeneratedResource::new(format!("{endpoint}?tns={tns}")),
        // 追加パラメータと順序が違うだけの形式
        1 => GeneratedResource::new(format!("{endpoint}?extra=1&tns={tns}")),
        // 同じ値の重複した tns はすべて一致するため整合する
        2 => GeneratedResource::same_value_duplicate(format!("{endpoint}?tns={tns}&tns={tns}")),
        // actx とクエリの両方に tn がある場合は比較する
        3 => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={any_tn}")),
        // 異なる値の重複した tns。後ろの値だけが一致する
        4 => GeneratedResource::different_value_duplicate(format!(
            "{endpoint}?tns={different_tns}&tns={tns}"
        )),
        // 異なる値の重複した tns。前の値だけが一致する
        5 => GeneratedResource::different_value_duplicate(format!(
            "{endpoint}?tns={tns}&tns={different_tns}"
        )),
        // tns が無いため actx の tns と一致しない
        6 => GeneratedResource::new(format!("{endpoint}?tn={any_tn}")),
        // クエリが無いため tns が無い
        7 => GeneratedResource::new(String::from(endpoint)),
        // 同じ値の重複した tn は、actx に tn がある場合だけ比較される
        8 => match tn {
            Some(tn) => GeneratedResource::same_value_duplicate(format!(
                "{endpoint}?tns={tns}&tn={tn}&tn={tn}"
            )),
            None => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={any_tn}")),
        },
        // 異なる値の重複した tn。後ろの値だけが actx と一致する
        9 => match tn {
            Some(tn) => GeneratedResource::different_value_duplicate(format!(
                "{endpoint}?tns={tns}&tn={different_tn}&tn={tn}"
            )),
            // actx に tn が無い場合は tn を比較しないため整合する
            None => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={any_tn}")),
        },
        // actx に tn がある場合の tn の不一致
        10 => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={different_tn}")),
        // §3.1.3 の形式に合わない resource
        _ => GeneratedResource::new(sample_invalid_resource(ctx)),
    }
}

/// track 操作の resource を生成する
///
/// §3.1.3 の `moqt://<relay-endpoint>?tns=<namespace>&tn=<track>` を基本に、同じ値 /
/// 異なる値の重複、追加パラメータ、パラメータの欠落、不正な形式を生成する。
fn sample_track_resource(
    ctx: &mut noprop::TestCaseContext,
    tns: &str,
    tn: Option<&str>,
) -> GeneratedResource {
    let different_tns = different_text(tns);
    let any_tn = tn.map_or_else(|| sample_safe_text(ctx, 8), String::from);
    let different_tn = tn.map_or_else(|| sample_safe_text(ctx, 8), different_text);
    let endpoint = "moqt://relay.example";
    match noprop::sample_weighted_index(ctx, &[4, 2, 2, 2, 2, 2, 1, 2, 2, 1, 1]) {
        // §3.1.3 の track 形式
        0 => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={any_tn}")),
        // 追加パラメータと順序が違うだけの形式
        1 => GeneratedResource::new(format!("{endpoint}?extra=1&tn={any_tn}&tns={tns}")),
        // 同じ値の重複した tns はすべて一致するため整合する
        2 => GeneratedResource::same_value_duplicate(format!(
            "{endpoint}?tns={tns}&tns={tns}&tn={any_tn}"
        )),
        // 同じ値の重複した tn は、actx に tn がある場合だけ比較される
        3 => match tn {
            Some(tn) => GeneratedResource::same_value_duplicate(format!(
                "{endpoint}?tns={tns}&tn={tn}&tn={tn}"
            )),
            None => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={any_tn}")),
        },
        // 異なる値の重複した tns。後ろの値だけが一致する
        4 => GeneratedResource::different_value_duplicate(format!(
            "{endpoint}?tns={different_tns}&tns={tns}&tn={any_tn}"
        )),
        // 異なる値の重複した tn。後ろの値だけが actx と一致する
        5 => match tn {
            Some(tn) => GeneratedResource::different_value_duplicate(format!(
                "{endpoint}?tns={tns}&tn={different_tn}&tn={tn}"
            )),
            // actx に tn が無い場合は tn を比較しないため整合する
            None => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={any_tn}")),
        },
        // actx に tn がある場合、クエリに tn が無いと整合しない
        6 => GeneratedResource::new(format!("{endpoint}?tns={tns}")),
        // tns が無いため actx の tns と一致しない
        7 => GeneratedResource::new(format!("{endpoint}?tn={any_tn}")),
        // tns の不一致
        8 => GeneratedResource::new(format!("{endpoint}?tns={different_tns}&tn={any_tn}")),
        // actx に tn がある場合の tn の不一致
        9 => GeneratedResource::new(format!("{endpoint}?tns={tns}&tn={different_tn}")),
        // §3.1.3 の形式に合わない resource
        _ => GeneratedResource::new(sample_invalid_resource(ctx)),
    }
}

/// actx の値を生成する
///
/// `serialized_tns` / `serialized_tn` は対象の Full Track Name の正規シリアライズで、
/// 一致する値と一致しない値の両方を生成する。
fn sample_authorization_context(
    ctx: &mut noprop::TestCaseContext,
    action: MoqtAction,
    serialized_tns: &str,
    serialized_tn: &str,
) -> GeneratedContext {
    // 3/4 の確率で対象と一致する値を作り、許可と拒否の両方の経路を踏む
    let context_type = if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
        String::from(MOQT_AUTHORIZATION_CONTEXT_TYPE)
    } else {
        sample_safe_text(ctx, 6)
    };
    // 旧 JWT 形式の文字列を持つアクションは 3/4 の確率で一致させる。
    // SUBSCRIBE_TRACKS は旧形式に対応する文字列が無いため、必ず不一致になる値を選ぶ
    let action_value = match action.authorization_context() {
        Some(context) if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) => {
            String::from(context)
        }
        _ => sample_safe_text(ctx, 6),
    };
    let tns_value = if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
        String::from(serialized_tns)
    } else {
        sample_safe_text(ctx, 8)
    };
    let tn_value = match noprop::sample_weighted_index(ctx, &[3, 2, 1]) {
        0 => Some(String::from(serialized_tn)),
        1 => Some(sample_safe_text(ctx, 8)),
        _ => None,
    };
    // action に応じた resource の形式と、整合する / しないケースを生成する。
    // SETUP の resource はクエリを持たない形式だけを受理する
    let generated_resource = match resource_model_kind(action) {
        ResourceModelKind::Setup => match noprop::sample_weighted_index(ctx, &[2, 1, 4]) {
            // §3.1.3 の SETUP 用 resource。tns / tn は比較しない
            0 => GeneratedResource::new(String::from("moqt://relay.example")),
            // resource は任意
            1 => GeneratedResource::absent(),
            // SETUP の resource として不正な形式。クエリ付きの resource を主に生成する
            _ => {
                if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
                    GeneratedResource::new(String::from("moqt://relay.example?tns=example.2ecom"))
                } else {
                    GeneratedResource::new(sample_invalid_setup_resource(ctx))
                }
            }
        },
        ResourceModelKind::Namespace => {
            sample_namespace_resource(ctx, &tns_value, tn_value.as_deref())
        }
        ResourceModelKind::Track => sample_track_resource(ctx, &tns_value, tn_value.as_deref()),
    };
    let resource = generated_resource.resource;
    let resource_duplicate = generated_resource.duplicate;
    // 重複メンバーはデコード自体を失敗させる
    let duplicate = noprop::sample_ratio(ctx, noprop::Ratio::one_nth(8));
    let mut members = vec![
        ("type", json_string(&context_type)),
        ("action", json_string(&action_value)),
        ("tns", json_string(&tns_value)),
    ];
    if let Some(tn) = &tn_value {
        members.push(("tn", json_string(tn)));
    }
    if let Some(resource) = &resource {
        members.push(("resource", json_string(resource)));
    }
    if duplicate {
        members.push(("action", json_string(&action_value)));
    }
    GeneratedContext {
        text: json_object(&members),
        context_type,
        action_value,
        tns_value,
        tn_value,
        resource,
        resource_duplicate,
        duplicate,
    }
}

/// `verify_authorization_context` の判定を仕様から導くモデル
///
/// 検証の順序 (type / action / resource / target) も実装と同じにする。SETUP では
/// target を比較せず、actx の `tn` の存在だけを要求する。
fn expected_authorization_context_error(
    context: &GeneratedContext,
    action: MoqtAction,
    namespace: &TrackNamespace,
    track: &[u8],
) -> Option<DpopError> {
    if context.context_type != MOQT_AUTHORIZATION_CONTEXT_TYPE {
        return Some(DpopError::ContextTypeMismatch);
    }
    if Some(context.action_value.as_str()) != action.authorization_context() {
        return Some(DpopError::ActionMismatch);
    }
    if !resource_consistent(
        action,
        &context.resource,
        &context.tns_value,
        &context.tn_value,
    ) {
        return Some(DpopError::ResourceInconsistent);
    }
    // SETUP には track が無いため target と比較しない。actx の `tn` だけを必須とする
    if action == MoqtAction::Setup {
        return if context.tn_value.is_some() {
            None
        } else {
            Some(DpopError::MissingTrackName)
        };
    }
    if context.tns_value != name::serialize_namespace(namespace) {
        return Some(DpopError::TargetMismatch);
    }
    let Some(tn) = &context.tn_value else {
        return Some(DpopError::MissingTrackName);
    };
    if *tn != name::serialize_track_name(track) {
        return Some(DpopError::TargetMismatch);
    }
    None
}

/// 有限な `iat` の JSON 表現を生成する
///
/// `format!("{value}")` は有限値なら JSON の数値として妥当な 10 進表現を返し、
/// パースすると元の値に戻る。
fn sample_iat_text(ctx: &mut noprop::TestCaseContext) -> String {
    let value = noprop::sample_with_boundaries(
        ctx,
        &[0.0, -0.0, 1.0, -1.0, 1_700_000_000.0, 1e-9, 1e15],
        noprop::Ratio::one_nth(4),
        |ctx| noprop::sample_f64_in(ctx, -1.0e12, 1.0e12),
    );
    format!("{value}")
}

/// proof のヘッダに埋め込む Ed25519 の JWK の JSON
fn ed25519_jwk_json(x: &str) -> String {
    json_object(&[
        ("kty", json_string("OKP")),
        ("crv", json_string("Ed25519")),
        ("x", json_string(x)),
    ])
}

/// JWS compact (RFC 7515 §7.1) を組み立てる
fn build_compact(header_json: &str, payload_json: &str, signature: &[u8]) -> String {
    format!(
        "{}.{}.{}",
        base64url_encode(header_json.as_bytes()),
        base64url_encode(payload_json.as_bytes()),
        base64url_encode(signature)
    )
}

/// デコードに成功する DPoP proof を組み立てる
fn build_valid_proof(jti: &str, iat_text: &str, actx_json: &str, signature: &[u8]) -> String {
    let header = json_object(&[
        ("typ", json_string(DPOP_PROOF_JWT_TYPE)),
        ("alg", json_string(Algorithm::Es256.jose_name())),
        (
            "jwk",
            ed25519_jwk_json(&base64url_encode(&proof_key_bytes())),
        ),
    ]);
    let payload = json_object(&[
        ("jti", json_string(jti)),
        ("iat", String::from(iat_text)),
        ("actx", String::from(actx_json)),
    ]);
    build_compact(&header, &payload, signature)
}

/// proof の JWK に埋め込む固定の公開鍵バイト列
fn proof_key_bytes() -> Vec<u8> {
    b"property-test-key".to_vec()
}

/// actx のデコードと 4 つの検証が仕様のモデルと一致する
#[test]
fn authorization_context_matches_model() -> noprop::TestResult {
    let decoded_seen = std::cell::Cell::new(0usize);
    let duplicate_seen = std::cell::Cell::new(0usize);
    let type_mismatch_seen = std::cell::Cell::new(0usize);
    let action_mismatch_seen = std::cell::Cell::new(0usize);
    let target_ok_seen = std::cell::Cell::new(0usize);
    let target_mismatch_seen = std::cell::Cell::new(0usize);
    let missing_track_name_seen = std::cell::Cell::new(0usize);
    let resource_ok_seen = std::cell::Cell::new(0usize);
    let resource_error_seen = std::cell::Cell::new(0usize);
    let same_value_duplicate_seen = std::cell::Cell::new(0usize);
    let different_value_duplicate_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let namespace = sample_namespace(ctx);
        let track = sample_bytes(ctx, 8);
        let action = MoqtAction::ALL[noprop::sample_usize_in(ctx, 0..MoqtAction::ALL.len())];
        let generated = sample_authorization_context(
            ctx,
            action,
            &name::serialize_namespace(&namespace),
            &name::serialize_track_name(&track),
        );

        let context = match AuthorizationContext::decode(&generated.text) {
            Ok(context) => {
                decoded_seen.set(decoded_seen.get() + 1);
                context
            }
            Err(error) => {
                // 重複メンバーだけがデコードを失敗させる
                assert!(generated.duplicate, "デコードに失敗した: {error}");
                assert_eq!(error, DpopError::DuplicateMember(String::from("action")));
                duplicate_seen.set(duplicate_seen.get() + 1);
                return Ok(());
            }
        };
        assert!(!generated.duplicate, "重複メンバーが受理された");

        // 型付きフィールドの取り出しが入力と一致する
        assert_eq!(context.context_type, generated.context_type);
        assert_eq!(context.action, generated.action_value);
        assert_eq!(context.track_namespace, generated.tns_value);
        assert_eq!(context.track_name, generated.tn_value);
        assert_eq!(context.resource, generated.resource);
        assert_eq!(context.raw, generated.text);

        // 検証の判定をモデルと比較する
        let expected_type = if generated.context_type == MOQT_AUTHORIZATION_CONTEXT_TYPE {
            Ok(())
        } else {
            Err(DpopError::ContextTypeMismatch)
        };
        assert_eq!(
            context.verify_context_type(MOQT_AUTHORIZATION_CONTEXT_TYPE),
            expected_type,
            "type の検証がモデルと一致しない: generated={generated:?}"
        );

        let expected_action =
            if Some(generated.action_value.as_str()) == action.authorization_context() {
                Ok(())
            } else {
                Err(DpopError::ActionMismatch)
            };
        assert_eq!(
            context.verify_action(action),
            expected_action,
            "action の検証がモデルと一致しない: generated={generated:?} action={action:?}"
        );

        let serialized_tns = name::serialize_namespace(&namespace);
        let serialized_tn = name::serialize_track_name(&track);
        let expected_target = if generated.tns_value != serialized_tns {
            Err(DpopError::TargetMismatch)
        } else if generated.tn_value.is_none() {
            Err(DpopError::MissingTrackName)
        } else if generated.tn_value.as_deref() != Some(serialized_tn.as_str()) {
            Err(DpopError::TargetMismatch)
        } else {
            Ok(())
        };
        assert_eq!(
            context.verify_target(&namespace, &track),
            expected_target,
            "target の検証がモデルと一致しない: generated={generated:?}"
        );

        let expected_resource = if resource_consistent(
            action,
            &generated.resource,
            &generated.tns_value,
            &generated.tn_value,
        ) {
            Ok(())
        } else {
            Err(DpopError::ResourceInconsistent)
        };
        assert_eq!(
            context.verify_resource_consistency(action),
            expected_resource,
            "resource の検証がモデルと一致しない: generated={generated:?} action={action:?}"
        );

        // 重複したパラメータのモデル分岐を踏み、判定が分岐と対応することを確認する。
        // 同じ値の重複はすべて一致するため整合し、異なる値の重複は 1 つでも一致しない
        // 値があれば不整合になる (§3.1.2 の整合要求の保守的な解釈)
        match generated.resource_duplicate {
            ResourceDuplicateModel::None => {}
            ResourceDuplicateModel::SameValue => {
                assert_eq!(
                    expected_resource,
                    Ok(()),
                    "同じ値の重複を不整合と判定した: generated={generated:?} action={action:?}"
                );
                same_value_duplicate_seen.set(same_value_duplicate_seen.get() + 1);
            }
            ResourceDuplicateModel::DifferentValue => {
                assert_eq!(
                    expected_resource,
                    Err(DpopError::ResourceInconsistent),
                    "異なる値の重複を整合と判定した: generated={generated:?} action={action:?}"
                );
                different_value_duplicate_seen.set(different_value_duplicate_seen.get() + 1);
            }
        }

        // 到達した分岐を数える
        if expected_type.is_err() {
            type_mismatch_seen.set(type_mismatch_seen.get() + 1);
        }
        if expected_action.is_err() {
            action_mismatch_seen.set(action_mismatch_seen.get() + 1);
        }
        match expected_target {
            Ok(()) => target_ok_seen.set(target_ok_seen.get() + 1),
            Err(DpopError::MissingTrackName) => {
                missing_track_name_seen.set(missing_track_name_seen.get() + 1);
            }
            Err(_) => target_mismatch_seen.set(target_mismatch_seen.get() + 1),
        }
        if expected_resource.is_err() {
            resource_error_seen.set(resource_error_seen.get() + 1);
        } else {
            resource_ok_seen.set(resource_ok_seen.get() + 1);
        }
        Ok(())
    })?;
    assert!(
        decoded_seen.get() > 0,
        "actx をデコードできたケースが生成されなかった\n{runner}"
    );
    assert!(
        duplicate_seen.get() > 0,
        "重複メンバーのケースが生成されなかった\n{runner}"
    );
    assert!(
        type_mismatch_seen.get() > 0,
        "type が一致しないケースが生成されなかった\n{runner}"
    );
    assert!(
        action_mismatch_seen.get() > 0,
        "action が一致しないケースが生成されなかった\n{runner}"
    );
    assert!(
        target_ok_seen.get() > 0,
        "target が一致するケースが生成されなかった\n{runner}"
    );
    assert!(
        target_mismatch_seen.get() > 0,
        "target が一致しないケースが生成されなかった\n{runner}"
    );
    assert!(
        missing_track_name_seen.get() > 0,
        "tn が無いケースが生成されなかった\n{runner}"
    );
    assert!(
        resource_ok_seen.get() > 0,
        "resource が整合するケースが生成されなかった\n{runner}"
    );
    assert!(
        resource_error_seen.get() > 0,
        "resource が整合しないケースが生成されなかった\n{runner}"
    );
    assert!(
        same_value_duplicate_seen.get() > 0,
        "同じ値の重複したパラメータのケースが生成されなかった\n{runner}"
    );
    assert!(
        different_value_duplicate_seen.get() > 0,
        "異なる値の重複したパラメータのケースが生成されなかった\n{runner}"
    );
    Ok(())
}

/// クレームのデコードがペイロードの JSON と一致する
#[test]
fn claims_decode_matches_json() -> noprop::TestResult {
    let decoded_seen = std::cell::Cell::new(0usize);
    let duplicate_seen = std::cell::Cell::new(0usize);
    let context_duplicate_seen = std::cell::Cell::new(0usize);
    let with_ath_seen = std::cell::Cell::new(0usize);
    let with_nonce_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let namespace = sample_namespace(ctx);
        let track = sample_bytes(ctx, 8);
        let action = MoqtAction::ALL[noprop::sample_usize_in(ctx, 0..MoqtAction::ALL.len())];
        let generated = sample_authorization_context(
            ctx,
            action,
            &name::serialize_namespace(&namespace),
            &name::serialize_track_name(&track),
        );
        let jti = sample_safe_text(ctx, 8);
        let iat_text = sample_iat_text(ctx);
        let ath = noprop::sample_bool(ctx).then(|| base64url_encode(&sample_bytes(ctx, 8)));
        let nonce = noprop::sample_bool(ctx).then(|| sample_safe_text(ctx, 8));
        // 重複メンバーはデコード自体を失敗させる
        let duplicate = noprop::sample_ratio(ctx, noprop::Ratio::one_nth(8));
        let mut members = vec![
            ("jti", json_string(&jti)),
            ("iat", iat_text.clone()),
            ("actx", generated.text.clone()),
        ];
        if let Some(ath) = &ath {
            members.push(("ath", json_string(ath)));
        }
        if let Some(nonce) = &nonce {
            members.push(("nonce", json_string(nonce)));
        }
        if duplicate {
            members.push(("jti", json_string(&jti)));
        }
        let text = json_object(&members);

        // ペイロードの重複が先に検査され、次に actx の重複が検査される
        let expected_error = if duplicate {
            Some(DpopError::DuplicateMember(String::from("jti")))
        } else if generated.duplicate {
            Some(DpopError::DuplicateMember(String::from("action")))
        } else {
            None
        };
        match DpopProofClaims::decode(&text) {
            Ok(claims) => {
                decoded_seen.set(decoded_seen.get() + 1);
                assert_eq!(expected_error, None, "重複メンバーが受理された");
                assert_eq!(claims.jti, jti);
                assert_eq!(
                    claims.issued_at,
                    iat_text
                        .parse::<f64>()
                        .expect("有限値の 10 進表現をパースできる"),
                    "iat が一致しない"
                );
                assert_eq!(claims.authorization_context.raw, generated.text);
                assert_eq!(
                    claims.authorization_context.context_type,
                    generated.context_type
                );
                assert_eq!(claims.authorization_context.action, generated.action_value);
                assert_eq!(
                    claims.authorization_context.track_namespace,
                    generated.tns_value
                );
                assert_eq!(claims.authorization_context.track_name, generated.tn_value);
                assert_eq!(claims.authorization_context.resource, generated.resource);
                assert_eq!(claims.access_token_hash, ath);
                assert_eq!(claims.nonce, nonce);
                if ath.is_some() {
                    with_ath_seen.set(with_ath_seen.get() + 1);
                }
                if nonce.is_some() {
                    with_nonce_seen.set(with_nonce_seen.get() + 1);
                }
            }
            Err(error) => {
                assert_eq!(
                    Some(error.clone()),
                    expected_error,
                    "デコードエラーがモデルと一致しない: text={text}"
                );
                if duplicate {
                    duplicate_seen.set(duplicate_seen.get() + 1);
                }
                if generated.duplicate {
                    context_duplicate_seen.set(context_duplicate_seen.get() + 1);
                }
            }
        }
        Ok(())
    })?;
    assert!(
        decoded_seen.get() > 0,
        "クレームをデコードできたケースが生成されなかった\n{runner}"
    );
    assert!(
        duplicate_seen.get() > 0,
        "重複メンバーのケースが生成されなかった\n{runner}"
    );
    assert!(
        with_ath_seen.get() > 0,
        "ath 付きのケースが生成されなかった\n{runner}"
    );
    assert!(
        with_nonce_seen.get() > 0,
        "nonce 付きのケースが生成されなかった\n{runner}"
    );
    assert!(
        context_duplicate_seen.get() > 0,
        "actx の重複メンバーのケースが生成されなかった\n{runner}"
    );
    Ok(())
}

/// proof のデコード結果のモデル
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProofDecodeModel {
    /// デコードに成功する
    Ok,
    /// `typ` が "dpop-proof+jwt" ではない
    InvalidType,
    /// 対称鍵 (MAC) アルゴリズムである
    UnsupportedAlgorithm,
    /// `jwk` ヘッダが無い
    MissingJwk,
    /// `jwk` が JWK としてデコードできない
    InvalidJwk,
    /// JWS のヘッダとしてデコードできない (未知の `alg` など)
    InvalidJws,
    /// actx に重複メンバーがある
    DuplicateActx,
}

/// proof のデコードがヘッダとペイロードの内容から導いたモデルと一致する
#[test]
fn proof_decode_matches_model() -> noprop::TestResult {
    let ok_seen = std::cell::Cell::new(0usize);
    let invalid_type_seen = std::cell::Cell::new(0usize);
    let unsupported_algorithm_seen = std::cell::Cell::new(0usize);
    let missing_jwk_seen = std::cell::Cell::new(0usize);
    let invalid_jwk_seen = std::cell::Cell::new(0usize);
    let invalid_jws_seen = std::cell::Cell::new(0usize);
    let duplicate_actx_seen = std::cell::Cell::new(0usize);
    let context_ok_seen = std::cell::Cell::new(0usize);
    let context_error_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let namespace = sample_namespace(ctx);
        let track = sample_bytes(ctx, 8);
        let action = MoqtAction::ALL[noprop::sample_usize_in(ctx, 0..MoqtAction::ALL.len())];
        let generated = sample_authorization_context(
            ctx,
            action,
            &name::serialize_namespace(&namespace),
            &name::serialize_track_name(&track),
        );
        let jti = sample_safe_text(ctx, 8);
        let iat_text = sample_iat_text(ctx);
        let iat = iat_text
            .parse::<f64>()
            .expect("有限値の 10 進表現をパースできる");
        let signature = sample_bytes(ctx, 8);
        let key_id = noprop::sample_bool(ctx).then(|| sample_safe_text(ctx, 8));
        let key = ed25519_jwk_json(&base64url_encode(&proof_key_bytes()));

        // ヘッダの種類ごとに、期待するデコード結果を決める
        let (header_model, typ, algorithm, jwk_json) =
            match noprop::sample_weighted_index(ctx, &[5, 1, 1, 1, 1, 1]) {
                0 => (
                    ProofDecodeModel::Ok,
                    String::from(DPOP_PROOF_JWT_TYPE),
                    String::from(Algorithm::Es256.jose_name()),
                    Some(key),
                ),
                1 => (
                    ProofDecodeModel::InvalidType,
                    sample_safe_text(ctx, 8),
                    String::from(Algorithm::Es256.jose_name()),
                    Some(key),
                ),
                2 => (
                    ProofDecodeModel::UnsupportedAlgorithm,
                    String::from(DPOP_PROOF_JWT_TYPE),
                    String::from(Algorithm::HmacSha256.jose_name()),
                    Some(key),
                ),
                3 => (
                    ProofDecodeModel::MissingJwk,
                    String::from(DPOP_PROOF_JWT_TYPE),
                    String::from(Algorithm::Es256.jose_name()),
                    None,
                ),
                4 => (
                    ProofDecodeModel::InvalidJwk,
                    String::from(DPOP_PROOF_JWT_TYPE),
                    String::from(Algorithm::Es256.jose_name()),
                    Some(json_object(&[
                        ("kty", json_string("OKP")),
                        ("crv", json_string("Ed25519")),
                        ("x", json_string("AAAA")),
                        // 秘密鍵メンバーは拒否される (RFC 9449 §4.3)
                        ("d", json_string("AAAA")),
                    ])),
                ),
                _ => (
                    ProofDecodeModel::InvalidJws,
                    String::from(DPOP_PROOF_JWT_TYPE),
                    String::from("HS999"),
                    Some(key),
                ),
            };
        // JWS ヘッダの欠陥が先に検出され、次に actx の重複メンバーが検出される
        let model = if header_model != ProofDecodeModel::Ok {
            header_model
        } else if generated.duplicate {
            ProofDecodeModel::DuplicateActx
        } else {
            ProofDecodeModel::Ok
        };
        let mut header_members = vec![("typ", json_string(&typ)), ("alg", json_string(&algorithm))];
        if let Some(key_id) = &key_id {
            header_members.push(("kid", json_string(key_id)));
        }
        if let Some(jwk_json) = &jwk_json {
            header_members.push(("jwk", jwk_json.clone()));
        }
        let header = json_object(&header_members);
        let payload = json_object(&[
            ("jti", json_string(&jti)),
            ("iat", iat_text.clone()),
            ("actx", generated.text.clone()),
        ]);
        let text = build_compact(&header, &payload, &signature);

        match DpopProof::decode(&text) {
            Ok(proof) => {
                assert_eq!(model, ProofDecodeModel::Ok, "デコードが成功した");
                ok_seen.set(ok_seen.get() + 1);
                assert_eq!(proof.header().typ, DPOP_PROOF_JWT_TYPE);
                assert_eq!(proof.header().algorithm, Algorithm::Es256);
                assert_eq!(proof.header().key_id, key_id);
                assert_eq!(
                    proof.header().jwk,
                    shiguredo_moqt::c4m::jwk::Jwk::Okp {
                        curve: String::from("Ed25519"),
                        x: base64url_encode(&proof_key_bytes()),
                    }
                );
                assert_eq!(proof.claims().jti, jti);
                assert_eq!(proof.claims().issued_at, iat);
                assert_eq!(proof.signature(), signature.as_slice());
                let first = base64url_encode(header.as_bytes());
                let second = base64url_encode(payload.as_bytes());
                assert_eq!(
                    proof.signing_input(),
                    format!("{first}.{second}").as_bytes()
                );

                // actx の一括検証もモデルと比較する
                let expected =
                    expected_authorization_context_error(&generated, action, &namespace, &track);
                let context_error = expected.is_some();
                assert_eq!(
                    proof.verify_authorization_context(action, &namespace, &track),
                    match expected {
                        Some(error) => Err(error),
                        None => Ok(()),
                    },
                    "actx の検証がモデルと一致しない: generated={generated:?} action={action:?}"
                );
                if context_error {
                    context_error_seen.set(context_error_seen.get() + 1);
                } else {
                    context_ok_seen.set(context_ok_seen.get() + 1);
                }
            }
            Err(error) => {
                let matched = match model {
                    ProofDecodeModel::Ok => false,
                    ProofDecodeModel::InvalidType => error == DpopError::InvalidType(typ.clone()),
                    ProofDecodeModel::UnsupportedAlgorithm => {
                        error == DpopError::UnsupportedAlgorithm
                    }
                    ProofDecodeModel::MissingJwk => error == DpopError::MissingHeader("jwk"),
                    // JWS ヘッダの `jwk` は JWT のエラーとして包まれて返る
                    ProofDecodeModel::InvalidJwk => {
                        matches!(error, DpopError::Jwt(JwtError::Jwk(_)))
                    }
                    ProofDecodeModel::InvalidJws => matches!(error, DpopError::Jwt(_)),
                    ProofDecodeModel::DuplicateActx => {
                        error == DpopError::DuplicateMember(String::from("action"))
                    }
                };
                assert!(
                    matched,
                    "デコードエラーがモデルと一致しない: model={model:?} error={error}"
                );
                match model {
                    ProofDecodeModel::InvalidType => {
                        invalid_type_seen.set(invalid_type_seen.get() + 1);
                    }
                    ProofDecodeModel::UnsupportedAlgorithm => {
                        unsupported_algorithm_seen.set(unsupported_algorithm_seen.get() + 1);
                    }
                    ProofDecodeModel::MissingJwk => {
                        missing_jwk_seen.set(missing_jwk_seen.get() + 1);
                    }
                    ProofDecodeModel::InvalidJwk => {
                        invalid_jwk_seen.set(invalid_jwk_seen.get() + 1);
                    }
                    ProofDecodeModel::InvalidJws => {
                        invalid_jws_seen.set(invalid_jws_seen.get() + 1);
                    }
                    ProofDecodeModel::DuplicateActx => {
                        duplicate_actx_seen.set(duplicate_actx_seen.get() + 1);
                    }
                    ProofDecodeModel::Ok => {}
                }
            }
        }
        Ok(())
    })?;
    assert!(
        ok_seen.get() > 0,
        "デコードに成功するケースが生成されなかった\n{runner}"
    );
    assert!(
        invalid_type_seen.get() > 0,
        "typ が違うケースが生成されなかった\n{runner}"
    );
    assert!(
        unsupported_algorithm_seen.get() > 0,
        "MAC アルゴリズムのケースが生成されなかった\n{runner}"
    );
    assert!(
        missing_jwk_seen.get() > 0,
        "jwk が無いケースが生成されなかった\n{runner}"
    );
    assert!(
        invalid_jwk_seen.get() > 0,
        "JWK が不正なケースが生成されなかった\n{runner}"
    );
    assert!(
        invalid_jws_seen.get() > 0,
        "JWS ヘッダが不正なケースが生成されなかった\n{runner}"
    );
    assert!(
        duplicate_actx_seen.get() > 0,
        "actx の重複メンバーのケースが生成されなかった\n{runner}"
    );
    assert!(
        context_ok_seen.get() > 0,
        "actx の検証に成功するケースが生成されなかった\n{runner}"
    );
    assert!(
        context_error_seen.get() > 0,
        "actx の検証に失敗するケースが生成されなかった\n{runner}"
    );
    Ok(())
}

/// 鮮度の検証が境界値込みのモデルと一致する
#[test]
fn proof_freshness_matches_model() -> noprop::TestResult {
    let ok_seen = std::cell::Cell::new(0usize);
    let expired_seen = std::cell::Cell::new(0usize);
    let not_yet_valid_seen = std::cell::Cell::new(0usize);
    let non_finite_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let iat_text = sample_iat_text(ctx);
        let iat = iat_text
            .parse::<f64>()
            .expect("有限値の 10 進表現をパースできる");
        let actx = json_object(&[
            ("type", json_string(MOQT_AUTHORIZATION_CONTEXT_TYPE)),
            ("action", json_string("PUBLISH")),
            ("tns", json_string("ns")),
            ("tn", json_string("track")),
        ]);
        let text = build_valid_proof("jti", &iat_text, &actx, &sample_bytes(ctx, 4));
        let proof = DpopProof::decode(&text).expect("組み立てた proof はデコードできる");

        let reference = noprop::sample_with_boundaries(
            ctx,
            TIME_BOUNDARIES,
            noprop::Ratio::one_nth(4),
            |ctx| noprop::sample_f64_in(ctx, -1.0e12, 1.0e12),
        );
        // ウィンドウ内 (|reference - iat| <= window で Ok) のケースは、reference を
        // -1.0e12 〜 1.0e12 から、window を 0 〜 1000 から一様に生成するとほぼ作れない
        // (1 ケースあたり 1e-9 程度)。境界値だけに頼るとシード依存で Ok のケースが 0 件になり、
        // 256 ケースでも再現しないカバレッジゲートになるため、一定割合でウィンドウ内の値を
        // 明示的に作る。
        let window =
            if reference.is_finite() && noprop::sample_ratio(ctx, noprop::Ratio::one_nth(3)) {
                // delta == window なので `delta > window` も `-delta > window` も成り立たない
                (reference - iat).abs()
            } else {
                noprop::sample_with_boundaries(
                    ctx,
                    &[0.0, 1.0, 10.0, 100.0, f64::NAN, f64::INFINITY],
                    noprop::Ratio::one_nth(3),
                    |ctx| noprop::sample_f64_in(ctx, 0.0, 1000.0),
                )
            };

        // 参照時刻 / ウィンドウ / iat の有限性と差分から判定するモデル
        let expected: Result<(), DpopError> = if !reference.is_finite() {
            Err(DpopError::NonFiniteNumber("reference time"))
        } else if !window.is_finite() {
            Err(DpopError::NonFiniteNumber("freshness window"))
        } else if !iat.is_finite() {
            Err(DpopError::NonFiniteNumber("iat"))
        } else {
            let delta = reference - iat;
            if delta > window {
                Err(DpopError::ProofExpired)
            } else if -delta > window {
                Err(DpopError::ProofNotYetValid)
            } else {
                Ok(())
            }
        };
        assert_eq!(
            proof.verify_freshness(reference, window),
            expected,
            "鮮度の検証がモデルと一致しない: iat={iat} reference={reference} window={window}"
        );
        match expected {
            Ok(()) => ok_seen.set(ok_seen.get() + 1),
            Err(DpopError::ProofExpired) => expired_seen.set(expired_seen.get() + 1),
            Err(DpopError::ProofNotYetValid) => {
                not_yet_valid_seen.set(not_yet_valid_seen.get() + 1)
            }
            Err(_) => non_finite_seen.set(non_finite_seen.get() + 1),
        }
        Ok(())
    })?;
    assert!(
        ok_seen.get() > 0,
        "ウィンドウ内のケースが生成されなかった\n{runner}"
    );
    assert!(
        expired_seen.get() > 0,
        "古すぎるケースが生成されなかった\n{runner}"
    );
    assert!(
        not_yet_valid_seen.get() > 0,
        "未来すぎるケースが生成されなかった\n{runner}"
    );
    assert!(
        non_finite_seen.get() > 0,
        "非有限値のケースが生成されなかった\n{runner}"
    );
    Ok(())
}

/// `check_and_record` の結果のモデル
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayResult {
    /// 記録した
    Recorded,
    /// 同じ jti が保持期間内にあった
    Replayed,
    /// ウィンドウがキャッシュの最大ウィンドウを超えた
    ReplayWindowTooLarge,
    /// ウィンドウが負である
    InvalidFreshnessWindow,
    /// 数値が有限でない
    NonFinite,
    /// 想定していないエラー
    Other,
}

/// リプレイキャッシュのモデル (最大ウィンドウによる保持期間と重複の規則を独立に実装する)
#[derive(Debug)]
struct ReplayModel {
    /// 構築時に固定した最大ウィンドウ (秒)
    max_window_seconds: f64,
    /// 記録した (jti, 保持期限) の一覧
    entries: Vec<(String, f64)>,
}

impl ReplayModel {
    /// モデルを作る
    fn new(max_window_seconds: f64) -> Self {
        Self {
            max_window_seconds,
            entries: Vec::new(),
        }
    }

    /// 仕様どおりに確認して記録する
    fn check_and_record(
        &mut self,
        jti: &str,
        issued_at: f64,
        window_seconds: f64,
        reference_time_seconds: f64,
    ) -> ReplayResult {
        if !issued_at.is_finite()
            || !window_seconds.is_finite()
            || !reference_time_seconds.is_finite()
        {
            return ReplayResult::NonFinite;
        }
        if window_seconds < 0.0 {
            return ReplayResult::InvalidFreshnessWindow;
        }
        if window_seconds > self.max_window_seconds {
            return ReplayResult::ReplayWindowTooLarge;
        }
        let retain_until = issued_at + self.max_window_seconds;
        if !retain_until.is_finite() {
            return ReplayResult::NonFinite;
        }
        // 保持期限 (`iat` + 最大ウィンドウ) を超えた記録だけを参照時刻で破棄する
        self.entries
            .retain(|(_, retain_until)| reference_time_seconds <= *retain_until);
        if self.entries.iter().any(|(recorded, _)| recorded == jti) {
            return ReplayResult::Replayed;
        }
        self.entries.push((String::from(jti), retain_until));
        ReplayResult::Recorded
    }
}

/// リプレイキャッシュの保持と拒否がモデルと一致する
#[test]
fn replay_cache_matches_model() -> noprop::TestResult {
    let recorded_seen = std::cell::Cell::new(0usize);
    let replayed_seen = std::cell::Cell::new(0usize);
    let too_large_seen = std::cell::Cell::new(0usize);
    let invalid_window_seen = std::cell::Cell::new(0usize);
    let non_finite_seen = std::cell::Cell::new(0usize);
    let pruned_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let max_window_seconds = noprop::sample_choice(ctx, &[1.0, 10.0, 100.0, 300.0]);
        let mut cache = DpopReplayCache::with_max_window(max_window_seconds)
            .expect("テストフィクスチャの最大ウィンドウは正");
        assert_eq!(cache.max_window_seconds(), max_window_seconds);
        let mut model = ReplayModel::new(max_window_seconds);
        assert!(cache.is_empty(), "新しいキャッシュは空");
        // jti の衝突を起こすため、少数のプールから選ぶ
        let pool: Vec<String> = (0..3).map(|_| sample_safe_text(ctx, 4)).collect();
        let mut reference = noprop::sample_f64_in(ctx, 0.0, 100.0);
        let steps = noprop::sample_usize_in(ctx, 1..=12);
        for _ in 0..steps {
            let jti = if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
                pool[noprop::sample_usize_in(ctx, 0..pool.len())].clone()
            } else {
                sample_safe_text(ctx, 4)
            };
            let issued_at = noprop::sample_with_boundaries(
                ctx,
                TIME_BOUNDARIES,
                noprop::Ratio::one_nth(3),
                |ctx| noprop::sample_f64_in(ctx, -100.0, 100.0),
            );
            // 最大ウィンドウと等しい値、超える値、負の値、非有限値を生成する
            let window = noprop::sample_with_boundaries(
                ctx,
                &[
                    0.0,
                    1.0,
                    max_window_seconds,
                    max_window_seconds + 1.0,
                    -1.0,
                    f64::NAN,
                    f64::INFINITY,
                ],
                noprop::Ratio::one_nth(3),
                |ctx| noprop::sample_f64_in(ctx, 0.0, max_window_seconds),
            );
            reference += noprop::sample_f64_in(ctx, 0.0, 30.0);
            let reference_now = if noprop::sample_ratio(ctx, noprop::Ratio::one_nth(8)) {
                noprop::sample_choice(ctx, &[f64::NAN, f64::INFINITY, f64::NEG_INFINITY])
            } else {
                reference
            };

            let before = model.entries.len();
            let expected = model.check_and_record(&jti, issued_at, window, reference_now);
            let actual = match cache.check_and_record(&jti, issued_at, window, reference_now) {
                Ok(()) => ReplayResult::Recorded,
                Err(DpopError::Replayed) => ReplayResult::Replayed,
                Err(DpopError::ReplayWindowTooLarge) => ReplayResult::ReplayWindowTooLarge,
                Err(DpopError::InvalidFreshnessWindow) => ReplayResult::InvalidFreshnessWindow,
                Err(DpopError::NonFiniteNumber(_)) => ReplayResult::NonFinite,
                Err(_) => ReplayResult::Other,
            };
            assert_eq!(
                actual, expected,
                "判定がモデルと一致しない: jti={jti} iat={issued_at} window={window} \
                 reference={reference_now} max={max_window_seconds}"
            );
            assert_eq!(
                cache.len(),
                model.entries.len(),
                "記録数がモデルと一致しない: jti={jti} iat={issued_at} window={window} \
                 reference={reference_now} max={max_window_seconds}"
            );
            assert_eq!(
                cache.is_empty(),
                model.entries.is_empty(),
                "空判定が一致しない"
            );
            if model.entries.len() < before {
                pruned_seen.set(pruned_seen.get() + 1);
            }
            match expected {
                ReplayResult::Recorded => {
                    recorded_seen.set(recorded_seen.get() + 1);
                }
                ReplayResult::Replayed => {
                    replayed_seen.set(replayed_seen.get() + 1);
                }
                ReplayResult::ReplayWindowTooLarge => {
                    too_large_seen.set(too_large_seen.get() + 1);
                }
                ReplayResult::InvalidFreshnessWindow => {
                    invalid_window_seen.set(invalid_window_seen.get() + 1);
                }
                ReplayResult::NonFinite => {
                    non_finite_seen.set(non_finite_seen.get() + 1);
                    assert_eq!(model.entries.len(), before, "拒否したのに記録が変わった");
                }
                ReplayResult::Other => {}
            }
        }
        Ok(())
    })?;
    assert!(
        recorded_seen.get() > 0,
        "記録されるケースが生成されなかった\n{runner}"
    );
    assert!(
        replayed_seen.get() > 0,
        "リプレイと判定されるケースが生成されなかった\n{runner}"
    );
    assert!(
        too_large_seen.get() > 0,
        "最大ウィンドウを超えるケースが生成されなかった\n{runner}"
    );
    assert!(
        invalid_window_seen.get() > 0,
        "負のウィンドウのケースが生成されなかった\n{runner}"
    );
    assert!(
        non_finite_seen.get() > 0,
        "非有限値のケースが生成されなかった\n{runner}"
    );
    assert!(
        pruned_seen.get() > 0,
        "保持期限を過ぎた記録が破棄されるケースが生成されなかった\n{runner}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CWT 形式の DPoP proof (draft-ietf-moq-c4m-02 §4.2)
// ---------------------------------------------------------------------------

/// CWT 形式の proof の actx を生成する
///
/// 名前空間とトラック名には任意のバイト列 (UTF-8 でない値を含む) を生成する。
fn sample_cwt_actx(ctx: &mut noprop::TestCaseContext) -> CwtAuthorizationContext {
    let context_type = if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
        String::from(MOQT_AUTHORIZATION_CONTEXT_TYPE)
    } else {
        sample_safe_text(ctx, 6)
    };
    let action = noprop::sample_with_boundaries(
        ctx,
        &[0, 1, 4, 9, i64::MAX, i64::MIN],
        noprop::Ratio::one_nth(4),
        |ctx| noprop::sample_u64(ctx) as i64,
    );
    let namespace = noprop::sample_bool(ctx).then(|| {
        (0..noprop::sample_usize_in(ctx, 0..=4))
            .map(|_| sample_bytes(ctx, 4))
            .collect::<Vec<Vec<u8>>>()
    });
    let track_name = noprop::sample_bool(ctx).then(|| sample_bytes(ctx, 8));
    CwtAuthorizationContext {
        context_type,
        action,
        namespace,
        track_name,
        // draft-ietf-moq-c4m-02 §4.2 の moqt-actx は閉じた map であり、未知の
        // メンバーは decode / encode で拒否する
        raw: Vec::new(),
    }
}

/// CWT 形式の proof のクレームを生成する
fn sample_cwt_claims(ctx: &mut noprop::TestCaseContext) -> CwtDpopProofClaims {
    let issued_at = noprop::sample_with_boundaries(
        ctx,
        &[0, 1, -1, 1_700_000_000, i64::MAX, i64::MIN],
        noprop::Ratio::one_nth(4),
        |ctx| noprop::sample_u64(ctx) as i64,
    );
    // 未知のクレームはキーの昇順に生成する (エンコード後の順序と一致させるため)
    let raw = (0..noprop::sample_usize_in(ctx, 0..=2))
        .map(|index| {
            (
                Value::integer(200 + index as i64),
                match noprop::sample_usize_in(ctx, 0..3) {
                    0 => Value::Unsigned(noprop::sample_u64(ctx)),
                    1 => Value::ByteString(sample_bytes(ctx, 6)),
                    _ => Value::TextString(sample_safe_text(ctx, 6)),
                },
            )
        })
        .collect();
    CwtDpopProofClaims {
        cti: sample_bytes(ctx, 8),
        issued_at,
        authorization_context: sample_cwt_actx(ctx),
        access_token_hash: sample_bytes(ctx, 32),
        raw,
    }
}

/// CWT 形式の proof のクレームが CBOR を経由してラウンドトリップする
#[test]
fn cwt_claims_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let codec = CwtDpopProofCodec::new(-65539, -65540).expect("label 設定を作れる");
        let claims = sample_cwt_claims(ctx);
        let value = codec
            .encode_claims(&claims)
            .expect("クレームをエンコードできる");
        let bytes = cbor::encode(&value).expect("CBOR にエンコードできる");
        let value = cbor::decode(&bytes).expect("CBOR にデコードできる");
        let decoded = codec
            .decode_claims(&value)
            .expect("クレームをデコードできる");
        assert_eq!(decoded, claims, "クレームのラウンドトリップで値が変わる");
        Ok(())
    })?;
    Ok(())
}

/// claim label の設定の受理 / 拒否が仕様のモデルと一致する
#[test]
fn cwt_codec_label_validation_matches_model() -> noprop::TestResult {
    // 予約・登録済み claim key (0〜8) をすべて含め、受理される値も混ぜる
    const LABELS: &[i64] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 100, 101, -65539];
    let ok_seen = std::cell::Cell::new(0usize);
    let conflict_seen = std::cell::Cell::new(0usize);
    let reserved_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(512, |ctx| {
        let actx_label = noprop::sample_choice(ctx, LABELS);
        let ath_label = noprop::sample_choice(ctx, LABELS);
        // 同じ label の衝突を先に判定し、次に予約・登録済み claim key (0〜8) との
        // 衝突を判定する。RFC 8392 §9.1.2 は key 0 を予約し、登録済みの claim key は
        // 1〜8 (RFC 8747 の cnf を含む) である
        let expected = if actx_label == ath_label {
            Some(DpopError::ClaimLabelConflict)
        } else if (0..=8).contains(&actx_label) {
            Some(DpopError::ReservedClaimLabel("actx"))
        } else if (0..=8).contains(&ath_label) {
            Some(DpopError::ReservedClaimLabel("ath"))
        } else {
            None
        };
        match CwtDpopProofCodec::new(actx_label, ath_label) {
            Ok(codec) => {
                assert_eq!(expected, None, "衝突する label 設定が受理された");
                assert_eq!(codec.actx_label(), actx_label);
                assert_eq!(codec.ath_label(), ath_label);
                ok_seen.set(ok_seen.get() + 1);
            }
            Err(error) => {
                assert_eq!(
                    Some(error.clone()),
                    expected,
                    "label 設定のエラーがモデルと一致しない: actx={actx_label} ath={ath_label}"
                );
                match error {
                    DpopError::ClaimLabelConflict => {
                        conflict_seen.set(conflict_seen.get() + 1);
                    }
                    DpopError::ReservedClaimLabel(_) => {
                        reserved_seen.set(reserved_seen.get() + 1);
                    }
                    other => panic!("想定していないエラー: {other}"),
                }
            }
        }
        Ok(())
    })?;
    assert!(
        ok_seen.get() > 0,
        "受理される label 設定が生成されなかった\n{runner}"
    );
    assert!(
        conflict_seen.get() > 0,
        "actx と ath が同じ label のケースが生成されなかった\n{runner}"
    );
    assert!(
        reserved_seen.get() > 0,
        "予約・登録済み claim key (0〜8) と衝突する label のケースが生成されなかった\n{runner}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CWT DPoP の受理判定 (draft-ietf-moq-c4m-02 §4.3)
// ---------------------------------------------------------------------------

/// action が namespace / track を必須とするかを返すモデル
///
/// draft-ietf-moq-c4m-02 §4.2 の actx の規則を、実装とは別に action ごとに列挙する。
fn cwt_action_targets(action: MoqtAction) -> (bool, bool) {
    match action {
        MoqtAction::Setup => (false, false),
        MoqtAction::PublishNamespace
        | MoqtAction::SubscribeNamespace
        | MoqtAction::SubscribeTracks => (true, false),
        MoqtAction::Subscribe
        | MoqtAction::RequestUpdate
        | MoqtAction::Publish
        | MoqtAction::Fetch
        | MoqtAction::TrackStatus => (true, true),
    }
}

/// actx の target 検証のモデル
///
/// `CwtAuthorizationContext::verify_request` と同じ順序で判定する。type → action →
/// namespace (要求側の有無 → proof 側の有無 → 値) → track (同じ順) である。
fn cwt_target_model(
    context: &CwtAuthorizationContext,
    request_action: MoqtAction,
    request_namespace: Option<&[Vec<u8>]>,
    request_track_name: Option<&[u8]>,
) -> Option<DpopError> {
    if context.context_type != MOQT_AUTHORIZATION_CONTEXT_TYPE {
        return Some(DpopError::ContextTypeMismatch);
    }
    if context.action != request_action.key() {
        return Some(DpopError::ActionMismatch);
    }
    let (requires_namespace, requires_track) = cwt_action_targets(request_action);
    if requires_namespace {
        let Some(request_namespace) = request_namespace else {
            return Some(DpopError::MissingRequestTarget("namespace"));
        };
        let Some(proof_namespace) = context.namespace.as_deref() else {
            return Some(DpopError::MissingActxTarget("namespace"));
        };
        if request_namespace.len() != proof_namespace.len()
            || request_namespace
                .iter()
                .zip(proof_namespace)
                .any(|(request, proof)| request.as_slice() != proof.as_slice())
        {
            return Some(DpopError::TargetMismatch);
        }
    } else {
        if request_namespace.is_some() {
            return Some(DpopError::UnexpectedRequestTarget("namespace"));
        }
        if context.namespace.is_some() {
            return Some(DpopError::UnexpectedActxTarget("namespace"));
        }
    }
    if requires_track {
        let Some(request_track_name) = request_track_name else {
            return Some(DpopError::MissingRequestTarget("track"));
        };
        let Some(proof_track_name) = context.track_name.as_deref() else {
            return Some(DpopError::MissingActxTarget("track"));
        };
        if request_track_name != proof_track_name {
            return Some(DpopError::TargetMismatch);
        }
    } else {
        if request_track_name.is_some() {
            return Some(DpopError::UnexpectedRequestTarget("track"));
        }
        if context.track_name.is_some() {
            return Some(DpopError::UnexpectedActxTarget("track"));
        }
    }
    None
}

/// 任意の namespace フィールド列を生成する (空のフィールドも生成する)
fn sample_cwt_namespace(ctx: &mut noprop::TestCaseContext) -> Vec<Vec<u8>> {
    (0..noprop::sample_usize_in(ctx, 0..=4))
        .map(|_| sample_bytes(ctx, 4))
        .collect()
}

/// namespace を「存在するが値が異なる」ものへ変える
///
/// 空の配列にはフィールドを 1 つ追加し、それ以外は先頭フィールドに 1 バイト追加する。
/// どちらも元の値とは必ず異なる。
fn different_cwt_namespace(fields: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut different = fields.to_vec();
    if different.is_empty() {
        different.push(Vec::new());
    } else {
        different[0].push(0x00);
    }
    different
}

/// track name を「存在するが値が異なる」ものへ変える
fn different_cwt_track_name(track_name: &[u8]) -> Vec<u8> {
    let mut different = track_name.to_vec();
    different.push(0x00);
    different
}

/// actx の target 整合の判定がモデルと一致する
#[test]
fn cwt_actx_target_matches_model() -> noprop::TestResult {
    let ok_seen = std::cell::Cell::new(0usize);
    let context_type_seen = std::cell::Cell::new(0usize);
    let action_seen = std::cell::Cell::new(0usize);
    let missing_seen = std::cell::Cell::new(0usize);
    let unexpected_seen = std::cell::Cell::new(0usize);
    let mismatch_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(512, |ctx| {
        let action = noprop::sample_choice(ctx, &MoqtAction::ALL);
        let (requires_namespace, requires_track) = cwt_action_targets(action);

        // 要求側の target は 7/8 の確率で action の規則に従い、1/8 で違反する
        let request_namespace = if noprop::sample_ratio(ctx, noprop::Ratio::new(7, 8)) {
            requires_namespace.then(|| sample_cwt_namespace(ctx))
        } else if requires_namespace {
            None
        } else {
            Some(sample_cwt_namespace(ctx))
        };
        let request_track_name = if noprop::sample_ratio(ctx, noprop::Ratio::new(7, 8)) {
            requires_track.then(|| sample_bytes(ctx, 8))
        } else if requires_track {
            None
        } else {
            Some(sample_bytes(ctx, 8))
        };

        // proof 側は要求と一致させるケースと、欠落・余分・値の不一致を作る
        let proof_namespace = match noprop::sample_usize_in(ctx, 0..4) {
            0 => request_namespace.clone(),
            1 => request_namespace
                .as_deref()
                .map(different_cwt_namespace)
                .or_else(|| Some(sample_cwt_namespace(ctx))),
            2 => {
                if request_namespace.is_some() {
                    None
                } else {
                    Some(sample_cwt_namespace(ctx))
                }
            }
            _ => {
                if noprop::sample_bool(ctx) {
                    Some(sample_cwt_namespace(ctx))
                } else {
                    None
                }
            }
        };
        let proof_track_name = match noprop::sample_usize_in(ctx, 0..4) {
            0 => request_track_name.clone(),
            1 => request_track_name
                .as_deref()
                .map(different_cwt_track_name)
                .or_else(|| Some(sample_bytes(ctx, 8))),
            2 => {
                if request_track_name.is_some() {
                    None
                } else {
                    Some(sample_bytes(ctx, 8))
                }
            }
            _ => {
                if noprop::sample_bool(ctx) {
                    Some(sample_bytes(ctx, 8))
                } else {
                    None
                }
            }
        };
        let context_type = if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
            String::from(MOQT_AUTHORIZATION_CONTEXT_TYPE)
        } else {
            sample_safe_text(ctx, 6)
        };
        let proof_action = if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
            action.key()
        } else {
            noprop::sample_with_boundaries(
                ctx,
                &[0, 1, 9, i64::MAX, i64::MIN],
                noprop::Ratio::one_nth(3),
                |ctx| noprop::sample_u64(ctx) as i64,
            )
        };
        let context = CwtAuthorizationContext {
            context_type,
            action: proof_action,
            namespace: proof_namespace,
            track_name: proof_track_name,
            raw: Vec::new(),
        };

        let request_namespace_refs: Option<Vec<&[u8]>> = request_namespace
            .as_ref()
            .map(|fields| fields.iter().map(|field| field.as_slice()).collect());
        let expected = cwt_target_model(
            &context,
            action,
            request_namespace.as_deref(),
            request_track_name.as_deref(),
        );
        let actual = context.verify_request(
            action,
            request_namespace_refs.as_deref(),
            request_track_name.as_deref(),
        );
        assert_eq!(
            actual,
            expected.map_or(Ok(()), Err),
            "actx の target 検証がモデルと一致しない: action={action:?} context={context:?} \
             request_namespace={request_namespace:?} request_track_name={request_track_name:?}"
        );
        match actual {
            Ok(()) => {
                ok_seen.set(ok_seen.get() + 1);
            }
            Err(DpopError::ContextTypeMismatch) => {
                context_type_seen.set(context_type_seen.get() + 1);
            }
            Err(DpopError::ActionMismatch) => {
                action_seen.set(action_seen.get() + 1);
            }
            Err(
                DpopError::MissingRequestTarget(_)
                | DpopError::MissingActxTarget(_)
                | DpopError::UnexpectedRequestTarget(_)
                | DpopError::UnexpectedActxTarget(_),
            ) => {
                missing_seen.set(missing_seen.get() + 1);
            }
            Err(DpopError::TargetMismatch) => {
                mismatch_seen.set(mismatch_seen.get() + 1);
            }
            Err(error) => panic!("想定していないエラー: {error}"),
        }
        // 余分な target の拒否も生成されていることを確認する
        if matches!(
            actual,
            Err(DpopError::UnexpectedRequestTarget(_) | DpopError::UnexpectedActxTarget(_))
        ) {
            unexpected_seen.set(unexpected_seen.get() + 1);
        }
        Ok(())
    })?;
    assert!(
        ok_seen.get() > 0,
        "target が一致して受理されるケースが生成されなかった\n{runner}"
    );
    assert!(
        context_type_seen.get() > 0,
        "actx.type が不正なケースが生成されなかった\n{runner}"
    );
    assert!(
        action_seen.get() > 0,
        "actx.action が不一致なケースが生成されなかった\n{runner}"
    );
    assert!(
        missing_seen.get() > 0,
        "target の欠落ケースが生成されなかった\n{runner}"
    );
    assert!(
        unexpected_seen.get() > 0,
        "余分な target のケースが生成されなかった\n{runner}"
    );
    assert!(
        mismatch_seen.get() > 0,
        "target の値が不一致なケースが生成されなかった\n{runner}"
    );
    Ok(())
}

/// CWT リプレイキャッシュのモデル
///
/// 保持期限は `iat` + 最大ウィンドウ、解放は参照時刻が保持期限を超えた後だけ、という
/// 規則を実装とは別に書き下す。
#[derive(Debug)]
struct CwtReplayModel {
    /// 構築時に固定した最大ウィンドウ (秒)
    max_window_seconds: f64,
    /// `cti` → 保持期限
    entries: BTreeMap<Vec<u8>, f64>,
}

impl CwtReplayModel {
    /// モデルを作る
    fn new(max_window_seconds: f64) -> Self {
        Self {
            max_window_seconds,
            entries: BTreeMap::new(),
        }
    }

    /// 確認して記録する
    fn check_and_record(
        &mut self,
        cti: &[u8],
        issued_at: f64,
        reference_time_seconds: f64,
        window_seconds: f64,
    ) -> Result<(), DpopError> {
        if !issued_at.is_finite() {
            return Err(DpopError::NonFiniteNumber("iat"));
        }
        if !reference_time_seconds.is_finite() {
            return Err(DpopError::NonFiniteNumber("reference time"));
        }
        if !window_seconds.is_finite() || window_seconds < 0.0 {
            return Err(DpopError::InvalidFreshnessWindow);
        }
        if window_seconds > self.max_window_seconds {
            return Err(DpopError::ReplayWindowTooLarge);
        }
        let retain_until = issued_at + self.max_window_seconds;
        if !retain_until.is_finite() {
            return Err(DpopError::NonFiniteNumber("replay retention"));
        }
        self.entries
            .retain(|_, retain_until| reference_time_seconds <= *retain_until);
        if self.entries.contains_key(cti) {
            return Err(DpopError::Replayed);
        }
        self.entries.insert(cti.to_vec(), retain_until);
        Ok(())
    }
}

/// CWT リプレイキャッシュの保持期間と window の境界がモデルと一致する
#[test]
fn cwt_replay_cache_matches_model() -> noprop::TestResult {
    let recorded_seen = std::cell::Cell::new(0usize);
    let replayed_seen = std::cell::Cell::new(0usize);
    let too_large_seen = std::cell::Cell::new(0usize);
    let invalid_window_seen = std::cell::Cell::new(0usize);
    let non_finite_seen = std::cell::Cell::new(0usize);
    let released_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let max_window_seconds = noprop::sample_choice(ctx, &[1.0, 10.0, 100.0, 300.0]);
        let mut cache = CwtDpopReplayCache::new(max_window_seconds)
            .expect("テストフィクスチャの最大ウィンドウは正");
        let mut model = CwtReplayModel::new(max_window_seconds);
        assert!(cache.is_empty(), "新しいキャッシュは空");
        // cti の衝突を起こすため、少数のプールから選ぶ
        let pool: Vec<Vec<u8>> = (0..3).map(|_| sample_nonempty_bytes(ctx, 4)).collect();
        let mut reference = noprop::sample_f64_in(ctx, 0.0, 100.0);
        let steps = noprop::sample_usize_in(ctx, 1..=12);
        for _ in 0..steps {
            let cti = if noprop::sample_ratio(ctx, noprop::Ratio::new(3, 4)) {
                pool[noprop::sample_usize_in(ctx, 0..pool.len())].clone()
            } else {
                sample_nonempty_bytes(ctx, 4)
            };
            let issued_at = noprop::sample_with_boundaries(
                ctx,
                TIME_BOUNDARIES,
                noprop::Ratio::one_nth(3),
                |ctx| noprop::sample_f64_in(ctx, -100.0, 100.0),
            );
            // 最大ウィンドウと等しい値、超える値、負の値、非有限値を生成する
            let window_seconds = noprop::sample_with_boundaries(
                ctx,
                &[
                    0.0,
                    1.0,
                    max_window_seconds,
                    max_window_seconds + 1.0,
                    -1.0,
                    f64::NAN,
                    f64::INFINITY,
                ],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_f64_in(ctx, 0.0, max_window_seconds),
            );
            reference += noprop::sample_f64_in(ctx, 0.0, 30.0);
            let reference_now = if noprop::sample_ratio(ctx, noprop::Ratio::one_nth(8)) {
                noprop::sample_choice(ctx, &[f64::NAN, f64::INFINITY, f64::NEG_INFINITY])
            } else {
                reference
            };

            let before = model.entries.len();
            let expected = model.check_and_record(&cti, issued_at, reference_now, window_seconds);
            let actual = cache.check_and_record(&cti, issued_at, reference_now, window_seconds);
            assert_eq!(
                actual, expected,
                "判定がモデルと一致しない: cti={cti:?} iat={issued_at} \
                 reference={reference_now} window={window_seconds} max={max_window_seconds}"
            );
            assert_eq!(
                cache.len(),
                model.entries.len(),
                "記録数がモデルと一致しない: cti={cti:?} iat={issued_at} \
                 reference={reference_now} window={window_seconds}"
            );
            assert_eq!(
                cache.is_empty(),
                model.entries.is_empty(),
                "空判定が一致しない"
            );
            if model.entries.len() < before {
                released_seen.set(released_seen.get() + 1);
            }
            match expected {
                Ok(()) => {
                    recorded_seen.set(recorded_seen.get() + 1);
                }
                Err(DpopError::Replayed) => {
                    replayed_seen.set(replayed_seen.get() + 1);
                }
                Err(DpopError::ReplayWindowTooLarge) => {
                    too_large_seen.set(too_large_seen.get() + 1);
                }
                Err(DpopError::InvalidFreshnessWindow) => {
                    invalid_window_seen.set(invalid_window_seen.get() + 1);
                }
                Err(DpopError::NonFiniteNumber(_)) => {
                    non_finite_seen.set(non_finite_seen.get() + 1);
                }
                Err(error) => panic!("想定していないエラー: {error}"),
            }
        }
        Ok(())
    })?;
    assert!(
        recorded_seen.get() > 0,
        "記録されるケースが生成されなかった\n{runner}"
    );
    assert!(
        replayed_seen.get() > 0,
        "リプレイと判定されるケースが生成されなかった\n{runner}"
    );
    assert!(
        too_large_seen.get() > 0,
        "最大ウィンドウを超えるケースが生成されなかった\n{runner}"
    );
    assert!(
        invalid_window_seen.get() > 0,
        "不正なウィンドウのケースが生成されなかった\n{runner}"
    );
    assert!(
        non_finite_seen.get() > 0,
        "非有限値のケースが生成されなかった\n{runner}"
    );
    assert!(
        released_seen.get() > 0,
        "保持期限を過ぎて解放されるケースが生成されなかった\n{runner}"
    );
    Ok(())
}
