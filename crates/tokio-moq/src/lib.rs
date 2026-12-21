#![forbid(unsafe_code)]

//! crates 配下で共有するトランスポート crate
//!
//! `moq-pub` / `moq-sub` の両バイナリが共通で利用する QUIC / WebTransport over HTTP/3 /
//! WebTransport over HTTP/2 / QMux のトランスポート層を提供する。`--transport auto` では
//! 複数の経路を Happy Eyeballs v3 (draft-ietf-happy-happyeyeballs-v3-06) の手順で競争させる。
//! URL の scheme は `moqt://` に統一し、トランスポートは [`Transport`] (`--transport`) で選ぶ。
//! `--transport` を省略した場合は `--url` の MSF fragment の `connection` で決める
//! ([`resolve_transport`])。
//! ネイティブ QUIC と WebTransport over HTTP/3 は tobi-quic を使う。
//! `--url` の `moqt://` URI は [`shiguredo_moqt::moqt_uri::parse_url`] でパースし、`--namespace` と `--url` の MSF fragment
//! からの Track Namespace の解決は [`resolve_namespace`] が担う。
//!
//! QMux 経路 ([`Transport::Qmux`]) も experimental である。QMux は順序保証された 1 本の
//! バイトストリーム (TLS over TCP) の上で QUIC version 1 のストリームと DATAGRAM を多重化する
//! ため (draft-ietf-quic-qmux-02)、経路での損失は下位の TCP が再送するが、TCP の再送で
//! 遅延が伸びる。
//! `RESET_STREAM_AT` を実装しないため、reset の `reliable_size` は常に `None` になる。
//! QMux 上の MOQT を扱う individual draft
//! (`refs/moq/draft-nandakumar-moq-qmux-moqt-00.txt`) は MOQT draft-16 を前提としており、
//! 本 crate は QUIC version 1 との 1 対 1 の対応を採る。
//!
//! publisher は能動的に送信ストリームを open する側、subscriber は受動的に
//! 受信ストリームを accept する側という非対称があるため、両者の union API を
//! ここに置き、各バイナリは必要なメソッドだけを呼び出す。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::moqt_uri::{
    ServerUrl, authority_parts, host_from_authority, parse_url, same_origin,
};
use shiguredo_moqt::msf::uri::MsfConnectionType;

use crate::error::TransportError;
use crate::multipath::MultipathOptions;

/// peer が内容を制御できる文字列をログ出力用にサニタイズする
///
/// draft-ietf-moq-transport-23 §15.9 (Logging of Untrusted String Fields): Reason Phrase や
/// MOQT_IMPLEMENTATION は sender 制御のテキストであり、ログや描画の前にサニタイズすることを
/// SHOULD とする ("an endpoint that logs or renders them SHOULD sanitize them first (for example,
/// by escaping bytes outside the printable ASCII range)")。ANSI エスケープシーケンスによる
/// 端末制御・ログ注入を防ぐため、printable ASCII (0x20-0x7E) 以外の文字を `\xNN` /
/// `\u{...}` へエスケープする。タブ (0x09) も printable ASCII ではないためエスケープする。
pub fn sanitize_for_log(value: &str) -> String {
    let mut sanitized = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_ascii() && (0x20..=0x7E).contains(&(c as u32)) {
            sanitized.push(c);
        } else if (c as u32) <= 0xFF {
            use core::fmt::Write;
            write!(sanitized, "\\x{:02X}", c as u32).expect("writing to String cannot fail");
        } else {
            use core::fmt::Write;
            write!(sanitized, "\\u{{{:X}}}", c as u32).expect("writing to String cannot fail");
        }
    }
    sanitized
}

/// MOQT のプロトコル識別子 (draft-ietf-moq-transport-23 §6.2 (Session establishment))
///
/// QUIC の ALPN と WebTransport の `WT-Available-Protocols` の双方で使う。draft の ALPN は
/// `moqt-` に draft 番号を付けた値であり、draft-23 では `moqt-23` である。識別子が一致しない
/// 相手とは交渉が成立しないため、draft-22 の識別子 (`moqt-22`) だけを提示する相手を
/// draft-23 として受け入れない。
pub const MOQT_PROTOCOL: &str = "moqt-23";

mod connection_race;

pub mod error;
pub mod metrics;
pub mod moqt_client;
pub mod multipath;
pub mod qmux;
pub mod quic;
pub mod transport;
pub mod webtransport;
pub mod webtransport_h2;
pub mod webtransport_h3;

// TCP + TLS のクライアント設定 (QMux と WebTransport over HTTP/2 が共有する)
pub(crate) mod tls;

// in-process の MOQT peer 試験基盤 (テスト専用)
//
// この crate 自身のテストに加え、`test-support` feature を有効にした他クレートの
// `#[cfg(test)] mod tests` からも参照する。
#[cfg(any(test, feature = "test-support"))]
pub mod peer_harness;

// 型はサブモジュールパス (`error::...` / `transport::...` / `webtransport_h3::...` / `quic::...`) 経由で
// 参照する。最上位再エクスポートは設けない。

/// Multipath QUIC を提供しないプラットフォームで接続を試みたときのエラー
///
/// tobi-quic は Windows では Multipath QUIC を実装していないため、Windows ビルドだけが
/// 利用できない。
#[cfg(windows)]
const MULTIPATH_UNAVAILABLE: &str = "multipath QUIC is not supported on Windows: \
     tobi-quic does not implement Multipath QUIC on Windows";

/// Multipath QUIC (RFC 10069) がこのビルドで利用できない理由
///
/// 利用できる場合は `None` を返す。tobi-quic は Windows 以外のビルドで Multipath QUIC を
/// 提供する。
pub fn multipath_unavailable_reason() -> Option<&'static str> {
    #[cfg(windows)]
    {
        Some(MULTIPATH_UNAVAILABLE)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Multipath QUIC をこのビルドで利用できるか
///
/// 利用できない理由は [`multipath_unavailable_reason`] で取得できる。
pub fn is_multipath_available() -> bool {
    multipath_unavailable_reason().is_none()
}

/// トランスポート種別
///
/// URL の scheme は `moqt://` に統一されており、接続経路はこの値で選ぶ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// QUIC 直接接続 (ALPN `moqt-23`)
    Quic,
    /// WebTransport over HTTP/3 (QUIC 上の ALPN `h3`)
    ///
    /// draft-17 の `SETTINGS_WT_ENABLED` (`0x20b8933b`) だけを広告する。旧 codepoint
    /// (`0x2c7cf000`) だけを広告するサーバーとは共通版が無いため、
    /// `TransportError::InvalidState` で接続に失敗する (draft-ietf-webtrans-http3-17 §7.1)。
    WtH3,
    /// WebTransport over HTTP/2 (TCP+TLS 上の ALPN `h2`)
    ///
    /// reset は `WT_RESET_STREAM` capsule で行うため、relay の capsule 対応に依存する。
    WtH2,
    /// QMux (TCP+TLS 上の ALPN `moqt-23`)
    ///
    /// experimental。QMux は順序保証された 1 本の双方向バイトストリーム (TLS over TCP) の上で
    /// QUIC version 1 のストリーム操作と DATAGRAM 操作を多重化する
    /// (draft-ietf-quic-qmux-02)。UDP が使えない環境でも MOQT を試せるようにするための経路で
    /// あり、QMux 上の MOQT は individual draft
    /// (`refs/moq/draft-nandakumar-moq-qmux-moqt-00.txt`) の範囲である。
    ///
    /// native QUIC との差: 経路での損失は下位の TCP が再送するため起きないが、TCP の再送で
    /// 遅延が伸び、輻輳時は後続のストリームもまとめて遅れる。加えて QMux はアプリへ速やかに
    /// 配送できない DATAGRAM の破棄を許すため (draft-ietf-quic-qmux-02 Section 6)、受信側の
    /// バッファが溢れると欠落しうる。破棄は `dropped_datagrams` として警告ログに出る。
    Qmux,
    /// 複数の経路を Happy Eyeballs v3 で競争させ、最初に確立した経路を使う
    ///
    /// draft-ietf-happy-happyeyeballs-v3-06 の Connection Attempts (§6) に従い、候補を
    /// Connection Attempt Delay でずらして開始し、最初にトランスポートが確立した候補を
    /// 採用する。候補は URL の `msf` fragment の `connection` とビルドで利用できる経路から
    /// 決める。
    ///
    /// - `connection` が無い場合: `quic`、`wt-h3`、`qmux`、`wt-h2` の順に競争する。
    ///   QUIC を TCP より優先し
    ///   (draft-ietf-happy-happyeyeballs-v3-06 §3)、同一の QUIC 系では層の少ない
    ///   native QUIC を先にする
    /// - `connection=q` の場合: `quic` だけを使う。draft-ietf-moq-msf-02 §11.1.1 は `q` に
    ///   Native QUIC を MUST で対応づけるため、QMux (TCP+TLS 上の QUIC 多重化) は候補に
    ///   含めない
    /// - `connection=wt` の場合: `wt-h3`、`wt-h2` の順に競争する
    ///
    /// MOQT の SETUP は最初に確立した候補だけで交換する。SETUP の失敗は別の候補への
    /// フォールバックを起こさない (`connect` の doc を参照する)。
    Auto,
}

impl Transport {
    /// `--transport` の値からトランスポート種別を解決する
    ///
    /// # Errors
    ///
    /// `quic` / `wt-h3` / `wt-h2` / `qmux` / `auto` 以外の値はエラーになる。
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "quic" => Ok(Self::Quic),
            "wt-h3" => Ok(Self::WtH3),
            "wt-h2" => Ok(Self::WtH2),
            "qmux" => Ok(Self::Qmux),
            "auto" => Ok(Self::Auto),
            other => Err(format!(
                "unknown transport '{other}' (expected quic, wt-h3, wt-h2, qmux, or auto)"
            )),
        }
    }

    /// `--transport` の値としての表現を返す ([`Self::parse`] の逆写像)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quic => "quic",
            Self::WtH3 => "wt-h3",
            Self::WtH2 => "wt-h2",
            Self::Qmux => "qmux",
            Self::Auto => "auto",
        }
    }
}

/// `--namespace` の指定と `--url` の MSF fragment から Track Namespace を解決する
///
/// `explicit` が `Some` のときは draft-ietf-moq-transport-23 §8.8 (Representing Namespace and
/// Track Names) の表現としてパースする。`None` のときは `--url` の `msf` fragment
/// (draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation)) の track-identifier が
/// 示す namespace を使う。moq-pub / moq-sub が共通で使う。
///
/// 解決した namespace は 1 つ以上のフィールドを持つ必要がある。moq-pub / moq-sub が扱う catalog と
/// トラックは 1 つ以上のフィールドを持つ namespace に置くため、0 フィールドは
/// `--namespace` の空文字と同じく CLI の時点でエラーにする。
///
/// # Errors
///
/// - `explicit` が空文字 / §8.8 として不正: namespace の解釈エラー
/// - `explicit` が無く、`--url` に `msf` fragment も無い: `--namespace` を要求するエラー
/// - 解決した namespace が 0 フィールド: 1 つ以上のフィールドを要求するエラー
pub fn resolve_namespace(
    explicit: Option<&str>,
    url: &ServerUrl,
) -> Result<TrackNamespace, String> {
    let namespace = match explicit {
        Some(value) => {
            // 空文字は §8.8 では 0 フィールドの namespace になるが、moq-pub / moq-sub は 1 つ以上の
            // フィールドを持つ namespace を扱うため、指定の欠如と同じく CLI の時点で拒否する
            if value.is_empty() {
                return Err("--namespace must not be empty".to_string());
            }
            // §8.8 の正規形として解釈する。`-` は namespace フィールドの区切りであり、
            // フィールド内のリテラルな `-` は `.2d` として書く
            shiguredo_moqt::name::parse_namespace(value).map_err(|e| {
                format!(
                    "{e} ('-' separates namespace fields; use the draft-ietf-moq-transport-23 §8.8 form)"
                )
            })?
        }
        None => url.msf_namespace().cloned().ok_or_else(|| {
            "--namespace is required when --url has no 'msf' fragment (e.g. --namespace moq-example, or --url 'moqt://host:4443#msf:moq-example--video')".to_string()
        })?,
    };
    if namespace.fields().is_empty() {
        return Err("the namespace must have at least one field (e.g. 'moq-example')".to_string());
    }
    Ok(namespace)
}

