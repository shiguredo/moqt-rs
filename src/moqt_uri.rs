//! MOQT URI のパース (draft-ietf-moq-transport-23 §6.1 (MOQT URI Scheme))
//!
//! `moqt://` URI の authority / path / query / fragment を分解し、fragment の
//! `<type>:<value>` と MSF fragment (`msf:`) の track-identifier ・予約パラメータ `cat` を
//! 解釈する。接続経路の選択や名前解決は I/O 層 (tokio-moq crate) の責務であり、本モジュールは
//! 文字列の処理だけを行う。
//!
//! 仕様の節番号・規則は draft 由来であり、将来の draft 改訂で変わる可能性がある。
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use base64ct::{Base64, Base64Unpadded, Base64Url, Base64UrlUnpadded, Encoding};
use hashbrown::HashSet;

use crate::message::common::TrackNamespace;
use crate::msf::uri::{MsfFragment, parse_msf_fragment};

/// [`parse_url`] が受け付ける URL の最大バイト長
///
/// GOAWAY の New Session URI の上限 (draft-ietf-moq-transport-23 §9.2 (GOAWAY)、8,192
/// バイト) と同じ値にする。CLI の `--url` もこの上限を超える入力は受け付けず、長大な URL で
/// authority / path / fragment の分解やパーセントデコードに時間とメモリを使わないようにする。
pub const MAX_MOQT_URL_LENGTH: usize = 8192;

/// MOQT URI のパースで発生するエラー
///
/// draft-ietf-moq-transport-23 §6.1 (MOQT URI Scheme) の構文と
/// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の MSF fragment の
/// 解釈の失敗を表す。ユーザー入力 (CLI の `--url` や GOAWAY の New Session URI) の誤りであり、
/// MOQT メッセージの encode / decode 失敗を表す
/// [`MessageError`](crate::error::MessageError) とは区別する。
///
/// query と fragment は認可トークンなどの機密値を含み得るため、エラーメッセージには URL
/// 全体とパラメータ値を含めない。scheme、成分名、空白のバイト位置、MSF fragment の
/// track-identifier、パラメータ名、パラメータ位置 (いずれも機密値でない) だけを示す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqtUriError {
    /// `moqt://` 以外の scheme
    ///
    /// `scheme` は `:` より前の文字列で、RFC 3986 §3.1 の scheme の文字種に一致する場合だけ
    /// 保持する。URL でない入力では任意の文字列になり得るため、反射させない。
    UnsupportedScheme {
        /// 入力の scheme (エラーメッセージに示して安全な場合だけ)
        scheme: Option<String>,
    },
    /// `//` が無い、または `//` の直後の authority が空
    MissingAuthority,
    /// authority または path に空白 / 制御文字を含む
    InvalidUrl {
        /// 違反した成分名 (`authority` / `path`)
        component: &'static str,
        /// 成分の先頭からのバイト位置
        index: usize,
    },
    /// path (query を含む) が RFC 3986 の `path-abempty [ "?" query ]` に一致しない
    InvalidPath,
    /// fragment に 2 個目の `#` を含む (RFC 3986 §3.5)
    FragmentContainsHash,
    /// fragment が `<type>:<value>` 形式でない
    MalformedFragment,
    /// fragment type が draft-ietf-moq-transport-23 §6.1.1 の文字種に一致しない
    InvalidFragmentType,
    /// MSF fragment が draft-ietf-moq-msf-02 §11.1 の ABNF に一致しない
    ///
    /// 値は内側の [`parse_msf_fragment`] のメッセージ (機密値を含まない) である。
    InvalidMsfFragment(String),
    /// `cat` パラメータの値が空でない Base64 でない
    InvalidCatToken,
    /// authority を接続先 (host / port) として解釈できない
    ///
    /// 値は [`authority_parts`] が組み立てたメッセージである。userinfo を含む authority では
    /// ユーザー名・パスワードをメッセージに含めない。
    InvalidAuthority(String),
    /// URL が [`MAX_MOQT_URL_LENGTH`] バイトを超える
    UrlTooLong,
}

impl core::fmt::Display for MoqtUriError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UnsupportedScheme {
                scheme: Some(scheme),
            } => write!(f, "unsupported URL scheme '{scheme}' (use moqt://)"),
            Self::UnsupportedScheme { scheme: None } => {
                f.write_str("unsupported URL scheme (use moqt://)")
            }
            Self::MissingAuthority => {
                f.write_str("moqt:// URL requires authority (e.g. moqt://localhost:4443)")
            }
            Self::InvalidUrl { component, index } => write!(
                f,
                "invalid URL: '{component}' contains a whitespace or control character at byte {index}"
            ),
            Self::InvalidPath => {
                f.write_str("invalid URL: 'path' is not a valid RFC 3986 path or query")
            }
            Self::FragmentContainsHash => f.write_str(
                "invalid moqt URI fragment ('#' inside a fragment must be percent-encoded)",
            ),
            Self::MalformedFragment => {
                f.write_str("invalid moqt URI fragment (must be '<type>:<value>')")
            }
            Self::InvalidFragmentType => f.write_str(
                "invalid moqt URI fragment type (must be non-empty and consist of ASCII lowercase letters, digits, and hyphens)",
            ),
            Self::InvalidMsfFragment(detail) => write!(f, "invalid MSF fragment: {detail}"),
            Self::InvalidCatToken => {
                f.write_str("invalid cat parameter: not a non-empty Base64 token")
            }
            Self::InvalidAuthority(message) => f.write_str(message),
            Self::UrlTooLong => {
                write!(f, "URL is too long (max {MAX_MOQT_URL_LENGTH} bytes)")
            }
        }
    }
}

impl core::error::Error for MoqtUriError {}

/// moqt URI の fragment (`<type>:<value>`)
///
/// draft-ietf-moq-transport-23 §6.1.1 (Fragment Identifiers) は fragment をサーバーへ
/// 送信せず、クライアントが MOQT セッション確立後にローカルで処理すると定める。
/// `:path` / PATH option / SNI には渡さない。
///
/// `type` は [`parse_url`] が §6.1.1 の文字種の MUST に一致するかを検証する。
/// §16.2 (Media Type Registration) が application/moqt の fragment を §6.1.1 に従わせるため、
/// `moqt://` の fragment を同じ規則で検証する。§16.3 の "MOQT URI Fragment Types" registry は
/// 初期状態で空で、登録済みの type かどうかは検証しない。
/// `type` が `msf` のときだけ、[`parse_url`] が value を
/// [`parse_msf_fragment`] で MSF fragment として検証し、
/// 予約パラメータ `cat` の認可トークンを取り出す ([`ServerUrl::cat_tokens`])。
/// 他の `type` の value は moq-pub / moq-sub が解釈しないため、構文 (§6.1.1) の検証だけを行う。
///
/// value は認可トークンなどの機密値を含み得るため、`Debug` は実値を表示せずバイト長を
/// `value_bytes` として表示する ([`ServerUrl`] の `Debug` も同じ方針である)。
#[derive(Clone, PartialEq, Eq)]
pub struct MoqtFragment {
    /// fragment type (`<type>` 部分)。ASCII 小文字 / 数字 / ハイフンに限る
    pub fragment_type: String,
    /// fragment value (`<value>` 部分)。意味は fragment type を登録した仕様が定める
    ///
    /// percent-encoding された生の文字列を保持する。`#` は RFC 3986 §3.5 の
    /// `fragment = *( pchar / "/" / "?" )` に含まれないため `%23` でなければならない。
    pub value: String,
}

impl core::fmt::Debug for MoqtFragment {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // フィールドを追加したときに表示漏れをコンパイラが検出できるよう、`..` を使わずに分解する
        let Self {
            fragment_type,
            value,
        } = self;
        // value は認可トークンなどの機密値を含み得るため、文字列ではなくバイト長を表示する
        f.debug_struct("MoqtFragment")
            .field("fragment_type", fragment_type)
            .field("value_bytes", &value.len())
            .finish()
    }
}

/// パース済みの接続先情報
///
/// 接続経路 (QUIC / WebTransport over HTTP/3 / WebTransport over HTTP/2 / QMux) は
/// I/O 層 (tokio-moq crate) が選ぶため、ここには持たない。`--transport` が指定されて
/// いればそれを使い、無ければ `msf` fragment の `connection`、どちらも無ければ
/// native QUIC になる。
///
/// query と fragment は認可トークンなどを含み得るため、`Debug` は実値を表示しない。
/// path (`?` より前) を表示し、`query: Option<usize>` に `?` 以降のバイト長、
/// [`MoqtFragment`] の `value_bytes` に fragment の value のバイト長、`cat_token_count` に
/// `cat` の件数、`cat_token_bytes` に各トークンのバイト長の配列を表示する。`msf` の
/// namespace は [`TrackNamespace`] の `Debug` 表現、track name は十進のバイト列として表示する
/// (いずれも機密値でない)。
///
/// authority の userinfo (`user:password@host` の最後の `@` より前) も実値を表示しない。
/// `authority` には `@` より後ろの host / port を表示し、userinfo がある場合だけ
/// `userinfo_bytes` にそのバイト長を表示する。
#[derive(Clone)]
pub struct ServerUrl {
    /// authority (userinfo、ホスト名または IP アドレス、ポートを含み得る)
    ///
    /// URL でポートを省略した場合はポートを含まない。接続先の決定では
    /// 既定ポート 443 を補って解釈する。
    ///
    /// [`parse_url`] は authority に userinfo (`user:password@host`) を含む URL を拒否しない
    /// ため、この値は userinfo を含み得る。接続時は userinfo を拒否する。
    /// `Debug` は userinfo を実値で表示しない。
    pub authority: String,
    /// パス部分 (query を含み、fragment を含まない)
    pub path: String,
    /// MOQT の fragment (`#` 以降)
    ///
    /// draft-ietf-moq-transport-23 §6.1.1 (Fragment Identifiers) によりサーバーへは
    /// 送信しない。接続経路 (`:path` / PATH option / SNI) では参照しない。
    /// `msf` fragment の track-identifier とパラメータの解釈結果は [`ServerUrl::msf`]、
    /// 予約パラメータ `cat` の認可トークンは [`ServerUrl::cat_tokens`] に取り出している。
    pub fragment: Option<MoqtFragment>,
    /// MSF fragment (`#msf:...`) の解釈結果
    ///
    /// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の
    /// `msf-fragment-value = track-identifier [ "&" parameter-list ]` をパースした結果で、
    /// track-identifier が示す namespace と track name、パラメータ列を保持する。
    ///
    /// fragment が無い場合と fragment type が `msf` 以外の場合は `None`。
    /// `msf` fragment は moq-pub / moq-sub が解釈すると宣言した fragment type であり、形式が
    /// §11.1 の ABNF に一致しない場合は [`parse_url`] がエラーにする。
    pub msf: Option<MsfFragment>,
    /// MSF fragment の `cat` パラメータから取り出した C4M 認可トークン (出現順)
    ///
    /// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) は `cat` を
    /// "A base64 encoded C4M token" と定め、draft-ietf-moq-c4m-02 §2 / §5 は
    /// トークンを URL に埋め込むときの Base64 エンコードを定める。
    /// Base64 をデコードしたバイト列が MOQT の AUTHORIZATION_TOKEN
    /// (Token Type CAT) の Token Value になる (draft-ietf-moq-c4m-02 §8.2.1)。
    ///
    /// `msf` 以外の fragment と `cat` パラメータ無しの `msf` fragment では空。
    /// v01 の予約パラメータ `c4m` は v02 で `cat` に改名された (Appendix A.1.7)。本実装は
    /// 旧 `c4m` を予約パラメータとして扱わず、認可トークンの供給元にしない (fail-closed
    /// の方針)。
    /// 同一のトークンが複数回現れた場合は 1 つに畳む
    /// (draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression) は
    /// alias 解決後の (Token Type, Token Value) の重複を拒否するため)。
    pub cat_tokens: Vec<Vec<u8>>,
}

