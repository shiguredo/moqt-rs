//! Event Message Box (`emsg`) の組み立てと解析
//!
//! ISO/IEC 23009-1:2022 (DASH) の Event Message Box (`emsg`) を扱う。CMAF の chunk は
//! `moof` の前に `emsg` を置いて時刻付きのイベントを運ぶ。moq-codec は `shiguredo_mp4` に
//! 依存しないため、box header (size と type) を含む完全なバイト列を自前で扱う。
//!
//! version 0 は `presentation_time_delta` (基準時刻からの相対値、32 bit) を、
//! version 1 は `presentation_time` (絶対時刻、64 bit) を運ぶ。この 2 つは意味が異なるため、
//! [`EventMessagePresentationTime`] の variant で区別し、その variant が encode する
//! version を決める。どちらの時刻も `timescale` 単位である。
//!
//! 仕様は将来の改訂で変更される可能性がある。

use crate::error::{Error, Result};

/// box header (8 バイト) と FullBox header (4 バイト) の合計長
const BOX_HEADER_AND_FULL_BOX_HEADER_SIZE: usize = 12;
/// version 0 の固定フィールド長
///
/// `timescale` (4) + `presentation_time_delta` (4) + `event_duration` (4) + `id` (4) である。
const VERSION_0_FIXED_FIELDS_SIZE: usize = 16;
/// version 1 の固定フィールド長
///
/// `timescale` (4) + `presentation_time` (8) + `event_duration` (4) + `id` (4) である。
const VERSION_1_FIXED_FIELDS_SIZE: usize = 20;

/// `emsg` の presentation time
///
/// version 0 は `presentation_time_delta` (基準時刻からの相対値、32 bit)、version 1 は
/// `presentation_time` (絶対時刻、64 bit) を運び、どちらも `timescale` 単位である。
/// この列挙型の variant が、そのまま encode する `emsg` の version を決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventMessagePresentationTime {
    /// version 0 の `presentation_time_delta` (timescale 単位)
    Delta(u32),
    /// version 1 の `presentation_time` (timescale 単位の絶対時刻)
    Absolute(u64),
}

/// Event Message Box (`emsg`) の内容
///
/// ISO/IEC 23009-1:2022 の Event Message Box の構文を保持する。完全な box のバイト列は
/// [`Self::encode_box`] で組み立て、[`Self::decode_box`] で解析する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventMessage {
    /// FullBox の flags (24 bit)
    ///
    /// encode では下位 24 bit だけを書く。
    pub flags: u32,
    /// イベントの scheme を識別する URI (NUL 終端の UTF-8)
    pub scheme_id_uri: String,
    /// scheme 内の値を識別する文字列 (NUL 終端の UTF-8)
    pub value: String,
    /// presentation time と event duration の timescale
    pub timescale: u32,
    /// presentation time (version は variant で決まる)
    pub presentation_time: EventMessagePresentationTime,
    /// イベントの長さ (timescale 単位)
    pub event_duration: u32,
    /// イベントを識別する ID
    pub id: u32,
    /// イベントに付随するデータ (box の残り全部)
    pub message_data: Vec<u8>,
}

impl EventMessage {
    /// この box の version
    ///
    /// `presentation_time` が [`EventMessagePresentationTime::Delta`] なら 0、
    /// [`EventMessagePresentationTime::Absolute`] なら 1 である。encode するときの version も
    /// これと同じになる。
    pub const fn version(&self) -> u8 {
        match self.presentation_time {
            EventMessagePresentationTime::Delta(_) => 0,
            EventMessagePresentationTime::Absolute(_) => 1,
        }
    }

