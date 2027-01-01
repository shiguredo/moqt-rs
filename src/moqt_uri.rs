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
    ///
    /// `?` の後ろが空の query もここで拒否する。draft-ietf-moq-msf-02 §11.1 (URL construction
    /// and interpretation) は "If the query is absent, the ? separator MUST be omitted." と定める。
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
/// PATH option と同じ `crate::setup_uri::validate_path` を使う。これに加えて、
/// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の "If the query is
/// absent, the ? separator MUST be omitted." に従い、`?` の直後が空の query を拒否する
/// (SETUP の PATH option は RFC 3986 の規則だけを使うため `validate_path` 自体は変えない)。
/// fragment は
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
/// - query が空 (`?` の後ろが空): `invalid URL` (draft-ietf-moq-msf-02 §11.1 の MUST)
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
    // draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation):
    // "If the query is absent, the ? separator MUST be omitted." RFC 3986 §3.4 の `query` は
    // 空文字列も許すが、`--url` / `connectionURI` / GOAWAY の New Session URI は MSF URI として
    // 解釈されるため、`?` の直後が空の query を拒否する。最初の `?` より後ろが query であり、
    // query 自体が `?` を含む場合 (例: `?x=a?b`) は空でないため受理する。
    if let Some((_, query)) = path.split_once('?')
        && query.is_empty()
    {
        return Err(MoqtUriError::InvalidPath);
    }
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
        let token = crate::msf::uri::decode_cat_token(text).ok_or(MoqtUriError::InvalidCatToken)?;
        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression):
        // alias 解決後の (Token Type, Token Value) の重複は送れないため、同一トークンは畳む
        if seen.insert(token.clone()) {
            tokens.push(token);
        }
    }
    Ok(tokens)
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
mod tests;
