//! subscriber のアプリケーションエラー型
//!
//! 各依存クレートのエラーを [`Error`] に集約し、`?` で伝播できるようにする。
//! トランスポート由来の失敗は [`tokio_moq::error::TransportErrorKind`] を [`Error::Transport`]
//! に包んで保持し、分類と文言をトランスポート層に委譲する。

use std::fmt;

/// アプリケーションエラー型
#[derive(Debug)]
pub enum Error {
    /// トランスポート層のエラー
    ///
    /// トランスポート由来の分類と文言は [`tokio_moq::error::TransportErrorKind`] に委譲する。
    /// トランスポート種別に依存しない失敗は [`Self::Other`] に写る。
    Transport(tokio_moq::error::TransportErrorKind),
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
    /// その他のエラー
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(kind) => write!(f, "{kind}"),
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
        // encode / decode 失敗は TransportErrorKind::Moqt を経由させ、表示 (MOQT: ...) と
        // variant の分類をトランスポート層に揃える
        Self::from(tokio_moq::error::TransportErrorKind::Moqt(e))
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
        // トランスポート層で分類と文言を確定したものはそのまま Transport に包む。
        // トランスポート種別に依存しない失敗 (Other) だけは従来どおり Other に写す。
        match kind {
            tokio_moq::error::TransportErrorKind::Other(msg) => Self::Other(msg),
            kind => Self::Transport(kind),
        }
    }
}

/// このクレートの処理結果
pub type Result<T> = std::result::Result<T, Error>;

// トランスポート層の分類を subscriber のエラー variant へ写す経路を検証する
#[cfg(test)]
mod tests {
    use super::*;

    /// トランスポート層の分類がアプリケーションの `Transport` variant へ写ること
    ///
    /// 分類と文言はトランスポート層に委譲し、`Other` だけはアプリケーションの `Other` へ
    /// 写す。`MessageError` と `TransportError` からの変換も `TransportErrorKind` を経由する。
    #[test]
    fn transport_error_kind_maps_to_error_variants() {
        use tokio_moq::error::TransportError;
        use tokio_moq::error::TransportErrorKind;

        let quic = Error::from(TransportErrorKind::Quic("connection failed".to_string()));
        assert!(
            matches!(quic, Error::Transport(TransportErrorKind::Quic(_))),
            "QUIC は Transport に包まれること: {quic:?}"
        );
        assert_eq!(quic.to_string(), "QUIC: connection failed");

        let webtransport = Error::from(TransportErrorKind::WebTransport(
            "stream closed".to_string(),
        ));
        assert!(
            matches!(
                webtransport,
                Error::Transport(TransportErrorKind::WebTransport(_))
            ),
            "WebTransport は Transport に包まれること: {webtransport:?}"
        );
        assert_eq!(webtransport.to_string(), "WebTransport: stream closed");

        let closed = Error::from(TransportErrorKind::ConnectionClosed);
        assert!(
            matches!(
                closed,
                Error::Transport(TransportErrorKind::ConnectionClosed)
            ),
            "ConnectionClosed は Transport に包まれること: {closed:?}"
        );
        assert_eq!(closed.to_string(), "session closed");

        let reset = Error::from(TransportErrorKind::StreamReset { error_code: 0x1 });
        assert!(
            matches!(
                reset,
                Error::Transport(TransportErrorKind::StreamReset { error_code }) if error_code == 0x1
            ),
            "StreamReset は Transport に包まれること: {reset:?}"
        );
        assert_eq!(reset.to_string(), "stream reset by peer (error code 0x1)");

        let moqt = Error::from(TransportErrorKind::Moqt(
            shiguredo_moqt::error::MessageError::ProtocolViolation("out of scope parameter"),
        ));
        assert!(
            matches!(moqt, Error::Transport(TransportErrorKind::Moqt(_))),
            "Moqt は Transport に包まれること: {moqt:?}"
        );
        assert_eq!(
            moqt.to_string(),
            "MOQT: protocol violation: out of scope parameter"
        );

        let other = Error::from(TransportErrorKind::Other("not supported".to_string()));
        assert!(matches!(other, Error::Other(_)));
        assert_eq!(other.to_string(), "not supported");

        // MessageError からの変換は TransportErrorKind::Moqt を経由する
        let from_message = Error::from(shiguredo_moqt::error::MessageError::ProtocolViolation(
            "out of scope parameter",
        ));
        assert!(
            matches!(from_message, Error::Transport(TransportErrorKind::Moqt(_))),
            "MessageError は TransportErrorKind::Moqt を経由すること: {from_message:?}"
        );
        assert_eq!(
            from_message.to_string(),
            "MOQT: protocol violation: out of scope parameter"
        );

        // TransportError からの変換は TransportErrorKind::from を経由する
        let from_transport = Error::from(TransportError::ConnectionClosed);
        assert!(
            matches!(
                from_transport,
                Error::Transport(TransportErrorKind::ConnectionClosed)
            ),
            "TransportError は TransportErrorKind を経由すること: {from_transport:?}"
        );
        assert_eq!(from_transport.to_string(), "session closed");
    }
}