    /// box header を含む完全な `emsg` のバイト列を組み立てる
    ///
    /// `presentation_time` が [`EventMessagePresentationTime::Delta`] なら version 0、
    /// [`EventMessagePresentationTime::Absolute`] なら version 1 で書く。box の size は
    /// box header を含む全体のバイト数であり、32 bit に収まらなければエラーになる。
    ///
    /// # Errors
    ///
    /// `scheme_id_uri` または `value` に NUL バイトを含む場合、または box の大きさが 32 bit
    /// に収まらない場合にエラーになる。
    pub fn encode_box(&self) -> Result<Vec<u8>> {
        for (field_name, text) in [
            ("scheme_id_uri", &self.scheme_id_uri),
            ("value", &self.value),
        ] {
            if text.as_bytes().contains(&0) {
                return Err(Error::Other(format!(
                    "the emsg {field_name} MUST NOT contain a NUL byte"
                )));
            }
        }
        let fixed_fields_size = match self.presentation_time {
            EventMessagePresentationTime::Delta(_) => VERSION_0_FIXED_FIELDS_SIZE,
            EventMessagePresentationTime::Absolute(_) => VERSION_1_FIXED_FIELDS_SIZE,
        };
        let scheme_size = self.scheme_id_uri.len().checked_add(1).ok_or_else(|| {
            Error::Other("the emsg scheme_id_uri length exceeds usize::MAX".to_string())
        })?;
        let value_size =
            self.value.len().checked_add(1).ok_or_else(|| {
                Error::Other("the emsg value length exceeds usize::MAX".to_string())
            })?;
        let total = BOX_HEADER_AND_FULL_BOX_HEADER_SIZE
            .checked_add(scheme_size)
            .and_then(|size| size.checked_add(value_size))
            .and_then(|size| size.checked_add(fixed_fields_size))
            .and_then(|size| size.checked_add(self.message_data.len()))
            .ok_or_else(|| Error::Other("the emsg box size exceeds usize::MAX".to_string()))?;
        let total_u32 = u32::try_from(total).map_err(|_| {
            Error::Other(format!(
                "the emsg box size exceeds the 32-bit box size range: {total}"
            ))
        })?;

        let mut bytes = Vec::with_capacity(total);
        // ISO/IEC 14496-12 4.2 (Box): size (32 bit) と type (4CC)
        bytes.extend_from_slice(&total_u32.to_be_bytes());
        bytes.extend_from_slice(b"emsg");
        // FullBox の version と flags (flags は下位 24 bit)
        bytes.push(self.version());
        let flags = self.flags & 0x00FF_FFFF;
        bytes.extend_from_slice(&flags.to_be_bytes()[1..4]);
        // NUL 終端の UTF-8 文字列
        bytes.extend_from_slice(self.scheme_id_uri.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(self.value.as_bytes());
        bytes.push(0);
        // version ごとの固定フィールド
        bytes.extend_from_slice(&self.timescale.to_be_bytes());
        match self.presentation_time {
            EventMessagePresentationTime::Delta(delta) => {
                bytes.extend_from_slice(&delta.to_be_bytes());
            }
            EventMessagePresentationTime::Absolute(presentation_time) => {
                bytes.extend_from_slice(&presentation_time.to_be_bytes());
            }
        }
        bytes.extend_from_slice(&self.event_duration.to_be_bytes());
        bytes.extend_from_slice(&self.id.to_be_bytes());
        bytes.extend_from_slice(&self.message_data);
        debug_assert_eq!(
            bytes.len(),
            total,
            "the encoded emsg length matches its computed size"
        );
        Ok(bytes)
    }

    /// 先頭の `emsg` box 1 個を解析する
    ///
    /// 戻り値は解析した内容と、消費したバイト数 (box の size) である。`input` に後続の
    /// box が続く場合、そのバイト列は消費せず `input[consumed..]` に残る。version 0 と 1 を
    /// 受け付け、version 0 の `presentation_time_delta` は
    /// [`EventMessagePresentationTime::Delta`] に、version 1 の `presentation_time` は
    /// [`EventMessagePresentationTime::Absolute`] に入れる。
    ///
    /// # Errors
    ///
    /// box type が `emsg` でない、box の size が FullBox header より小さい、入力が size
    /// より短い、version が 0 と 1 以外である、文字列の NUL 終端や UTF-8、または version
    /// ごとの固定フィールドが途中で切れている場合にエラーになる。
    pub fn decode_box(input: &[u8]) -> Result<(Self, usize)> {
        if input.len() < 8 {
            return Err(Error::Other(
                "the emsg box is shorter than its box header".to_string(),
            ));
        }
        if &input[4..8] != b"emsg" {
            return Err(Error::Other(format!(
                "the box type is not emsg: {:?}",
                &input[4..8]
            )));
        }
        let size = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);
        let size = usize::try_from(size)
            .map_err(|_| Error::Other("the emsg box size exceeds usize::MAX".to_string()))?;
        if size < BOX_HEADER_AND_FULL_BOX_HEADER_SIZE {
            return Err(Error::Other(format!(
                "the emsg box is shorter than its full box header: size={size}"
            )));
        }
        if input.len() < size {
            return Err(Error::Other(format!(
                "the emsg box is shorter than its size: size={size}, len={}",
                input.len()
            )));
        }
        let version = input[8];
        if version > 1 {
            return Err(Error::Other(format!(
                "unsupported emsg box version: {version}"
            )));
        }
        let flags = u32::from_be_bytes([0, input[9], input[10], input[11]]);
        // box の size が示す範囲だけを payload とする。後続の box のバイト列を文字列の
        // 終端や固定フィールドとして読まない
        let payload = &input[BOX_HEADER_AND_FULL_BOX_HEADER_SIZE..size];
        let mut pos = 0usize;
        let scheme_id_uri = read_nul_terminated_utf8(payload, &mut pos, "scheme_id_uri")?;
        let value = read_nul_terminated_utf8(payload, &mut pos, "value")?;
        let timescale = read_u32(payload, &mut pos, "timescale")?;
        let presentation_time = if version == 0 {
            EventMessagePresentationTime::Delta(read_u32(
                payload,
                &mut pos,
                "presentation_time_delta",
            )?)
        } else {
            EventMessagePresentationTime::Absolute(read_u64(
                payload,
                &mut pos,
                "presentation_time",
            )?)
        };
        let event_duration = read_u32(payload, &mut pos, "event_duration")?;
        let id = read_u32(payload, &mut pos, "id")?;
        let message_data = payload[pos..].to_vec();
        Ok((
            Self {
                flags,
                scheme_id_uri,
                value,
                timescale,
                presentation_time,
                event_duration,
                id,
                message_data,
            },
            size,
        ))
    }
}

