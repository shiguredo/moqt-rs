//! subscriber のアプリケーションエラー型
//!
//! 各依存クレートのエラーを [`Error`] に集約し、`?` で伝播できるようにする。

use std::fmt;

/// アプリケーションエラー型
#[derive(Debug)]
pub enum Error {
    /// QUIC 接続エラー
    Quic(String),
    /// MOQT プロトコルエラー
    Moqt(shiguredo_moqt::error::MessageError),
    /// AV1 デコードエラー
    Decode(shiguredo_dav1d::Error),
    /// VP8 / VP9 デコードエラー
    Vpx(shiguredo_libvpx::Error),
    /// Opus デコードエラー
    Opus(shiguredo_opus::Error),
    /// raw_player (SDL) エラー
    Player(raw_player::error::Error),
    /// Apple Video Toolbox エラー (H.264 / H.265 デコード)
    #[cfg(target_os = "macos")]
    VideoToolbox(shiguredo_video_toolbox::Error),
    /// Apple Audio Toolbox エラー (AAC-LC デコード)
    #[cfg(target_os = "macos")]
    AudioToolbox(shiguredo_audio_toolbox::Error),
    /// I/O エラー
    Io(std::io::Error),
    /// WebTransport エラー
    WebTransport(String),
    /// トランスポートがセッション終了を検知した
    ConnectionClosed,
    /// peer がこのストリームの送信方向を終端した (STOP_SENDING)
    ///
    /// セッションは継続し該当ストリームだけが終端するため、pipeline は致命エラーにしない
    /// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
    StreamReset {
        /// peer が載せた wire のエラーコード
        error_code: u64,
    },
    /// その他のエラー
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quic(msg) => write!(f, "QUIC: {msg}"),
            Self::WebTransport(msg) => write!(f, "WebTransport: {msg}"),
            Self::ConnectionClosed => write!(f, "session closed"),
            Self::StreamReset { error_code } => {
                write!(f, "stream reset by peer (error code {error_code:#x})")
            }
            Self::Moqt(e) => write!(f, "MOQT: {e}"),
            Self::Decode(e) => write!(f, "decode: {e}"),
            Self::Vpx(e) => write!(f, "vpx: {e}"),
            Self::Opus(e) => write!(f, "opus: {e}"),
            Self::Player(e) => write!(f, "player: {e}"),
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(e) => write!(f, "video toolbox: {e}"),
            #[cfg(target_os = "macos")]
            Self::AudioToolbox(e) => write!(f, "audio toolbox: {e}"),
            Self::Io(e) => write!(f, "I/O: {e}"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<shiguredo_moqt::error::MessageError> for Error {
    fn from(e: shiguredo_moqt::error::MessageError) -> Self {
        Self::Moqt(e)
    }
}

impl From<shiguredo_moqt::session::types::SessionError> for Error {
    fn from(e: shiguredo_moqt::session::types::SessionError) -> Self {
        Self::Other(e.to_string())
    }
}

impl From<shiguredo_dav1d::Error> for Error {
    fn from(e: shiguredo_dav1d::Error) -> Self {
        Self::Decode(e)
    }
}

impl From<shiguredo_libvpx::Error> for Error {
    fn from(e: shiguredo_libvpx::Error) -> Self {
        Self::Vpx(e)
    }
}

impl From<shiguredo_opus::Error> for Error {
    fn from(e: shiguredo_opus::Error) -> Self {
        Self::Opus(e)
    }
}

impl From<moq_codec::error::Error> for Error {
    fn from(e: moq_codec::error::Error) -> Self {
        // 共有 crate の variant を既存の variant へ写し、表示 (decode: / video toolbox: /
        // opus: ...) を保つ。初期化前の H.264 / H.265 は VideoDecoder が警告ログに変えるが、
        // その他の経路から届いた場合も既存の Other 表示にする。
        match e {
            moq_codec::error::Error::Decode(e) => Self::Decode(e),
            #[cfg(target_os = "macos")]
            moq_codec::error::Error::VideoToolbox(e) => Self::VideoToolbox(e),
            moq_codec::error::Error::Opus(e) => Self::Opus(e),
            e @ moq_codec::error::Error::NotInitialized { .. } => Self::Other(e.to_string()),
            moq_codec::error::Error::Other(msg) => Self::Other(msg),
        }
    }
}

impl From<raw_player::error::Error> for Error {
    fn from(e: raw_player::error::Error) -> Self {
        Self::Player(e)
    }
}

#[cfg(target_os = "macos")]
impl From<shiguredo_video_toolbox::Error> for Error {
    fn from(e: shiguredo_video_toolbox::Error) -> Self {
        Self::VideoToolbox(e)
    }
}

#[cfg(target_os = "macos")]
impl From<shiguredo_audio_toolbox::Error> for Error {
    fn from(e: shiguredo_audio_toolbox::Error) -> Self {
        Self::AudioToolbox(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<tokio_moq::error::TransportError> for Error {
    fn from(e: tokio_moq::error::TransportError) -> Self {
        Self::from(tokio_moq::error::TransportErrorKind::from(e))
    }
}

impl From<tokio_moq::error::TransportErrorKind> for Error {
    fn from(kind: tokio_moq::error::TransportErrorKind) -> Self {
        // トランスポート層で分類と文言を確定したものを variant へ写す。
        match kind {
            tokio_moq::error::TransportErrorKind::Quic(msg) => Self::Quic(msg),
            tokio_moq::error::TransportErrorKind::WebTransport(msg) => Self::WebTransport(msg),
            tokio_moq::error::TransportErrorKind::ConnectionClosed => Self::ConnectionClosed,
            tokio_moq::error::TransportErrorKind::StreamReset { error_code } => {
                Self::StreamReset { error_code }
            }
            tokio_moq::error::TransportErrorKind::Moqt(e) => Self::Moqt(e),
            tokio_moq::error::TransportErrorKind::Other(msg) => Self::Other(msg),
        }
    }
}

/// このクレートの処理結果
pub type Result<T> = std::result::Result<T, Error>;

// トランスポート層の分類を subscriber のエラー variant へ写す経路を検証する
#[cfg(test)]
mod tests {
    use super::*;

    /// トランスポート層の分類がアプリケーションのエラー variant へ写ること
    #[test]
    fn transport_error_kind_maps_to_error_variants() {
        use tokio_moq::error::TransportErrorKind;

        let quic = Error::from(TransportErrorKind::Quic("connection failed".to_string()));
        assert!(matches!(quic, Error::Quic(_)));
        assert_eq!(quic.to_string(), "QUIC: connection failed");

        let webtransport = Error::from(TransportErrorKind::WebTransport(
            "stream closed".to_string(),
        ));
        assert!(matches!(webtransport, Error::WebTransport(_)));
        assert_eq!(webtransport.to_string(), "WebTransport: stream closed");

        let closed = Error::from(TransportErrorKind::ConnectionClosed);
        assert!(matches!(closed, Error::ConnectionClosed));
        assert_eq!(closed.to_string(), "session closed");

        let reset = Error::from(TransportErrorKind::StreamReset { error_code: 0x1 });
        assert!(matches!(reset, Error::StreamReset { error_code } if error_code == 0x1));
        assert_eq!(reset.to_string(), "stream reset by peer (error code 0x1)");

        let moqt = Error::from(TransportErrorKind::Moqt(
            shiguredo_moqt::error::MessageError::ProtocolViolation("out of scope parameter"),
        ));
        assert!(matches!(moqt, Error::Moqt(_)));
        assert_eq!(
            moqt.to_string(),
            "MOQT: protocol violation: out of scope parameter"
        );

        let other = Error::from(TransportErrorKind::Other("not supported".to_string()));
        assert!(matches!(other, Error::Other(_)));
        assert_eq!(other.to_string(), "not supported");
    }
}