/// `Debug` に出す authority と userinfo のバイト長を決める
///
/// authority は userinfo (`user:password@host`) を含み得る。RFC 3986 §3.2.1 は `user:password`
/// 形式の userinfo を deprecated とし、最初の `:` より後ろのデータを平文で表示しないこと
/// (SHOULD、`:` より後ろが空の場合を除く) を推奨する。本実装は安全側に倒し、userinfo 全体を
/// 実値で表示しない。最後の `@` より後ろの host / port だけを返し、`@` を含まない場合は
/// そのまま返してバイト長を `None` にする。
fn authority_debug_fields(authority: &str) -> (Option<usize>, &str) {
    // userinfo の区切りは最後の `@` とする (userinfo に `@` は現れないが、安全側に倒す)
    match authority.rsplit_once('@') {
        Some((userinfo, host)) => (Some(userinfo.len()), host),
        None => (None, authority),
    }
}

impl core::fmt::Debug for ServerUrl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // フィールドを追加したときに表示漏れをコンパイラが検出できるよう、`..` を使わずに分解する
        let Self {
            authority,
            path,
            fragment,
            msf,
            cat_tokens,
        } = self;
        // path は query を含み、query は認可トークンを含み得るため、`?` より前だけを表示する
        let (path_without_query, query) = match path.split_once('?') {
            Some((path, query)) => (path, Some(query.len())),
            None => (path.as_str(), None),
        };
        // authority は userinfo (`user:password@host`) を含み得るため、最後の `@` より前を
        // 実値で表示しない。`@` より後ろの host / port は機密値でない
        let (userinfo_bytes, authority) = authority_debug_fields(authority);
        let mut debug = f.debug_struct("ServerUrl");
        debug.field("authority", &authority);
        // userinfo が無い場合の表示を変えないよう、存在するときだけフィールドを足す
        if let Some(userinfo_bytes) = userinfo_bytes {
            debug.field("userinfo_bytes", &userinfo_bytes);
        }
        debug
            .field("path", &path_without_query)
            .field("query", &query)
            .field("fragment", fragment)
            .field("msf", msf)
            .field("cat_token_count", &cat_tokens.len())
            .field(
                "cat_token_bytes",
                &cat_tokens
                    .iter()
                    .map(|token| token.len())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// URL をパースして authority ・ path ・ fragment ・ C4M 認可トークンを取得する
///
/// scheme は `moqt://` だけを受け付ける (`MOQT://` も受理する。RFC 3986 §3.1 に従い
/// scheme は大文字小文字を区別しない)。接続経路の選択は I/O 層 (tokio-moq crate) が行う。
/// scheme は比較のみを大文字小文字非区別に行い、authority / path / query / fragment は入力の
/// 文字列をそのまま保持する (RFC 3986 §6.2.2.1 は scheme と host を大文字小文字非区別とするが、
/// host を入力のまま使うのは DNS / SNI の非区別性に依存する設計判断である)。
///
/// authority は空白 / 制御文字を含まないことを検証する (host / port としての検証は接続先を
/// 決めるときに [`authority_parts`] が行う)。path (query を含む) の検証には SETUP の
/// PATH option と同じ `crate::setup_uri::validate_path` を使う。fragment は
/// `:path` と PATH option には含めない。draft-ietf-moq-transport-23 §6.1.1
/// (Fragment Identifiers) の `<type>:<value>` として解釈し、同節の文字種の MUST に
/// 一致しない場合はエラーにする。同 draft §16.2 (Media Type Registration) は
/// "Fragment identifiers for application/moqt follow the syntax defined in Section 6.1.1."
/// と定める。この仕様は将来 draft 改訂で変更される可能性がある。
///
/// `type` が `msf` の場合は value を MSF fragment (`track-identifier [ "&" parameter-list ]`)
/// として検証し、track-identifier の解釈結果を [`ServerUrl::msf`] に、予約パラメータ `cat` を
/// Base64 デコードした結果を [`ServerUrl::cat_tokens`] に入れる。MSF fragment の形式が
/// 不正な場合はエラーにする。
///
/// # Errors
///
/// すべて [`MoqtUriError`] として返す。
///
/// - `moqt://` 以外の scheme、または `:` を含まない URL: `unsupported URL scheme`
/// - authority の欠落 (`//` が無い、または `//` の直後の authority が空): `requires authority`
/// - authority または path に空白 / 制御文字を含む: `invalid URL`
/// - path (query を含む) が RFC 3986 の `path-abempty [ "?" query ]` に一致しない: `invalid URL`
/// - fragment が `<type>:<value>` でない / type の文字種が §6.1.1 に一致しない: `invalid moqt URI fragment`
/// - `msf` fragment が MSF §11.1 の ABNF に一致しない: `invalid MSF fragment`
/// - `cat` の値が Base64 でない / 空: `invalid cat parameter`
/// - URL が [`MAX_MOQT_URL_LENGTH`] バイトを超える: `URL is too long`
///
/// query と fragment は認可トークンを含み得て (connection URI のパラメータは
/// draft-ietf-moq-msf-02 §11.5.2、fragment の `cat` は §11.1.1)、解析エラーはログや CLI の
/// 標準エラーに出るため、エラーメッセージには入力 URL 全体とパラメータ値を含めない。
/// scheme、`authority` / `path` などの成分名、空白のバイト位置、MSF fragment の
/// track-identifier、パラメータ名、パラメータ位置 (いずれも機密値でない) だけを示し、
/// fragment type の値は示さない。
pub fn parse_url(url: &str) -> Result<ServerUrl, MoqtUriError> {
    // 長大な URL で分解やパーセントデコードに時間とメモリを使わないよう、先頭で長さを
    // 検証する。GOAWAY の New Session URI の上限 (8,192 バイト) と揃える
    if url.len() > MAX_MOQT_URL_LENGTH {
        return Err(MoqtUriError::UrlTooLong);
    }
    // RFC 3986 §3 (`URI = scheme ":" hier-part`) が scheme を `:` の前に置くことを定め、
    // §3.1 (Scheme) が比較の大文字小文字非区別を定める。エラーメッセージの生成は 1 箇所に集約する。
    let Some((scheme, rest)) = url.split_once(':') else {
        return Err(MoqtUriError::UnsupportedScheme { scheme: None });
    };
    // `:` より前は、URL でない入力では任意の文字列になり得る。RFC 3986 §3.1 の scheme の
    // 文字種に一致するときだけ示し、query / fragment の認可トークンを反射させない
    if !is_uri_scheme(scheme) {
        return Err(MoqtUriError::UnsupportedScheme { scheme: None });
    }
    if !scheme.eq_ignore_ascii_case("moqt") {
        return Err(MoqtUriError::UnsupportedScheme {
            scheme: Some(scheme.to_string()),
        });
    }
    // RFC 3986 §3 は `//` の有無で authority の有無が決まり、draft-ietf-moq-transport-23
    // §6.1 も `moqt-URI = "moqt" "://" authority ...` と `//` を必須にする。未対応 scheme と
    // 区別できるよう、`//` の欠落は authority の欠落として報告する。
    let Some(rest) = rest.strip_prefix("//") else {
        return Err(MoqtUriError::MissingAuthority);
    };
    let (before_fragment, raw_fragment) = split_fragment(rest);
    let (authority, path) = split_authority_path(before_fragment);
    if authority.is_empty() {
        return Err(MoqtUriError::MissingAuthority);
    }
    // RFC 3986 §2 (Characters) の `pchar` は `unreserved` / `pct-encoded` / sub-delims /
    // ":" / "@" であり、空白 (SP / HTAB) と制御文字を含まない。path に残った空白は SETUP の
    // PATH option で `PATH does not conform to RFC 3986` になり、authority に残った空白は
    // 名前解決の失敗になる。原因が分かるように、接続の前に URL として拒否する。
    // fragment は解釈する仕様が意味を定めるため対象外にし、percent-encoding された
    // `%20` は RFC 3986 §2.1 の `pct-encoded` として正当なので拒否しない。
    if let Some((component, index)) = first_url_whitespace(&authority, &path) {
        // 成分名とバイト位置は機密値でないため示し、URL 全体は示さない
        return Err(MoqtUriError::InvalidUrl { component, index });
    }
    // 空白 / 制御文字の位置を報告した後で、path と query の文字種を RFC 3986 の ABNF で
    // 検証する。SETUP の PATH option と同じ検証関数を使い、接続層で `PATH does not conform
    // to RFC 3986` になる入力を URL の時点で拒否する。エラーメッセージには path の実値を
    // 含めない (query に認可トークンを含み得るため)。
    crate::setup_uri::validate_path(path.as_bytes()).map_err(|_| MoqtUriError::InvalidPath)?;
    let fragment = match raw_fragment {
        Some(fragment) => Some(parse_moqt_fragment(fragment)?),
        None => None,
    };
    // draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation): fragment type
    // "msf" の value は MSF の track-identifier とパラメータ列である。moq-pub / moq-sub が解釈するのは
    // track-identifier が示す namespace、予約パラメータ cat の認可トークン、予約パラメータ
    // connection の接続種別である。
    // 同じ value を 2 度パースしないよう、解釈結果を 1 度だけ作って共有する。
    let msf = match &fragment {
        Some(f) if f.fragment_type == "msf" => Some(parse_msf_value(&f.value)?),
        _ => None,
    };
    let cat_tokens = match &msf {
        Some(msf) => parse_cat_tokens(msf)?,
        None => Vec::new(),
    };
    Ok(ServerUrl {
        authority,
        path,
        fragment,
        msf,
        cat_tokens,
    })
}

impl ServerUrl {
    /// MSF fragment の track-identifier が示す Track Namespace を返す
    ///
    /// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の
    /// track-identifier を §11.1.2 (MSF Namespace-Name String Encoding) としてパースした
    /// namespace である。`msf` fragment が無い場合と `msf` 以外の fragment の場合は `None`。
    pub fn msf_namespace(&self) -> Option<&TrackNamespace> {
        self.msf.as_ref().map(|msf| &msf.namespace)
    }
}

/// URL の `#` 以降を fragment として分離する
///
/// 戻り値は fragment を除いた URI と、`#` の直後から末尾までの fragment の生文字列。
/// fragment の中身の解釈は scheme ごとに異なるため [`parse_moqt_fragment`] が行う。
///
/// RFC 3986 §3.5 は `fragment` が URI の末尾までであると定めるため、2 個目以降の `#` も
/// fragment の一部として切り出す。この関数は文字列を分離するだけで検証しない。
fn split_fragment(rest: &str) -> (&str, Option<&str>) {
    match rest.find('#') {
        Some(hash) => (&rest[..hash], Some(&rest[hash + 1..])),
        None => (rest, None),
    }
}

/// authority と path のうち、空白または制御文字を最初に含む成分を返す
///
/// 戻り値は成分名 (`authority` / `path`) と、その成分の先頭からのバイト位置。
/// ASCII の空白 (SP / HTAB / LF / CR 等) と制御文字 (0x00-0x1F / 0x7F) を対象にする。
/// RFC 3986 §2 (Characters) は `host` / `path` にこれらを含めない。
/// 非 ASCII の空白 (全角スペース等) は `pct-encoded` ではないが、UTF-8 のままでも
/// 接続層で意味を持たないため、ここでは ASCII の空白と制御文字だけを拒否する
/// (非 ASCII の文字は [`crate::setup_uri::validate_path`] が path について拒否する)。
fn first_url_whitespace(authority: &str, path: &str) -> Option<(&'static str, usize)> {
    for (name, component) in [("authority", authority), ("path", path)] {
        if let Some(index) = component
            .bytes()
            .position(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Some((name, index));
        }
    }
    None
}

/// moqt URI の fragment を `<type>:<value>` として解釈する
///
/// draft-ietf-moq-transport-23 §6.1.1 (Fragment Identifiers) は moqt URI の fragment を
/// 登録済みの fragment type と `:` で始めると MUST で定め、type の文字種を
/// "Fragment type identifiers MUST consist of ASCII lowercase letters, digits, and hyphens (a-z, 0-9, -)."
/// と定める (§6.1.1 に ABNF は無く、本文の MUST で示される)。`:` が無い fragment と
/// 空の type と文字種に一致しない type は拒否する。
/// value は type を登録した仕様が意味を定めるため、最初の `:` 以降をそのまま保持する。
/// `#` は fragment の中に現れ得ない (RFC 3986 §3.5) ため、2 個目以降の `#` は拒否する。
///
/// この仕様は将来 draft 改訂で変更される可能性がある。
///
/// エラーメッセージには fragment の実値を含めない (認可トークンなどの機密値を含み得るため)。
fn parse_moqt_fragment(fragment: &str) -> Result<MoqtFragment, MoqtUriError> {
    if fragment.contains('#') {
        return Err(MoqtUriError::FragmentContainsHash);
    }
    let Some((fragment_type, value)) = fragment.split_once(':') else {
        return Err(MoqtUriError::MalformedFragment);
    };
    if !is_fragment_type(fragment_type) {
        return Err(MoqtUriError::InvalidFragmentType);
    }
    Ok(MoqtFragment {
        fragment_type: fragment_type.to_string(),
        value: value.to_string(),
    })
}

/// fragment type が draft-ietf-moq-transport-23 §6.1.1 の文字種の MUST に一致するかを返す
fn is_fragment_type(fragment_type: &str) -> bool {
    !fragment_type.is_empty()
        && fragment_type
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// RFC 3986 §3.1 の `scheme = ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` に一致するかを返す
///
/// URL でない入力の `:` より前は任意の文字列になり得るため、エラーメッセージに示してよい
/// scheme かどうかの判定に使う。
fn is_uri_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// `msf` fragment の value を MSF fragment としてパースする
///
/// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の
/// `msf-fragment-value = track-identifier [ "&" parameter-list ]` に従い、value 全体を
/// [`parse_msf_fragment`] で検証する。MSF fragment の形式が不正な場合は [`parse_url`] の
/// エラーとして扱う (moq-pub / moq-sub が解釈すると宣言した fragment type の値は、黙って無視せず
/// 仕様どおりに扱う)。
///
/// # Errors
///
/// - MSF fragment が §11.1 の ABNF に一致しない: `invalid MSF fragment`
///
/// エラーメッセージにはパラメータ値を含めない (認可トークンなどの機密値を含み得るため)。
/// track-identifier とパラメータ名は機密値でないため、内側の [`parse_msf_fragment`] の
/// メッセージ経由で含まれ得る。
fn parse_msf_value(fragment_value: &str) -> Result<MsfFragment, MoqtUriError> {
    // parse_msf_fragment は `msf:` 前置を含む fragment 全体を受け取る
    parse_msf_fragment(&format!("msf:{fragment_value}"))
        .map_err(|e| MoqtUriError::InvalidMsfFragment(e.to_string()))
}

/// パース済みの `msf` fragment から `cat` パラメータの認可トークンを取り出す
///
/// 予約パラメータ `cat` を読む (draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters))。
///
/// 各 `cat` の値は RFC 3986 §2.1 (Percent-Encoding) の `%XX` をデコードしてから
/// Base64 としてデコードする。得られたバイト列が MOQT の AUTHORIZATION_TOKEN
/// (Token Type CAT) の Token Value になる (draft-ietf-moq-c4m-02 §8.2.1)。
/// この関数はバイト列を取り出すだけで、トークンの検証と認可は行わない。
///
/// # Errors
///
/// - `cat` の値が Base64 でない / 空: `invalid cat parameter`
///
/// エラーメッセージには `cat` の実値を含めない (認可トークンそのものであるため)。
fn parse_cat_tokens(msf: &MsfFragment) -> Result<Vec<Vec<u8>>, MoqtUriError> {
    let mut tokens: Vec<Vec<u8>> = Vec::new();
    // 重複の判定を `tokens.contains` の線形探索にすると cat の数で O(T²) になるため、
    // `HashSet` で O(1) にする。返す順序は出現順を保つため Vec にも積む
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for text in msf.cat_tokens() {
        let token = decode_cat_token(text)?;
        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression):
        // alias 解決後の (Token Type, Token Value) の重複は送れないため、同一トークンは畳む
        if seen.insert(token.clone()) {
            tokens.push(token);
        }
    }
    Ok(tokens)
}

/// `cat` パラメータの値を認可トークンのバイト列へデコードする
///
/// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) は `cat` を
/// "A base64 encoded C4M token" と定める。RFC 4648 は §4 の Base64 と §5 の
/// base64url を定義しており、draft-ietf-moq-c4m-02 §2 / §5 はどちらを使うかを指定しないため、
/// 両方とパディングの有無を受理する (library の `CatToken::decode` が URL 埋め込みの
/// Base64 を扱う規則と同じである)。
///
/// # Errors
///
/// - Base64 としてデコードできない / デコード結果が空: `invalid cat parameter`
///
/// エラーメッセージには入力の実値を含めない (認可トークンそのものであるため)。
fn decode_cat_token(text: &str) -> Result<Vec<u8>, MoqtUriError> {
    // RFC 3986 §2.1 (Percent-Encoding): MSF のパラメータ列は library が生の文字列で
    // 返すため、Base64 アルファベット外の `%XX` をここでデータバイトへ戻す。
    // Base64 のテキストは ASCII のみのため、UTF-8 でなければ Base64 として不正である。
    let decoded_text =
        String::from_utf8(percent_decode(text)).map_err(|_| MoqtUriError::InvalidCatToken)?;
    for bytes in [
        Base64UrlUnpadded::decode_vec(&decoded_text),
        Base64Url::decode_vec(&decoded_text),
        Base64::decode_vec(&decoded_text),
        Base64Unpadded::decode_vec(&decoded_text),
    ] {
        if let Ok(token) = bytes
            && !token.is_empty()
        {
            return Ok(token);
        }
    }
    Err(MoqtUriError::InvalidCatToken)
}

/// RFC 3986 §2.1 (Percent-Encoding) の `%XX` をデータバイトへデコードする
///
/// 入力は [`parse_msf_fragment`] が `pct-encoded` (`%` HEXDIG HEXDIG) として検証済みで
/// あるため、`%` の後は必ず hex 2 桁である。hex は大文字小文字を区別しない。
fn percent_decode(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            decoded.push((hex_digit(bytes[i + 1]) << 4) | hex_digit(bytes[i + 2]));
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    decoded
}

/// 1 文字の hex を値へ変換する
fn hex_digit(byte: u8) -> u8 {
    // parse_msf_fragment が `pct-encoded` の hex 2 桁を検証済みのため必ず成功する
    (byte as char)
        .to_digit(16)
        .expect("hex digit validated by parse_msf_fragment") as u8
}

/// authority と path を分離する
///
/// path には query (`?` 以降) を含める。draft-ietf-moq-transport-23 §9.1.2 (PATH) は
/// query が存在する場合に `?` と query を PATH option へ連結することを MUST とするため。
///
/// RFC 3986 §3.2 は authority が `/` / `?` / `#` で終端すると定めるため、`#` 以降
/// (fragment) は path に含めない。呼び出し元の [`parse_url`] は先に fragment を分離するが、
/// この関数を単独で呼んでも fragment が path に混入しない。
/// 例: `split_authority_path("example.com/path#type:value")` は
/// `("example.com", "/path")`、`split_authority_path("example.com#type:value")` は
/// `("example.com", "/")` を返す。
/// path が空の場合は `/` を補う。RFC 3986 §6.2.3 は
/// "a URI that uses the generic syntax for authority with an empty path should be normalized to
/// a path of \"/\"" と定めるため、query のみの場合も `/` を補う。
fn split_authority_path(rest: &str) -> (String, String) {
    // authority は最初の `/` / `?` / `#` まで (RFC 3986 §3.2)
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest[..end].to_string();
    // authority の終端が `/` または `?` のときは `#` がここに残るため切り落とす
    // (RFC 3986 §3.2 の終端文字のうち `#` だけは authority の後ろに現れる)
    let path_and_query = &rest[end..];
    let path_and_query = match path_and_query.find('#') {
        Some(fragment_start) => &path_and_query[..fragment_start],
        None => path_and_query,
    };
    let path = if path_and_query.is_empty() {
        "/".to_string()
    } else if path_and_query.starts_with('?') {
        // path が空で query のみの場合は `/` を補う
        format!("/{path_and_query}")
    } else {
        path_and_query.to_string()
    };
    (authority, path)
}

/// authority から host 部 (ポートを除く) を取り出す
///
/// TLS の SNI / 証明書検証に使う server_name はポートを含まないため、ここで分離する。
/// IPv6 リテラルは `[` から `]` までを host とし、`]` が無い場合は authority 全体を返す。
/// IPv4 / ホスト名は最後の `:` より前を host とし、ポートが無い場合は authority 全体を返す。
pub fn host_from_authority(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return match rest.find(']') {
            Some(end) => &rest[..end],
            // 閉じ括弧が無い不正な形式はそのまま返す (authority_parts が解決段階で拒否する)
            None => authority,
        };
    }
    match authority.rfind(':') {
        Some(pos) => &authority[..pos],
        None => authority,
    }
}