/// payload から NUL 終端の UTF-8 文字列を 1 つ読む
///
/// `pos` は読み終えた位置 (NUL の直後) へ進む。NUL が payload の外にある場合は、次の box の
/// バイト列を読まずにエラーにする。
fn read_nul_terminated_utf8(payload: &[u8], pos: &mut usize, field_name: &str) -> Result<String> {
    let remaining = payload.get(*pos..).ok_or_else(|| {
        Error::Other(format!(
            "the emsg {field_name} starts beyond the end of the box: offset={}",
            *pos
        ))
    })?;
    let Some(terminator_offset) = remaining.iter().position(|&byte| byte == 0) else {
        return Err(Error::Other(format!(
            "the emsg {field_name} is not NUL-terminated"
        )));
    };
    let text_end = *pos + terminator_offset;
    let text = std::str::from_utf8(&payload[*pos..text_end])
        .map_err(|e| Error::Other(format!("the emsg {field_name} is not valid UTF-8: {e}")))?;
    *pos = text_end + 1;
    Ok(text.to_string())
}

/// payload から指定した長さのバイト列を読み、`pos` を進める
fn read_bytes<'a>(
    payload: &'a [u8],
    pos: &mut usize,
    len: usize,
    field_name: &str,
) -> Result<&'a [u8]> {
    let end = pos.checked_add(len).ok_or_else(|| {
        Error::Other(format!(
            "the emsg {field_name} offset overflows usize: offset={}",
            *pos
        ))
    })?;
    let bytes = payload.get(*pos..end).ok_or_else(|| {
        Error::Other(format!(
            "the emsg box is truncated before {field_name}: needed {len} bytes at offset {}, payload length is {}",
            *pos,
            payload.len()
        ))
    })?;
    *pos = end;
    Ok(bytes)
}

