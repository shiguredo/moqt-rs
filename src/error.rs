//! MOQT メッセージのエンコード/デコードで発生するエラー
//!
//! コントロールメッセージとデータストリーム ヘッダのエンコード/デコード層が返す共通エラー型。
use alloc::string::String;

/// MOQT メッセージのエンコード/デコードで発生するエラー
#[derive(Debug, PartialEq)]
pub enum MessageError {
    /// バッファが途中で終了した
    UnexpectedEof,
    /// 未知のメッセージ型 ID
    ///
    /// draft-ietf-moq-transport-23 §9 (Control Messages):
    /// "An endpoint that receives an unknown message type MUST close the session with
    /// UNEXPECTED_MESSAGE." (MUST)
    ///
    /// `ControlMessage::decode` は既にデコード済みの型を扱う Session の外側 (I/O 層) に
    /// 本エラーを伝える。`Session::recv_control` / `recv_request` は decode 済みの
    /// `ControlMessage` を受け取るため、本エラーの検出と UNEXPECTED_MESSAGE による
    /// session close は I/O 層の責務である。
    InvalidMessageType(u64),
    /// Key-Value-Pair の値長が 65535 バイトを超えた
    ///
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長の上限は 2^16-1
    /// バイトであり、超過は FIELD_LENGTH_EXCEEDED (0x401) でセッションを閉じる (MUST)。
    /// [`Self::session_termination_code`] は本 variant を FIELD_LENGTH_EXCEEDED に写す。
    PayloadTooLong,
    /// 制御メッセージの長さが上限を超えた
    ///
    /// 受信では、peer が宣言した Length が自側の `MAX_CONTROL_MESSAGE_SIZE` を超えたことを表す。
    /// draft-ietf-moq-transport-23 §9 (Control Messages): "If an endpoint receives a control
    /// message with a length larger than its MAX_CONTROL_MESSAGE_SIZE, it MUST close the session
    /// with FIELD_LENGTH_EXCEEDED." (MUST)
    ///
    /// 送信では、本文長が peer の `MAX_CONTROL_MESSAGE_SIZE` を超えたことを表す。同節の
    /// "An endpoint MUST NOT send a control message with a length larger than the peer's
    /// MAX_CONTROL_MESSAGE_SIZE" (MUST NOT) に従い、ワイヤへ書き出す前に拒否する。
    FieldLengthExceeded(&'static str),
    /// 制御メッセージの本文が Length と一致しない
    ///
    /// draft-ietf-moq-transport-23 §9 (Control Messages): "If the length does not match the
    /// length of the Message Body, the receiver MUST close the session with MALFORMED_MESSAGE."
    /// (MUST)
    MalformedMessage(&'static str),
    /// 制御メッセージのフィールド値が仕様の許容範囲外
    ///
    /// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の INVALID_FIELD (0x301)
    /// に対応する。制御メッセージとしては解析できたが、フィールドの値が定義に反する場合に返る。
    InvalidField(&'static str),
    /// Reason Phrase が 1024 バイトを超えた (draft-ietf-moq-transport-23 §8.5 (Reason Phrase Structure))
    ReasonPhraseTooLong,
    /// Parameter エンコードが不正 (型と値の不一致、長さ超過など)
    InvalidParameter,
    /// RFC 違反 (説明付き)
    ProtocolViolation(&'static str),
    /// Malformed Track の検出 (説明付き)
    ///
    /// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) が列挙する条件に該当する検出。
    /// 代表例は、draft-ietf-moq-transport-23 §10.7 (Immutable Properties) が malformed と定める
    /// 「Object の IMMUTABLE_PROPERTIES の内側に別の IMMUTABLE_PROPERTIES を含む」条件である
    /// (同節の malformed 条件は Object を主語にしており、Track scope の入れ子はこの variant
    /// ではなく `ProtocolViolation` で扱う)。
    /// 同節は該当する subscription / fetch の cancel (MUST) とアプリへのエラー通知 (SHOULD)
    /// を求めており、セッションは終了しない。§6.4.2.3 (Request Cancellation and Rejection) の
    /// cancel は送信方向の RESET_STREAM と受信方向の STOP_SENDING で表現される。
    ///
    /// セッションを終了する検証 (フレーミング違反、§12.1 の条件ではない順序違反など) は
    /// 従来どおり `ProtocolViolation` を使う。両者を分けることで、アプリは返ったエラーから
    /// 「セッションを閉じるべきか、購読だけ cancel すべきか」を判別できる。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    MalformedTrack(&'static str),
    /// Key-Value-Pair の Length/Value が定義された serialization と一致しない
    ///
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 受信側が Type を
    /// 理解する場合、MALFORMED_KEY_VALUE (0x6) でセッションを閉じなければならない (MUST)。
    /// 宣言長が残りバイトを超える場合は、未知 Type でも length による skip が成立しないため
    /// 同じ分類に揃える (§16.8 (Properties))。
    MalformedKeyValue(&'static str),
    /// データストリーム / データグラムのヘッダが不正
    ///
    /// draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams) の未知のストリーム型、
    /// §11.2.1 (Object Datagram) / §11.3.1 (Subgroup Header) の不正な Type Flags を表す。
    /// いずれも受信側は INVALID_STREAM_HEADER (0x200) でセッションを閉じる (MUST)。
    InvalidStreamHeader(&'static str),
    /// Object の直列化を復号できない
    ///
    /// draft-ietf-moq-transport-23 §11.4.1 (Fetch Header) の未知の Serialization Flags、
    /// §11.4.2.2 (Prior Object Fields) の存在しない prior Object 参照、Properties Length と
    /// 実データ長の不一致などを表す。受信側は MALFORMED_OBJECT (0x201) でセッションを
    /// 閉じる (MUST)。
    MalformedObject(&'static str),
    /// Object Status が定義値以外、または非 Normal の Object に Properties が付いている
    ///
    /// draft-ietf-moq-transport-23 §11.1.1 (Object Status) / §11.1.2 (Object Properties):
    /// 受信側は INVALID_OBJECT_STATUS (0x202) でセッションを閉じる (MUST / SHOULD)。
    InvalidObjectStatus(&'static str),
    /// peer の role では送信できないメッセージまたはフィールド
    ///
    /// draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN) の SETUP における
    /// DELETE / USE_ALIAS など、送信者の role に許されない値を表す。受信側は
    /// ROLE_VIOLATION (0x304) でセッションを閉じる (MUST)。
    RoleViolation(&'static str),
    /// Track Namespace が §8.7 の構造に適合しない
    ///
    /// draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): 長さ 0 の Track
    /// Namespace Field、または 32 を超える Track Namespace Field を受信した場合、受信側は
    /// INVALID_TRACK_NAMESPACE (0x302) でセッションを閉じる (MUST)。
    /// 4,096 バイトの長さ制限は [`Self::FieldLengthExceeded`] が表す (§12.2 の優先規則)。
    InvalidTrackNamespace(&'static str),
    /// デルタエンコーディングの復号結果が u64 の範囲を超えた
    ///
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の Type 差分、
    /// §9.19 (Control Message Parameters) の Parameter Type 差分、
    /// §11.3.1 (Subgroup Header) の Object ID、§11.4 (Fetch Streams) の Group / Object /
    /// Subgroup ID の差分が 2^64-1 を超えた場合に返る。受信側は
    /// DELTA_ENCODING_OVERFLOW (0x400) でセッションを閉じる (MUST)。
    DeltaEncodingOverflow(&'static str),
    /// AUTHORIZATION_TOKEN が不正 (説明付き)
    ///
    /// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression):
    /// 受信側は MALFORMED_AUTH_TOKEN でメッセージを reject しなければならない。
    MalformedAuthToken(&'static str),
    /// MSF カタログの JSON フォーマットが不正 (説明付き)
    InvalidCatalog(String),
    /// MSF カタログのバージョンが未対応
    InvalidCatalogVersion(String),
    /// MSF の Log / Metrics payload が不正 (説明付き)
    ///
    /// draft-jennings-moq-log-04 §5.3 (Log Record) と
    /// draft-jennings-moq-metrics-03 §5.3 (Catalog Track) / §5.4 (Groups and Objects) の
    /// MUST に反する値、または定義済みフィールドの途中で終わるバイナリ payload を表す。
    /// MSF の payload はアプリケーション層で解釈するため、このエラーでセッションは閉じない。
    InvalidMsfPayload(String),
    /// MSF Timeline の gzip 復号に失敗した (draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload) / §8.2 (Event Timeline data format))
    GzipDecode(String),
    /// MSF Timeline の gzip 圧縮に失敗した (draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload) / §8.2 (Event Timeline data format))
    GzipEncode(String),
    /// MSF_COMPRESSION property の値が未サポート
    ///
    /// draft-ietf-moq-msf-02 §12.1.1 (Compression Signaling) / §12.1.2 は、値 0
    /// (uncompressed) と 1 (GZIP) を全実装が MUST support すると定める。値 2 以上は
    /// 未サポートであり、subscriber は payload を処理してはならない。Track Property の
    /// 場合は track の unsubscribe を促し、Object Property の場合は当該 object だけを
    /// 処理しない。このエラー自体はセッション終了コードを持たない。
    ///
    /// catalog track の Track Property で未サポート値を受けた購読者は catalog を処理
    /// できないため、catalog の購読を継続できない。購読側のアプリケーションは catalog の
    /// 購読またはセッションを終了することがある (moq-sub は catalog の購読・移行を失敗
    /// させる)。
    UnsupportedCompression(u64),
}

impl core::fmt::Display for MessageError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UnexpectedEof => write!(f, "unexpected end of buffer"),
            Self::InvalidMessageType(t) => write!(f, "invalid message type: {t:#x}"),
            Self::PayloadTooLong => write!(f, "payload too long (max 65535 bytes)"),
            Self::FieldLengthExceeded(msg) => write!(f, "field length exceeded: {msg}"),
            Self::MalformedMessage(msg) => write!(f, "malformed message: {msg}"),
            Self::InvalidField(msg) => write!(f, "invalid field: {msg}"),
            Self::ReasonPhraseTooLong => write!(f, "reason phrase too long (max 1024 bytes)"),
            Self::InvalidParameter => write!(f, "invalid parameter encoding"),
            Self::ProtocolViolation(msg) => write!(f, "protocol violation: {msg}"),
            Self::MalformedTrack(msg) => write!(f, "malformed track: {msg}"),
            Self::MalformedKeyValue(msg) => {
                write!(f, "malformed key-value: {msg}")
            }
            Self::InvalidStreamHeader(msg) => write!(f, "invalid stream header: {msg}"),
            Self::MalformedObject(msg) => write!(f, "malformed object: {msg}"),
            Self::InvalidObjectStatus(msg) => write!(f, "invalid object status: {msg}"),
            Self::RoleViolation(msg) => write!(f, "role violation: {msg}"),
            Self::InvalidTrackNamespace(msg) => write!(f, "invalid track namespace: {msg}"),
            Self::DeltaEncodingOverflow(msg) => write!(f, "delta encoding overflow: {msg}"),
            Self::MalformedAuthToken(msg) => write!(f, "malformed auth token: {msg}"),
            Self::InvalidCatalog(msg) => write!(f, "invalid MSF catalog: {msg}"),
            Self::InvalidCatalogVersion(v) => write!(f, "unsupported MSF catalog version: {v}"),
            Self::InvalidMsfPayload(msg) => write!(f, "invalid MSF payload: {msg}"),
            Self::GzipDecode(msg) => write!(f, "MSF timeline gzip decode failed: {msg}"),
            Self::GzipEncode(msg) => write!(f, "MSF timeline gzip encode failed: {msg}"),
            Self::UnsupportedCompression(value) => {
                write!(f, "unsupported MSF compression value: {value}")
            }
        }
    }
}

impl core::error::Error for MessageError {}

impl MessageError {
    /// 人間可読の説明文を取り出す
    ///
    /// テキスト付きの variant はその文字列を、それ以外は `Display` の表現を返す。
    /// `SessionError` の `reason` は動的な文字列も保持できるが、本関数は静的な文言だけを
    /// 返す (動的生成された説明は汎用の文言に置き換わる)。
    pub fn reason(&self) -> &'static str {
        match self {
            Self::ProtocolViolation(msg)
            | Self::MalformedTrack(msg)
            | Self::MalformedKeyValue(msg)
            | Self::MalformedAuthToken(msg)
            | Self::FieldLengthExceeded(msg)
            | Self::MalformedMessage(msg)
            | Self::InvalidField(msg)
            | Self::InvalidStreamHeader(msg)
            | Self::MalformedObject(msg)
            | Self::InvalidObjectStatus(msg)
            | Self::RoleViolation(msg)
            | Self::InvalidTrackNamespace(msg)
            | Self::DeltaEncodingOverflow(msg) => msg,
            Self::UnexpectedEof => "unexpected end of buffer",
            Self::InvalidMessageType(_) => "invalid message type",
            Self::PayloadTooLong => "payload too long",
            Self::ReasonPhraseTooLong => "reason phrase too long",
            Self::InvalidParameter => "invalid parameter encoding",
            Self::InvalidCatalog(_) => "invalid MSF catalog",
            Self::InvalidCatalogVersion(_) => "unsupported MSF catalog version",
            Self::InvalidMsfPayload(_) => "invalid MSF payload",
            Self::GzipDecode(_) => "MSF timeline gzip decode failed",
            Self::GzipEncode(_) => "MSF timeline gzip encode failed",
            Self::UnsupportedCompression(_) => "unsupported MSF compression value",
        }
    }

    /// データプレーンの decode エラーでセッションを閉じる場合の終了コードを返す
    ///
    /// [`Self::session_termination_code`] と同じ分類を使うが、`UnexpectedEof` だけは
    /// 制御メッセージの解析失敗ではなくデータストリーム / データグラムの Object が
    /// シリアライズ途中で終わったことを表すため MALFORMED_OBJECT (0x201) に写す
    /// (draft-ietf-moq-transport-23 §11.3 (Subgroup Streams) / §12.2
    /// (Session Termination Codes))。`MalformedTrack` は draft §12.1 (Malformed Tracks) の
    /// 購読 cancel でありセッションを閉じないため `None` を返す。
    pub fn data_plane_session_termination_code(&self) -> Option<u64> {
        match self {
            Self::UnexpectedEof => Some(SESSION_MALFORMED_OBJECT),
            other => other.session_termination_code(),
        }
    }

    /// このエラーでセッションを閉じる場合の終了コードを返す
    ///
    /// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の分類に従い、
    /// 原因を失わない最も具体的なコードを返す。セッション終了を伴わない variant
    /// (draft §12.1 (Malformed Tracks) の `MalformedTrack` と、MSF カタログ / Timeline の
    /// アプリケーションエラー) は `None` を返す。`None` のときにセッションを閉じるかは
    /// 呼び出し側の判断であり、閉じる場合は `PROTOCOL_VIOLATION` などの汎用コードを使う。
    ///
    /// 長さ超過とデルタ溢出は他の分類より優先する (§12.2 の "When more than one code
    /// applies, an endpoint uses DELTA_ENCODING_OVERFLOW or FIELD_LENGTH_EXCEEDED in
    /// preference to the other codes.")。本関数は variant ごとに 1 つのコードしか持たないが、
    /// 各 codec は長さ超過とデルタ溢出を他の検証より先に判定することでこの規則を満たす。
    pub fn session_termination_code(&self) -> Option<u64> {
        match self {
            Self::MalformedKeyValue(_) => Some(SESSION_MALFORMED_KEY_VALUE),
            Self::MalformedAuthToken(_) => Some(SESSION_MALFORMED_AUTH_TOKEN),
            Self::InvalidStreamHeader(_) => Some(SESSION_INVALID_STREAM_HEADER),
            Self::MalformedObject(_) => Some(SESSION_MALFORMED_OBJECT),
            Self::InvalidObjectStatus(_) => Some(SESSION_INVALID_OBJECT_STATUS),
            Self::DeltaEncodingOverflow(_) => Some(SESSION_DELTA_ENCODING_OVERFLOW),
            Self::FieldLengthExceeded(_) | Self::PayloadTooLong | Self::ReasonPhraseTooLong => {
                Some(SESSION_FIELD_LENGTH_EXCEEDED)
            }
            // 制御メッセージの本文を最後まで解析できない場合は MALFORMED_MESSAGE (§9)。
            // 本文長の不一致は `MalformedMessage` が、本文の途中終端は `UnexpectedEof` が表す。
            Self::MalformedMessage(_) | Self::UnexpectedEof => Some(SESSION_MALFORMED_MESSAGE),
            Self::InvalidField(_) => Some(SESSION_INVALID_FIELD),
            Self::RoleViolation(_) => Some(SESSION_ROLE_VIOLATION),
            Self::InvalidTrackNamespace(_) => Some(SESSION_INVALID_TRACK_NAMESPACE),
            // 未知のメッセージ型は UNEXPECTED_MESSAGE で閉じる (§9 の MUST)。
            Self::InvalidMessageType(_) => Some(SESSION_UNEXPECTED_MESSAGE),
            Self::InvalidParameter => Some(SESSION_INVALID_PARAMETER),
            Self::ProtocolViolation(_) => Some(SESSION_PROTOCOL_VIOLATION),
            // draft §12.1 の Malformed Track は購読の cancel であり、セッションは閉じない。
            Self::MalformedTrack(_)
            | Self::InvalidCatalog(_)
            | Self::InvalidCatalogVersion(_)
            | Self::InvalidMsfPayload(_)
            | Self::GzipDecode(_)
            | Self::GzipEncode(_)
            | Self::UnsupportedCompression(_) => None,
        }
    }

    /// data stream の復号エラーでセッションを閉じる場合の終了コードを返す
    ///
    /// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) / §11.1.2 (Object Properties)
    /// は、不正な Subgroup Header / Object ID delta overflow / 非 Normal status への
    /// Properties 付与にセッション終了を MUST とする。一方、[`Self::UnexpectedEof`] は
    /// `try_decode_*` がデータ不足として `Ok(None)` に吸収するため通常は届かず、届いても
    /// mid-object FIN として別に扱うためセッション終了の対象外とする。
    /// [`Self::MalformedTrack`] は draft §12.1 (Malformed Tracks) が該当 Track の
    /// subscription / FETCH の cancel を MUST とするものであり、セッション終了の対象外とする。
    pub fn data_stream_termination_code(&self) -> Option<u64> {
        match self {
            Self::UnexpectedEof | Self::MalformedTrack(_) => None,
            // セッション終了を伴わない variant は PROTOCOL_VIOLATION にフォールバックする
            other => Some(
                other
                    .session_termination_code()
                    .unwrap_or(SESSION_PROTOCOL_VIOLATION),
            ),
        }
    }
}

/// PUBLISH_DONE の status code から決める購読の種類
///
/// draft-ietf-moq-transport-23 §12.4 (Publish Done Codes)。`TRACK_ENDED` (0x2) は publisher 側
/// track の正常終端、`GOING_AWAY` (0x4) は session 移行に伴う終端を示し、それ以外 (未知 code を
/// 含む) はエラーの終端である。未知 code は §13 (Grease) の MUST により
/// `INTERNAL_ERROR` 相当に正規化され、分類もエラーになる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishDoneKind {
    /// publisher 側 track の正常終端 (`TRACK_ENDED` = 0x2)
    TrackEnded,
    /// session 移行に伴う終端 (`GOING_AWAY` = 0x4)
    GoingAway,
    /// エラーによる終端 (未知 code を含む)
    Error,
}

/// PUBLISH_DONE の status code を [`PublishDoneKind`] に分類する
///
/// 呼び出し側がログ表示のために [`normalize_publish_done_code`] を通しても分類結果は
/// 変わらない (未知 code はどのみちエラーになる)。
pub fn publish_done_kind(status_code: u64) -> PublishDoneKind {
    match status_code {
        PUBLISH_DONE_TRACK_ENDED => PublishDoneKind::TrackEnded,
        PUBLISH_DONE_GOING_AWAY => PublishDoneKind::GoingAway,
        _ => PublishDoneKind::Error,
    }
}

// ─── ローカル専用エラーコード (wire には出ない) ──────────────────

/// フィルタ不一致による自端の送信拒否 (draft-ietf-moq-transport-23 §3.3.3 (Combining Filters))
///
/// **この値を wire に送出してはならない。** draft の Session Termination Error Codes
/// (§16.12.1) にも REQUEST_ERROR Codes (§16.12.2) にも存在しない実装内部の値である。
/// 割り当て済みコードと衝突しないよう u64 の上端付近を使い、誤って送出したときに
/// 意図しない値であることが一目で分かるようにしている。
///
/// §3.3.3 の "The publisher MUST forward only objects that pass all filters." に従って
/// 自端が送信を止めたことだけを表し、peer のプロトコル違反ではない。この値は
/// [`crate::session::types::SendRequestError::LocalFilterMismatch`] として返り、
/// `SessionError` には載らない。wire コードを取る公開 API に渡しても各レジストリの
/// `*_INTERNAL_ERROR` に置換される。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub const SESSION_LOCAL_FILTER_MISMATCH: u64 = 0xFFFF_FFFF_FFFF_FF01;

/// Datagram の delivery timeout 超過による送信抑止 (draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability))
///
/// **この値を wire に送出してはならない。** `SESSION_LOCAL_FILTER_MISMATCH` と同様に
/// 実装内部の値であり、peer のプロトコル違反ではない。
/// §5.2 の "For datagrams, the implementation MUST drop the datagrams if the time elapsed
/// exceeds OBJECT_DELIVERY_TIMEOUT" に従って自端が送信を止めたこと
/// を表す。この値は [`crate::session::types::SendRequestError::LocalDatagramTimeout`] として
/// 返り、`SessionError` には載らない。wire コードを取る公開 API に渡しても各レジストリの
/// `*_INTERNAL_ERROR` に置換される。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub const SESSION_LOCAL_DATAGRAM_TIMEOUT: u64 = 0xFFFF_FFFF_FFFF_FF02;

/// wire へ出してはならないローカル専用コードかを判定する
///
/// `SESSION_LOCAL_FILTER_MISMATCH` / `SESSION_LOCAL_DATAGRAM_TIMEOUT` を判定する。
/// `Session` の wire コードを取る公開 API は本関数でローカル値を検出し、
/// 対応するレジストリの `*_INTERNAL_ERROR` に置換する。
pub(crate) fn is_local_error_code(code: u64) -> bool {
    code == SESSION_LOCAL_FILTER_MISMATCH || code == SESSION_LOCAL_DATAGRAM_TIMEOUT
}

// ─── Session Termination Error Codes ──────────────────────────
//
// draft-ietf-moq-transport-23 §16.12.1 (Session Termination Error Codes)
// セッション終了時に使用されるエラーコード。
// これらのコードは QUIC CONNECTION_CLOSE や WebTransport session close で使用される。

/// エラーなし
pub const SESSION_NO_ERROR: u64 = 0x0;
/// 実装固有のエラー
pub const SESSION_INTERNAL_ERROR: u64 = 0x1;
/// 認証失敗
pub const SESSION_UNAUTHORIZED: u64 = 0x2;
/// プロトコル違反
pub const SESSION_PROTOCOL_VIOLATION: u64 = 0x3;
/// 無効な Request ID
pub const SESSION_INVALID_REQUEST_ID: u64 = 0x4;
/// 重複する Track Alias
pub const SESSION_DUPLICATE_TRACK_ALIAS: u64 = 0x5;
/// Key-Value-Pair フォーマットエラー
pub const SESSION_MALFORMED_KEY_VALUE: u64 = 0x6;
/// 無効な PATH
pub const SESSION_INVALID_PATH: u64 = 0x8;
/// 不正な PATH フォーマット
pub const SESSION_MALFORMED_PATH: u64 = 0x9;
/// GOAWAY タイムアウト
pub const SESSION_GOAWAY_TIMEOUT: u64 = 0x10;
/// コントロールメッセージのタイムアウト
pub const SESSION_CONTROL_MESSAGE_TIMEOUT: u64 = 0x11;
/// データストリームのタイムアウト
pub const SESSION_DATA_STREAM_TIMEOUT: u64 = 0x12;
/// Auth Token キャッシュオーバーフロー
pub const SESSION_AUTH_TOKEN_CACHE_OVERFLOW: u64 = 0x13;
/// 重複する Auth Token Alias
pub const SESSION_DUPLICATE_AUTH_TOKEN_ALIAS: u64 = 0x14;
/// 不正な Auth Token 形式
pub const SESSION_MALFORMED_AUTH_TOKEN: u64 = 0x16;
/// 未知の Auth Token Alias
pub const SESSION_UNKNOWN_AUTH_TOKEN_ALIAS: u64 = 0x17;
/// 期限切れの Auth Token
pub const SESSION_EXPIRED_AUTH_TOKEN: u64 = 0x18;
/// 無効な Authority
pub const SESSION_INVALID_AUTHORITY: u64 = 0x19;
/// 不正な Authority フォーマット
pub const SESSION_MALFORMED_AUTHORITY: u64 = 0x1A;
/// REQUEST_UPDATE 上限超過 (draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES))
pub const SESSION_TOO_MANY_REQUEST_UPDATES: u64 = 0x1B;
// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) で追加・整理されたコード。
// 0x200-0x2FF はデータストリーム / データグラム、0x300-0x3FF は制御ストリーム /
// 制御メッセージ、0x400-0x4FF は双方で発生しうるエラーである (§12.2)。
/// データストリーム / データグラムの型または Type Flags が不正
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_INVALID_STREAM_HEADER: u64 = 0x200;
/// Object の直列化を復号できない
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_MALFORMED_OBJECT: u64 = 0x201;
/// Object Status が不正、または非 Normal の Object に Properties が付いている
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_INVALID_OBJECT_STATUS: u64 = 0x202;
/// シリアライズ途中の Object でデータストリームが FIN した
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_TRUNCATED_OBJECT: u64 = 0x203;
/// 制御メッセージを解析できない、または必須要素が欠けている
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_MALFORMED_MESSAGE: u64 = 0x300;
/// 制御メッセージは解析できたが、フィールドの値が許容範囲外
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_INVALID_FIELD: u64 = 0x301;
/// Track Namespace が §8.7 の構造に適合しない
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_INVALID_TRACK_NAMESPACE: u64 = 0x302;
/// 未知の制御メッセージ型、誤ったストリーム、順序違反、許容回数超過
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_UNEXPECTED_MESSAGE: u64 = 0x303;
/// peer の role では送信できないメッセージまたはフィールド
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_ROLE_VIOLATION: u64 = 0x304;
/// Message Parameter が未知、重複、メッセージに不許可、または値域外
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_INVALID_PARAMETER: u64 = 0x305;
/// peer が制御ストリームを閉じた
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_CLOSED_CONTROL_STREAM: u64 = 0x306;
/// デルタエンコーディングの復号結果が u64 の範囲を超えた
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_DELTA_ENCODING_OVERFLOW: u64 = 0x400;
/// フィールドまたは構造が最大許容長を超えている
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
pub const SESSION_FIELD_LENGTH_EXCEEDED: u64 = 0x401;

// ─── REQUEST_ERROR Codes ──────────────────────────────────────
//
// draft-ietf-moq-transport-23 §12.3 (Request Error Codes) / §16.12.2 (REQUEST_ERROR Codes)
// REQUEST_ERROR メッセージで使用されるエラーコード。

/// 実装固有のエラー
pub const REQUEST_INTERNAL_ERROR: u64 = 0x0;
/// 認証失敗
pub const REQUEST_UNAUTHORIZED: u64 = 0x1;
/// タイムアウト
pub const REQUEST_TIMEOUT: u64 = 0x2;
/// 未対応
pub const REQUEST_NOT_SUPPORTED: u64 = 0x3;
/// 不正な Auth Token 形式
pub const REQUEST_MALFORMED_AUTH_TOKEN: u64 = 0x4;
/// 期限切れの Auth Token
pub const REQUEST_EXPIRED_AUTH_TOKEN: u64 = 0x5;
/// GOAWAY 受信済み
pub const REQUEST_GOING_AWAY: u64 = 0x6;
/// 過負荷
pub const REQUEST_EXCESSIVE_LOAD: u64 = 0x9;
/// 現時点では要求を満たせないが、後で満たせる可能性がある
///
/// draft-ietf-moq-transport-23 §12.3 (Request Error Codes): "The responder cannot fulfill
/// this request at this time, but might be able to later; for example, a relay lacks stream
/// credit to forward it upstream (see Section 7.4). The sender SHOULD use the Retry Interval
/// to indicate when the request can be retried."
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub const REQUEST_UNAVAILABLE: u64 = 0x0A;
/// トラックまたは名前空間が存在しない
pub const REQUEST_DOES_NOT_EXIST: u64 = 0x10;
/// 無効なフィルタ範囲
pub const REQUEST_INVALID_RANGE: u64 = 0x11;
/// 不正なトラック (draft-ietf-moq-transport-23 §12.3 (Request Error Codes))
pub const REQUEST_MALFORMED_TRACK: u64 = 0x12;
/// 興味なし
pub const REQUEST_UNINTERESTED: u64 = 0x20;
// 0x30 (旧 draft の PREFIX_OVERLAP) は draft-ietf-moq-transport-23 §12.3 /
// §16.12.2 のレジストリから削除された。既知コードとして定義せず、受信した場合は
// §13 (Grease) の未知コード規則に従って `normalize_request_error_code` が
// INTERNAL_ERROR (0x0) に正規化する。
/// 名前空間が大きすぎる
pub const REQUEST_NAMESPACE_TOO_LARGE: u64 = 0x31;
/// 未対応の必須拡張
pub const REQUEST_UNSUPPORTED_EXTENSION: u64 = 0x33;
/// リダイレクト
pub const REQUEST_REDIRECT: u64 = 0x34;
/// 競合するフィルタ
pub const REQUEST_CONFLICTING_FILTERS: u64 = 0x35;
/// 無効なフィルタ (draft-ietf-moq-transport-23 §3.3.2 (Range Filters))
pub const REQUEST_INVALID_FILTER: u64 = 0x36;

// ─── PUBLISH_DONE Codes ──────────────────────────────────────
//
// draft-ietf-moq-transport-23 §12.4 (Publish Done Codes) / §16.12.3 (PUBLISH_DONE Codes)
// PUBLISH_DONE メッセージで使用されるステータスコード。

/// 実装固有のエラー
pub const PUBLISH_DONE_INTERNAL_ERROR: u64 = 0x0;
/// 認証失敗
pub const PUBLISH_DONE_UNAUTHORIZED: u64 = 0x1;
/// Track 終了
pub const PUBLISH_DONE_TRACK_ENDED: u64 = 0x2;
/// GOAWAY 受信済み
pub const PUBLISH_DONE_GOING_AWAY: u64 = 0x4;
/// 遅延しすぎ
pub const PUBLISH_DONE_TOO_FAR_BEHIND: u64 = 0x5;
/// 有効期限切れ
pub const PUBLISH_DONE_EXPIRED: u64 = 0x6;
/// 認可トークンの有効期限切れ
///
/// draft-ietf-moq-transport-23 §12.4 (Publish Done Codes): "The authorization token that
/// authorized the subscription has expired (see Section 9.9)." §9.9 (PUBLISH_DONE) は
/// "A publisher that ends a subscription because the authorization token that authorized it
/// has expired SHOULD send PUBLISH_DONE with status code EXPIRED_AUTH_TOKEN." (SHOULD) と
/// 定める。認可失効で購読を終えるアプリは本コードを `Session::send_publish_done` に渡す。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub const PUBLISH_DONE_EXPIRED_AUTH_TOKEN: u64 = 0x7;
/// REQUEST_UPDATE 失敗
pub const PUBLISH_DONE_UPDATE_FAILED: u64 = 0x8;
/// 過負荷
pub const PUBLISH_DONE_EXCESSIVE_LOAD: u64 = 0x9;
/// 不正なトラック (draft-ietf-moq-transport-23 §12.4 (Publish Done Codes))
///
/// draft-ietf-moq-transport-23 §12.4 (Publish Done Codes): "A relay publisher
/// detected that the track was malformed (see Section 12.1)." relay が downstream の
/// subscription を終端するために送る。`Session` (endpoint-local) は自動送出せず、
/// relay 実装が明示的に送る前提である。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub const PUBLISH_DONE_MALFORMED_TRACK: u64 = 0x12;

// ─── Stream Reset Error Codes ─────────────────────────────────
//
// draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes)
// (IANA レジストリは draft-ietf-moq-transport-23 §16.12.4 (Stream Reset Error Codes))
// QUIC RESET_STREAM / RESET_STREAM_AT フレームで任意のストリームを
// リセットする際に使用されるエラーコード。draft-ietf-moq-transport-23 で全リクエスト
// ストリームに適用されるよう汎用化された。

/// 実装固有のエラー
pub const STREAM_INTERNAL_ERROR: u64 = 0x0;
/// キャンセル
pub const STREAM_CANCELLED: u64 = 0x1;
/// デリバリータイムアウト
pub const STREAM_DELIVERY_TIMEOUT: u64 = 0x2;
/// セッション終了中
pub const STREAM_SESSION_CLOSED: u64 = 0x3;
/// GOAWAY 送受信による拒否
pub const STREAM_GOING_AWAY: u64 = 0x4;
/// 遅延しすぎ
pub const STREAM_TOO_FAR_BEHIND: u64 = 0x5;
// 0x6 (旧 draft の UNKNOWN_OBJECT_STATUS) は draft-ietf-moq-transport-23 §12.5 /
// §16.12.4 のレジストリから削除された。FETCH 応答で Object の status を判定できない
// 場合は stream を reset せず、対象範囲を End of Unknown Range (0x10C、§11.4.2
// (End of Range)) で示して残りの既知 Object の配送を続ける (§3.2.2 (Gaps in a Fetch
// Stream))。旧値を受信した場合は §13 (Grease) の未知コード規則に従って
// `normalize_stream_reset_code` が INTERNAL_ERROR (0x0) に正規化する。
/// 認証トークンの有効期限切れ
pub const STREAM_EXPIRED_AUTH_TOKEN: u64 = 0x7;
/// 過負荷
pub const STREAM_EXCESSIVE_LOAD: u64 = 0x9;
/// 不正なトラック (draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes))
pub const STREAM_MALFORMED_TRACK: u64 = 0x12;

// ─── 未知のエラーコードの文脈別正規化 ─────────────────────────
//
// draft-ietf-moq-transport-23 §13 (Grease): "Receipt of an unknown error code in any error
// context (Session Termination, REQUEST_ERROR, PUBLISH_DONE, or Data Stream Reset) MUST be
// treated as equivalent to INTERNAL_ERROR for that context."
//
// 各レジストリの既知コードはそのまま返し、未知コードはその文脈の INTERNAL_ERROR を返す。
// 受信側のアプリは正規化後のコードで分岐・ログ出力できる。wire 上の値を観測したい場合は
// 生のコードも併せて保持すること。

/// Session Termination 文脈で既知のコード
///
/// draft-ietf-moq-transport-23 §16.12.1 (Session Termination Error Codes) のレジストリ
/// (Table 20) に載る全コードと、レジストリには載らないが同節のコード表で定義された
/// `0x6` (MALFORMED_KEY_VALUE) を含む。greasing 用の予約値 (0x7f * N + 0x9D) は
/// 未知コードとして扱い、`INTERNAL_ERROR` に正規化する (§13 (Grease))。
const KNOWN_SESSION_TERMINATION_CODES: &[u64] = &[
    SESSION_NO_ERROR,
    SESSION_INTERNAL_ERROR,
    SESSION_UNAUTHORIZED,
    SESSION_PROTOCOL_VIOLATION,
    SESSION_INVALID_REQUEST_ID,
    SESSION_DUPLICATE_TRACK_ALIAS,
    SESSION_MALFORMED_KEY_VALUE,
    SESSION_INVALID_PATH,
    SESSION_MALFORMED_PATH,
    SESSION_GOAWAY_TIMEOUT,
    SESSION_CONTROL_MESSAGE_TIMEOUT,
    SESSION_DATA_STREAM_TIMEOUT,
    SESSION_AUTH_TOKEN_CACHE_OVERFLOW,
    SESSION_DUPLICATE_AUTH_TOKEN_ALIAS,
    SESSION_MALFORMED_AUTH_TOKEN,
    SESSION_UNKNOWN_AUTH_TOKEN_ALIAS,
    SESSION_EXPIRED_AUTH_TOKEN,
    SESSION_INVALID_AUTHORITY,
    SESSION_MALFORMED_AUTHORITY,
    SESSION_TOO_MANY_REQUEST_UPDATES,
    SESSION_INVALID_STREAM_HEADER,
    SESSION_MALFORMED_OBJECT,
    SESSION_INVALID_OBJECT_STATUS,
    SESSION_TRUNCATED_OBJECT,
    SESSION_MALFORMED_MESSAGE,
    SESSION_INVALID_FIELD,
    SESSION_INVALID_TRACK_NAMESPACE,
    SESSION_UNEXPECTED_MESSAGE,
    SESSION_ROLE_VIOLATION,
    SESSION_INVALID_PARAMETER,
    SESSION_CLOSED_CONTROL_STREAM,
    SESSION_DELTA_ENCODING_OVERFLOW,
    SESSION_FIELD_LENGTH_EXCEEDED,
];

/// REQUEST_ERROR 文脈で既知のコード
///
/// draft-ietf-moq-transport-23 §16.12.2 (REQUEST_ERROR Codes) のレジストリ (Table 21) と
/// §12.3 (Request Error Codes) のコード表に載る全コード。draft-23 で削除された
/// 0x30 (PREFIX_OVERLAP) は既知コードに含めない (§13 (Grease) の未知コード規則)。
const KNOWN_REQUEST_ERROR_CODES: &[u64] = &[
    REQUEST_INTERNAL_ERROR,
    REQUEST_UNAUTHORIZED,
    REQUEST_TIMEOUT,
    REQUEST_NOT_SUPPORTED,
    REQUEST_MALFORMED_AUTH_TOKEN,
    REQUEST_EXPIRED_AUTH_TOKEN,
    REQUEST_GOING_AWAY,
    REQUEST_EXCESSIVE_LOAD,
    REQUEST_UNAVAILABLE,
    REQUEST_DOES_NOT_EXIST,
    REQUEST_INVALID_RANGE,
    REQUEST_MALFORMED_TRACK,
    REQUEST_UNINTERESTED,
    REQUEST_NAMESPACE_TOO_LARGE,
    REQUEST_UNSUPPORTED_EXTENSION,
    REQUEST_REDIRECT,
    REQUEST_CONFLICTING_FILTERS,
    REQUEST_INVALID_FILTER,
];

/// PUBLISH_DONE 文脈で既知のコード
///
/// draft-ietf-moq-transport-23 §16.12.3 (PUBLISH_DONE Codes) のレジストリ (Table 22) と
/// §12.4 (Publish Done Codes) のコード表に載る全コード。
const KNOWN_PUBLISH_DONE_CODES: &[u64] = &[
    PUBLISH_DONE_INTERNAL_ERROR,
    PUBLISH_DONE_UNAUTHORIZED,
    PUBLISH_DONE_TRACK_ENDED,
    PUBLISH_DONE_GOING_AWAY,
    PUBLISH_DONE_TOO_FAR_BEHIND,
    PUBLISH_DONE_EXPIRED,
    PUBLISH_DONE_EXPIRED_AUTH_TOKEN,
    PUBLISH_DONE_UPDATE_FAILED,
    PUBLISH_DONE_EXCESSIVE_LOAD,
    PUBLISH_DONE_MALFORMED_TRACK,
];

/// Stream Reset 文脈で既知のコード
///
/// draft-ietf-moq-transport-23 §16.12.4 (Stream Reset Error Codes) のレジストリ
/// (Table 23) と §12.5 (Stream Reset Error Codes) のコード表に載る全コード。
/// draft-23 で削除された 0x6 (UNKNOWN_OBJECT_STATUS) は既知コードに含めない
/// (§13 (Grease) の未知コード規則)。
const KNOWN_STREAM_RESET_CODES: &[u64] = &[
    STREAM_INTERNAL_ERROR,
    STREAM_CANCELLED,
    STREAM_DELIVERY_TIMEOUT,
    STREAM_SESSION_CLOSED,
    STREAM_GOING_AWAY,
    STREAM_TOO_FAR_BEHIND,
    STREAM_EXPIRED_AUTH_TOKEN,
    STREAM_EXCESSIVE_LOAD,
    STREAM_MALFORMED_TRACK,
];

/// Session Termination 文脈の未知コードを INTERNAL_ERROR 相当に正規化する
///
/// draft-ietf-moq-transport-23 §13 (Grease) の MUST。`code` は peer の
/// CONNECTION_CLOSE / WebTransport close code を想定する。`Session` は
/// [`crate::session::types::SessionEvent::PeerClosed`] の `code` を transport が通知した
/// 生の値のまま公開するため、アプリは本関数で既知コードか未知コード (greasing 値) かを
/// 判定してから分岐する。
pub fn normalize_session_termination_code(code: u64) -> u64 {
    if KNOWN_SESSION_TERMINATION_CODES.contains(&code) {
        code
    } else {
        SESSION_INTERNAL_ERROR
    }
}

/// REQUEST_ERROR 文脈の未知コードを INTERNAL_ERROR 相当に正規化する
///
/// draft-ietf-moq-transport-23 §13 (Grease) の MUST。
pub fn normalize_request_error_code(code: u64) -> u64 {
    if KNOWN_REQUEST_ERROR_CODES.contains(&code) {
        code
    } else {
        REQUEST_INTERNAL_ERROR
    }
}

/// PUBLISH_DONE 文脈の未知コードを INTERNAL_ERROR 相当に正規化する
///
/// draft-ietf-moq-transport-23 §13 (Grease) の MUST。
pub fn normalize_publish_done_code(code: u64) -> u64 {
    if KNOWN_PUBLISH_DONE_CODES.contains(&code) {
        code
    } else {
        PUBLISH_DONE_INTERNAL_ERROR
    }
}

/// Stream Reset 文脈の未知コードを INTERNAL_ERROR 相当に正規化する
///
/// draft-ietf-moq-transport-23 §13 (Grease) の MUST。アプリケーションエラーコードが
/// 無い (`None`) 場合は写像しないため、呼び出し側が `Option` を保持したまま扱う。
pub fn normalize_stream_reset_code(code: u64) -> u64 {
    if KNOWN_STREAM_RESET_CODES.contains(&code) {
        code
    } else {
        STREAM_INTERNAL_ERROR
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    /// PUBLISH_DONE の既知の status code を分類できること
    ///
    /// draft-ietf-moq-transport-23 §12.4 (Publish Done Codes)。
    #[test]
    fn publish_done_kind_classifies_known_codes() {
        assert_eq!(
            publish_done_kind(PUBLISH_DONE_TRACK_ENDED),
            PublishDoneKind::TrackEnded
        );
        assert_eq!(
            publish_done_kind(PUBLISH_DONE_GOING_AWAY),
            PublishDoneKind::GoingAway
        );
    }

    /// PUBLISH_DONE の未知の status code はエラーとして分類すること
    ///
    /// 未知 code は draft-ietf-moq-transport-23 §13 (Grease) の MUST で
    /// `INTERNAL_ERROR` 相当に正規化されるため、分類もエラーになる。
    #[test]
    fn publish_done_kind_classifies_unknown_codes_as_errors() {
        for code in [0x0, 0x1, 0x3, 0xFF] {
            assert_eq!(
                publish_done_kind(code),
                PublishDoneKind::Error,
                "未知 code {code:#x} はエラーとして扱うこと"
            );
        }
    }

    /// data stream の復号エラーの終了コードを返すこと
    ///
    /// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) の MUST。
    #[test]
    fn data_stream_termination_code_classifies_errors() {
        assert_eq!(
            MessageError::InvalidStreamHeader("test").data_stream_termination_code(),
            Some(SESSION_INVALID_STREAM_HEADER)
        );
        assert_eq!(
            MessageError::MalformedObject("test").data_stream_termination_code(),
            Some(SESSION_MALFORMED_OBJECT)
        );
        // セッション終了を伴わない variant は PROTOCOL_VIOLATION にフォールバックする
        assert_eq!(
            MessageError::InvalidCatalog("test".to_string()).data_stream_termination_code(),
            Some(SESSION_PROTOCOL_VIOLATION)
        );
    }

    /// セッション終了の対象外の data stream エラーは `None` を返すこと
    ///
    /// `UnexpectedEof` は mid-object FIN として別に扱い、`MalformedTrack` は
    /// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) の cancel である。
    #[test]
    fn data_stream_termination_code_returns_none_for_non_fatal_errors() {
        assert_eq!(
            MessageError::UnexpectedEof.data_stream_termination_code(),
            None
        );
        assert_eq!(
            MessageError::MalformedTrack("test").data_stream_termination_code(),
            None
        );
    }
}
