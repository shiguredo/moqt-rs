//! LOCMAF Object payload の要素列と locmafHeader の decode 検証
//!
//! draft-einarsson-moq-locmaf-02 §7〜§10 の要素 framing、field の偶奇フレーミング、
//! full header のリスト長の境界検証を扱う。公開型 [`LocmafObject`](super::LocmafObject) の
//! 定義は親モジュールに置き、本モジュールは `decode` と accessor の `impl`、private ヘルパ
//! だけを持つ。外部へは公開しない。

use super::state::full_state_from_fields;
use super::{
    ELEMENT_TYPE_DELTA_HEADER, ELEMENT_TYPE_FULL_HEADER, ELEMENT_TYPE_GEN_BOX,
    ELEMENT_TYPE_RAW_BOXES, FIELD_DELTA_DELETED_LOCMAF_IDS, FIELD_MFHD_SEQUENCE_NUMBER,
    FIELD_MFHD_SEQUENCE_NUMBER_STEP, FIELD_SENC_BYTES_OF_CLEAR_DATA,
    FIELD_SENC_BYTES_OF_PROTECTED_DATA, FIELD_SENC_INITIALIZATION_VECTOR,
    FIELD_SENC_PER_SAMPLE_IV_SIZE, FIELD_SENC_SUBSAMPLE_COUNT, FIELD_TFDT_BASE_MEDIA_DECODE_TIME,
    FIELD_TFHD_DEFAULT_SAMPLE_DURATION, FIELD_TFHD_DEFAULT_SAMPLE_FLAGS,
    FIELD_TFHD_DEFAULT_SAMPLE_SIZE, FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX,
    FIELD_TRUN_FIRST_SAMPLE_FLAGS, FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS,
    FIELD_TRUN_SAMPLE_COUNT, FIELD_TRUN_SAMPLE_DURATIONS, FIELD_TRUN_SAMPLE_FLAGS,
    FIELD_TRUN_SAMPLE_SIZES, FieldValue, Header, HeaderField, LocmafError, LocmafGenBox,
    LocmafHeaderKind, LocmafObject, MAX_GEN_BOX_SIZE, MAX_SAMPLES_PER_CHUNK, MAX_SUBSAMPLE_TOTAL,
    ObjectBody, count_vi64_elements, decode_signed_list, decode_unsigned_list,
    validate_gen_box_payload, zigzag_decode,
};
use crate::varint;
use alloc::vec::Vec;
use bytes::Bytes;
use hashbrown::HashSet;