/// URL の `connection` と `--transport` から接続種別を解決する
///
/// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) の予約パラメータ `connection`
/// は、client に接続種別を MUST で指定する (`q` は native QUIC、`wt` は WebTransport)。`wt` は
/// WebTransport の実装 (HTTP/3 / HTTP/2) を指定しないため、本実装は `wt-h3` (HTTP/3 上の
/// WebTransport) を既定にし、`wt-h2` は `--transport wt-h2` を明示したときだけ使う。WebTransport の
/// 主経路は HTTP/3 であり、`wt-h2` は relay の capsule 対応に依存する経路である
/// (draft-ietf-moq-transport-23 §6.2 (Session establishment) は HTTP/2 上の WebTransport も
/// 許容する)。tobi-quic はすべての対応プラットフォームで `wt-h3` を提供する。
///
/// 解決の規則は次のとおりである。
///
/// - fragment に `connection` が無ければ `explicit` (`--transport` の指定) を使い、省略時は
///   native QUIC にする
/// - `connection=q` と native QUIC、`connection=wt` と WebTransport (`wt-h3` / `wt-h2`) は
///   整合するため `explicit` をそのまま使う
/// - `connection` と `explicit` が矛盾する場合はエラーにする。`connection` は接続種別を MUST で
///   指定するため、`explicit` で上書きできない (`explicit` を優先して fragment を無視することは
///   許されない)
/// - `connection=q` と `connection=wt` が同時に指定された場合はエラーにする。§11.1.1 は `q` に
///   Native QUIC、`wt` に WebTransport を MUST で対応づけており、同じ `connection` が両方を
///   要求すると 2 つの MUST が両立しない。§11.1.1 の union (`If multiple ranges are specified
///   within the same URL for the same parameter, the client MUST process the union of those
///   ranges.`) は値域 (range) を対象とした規則であり `connection` には適用しないため、
///   [`shiguredo_moqt::msf::uri::MsfFragment::connection_types`] は `connection` の値を出現順にすべて返すだけである。
///   moq-pub / moq-sub はその結果を見て両立しない組み合わせを拒否する
/// - `--transport auto` は [`Transport::Auto`] を返す。候補の展開と競争は [`connect`] が行う。
///   `connection=q` と組み合わせた場合は native QUIC だけを、`connection=wt` と組み合わせた
///   場合は `wt-h3` / `wt-h2` を競争する。`connection` が無い場合は `quic` / `wt-h3` /
///   `qmux` / `wt-h2` を競争する ([`Transport::Auto`] の doc を参照する)
///
/// 値域の検証 (`q` / `wt` 以外の拒否) は
/// [`shiguredo_moqt::msf::uri::MsfFragment::connection_types`] が行う。
///
/// # Errors
///
/// - `connection` に `q` / `wt` 以外の値がある: fragment の解釈エラー
/// - `connection` と `--transport` が矛盾する: どちらを優先するかを決められないためエラー
/// - `connection=q` と `connection=wt` が同時に指定されている: 両立しないためエラー
pub fn resolve_transport(
    explicit: Option<Transport>,
    url: &ServerUrl,
) -> Result<Transport, String> {
    let mut requires_quic = false;
    let mut requires_webtransport = false;
    if let Some(msf) = url.msf.as_ref() {
        for connection in msf.connection_types().map_err(|e| e.to_string())? {
            match connection {
                MsfConnectionType::Quic => requires_quic = true,
                MsfConnectionType::WebTransport => requires_webtransport = true,
            }
        }
    }
    if requires_quic && requires_webtransport {
        return Err(
            "'connection=q' and 'connection=wt' cannot be used together: draft-ietf-moq-msf-02 \
             §11.1.1 mandates a native QUIC connection for 'q' and a WebTransport connection for \
             'wt' (remove one of them from --url)"
                .to_string(),
        );
    }
    // fragment が要求する接続種別。`wt` は WebTransport の実装を指定しないため WebTransport と
    // して扱い、実装は `explicit` (省略時は `wt-h3`) で選ぶ
    let required = if requires_quic {
        Some(MsfConnectionType::Quic)
    } else if requires_webtransport {
        Some(MsfConnectionType::WebTransport)
    } else {
        None
    };
    match (required, explicit) {
        (None, explicit) => Ok(explicit.unwrap_or(Transport::Quic)),
        (Some(MsfConnectionType::Quic), None) => Ok(Transport::Quic),
        (Some(MsfConnectionType::Quic), Some(explicit @ (Transport::Quic | Transport::Auto))) => {
            Ok(explicit)
        }
        (Some(MsfConnectionType::Quic), Some(explicit)) => Err(format!(
            "--transport {} conflicts with 'connection=q' in --url: draft-ietf-moq-msf-02 \
             §11.1.1 mandates a native QUIC connection (remove --transport or the 'connection' \
             parameter)",
            explicit.as_str()
        )),
        (Some(MsfConnectionType::WebTransport), None) => Ok(Transport::WtH3),
        (
            Some(MsfConnectionType::WebTransport),
            Some(explicit @ (Transport::WtH3 | Transport::WtH2 | Transport::Auto)),
        ) => Ok(explicit),
        (Some(MsfConnectionType::WebTransport), Some(explicit)) => Err(format!(
            "--transport {} conflicts with 'connection=wt' in --url: draft-ietf-moq-msf-02 \
             §11.1.1 mandates a WebTransport connection (use --transport wt-h3 or wt-h2)",
            explicit.as_str()
        )),
    }
}

/// 名前解決 (`getaddrinfo`) の待ち時間の上限
///
/// `tokio::net::lookup_host` は OS のリゾルバに委譲するため、リゾルバが応答しないと
/// 数十秒から数分ブロックする。セッションのタイムアウトより前に解決を打ち切る。
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// authority を解決して接続先の `SocketAddr` の列を得る
///
/// host が IP リテラルなら `SocketAddr` に直接パースして 1 件の列にし、ホスト名なら
/// `tokio::net::lookup_host` で解決した結果を解決順のまま列にする。ポートが省略された
/// authority は既定ポート 443 を使う (draft-ietf-moq-transport-23 §6.1.2)。
///
/// 名前解決は `RESOLVE_TIMEOUT` で打ち切る。打ち切った場合は
/// [`TransportError::ResolutionFailed`] になり、接続を試みずに終わる。
/// IP リテラルは OS のリゾルバを通さないため、このタイムアウトの影響を受けない。
///
/// # Errors
///
/// authority を解釈できない場合は [`TransportError::InvalidAuthority`]、
/// 名前解決が失敗した場合・`RESOLVE_TIMEOUT` を超えた場合・解決結果が
/// 0 件の場合は [`TransportError::ResolutionFailed`] になる。
// テスト方針: IP リテラルと `localhost` の経路は単体テストで固定し、タイムアウトの
// 行使は resolver を差し替える単体テスト (応答しない resolver を future で置き換える) と、
// タイムアウト値を一時的に縮めた実機確認で確認する。
pub async fn resolve_socket_addrs(authority: &str) -> Result<Vec<SocketAddr>, TransportError> {
    resolve_socket_addrs_within(authority, RESOLVE_TIMEOUT).await
}

/// authority をタイムアウト付きで解決する (実 DNS を注入する薄いラッパー)
///
/// 実 DNS ([`tokio::net::lookup_host`]) を [`resolve_socket_addrs_with`] に渡して解決する。
/// resolver を差し替えてタイムアウト経路を決定的に固定する単体テストは
/// [`resolve_socket_addrs_with`] を直接使うため、この関数は既存の呼び出し点を
/// 変えないためのラッパーである。
/// 公開 API は `RESOLVE_TIMEOUT` を渡す [`resolve_socket_addrs`] だけにする。
async fn resolve_socket_addrs_within(
    authority: &str,
    timeout: Duration,
) -> Result<Vec<SocketAddr>, TransportError> {
    // 本体は resolver を差し替えられる core 関数に委ねる。実 DNS の経路は
    // `tokio::net::lookup_host` を注入する形で変わらない
    resolve_socket_addrs_with(authority, timeout, |addr_text| {
        tokio::net::lookup_host(addr_text)
    })
    .await
}

/// authority をタイムアウト付きで解決する (resolver を注入する本体)
///
/// `lookup` は socket addr 文字列を受け取り、解決済みアドレスの列を返す future を作る。
/// resolver を差し替えられるのは、応答しないリゾルバを実際の OS リゾルバでは用意できない
/// 環境でも、タイムアウトの行使の経路を単体テストで決的に固定できるようにするためである
/// ([`connect_with_fallback`] の注入クロージャと同じ方式)。実 DNS による解決は
/// [`resolve_socket_addrs_within`] 経由でのみ行う。
async fn resolve_socket_addrs_with<F, Fut, I>(
    authority: &str,
    timeout: Duration,
    lookup: F,
) -> Result<Vec<SocketAddr>, TransportError>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<I>>,
    I: Iterator<Item = SocketAddr>,
{
    let parts =
        authority_parts(authority).map_err(|e| TransportError::InvalidAuthority(e.to_string()))?;
    let addr_text = parts.socket_addr_string();

    let addrs = if let Ok(addr) = addr_text.parse::<SocketAddr>() {
        vec![addr]
    } else {
        let resolved = tokio::time::timeout(timeout, lookup(addr_text))
            .await
            .map_err(|_| {
                resolve_failed(
                    authority,
                    &format!("name resolution timed out after {timeout:?}"),
                )
            })?
            .map_err(|e| resolve_failed(authority, &e.to_string()))?;
        let addrs: Vec<SocketAddr> = resolved.collect();
        if addrs.is_empty() {
            return Err(resolve_failed(authority, "no address"));
        }
        addrs
    };

    tracing::info!("Resolved {authority} to {addrs:?}");
    Ok(addrs)
}

/// 解決した接続先の列を順に試して接続を確立する
///
/// 名前解決の結果は環境依存の順序で返るため、先頭のアドレスへの接続が失敗したら
/// 次のアドレスを試す。`localhost` が IPv6 と IPv4 の両方に解決される環境では、
/// IPv4 のみ待ち受ける relay へ接続するために必要になる。
///
/// 並行接続 (Happy Eyeballs) と再解決は行わず、解決結果の順序どおりに順次試行する。
/// `connect` は各試行で 1 回呼ばれ、試行したアドレスは常に info ログに残す。
/// すべての試行が失敗した場合は最後の失敗を返す。
///
/// [`connect`] はこの関数ではなく、アドレスとトランスポートを Happy Eyeballs v3 で
/// 競争させる。この関数は並行競争を行わない汎用ヘルパーとして残している。
///
/// # Errors
///
/// 名前解決に失敗した場合と、`connect` がすべてのアドレスで失敗した場合はエラーになる。
pub async fn connect_with_fallback<T, E, F, Fut>(authority: &str, connect: F) -> Result<T, E>
where
    E: From<TransportError> + std::fmt::Display,
    F: FnMut(SocketAddr) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let addrs = resolve_socket_addrs(authority).await?;
    try_resolved_addrs(authority, &addrs, connect).await
}

/// 解決済みの空でないアドレス列を順に試す
async fn try_resolved_addrs<T, E, F, Fut>(
    authority: &str,
    addrs: &[SocketAddr],
    mut connect: F,
) -> Result<T, E>
where
    E: std::fmt::Display,
    F: FnMut(SocketAddr) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut last: Option<E> = None;
    for &addr in addrs {
        tracing::info!("Connecting to {addr} (authority {authority})");
        match connect(addr).await {
            Ok(connected) => return Ok(connected),
            Err(error) => {
                // 失敗した試行もログに残し、次に試すアドレスがあることを分かるようにする
                tracing::warn!("Failed to connect to {addr}: {error}");
                last = Some(error);
            }
        }
    }
    // 解決結果が 0 件の場合は resolve_socket_addrs が失敗するため last は必ず埋まる
    Err(last.expect("resolve_socket_addrs must return at least one address"))
}

/// GOAWAY の New Session URI から移行先を決める
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) / §6.6.1 (Graceful Session Migration) に従う。
///
/// - control stream の GOAWAY (`on_request_stream` が `None`) は session 全体を移行する
///   ([`MigrationScope::Session`])。
/// - request stream の GOAWAY (`on_request_stream` が `Some`) は当該 request だけを移行する
///   対象として返す ([`MigrationScope::Request`])。request 単位の移行は呼び出し側が
///   side session を確立して行う。URI が不正な場合は session を維持できるよう
///   `Ok(None)` にする。
/// - `new_session_uri` が空のときは現在の URL を再利用する (空 URI は request stream の
///   GOAWAY でも「現在の session で再発行する」ことを意味する)。
/// - 非空のときは [`shiguredo_moqt::moqt_uri::parse_url`] と同じ規則で解釈し、そのあと authority に userinfo
///   (`user@host`) を含まないことを確認する。userinfo はパスワードなどの機密値を含み得て、
///   移行先としてログに表示し得るため、request 単位では `Ok(None)`、session 単位では
///   エラーにする。認可トークン (`cat`) は
///   **現在の URL と同じ origin (host / port) のときだけ** 引き継ぐ。別 origin へ
///   credential を送らないためである。移行先が自前の `cat` を持つ場合はそちらを優先する。
///
/// 移行先 URI の `connection` (draft-ietf-moq-msf-02 §11.1.1) と msf の track-identifier は
/// ここでは解釈しない。接続経路は呼び出し側が [`resolve_transport`] で現在の解決結果と
/// 矛盾しないことを確認し、track 名は購読 / 配信の張り直しで使う既存の指定をそのまま使う。
///
/// # Errors
///
/// control stream の GOAWAY で `new_session_uri` が UTF-8 でない場合、[`shiguredo_moqt::moqt_uri::parse_url`] が
/// 解釈できない場合、authority に userinfo を含む場合に [`TransportError`] になる。
/// request stream の GOAWAY では同じ入力で `Ok(None)` になり、session を維持する。
pub fn migration_target(
    new_session_uri: &[u8],
    on_request_stream: Option<u64>,
    current: &ServerUrl,
) -> Result<Option<MigrationTarget>, TransportError> {
    let scope = match on_request_stream {
        Some(request_id) => MigrationScope::Request(request_id),
        None => MigrationScope::Session,
    };
    if new_session_uri.is_empty() {
        return Ok(Some(MigrationTarget {
            scope,
            url: current.clone(),
        }));
    }
    let uri = match std::str::from_utf8(new_session_uri) {
        Ok(uri) => uri,
        Err(e) => {
            if on_request_stream.is_some() {
                // request 単位移行では移行先を決められない。URI が壊れていても session を
                // 維持し、該当 request の終端は peer / Session の deadline に任せる。
                return Ok(None);
            }
            return Err(TransportError::Internal(format!(
                "new session URI is not UTF-8: {e}"
            )));
        }
    };
    let mut target = match parse_url(uri) {
        Ok(target) => target,
        Err(e) => {
            if on_request_stream.is_some() {
                return Ok(None);
            }
            // parse_url のエラーは URL の実値を含まないため、URI を付け直さない。
            // New Session URI は peer が供給し、query / fragment に認可トークンを
            // 含み得る (draft-ietf-moq-msf-02 §11.5.2)
            return Err(TransportError::Internal(format!(
                "invalid new session URI: {e}"
            )));
        }
    };
    // authority に userinfo を含む New Session URI は受け付けない。パスワードなどの機密値を
    // 保持し、移行先としてログに表示し得るため (RFC 3986 §3.2.1)。接続時の authority_parts でも
    // 拒否するが、移行の判断とログ出力より前にここで落とす
    if target.authority.contains('@') {
        if on_request_stream.is_some() {
            return Ok(None);
        }
        return Err(TransportError::Internal(
            "invalid new session URI: userinfo is not supported".to_string(),
        ));
    }
    // 認可トークンは同一 origin のときだけ引き継ぐ。別 origin へ送ると credential の
    // 漏洩になるため、移行先ではトークンを再取得する (再取得は
    // draft-ietf-moq-msf-02 §11.5.4 の対象)。
    if target.cat_tokens.is_empty() && same_origin(&target, current) {
        target.cat_tokens = current.cat_tokens.clone();
    }
    Ok(Some(MigrationTarget { scope, url: target }))
}