/// URI でポートを省略したときに使う既定ポート
///
/// draft-ietf-moq-transport-23 §6.1.2 (Dereferencing a MOQT URI) は
/// "If the port is omitted in the URI, a default port of 443 is used." と定める。
/// QUIC 直結と WebTransport (HTTP/3 / HTTP/2) のどの経路でも同じ 443 を既定値として使う。
/// この仕様は将来 draft 改訂で変更される可能性がある。
const DEFAULT_MOQT_PORT: u16 = 443;

/// authority から取り出した接続先の host と port
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorityParts<'a> {
    /// ホスト名または IP アドレス (ポートを含まない)
    pub host: &'a str,
    /// ポート (authority で省略されている場合は既定の 443)
    pub port: u16,
}

impl AuthorityParts<'_> {
    /// `ToSocketAddrs` (`SocketAddr` または `lookup_host`) として解釈できる形の接続先文字列
    ///
    /// IPv6 リテラルは `[` `]` で囲む。[`host_from_authority`] はブラケットを外して
    /// host を返すため、そのまま連結すると `2001:db8::1:443` になって解釈できない。
    pub fn socket_addr_string(self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// authority から host と port を取り出す
///
/// host は [`host_from_authority`] と同じ規則で取り出す (IPv6 リテラルは `[` から `]`
/// まで)。port が省略されている場合は既定ポート 443 にする
/// (draft-ietf-moq-transport-23 §6.1.2)。
///
/// 受理する host は RFC 3986 §3.2.2 (Host) の `IP-literal / IPv4address / reg-name` のうち
/// IPv6 リテラル、IPv4 リテラル、reg-name である。IPvFuture は受け付けない。
/// RFC 3986 §3.2.2 は未知の version flag を持つ IP-literal を dereference する
/// アプリケーションに 'address mechanism not supported' のエラーを返すことを推奨する。
/// RFC 6874 の zone id 付き IPv6 リテラル (`[fe80::1%25en0]`) も受け付けない。
/// RFC 3986 §3.2.2 は "This syntax does not support IPv6 scoped addressing zone identifiers."
/// と定め、[`core::net::SocketAddr`] も zone id を解釈できない。
///
/// 次の authority はエラーにする。draft-ietf-moq-transport-23 §6.1 (MOQT URI Scheme) は
/// "The authority portion MUST NOT contain an empty host portion." と定める
/// (この仕様は将来 draft 改訂で変更される可能性がある)。
///
/// IPv6 リテラルを `[` `]` で囲む規則は RFC 3986 §3.2.2 (Host)、ポートを数字にする
/// 規則は RFC 3986 §3.2.3 (Port) による。ポート 0 は RFC 3986 §3.2.3 の `port = *DIGIT`
/// としては妥当だが接続先として使えないため受け付けない。
///
/// userinfo も受け付けない。RFC 3986 §3.2 の authority 構文は userinfo を許すが、
/// draft-ietf-moq-transport-23 §6.1 は userinfo に言及せず、RFC 3986 §3.2.1 は受け取った
/// reference 中の userinfo を reject する選択を許す
/// ("Applications may choose to ignore or reject such data when it is received as part of a reference")。
///
/// - host が空 (`""` / `":4443"` / `"[]"`)
/// - `[` `]` の中身が IPv6 アドレスでない (`[example.com]` / `[v1.fe80::]` / `[fe80::1%25en0]`)
/// - IPv6 リテラルの `]` が無い、または `]` の直後がポート区切りでない (`[::1` / `[::1]x`)
/// - ブラケット無しの host に `:` が残る (裸の IPv6 リテラル `2001:db8::1`)
/// - ポートの区切りがあるのに数字が続かない (`127.0.0.1:` / `127.0.0.1:abc`)
/// - ポートが 0 (`127.0.0.1:0`)
/// - userinfo を含む (`user@127.0.0.1`)
///
/// 最後に RFC 3986 §3.2 の authority の構文を
/// `crate::setup_uri::validate_authority` で検証する (reg-name の文字種、`pct-encoded`
/// の hex 2 桁など)。SETUP の AUTHORITY option と同じ検証関数を使い、接続層で失敗する
/// 入力を解決の前に拒否する。
pub fn authority_parts(authority: &str) -> Result<AuthorityParts<'_>, MoqtUriError> {
    let host = host_from_authority(authority);
    // `@` を含む authority は userinfo として拒否し、host として名前解決に回さない。
    // port の解釈より先に判定し、`user:pass@host` を port のエラーとして報告しない
    if authority.contains('@') {
        return Err(invalid_authority(authority, "userinfo is not supported"));
    }

    let port_text = if authority.starts_with('[') {
        // IPv6 リテラルは `]` の後ろだけがポート部分になる
        let end = authority
            .find(']')
            .ok_or_else(|| invalid_authority(authority, "missing ']'"))?;
        let after = &authority[end + 1..];
        if after.is_empty() {
            None
        } else if let Some(text) = after.strip_prefix(':') {
            Some(text)
        } else {
            return Err(invalid_authority(authority, "unexpected text after ']'"));
        }
    } else {
        authority.rfind(':').map(|pos| &authority[pos + 1..])
    };

    if host.is_empty() {
        return Err(invalid_authority(authority, "empty host"));
    }
    // `[` `]` の中身は IPv6 アドレスに限る (RFC 3986 §3.2.2 の IP-literal)
    if authority.starts_with('[') && host.parse::<core::net::Ipv6Addr>().is_err() {
        return Err(invalid_authority(
            authority,
            "the host in '[' and ']' must be an IPv6 address",
        ));
    }
    if !authority.starts_with('[') && host.contains(':') {
        return Err(invalid_authority(
            authority,
            "IPv6 literal must be enclosed in '[' and ']'",
        ));
    }

    let port = match port_text {
        None => DEFAULT_MOQT_PORT,
        Some("") => return Err(invalid_authority(authority, "empty port")),
        Some(text) => {
            let port = text
                .parse::<u16>()
                .map_err(|e| invalid_authority(authority, &e.to_string()))?;
            if port == 0 {
                return Err(invalid_authority(authority, "port 0 cannot be used"));
            }
            port
        }
    };

    // 上の検査は接続先としての意味 (userinfo / ポート / IPv6 リテラル) を扱う。ここでは
    // RFC 3986 §3.2 の authority としての文字種を SETUP の AUTHORITY option と同じ規則で
    // 検証し、名前解決へ渡す前に不正な入力を拒否する。
    crate::setup_uri::validate_authority(authority.as_bytes())
        .map_err(|_| invalid_authority(authority, "not a valid RFC 3986 authority"))?;

    Ok(AuthorityParts { host, port })
}