/// payload から big-endian の `u32` を読む
fn read_u32(payload: &[u8], pos: &mut usize, field_name: &str) -> Result<u32> {
    let bytes = read_bytes(payload, pos, 4, field_name)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// payload から big-endian の `u64` を読む
fn read_u64(payload: &[u8], pos: &mut usize, field_name: &str) -> Result<u64> {
    let bytes = read_bytes(payload, pos, 8, field_name)?;
    Ok(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手で書いた version 0 の `emsg` の固定バイト列
    ///
    /// `scheme_id_uri = "urn:test:s0"`、`value = "v0"`、`timescale = 1000`、
    /// `presentation_time_delta = 250`、`event_duration = 500`、`id = 7`、
    /// `message_data = [0xDE, 0xAD]` を持つ 45 バイトの box である。box size は
    /// 8 (box header) + 4 (FullBox header) + 12 (scheme_id_uri と NUL) + 3 (value と NUL) +
    /// 16 (version 0 の固定フィールド) + 2 (message_data) = 45 である。
    const FIXED_VERSION_0: [u8; 45] = [
        0x00, 0x00, 0x00, 0x2D, // size = 45
        0x65, 0x6D, 0x73, 0x67, // 'emsg'
        0x00, 0x00, 0x00, 0x00, // version = 0, flags = 0
        0x75, 0x72, 0x6E, 0x3A, 0x74, 0x65, 0x73, 0x74, 0x3A, 0x73, 0x30,
        0x00, // "urn:test:s0\0"
        0x76, 0x30, 0x00, // "v0\0"
        0x00, 0x00, 0x03, 0xE8, // timescale = 1000
        0x00, 0x00, 0x00, 0xFA, // presentation_time_delta = 250
        0x00, 0x00, 0x01, 0xF4, // event_duration = 500
        0x00, 0x00, 0x00, 0x07, // id = 7
        0xDE, 0xAD, // message_data
    ];

    /// 手で書いた version 1 の `emsg` の固定バイト列
    ///
    /// `scheme_id_uri = "urn:test:s1"`、`value = ""`、`timescale = 90000`、
    /// `presentation_time = 4_294_967_298`、`event_duration = 3600`、`id = 42`、
    /// `message_data = [1, 2, 3, 4]` を持つ 49 バイトの box である。box size は
    /// 8 (box header) + 4 (FullBox header) + 12 (scheme_id_uri と NUL) + 1 (value と NUL) +
    /// 20 (version 1 の固定フィールド) + 4 (message_data) = 49 である。
    const FIXED_VERSION_1: [u8; 49] = [
        0x00, 0x00, 0x00, 0x31, // size = 49
        0x65, 0x6D, 0x73, 0x67, // 'emsg'
        0x01, 0x00, 0x00, 0x00, // version = 1, flags = 0
        0x75, 0x72, 0x6E, 0x3A, 0x74, 0x65, 0x73, 0x74, 0x3A, 0x73, 0x31,
        0x00, // "urn:test:s1\0"
        0x00, // value = ""
        0x00, 0x01, 0x5F, 0x90, // timescale = 90000
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, // presentation_time = 4_294_967_298
        0x00, 0x00, 0x0E, 0x10, // event_duration = 3600
        0x00, 0x00, 0x00, 0x2A, // id = 42
        0x01, 0x02, 0x03, 0x04, // message_data
    ];

    /// テスト用: 任意の payload を持つ `emsg` box を組み立てる
    fn raw_box(version: u8, payload: &[u8]) -> Vec<u8> {
        let size = BOX_HEADER_AND_FULL_BOX_HEADER_SIZE + payload.len();
        let size = u32::try_from(size).expect("テストの box サイズが 32 bit に収まること");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&size.to_be_bytes());
        bytes.extend_from_slice(b"emsg");
        bytes.push(version);
        bytes.extend_from_slice(&[0, 0, 0]);
        bytes.extend_from_slice(payload);
        bytes
    }

    /// version 0 の固定バイト列を解析し、encode で同じバイト列に戻ること
    ///
    /// version 0 の `presentation_time_delta` は [`EventMessagePresentationTime::Delta`] に
    /// 入り、version は 0 になる。
    #[test]
    fn fixed_version_0_bytes_decode_and_encode() {
        let (message, consumed) =
            EventMessage::decode_box(&FIXED_VERSION_0).expect("version 0 の emsg を解析できること");
        assert_eq!(consumed, 45, "box の size だけを消費すること");
        assert_eq!(
            message.version(),
            0,
            "presentation_time が delta なので version 0 であること"
        );
        assert_eq!(message.flags, 0, "flags を読むこと");
        assert_eq!(
            message.scheme_id_uri, "urn:test:s0",
            "scheme_id_uri を NUL まで読むこと"
        );
        assert_eq!(message.value, "v0", "value を NUL まで読むこと");
        assert_eq!(message.timescale, 1000, "timescale を読むこと");
        assert_eq!(
            message.presentation_time,
            EventMessagePresentationTime::Delta(250),
            "version 0 の presentation_time_delta を読むこと"
        );
        assert_eq!(message.event_duration, 500, "event_duration を読むこと");
        assert_eq!(message.id, 7, "id を読むこと");
        assert_eq!(
            message.message_data,
            vec![0xDE, 0xAD],
            "message_data を残り全部から読むこと"
        );
        assert_eq!(
            message
                .encode_box()
                .expect("version 0 の emsg を組み立てられること"),
            FIXED_VERSION_0,
            "固定バイト列へ同じ内容で戻ること"
        );
    }

    /// version 1 の固定バイト列を解析し、encode で同じバイト列に戻ること
    ///
    /// version 1 の `presentation_time` は [`EventMessagePresentationTime::Absolute`] に入り、
    /// version は 1 になる。value が空でも解析できる。
    #[test]
    fn fixed_version_1_bytes_decode_and_encode() {
        let (message, consumed) =
            EventMessage::decode_box(&FIXED_VERSION_1).expect("version 1 の emsg を解析できること");
        assert_eq!(consumed, 49, "box の size だけを消費すること");
        assert_eq!(
            message.version(),
            1,
            "presentation_time が絶対時刻なので version 1 であること"
        );
        assert_eq!(
            message.scheme_id_uri, "urn:test:s1",
            "scheme_id_uri を読むこと"
        );
        assert_eq!(message.value, "", "空の value を読むこと");
        assert_eq!(message.timescale, 90_000, "timescale を読むこと");
        assert_eq!(
            message.presentation_time,
            EventMessagePresentationTime::Absolute(4_294_967_298),
            "version 1 の 64 bit の presentation_time を読むこと"
        );
        assert_eq!(message.event_duration, 3600, "event_duration を読むこと");
        assert_eq!(message.id, 42, "id を読むこと");
        assert_eq!(
            message.message_data,
            vec![1, 2, 3, 4],
            "message_data を読むこと"
        );
        assert_eq!(
            message
                .encode_box()
                .expect("version 1 の emsg を組み立てられること"),
            FIXED_VERSION_1,
            "固定バイト列へ同じ内容で戻ること"
        );
    }

    /// 2 つの box を連結した入力から先頭だけを解析し、残りを次の解析へ渡せること
    #[test]
    fn two_boxes_decode_first_and_leave_the_second() {
        let mut boxes = Vec::new();
        boxes.extend_from_slice(&FIXED_VERSION_0);
        boxes.extend_from_slice(&FIXED_VERSION_1);

        let (first, consumed) =
            EventMessage::decode_box(&boxes).expect("先頭の emsg を解析できること");
        assert_eq!(
            consumed,
            FIXED_VERSION_0.len(),
            "先頭の box の size だけを消費すること"
        );
        assert_eq!(
            first.scheme_id_uri, "urn:test:s0",
            "先頭の box を解析すること"
        );

        let (second, second_consumed) =
            EventMessage::decode_box(&boxes[consumed..]).expect("2 つ目の emsg を解析できること");
        assert_eq!(
            second_consumed,
            FIXED_VERSION_1.len(),
            "2 つ目の box の size を返すこと"
        );
        assert_eq!(
            second.scheme_id_uri, "urn:test:s1",
            "2 つ目の box を解析すること"
        );
        assert_eq!(
            second.presentation_time,
            EventMessagePresentationTime::Absolute(4_294_967_298),
            "2 つ目の box の絶対時刻を読むこと"
        );
    }

    /// value と message_data が空でも version 0 と 1 の両方を往復できること
    #[test]
    fn empty_value_and_message_data_round_trip() {
        for (presentation_time, expected_version) in [
            (EventMessagePresentationTime::Delta(0), 0),
            (EventMessagePresentationTime::Absolute(0), 1),
        ] {
            let message = EventMessage {
                flags: 0x0012_3456,
                scheme_id_uri: "urn:test:empty".to_string(),
                value: String::new(),
                timescale: 1,
                presentation_time,
                event_duration: 0,
                id: 0,
                message_data: Vec::new(),
            };
            let encoded = message
                .encode_box()
                .expect("空の value と message_data の emsg を組み立てられること");
            assert_eq!(
                encoded[8], expected_version,
                "presentation_time の variant が version を決めること"
            );
            let (decoded, consumed) =
                EventMessage::decode_box(&encoded).expect("組み立てた emsg を解析できること");
            assert_eq!(consumed, encoded.len(), "組み立てた box 全体を消費すること");
            assert_eq!(
                decoded.flags, 0x0012_3456,
                "24 bit の flags を往復できること"
            );
            assert_eq!(decoded.value, "", "空の value を往復できること");
            assert!(
                decoded.message_data.is_empty(),
                "空の message_data を往復できること"
            );
            assert_eq!(decoded, message, "組み立てに使った値へ戻ること");
        }
    }

    /// encode の box size が文字列・固定フィールド・message_data の合計になること
    #[test]
    fn encode_box_size_counts_strings_fields_and_message_data() {
        let mut message = EventMessage {
            flags: 0,
            scheme_id_uri: "a".to_string(),
            value: String::new(),
            timescale: 1,
            presentation_time: EventMessagePresentationTime::Delta(0),
            event_duration: 0,
            id: 0,
            message_data: Vec::new(),
        };
        let version_0 = message
            .encode_box()
            .expect("version 0 の emsg を組み立てられること");
        // 8 (box header) + 4 (FullBox header) + 2 (scheme "a" + NUL) + 1 (value "" + NUL) +
        // 16 (version 0 の固定フィールド) = 31
        assert_eq!(
            version_0.len(),
            31,
            "version 0 の box の大きさが各フィールドの合計になること"
        );
        assert_eq!(
            u32::from_be_bytes([version_0[0], version_0[1], version_0[2], version_0[3]]),
            31,
            "size フィールドが box 全体のバイト数を表すこと"
        );
        assert_eq!(version_0[8], 0, "Delta は version 0 で書くこと");

        message.message_data = vec![0xAA; 10];
        let with_data = message
            .encode_box()
            .expect("message_data 付きの emsg を組み立てられること");
        assert_eq!(
            with_data.len(),
            41,
            "message_data の長さだけ box が大きくなること"
        );
        assert_eq!(
            u32::from_be_bytes([with_data[0], with_data[1], with_data[2], with_data[3]]),
            41,
            "message_data を含めた size を書くこと"
        );

        message.presentation_time = EventMessagePresentationTime::Absolute(0);
        let version_1 = message
            .encode_box()
            .expect("version 1 の emsg を組み立てられること");
        assert_eq!(
            version_1.len(),
            45,
            "version 1 は固定フィールドが 4 バイト長いこと"
        );
        assert_eq!(
            u32::from_be_bytes([version_1[0], version_1[1], version_1[2], version_1[3]]),
            45,
            "version 1 の size も box 全体のバイト数になること"
        );
        assert_eq!(version_1[8], 1, "Absolute は version 1 で書くこと");
    }

    /// UTF-8 の文字列は文字数ではなくバイト数で size を計算すること
    #[test]
    fn utf8_strings_use_their_encoded_byte_length() {
        let message = EventMessage {
            flags: 0,
            scheme_id_uri: "urn:test:日本語".to_string(),
            value: "値".to_string(),
            timescale: 1,
            presentation_time: EventMessagePresentationTime::Delta(0),
            event_duration: 0,
            id: 0,
            message_data: Vec::new(),
        };
        let encoded = message
            .encode_box()
            .expect("UTF-8 の文字列を持つ emsg を組み立てられること");
        let expected_size = BOX_HEADER_AND_FULL_BOX_HEADER_SIZE
            + message.scheme_id_uri.len()
            + 1
            + message.value.len()
            + 1
            + VERSION_0_FIXED_FIELDS_SIZE;
        assert_eq!(
            encoded.len(),
            expected_size,
            "文字数ではなく UTF-8 のバイト数で size を計算すること"
        );
        assert_eq!(
            u32::from_be_bytes([encoded[0], encoded[1], encoded[2], encoded[3]]),
            u32::try_from(expected_size).expect("テストの size が 32 bit に収まること"),
            "size フィールドも UTF-8 のバイト数で計算すること"
        );
        let (decoded, consumed) =
            EventMessage::decode_box(&encoded).expect("UTF-8 の文字列を持つ emsg を解析できること");
        assert_eq!(consumed, expected_size, "box 全体を消費すること");
        assert_eq!(decoded, message, "UTF-8 の文字列をそのまま往復できること");
    }

    /// message_data の NUL や 0xFF を文字列の終端として扱わないこと
    #[test]
    fn binary_message_data_allows_nul_bytes() {
        let message = EventMessage {
            flags: 0,
            scheme_id_uri: "urn:test:binary".to_string(),
            value: "v".to_string(),
            timescale: 1,
            presentation_time: EventMessagePresentationTime::Absolute(0),
            event_duration: 0,
            id: 0,
            message_data: vec![0x00, 0xFF, 0x00, 0x7F],
        };
        let encoded = message
            .encode_box()
            .expect("NUL を含む message_data の emsg を組み立てられること");
        let (decoded, consumed) = EventMessage::decode_box(&encoded)
            .expect("NUL を含む message_data の emsg を解析できること");
        assert_eq!(consumed, encoded.len(), "box 全体を消費すること");
        assert_eq!(
            decoded.message_data, message.message_data,
            "message_data の NUL を文字列の終端として扱わないこと"
        );
        assert_eq!(decoded, message, "message_data をそのまま往復できること");
    }

    /// message_data の長さと version 0/1 の固定フィールドの境界を検証すること
    #[test]
    fn message_data_length_and_fixed_field_boundaries_are_validated() {
        // version 0 の固定フィールドは 43 バイト目までである。size を 43 にすると
        // message_data が空の box として受理される
        let mut empty_message_data = FIXED_VERSION_0[..43].to_vec();
        empty_message_data[0..4].copy_from_slice(&43u32.to_be_bytes());
        let (message, consumed) = EventMessage::decode_box(&empty_message_data)
            .expect("message_data が空の version 0 box を受理すること");
        assert_eq!(consumed, 43, "size 43 の box を消費すること");
        assert!(
            message.message_data.is_empty(),
            "message_data が残り 0 バイトになること"
        );

        // size を 42 にすると id の最後の 1 バイトが欠けて拒否される
        let mut truncated_id = FIXED_VERSION_0[..42].to_vec();
        truncated_id[0..4].copy_from_slice(&42u32.to_be_bytes());
        assert!(
            EventMessage::decode_box(&truncated_id).is_err(),
            "固定フィールドの途中で終わる box を拒否すること"
        );

        // version 1 の固定フィールドは 45 バイト目までである。size を 45 にすると
        // message_data が空の box になる
        let mut version_1_empty_message_data = FIXED_VERSION_1[..45].to_vec();
        version_1_empty_message_data[0..4].copy_from_slice(&45u32.to_be_bytes());
        let (message, consumed) = EventMessage::decode_box(&version_1_empty_message_data)
            .expect("message_data が空の version 1 box を受理すること");
        assert_eq!(consumed, 45, "size 45 の box を消費すること");
        assert!(
            message.message_data.is_empty(),
            "version 1 も残り 0 バイトを message_data とすること"
        );

        // size を 44 にすると version 1 の id の途中で終わる
        let mut version_1_truncated_id = FIXED_VERSION_1[..44].to_vec();
        version_1_truncated_id[0..4].copy_from_slice(&44u32.to_be_bytes());
        assert!(
            EventMessage::decode_box(&version_1_truncated_id).is_err(),
            "version 1 の id の途中で終わる box を拒否すること"
        );

        // 入力が size より 1 バイト短いと拒否する
        assert!(
            EventMessage::decode_box(&FIXED_VERSION_0[..44]).is_err(),
            "入力が size より短い box を拒否すること"
        );

        // size を 46 に広げて入力末尾に 1 バイト足すと、その 1 バイトも message_data になる
        let mut extended = FIXED_VERSION_0.to_vec();
        extended.push(0x99);
        extended[0..4].copy_from_slice(&46u32.to_be_bytes());
        let (message, consumed) =
            EventMessage::decode_box(&extended).expect("size を広げた box を解析できること");
        assert_eq!(consumed, 46, "広げた size を消費すること");
        assert_eq!(
            message.message_data,
            vec![0xDE, 0xAD, 0x99],
            "size の範囲の残り全部を message_data とすること"
        );
    }

    /// 構造に合わない `emsg` を拒否すること
    #[test]
    fn malformed_boxes_are_rejected() {
        // box header (8 バイト) より短い
        assert!(
            EventMessage::decode_box(&[0u8; 7]).is_err(),
            "box header より短い入力を拒否すること"
        );

        // box type が emsg でない
        let mut wrong_type = FIXED_VERSION_0;
        wrong_type[4..8].copy_from_slice(b"free");
        assert!(
            EventMessage::decode_box(&wrong_type).is_err(),
            "box type が emsg でない入力を拒否すること"
        );

        // FullBox header (12 バイト) より小さい size
        let mut short_size = FIXED_VERSION_0;
        short_size[0..4].copy_from_slice(&11u32.to_be_bytes());
        assert!(
            EventMessage::decode_box(&short_size).is_err(),
            "FullBox header より小さい size を拒否すること"
        );

        // size 0 と size 1 は 32 bit の size として扱わない (1 は large size 形式である)
        let mut zero_size = FIXED_VERSION_0;
        zero_size[0..4].copy_from_slice(&0u32.to_be_bytes());
        assert!(
            EventMessage::decode_box(&zero_size).is_err(),
            "size 0 を拒否すること"
        );
        let mut large_size = FIXED_VERSION_0;
        large_size[0..4].copy_from_slice(&1u32.to_be_bytes());
        assert!(
            EventMessage::decode_box(&large_size).is_err(),
            "large size 形式の size 1 を拒否すること"
        );

        // 未知の version
        let mut unknown_version = FIXED_VERSION_0;
        unknown_version[8] = 2;
        let error =
            EventMessage::decode_box(&unknown_version).expect_err("version 2 を拒否すること");
        assert!(
            error.to_string().contains("version"),
            "未知の version として分かるエラーにすること: {error}"
        );

        // scheme_id_uri が NUL 終端されていない。後続に box が続いていても、
        // その box のバイト列を scheme_id_uri の終端として読まない
        let mut missing_nul = raw_box(0, b"urn:test:no-nul");
        missing_nul.extend_from_slice(&FIXED_VERSION_1);
        assert!(
            EventMessage::decode_box(&missing_nul).is_err(),
            "scheme_id_uri の NUL が box 内に無い入力を拒否すること"
        );

        // value が NUL 終端されていない
        assert!(
            EventMessage::decode_box(&raw_box(0, b"urn:test:s0\0value")).is_err(),
            "value の NUL が無い入力を拒否すること"
        );

        // scheme_id_uri が UTF-8 でない
        assert!(
            EventMessage::decode_box(&raw_box(0, &[0xFF, 0x00])).is_err(),
            "scheme_id_uri が不正な UTF-8 の入力を拒否すること"
        );

        // value が UTF-8 でない
        assert!(
            EventMessage::decode_box(&raw_box(0, &[b's', 0x00, 0xC3, 0x28, 0x00])).is_err(),
            "value が不正な UTF-8 の入力を拒否すること"
        );

        // version 0 の固定フィールドが 15 バイトしかない
        let mut v0_truncated = b"s\0v\0".to_vec();
        v0_truncated.extend_from_slice(&[0u8; 15]);
        assert!(
            EventMessage::decode_box(&raw_box(0, &v0_truncated)).is_err(),
            "version 0 の固定フィールドが途中で切れた入力を拒否すること"
        );

        // version 1 の固定フィールドが 19 バイトしかない
        let mut v1_truncated = b"s\0v\0".to_vec();
        v1_truncated.extend_from_slice(&[0u8; 19]);
        assert!(
            EventMessage::decode_box(&raw_box(1, &v1_truncated)).is_err(),
            "version 1 の固定フィールドが途中で切れた入力を拒否すること"
        );
    }

    /// encode は NUL を含む scheme_id_uri / value を組み立てないこと
    #[test]
    fn encode_rejects_nul_in_strings() {
        let base = EventMessage {
            flags: 0,
            scheme_id_uri: "urn:test:nul".to_string(),
            value: "v".to_string(),
            timescale: 1,
            presentation_time: EventMessagePresentationTime::Delta(0),
            event_duration: 0,
            id: 0,
            message_data: Vec::new(),
        };
        let mut scheme_with_nul = base.clone();
        scheme_with_nul.scheme_id_uri = "urn:test:\0".to_string();
        assert!(
            scheme_with_nul.encode_box().is_err(),
            "scheme_id_uri に NUL を含む emsg を組み立てないこと"
        );
        let mut value_with_nul = base;
        value_with_nul.value = "\0".to_string();
        assert!(
            value_with_nul.encode_box().is_err(),
            "value に NUL を含む emsg を組み立てないこと"
        );
    }
}