/// 移行先の適用範囲
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationScope {
    /// control stream の GOAWAY。session 全体を移行する
    Session,
    /// request stream の GOAWAY。指定した request だけを移行する
    Request(u64),
}

/// GOAWAY が示す移行先
#[derive(Debug, Clone)]
pub struct MigrationTarget {
    /// 移行の適用範囲
    pub scope: MigrationScope,
    /// 移行先の URL
    pub url: ServerUrl,
}

/// GOAWAY の Timeout を移行期限として管理する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の Timeout は、GOAWAY を送った側が
/// セッションを閉じるまで待つ時間 (ミリ秒) である。受信側は「GOAWAY を受信した時刻 +
/// Timeout」を移行期限として扱い、期限を過ぎたら移行を打ち切る。
///
/// Timeout が 0 のときは送信側に specific timeout が無いことを意味する
/// ("the recipient SHOULD migrate as quickly as possible")。期限なしで無限に再試行しないよう、
/// ローカルの既定値 ([`Self::DEFAULT_TIMEOUT`]) を使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationDeadline {
    /// 移行を打ち切る時刻
    deadline: Instant,
    /// Timeout 0 のためローカル既定値を用いたか
    local_default: bool,
}

impl MigrationDeadline {
    /// Timeout 0 のときに使うローカル既定の移行期限
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

    /// Timeout の上限
    ///
    /// 仕様上は任意のミリ秒を受け取れるが、移行期限として 24 時間を超える値は扱わない。
    /// `Instant` の加算でオーバーフローさせないための防御でもある。
    pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

    /// GOAWAY の受信時刻と Timeout から期限を作る
    pub fn after_goaway(received_at: Instant, timeout_ms: u64) -> Self {
        let (timeout, local_default) = if timeout_ms == 0 {
            (Self::DEFAULT_TIMEOUT, true)
        } else {
            (
                Duration::from_millis(timeout_ms).min(Self::MAX_TIMEOUT),
                false,
            )
        };
        Self {
            deadline: received_at + timeout,
            local_default,
        }
    }

    /// 指定時刻から見た残り時間
    pub fn remaining_at(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }

    /// 指定時刻で期限切れか
    pub fn expired_at(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// 現在時刻から見た残り時間
    pub fn remaining(&self) -> Duration {
        self.remaining_at(Instant::now())
    }

    /// 現在時刻で期限切れか
    pub fn expired(&self) -> bool {
        self.expired_at(Instant::now())
    }

    /// Timeout 0 のためローカル既定値を使ったか
    pub fn uses_local_default(&self) -> bool {
        self.local_default
    }
}

/// 移行先への接続を再試行するときの待ち時間
///
/// 移行は GOAWAY の Timeout 内に完了させる必要がある。初回は短い待ち時間で試し、
/// 失敗するたびに倍にする。上限を設けて、期限までに複数回試せるようにする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// 初回の待ち時間
    pub initial_delay: Duration,
    /// 待ち時間の上限
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(2),
        }
    }
}

impl RetryPolicy {
    /// `attempt` 回目 (0 始まり) の待ち時間を返す
    ///
    /// 同期した再試行を避けるため、指数バックオフの範囲内で 0 から 1/4 の jitter を加える。
    /// jitter は暗号用途ではなく、同時に移行するクライアントの再試行をずらすためだけに使う。
    pub fn delay(&self, attempt: u32) -> Duration {
        let factor = 1u32 << attempt.min(16);
        let base = self
            .initial_delay
            .saturating_mul(factor)
            .min(self.max_delay);
        base + jitter(base / 4)
    }
}

/// `max` 以下の擬似乱数を作る
fn jitter(max: Duration) -> Duration {
    if max.is_zero() {
        return Duration::ZERO;
    }
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    hasher.write_u64(nanos);
    Duration::from_millis(hasher.finish() % (max.as_millis() as u64 + 1))
}

/// 移行先への接続エラーが再試行可能か
///
/// URI / authority の解釈エラー、プロトコル交渉の失敗、認可に起因する 4xx 応答は
/// 同じ設定で再試行しても成功しないため除外する。ネットワーク到達不能、名前解決の一時失敗、
/// 5xx / 429 などは再試行する。
pub fn is_retryable_connect_error(error: &TransportError) -> bool {
    match error {
        TransportError::InvalidAuthority(_) => false,
        TransportError::ProtocolNegotiationFailed { .. } => false,
        TransportError::Moqt(_)
        | TransportError::InvalidState(_)
        | TransportError::Unsupported(_)
        | TransportError::Internal(_) => false,
        TransportError::ConnectFailed { status } => {
            matches!(status, None | Some(408 | 425 | 429) | Some(500..=599))
        }
        TransportError::Quic(_)
        | TransportError::ResolutionFailed(_)
        | TransportError::Transport(_)
        | TransportError::Http3(_)
        | TransportError::Http2(_)
        | TransportError::WtH2(_)
        | TransportError::Qmux(_)
        | TransportError::ConnectionClosed
        | TransportError::PeerSessionClosed { .. }
        | TransportError::StreamReset { .. }
        | TransportError::StreamClosed => true,
    }
}

/// 移行期限まで接続を再試行する
///
/// 1 回の試行が移行期限を超えて待ち続けないよう、[`tokio::time::timeout`] で残り時間を
/// 上限にする。再試行不能なエラーはそのまま返し、期限切れの場合は最後のエラーを返す。
///
/// # Errors
///
/// 再試行不能なエラー、または移行期限までに接続できなかった場合に [`TransportError`] になる。
pub async fn connect_with_retry(
    params: &ConnectParams<'_>,
    deadline: MigrationDeadline,
    policy: RetryPolicy,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<
    (
        crate::moqt_client::MoqtClient,
        crate::transport::StreamAcceptor,
    ),
    TransportError,
> {
    let mut attempt = 0u32;
    let mut last_error = None;
    loop {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(last_error.unwrap_or_else(|| {
                TransportError::Internal("migration deadline expired".to_string())
            }));
        }
        match tokio::time::timeout(remaining, connect(params, task_monitor)).await {
            Ok(Ok(connected)) => return Ok(connected),
            Ok(Err(error)) if !is_retryable_connect_error(&error) => return Err(error),
            Ok(Err(error)) => {
                tracing::warn!("Migration connection attempt failed: {error}");
                last_error = Some(error);
            }
            Err(_) => {
                tracing::warn!("Migration connection attempt timed out");
                last_error = Some(TransportError::Internal(
                    "connection attempt timed out".to_string(),
                ));
            }
        }
        let delay = policy.delay(attempt).min(deadline.remaining());
        if delay.is_zero() {
            return Err(last_error.unwrap_or_else(|| {
                TransportError::Internal("migration deadline expired".to_string())
            }));
        }
        tokio::time::sleep(delay).await;
        attempt = attempt.saturating_add(1);
    }
}

/// 短期間に連続する GOAWAY 移行を制限する
///
/// 移行先がまた GOAWAY を返す構成では、移行を無制限に繰り返すと再接続ストームになる。
/// 直近 `window` の間に `max_migrations` 回を超える移行を拒否する。
#[derive(Debug)]
pub struct MigrationLimiter {
    /// 制限を数える時間窓
    window: Duration,
    /// 時間窓内で許す移行回数
    max_migrations: usize,
    /// 移行した時刻 (古い順)
    occurred: VecDeque<Instant>,
}

impl MigrationLimiter {
    /// 制限を設定する
    ///
    /// `max_migrations` が 0 の場合は常に拒否する。呼び出し側が移行を無効化したい場合に使う。
    pub fn new(window: Duration, max_migrations: usize) -> Self {
        Self {
            window,
            max_migrations,
            occurred: VecDeque::new(),
        }
    }

    /// 指定時刻で移行してよいかを判定し、よい場合は記録する
    ///
    /// 時間窓の外に出た記録は捨てる。判定と記録を 1 回で行うため、呼び出し側は
    /// 戻り値が `true` のときだけ移行を開始する。
    pub fn check_and_record(&mut self, now: Instant) -> bool {
        while let Some(front) = self.occurred.front() {
            if now.saturating_duration_since(*front) >= self.window {
                self.occurred.pop_front();
            } else {
                break;
            }
        }
        if self.occurred.len() >= self.max_migrations {
            return false;
        }
        self.occurred.push_back(now);
        true
    }
}

/// 接続の確立に必要な設定
///
/// 接続経路ごとの分岐 (native QUIC / WebTransport over HTTP/3 / WebTransport over HTTP/2 /
/// QMux) は [`connect`] が担う。moq-pub / moq-sub は初回接続と GOAWAY 後の移行の双方で
/// 同じ設定を使う。
#[derive(Debug, Clone)]
pub struct ConnectParams<'a> {
    /// 接続先 (authority / path / MSF fragment / C4M 認可トークン)
    pub url: &'a ServerUrl,
    /// 接続経路 (`--transport` と `--url` の `msf` fragment の `connection` から解決済みの値)
    ///
    /// [`Transport::Auto`] の場合は、`connect` が URL とビルドに応じて候補を展開し、
    /// Happy Eyeballs v3 で競争させる。
    pub transport: Transport,
    /// TLS の CA 証明書パス
    ///
    /// 指定すると、その証明書だけをルートとしてサーバー証明書を検証する。省略した場合は
    /// `rustls-platform-verifier` で検証する。[`Self::insecure`] と同時には指定できない。
    pub cert: Option<&'a str>,
    /// 証明書検証をスキップする (開発用)
    ///
    /// true の場合はサーバー証明書を検証しない。接続時に警告ログを出す。
    /// [`Self::cert`] と同時には指定できない。
    pub insecure: bool,
    /// SETUP の MOQT IMPLEMENTATION (option type 0x07) に載せる実装名
    pub impl_name: &'a str,
    /// SETUP の MAX_FILTER_RANGES (option type 0x06) に載せる上限
    ///
    /// `Some(n)` のとき option を n で載せ、`None` のときは載せない (既存の未宣言、
    /// 既定 0 を保つ)。n は 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS / FETCH に対する
    /// 全 Range Filter の Range 総数で、FILL_PARAMETERS 内側の Range Filter も含む。
    pub max_filter_ranges: Option<u64>,
    /// WebTransport 経路で datagram の継続受信を有効にする (subscriber が使う)
    pub receive_datagrams: bool,
    /// QMux 経路で送る予定の datagram の上限 (MOQT メッセージ全体の長さ。publisher が使う)
    ///
    /// QMux は DATAGRAM の送信失敗を呼び出し元へ返さないため、ピアが広告した
    /// `max_datagram_frame_size` に収まるかを接続確立時に確認して警告する。`None` は
    /// datagram を送らない経路 (subscriber) を表す。
    pub datagram_max_size: Option<usize>,
    /// Multipath QUIC (RFC 10069) の設定
    ///
    /// [`MultipathOptions::mode`] が [`MultipathMode::Off`](crate::multipath::MultipathMode::Off)
    /// の場合は Multipath QUIC を広告しない。有効にできるのは tobi-quic のネイティブ QUIC
    /// 経路だけであり、WebTransport / QMux を選ぶと [`TransportError::Unsupported`] になる。
    /// Windows では tobi-quic が Multipath QUIC を実装していないため使えない。
    pub multipath: MultipathOptions,
    /// Happy Eyeballs v3 の設定
    ///
    /// [`Transport::Auto`] と、アドレスが複数ある場合の競争に使う。既定値は
    /// draft-ietf-happy-happyeyeballs-v3-06 §10 の推奨値である。
    pub happy_eyeballs: happy_eyeballs::Config,
}