/// authority の解釈に失敗したことを表すエラーを作る
///
/// userinfo を含む authority はパスワードなどの機密値を含み得るため、その場合は authority を
/// メッセージに含めない。この判定をここに集約し、呼び出し側が authority を渡すだけで安全に
/// なるようにする。
fn invalid_authority(authority: &str, reason: &str) -> MoqtUriError {
    if authority.contains('@') {
        return MoqtUriError::InvalidAuthority(format!("invalid server address: {reason}"));
    }
    MoqtUriError::InvalidAuthority(format!("invalid server address '{authority}': {reason}"))
}

/// 2 つの URL が同じ session を指すか
///
/// GOAWAY の New Session URI が現在の URL と同じかどうかの判定に使う。`ServerUrl` は
/// 全体の `PartialEq` を持たないため、session を決める authority / path / fragment を比較する。
/// fragment には cat の認可トークンも含まれるため、トークンだけが異なる URL は同一 session
/// とみなさない (別 origin / 別トークンは I/O 層の `migration_target` が移行先として解決する)。
pub fn same_session_url(current: &ServerUrl, target: &ServerUrl) -> bool {
    current.authority == target.authority
        && current.path == target.path
        && current.fragment == target.fragment
}

/// 2 つの [`ServerUrl`] が同じ origin を指すか
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は New Session URI に同じ scheme を使うことを
/// SHOULD とする。scheme は [`parse_url`] が `moqt://` に固定しているため、ここでは host と
/// port を比較する。host は RFC 3986 §3.2.2 により大文字小文字を区別せず、port の省略時は
/// 既定ポート 443 を使う (draft-ietf-moq-transport-23 §6.1.2)。
pub fn same_origin(a: &ServerUrl, b: &ServerUrl) -> bool {
    let (Ok(a), Ok(b)) = (authority_parts(&a.authority), authority_parts(&b.authority)) else {
        return false;
    };
    a.port == b.port && a.host.eq_ignore_ascii_case(b.host)
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloc::{format, string::ToString, vec};
    use base64ct::{Base64, Base64Unpadded, Base64UrlUnpadded, Encoding};

    use crate::name::serialize_namespace;

    /// path 付き URL は authority と path に分離される
    #[test]
    fn split_authority_path_separates_authority_and_path() {
        assert_eq!(
            split_authority_path("127.0.0.1:4443/path"),
            ("127.0.0.1:4443".to_string(), "/path".to_string())
        );
    }

    /// path が無い場合は path を `/` にする
    #[test]
    fn split_authority_path_defaults_to_root() {
        assert_eq!(
            split_authority_path("127.0.0.1:4443"),
            ("127.0.0.1:4443".to_string(), "/".to_string())
        );
    }

    /// query は path に含める (draft-ietf-moq-transport-23 §9.1.2 PATH)
    #[test]
    fn split_authority_path_keeps_query_in_path() {
        assert_eq!(
            split_authority_path("127.0.0.1:4443/path?x=1&y=2"),
            ("127.0.0.1:4443".to_string(), "/path?x=1&y=2".to_string())
        );
    }

    /// path が空で query のみの場合も `/` を補って query を保持する
    #[test]
    fn split_authority_path_keeps_query_without_path() {
        assert_eq!(
            split_authority_path("127.0.0.1:4443?x=1"),
            ("127.0.0.1:4443".to_string(), "/?x=1".to_string())
        );
    }

    /// fragment (`#` 以降) は path に含めない (RFC 3986 §3.2)
    #[test]
    fn split_authority_path_stops_at_fragment() {
        assert_eq!(
            split_authority_path("example.com/path#type:value"),
            ("example.com".to_string(), "/path".to_string()),
            "path 付き URL でも fragment を path に含めないこと"
        );
        assert_eq!(
            split_authority_path("example.com#type:value"),
            ("example.com".to_string(), "/".to_string()),
            "authority 直後の fragment は path を `/` にすること"
        );
        assert_eq!(
            split_authority_path("example.com?x=1#type:value"),
            ("example.com".to_string(), "/?x=1".to_string()),
            "query の後の fragment も path に含めないこと"
        );
        assert_eq!(
            split_authority_path("#type:value"),
            (String::new(), "/".to_string()),
            "`#` のみの入力は authority を空文字列、path を `/` にすること"
        );
        assert_eq!(
            split_authority_path("example.com/path#type:value#extra"),
            ("example.com".to_string(), "/path".to_string()),
            "2 個目以降の `#` も fragment として path に含めないこと"
        );
    }

    /// moqt:// URL は query が path に残る
    #[test]
    fn parse_url_parses_moqt_scheme_with_query() {
        let url = parse_url("moqt://127.0.0.1:4443/path?x=1").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "127.0.0.1:4443");
        assert_eq!(url.path, "/path?x=1");
    }

    /// authority と path に含まれる空白と制御文字は拒否する
    ///
    /// RFC 3986 §2 (Characters) は `host` と `path` に空白を含めない。受理すると
    /// 名前解決の失敗や SETUP の `PATH does not conform to RFC 3986` という
    /// 原因の分かりにくいエラーになるため、URL の検証で拒否する。
    #[test]
    fn parse_url_rejects_whitespace_in_authority_and_path() {
        for url in [
            "moqt://exa mple.com/app",
            "moqt://127.0.0.1:4443/a b",
            "moqt://127.0.0.1:4443/a\tb",
            "moqt://example.com/a\nb",
            "moqt://example.com/a\u{0}b",
        ] {
            let err = parse_url(url)
                .expect_err("空白 / 制御文字はエラーになること")
                .to_string();
            assert!(
                err.contains("invalid URL"),
                "URL の検証エラーとして返ること: {err}"
            );
            assert!(
                !err.contains(url),
                "入力の URL 全体はエラーに含めないこと: {err}"
            );
        }
    }

    /// 空白のエラーは原因の成分を報告する
    #[test]
    fn parse_url_reports_whitespace_component() {
        let err = parse_url("moqt://exa mple.com/app")
            .expect_err("エラーになること")
            .to_string();
        assert!(
            err.contains("'authority' contains a whitespace or control character at byte 3"),
            "authority の位置を報告すること: {err}"
        );

        let err = parse_url("moqt://127.0.0.1:4443/a b")
            .expect_err("エラーになること")
            .to_string();
        assert!(
            err.contains("'path' contains a whitespace or control character at byte 2"),
            "path の位置を報告すること: {err}"
        );

        // userinfo を含む authority でも、userinfo の値を反射しない
        let err = parse_url("moqt://alice:s3cr3t@exa mple.com/app")
            .expect_err("エラーになること")
            .to_string();
        assert!(
            !err.contains("alice") && !err.contains("s3cr3t"),
            "userinfo を含めないこと: {err}"
        );

        // query を含む path のエラーでも、query の値を反射しない
        let err = parse_url("moqt://example.com/app?token=SECRETVALUE x")
            .expect_err("エラーになること")
            .to_string();
        assert!(!err.contains("SECRETVALUE"), "query を含めないこと: {err}");
    }

    /// percent-encoding された空白は path として受理する
    ///
    /// RFC 3986 §2.1 の `pct-encoded` は正当な表現であり、空白そのものではない。
    #[test]
    fn parse_url_accepts_percent_encoded_space_in_path() {
        let url = parse_url("moqt://example.com/a%20b").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "example.com");
        assert_eq!(url.path, "/a%20b");
    }

    /// fragment の空白は URL の検証では拒否しない
    ///
    /// fragment は解釈する仕様が意味を定めるため、authority / path と同じ規則を課さない。
    #[test]
    fn parse_url_keeps_whitespace_in_fragment() {
        let url = parse_url("moqt://example.com/app#type:a b")
            .expect("fragment の空白は URL の検証で拒否しないこと");
        assert_eq!(url.authority, "example.com");
        assert_eq!(url.path, "/app");
        assert_eq!(
            url.fragment.as_ref().map(|f| f.value.as_str()),
            Some("a b"),
            "fragment の値はそのまま保持すること"
        );
    }

    /// `moqt://` 以外の scheme はエラーになる (接続経路は --transport で選ぶ)
    #[test]
    fn parse_url_rejects_unknown_scheme() {
        for (url, scheme) in [
            ("ftp://127.0.0.1:4443", Some("ftp")),
            ("https://example.com:443/foo?bar=baz", Some("https")),
            // `:` より前が RFC 3986 §3.1 の scheme の文字種に一致しないため、値を示さない
            ("://host/path", None),
            ("cat=AQID#msf:ns--track", None),
        ] {
            let err = parse_url(url)
                .expect_err("未対応 scheme がエラーになること")
                .to_string();
            let expected = match scheme {
                Some(scheme) => format!("unsupported URL scheme '{scheme}' (use moqt://)"),
                None => "unsupported URL scheme (use moqt://)".to_string(),
            };
            assert_eq!(err, expected, "scheme だけを示すこと: {err}");
            assert!(!err.contains("bar=baz"), "query を含めないこと: {err}");
            assert!(!err.contains("AQID"), "token を反射しないこと: {err}");
        }
    }

    /// 上限ちょうどの URL は受理し、上限を超える URL は実値を出さずに拒否する
    ///
    /// GOAWAY の New Session URI の上限 (draft-ietf-moq-transport-23 §9.2、8,192 バイト) と
    /// 揃え、公開の `parse_url` へ長大な入力を渡しても分解やパーセントデコードをさせない。
    #[test]
    fn parse_url_rejects_url_longer_than_the_limit() {
        let prefix = "moqt://example.com/";
        let max_url = format!("{prefix}{}", "a".repeat(MAX_MOQT_URL_LENGTH - prefix.len()));
        assert_eq!(max_url.len(), MAX_MOQT_URL_LENGTH);
        assert!(
            parse_url(&max_url).is_ok(),
            "上限ちょうどの URL は受理すること"
        );

        let too_long = format!("{max_url}a");
        let err = parse_url(&too_long).expect_err("上限を超える URL はエラーになること");
        assert_eq!(err, MoqtUriError::UrlTooLong);
        let message = err.to_string();
        assert!(
            message.contains("URL is too long"),
            "長さ超過として分かること: {message}"
        );
        assert!(
            !message.contains("aaaa"),
            "入力の URL 全体はエラーに含めないこと: {message}"
        );

        // 長さの検証を最初に行うため、未対応 scheme でも長すぎる入力は長さ超過として拒否する
        let long_https = format!("https://example.com/{}", "a".repeat(MAX_MOQT_URL_LENGTH));
        assert_eq!(
            parse_url(&long_https).expect_err("上限を超える URL はエラーになること"),
            MoqtUriError::UrlTooLong,
            "上限を超える URL は scheme の解釈より先に拒否すること"
        );
    }

    /// `//` が無い、または `//` の直後の authority が空の URL は authority の欠落として報告する
    ///
    /// RFC 3986 §3 は `//` の有無で authority の有無が決まり、draft-ietf-moq-transport-23 §6.1 も
    /// `moqt-URI = "moqt" "://" authority path-abempty [ "?" query ]` と `//` を必須にする。
    /// scheme の比較は大文字小文字を区別しない (RFC 3986 §3.1)。
    #[test]
    fn parse_url_rejects_url_without_authority_prefix() {
        for url in [
            "moqt:/app",
            "moqt:example.com/app",
            "MOQT:/app",
            "MOQT:foo",
            "moqt:///app",
        ] {
            let err = parse_url(url)
                .expect_err("`//` が無い URL がエラーになること")
                .to_string();
            assert_eq!(
                err,
                "moqt:// URL requires authority (e.g. moqt://localhost:4443)"
            );
            assert!(!err.contains(url), "入力の URL を含めないこと: {err}");
        }
    }

    /// `:` を含まない URL は scheme を取り出せないため未対応 scheme としてエラーになる
    ///
    /// `moqt:` のように scheme が取れて `//` が無い場合は authority の欠落として報告する
    /// (テスト `parse_url_rejects_url_without_authority_prefix` を参照)。
    #[test]
    fn parse_url_rejects_url_without_scheme_delimiter() {
        assert_eq!(
            parse_url("example.com/app")
                .expect_err("scheme が無い URL がエラーになること")
                .to_string(),
            "unsupported URL scheme (use moqt://)"
        );
    }

    /// fragment は path に含めない (draft-ietf-moq-transport-23 §6.1.1)
    #[test]
    fn parse_url_excludes_fragment_from_path() {
        let url =
            parse_url("moqt://example.com/app#type:value").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "example.com");
        assert_eq!(url.path, "/app");
    }

    /// query の後ろの fragment も path に含めない (draft-ietf-moq-transport-23 §9.1.2 PATH)
    #[test]
    fn parse_url_excludes_fragment_from_path_with_query() {
        let url =
            parse_url("moqt://example.com/app?x=1#type:value").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "example.com");
        assert_eq!(url.path, "/app?x=1");
    }

    /// fragment が付いても authority から SNI 用の host を取り出せる
    #[test]
    fn parse_url_keeps_fragment_free_authority_for_sni() {
        let url = parse_url("moqt://example.com:4443/app#type:value")
            .expect("URL のパースに成功すること");
        assert_eq!(url.authority, "example.com:4443");
        assert_eq!(host_from_authority(&url.authority), "example.com");
    }

    /// IPv6 リテラルの authority と fragment を同時に扱える
    #[test]
    fn parse_url_handles_ipv6_literal_with_fragment() {
        let url =
            parse_url("moqt://[::1]:4443/path#type:value").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "[::1]:4443");
        assert_eq!(url.path, "/path");
        assert_eq!(host_from_authority(&url.authority), "::1");
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.value, "value");
    }

    /// 大文字 scheme でも fragment を分離できる (RFC 3986 §3.1)
    #[test]
    fn parse_url_splits_fragment_with_uppercase_scheme() {
        let url =
            parse_url("MOQT://example.com/app#type:value").expect("URL のパースに成功すること");
        assert_eq!(url.path, "/app");
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.fragment_type, "type");
    }

    /// authority 直後の fragment は authority を汚染せず path は `/` になる
    #[test]
    fn parse_url_keeps_authority_without_fragment() {
        let url = parse_url("moqt://example.com#type:value").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "example.com");
        assert_eq!(url.path, "/");
    }

    /// fragment の type と value を分離して保持する
    #[test]
    fn parse_url_splits_fragment_type_and_value() {
        let url =
            parse_url("moqt://example.com/app#type:value").expect("URL のパースに成功すること");
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.fragment_type, "type");
        assert_eq!(fragment.value, "value");
    }

    /// fragment の value は最初の `:` 以降をすべて含む
    #[test]
    fn parse_url_keeps_colons_in_fragment_value() {
        let url =
            parse_url("moqt://example.com/app#type:va:lue").expect("URL のパースに成功すること");
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.fragment_type, "type");
        assert_eq!(fragment.value, "va:lue");
    }

    /// fragment が無い URL は fragment を保持しない
    #[test]
    fn parse_url_has_no_fragment_without_hash() {
        let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
        assert_eq!(url.fragment, None);
    }

    /// authority が空の URL はエラーになり、入力 URL がメッセージに含まれる
    #[test]
    fn parse_url_rejects_empty_authority() {
        assert_eq!(
            parse_url("moqt://")
                .expect_err("authority が無い moqt URL がエラーになること")
                .to_string(),
            "moqt:// URL requires authority (e.g. moqt://localhost:4443)"
        );
        // fragment の検証より前に authority の有無を判定する。
        // fragment 自体が不正でも authority のエラーになることを固定する
        for url in ["moqt://?x=1#t:v", "moqt://?x=1#bad", "moqt://#bad"] {
            let err = parse_url(url)
                .expect_err("authority が無い moqt URL がエラーになること")
                .to_string();
            assert_eq!(
                err,
                "moqt:// URL requires authority (e.g. moqt://localhost:4443)"
            );
            assert!(!err.contains("x=1"), "query を含めないこと: {err}");
        }
    }

    /// `:` を含まない fragment はエラーになる (draft-ietf-moq-transport-23 §6.1.1)
    #[test]
    fn parse_url_rejects_fragment_without_colon() {
        assert_eq!(
            parse_url("moqt://example.com/app#typevalue")
                .expect_err("fragment に `:` が無い URL がエラーになること")
                .to_string(),
            "invalid moqt URI fragment (must be '<type>:<value>')"
        );
    }

    /// fragment のみ (`#` だけ) は type が無いためエラーになる (draft-ietf-moq-transport-23 §6.1.1)
    #[test]
    fn parse_url_rejects_empty_fragment() {
        assert_eq!(
            parse_url("moqt://example.com/app#")
                .expect_err("fragment のみの URL がエラーになること")
                .to_string(),
            "invalid moqt URI fragment (must be '<type>:<value>')"
        );
    }

    /// §6.1.1 の文字種の MUST に一致しない fragment type はエラーになる
    #[test]
    fn parse_url_rejects_fragment_type_outside_charset() {
        assert_eq!(
            parse_url("moqt://example.com/app#Type:value")
                .expect_err("大文字の fragment type がエラーになること")
                .to_string(),
            "invalid moqt URI fragment type (must be non-empty and consist of ASCII lowercase letters, digits, and hyphens)"
        );
        for url in [
            // 空の type は registered identifier にならない
            "moqt://example.com/app#:value",
            // アンダースコアは文字種 (a-z / 0-9 / -) に一致しない
            "moqt://example.com/app#ty_pe:value",
            // `.` は scheme には使えるが fragment type には使えない
            "moqt://example.com/app#ty.pe:value",
        ] {
            assert!(parse_url(url).is_err(), "{url} がエラーになること");
        }
    }

    /// §6.1.1 の文字種の MUST が許す数字とハイフンの type を受理する
    #[test]
    fn parse_url_accepts_digits_and_hyphens_in_fragment_type() {
        for (url, expected_type) in [
            ("moqt://example.com/app#a-b:value", "a-b"),
            ("moqt://example.com/app#1:value", "1"),
            ("moqt://example.com/app#a1-b2:value", "a1-b2"),
        ] {
            let parsed = parse_url(url).unwrap_or_else(|e| panic!("{url} のパースに失敗した: {e}"));
            let fragment = parsed.fragment.expect("fragment が保持されること");
            assert_eq!(fragment.fragment_type, expected_type, "{url} の type");
        }
    }

    /// fragment 内の 2 個目の `#` はエラーになる (RFC 3986 §3.5)
    #[test]
    fn parse_url_rejects_second_hash_in_fragment() {
        assert_eq!(
            parse_url("moqt://example.com/app#a:b#c:d")
                .expect_err("fragment 内の 2 個目の `#` がエラーになること")
                .to_string(),
            "invalid moqt URI fragment ('#' inside a fragment must be percent-encoded)"
        );
        assert!(parse_url("moqt://example.com/app#t:v#").is_err());
    }

    /// value が空でも type があれば fragment として受理する
    #[test]
    fn parse_url_accepts_empty_fragment_value() {
        let url = parse_url("moqt://example.com/app#type:").expect("URL のパースに成功すること");
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.fragment_type, "type");
        assert_eq!(fragment.value, "");
    }

    /// 大文字 scheme を小文字 scheme と同じに解釈する (RFC 3986 §3.1)
    #[test]
    fn parse_url_accepts_uppercase_scheme() {
        let url = parse_url("MOQT://127.0.0.1:4443/path").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "127.0.0.1:4443");
        assert_eq!(url.path, "/path");
    }

    /// scheme 以外の成分は大文字小文字を保持する (RFC 3986 §6.2.2.1 は host も非区別とするが入力を保持する)
    #[test]
    fn parse_url_keeps_case_of_non_scheme_components() {
        let url = parse_url("MOQT://EXAMPLE.com:4443/Path?X=Y#type:VALue")
            .expect("URL のパースに成功すること");
        assert_eq!(url.authority, "EXAMPLE.com:4443");
        assert_eq!(url.path, "/Path?X=Y");
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.value, "VALue");
    }

    /// scheme の区切りは最初の `://` で判定し、query 内の `://` は scheme とみなさない
    #[test]
    fn parse_url_keeps_scheme_delimiter_in_query() {
        let url = parse_url("moqt://example.com/app?x=a://b").expect("URL のパースに成功すること");
        assert_eq!(url.authority, "example.com");
        assert_eq!(url.path, "/app?x=a://b");
    }

    /// fragment の有無で authority と path が変わらない (fragment は経路に影響しない)
    #[test]
    fn parse_url_fragment_does_not_change_authority_and_path() {
        let with_fragment =
            parse_url("moqt://example.com/app?x=1#type:value").expect("URL のパースに成功すること");
        let without_fragment =
            parse_url("moqt://example.com/app?x=1").expect("URL のパースに成功すること");
        assert_eq!(with_fragment.authority, without_fragment.authority);
        assert_eq!(with_fragment.path, without_fragment.path);
    }

    /// `msf` fragment の cat パラメータを Base64 デコードして保持する
    #[test]
    fn parse_url_extracts_cat_token_from_msf_fragment() {
        let token = Base64::encode_string(&[0x01, 0x02, 0x03]);
        let url = parse_url(&format!(
            "moqt://example.com/app#msf:moq-example--video&cat={token}"
        ))
        .expect("URL のパースに成功すること");
        assert_eq!(url.cat_tokens, vec![vec![0x01, 0x02, 0x03]]);
        // track-identifier の解釈結果も msf に保持される
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.fragment_type, "msf");
        assert_eq!(fragment.value, format!("moq-example--video&cat={token}"));
        let msf = url.msf.as_ref().expect("MSF fragment が保持されること");
        assert_eq!(
            serialize_namespace(&msf.namespace),
            "moq-example",
            "track-identifier の namespace が取り出されること"
        );
        assert_eq!(msf.track_name, b"video", "track name が取り出されること");
    }

    /// msf fragment の track-identifier から namespace と track name を取り出す
    ///
    /// MSF URI の track-identifier は §11.1.2 の namespace-name 表現であり、`-` は
    /// namespace フィールドの区切り、`--` が namespace と track name の境界になる。
    /// URI 層の `%XX` はデータバイトとしてデコードする (`%2D` は区切りではない)。
    #[test]
    fn parse_url_extracts_msf_track_identifier() {
        let url = parse_url("moqt://example.com/app#msf:spam-egg--video")
            .expect("URL のパースに成功すること");
        let msf = url.msf.as_ref().expect("MSF fragment が保持されること");
        assert_eq!(serialize_namespace(&msf.namespace), "spam-egg");
        assert_eq!(msf.namespace.fields().len(), 2, "'-' が区切りになること");
        assert_eq!(msf.track_name, b"video");

        // `%XX` はデータバイトへデコードされるため、`%2D` は区切りではなく 1 フィールドの `-` になる
        let url = parse_url("moqt://example.com/app#msf:spam%2Degg--video")
            .expect("URL のパースに成功すること");
        let msf = url.msf.as_ref().expect("MSF fragment が保持されること");
        assert_eq!(
            msf.namespace.fields().to_vec(),
            vec![b"spam-egg".to_vec()],
            "'%2D' がリテラルの '-' として 1 フィールドになること"
        );
    }

    /// `msf_namespace` が fragment の有無と type に応じて namespace を返す
    #[test]
    fn msf_namespace_returns_namespace_only_for_msf_fragment() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video")
            .expect("URL のパースに成功すること");
        assert_eq!(
            url.msf_namespace().map(serialize_namespace),
            Some("moq-example".to_string())
        );

        // msf 以外の fragment type は track-identifier を解釈しない
        let url = parse_url("moqt://example.com/app#type:moq-example--video")
            .expect("URL のパースに成功すること");
        assert!(url.msf.is_none(), "msf 以外は MSF fragment を持たないこと");
        assert!(url.msf_namespace().is_none());

        // fragment が無い場合も持たない
        let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
        assert!(url.msf.is_none());
        assert!(url.msf_namespace().is_none());
    }

    /// パディング無しの標準 Base64 と base64url も cat として受理する
    #[test]
    fn parse_url_accepts_unpadded_and_url_safe_base64_for_cat() {
        let bytes = [0xfb, 0xff];
        for text in [
            Base64Unpadded::encode_string(&bytes),
            Base64UrlUnpadded::encode_string(&bytes),
        ] {
            let url = parse_url(&format!(
                "moqt://example.com/app#msf:moq-example--video&cat={text}"
            ))
            .unwrap_or_else(|e| panic!("{text} のパースに失敗した: {e}"));
            assert_eq!(url.cat_tokens, vec![bytes.to_vec()], "ケース {text}");
        }
    }

    /// percent-encoding された cat パラメータもデコードする (RFC 3986 §2.1)
    #[test]
    fn parse_url_decodes_percent_encoded_cat_parameter() {
        // `%2B%2F8` は標準 Base64 の `+/8` (パディング無し) の percent-encoding
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&cat=%2B%2F8")
            .expect("URL のパースに成功すること");
        assert_eq!(url.cat_tokens, vec![vec![0xfb, 0xff]]);
    }

    /// cat パラメータは出現順を保ち、同一トークンは 1 つに畳む
    #[test]
    fn parse_url_keeps_cat_tokens_in_order_and_deduplicates() {
        let first = Base64UrlUnpadded::encode_string(&[0x01]);
        let second = Base64UrlUnpadded::encode_string(&[0x02]);
        let url = parse_url(&format!(
            "moqt://example.com/app#msf:moq-example--video&cat={first}&cat={second}&cat={first}"
        ))
        .expect("URL のパースに成功すること");
        assert_eq!(url.cat_tokens, vec![vec![0x01], vec![0x02]]);
    }

    /// cat パラメータが無い msf fragment でもパースできる
    #[test]
    fn parse_url_accepts_msf_fragment_without_cat() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
            .expect("URL のパースに成功すること");
        assert!(
            url.cat_tokens.is_empty(),
            "cat 無しではトークンを保持しないこと"
        );
        let fragment = url.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.fragment_type, "msf");
    }

    /// msf 以外の fragment type は cat らしき値があっても解釈しない
    #[test]
    fn parse_url_ignores_cat_outside_msf_fragment() {
        let url =
            parse_url("moqt://example.com/app#type:cat=AQID").expect("URL のパースに成功すること");
        assert!(url.cat_tokens.is_empty());
    }

    /// 旧予約パラメータ `c4m` は認可トークンとして取り出さないこと
    ///
    /// draft-ietf-moq-msf-02 Appendix A.1.7 が `c4m` の `cat` への改名を記録した。予約でない
    /// パラメータを認可トークンの供給元にしない fail-closed の方針を取る。
    #[test]
    fn parse_url_does_not_extract_legacy_c4m_parameter() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&c4m=AQID")
            .expect("URL のパースに成功すること");
        assert!(
            url.cat_tokens.is_empty(),
            "旧 c4m パラメータを認可トークンとして扱わないこと"
        );
    }

    /// msf fragment が MSF §11.1 の ABNF に一致しない場合はエラーになる
    #[test]
    fn parse_url_rejects_invalid_msf_fragment() {
        for value in [
            // track-identifier が無い
            "",
            // パラメータに `=` が無い
            "moq-example--video&cat",
            // `&` を含む値はパラメータ区切りとして解釈され、`=` の無いパラメータになる
            "moq-example--video&cat=AQ&ID",
        ] {
            let url = format!("moqt://example.com/app#msf:{value}");
            let err = parse_url(&url).expect_err("エラーになること").to_string();
            assert!(
                err.contains("invalid MSF fragment"),
                "URL {url} の検証に失敗した: {err}"
            );
        }
    }

    /// cat の値が Base64 でない、または空の場合はエラーになる
    #[test]
    fn parse_url_rejects_invalid_cat_token() {
        for text in ["!!!", ""] {
            let url = format!("moqt://example.com/app#msf:moq-example--video&cat={text}");
            let err = parse_url(&url).expect_err("エラーになること").to_string();
            assert!(
                err.contains("invalid cat parameter"),
                "URL {url} の検証に失敗した: {err}"
            );
        }
    }

    /// URL の解析エラーは query / fragment の実値を含まない
    ///
    /// query と fragment は認可トークン (connection URI のパラメータは
    /// draft-ietf-moq-msf-02 §11.5.2、fragment の `cat` は §11.1.1) を含み得て、解析エラーは
    /// ログや CLI の標準エラーに出るため、実値をエラーメッセージに埋め込まない。
    #[test]
    fn parse_url_errors_do_not_leak_query_or_fragment_values() {
        for (url, secrets) in [
            (
                "moqt://exa mple.com/app?token=SECRETVALUE",
                &["SECRETVALUE"][..],
            ),
            (
                "moqt://example.com/app?token=SECRETVALUE#badvalue",
                &["SECRETVALUE", "badvalue"][..],
            ),
            (
                "moqt://example.com/app?token=SECRETVALUE#",
                &["SECRETVALUE"][..],
            ),
            (
                "moqt://example.com/app?token=SECRETVALUE#Type:value",
                &["SECRETVALUE"][..],
            ),
            (
                "moqt://example.com/app?token=SECRETVALUE#a:b#c:d",
                &["SECRETVALUE"][..],
            ),
            (
                "moqt://example.com/app?token=SECRETVALUE#msf:",
                &["SECRETVALUE"][..],
            ),
            (
                "moqt://example.com/app?token=SECRETVALUE#msf:ns--catalog&cat",
                &["SECRETVALUE"][..],
            ),
            (
                "moqt://example.com/app#msf:ns--catalog&cat=SECRETVALUE!",
                &["SECRETVALUE"][..],
            ),
        ] {
            let err = parse_url(url).expect_err("エラーになること").to_string();
            for secret in secrets {
                assert!(!err.contains(secret), "{url}: 実値を含まないこと: {err}");
            }
        }
    }

    /// Debug 出力に実値が文字列としても十進のバイト列としても含まれないことを確認する
    ///
    /// 失敗時に Debug 出力をそのまま出すと、漏えいした実値を CI のログへ書いてしまうため、
    /// どの値が漏れたかだけを示す。空または 1 バイトの `secret` は無関係な長さ表示などと
    /// 衝突するため検査しない。呼び出し側は 2 バイト以上の値を渡すこと。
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

    /// ServerUrl の Debug は authority の userinfo を表示しない
    ///
    /// `parse_url` は userinfo を含む authority を拒否しないため、`Debug` から漏れないように
    /// `@` より前を実値で表示せず、バイト長だけを表示する (RFC 3986 §3.2.1)。
    #[test]
    fn server_url_debug_hides_userinfo() {
        let url = parse_url("moqt://alice:s3cr3t@relay.example.com:443/live")
            .expect("URL のパースに成功すること");
        let debug = format!("{url:?}");

        // 実値は文字列でも十進のバイト列でも現れない。ユーザ名とパスワードも
        // 個別に検査し、片方だけが漏れる退行も検出する
        assert_hidden(&debug, "userinfo", b"alice:s3cr3t");
        assert_hidden(&debug, "userinfo のユーザ名", b"alice");
        assert_hidden(&debug, "userinfo のパスワード", b"s3cr3t");
        // host と port は機密値でないため表示する
        assert!(
            debug.contains("authority: \"relay.example.com:443\""),
            "userinfo より後ろの host と port は表示すること"
        );
        assert!(
            debug.contains("userinfo_bytes: 12"),
            "userinfo のバイト長を表示すること"
        );

        // バイト長は文字数ではなくバイト数であること
        let url = parse_url("moqt://利用者:秘密@relay.example.com:443/live")
            .expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        assert_hidden(&debug, "userinfo のユーザ名", "利用者".as_bytes());
        assert_hidden(&debug, "userinfo のパスワード", "秘密".as_bytes());
        // "利用者:秘密" は 9 + 1 + 6 = 16 バイト (文字数は 6)
        assert!(
            debug.contains("userinfo_bytes: 16"),
            "userinfo のバイト長を表示すること"
        );
        assert!(
            debug.contains("path: \"/live\""),
            "path は従来どおり表示すること"
        );
    }

    /// userinfo を含まない authority の表示は変わらないこと
    #[test]
    fn server_url_debug_keeps_authority_without_userinfo() {
        let url =
            parse_url("moqt://relay.example.com:443/live").expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        assert!(
            debug.contains("authority: \"relay.example.com:443\""),
            "userinfo が無ければ authority をそのまま表示すること"
        );
        assert!(
            !debug.contains("userinfo_bytes"),
            "userinfo が無い場合はフィールドを表示しないこと"
        );
    }

    /// authority に複数の `@` がある場合は最後の `@` より前を隠すこと
    ///
    /// userinfo の区切りは最後の `@` とする。最初の `@` で区切るとパスワードの後半が
    /// 表示されてしまう。
    #[test]
    fn server_url_debug_hides_userinfo_before_the_last_at_sign() {
        let url = parse_url("moqt://alice:p@ss@relay.example.com:443/live")
            .expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        assert_hidden(&debug, "userinfo", b"alice:p@ss");
        assert_hidden(&debug, "パスワードの一部", b"p@ss");
        assert!(
            debug.contains("authority: \"relay.example.com:443\""),
            "最後の `@` より後ろの host と port は表示すること"
        );
        assert!(
            debug.contains("userinfo_bytes: 10"),
            "userinfo 全体のバイト長を表示すること"
        );
    }

    /// `@` が先頭・末尾にある場合も実値を表示しないこと
    #[test]
    fn server_url_debug_hides_userinfo_at_edges() {
        // `@` が先頭: userinfo は空、host はそのまま
        let url =
            parse_url("moqt://@relay.example.com:443/live").expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        assert!(
            debug.contains("authority: \"relay.example.com:443\""),
            "先頭の `@` より後ろを host として表示すること"
        );
        assert!(
            debug.contains("userinfo_bytes: 0"),
            "空の userinfo のバイト長 (0) を表示すること"
        );
        // `@` が末尾: authority は userinfo だけになる
        let url = parse_url("moqt://relay.example.com@/live").expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        assert_hidden(&debug, "userinfo", b"relay.example.com");
        assert!(
            debug.contains("authority: \"\""),
            "`@` より後ろが空なら authority も空にすること"
        );
        assert!(
            debug.contains("userinfo_bytes: 17"),
            "userinfo のバイト長を表示すること"
        );
    }

    /// ServerUrl の Debug は query / fragment / cat トークンの実値を表示しない
    ///
    /// ログ出力で `{:?}` を使っても認可トークンが漏れないよう、伏せたフィールドはバイト長を
    /// 表示する。userinfo を含まない authority と query より前の path は非機密のため
    /// 従来どおり表示する。
    #[test]
    fn server_url_debug_hides_token_values() {
        let token = [222u8, 173, 190, 239];
        let text = Base64::encode_string(&token);
        let fragment_value = format!("moq-example--video&cat={text}");
        // query は `?` 以降 (`token=SECRETQUERY` の 17 バイト)
        let url = parse_url(&format!(
            "moqt://example.com/app?token=SECRETQUERY#msf:{fragment_value}"
        ))
        .expect("URL のパースに成功すること");
        let debug = format!("{url:?}");

        // 実値は文字列でも十進のバイト列でも現れない。query と fragment は「その中の
        // 秘匿対象の値」と「全体の文字列」を別々に検査する
        assert_hidden(&debug, "query の値", b"SECRETQUERY");
        assert_hidden(&debug, "query 全体", b"token=SECRETQUERY");
        assert_hidden(&debug, "fragment", fragment_value.as_bytes());
        assert_hidden(&debug, "cat トークンの Base64 表現", text.as_bytes());
        assert_hidden(&debug, "cat トークン", &token);

        // 伏せたフィールドはバイト長を表示する
        assert!(
            debug.contains("query: Some(17)"),
            "query のバイト長を表示すること: {debug}"
        );
        assert!(
            debug.contains("fragment: Some("),
            "fragment を表示すること: {debug}"
        );
        assert!(debug.contains("msf: Some("), "msf を表示すること: {debug}");
        assert!(
            debug.contains("value_bytes: 31"),
            "fragment の value のバイト長を表示すること: {debug}"
        );
        assert!(
            debug.contains("cat_token_count: 1"),
            "cat の件数を表示すること: {debug}"
        );
        assert!(
            debug.contains("cat_token_bytes: [4]"),
            "cat の各バイト長を表示すること: {debug}"
        );
        // 非機密のフィールドは従来どおり表示する
        assert!(
            debug.contains("authority: \"example.com\""),
            "authority は表示すること: {debug}"
        );
        assert!(
            debug.contains("path: \"/app\""),
            "path は query より前だけを表示すること: {debug}"
        );
        // msf fragment の namespace と track name は非機密のため、十進のバイト列として表示する
        assert!(
            debug.contains("track_name: [118, 105, 100, 101, 111]"),
            "track name は非機密として表示すること: {debug}"
        );
    }

    /// query と fragment が無い URL の Debug は None と空の件数を表示する
    #[test]
    fn server_url_debug_reports_absent_query_and_fragment() {
        let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        assert!(
            debug.contains("query: None"),
            "query は None になること: {debug}"
        );
        assert!(
            debug.contains("fragment: None"),
            "fragment は None になること: {debug}"
        );
        assert!(
            debug.contains("msf: None"),
            "msf は None になること: {debug}"
        );
        assert!(
            debug.contains("cat_token_count: 0"),
            "cat の件数は 0 になること: {debug}"
        );
        assert!(
            debug.contains("cat_token_bytes: []"),
            "cat の各バイト長は空になること: {debug}"
        );
        assert!(
            debug.contains("path: \"/app\""),
            "path は表示すること: {debug}"
        );
    }

    /// query に複数の `?` がある URL は最初の `?` 以降をまとめて隠す
    #[test]
    fn server_url_debug_hides_query_after_the_first_question_mark() {
        let url = parse_url("moqt://example.com/app?token=SECRET1?token=SECRET2")
            .expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        // 漏えい検出を長さのアサートより先に行い、失敗時に secret を印字しない
        assert_hidden(&debug, "query", b"SECRET1");
        assert_hidden(&debug, "query", b"SECRET2");
        // `token=SECRET1?token=SECRET2` の 27 バイト
        assert!(
            debug.contains("query: Some(27)"),
            "query 全体のバイト長を表示すること: {debug}"
        );
        assert!(
            debug.contains("path: \"/app\""),
            "path は最初の `?` より前だけを表示すること: {debug}"
        );
    }

    /// cat が複数ある場合も件数と各トークンのバイト長を表示する
    #[test]
    fn server_url_debug_reports_each_cat_token_length() {
        let url = parse_url("moqt://example.com/app#msf:moq-example--video&cat=AQID&cat=BAUG")
            .expect("URL のパースに成功すること");
        assert_eq!(url.cat_tokens.len(), 2, "トークンは 2 個になること");
        let debug = format!("{url:?}");
        assert_hidden(&debug, "1 個目の cat トークンの Base64 表現", b"AQID");
        assert_hidden(&debug, "2 個目の cat トークンの Base64 表現", b"BAUG");
        assert_hidden(&debug, "1 個目の cat トークン", &[1u8, 2, 3]);
        assert_hidden(&debug, "2 個目の cat トークン", &[4u8, 5, 6]);
        assert!(
            debug.contains("cat_token_count: 2"),
            "cat の件数を表示すること: {debug}"
        );
        assert!(
            debug.contains("cat_token_bytes: [3, 3]"),
            "cat の各トークンのバイト長を表示すること: {debug}"
        );
    }

    /// msf 以外の fragment は type を表示し、value の実値を表示しない
    #[test]
    fn server_url_debug_hides_non_msf_fragment_value() {
        let url = parse_url("moqt://example.com/app#other:SECRETVALUE")
            .expect("URL のパースに成功すること");
        let debug = format!("{url:?}");
        assert_hidden(&debug, "fragment の value", b"SECRETVALUE");
        assert!(
            debug.contains("fragment_type: \"other\""),
            "fragment type は表示すること: {debug}"
        );
        assert!(
            debug.contains("msf: None"),
            "msf は None になること: {debug}"
        );
    }

    /// MoqtFragment の Debug は value の実値を表示しない
    #[test]
    fn moqt_fragment_debug_hides_value() {
        let fragment = MoqtFragment {
            fragment_type: "msf".to_string(),
            value: "SECRETFRAGMENT".to_string(),
        };
        let debug = format!("{fragment:?}");
        // 漏えい検出を長さのアサートより先に行い、失敗時に secret を印字しない
        assert_hidden(&debug, "fragment の value", b"SECRETFRAGMENT");
        assert!(
            debug.contains("fragment_type: \"msf\""),
            "fragment type は表示すること: {debug}"
        );
        assert!(
            debug.contains("value_bytes: 14"),
            "value のバイト長を表示すること: {debug}"
        );
    }

    /// fragment と cat の解析エラーは入力を含まない
    ///
    /// これらは公開 API のエラーとして伝播するため、実値を含めないことを直接固定する。
    #[test]
    fn fragment_parser_errors_do_not_include_input() {
        let err = parse_moqt_fragment("badvalue")
            .expect_err("`:` の無い fragment はエラーになること")
            .to_string();
        assert!(!err.contains("badvalue"), "fragment を含めないこと: {err}");

        let err = parse_moqt_fragment("bad#value:x")
            .expect_err("`#` を含む fragment はエラーになること")
            .to_string();
        assert!(!err.contains("bad#value"), "fragment を含めないこと: {err}");

        let err = parse_msf_value("ns--catalog&catSECRET")
            .expect_err("`=` の無いパラメータはエラーになること")
            .to_string();
        assert!(!err.contains("catSECRET"), "要素を含めないこと: {err}");

        let err = decode_cat_token("SECRET!")
            .expect_err("Base64 でない値はエラーになること")
            .to_string();
        assert!(!err.contains("SECRET"), "トークンを含めないこと: {err}");
    }

    /// IPv4 の authority からポートを除いた host を取り出せる
    #[test]
    fn host_from_authority_extracts_ipv4_host() {
        assert_eq!(host_from_authority("127.0.0.1:4443"), "127.0.0.1");
    }

    /// IPv6 リテラルの authority からブラケットを除いた host を取り出せる
    #[test]
    fn host_from_authority_extracts_ipv6_host() {
        assert_eq!(host_from_authority("[::1]:4443"), "::1");
    }

    /// ポートが無い IPv6 リテラルでも host を取り出せる
    #[test]
    fn host_from_authority_extracts_ipv6_host_without_port() {
        assert_eq!(host_from_authority("[2001:db8::1]"), "2001:db8::1");
    }

    /// ポートが無いホスト名は authority 全体を host として返す
    #[test]
    fn host_from_authority_keeps_host_without_port() {
        assert_eq!(host_from_authority("example.com"), "example.com");
    }

    /// ポート省略の authority は既定ポート 443 を使う (draft-ietf-moq-transport-23 §6.1.2)
    #[test]
    fn authority_parts_defaults_to_443_for_ipv4() {
        // `moqt://127.0.0.1/app` の authority
        let parts = authority_parts("127.0.0.1").expect("authority の解釈に成功すること");
        assert_eq!(parts.host, "127.0.0.1");
        assert_eq!(parts.port, 443);
        assert_eq!(parts.socket_addr_string(), "127.0.0.1:443");
    }

    /// ポート省略の IPv6 リテラルは既定ポート 443 を使い、接続先文字列はブラケットで囲む
    #[test]
    fn authority_parts_defaults_to_443_for_ipv6() {
        // `moqt://[2001:db8::1]/app` の authority
        let parts = authority_parts("[2001:db8::1]").expect("authority の解釈に成功すること");
        assert_eq!(parts.host, "2001:db8::1");
        assert_eq!(parts.port, 443);
        assert_eq!(parts.socket_addr_string(), "[2001:db8::1]:443");
    }

    /// ポート付きの IPv6 リテラルは指定したポートを使う
    #[test]
    fn authority_parts_keeps_explicit_port_for_ipv6() {
        let parts = authority_parts("[::1]:4443").expect("authority の解釈に成功すること");
        assert_eq!(parts.host, "::1");
        assert_eq!(parts.port, 4443);
        assert_eq!(parts.socket_addr_string(), "[::1]:4443");
    }

    /// ポート付きの authority は指定したポートを使う
    #[test]
    fn authority_parts_keeps_explicit_port() {
        let parts = authority_parts("127.0.0.1:4443").expect("authority の解釈に成功すること");
        assert_eq!(parts.host, "127.0.0.1");
        assert_eq!(parts.port, 4443);
        assert_eq!(parts.socket_addr_string(), "127.0.0.1:4443");
    }

    /// ポート省略のホスト名は既定ポート 443 を使う
    #[test]
    fn authority_parts_defaults_to_443_for_hostname() {
        let parts = authority_parts("relay.example.com").expect("authority の解釈に成功すること");
        assert_eq!(parts.host, "relay.example.com");
        assert_eq!(parts.port, 443);
        assert_eq!(parts.socket_addr_string(), "relay.example.com:443");
    }

    /// 数字でないポートはエラーになる
    #[test]
    fn authority_parts_rejects_non_numeric_port() {
        assert!(authority_parts("127.0.0.1:abc").is_err());
        assert!(authority_parts("[::1]:abc").is_err());
    }

    /// 範囲外のポートはエラーになる
    #[test]
    fn authority_parts_rejects_out_of_range_port() {
        assert!(authority_parts("127.0.0.1:65536").is_err());
    }

    /// ポートの区切りだけがある authority はエラーになる
    #[test]
    fn authority_parts_rejects_empty_port() {
        assert!(authority_parts("127.0.0.1:").is_err());
        assert!(authority_parts("[::1]:").is_err());
    }

    /// 閉じ括弧の後ろにポート以外が続く authority はエラーになる
    #[test]
    fn authority_parts_rejects_text_after_ipv6_literal() {
        assert!(authority_parts("[::1]x").is_err());
    }

    /// `[` `]` の中身が IPv6 アドレスでない authority はエラーになる
    ///
    /// RFC 3986 §3.2.2 の IP-literal は IPv6address または IPvFuture に限られる。
    /// `[example.com]` を reg-name として受理すると、無関係な外部ホストへの接続になる。
    /// IPvFuture は受け付けない (既知の version flag を持たないアドレス機構は非対応)。
    /// エラーメッセージに理由が含まれることも固定する。
    #[test]
    fn authority_parts_rejects_non_ipv6_ip_literal() {
        for authority in [
            "[example.com]",
            "[example.com]:4443",
            "[v1.fe80::]",
            "[::1x]",
        ] {
            let err = authority_parts(authority).expect_err("エラーになること");
            assert!(
                matches!(err, MoqtUriError::InvalidAuthority(_)),
                "authority の解釈失敗として返ること: {err}"
            );
            assert!(
                err.to_string().contains("must be an IPv6 address"),
                "理由が含まれること: {err}"
            );
        }
    }

    /// ポート 0 の authority はエラーになる
    ///
    /// RFC 3986 §3.2.3 の `port = *DIGIT` は 0 も許すが、接続先として使えない。
    #[test]
    fn authority_parts_rejects_port_zero() {
        for authority in ["127.0.0.1:0", "[::1]:0", "relay.example.com:0"] {
            let err = authority_parts(authority).expect_err("エラーになること");
            assert!(
                err.to_string().contains("port 0 cannot be used"),
                "理由が含まれること: {err}"
            );
        }
    }

    /// userinfo を含む authority は名前解決に回さずエラーになる
    ///
    /// draft-ietf-moq-transport-23 §6.1 は userinfo に言及せず、RFC 3986 §3.2.1 は
    /// reference 中の userinfo を reject する選択を許す。
    #[test]
    fn authority_parts_rejects_userinfo() {
        for (authority, user, password) in [
            ("alice:s3cr3t@127.0.0.1:4433", "alice", "s3cr3t"),
            ("alice:s3cr3t@relay.example.com", "alice", "s3cr3t"),
            ("alice:s3cr3t@[::1]:4433", "alice", "s3cr3t"),
        ] {
            let err = authority_parts(authority).expect_err("エラーになること");
            assert!(
                matches!(err, MoqtUriError::InvalidAuthority(_)),
                "authority の解釈失敗として返ること: {err}"
            );
            let message = err.to_string();
            assert!(
                message.contains("userinfo is not supported"),
                "理由が含まれること: {message}"
            );
            assert!(
                !message.contains(authority)
                    && !message.contains(user)
                    && !message.contains(password),
                "userinfo (ユーザー名・パスワード) を含めないこと: {message}"
            );
        }
    }

    /// zone id 付き IPv6 リテラルは非対応として拒否する
    ///
    /// RFC 3986 §3.2.2 は "This syntax does not support IPv6 scoped addressing zone
    /// identifiers." と定め、`SocketAddr` も zone id を解釈できない。
    #[test]
    fn authority_parts_rejects_ipv6_zone_id() {
        for authority in ["[fe80::1%25en0]:4433", "[fe80::1%en0]"] {
            let err = authority_parts(authority).expect_err("エラーになること");
            assert!(
                err.to_string().contains("must be an IPv6 address"),
                "理由が含まれること: {err}"
            );
        }
    }

    /// 正当な authority は従来どおり受理される
    ///
    /// 拒否の追加で接続可能な入力が減っていないことを固定する。
    #[test]
    fn authority_parts_accepts_valid_authorities() {
        for (authority, host, port) in [
            ("127.0.0.1", "127.0.0.1", 443),
            ("127.0.0.1:4443", "127.0.0.1", 4443),
            ("[::1]", "::1", 443),
            ("[2001:db8::1]:4443", "2001:db8::1", 4443),
            ("relay.example.com", "relay.example.com", 443),
            ("relay.example.com:443", "relay.example.com", 443),
        ] {
            let parts = authority_parts(authority).expect("authority の解釈に成功すること");
            assert_eq!(parts.host, host, "ホスト: {authority}");
            assert_eq!(parts.port, port, "ポート: {authority}");
        }
    }

    /// 閉じ括弧が無い IPv6 リテラルはエラーになる
    #[test]
    fn authority_parts_rejects_missing_ipv6_bracket() {
        assert!(authority_parts("[::1").is_err());
    }

    /// ブラケット無しの IPv6 リテラルはエラーになる
    ///
    /// 最終の `:` で host と port に分けると host `2001:db8:` / port `1` になり、
    /// 不正な接続先を組み立ててしまう。RFC 3986 どおりブラケットを要求する。
    #[test]
    fn authority_parts_rejects_bare_ipv6_literal() {
        assert!(authority_parts("::1").is_err());
        assert!(authority_parts("2001:db8::1").is_err());
    }

    /// host が空の authority はエラーになる (draft-ietf-moq-transport-23 §6.1 は MUST NOT)
    #[test]
    fn authority_parts_rejects_empty_host() {
        assert!(authority_parts("").is_err());
        assert!(authority_parts(":4443").is_err());
        assert!(authority_parts("[]").is_err());
    }

    /// URL から取り出した authority でもポートが補完される
    #[test]
    fn authority_parts_supplements_port_from_parsed_url() {
        let url = parse_url("moqt://127.0.0.1/app").expect("URL のパースに成功すること");
        let parts = authority_parts(&url.authority).expect("authority の解釈に成功すること");
        assert_eq!(parts.host, "127.0.0.1");
        assert_eq!(parts.port, 443);
        assert_eq!(parts.socket_addr_string(), "127.0.0.1:443");

        let url = parse_url("moqt://[2001:db8::1]/app").expect("URL のパースに成功すること");
        let parts = authority_parts(&url.authority).expect("authority の解釈に成功すること");
        assert_eq!(parts.host, "2001:db8::1");
        assert_eq!(parts.port, 443);
        assert_eq!(parts.socket_addr_string(), "[2001:db8::1]:443");
    }

    /// origin の比較は host の大文字小文字とポート省略を正規化すること
    #[test]
    fn same_origin_normalizes_host_case_and_default_port() {
        let a = parse_url("moqt://relay.example/live").expect("URL をパースできること");
        let b = parse_url("moqt://RELAY.example:443/other").expect("URL をパースできること");
        assert!(same_origin(&a, &b), "同じ origin と判定すること");

        let other_port =
            parse_url("moqt://relay.example:4443/live").expect("URL をパースできること");
        assert!(!same_origin(&a, &other_port), "ポートが違えば別 origin");

        let other_host = parse_url("moqt://other.example/live").expect("URL をパースできること");
        assert!(!same_origin(&a, &other_host), "host が違えば別 origin");
    }
}
