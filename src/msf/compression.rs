//! MSF_COMPRESSION property の解決 (draft-ietf-moq-msf-02 §12.1 (Compression Signaling))
//!
//! Track Property (§12.1.1) と Object Property (§12.1.2) はどちらも payload の圧縮方式を
//! 示す。§12.1 は publisher が同じ track で両方を使ってはならない (MUST NOT) と定めるため、
//! 両方に MSF_COMPRESSION がある場合は malformed Track として拒否する。
//!
//! Sans I/O である。property の値だけを受け取り、I/O も時刻も持たない。

use crate::error::MessageError;
use crate::msf::MsfCompression;

/// Track / Object の signaling を統合して payload の圧縮方式を決める
///
/// `Some(MsfCompression::None)` は「property が存在し、値が 0」を表す。track と object の
/// 両方に property がある場合は §12.1 の MUST NOT に反するため `MalformedTrack` を返す。
pub fn resolve(
    track: Option<MsfCompression>,
    object: Option<MsfCompression>,
) -> Result<MsfCompression, MessageError> {
    match (track, object) {
        (Some(_), Some(_)) => Err(MessageError::MalformedTrack(
            "track and object MSF_COMPRESSION are both set",
        )),
        (Some(compression), None) | (None, Some(compression)) => Ok(compression),
        (None, None) => Ok(MsfCompression::None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// track だけに property がある場合、その値を使うこと
    #[test]
    fn track_property_alone_is_used() {
        assert_eq!(
            resolve(Some(MsfCompression::Gzip), None),
            Ok(MsfCompression::Gzip)
        );
    }

    /// object だけに property がある場合、その値を使うこと
    #[test]
    fn object_property_alone_is_used() {
        assert_eq!(
            resolve(None, Some(MsfCompression::None)),
            Ok(MsfCompression::None)
        );
    }

    /// どちらにも property が無い場合、非圧縮として扱うこと
    #[test]
    fn no_property_means_no_compression() {
        assert_eq!(resolve(None, None), Ok(MsfCompression::None));
    }

    /// track と object の両方に property がある場合、malformed Track にすること
    ///
    /// draft-ietf-moq-msf-02 §12.1 の MUST NOT。
    #[test]
    fn track_and_object_properties_together_are_rejected() {
        assert!(matches!(
            resolve(Some(MsfCompression::Gzip), Some(MsfCompression::None)),
            Err(MessageError::MalformedTrack(_))
        ));
    }
}