impl LocmafObject {
    /// LOCMAF Object payload をデコードする
    ///
    /// draft-einarsson-moq-locmaf-02 §7.1 の要素列を解析する。full header のリストは
    /// trunSampleCount から期待要素数を決めて照合してから要素を確保する。delta header の
    /// リスト長は参照状態が決まるため、要素を復号せず wire bytes のまま保持し、
    /// [`LocmafGroupState::apply`](crate::locmaf::LocmafGroupState::apply) で境界してから
    /// 復号する (§10.3, §18)。box_name ごとの ISO BMFF 構造検証は行わない (モジュールの
    /// 境界を参照)。
    ///
    /// この関数は入力を全体コピーしてから検証する。呼び出し側が `Bytes` を所有している
    /// 場合は [`Self::decode_bytes`] を使う。返す Object の `mdat_payload`、rawBoxes、
    /// genBox の payload は、このコピーした割り当てを共有する。長く保持すると元の
    /// 割り当て全体が残るため、小さい payload を長く保持する場合は必要に応じて独立した
    /// 領域へ写すこと。
    ///
    /// # Errors
    ///
    /// - 入力が途中で終わっている: [`LocmafError::UnexpectedEof`]
    /// - 未知の先頭 element_type、rawBoxes が先頭以外、header の欠如:
    ///   [`LocmafError::UnknownElementType`] / [`LocmafError::InvalidElementOrder`] /
    ///   [`LocmafError::UnexpectedEof`]
    /// - rawBoxes の boxes が空: [`LocmafError::RawBoxesEmpty`]
    /// - genBox の box_size が 4 未満、32 bit 超、残りバイト超、uuid の usertype 欠如:
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::BoxSizeOverflow`]
    /// - 同じ field ID の重複: [`LocmafError::DuplicateFieldId`]
    /// - header kind に対して現れてはならない field: [`LocmafError::InvalidHeaderKind`]
    /// - full header の必須 field (ID 14 / ID 10) の欠如:
    ///   [`LocmafError::MissingRequiredField`]
    /// - mfhdSequenceNumber (ID 18) が 32 bit を超える:
    ///   [`LocmafError::InvalidSequenceNumber`]
    /// - full header の field 値が対象の型・範囲に収まらない、リスト長が
    ///   trunSampleCount と一致しない: [`LocmafError::InvalidFieldValue`] /
    ///   [`LocmafError::InvalidListLength`]
    /// - sample 数が実装上の防御的上限 (65,536) を超える:
    ///   [`LocmafError::InvalidSampleCount`]
    pub fn decode(payload: &[u8]) -> Result<Self, LocmafError> {
        Self::decode_bytes(Bytes::copy_from_slice(payload))
    }

    /// `Bytes` を受け取り、payload 全体のコピーを作らずに Object を decode する
    ///
    /// `mdat_payload`、rawBoxes、genBox の payload は入力の `Bytes` の範囲を共有する。
    /// header field の一部 (delta header のリストなど) は `Vec` へ写す。
    /// 入力の `Bytes` の範囲を長く保持すると、元の割り当て全体が残る。小さい payload を
    /// 長く保持する場合は、必要に応じて独立した領域へ写すこと。
    ///
    /// # Errors
    ///
    /// [`Self::decode`] と同じ条件で失敗する。
    pub fn decode_bytes(payload: Bytes) -> Result<Self, LocmafError> {
        let (first_element_type, first_len) =
            varint::decode(&payload).map_err(|_| LocmafError::UnexpectedEof)?;
        if first_element_type == ELEMENT_TYPE_RAW_BOXES {
            // rawBoxes は Object の先頭にだけ現れ、残り全部が boxes である (§9.2)
            let boxes = payload.slice(first_len..);
            validate_raw_boxes(&boxes)?;
            return Ok(Self {
                body: ObjectBody::RawBoxes(boxes),
            });
        }

        let mut gen_boxes = Vec::new();
        let mut pos = 0;
        loop {
            let (element_type, len) =
                varint::decode(&payload[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
            pos += len;
            match element_type {
                ELEMENT_TYPE_GEN_BOX => {
                    gen_boxes.push(parse_gen_box(&payload, &mut pos)?);
                }
                ELEMENT_TYPE_FULL_HEADER | ELEMENT_TYPE_DELTA_HEADER => {
                    let kind = if element_type == ELEMENT_TYPE_FULL_HEADER {
                        LocmafHeaderKind::Full
                    } else {
                        LocmafHeaderKind::Delta
                    };
                    let (properties_length, len) =
                        varint::decode(&payload[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
                    pos += len;
                    let properties_length =
                        varint::checked_len(properties_length, payload.len() - pos)
                            .map_err(|_| LocmafError::UnexpectedEof)?;
                    let block = &payload[pos..pos + properties_length];
                    pos += properties_length;
                    let fields = parse_header_fields(block, kind)?;
                    validate_header_fields(&fields, kind)?;
                    return Ok(Self {
                        body: ObjectBody::Chunk {
                            gen_boxes,
                            header: Header { kind, fields },
                            mdat_payload: payload.slice(pos..),
                        },
                    });
                }
                ELEMENT_TYPE_RAW_BOXES => {
                    // rawBoxes は単独の要素であり、先頭以外には現れない (§9.2)
                    return Err(LocmafError::InvalidElementOrder);
                }
                other => return Err(LocmafError::UnknownElementType(other)),
            }
        }
    }

    /// rawBoxes Object を組み立てる
    ///
    /// `boxes` は 1 つ以上の完全な ISO BMFF box を連結したものでなければならない
    /// (draft-einarsson-moq-locmaf-02 §9.1)。各 box のサイズを検証する。
    /// `boxes` の `Bytes` はそのまま保持する。スライスを渡すと元の割り当て全体が残る。
    ///
    /// # Errors
    ///
    /// - `boxes` が空: [`LocmafError::RawBoxesEmpty`]
    /// - box の size が 8 未満、ISO の size escape (0 / 1)、残りバイト超:
    ///   [`LocmafError::InvalidBoxSize`]
    /// - uuid box が 16 バイトの usertype を持たない: [`LocmafError::InvalidBoxSize`]
    pub fn new_raw_boxes(boxes: impl Into<Bytes>) -> Result<Self, LocmafError> {
        let boxes = boxes.into();
        validate_raw_boxes(&boxes)?;
        Ok(Self {
            body: ObjectBody::RawBoxes(boxes),
        })
    }

    /// rawBoxes Object なら boxes の bytes を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §9.4: rawBoxes の正規形は運ばれた bytes そのものである。
    pub fn raw_boxes(&self) -> Option<&[u8]> {
        match &self.body {
            ObjectBody::RawBoxes(boxes) => Some(boxes),
            ObjectBody::Chunk { .. } => None,
        }
    }

    /// rawBoxes Object の boxes を `Bytes` として返す
    ///
    /// [`Self::raw_boxes`] と同じ内容を、入力の `Bytes` と割り当てを共有したまま
    /// `Bytes` として取り出す。呼び出し側はコピーせずに保持できる。長く保持すると
    /// 元の割り当て全体が残るため、小さい payload を長く保持する場合は必要に応じて
    /// 独立した領域へ写すこと。
    pub fn raw_boxes_bytes(&self) -> Option<&Bytes> {
        match &self.body {
            ObjectBody::RawBoxes(boxes) => Some(boxes),
            ObjectBody::Chunk { .. } => None,
        }
    }

    /// moof を持つ Object の header 種別を返す
    ///
    /// rawBoxes Object の場合は `None` を返す。
    pub fn header_kind(&self) -> Option<LocmafHeaderKind> {
        match &self.body {
            ObjectBody::Chunk { header, .. } => Some(header.kind),
            ObjectBody::RawBoxes(_) => None,
        }
    }

    /// moof より前の genBox 列を返す
    ///
    /// rawBoxes Object の場合は空スライスを返す。
    pub fn gen_boxes(&self) -> &[LocmafGenBox] {
        match &self.body {
            ObjectBody::Chunk { gen_boxes, .. } => gen_boxes,
            ObjectBody::RawBoxes(_) => &[],
        }
    }

    /// mdat の生 payload を返す
    ///
    /// rawBoxes Object の場合は空スライスを返す (§9.2: rawBoxes は mdat を持たない)。
    pub fn mdat_payload(&self) -> &[u8] {
        match &self.body {
            ObjectBody::Chunk { mdat_payload, .. } => mdat_payload,
            ObjectBody::RawBoxes(_) => &[],
        }
    }
}

/// genBox 要素を読み取る
///
/// draft-einarsson-moq-locmaf-02 §8.1: `element_type | box_size | box_name | payload`。
/// box_size は box_name と payload の長さの合計である。
fn parse_gen_box(payload: &Bytes, pos: &mut usize) -> Result<LocmafGenBox, LocmafError> {
    let (box_size, len) =
        varint::decode(&payload[*pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
    *pos += len;
    if box_size < 4 {
        return Err(LocmafError::InvalidBoxSize);
    }
    // 再構成する ISO box の長さ 4 + box_size が 32 bit に収まること (§8.3)
    if box_size > MAX_GEN_BOX_SIZE {
        return Err(LocmafError::BoxSizeOverflow);
    }
    let box_size = varint::checked_len(box_size, payload.len() - *pos)
        .map_err(|_| LocmafError::UnexpectedEof)?;
    let box_name: [u8; 4] = payload[*pos..*pos + 4]
        .try_into()
        .map_err(|_| LocmafError::InvalidBoxSize)?;
    *pos += 4;
    let payload_len = box_size - 4;
    validate_gen_box_payload(&box_name, payload_len)?;
    let box_payload = payload.slice(*pos..*pos + payload_len);
    *pos += payload_len;
    Ok(LocmafGenBox {
        box_name,
        payload: box_payload,
    })
}

/// full header のリスト長を決める境界
///
/// draft-einarsson-moq-locmaf-02 §10.3 / §18: リストの要素数は trunSampleCount と
/// sencSubsampleCount の合計から決まる。リストの要素を確保する前にこの境界へ照合する。
struct FullHeaderListBounds {
    /// trunSampleSizes (ID 1) の要素数 (n == 0 のときは 0)
    sample_sizes: usize,
    /// trunSampleDurations (3)、trunSampleCompositionTimeOffsets (5)、
    /// trunSampleFlags (7)、sencSubsampleCount (11) の要素数
    per_sample: usize,
    /// sencBytesOfClearData (13)、sencBytesOfProtectedData (15) の要素数
    subsample_total: usize,
}

/// full header の property block からリスト長の境界を求める
///
/// field の framing と重複・種別制約だけを検証し、リストの要素は確保しない。
/// trunSampleCount (ID 14) と sencSubsampleCount (ID 11) の値から、各リストの
/// 期待要素数を決める (§10.3, §11.2, §18)。
fn full_header_list_bounds(block: &[u8]) -> Result<FullHeaderListBounds, LocmafError> {
    let mut seen = HashSet::new();
    let mut pos = 0usize;
    let mut sample_count_raw = None;
    let mut sample_sizes_present = false;
    let mut subsample_count = None;
    while pos < block.len() {
        let (id, len) = varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        if !seen.insert(id) {
            return Err(LocmafError::DuplicateFieldId(id));
        }
        // full header の種別制約 (§7.3, §10.1)
        if id == FIELD_MFHD_SEQUENCE_NUMBER_STEP || id == FIELD_DELTA_DELETED_LOCMAF_IDS {
            return Err(LocmafError::InvalidHeaderKind(id));
        }
        if id % 2 == 0 {
            let (raw, len) =
                varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
            pos += len;
            if id == FIELD_TRUN_SAMPLE_COUNT {
                sample_count_raw = Some(raw);
            }
            continue;
        }
        let (byte_length, len) =
            varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        let byte_length = varint::checked_len(byte_length, block.len() - pos)
            .map_err(|_| LocmafError::UnexpectedEof)?;
        let bytes = &block[pos..pos + byte_length];
        pos += byte_length;
        match id {
            FIELD_TRUN_SAMPLE_SIZES => sample_sizes_present = true,
            FIELD_SENC_SUBSAMPLE_COUNT => subsample_count = Some(bytes),
            _ => {}
        }
    }
    let sample_count_raw =
        sample_count_raw.ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
    let sample_count = u32::try_from(sample_count_raw)
        .map_err(|_| LocmafError::InvalidFieldValue(FIELD_TRUN_SAMPLE_COUNT))?;
    if sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }
    let n = sample_count as usize;
    if n == 0 && sample_sizes_present {
        // n == 0 では ID 1 自体が malformed である (§10.3, §11.2)
        return Err(LocmafError::InvalidListLength);
    }
    let mut subsample_total = 0u64;
    if let Some(bytes) = subsample_count {
        let mut rest = bytes;
        let mut count = 0usize;
        while !rest.is_empty() {
            let (raw, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
            let value = u16::try_from(raw)
                .map_err(|_| LocmafError::InvalidFieldValue(FIELD_SENC_SUBSAMPLE_COUNT))?;
            subsample_total = subsample_total.saturating_add(u64::from(value));
            count += 1;
            rest = &rest[len..];
        }
        if count != n {
            return Err(LocmafError::InvalidListLength);
        }
    }
    if subsample_total > MAX_SUBSAMPLE_TOTAL as u64 {
        // 1 sample あたり 42 個を超える場合、aux_size が 8 bit に収まらない (§15.8)
        return Err(LocmafError::InvalidCenc);
    }
    Ok(FullHeaderListBounds {
        sample_sizes: if n == 0 { 0 } else { n - 1 },
        per_sample: n,
        subsample_total: subsample_total as usize,
    })
}

/// full header のリスト field の期待要素数を返す
fn expected_full_list_len(id: u64, bounds: &FullHeaderListBounds) -> Option<usize> {
    match id {
        FIELD_TRUN_SAMPLE_SIZES => Some(bounds.sample_sizes),
        FIELD_TRUN_SAMPLE_DURATIONS
        | FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS
        | FIELD_TRUN_SAMPLE_FLAGS
        | FIELD_SENC_SUBSAMPLE_COUNT => Some(bounds.per_sample),
        FIELD_SENC_BYTES_OF_CLEAR_DATA | FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
            Some(bounds.subsample_total)
        }
        _ => None,
    }
}

/// full header のリスト要素の幅を、要素を確保せずに検証する
///
/// full_state_from_fields の型変換と同じ幅を、リスト長の検証より先に確かめる。
fn validate_full_list_values(id: u64, bytes: &[u8]) -> Result<(), LocmafError> {
    let mut rest = bytes;
    while !rest.is_empty() {
        let (raw, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
        rest = &rest[len..];
        let valid = match id {
            FIELD_TRUN_SAMPLE_SIZES
            | FIELD_TRUN_SAMPLE_DURATIONS
            | FIELD_TRUN_SAMPLE_FLAGS
            | FIELD_SENC_BYTES_OF_PROTECTED_DATA => u32::try_from(raw).is_ok(),
            FIELD_SENC_SUBSAMPLE_COUNT | FIELD_SENC_BYTES_OF_CLEAR_DATA => {
                u16::try_from(raw).is_ok()
            }
            FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => i32::try_from(zigzag_decode(raw)).is_ok(),
            _ => true,
        };
        if !valid {
            return Err(LocmafError::InvalidFieldValue(id));
        }
    }
    Ok(())
}

/// property block を解析する
///
/// draft-einarsson-moq-locmaf-02 §7.3: field ID の偶奇で値の framing が決まる。未知の
/// field ID は framing に従って読み飛ばし、保持しない。同じ field ID の重複は拒否する。
/// full / delta の種別に対して現れてはならない field ID も拒否する。
///
/// full header のリストは trunSampleCount から決まる期待要素数を先に照合してから
/// 確保する (§10.3, §18)。delta header のリストは参照状態が必要なため、要素を
/// 復号せず wire bytes のまま保持し、
/// [`LocmafGroupState::apply`](crate::locmaf::LocmafGroupState::apply) で境界してから
/// 復号する。
fn parse_header_fields(
    block: &[u8],
    kind: LocmafHeaderKind,
) -> Result<Vec<HeaderField>, LocmafError> {
    // full header は trunSampleCount が同じ block にあるため、リストの要素を
    // 確保する前に境界を決められる (§10.3, §18)
    let full_bounds = match kind {
        LocmafHeaderKind::Full => Some(full_header_list_bounds(block)?),
        LocmafHeaderKind::Delta => None,
    };
    let mut fields = Vec::new();
    let mut seen = HashSet::new();
    let mut pos = 0;
    while pos < block.len() {
        let (id, len) = varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        if !seen.insert(id) {
            return Err(LocmafError::DuplicateFieldId(id));
        }
        // full / delta の種別制約 (§7.3, §10.1)
        match kind {
            LocmafHeaderKind::Full
                if id == FIELD_MFHD_SEQUENCE_NUMBER_STEP
                    || id == FIELD_DELTA_DELETED_LOCMAF_IDS =>
            {
                return Err(LocmafError::InvalidHeaderKind(id));
            }
            LocmafHeaderKind::Delta
                if id == FIELD_TFDT_BASE_MEDIA_DECODE_TIME || id == FIELD_MFHD_SEQUENCE_NUMBER =>
            {
                return Err(LocmafError::InvalidHeaderKind(id));
            }
            _ => {}
        }
        if id % 2 == 0 {
            let (raw, len) =
                varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
            pos += len;
            if !is_known_even_field(id) {
                // 未知の偶数 ID はスカラー 1 個として読み飛ばす (§7.3)
                continue;
            }
            let value = match kind {
                LocmafHeaderKind::Full => FieldValue::Scalar(raw),
                LocmafHeaderKind::Delta => FieldValue::SignedScalar(zigzag_decode(raw)),
            };
            fields.push(HeaderField { id, value });
            continue;
        }

        let (byte_length, len) =
            varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        let byte_length = varint::checked_len(byte_length, block.len() - pos)
            .map_err(|_| LocmafError::UnexpectedEof)?;
        let bytes = &block[pos..pos + byte_length];
        pos += byte_length;
        if !is_known_odd_field(id) {
            // 未知の奇数 ID は長さ付きバイト列として読み飛ばす (§7.3)
            continue;
        }
        let value = match (kind, id) {
            (_, FIELD_SENC_INITIALIZATION_VECTOR) => FieldValue::Bytes(bytes.to_vec()),
            (LocmafHeaderKind::Full, _) => {
                // full_state_from_fields と同じ幅の検証を、リスト長の検証より先に
                // 行う (要素を確保せずに走査する)
                validate_full_list_values(id, bytes)?;
                let expected = full_bounds
                    .as_ref()
                    .and_then(|bounds| expected_full_list_len(id, bounds))
                    .ok_or(LocmafError::InvalidFieldValue(id))?;
                if count_vi64_elements(bytes)? != expected {
                    return Err(LocmafError::InvalidListLength);
                }
                match id {
                    // ID 5 は full / delta のどちらでも zigzag vi64 (§7.3)
                    FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
                        FieldValue::SignedList(decode_signed_list(bytes)?)
                    }
                    // それ以外の既知リストは full では絶対値 (§7.3)
                    _ => FieldValue::UnsignedList(decode_unsigned_list(bytes)?),
                }
            }
            (LocmafHeaderKind::Delta, FIELD_DELTA_DELETED_LOCMAF_IDS) => {
                // ID 27 の要素は zigzag ではない符号なし vi64 (§10.5)
                FieldValue::UnsignedListBytes(bytes.to_vec())
            }
            // delta header のリストは参照状態の trunSampleCount で長さを決めるまで
            // 復号しない (§10.3, §18)
            (LocmafHeaderKind::Delta, _) => FieldValue::SignedListBytes(bytes.to_vec()),
        };
        fields.push(HeaderField { id, value });
    }
    // 正規形は ID 昇順である (§15.9)。decode でも昇順に整えておく。
    fields.sort_by_key(|field| field.id);
    Ok(fields)
}

/// 本実装が解釈する偶数 ID の field か
fn is_known_even_field(id: u64) -> bool {
    matches!(
        id,
        FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX
            | FIELD_TFHD_DEFAULT_SAMPLE_DURATION
            | FIELD_TFHD_DEFAULT_SAMPLE_SIZE
            | FIELD_TFHD_DEFAULT_SAMPLE_FLAGS
            | FIELD_TFDT_BASE_MEDIA_DECODE_TIME
            | FIELD_TRUN_FIRST_SAMPLE_FLAGS
            | FIELD_TRUN_SAMPLE_COUNT
            | FIELD_SENC_PER_SAMPLE_IV_SIZE
            | FIELD_MFHD_SEQUENCE_NUMBER
            | FIELD_MFHD_SEQUENCE_NUMBER_STEP
    )
}

/// 本実装が解釈する奇数 ID の field か
fn is_known_odd_field(id: u64) -> bool {
    matches!(
        id,
        FIELD_TRUN_SAMPLE_SIZES
            | FIELD_TRUN_SAMPLE_DURATIONS
            | FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS
            | FIELD_TRUN_SAMPLE_FLAGS
            | FIELD_SENC_INITIALIZATION_VECTOR
            | FIELD_SENC_SUBSAMPLE_COUNT
            | FIELD_SENC_BYTES_OF_CLEAR_DATA
            | FIELD_SENC_BYTES_OF_PROTECTED_DATA
            | FIELD_DELTA_DELETED_LOCMAF_IDS
    )
}

/// 解析した header field を kind に応じて検証する
///
/// full header は必須 field とリスト長を含めて完全に検証できる。delta header は参照状態が
/// 無いとリスト長を決められないため、ここでは値の型だけを確認する。
fn validate_header_fields(
    fields: &[HeaderField],
    kind: LocmafHeaderKind,
) -> Result<(), LocmafError> {
    match kind {
        LocmafHeaderKind::Full => {
            // full header の必須 field (ID 14, ID 10) とリスト長を検証する
            full_state_from_fields(fields)?;
            Ok(())
        }
        LocmafHeaderKind::Delta => {
            for field in fields {
                let expected = match field.id {
                    FIELD_SENC_INITIALIZATION_VECTOR => matches!(field.value, FieldValue::Bytes(_)),
                    FIELD_DELTA_DELETED_LOCMAF_IDS => {
                        matches!(field.value, FieldValue::UnsignedListBytes(_))
                    }
                    id if id % 2 == 0 => matches!(field.value, FieldValue::SignedScalar(_)),
                    _ => matches!(field.value, FieldValue::SignedListBytes(_)),
                };
                if !expected {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
            }
            Ok(())
        }
    }
}

/// rawBoxes の boxes が完全な ISO BMFF box の列か検証する
///
/// draft-einarsson-moq-locmaf-02 §9.1 / §18: 各 box の size は 8 以上で、ISO の size escape
/// (0 = ファイル末尾まで、1 = 64 bit largesize) を使わず、サイズの合計が boxes の長さと
/// ちょうど一致しなければならない。
pub(super) fn validate_raw_boxes(boxes: &[u8]) -> Result<(), LocmafError> {
    if boxes.is_empty() {
        return Err(LocmafError::RawBoxesEmpty);
    }
    let mut pos = 0;
    while pos < boxes.len() {
        if boxes.len() - pos < 8 {
            return Err(LocmafError::InvalidBoxSize);
        }
        let size = u32::from_be_bytes(
            boxes[pos..pos + 4]
                .try_into()
                .map_err(|_| LocmafError::InvalidBoxSize)?,
        );
        if size == 0 || size == 1 {
            return Err(LocmafError::InvalidBoxSize);
        }
        let size = size as usize;
        if size < 8 || size > boxes.len() - pos {
            return Err(LocmafError::InvalidBoxSize);
        }
        let box_name: [u8; 4] = boxes[pos + 4..pos + 8]
            .try_into()
            .map_err(|_| LocmafError::InvalidBoxSize)?;
        // uuid box は box header 8 バイト + usertype 16 バイトを最低限持つ
        // (§9.1, §18, ISO/IEC 14496-12 の uuid box)
        if &box_name == b"uuid" && size < 24 {
            return Err(LocmafError::InvalidBoxSize);
        }
        pos += size;
    }
    Ok(())
}