/// URL と接続設定から MOQT セッションを確立する
///
/// 名前解決したアドレスと、`params.transport` で指定した経路の候補を Happy Eyeballs v3 の
/// 手順で試し、最初にトランスポートが確立した候補を採用する。そこで MOQT の SETUP を交換する。
/// SETUP が失敗した場合は、別の候補を試さずエラーを返す。
/// 成功時は [`MoqtClient`](crate::moqt_client::MoqtClient) と data stream を受信する
/// [`StreamAcceptor`](crate::transport::StreamAcceptor) を返す。
///
/// `params.transport` が [`Transport::Auto`] の場合は、URL の `msf` fragment の
/// `connection` とビルドで利用できる経路から候補を展開し、Happy Eyeballs v3
/// (draft-ietf-happy-happyeyeballs-v3-06) の手順で競争させる。候補の並びと成功判定は
/// [`Transport::Auto`] の doc を参照する。競争の勝者だけで SETUP を交換するため、
/// SETUP の失敗は別の候補へのフォールバックを起こさない (draft-ietf-happy-happyeyeballs-v3-06
/// §6.1 は成功判定をアプリケーションに委ねる)。
///
/// 証明書の検証方法は [`ConnectParams`] で決める。`cert` も `insecure` も指定されない
/// 場合は `rustls-platform-verifier` で検証する。`insecure` を指定したときだけ検証を
/// スキップし、その旨を試行ごとに警告する。`cert` と `insecure` を同時に指定すると、
/// 名前解決より前にエラーを返す。
///
/// Multipath のデータスケジューラー、ACK 返送パス、再送ポリシー、損失検出、明示パスの
/// いずれかを明示した場合、ピアが Multipath QUIC を広告しない接続は
/// [`TransportError::Unsupported`] になる。
///
/// # Errors
///
/// 名前解決に失敗した場合、接続の確立に失敗した場合、SETUP の交換に失敗した場合、
/// 証明書の読み込みやプラットフォームの証明書検証器の初期化に失敗した場合、
/// `cert` と `insecure` を同時に指定した場合は [`TransportError`] になる。
pub async fn connect(
    params: &ConnectParams<'_>,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<
    (
        crate::moqt_client::MoqtClient,
        crate::transport::StreamAcceptor,
    ),
    TransportError,
> {
    // CA 証明書での検証と検証のスキップは同時に指定できない。どちらを優先するかを
    // 決められないため、接続を試みる前にエラーにする。
    if params.cert.is_some() && params.insecure {
        return Err(TransportError::InvalidState(
            "cert and insecure cannot be used together; specify either a CA certificate or insecure mode"
                .to_string(),
        ));
    }
    // Multipath QUIC は tobi-quic のネイティブ QUIC 経路だけが使う。設定の誤りを接続の
    // 試行より前に返し、候補の競争で無駄に接続しないようにする。mode が Off の場合も、
    // Multipath 固有の設定が残っていないことを検証する。
    params
        .multipath
        .validate()
        .map_err(TransportError::InvalidState)?;
    if params.multipath.mode.is_enabled() {
        if let Some(reason) = multipath_unavailable_reason() {
            return Err(TransportError::Unsupported(reason.to_string()));
        }
        if params.transport != Transport::Quic {
            return Err(TransportError::Unsupported(
                "multipath QUIC is only available for native QUIC (--transport quic)".to_string(),
            ));
        }
    }
    let addrs = resolve_socket_addrs(&params.url.authority).await?;
    connect_resolved(params, task_monitor, &addrs).await
}

/// アドレス試行で確立した、MOQT SETUP 未交換のトランスポート
enum ConnectedTransport {
    Quic(crate::quic::Connected, crate::quic::StopSendingReceiver),
    // WtSession は tobi_quic::Connection を保持するため他の variant より大きい。
    // この enum は接続競争の候補ごとに 1 回だけ作られてすぐ分解される値であり、
    // サイズ差によるスタック消費を避ける目的で Box に収める。
    WtH3(Box<crate::webtransport_h3::WtSession>),
    WtH2(crate::webtransport_h2::WtH2Session),
    Qmux(crate::qmux::QmuxSession),
}

impl ConnectedTransport {
    /// 競争に負けた確立済みの接続を閉じる
    ///
    /// 競争の勝者が決まったとき、`JoinSet` にはすでに確立まで完了した負け候補が残って
    /// いることがある。それを drop するだけでは、経路によっては接続を保持する
    /// タスクが残り、idle timeout までソケットとドライバが残る。ここで明示的に閉じる。
    fn close(self) {
        match self {
            Self::Quic(connection, _) => connection.close(),
            Self::WtH3(session) => session.discard(),
            Self::WtH2(session) => session.discard(),
            Self::Qmux(session) => session.discard(),
        }
    }
}

/// 接続競争の各試行が所有する接続設定
///
/// [`ConnectParams`] は参照を持つため、競争の各タスクへそのまま渡せない。試行に必要な値
/// だけを所有権付きで複製する。認可トークン
/// (`shiguredo_moqt::moqt_uri::ServerUrl::cat_tokens`) は URL の一部として
/// 複製するが、ログには出さない。
struct AttemptContext {
    /// 接続先 (authority / path / MSF fragment / C4M 認可トークン)
    url: ServerUrl,
    /// TLS の CA 証明書パス
    cert: Option<String>,
    /// 証明書検証をスキップするか
    insecure: bool,
    /// WebTransport 経路で datagram の継続受信を有効にするか
    receive_datagrams: bool,
    /// Multipath QUIC の設定
    multipath: MultipathOptions,
}

/// URL の `msf` fragment の `connection` から q / wt の要求を取り出す
///
/// 戻り値は (`connection=q` があるか, `connection=wt` があるか)。`connection` が無い場合は
/// `(false, false)`。両方が指定されている場合と値が不正な場合はエラーになる
/// (draft-ietf-moq-msf-02 §11.1.1)。
fn connection_requirements(url: &ServerUrl) -> Result<(bool, bool), TransportError> {
    let Some(msf) = url.msf.as_ref() else {
        return Ok((false, false));
    };
    let mut requires_quic = false;
    let mut requires_webtransport = false;
    for connection in msf
        .connection_types()
        .map_err(|e| TransportError::InvalidState(format!("invalid 'connection' parameter: {e}")))?
    {
        match connection {
            MsfConnectionType::Quic => requires_quic = true,
            MsfConnectionType::WebTransport => requires_webtransport = true,
        }
    }
    if requires_quic && requires_webtransport {
        return Err(TransportError::InvalidState(
            "'connection=q' and 'connection=wt' cannot be used together: \
             draft-ietf-moq-msf-02 §11.1.1 mandates a native QUIC connection for 'q' and a \
             WebTransport connection for 'wt'"
                .to_string(),
        ));
    }
    Ok((requires_quic, requires_webtransport))
}

/// [`Transport::Auto`] を具体的なトランスポートの優先順へ展開する
///
/// `connection` が無い場合は QUIC を TCP より優先し (draft-ietf-happy-happyeyeballs-v3-06 §3)、
/// 同一の QUIC 系では層の少ない native QUIC を先にする。`connection=q` は
/// draft-ietf-moq-msf-02 §11.1.1 が Native QUIC を MUST で要求するため `quic` だけにする
/// (QMux は TCP+TLS 上で QUIC のストリーム操作を多重化する経路であり、Native QUIC ではない)。
/// `connection=wt` は `wt-h3` / `wt-h2` を HTTP/3 優先で競争する。
fn candidate_transports(
    requested: Transport,
    url: &ServerUrl,
) -> Result<Vec<Transport>, TransportError> {
    if requested != Transport::Auto {
        return Ok(vec![requested]);
    }

    let (requires_quic, requires_webtransport) = connection_requirements(url)?;
    let mut transports = Vec::new();
    if requires_quic {
        transports.push(Transport::Quic);
    } else if requires_webtransport {
        transports.push(Transport::WtH3);
        transports.push(Transport::WtH2);
    } else {
        transports.push(Transport::Quic);
        transports.push(Transport::WtH3);
        transports.push(Transport::Qmux);
        transports.push(Transport::WtH2);
    }
    Ok(transports)
}

/// トランスポートが確立するまで候補を競争させ、採用した接続でだけ MOQT SETUP を交換する
async fn connect_resolved(
    params: &ConnectParams<'_>,
    task_monitor: &tokio_metrics::TaskMonitor,
    addrs: &[SocketAddr],
) -> Result<
    (
        crate::moqt_client::MoqtClient,
        crate::transport::StreamAcceptor,
    ),
    TransportError,
> {
    use crate::moqt_client::MoqtClient;

    let url = params.url;
    let authority = &url.authority;
    // 自動選択では候補ごとに別の接続を作る (§6)。試行に必要な値は所有権付きで複製し、
    // 各タスクが参照を跨がないようにする
    let context = std::sync::Arc::new(AttemptContext {
        url: url.clone(),
        cert: params.cert.map(str::to_string),
        insecure: params.insecure,
        receive_datagrams: params.receive_datagrams,
        multipath: params.multipath.clone(),
    });
    let config = params.happy_eyeballs.clone().sanitized();
    let transports = candidate_transports(params.transport, url)?;
    let groups: Vec<happy_eyeballs::CandidateGroup<Transport>> = transports
        .iter()
        .map(|&transport| happy_eyeballs::CandidateGroup {
            transport,
            addrs: addrs.to_vec(),
        })
        .collect();
    tracing::debug!(
        config = ?config,
        transports = ?transports,
        "Happy Eyeballs: connection candidates"
    );
    let connection = crate::connection_race::race(
        groups,
        config,
        task_monitor,
        move |candidate| {
            let context = std::sync::Arc::clone(&context);
            let task_monitor = task_monitor.clone();
            async move {
                connect_transport(&context, candidate.transport, candidate.addr, &task_monitor)
                    .await
            }
        },
        |connected| connected.close(),
    )
    .await
    .map_err(|failure| match failure {
        crate::connection_race::RaceFailure::NoCandidates => TransportError::Unsupported(
            "no connection candidate is available for this URL".to_string(),
        ),
        crate::connection_race::RaceFailure::Attempt(error) => error,
        crate::connection_race::RaceFailure::Task(error) => TransportError::Internal(format!(
            "Happy Eyeballs connection attempt task failed: {error}"
        )),
        crate::connection_race::RaceFailure::Internal(reason) => {
            TransportError::Internal(reason.to_string())
        }
    })?;

    // SETUP 失敗をアドレス試行に戻すと、同じ SETUP を別の接続へ送り直してしまう。
    match connection {
        ConnectedTransport::Quic(connection, stop_sending_rx) => {
            MoqtClient::establish_quic(
                connection,
                stop_sending_rx,
                &url.path,
                authority,
                params.impl_name,
                &url.cat_tokens,
                params.max_filter_ranges,
                task_monitor,
            )
            .await
        }
        ConnectedTransport::WtH3(session) => {
            MoqtClient::establish_wt(
                *session,
                params.impl_name,
                &url.cat_tokens,
                params.max_filter_ranges,
                task_monitor,
            )
            .await
        }
        ConnectedTransport::WtH2(session) => {
            MoqtClient::establish_wt_h2(
                session,
                params.impl_name,
                &url.cat_tokens,
                params.max_filter_ranges,
                task_monitor,
            )
            .await
        }
        ConnectedTransport::Qmux(session) => {
            // 制御ストリームを開いた後はピアのトランスポートパラメータが届いている
            // ため、確立直後に datagram の上限を確認できる。
            let handle = std::sync::Arc::clone(&session.handle);
            let connected = MoqtClient::establish_qmux(
                session,
                &url.path,
                authority,
                params.impl_name,
                &url.cat_tokens,
                params.max_filter_ranges,
                task_monitor,
            )
            .await?;
            crate::qmux::warn_if_datagram_too_large(&handle, params.datagram_max_size);
            Ok(connected)
        }
    }
}

/// 指定アドレスの指定トランスポートだけを確立する。MOQT のストリームは開かない
///
/// 競争の各タスクから呼ばれるため、`context` は所有権付きの設定だけを持つ。MOQT 層の
/// 確立 (`establish_*`) は競争の勝者だけで行う。
async fn connect_transport(
    context: &AttemptContext,
    transport: Transport,
    socket_addr: SocketAddr,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<ConnectedTransport, TransportError> {
    let url = &context.url;
    let server_name = host_from_authority(&url.authority);
    match transport {
        Transport::Quic => {
            let (connection, stop_sending_rx) = crate::quic::connect(
                socket_addr,
                server_name,
                context.cert.as_deref(),
                context.insecure,
                &context.multipath,
            )
            .await?;
            Ok(ConnectedTransport::Quic(connection, stop_sending_rx))
        }
        Transport::WtH3 => {
            // draft-ietf-webtrans-http3-17 §3.1 / §9.2: draft-17 の codepoint だけを
            // 広告する。旧 codepoint だけの peer は wait_for_peer_settings が
            // InvalidState で拒否する。
            let mut client_config =
                crate::webtransport_h3::ClientConfig::new(socket_addr, server_name)
                    // :authority は target URI の表記どおり渡す
                    // (draft-ietf-webtrans-http3-16 §3.2)。
                    .authority(&url.authority)
                    .enable_webtransport(crate::webtransport_h3::wt_h3_settings());
            if context.receive_datagrams {
                // subscriber は datagram を継続受信するためバックグラウンドタスクを起動する。
                client_config = client_config.receive_datagrams();
            }
            client_config =
                apply_tls_config_h3(client_config, context.cert.as_deref(), context.insecure)?;
            let session =
                crate::webtransport_h3::WtClient::connect(client_config, &url.path).await?;
            Ok(ConnectedTransport::WtH3(Box::new(session)))
        }
        Transport::WtH2 => {
            let mut client_config =
                crate::webtransport_h2::ClientConfig::new(socket_addr, server_name)
                    // :authority は target URI の表記どおり渡す
                    // (draft-ietf-webtrans-http2-16 §3.2)。
                    .authority(&url.authority);
            if context.receive_datagrams {
                // subscriber は datagram を継続受信するためバックグラウンドタスクを起動する。
                client_config = client_config.receive_datagrams();
            }
            client_config =
                apply_tls_config_h2(client_config, context.cert.as_deref(), context.insecure)?;
            let session =
                crate::webtransport_h2::WtH2Client::connect(client_config, &url.path).await?;
            Ok(ConnectedTransport::WtH2(session))
        }
        Transport::Qmux => {
            let session = crate::qmux::connect(
                socket_addr,
                server_name,
                context.cert.as_deref(),
                context.insecure,
                task_monitor,
            )
            .await?;
            Ok(ConnectedTransport::Qmux(session))
        }
        Transport::Auto => Err(TransportError::Internal(
            "Transport::Auto must be expanded into concrete candidates before connecting"
                .to_string(),
        )),
    }
}

/// WebTransport over HTTP/3 の TLS 設定に CA 証明書または検証のスキップを適用する
///
/// `cert` が指定された場合はその CA 証明書で検証する。`insecure` が true の場合は
/// 証明書検証をスキップする (開発用)。どちらも指定されない場合は WebTransport over
/// HTTP/3 の connect が既定の方法で検証する。両方が指定された場合は
/// [`connect`] が事前にエラーにするため、ここでは `insecure` を優先する。
fn apply_tls_config_h3(
    client_config: crate::webtransport_h3::ClientConfig,
    cert: Option<&str>,
    insecure: bool,
) -> Result<crate::webtransport_h3::ClientConfig, TransportError> {
    if insecure {
        // 検証をスキップした旨の警告は、TLS の設定を組み立てるときに一箇所で出す
        return Ok(client_config.insecure());
    }
    match cert {
        Some(cert) => {
            let pem = std::fs::read_to_string(cert).map_err(|e| {
                TransportError::Internal(format!("failed to read certificate '{cert}': {e}"))
            })?;
            Ok(client_config.ca_cert(pem))
        }
        // CA 証明書が無い場合は connect が既定の方法で検証する。
        None => Ok(client_config),
    }
}

/// WebTransport over HTTP/2 の TLS 設定に CA 証明書または検証のスキップを適用する
///
/// `cert` が指定された場合はその CA 証明書で検証する。`insecure` が true の場合は
/// 証明書検証をスキップする (開発用)。どちらも指定されない場合は既定の方法で検証する。
/// 両方が指定された場合は [`connect`] が事前にエラーにするため、
/// ここでは `insecure` を優先する。
fn apply_tls_config_h2(
    client_config: crate::webtransport_h2::ClientConfig,
    cert: Option<&str>,
    insecure: bool,
) -> Result<crate::webtransport_h2::ClientConfig, TransportError> {
    if insecure {
        // 検証をスキップした旨の警告は、TLS の設定を組み立てるときに一箇所で出す
        return Ok(client_config.insecure());
    }
    match cert {
        Some(cert) => {
            let pem = std::fs::read_to_string(cert).map_err(|e| {
                TransportError::Internal(format!("failed to read certificate '{cert}': {e}"))
            })?;
            Ok(client_config.ca_cert(pem))
        }
        // CA 証明書が無い場合は WtH2Client::connect が既定の方法で検証する。
        None => Ok(client_config),
    }
}

/// 名前解決に失敗したことを表すエラーを作る
fn resolve_failed(authority: &str, reason: &str) -> TransportError {
    TransportError::ResolutionFailed(format!("failed to resolve '{authority}': {reason}"))
}

/// 接続先と同じアドレスファミリでローカルソケットを bind するためのアドレス
///
/// `0.0.0.0:0` 固定だと IPv4 ソケットから IPv6 宛に送信できず、IPv6 に解決された
/// 接続先へパケットを送れない。接続先のファミリに合わせる。
pub(crate) fn local_bind_addr(remote: SocketAddr) -> SocketAddr {
    let wildcard = if remote.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    wildcard
        .parse()
        .expect("ワイルドカードアドレスのリテラルを解析できること")
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64ct::{Base64, Encoding};
    use shiguredo_moqt::name::serialize_namespace;

    /// `--transport` の値からトランスポート種別を解決する
    #[test]
    fn transport_parses_supported_values() {
        assert_eq!(
            Transport::parse("quic").expect("quic は受理されること"),
            Transport::Quic
        );

        assert_eq!(
            Transport::parse("wt-h3").expect("wt-h3 は受理されること"),
            Transport::WtH3
        );

        assert_eq!(
            Transport::parse("wt-h2").expect("wt-h2 は受理されること"),
            Transport::WtH2
        );
        assert_eq!(
            Transport::parse("qmux").expect("qmux は受理されること"),
            Transport::Qmux
        );
        assert_eq!(
            Transport::parse("auto").expect("auto は受理されること"),
            Transport::Auto
        );
    }

    /// 未対応の transport 名・表記ゆれ・空文字はエラーにする
    #[test]
    fn transport_rejects_unsupported_values() {
        for value in ["wt_h3", "WT-H3", "h3", ""] {
            let err = Transport::parse(value).expect_err("受理しないこと");
            assert!(
                err.contains("unknown transport"),
                "エラーに理由が含まれること: {err}"
            );
        }
    }

    /// SETUP の PATH option に fragment を含めない (draft-ietf-moq-transport-23 §9.1.2)
    #[test]
    fn setup_options_path_excludes_fragment() {
        let url =
            parse_url("moqt://example.com/app#type:value").expect("URL のパースに成功すること");
        let options = shiguredo_moqt::parameter::build_client_setup_options(
            Some(&url.path),
            Some(&url.authority),
            "impl",
            &[],
            None,
        );
        // PATH option の値そのものを確認する
        assert_eq!(options.path(), Some(b"/app".as_slice()));
        // エンコード全体にも `#` が現れないことを確認する
        let mut encoded = Vec::new();
        options
            .encode(&mut encoded)
            .expect("SETUP option のエンコードに成功すること");
        assert!(
            !encoded.contains(&b'#'),
            "SETUP のどこにも fragment を含めないこと: {encoded:?}"
        );
    }

    /// `Transport::as_str` は `Transport::parse` の逆写像である
    #[test]
    fn transport_as_str_is_the_inverse_of_parse() {
        for transport in [
            Transport::Quic,
            Transport::WtH2,
            Transport::Qmux,
            Transport::Auto,
        ] {
            assert_eq!(
                Transport::parse(transport.as_str()).expect("解釈できること"),
                transport,
                "as_str の結果を parse すると元の値に戻ること: {}",
                transport.as_str()
            );
        }

        assert_eq!(
            Transport::parse(Transport::WtH3.as_str()).expect("解釈できること"),
            Transport::WtH3,
            "as_str の結果を parse すると元の値に戻ること: wt-h3"
        );
    }

    /// `connection=q` / `connection=wt` と `--transport qmux` は矛盾する
    ///
    /// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) の `q` は native QUIC、
    /// `wt` は WebTransport を MUST で要求する。QMux はどちらでもないため、fragment が
    /// 接続種別を指定しているときは `--transport qmux` を受け付けない
    /// (どちらを優先するかを決められないため)。
    #[test]
    fn resolve_transport_rejects_qmux_with_connection_parameter() {
        for connection in ["q", "wt"] {
            let url = parse_url(&format!(
                "moqt://example.com/app#msf:moq-example--video&connection={connection}"
            ))
            .expect("URL のパースに成功すること");
            let err = resolve_transport(Some(Transport::Qmux), &url)
                .expect_err("矛盾するためエラーになること");
            assert!(
                err.contains("--transport qmux conflicts"),
                "エラーに理由が含まれること: {err}"
            );
        }
    }

    /// `connection` が無ければ `--transport qmux` はそのまま使われる
    #[test]
    fn resolve_transport_accepts_qmux_without_connection_parameter() {
        let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
        assert_eq!(
            resolve_transport(Some(Transport::Qmux), &url).expect("受理されること"),
            Transport::Qmux
        );
    }

    /// `connection=q` は native QUIC を要求する
    ///
    /// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) は `connection` で接続種別を
    /// MUST で指定する。`q` は native QUIC である。
    #[test]
    fn resolve_transport_requires_native_quic() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
            .expect("URL を解釈できること");
        assert_eq!(
            resolve_transport(None, &url).expect("接続種別を解決できること"),
            Transport::Quic,
            "connection=q は native QUIC になること"
        );
        // `--transport quic` は fragment と整合するためそのまま使う
        assert_eq!(
            resolve_transport(Some(Transport::Quic), &url).expect("接続種別を解決できること"),
            Transport::Quic,
            "整合する明示はそのまま使われること"
        );
        // WebTransport を明示すると 2 つの MUST が両立しない
        let error = resolve_transport(Some(Transport::WtH3), &url)
            .expect_err("connection=q と --transport wt-h3 はエラーになること");

        assert!(
            error.contains("connection=q"),
            "fragment が要求する接続種別が理由として分かること: {error}"
        );
    }

    /// `connection=wt` は WebTransport を要求し、既定が `wt-h3` になる
    ///
    /// `wt` は WebTransport の実装 (HTTP/3 / HTTP/2) を指定しないため、本実装は `wt-h3` を
    /// 既定にする。
    #[test]
    fn resolve_transport_requires_webtransport_and_defaults_to_wt_h3() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt")
            .expect("URL を解釈できること");

        assert_eq!(
            resolve_transport(None, &url).expect("接続種別を解決できること"),
            Transport::WtH3,
            "connection=wt の既定は wt-h3 であること"
        );

        // WebTransport の実装は `--transport` で選べる
        assert_eq!(
            resolve_transport(Some(Transport::WtH2), &url).expect("接続種別を解決できること"),
            Transport::WtH2,
            "connection=wt と --transport wt-h2 は整合すること"
        );

        assert_eq!(
            resolve_transport(Some(Transport::WtH3), &url).expect("接続種別を解決できること"),
            Transport::WtH3,
            "connection=wt と --transport wt-h3 は整合すること"
        );

        // native QUIC を明示すると 2 つの MUST が両立しない
        let error = resolve_transport(Some(Transport::Quic), &url)
            .expect_err("connection=wt と --transport quic はエラーになること");
        assert!(
            error.contains("connection=wt"),
            "fragment が要求する接続種別が理由として分かること: {error}"
        );
    }

    /// `connection` が無ければ `--transport` の指定を使い、省略時は native QUIC になる
    #[test]
    fn resolve_transport_defaults_to_quic_without_connection() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video")
            .expect("URL を解釈できること");
        assert_eq!(
            resolve_transport(None, &url).expect("接続種別を解決できること"),
            Transport::Quic,
            "connection が無ければ既定は native QUIC であること"
        );
        assert_eq!(
            resolve_transport(Some(Transport::WtH2), &url).expect("接続種別を解決できること"),
            Transport::WtH2,
            "connection が無ければ明示がそのまま使われること"
        );
        // fragment が無い URL でも同じ
        let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
        assert_eq!(
            resolve_transport(None, &url).expect("接続種別を解決できること"),
            Transport::Quic,
            "fragment が無ければ既定は native QUIC であること"
        );

        assert_eq!(
            resolve_transport(Some(Transport::WtH3), &url).expect("接続種別を解決できること"),
            Transport::WtH3,
            "fragment が無ければ明示がそのまま使われること"
        );
    }

    /// `--transport auto` は `connection` の要求と両立する
    ///
    /// `connection=q` は native QUIC を MUST で要求し、`connection=wt` は WebTransport を
    /// MUST で要求する (draft-ietf-moq-msf-02 §11.1.1)。どちらも `auto` の候補集合を
    /// その要求の範囲に狭めるだけで、`auto` 自体は拒否しない。
    #[test]
    fn resolve_transport_accepts_auto_with_connection_requirements() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
            .expect("URL を解釈できること");
        assert_eq!(
            resolve_transport(Some(Transport::Auto), &url).expect("auto を解決できること"),
            Transport::Auto,
            "connection=q でも auto を受け付けること"
        );

        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt")
            .expect("URL を解釈できること");
        assert_eq!(
            resolve_transport(Some(Transport::Auto), &url).expect("auto を解決できること"),
            Transport::Auto,
            "connection=wt でも auto を受け付けること"
        );

        let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
        assert_eq!(
            resolve_transport(Some(Transport::Auto), &url).expect("auto を解決できること"),
            Transport::Auto,
            "connection が無い場合も auto をそのまま返すこと"
        );
    }

    /// `auto` の候補集合は `connection` で決まる
    ///
    /// `connection` が無い場合は QUIC を TCP より優先し、`connection=q` は native QUIC だけ、
    /// `connection=wt` は `wt-h3` / `wt-h2` にする。
    #[test]
    fn candidate_transports_expands_auto() {
        let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
        let mut expected = vec![Transport::Quic];

        expected.push(Transport::WtH3);

        expected.push(Transport::Qmux);
        expected.push(Transport::WtH2);
        assert_eq!(
            candidate_transports(Transport::Auto, &url).expect("候補を展開できること"),
            expected,
            "connection が無い場合は QUIC、WebTransport over HTTP/3、QMux、\
             WebTransport over HTTP/2 の順に競争すること"
        );

        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
            .expect("URL を解釈できること");
        assert_eq!(
            candidate_transports(Transport::Auto, &url).expect("候補を展開できること"),
            vec![Transport::Quic],
            "connection=q は Native QUIC だけを候補にすること"
        );

        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt")
            .expect("URL を解釈できること");
        assert_eq!(
            candidate_transports(Transport::Auto, &url).expect("候補を展開できること"),
            vec![Transport::WtH3, Transport::WtH2],
            "connection=wt は wt-h3 / wt-h2 を候補にすること"
        );

        // 具体的なトランスポートは展開しない
        let url = parse_url("moqt://example.com/app").expect("URL を解釈できること");
        assert_eq!(
            candidate_transports(Transport::Qmux, &url).expect("候補を展開できること"),
            vec![Transport::Qmux],
            "具体的なトランスポートはそのまま 1 候補になること"
        );
    }

    /// `auto` でも `connection=q` と `connection=wt` の同時指定はエラーにする
    #[test]
    fn candidate_transports_rejects_conflicting_connections() {
        let url =
            parse_url("moqt://example.com/app#msf:moq-example--video&connection=q&connection=wt")
                .expect("URL を解釈できること");
        let error = candidate_transports(Transport::Auto, &url)
            .expect_err("q と wt の同時指定はエラーになること");
        assert!(
            error.to_string().contains("cannot be used together"),
            "両立しないことが理由として分かること: {error}"
        );
    }

    /// `connection=q` と `connection=wt` の同時指定はエラーにする
    ///
    /// 2 つの MUST が両立しないため、どちらかを選ぶことはできない。§11.1.1 の「複数指定は
    /// union を処理する」は値域を対象とした規則であり、単一値の `connection` には当てはまらない。
    #[test]
    fn resolve_transport_rejects_conflicting_connections() {
        let url =
            parse_url("moqt://example.com/app#msf:moq-example--video&connection=q&connection=wt")
                .expect("URL を解釈できること");
        let error =
            resolve_transport(None, &url).expect_err("q と wt の同時指定はエラーになること");
        assert!(
            error.contains("cannot be used together"),
            "両立しないことが理由として分かること: {error}"
        );
        assert!(
            resolve_transport(Some(Transport::Quic), &url).is_err(),
            "明示があっても q と wt の同時指定はエラーになること"
        );
    }

    /// 同じ `connection` の重複はエラーにせず、その接続種別を使う
    ///
    /// 重複は同じ要求の反復であり、`q` と `wt` の併記 (両立しない) とは異なる。
    #[test]
    fn resolve_transport_accepts_duplicated_connection_values() {
        let url =
            parse_url("moqt://example.com/app#msf:moq-example--video&connection=q&connection=q")
                .expect("URL を解釈できること");
        assert_eq!(
            resolve_transport(None, &url).expect("接続種別を解決できること"),
            Transport::Quic,
            "connection=q の重複は native QUIC になること"
        );

        let url =
            parse_url("moqt://example.com/app#msf:moq-example--video&connection=wt&connection=wt")
                .expect("URL を解釈できること");

        assert_eq!(
            resolve_transport(None, &url).expect("接続種別を解決できること"),
            Transport::WtH3,
            "connection=wt の重複は WebTransport (既定 wt-h3) になること"
        );

        assert_eq!(
            resolve_transport(Some(Transport::WtH2), &url).expect("接続種別を解決できること"),
            Transport::WtH2,
            "重複していても整合する明示はそのまま使われること"
        );
    }

    /// `connection` の不正値はエラーにする
    ///
    /// 値の検証は
    /// [`shiguredo_moqt::msf::uri::MsfFragment::connection_types`] が行う。
    #[test]
    fn resolve_transport_rejects_invalid_connection_value() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=xx")
            .expect("URL を解釈できること");
        let error =
            resolve_transport(None, &url).expect_err("connection の不正値はエラーになること");
        assert!(
            error.contains("invalid connection parameter value"),
            "connection の値の検証エラーとして分かること: {error}"
        );
    }

    /// `--namespace` を指定した場合は §8.8 表現として解釈する
    #[test]
    fn resolve_namespace_uses_explicit_option() {
        let url = parse_url("moqt://example.com/app#msf:spam-egg--video")
            .expect("URL のパースに成功すること");
        let namespace = resolve_namespace(Some("moq-example"), &url).expect("解決に成功すること");
        assert_eq!(
            serialize_namespace(&namespace),
            "moq-example",
            "指定した namespace が msf fragment より優先されること"
        );
    }

    /// `--namespace` が無い場合は `--url` の msf fragment の namespace を使う
    #[test]
    fn resolve_namespace_falls_back_to_msf_fragment() {
        let url = parse_url("moqt://example.com/app#msf:spam-egg--video&cat=AQID")
            .expect("URL のパースに成功すること");
        let namespace = resolve_namespace(None, &url).expect("解決に成功すること");
        assert_eq!(serialize_namespace(&namespace), "spam-egg");
        assert_eq!(namespace.fields().len(), 2);
    }

    /// `--namespace` も msf fragment も無い場合はエラーになる
    #[test]
    fn resolve_namespace_requires_namespace_or_msf_fragment() {
        for text in [
            // fragment が無い
            "moqt://example.com/app",
            // msf 以外の fragment type
            "moqt://example.com/app#type:moq-example--video",
        ] {
            let url = parse_url(text).expect("URL のパースに成功すること");
            let err = resolve_namespace(None, &url).expect_err("エラーになること");
            assert!(
                err.contains("--namespace is required"),
                "ケース {text}: {err}"
            );
        }
    }

    /// msf fragment の namespace が 0 フィールドの場合はエラーになる
    ///
    /// 0 フィールドの namespace は `--namespace` の空文字と同じく moq-pub / moq-sub が扱わない。
    #[test]
    fn resolve_namespace_rejects_msf_fragment_without_namespace_fields() {
        let url =
            parse_url("moqt://example.com/app#msf:--video").expect("URL のパースに成功すること");
        let err = resolve_namespace(None, &url).expect_err("エラーになること");
        assert!(err.contains("at least one field"), "エラー: {err}");
    }

    /// `--namespace` の空文字と §8.8 として不正な値はエラーになる
    #[test]
    fn resolve_namespace_rejects_invalid_explicit_option() {
        let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
        let err = resolve_namespace(Some(""), &url).expect_err("空文字はエラーになること");
        assert!(err.contains("must not be empty"), "エラー: {err}");
        let err = resolve_namespace(Some("moq/example"), &url)
            .expect_err("§8.8 として不正な値はエラーになること");
        assert!(err.contains("§8.8"), "エラー: {err}");
    }

    /// Debug 出力に実値が文字列としても十進のバイト列としても含まれないことを確認する
    ///
    /// 失敗時に Debug 出力をそのまま出すと、漏えいした実値を CI のログへ書いてしまうため、
    /// どの値が漏れたかだけを示す。空または 1 バイトの `secret` は無関係な長さ表示などと
    /// 衝突するため検査しない。呼び出し側は 2 バイト以上の値を渡すこと。
    ///
    /// URL を保持する型の Debug は root crate の `moqt_uri` でも実装しているため、同じ
    /// 検査をこの crate のテストにも置く (root crate の test helper は依存先から使えない)。
    fn assert_hidden(debug: &str, what: &str, secret: &[u8]) {
        if secret.len() <= 1 {
            return;
        }
        // 認可トークンは UTF-8 でないバイト列でもよいため、文字列として扱える場合だけ比較する
        if let Ok(text) = core::str::from_utf8(secret) {
            assert!(
                !debug.contains(text),
                "{what} の文字列が Debug 出力に含まれている"
            );
        }
        let list = format!("{secret:?}");
        let inner = list
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .expect("バイト列の Debug 表現は [...] の形になること");
        assert!(
            !debug.contains(inner),
            "{what} の十進のバイト列が Debug 出力に含まれている"
        );
    }

    /// MigrationTarget と ConnectParams の Debug も URL の秘匿を通ること
    #[test]
    fn migration_and_connect_params_debug_hide_url_secrets() {
        let token = [222u8, 173, 190, 239];
        let text = Base64::encode_string(&token);
        let fragment_value = format!("moq-example--video&cat={text}");
        let url = parse_url(&format!(
            "moqt://alice:s3cr3t@example.com/app?token=SECRETQUERY#msf:{fragment_value}"
        ))
        .expect("URL のパースに成功すること");
        let target = MigrationTarget {
            scope: MigrationScope::Session,
            url: url.clone(),
        };
        let debug = format!("{target:?}");
        assert_hidden(&debug, "userinfo", b"alice:s3cr3t");
        assert_hidden(&debug, "query の値", b"SECRETQUERY");
        assert_hidden(&debug, "fragment", fragment_value.as_bytes());
        assert_hidden(&debug, "cat トークンの Base64 表現", text.as_bytes());
        assert_hidden(&debug, "cat トークン", &token);

        let params = ConnectParams {
            url: &url,
            transport: Transport::Quic,
            cert: None,
            // 接続しないため検証の有無は結果に影響しない
            insecure: false,
            impl_name: "impl",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions::default(),
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let debug = format!("{params:?}");
        assert_hidden(&debug, "userinfo", b"alice:s3cr3t");
        assert_hidden(&debug, "query の値", b"SECRETQUERY");
        assert_hidden(&debug, "fragment", fragment_value.as_bytes());
        assert_hidden(&debug, "cat トークンの Base64 表現", text.as_bytes());
        assert_hidden(&debug, "cat トークン", &token);
        assert!(
            debug.contains("authority: \"example.com\""),
            "authority は表示すること: {debug}"
        );
    }

    /// IPv4 の接続先には IPv4 のローカルソケットを使う
    #[test]
    fn local_bind_addr_uses_ipv4_for_ipv4_remote() {
        let remote: std::net::SocketAddr = "127.0.0.1:4443"
            .parse()
            .expect("アドレスの解釈に成功すること");
        assert_eq!(
            local_bind_addr(remote),
            "0.0.0.0:0"
                .parse::<std::net::SocketAddr>()
                .expect("アドレスの解釈に成功すること")
        );
    }

    /// IPv6 の接続先には IPv6 のローカルソケットを使う
    ///
    /// IPv4 ソケットから IPv6 宛に送信できないため、ファミリを合わせる。
    #[test]
    fn local_bind_addr_uses_ipv6_for_ipv6_remote() {
        let remote: std::net::SocketAddr = "[2001:db8::1]:4443"
            .parse()
            .expect("アドレスの解釈に成功すること");
        assert_eq!(
            local_bind_addr(remote),
            "[::]:0"
                .parse::<std::net::SocketAddr>()
                .expect("アドレスの解釈に成功すること")
        );
    }

    /// IP リテラルの authority は 1 件の列に解決され、既定ポートを補う
    #[tokio::test]
    async fn resolve_socket_addrs_defaults_ipv4_port_to_443() {
        let addrs = resolve_socket_addrs("127.0.0.1")
            .await
            .expect("解決に成功すること");
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].to_string(), "127.0.0.1:443");
    }

    /// IP リテラルの authority は明示ポートを維持して 1 件の列に解決される
    #[tokio::test]
    async fn resolve_socket_addrs_keeps_explicit_port() {
        let addrs = resolve_socket_addrs("127.0.0.1:4443")
            .await
            .expect("解決に成功すること");
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].to_string(), "127.0.0.1:4443");
    }

    /// IPv6 リテラルの authority は既定ポートを補って 1 件の列に解決される
    #[tokio::test]
    async fn resolve_socket_addrs_defaults_ipv6_port_to_443() {
        let addrs = resolve_socket_addrs("[::1]")
            .await
            .expect("解決に成功すること");
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].to_string(), "[::1]:443");
    }

    /// ホスト名の authority は名前解決し、解決順のまま列にしてポートを補う
    ///
    /// `localhost` は名前解決を必要とするため、`lookup_host` を通ることを固定する。
    /// 解決するアドレスとその順序は環境に依存するため (IPv4 のみ / IPv6 のみ / 両方)、
    /// 件数と順序は検証せず、解決した全アドレスがループバックであることだけを検証する。
    #[tokio::test]
    async fn resolve_socket_addrs_resolves_hostname() {
        let addrs = resolve_socket_addrs("localhost")
            .await
            .expect("解決に成功すること");
        assert!(!addrs.is_empty(), "localhost は 1 件以上に解決されること");
        for addr in &addrs {
            assert_eq!(addr.port(), 443);
            assert!(
                addr.ip().is_loopback(),
                "localhost はループバックに解決されること: {addr}"
            );
        }
    }

    /// 不正な authority は解決せず、QUIC 由来でないエラーになる
    ///
    /// 利用者向けの表示に `QUIC:` を付けない設計方針を固定する。
    #[tokio::test]
    async fn resolve_socket_addrs_rejects_invalid_authority() {
        for authority in ["::1", "127.0.0.1:abc"] {
            let err = resolve_socket_addrs(authority)
                .await
                .expect_err("エラーになること");
            assert!(
                matches!(err, TransportError::InvalidAuthority(_)),
                "authority の解釈失敗として返ること: {err}"
            );
            assert!(
                !err.to_string().contains("QUIC"),
                "QUIC 由来の表示にならないこと: {err}"
            );
        }
    }

    /// 名前解決がタイムアウトで打ち切られる
    ///
    /// resolver を「応答しない」future で置き換えてタイムアウト経路を決定的に検証する。
    /// 本物の DNS (`example.invalid` など) は OS リゾルバの挙動 (即時の否定応答や
    /// キャッシュ) に依存し、環境によってはタイムアウトより先に future が完成するため
    /// タイムアウト経路が観測できず、テストが環境依存になってしまう。
    /// `std::future::pending` はモックやスタブではなく、resolver が応答しないという
    /// テストの前提をそのまま表す fixture である (応答を偽装しない)。
    /// hanging future は 100ns のタイムアウトより早く完成しないため、タイムアウト経路が
    /// 全環境で決定的に勝つ。
    /// タイムアウト (`RESOLVE_TIMEOUT`) を超える前に解決が失敗すれば従来どおり
    /// 解決に失敗することも [`resolve_socket_addrs_reports_resolution_failure`]
    /// (`example.invalid` を使う) で固定する。
    #[tokio::test]
    async fn resolve_socket_addrs_times_out_when_resolver_does_not_answer() {
        let started = std::time::Instant::now();
        let authority = "example.invalid";
        // resolver が永遠に応答しない前提をそのまま表す fixture (応答の偽装はしない)
        let err = resolve_socket_addrs_with(authority, Duration::from_nanos(100), |_addr_text| {
            std::future::pending::<std::io::Result<std::vec::IntoIter<SocketAddr>>>()
        })
        .await
        .expect_err("タイムアウトでエラーになること");
        assert!(
            matches!(err, TransportError::ResolutionFailed(_)),
            "名前解決の失敗として返ること: {err}"
        );
        assert!(
            err.to_string().contains("name resolution timed out"),
            "打ち切りが理由として分かること: {err}"
        );
        assert!(
            err.to_string().contains("100ns"),
            "使ったタイムアウトが理由に含まれること: {err}"
        );
        assert!(
            err.to_string().contains(authority),
            "入力の authority が含まれること: {err}"
        );
        assert!(
            !err.to_string().contains("QUIC"),
            "QUIC 由来の表示にならないこと: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "タイムアウトで打ち切られること: {:?}",
            started.elapsed()
        );
    }

    /// タイムアウトを超えなければ名前解決の失敗はそのまま伝わる
    ///
    /// 打ち切り以外の失敗の扱いがタイムアウトを包んでも変わらないことを固定する。
    #[tokio::test]
    async fn resolve_socket_addrs_reports_resolution_failure() {
        let err = resolve_socket_addrs_within("example.invalid", RESOLVE_TIMEOUT)
            .await
            .expect_err("名前解決に失敗すること");
        assert!(
            matches!(err, TransportError::ResolutionFailed(_)),
            "名前解決の失敗として返ること: {err}"
        );
        assert!(
            !err.to_string().contains("timed out"),
            "打ち切りではないことが理由に現れないこと: {err}"
        );
        assert!(
            err.to_string().contains("example.invalid"),
            "入力の authority が含まれること: {err}"
        );
    }

    /// 名前解決の結果は接続に成功するまで解決順に試される
    ///
    /// I/O ハンドルを必要としない QUIC クライアントの接続で確かめる。IPv4 のみを
    /// 待ち受ける QUIC サーバーを立て、解決に IPv6 が含まれていれば先頭の試行は失敗し、
    /// 2 回目の試行で接続が確立する。IPv6 のアドレスが含まれない環境では 1 回目で
    /// 確立するため、試行回数の期待値を環境に依存させない。
    #[tokio::test]
    async fn connect_with_fallback_tries_resolved_addrs_in_order() {
        // IPv4 のみを待ち受ける QUIC サーバーを立てる。`127.0.0.1` で bind し、
        // IPv6 では待ち受けないようにする。
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("自己署名証明書を生成できること");
        // クライアントは ALPN で MOQT_PROTOCOL を広告する。既定の `h3` のままだと
        // ハンドシェイクが HANDSHAKE_FAILURE で失敗する
        let tls = crate::quic::ServerTls {
            cert_der: certified.cert.der().to_vec(),
            key_der: certified.signing_key.serialize_der(),
            alpn: vec![MOQT_PROTOCOL.as_bytes().to_vec()],
        };
        let mut server = crate::quic::start_server(
            tls,
            "127.0.0.1:0"
                .parse()
                .expect("ワイルドカードアドレスのリテラルを解析できること"),
        )
        .await
        .expect("サーバーを起動できること");
        let port = server.local_addr().port();

        // 解決に IPv6 が含まれる環境では先頭の試行が失敗する。含まれない環境では 1 回で成功する
        let addrs = resolve_socket_addrs_within("localhost", RESOLVE_TIMEOUT)
            .await
            .expect("localhost を解決できること");
        let first_is_ipv6 = addrs.first().is_some_and(std::net::SocketAddr::is_ipv6);

        let server_task = tokio::spawn(async move {
            let connection = server.accept().await.expect("接続を受け付けられること");
            connection
                .remote_addr()
                .await
                .expect("接続元アドレスを取得できること")
                .ip()
        });
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&attempts);
        let authority = format!("localhost:{port}");
        let _connection = connect_with_fallback(&authority, move |addr| {
            let counted = std::sync::Arc::clone(&counted);
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                crate::quic::connect(addr, "localhost", None, true, &MultipathOptions::default())
                    .await
            }
        })
        .await
        .expect("IPv4 の待ち受けへ接続できること");
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            if first_is_ipv6 { 2 } else { 1 },
            "最初のアドレスが IPv6 のときだけ 2 回目の試行が行われること"
        );

        let accepted_ip = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("サーバーが接続を受け付けること")
            .expect("サーバータスクがパニックしないこと");
        assert_eq!(
            accepted_ip,
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "IPv4 の待ち受けで接続を受け付けること"
        );
    }

    /// `cert` と `insecure` の同時指定は接続の前にエラーになる
    ///
    /// どちらを優先するかを決められないため、名前解決や接続を試みずに拒否する。
    /// `cert` のパスは読み取りまで進まないことを、存在しないパスでも同じエラーになる
    /// ことで確かめる。
    #[tokio::test]
    async fn connect_rejects_cert_and_insecure_together() {
        let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
        let params = ConnectParams {
            url: &url,
            transport: Transport::Quic,
            cert: Some("/nonexistent/ca.pem"),
            insecure: true,
            impl_name: "test-client",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions::default(),
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let monitor = tokio_metrics::TaskMonitor::new();
        let error = match connect(&params, &monitor).await {
            Ok(_) => panic!("cert と insecure の同時指定はエラーになること"),
            Err(error) => error,
        };
        assert!(
            matches!(error, TransportError::InvalidState(_)),
            "設定の矛盾として返ること: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("cert") && message.contains("insecure"),
            "どちらも指定できないことを示すこと: {message}"
        );
    }

    /// Multipath を無効にしたまま Multipath 固有の設定を渡すと接続前にエラーになること
    ///
    /// 設定が無視されたと誤解しないよう、mode が Off のときは既定以外の値を拒否する。
    #[tokio::test]
    async fn connect_rejects_multipath_settings_with_off_mode() {
        let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
        let params = ConnectParams {
            url: &url,
            transport: Transport::Quic,
            cert: None,
            insecure: false,
            impl_name: "test-client",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions {
                keep_alive_interval: Some(Duration::from_secs(10)),
                ..MultipathOptions::default()
            },
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let monitor = tokio_metrics::TaskMonitor::new();
        let error = match connect(&params, &monitor).await {
            Ok(_) => panic!("mode が Off の Multipath 設定はエラーになること"),
            Err(error) => error,
        };
        assert!(
            matches!(error, TransportError::InvalidState(_)),
            "設定の矛盾として返ること: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("multipath") && message.contains("off"),
            "mode が必要であることを示すこと: {message}"
        );
    }

    /// Windows では Multipath を提供しないため接続前にエラーになること
    #[cfg(windows)]
    #[tokio::test]
    async fn connect_rejects_multipath_when_unavailable() {
        let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
        let params = ConnectParams {
            url: &url,
            transport: Transport::Quic,
            cert: None,
            insecure: false,
            impl_name: "test-client",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions {
                mode: crate::multipath::MultipathMode::Handover,
                ..MultipathOptions::default()
            },
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let monitor = tokio_metrics::TaskMonitor::new();
        let error = match connect(&params, &monitor).await {
            Ok(_) => panic!("Windows では Multipath がエラーになること"),
            Err(error) => error,
        };
        assert!(
            matches!(error, TransportError::Unsupported(_)),
            "未対応として返ること: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("multipath QUIC is not supported on Windows"),
            "Windows では Multipath を利用できないことを示すこと: {message}"
        );
    }

    /// Multipath は native QUIC 以外の経路では指定できないこと
    #[tokio::test]
    async fn connect_rejects_multipath_for_non_quic_transport() {
        let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
        let params = ConnectParams {
            url: &url,
            transport: Transport::WtH2,
            cert: None,
            insecure: false,
            impl_name: "test-client",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions {
                mode: crate::multipath::MultipathMode::Handover,
                ..MultipathOptions::default()
            },
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let monitor = tokio_metrics::TaskMonitor::new();
        let error = match connect(&params, &monitor).await {
            Ok(_) => panic!("WebTransport 経路の Multipath はエラーになること"),
            Err(error) => error,
        };
        assert!(
            matches!(error, TransportError::Unsupported(_)),
            "未対応として返ること: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("--transport quic"),
            "native QUIC が必要であることを示すこと: {message}"
        );
    }

    /// 範囲外の Multipath 設定は接続前にエラーになること
    #[tokio::test]
    async fn connect_rejects_invalid_multipath_options() {
        let url = parse_url("moqt://127.0.0.1:4443/").expect("URL を解釈できること");
        let params = ConnectParams {
            url: &url,
            transport: Transport::Quic,
            cert: None,
            insecure: false,
            impl_name: "test-client",
            max_filter_ranges: None,
            receive_datagrams: false,
            datagram_max_size: None,
            multipath: MultipathOptions {
                mode: crate::multipath::MultipathMode::Handover,
                max_paths: 0,
                ..MultipathOptions::default()
            },
            happy_eyeballs: happy_eyeballs::Config::default(),
        };
        let monitor = tokio_metrics::TaskMonitor::new();
        let error = match connect(&params, &monitor).await {
            Ok(_) => panic!("範囲外の Multipath 設定はエラーになること"),
            Err(error) => error,
        };
        assert!(
            matches!(error, TransportError::InvalidState(_)),
            "設定の誤りとして返ること: {error:?}"
        );
        assert!(
            error.to_string().contains("max_paths"),
            "誤りのある設定を示すこと: {error}"
        );
    }

    /// QUIC が確立した後に MOQT SETUP が失敗しても、次のアドレスには接続しない
    #[tokio::test]
    async fn connect_does_not_fall_back_after_setup_fails() {
        use crate::peer_harness::TestPeerServer;

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut first = TestPeerServer::start()
                .await
                .expect("最初の QUIC サーバーを起動できること");
            let mut fallback = TestPeerServer::start()
                .await
                .expect("次の QUIC サーバーを起動できること");
            // DNS や IPv6 の有無に依存せず、実際に応答できる 2 つの接続先を順序付きで用意する。
            let addrs = [first.local_addr(), fallback.local_addr()];
            let url = parse_url(&format!("moqt://localhost:{}", addrs[0].port()))
                .expect("接続先 URL を解釈できること");
            let params = ConnectParams {
                url: &url,
                transport: Transport::Quic,
                cert: None,
                // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                insecure: true,
                impl_name: "test-client",
                max_filter_ranges: None,
                receive_datagrams: false,
                datagram_max_size: None,
                multipath: MultipathOptions::default(),
                happy_eyeballs: happy_eyeballs::Config::default(),
            };
            let monitor = tokio_metrics::TaskMonitor::new();

            tokio::join!(
                async {
                    let mut peer = first
                        .accept()
                        .await
                        .expect("最初の QUIC 接続を受理できること");
                    // SETUP の Type (0x2F00) だけを送り、Length と本文を欠いたまま FIN で
                    // 終端する。先頭 varint は SETUP の Type が stream type を兼ねる。
                    let mut setup_type = Vec::new();
                    shiguredo_moqt::varint::encode(
                        shiguredo_moqt::stream::SETUP_STREAM_TYPE,
                        &mut setup_type,
                    );
                    peer.send_control_stream_head(setup_type)
                        .await
                        .expect("SETUP の Type を送信できること");
                    peer.finish_control_stream()
                        .await
                        .expect("SETUP の続きを送らずに制御ストリームを終端できること");
                    // クライアントが MOQT の終了コードを送るまでサーバーを生かしておく。
                    assert_eq!(
                        peer.recv_close_code()
                            .await
                            .expect("終了コードを観測できること"),
                        shiguredo_moqt::error::SESSION_CLOSED_CONTROL_STREAM,
                        "SETUP を受け取る前の制御ストリーム終了として扱うこと"
                    );
                },
                async {
                    // 次のアドレスへの接続を受け付けながらエラーを待つ。誤って試行すると、
                    // SETUP の応答を待つ前に QUIC 接続を受理できるため、不在確認用の sleep は不要。
                    tokio::select! {
                        result = connect_resolved(&params, &monitor, &addrs) => {
                            let error = result.err().expect("最初の SETUP の失敗を返すこと");
                            assert!(
                                error.to_string().contains("control stream closed before SETUP"),
                                "最初の SETUP のエラーを保持すること: {error}"
                            );
                        }
                        _ = fallback.accept() => panic!("次の QUIC サーバーには接続しないこと"),
                    }
                },
            );
        })
        .await
        .expect("SETUP の失敗と切断の観測が制限時間内に完了すること");
    }

    /// `Transport::Auto` は QUIC が確立できないとき QMux にフォールバックする
    ///
    /// QUIC の待ち受けを置かず、TCP + TLS + QMux のサーバーだけを立てる。Auto の候補は
    /// native QUIC を先に試すため、QUIC の試行が確立しない間に QMux の試行が始まり、
    /// QMux が勝者になる。SETUP まで交換できたことを実接続で確認する。
    #[tokio::test]
    async fn connect_auto_falls_back_to_qmux() {
        use crate::peer_harness::QmuxTestPeerServer;

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server = QmuxTestPeerServer::start()
                .await
                .expect("QMux のテストサーバーを起動できること");
            let addr = server.local_addr();
            let url = parse_url(&format!("moqt://127.0.0.1:{}", addr.port()))
                .expect("接続先 URL を解釈できること");
            let params = ConnectParams {
                url: &url,
                transport: Transport::Auto,
                cert: None,
                // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                insecure: true,
                impl_name: "test-client",
                max_filter_ranges: None,
                receive_datagrams: false,
                datagram_max_size: None,
                multipath: MultipathOptions::default(),
                happy_eyeballs: happy_eyeballs::Config::default(),
            };
            let monitor = tokio_metrics::TaskMonitor::new();

            // QUIC の待ち受けは無い。QMux のサーバーは TCP で待ち受け、Auto の QMux 試行を
            // 受理して SETUP を交換する
            let (connected, ()) = tokio::join!(connect(&params, &monitor), async {
                let mut peer = server.accept().await.expect("QMux 接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
            },);
            connected.expect("QMux 経由で接続できること");
        })
        .await
        .expect("Auto のフォールバックが制限時間内に完了すること");
    }

    /// すべての接続先が失敗した場合は最後の失敗を返す
    ///
    /// どのアドレスでも接続が確立しない場合に、試行を繰り返したうえで最後の失敗が
    /// 呼び出し元へ伝わることを固定する。`127.0.0.1:9` (discard) は待ち受けが無い前提とする。
    #[tokio::test]
    async fn connect_with_fallback_returns_last_failure() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&attempts);
        let error: TransportError = connect_with_fallback("127.0.0.1:9", move |_addr| {
            let counted = std::sync::Arc::clone(&counted);
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err::<(), TransportError>(TransportError::Quic("connection failed".to_string()))
            }
        })
        .await
        .expect_err("すべて失敗した場合はエラーになること");
        assert!(
            matches!(error, TransportError::Quic(_)),
            "最後の失敗が返ること: {error}"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "IP リテラルは 1 件に解決されるため 1 回だけ試行すること"
        );
    }

    /// タイムアウトが十分長ければ IP リテラルとホスト名の解決は従来どおり成功する
    ///
    /// タイムアウトを包んでも成功経路が変わらないことを固定する。
    #[tokio::test]
    async fn resolve_socket_addrs_succeeds_within_timeout() {
        let ipv4 = resolve_socket_addrs_within("127.0.0.1", RESOLVE_TIMEOUT)
            .await
            .expect("IP リテラルの解決に成功すること");
        assert_eq!(ipv4.len(), 1);
        assert_eq!(ipv4[0].to_string(), "127.0.0.1:443");

        let hostname = resolve_socket_addrs_within("localhost", RESOLVE_TIMEOUT)
            .await
            .expect("ホスト名の解決に成功すること");
        assert!(
            !hostname.is_empty(),
            "localhost は 1 件以上に解決されること"
        );
        assert!(
            hostname.iter().all(|addr| addr.ip().is_loopback()),
            "localhost はループバックに解決されること: {hostname:?}"
        );
    }

    /// トランスポート種別に依存しない失敗の表示に `QUIC:` を付けない
    #[test]
    fn transport_error_display_omits_quic_prefix() {
        // 実際に authority_parts / resolve_failed が生成するメッセージで確認する
        let invalid = authority_parts(":4443").expect_err("エラーになること");
        assert_eq!(
            invalid.to_string(),
            "invalid server address ':4443': empty host"
        );

        let resolve = resolve_failed("relay.invalid", "no address");
        assert!(
            matches!(resolve, TransportError::ResolutionFailed(_)),
            "名前解決の失敗として返ること: {resolve}"
        );
        assert_eq!(
            resolve.to_string(),
            "failed to resolve 'relay.invalid': no address"
        );
    }

    /// Timeout 0 はローカル既定値を使い、通常の Timeout はそのまま期限にすること
    #[test]
    fn migration_deadline_uses_timeout_and_local_default() {
        let base = Instant::now();
        let deadline = MigrationDeadline::after_goaway(base, 5000);
        assert!(!deadline.uses_local_default());
        assert_eq!(
            deadline.remaining_at(base + Duration::from_secs(1)),
            Duration::from_secs(4)
        );
        assert!(deadline.expired_at(base + Duration::from_secs(5)));
        assert!(!deadline.expired_at(base + Duration::from_millis(4999)));

        let no_timeout = MigrationDeadline::after_goaway(base, 0);
        assert!(no_timeout.uses_local_default());
        assert_eq!(
            no_timeout.remaining_at(base),
            MigrationDeadline::DEFAULT_TIMEOUT
        );
    }

    /// 再試行の待ち時間は指数で増え、上限と jitter の範囲に収まること
    #[test]
    fn retry_policy_grows_and_caps() {
        let policy = RetryPolicy {
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(800),
        };
        let first = policy.delay(0);
        assert!(
            first >= Duration::from_millis(100) && first <= Duration::from_millis(125),
            "初回は 100ms から jitter の範囲に収まること: {first:?}"
        );
        let late = policy.delay(20);
        assert!(
            late >= Duration::from_millis(800) && late <= Duration::from_millis(1000),
            "上限と jitter の範囲に収まること: {late:?}"
        );
    }

    /// 時間窓内の移行回数を制限すること
    #[test]
    fn migration_limiter_enforces_the_window() {
        let base = Instant::now();
        let mut limiter = MigrationLimiter::new(Duration::from_secs(10), 2);
        assert!(limiter.check_and_record(base));
        assert!(limiter.check_and_record(base + Duration::from_secs(1)));
        assert!(
            !limiter.check_and_record(base + Duration::from_secs(2)),
            "窓内の上限を超えたら拒否すること"
        );
        assert!(
            limiter.check_and_record(base + Duration::from_secs(11)),
            "窓の外に出た記録は捨てること"
        );
    }

    /// request stream の GOAWAY でも URI を解釈し、scope を区別すること
    #[test]
    fn migration_target_reports_request_scope() {
        let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
        let target = migration_target(b"moqt://other.example/live", Some(7), &current)
            .expect("判断に成功すること")
            .expect("移行先があること");
        assert_eq!(target.scope, MigrationScope::Request(7));
        assert_eq!(target.url.authority, "other.example");
        assert!(
            target.url.cat_tokens.is_empty(),
            "別 origin へトークンを引き継がないこと"
        );
    }

    /// New Session URI が空のときは現在の URL を再利用すること
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は「URI が 0 バイトなら現在の URI を
    /// 再利用する」と定める。
    #[test]
    fn migration_target_empty_uri_reuses_current_url() {
        let current =
            parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
                .expect("現在の URL をパースできること");
        let target = migration_target(&[], None, &current)
            .expect("判断に失敗しないこと")
            .expect("移行先があること");
        assert_eq!(target.scope, MigrationScope::Session);
        assert_eq!(target.url.authority, current.authority);
        assert_eq!(target.url.path, current.path);
        assert_eq!(target.url.cat_tokens, current.cat_tokens);
    }

    /// 同一 origin の New Session URI で cat が無いときは元のトークンを引き継ぐこと
    ///
    /// draft-ietf-moq-msf-02 §11.5.3 は track に紐づくトークンを同じ track の制御
    /// メッセージへ載せる MUST を課すため、移行先でも載せ続ける必要がある。
    #[test]
    fn migration_target_same_origin_uri_without_cat_carries_tokens() {
        let current =
            parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
                .expect("現在の URL をパースできること");
        let target = migration_target(
            b"moqt://relay.example:443/other#msf:moq-example--video",
            None,
            &current,
        )
        .expect("判断に失敗しないこと")
        .expect("移行先があること");
        assert_eq!(target.url.authority, "relay.example:443");
        assert_eq!(target.url.path, "/other");
        assert_eq!(
            target.url.cat_tokens, current.cat_tokens,
            "同一 origin なら移行先に cat が無くても元のトークンを引き継ぐこと"
        );
    }

    /// 別 origin の New Session URI には cat を引き継がないこと
    ///
    /// 移行先が別ホストのときは認可トークンを送らない。移行先で別途取得する
    /// (draft-ietf-moq-msf-02 §11.5.4)。
    #[test]
    fn migration_target_different_origin_does_not_carry_tokens() {
        let current =
            parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
                .expect("現在の URL をパースできること");
        let target = migration_target(
            b"moqt://other.example:443/live#msf:moq-example--video",
            None,
            &current,
        )
        .expect("判断に失敗しないこと")
        .expect("移行先があること");
        assert_eq!(target.url.authority, "other.example:443");
        assert!(
            target.url.cat_tokens.is_empty(),
            "別 origin へ認可トークンを送らないこと"
        );
    }

    /// New Session URI の fragment に cat があるときはそちらを使うこと
    #[test]
    fn migration_target_uri_with_cat_uses_its_own_tokens() {
        let current =
            parse_url("moqt://relay.example:443/live?token=abc#msf:moq-example--video&cat=QUJD")
                .expect("現在の URL をパースできること");
        let target = migration_target(
            b"moqt://other.example:443/live#msf:moq-example--video&cat=WFla",
            None,
            &current,
        )
        .expect("判断に失敗しないこと")
        .expect("移行先があること");
        assert_eq!(target.url.cat_tokens, vec![b"XYZ".to_vec()]);
    }

    /// UTF-8 でない New Session URI はエラーにすること
    #[test]
    fn migration_target_non_utf8_uri_is_rejected() {
        let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
        let err = migration_target(&[0xff, 0xfe], None, &current).expect_err("エラーになること");
        assert!(
            err.to_string().contains("not UTF-8"),
            "UTF-8 でない URI として報告すること: {err}"
        );
    }

    /// request stream の GOAWAY で URI が不正なら session を維持できるよう None にすること
    #[test]
    fn migration_target_keeps_session_for_invalid_request_uri() {
        let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
        let target = migration_target(b"https://other.example/live", Some(7), &current)
            .expect("request 単位移行ではエラーにしないこと");
        assert!(target.is_none(), "session を維持すること");
    }

    /// New Session URI の解析エラーは URI の実値を含まない
    ///
    /// New Session URI は peer が供給し、query / fragment に認可トークンを含み得る
    /// (draft-ietf-moq-msf-02 §11.5.2)。エラーはログに出るため実値を含めない。
    #[test]
    fn migration_target_errors_do_not_include_uri() {
        let current = parse_url("moqt://relay.example/live").expect("URL をパースできること");
        for uri in [
            "moqt://other.example/live?token=SECRETVALUE#badvalue",
            "moqt://other.example/live#msf:ns--track&cat=SECRETVALUE!",
        ] {
            let err = migration_target(uri.as_bytes(), None, &current)
                .expect_err("session 単位の移行ではエラーにすること");
            let message = err.to_string();
            assert!(
                !message.contains("SECRETVALUE"),
                "実値を含めないこと: {message}"
            );
        }

        // userinfo を含む移行先は拒否し、ユーザー名とパスワードを保持・表示しない
        let err = migration_target(b"moqt://alice:s3cr3t@other.example/live", None, &current)
            .expect_err("userinfo を含む移行先は拒否すること");
        let message = err.to_string();
        assert!(
            !message.contains("alice") && !message.contains("s3cr3t"),
            "userinfo を含めないこと: {message}"
        );
        // request 単位移行では session を維持する
        let target = migration_target(b"moqt://alice:s3cr3t@other.example/live", Some(7), &current)
            .expect("request 単位移行ではエラーにしないこと");
        assert!(target.is_none(), "session を維持すること");
    }

    /// 再試行可能な接続エラーの分類が仕様どおりであること
    #[test]
    fn retryable_connect_errors_are_classified() {
        assert!(!is_retryable_connect_error(
            &TransportError::InvalidAuthority("invalid".to_string())
        ));
        assert!(is_retryable_connect_error(
            &TransportError::ResolutionFailed("temporary".to_string())
        ));
        assert!(is_retryable_connect_error(
            &TransportError::ConnectionClosed
        ));
        assert!(!is_retryable_connect_error(
            &TransportError::ConnectFailed { status: Some(401) }
        ));
        assert!(is_retryable_connect_error(&TransportError::ConnectFailed {
            status: Some(503)
        }));
        assert!(!is_retryable_connect_error(
            &TransportError::ProtocolNegotiationFailed { error_code: 0 }
        ));
        assert!(!is_retryable_connect_error(&TransportError::InvalidState(
            "no common WebTransport draft version".to_string()
        )));
    }

    /// ログ用サニタイズが printable ASCII 以外をエスケープし、通常の ASCII を残すこと
    #[test]
    fn sanitize_for_log_escapes_untrusted_characters() {
        assert_eq!(super::sanitize_for_log("hello world"), "hello world");
        // ESC (0x1B) / タブ (0x09) / DEL (0x7F)
        assert_eq!(
            super::sanitize_for_log("\u{1b}[31m\t\u{7f}"),
            "\\x1B[31m\\x09\\x7F"
        );
        // Latin-1 は \xNN、それ以外の Unicode は \u{...}
        assert_eq!(super::sanitize_for_log("é"), "\\xE9");
        assert_eq!(super::sanitize_for_log("あ"), "\\u{3042}");
    }
}
