//! OpusHead の構築とパース (RFC 7845 §5.1 (Identification Header))
//!
//! Opus の configuration bytes であり、LOC の Audio Config property
//! (draft-ietf-moq-loc-05 §2.3.3.1 (Audio Config)) に載せる。
//!
//! Sans I/O である。バイト列の構築と解釈だけを行う。

use alloc::vec::Vec;

/// OpusHead の内容 (RFC 7845 §5.1 (Identification Header))
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusHead {
    /// Channel Count (チャンネル数)
    pub channel_count: u8,
    /// Pre-skip (48 kHz 基準のサンプル数)
    pub pre_skip: u16,
    /// Input Sample Rate (参考値)
    pub input_sample_rate: u32,
    /// Output Gain (Q7.8 固定小数点)
    pub output_gain: i16,
}

impl OpusHead {
    /// publisher が送る OpusHead を作る
    ///
    /// Pre-skip と Output Gain は 0、Channel Mapping Family は 0 (mono / stereo) にする。
    /// これは本実装の publisher が送る値であり、RFC 7845 §5.1 の全フィールドを指定する
    /// API ではない。受信側で任意の値を扱う場合は [`OpusHead::parse`] を使う。
    pub fn new(input_sample_rate: u32, channel_count: u8) -> Self {
        Self {
            channel_count,
            pre_skip: 0,
            input_sample_rate,
            output_gain: 0,
        }
    }

    /// OpusHead を構築する
    ///
    /// Channel Mapping Family は 0 (mono / stereo) を書く。3 チャンネル以上を指定した場合も
    /// 同じ 19 バイトを書くため、そのような構成には使えない。
    pub fn encode(&self) -> Vec<u8> {
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.push(1); // Version
        head.push(self.channel_count);
        head.extend_from_slice(&self.pre_skip.to_le_bytes());
        head.extend_from_slice(&self.input_sample_rate.to_le_bytes());
        head.extend_from_slice(&self.output_gain.to_le_bytes());
        head.push(0); // Channel Mapping Family
        head
    }

    /// OpusHead をパースする
    ///
    /// magic "OpusHead"・version 1〜15・19 バイト以上・Channel Count > 0 を検証する。
    /// パース失敗 (magic 不一致・version 0 または 16 以上・19 バイト未満・
    /// Channel Count = 0 等) は `None` を返す。
    ///
    /// RFC 7845 §5.1 は version を "The version number MUST always be '1' for this version of
    /// the encapsulation specification." としつつ、"SHOULD accept any stream with a version
    /// number of '15' or less" と "SHOULD assume any stream with a version number '16' or
    /// greater is incompatible." と後方互換受理を推奨するため、version 1〜15 を受理し、
    /// version 0 と 16 以上を拒否する。
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 19 || &bytes[0..8] != b"OpusHead" || !(1..=15).contains(&bytes[8]) {
            return None;
        }
        let channel_count = bytes[9];
        if channel_count == 0 {
            return None;
        }
        let pre_skip = u16::from_le_bytes([bytes[10], bytes[11]]);
        let input_sample_rate = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let output_gain = i16::from_le_bytes([bytes[16], bytes[17]]);
        Some(Self {
            channel_count,
            pre_skip,
            input_sample_rate,
            output_gain,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7845 §5.1 のフォーマットで 19 バイトのパケットを構築できること
    #[test]
    fn encode_writes_the_identification_header() {
        let head = OpusHead::new(48_000, 1).encode();
        assert_eq!(head.len(), 19, "OpusHead は 19 バイトであること");
        assert_eq!(&head[0..8], b"OpusHead", "Magic は OpusHead であること");
        assert_eq!(head[8], 1, "Version は 1 であること");
        assert_eq!(head[9], 1, "Channel Count は 1 であること");
        assert_eq!(&head[10..12], &[0x00, 0x00], "Pre-skip は 0 であること");
        assert_eq!(
            &head[12..16],
            &48_000u32.to_le_bytes(),
            "Input Sample Rate は 48000 であること"
        );
        assert_eq!(&head[16..18], &[0x00, 0x00], "Output Gain は 0 であること");
        assert_eq!(head[18], 0, "Channel Mapping Family は 0 であること");
    }

    /// 構築した OpusHead をパースして同じ値に戻せること
    #[test]
    fn parse_reads_the_encoded_header() {
        let head = OpusHead {
            channel_count: 2,
            pre_skip: 312,
            input_sample_rate: 48_000,
            output_gain: -256,
        };
        assert_eq!(OpusHead::parse(&head.encode()), Some(head));
    }

    /// 19 バイトより短い入力を拒否すること
    #[test]
    fn parse_rejects_a_short_header() {
        assert_eq!(OpusHead::parse(&[0u8; 18]), None);
    }

    /// magic が違う入力を拒否すること
    #[test]
    fn parse_rejects_a_bad_magic() {
        let mut head = OpusHead::new(48_000, 1).encode();
        head[0] = b'o';
        assert_eq!(OpusHead::parse(&head), None);
    }

    /// version 1〜15 を受理すること
    ///
    /// RFC 7845 §5.1 は "SHOULD accept any stream with a version number of '15' or less" と
    /// 定めるため、minor version が進んだストリームも後方互換として受理する。
    #[test]
    fn parse_accepts_versions_up_to_15() {
        for version in 1..=15u8 {
            let mut head = OpusHead::new(48_000, 1).encode();
            head[8] = version;
            assert_eq!(
                OpusHead::parse(&head),
                Some(OpusHead::new(48_000, 1)),
                "version {version} を受理すること"
            );
        }
    }

    /// version 0 と 16 以上を拒否すること
    ///
    /// RFC 7845 §5.1 は version 16 以上を非互換とみなす SHOULD であり、version 0 は
    /// 定義された版ではないため受理しない。
    #[test]
    fn parse_rejects_version_0_and_16_or_greater() {
        for version in [0u8, 16, 17, 255] {
            let mut head = OpusHead::new(48_000, 1).encode();
            head[8] = version;
            assert_eq!(
                OpusHead::parse(&head),
                None,
                "version {version} を拒否すること"
            );
        }
    }

    /// Channel Count 0 を拒否すること
    #[test]
    fn parse_rejects_zero_channels() {
        let mut head = OpusHead::new(48_000, 1).encode();
        head[9] = 0;
        assert_eq!(OpusHead::parse(&head), None);
    }

    /// 19 バイトより長い入力を受理すること
    ///
    /// 末尾の Channel Mapping Table は解釈しない。
    #[test]
    fn parse_accepts_a_longer_header() {
        let mut head = OpusHead::new(48_000, 1).encode();
        head.extend_from_slice(&[0, 0, 0]);
        assert_eq!(
            OpusHead::parse(&head),
            Some(OpusHead::new(48_000, 1)),
            "19 バイト以降は読み捨てること"
        );
    }
}
