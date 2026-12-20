//! LOCMAF Object と full / delta header の encode
//!
//! draft-einarsson-moq-locmaf-02 §7〜§12, §15.9 の field 列と要素列を書き出す。
//! 公開型の定義は親モジュールに置き、本モジュールは `LocmafObject` / `LocmafGroupState` の
//! encode の `impl` と private ヘルパだけを持つ。外部へは公開しない。

use super::object::validate_raw_boxes;
use super::reconstruct::validate_chunk;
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
    FIELD_TRUN_SAMPLE_SIZES, FieldValue, Header, HeaderField, LocmafChunk, LocmafError,
    LocmafGenBox, LocmafGroupState, LocmafHeaderKind, LocmafObject, LocmafTrackDefaults,
    ObjectBody, StateFields, zigzag_decode, zigzag_encode,
};
use crate::varint;
use alloc::vec::Vec;

impl LocmafObject {
    /// LOCMAF Object payload をエンコードする
    ///
    /// rawBoxes Object は [`ELEMENT_TYPE_RAW_BOXES`] と boxes の bytes をそのまま書き出す
    /// (§9.4)。moof を持つ Object は genBox 列、locmafHeader、mdat payload の順に書き出す。
    /// property block の field ID は昇順、vi64 は最短形になる (§15.9)。
    ///
    /// [`LocmafObject::decode`] で解釈しなかった未知の field ID は出力に含まれない。
    /// field ID の昇順化、`properties_length` と vi64 の最短形への再計算も行うため、
    /// decode した Object を encode した bytes は入力と一致しないことがある。
    ///
    /// # Errors
    ///
    /// - rawBoxes の boxes が不正: [`LocmafError::RawBoxesEmpty`] /
    ///   [`LocmafError::InvalidBoxSize`]
    /// - genBox の box_size が 32 bit を超える、再構成した box のサイズが 32 bit を超える:
    ///   [`LocmafError::BoxSizeOverflow`]
    /// - header kind に対して現れてはならない field、field ID と値の種類の不一致:
    ///   [`LocmafError::InvalidHeaderKind`] / [`LocmafError::InvalidFieldValue`]
    pub fn encode(&self) -> Result<Vec<u8>, LocmafError> {
        let mut buf = Vec::new();
        match &self.body {
            ObjectBody::RawBoxes(boxes) => {
                validate_raw_boxes(boxes)?;
                varint::encode(ELEMENT_TYPE_RAW_BOXES, &mut buf);
                buf.extend_from_slice(boxes);
            }
            ObjectBody::Chunk {
                gen_boxes,
                header,
                mdat_payload,
            } => {
                for gen_box in gen_boxes {
                    encode_gen_box(gen_box, &mut buf)?;
                }
                encode_header(header, &mut buf)?;
                buf.extend_from_slice(mdat_payload);
            }
        }
        Ok(buf)
    }
}

/// genBox 要素を書き出す
fn encode_gen_box(gen_box: &LocmafGenBox, buf: &mut Vec<u8>) -> Result<(), LocmafError> {
    // 上限・uuid usertype・payload 長の検証を 1 箇所に集約する
    gen_box.reconstructed_len()?;
    let box_size = 4u64
        .checked_add(gen_box.payload.len() as u64)
        .ok_or(LocmafError::BoxSizeOverflow)?;
    varint::encode(ELEMENT_TYPE_GEN_BOX, buf);
    varint::encode(box_size, buf);
    buf.extend_from_slice(&gen_box.box_name);
    buf.extend_from_slice(&gen_box.payload);
    Ok(())
}

/// locmafHeader 要素を書き出す
fn encode_header(header: &Header, buf: &mut Vec<u8>) -> Result<(), LocmafError> {
    let element_type = match header.kind {
        LocmafHeaderKind::Full => ELEMENT_TYPE_FULL_HEADER,
        LocmafHeaderKind::Delta => ELEMENT_TYPE_DELTA_HEADER,
    };
    varint::encode(element_type, buf);

    // 正規形は field ID の昇順である (§15.9)
    let mut fields: Vec<&HeaderField> = header.fields.iter().collect();
    fields.sort_by_key(|field| field.id);

    let mut block = Vec::new();
    for field in fields {
        // full / delta の種別制約 (§7.3)
        match header.kind {
            LocmafHeaderKind::Full
                if field.id == FIELD_MFHD_SEQUENCE_NUMBER_STEP
                    || field.id == FIELD_DELTA_DELETED_LOCMAF_IDS =>
            {
                return Err(LocmafError::InvalidHeaderKind(field.id));
            }
            LocmafHeaderKind::Delta
                if field.id == FIELD_TFDT_BASE_MEDIA_DECODE_TIME
                    || field.id == FIELD_MFHD_SEQUENCE_NUMBER =>
            {
                return Err(LocmafError::InvalidHeaderKind(field.id));
            }
            _ => {}
        }
        varint::encode(field.id, &mut block);
        if field.id % 2 == 0 {
            let value = match (header.kind, &field.value) {
                (LocmafHeaderKind::Full, FieldValue::Scalar(value)) => *value,
                (LocmafHeaderKind::Delta, FieldValue::SignedScalar(value)) => zigzag_encode(*value),
                _ => return Err(LocmafError::InvalidFieldValue(field.id)),
            };
            varint::encode(value, &mut block);
            continue;
        }
        let (length, bytes) = match &field.value {
            FieldValue::Bytes(bytes) => {
                if field.id != FIELD_SENC_INITIALIZATION_VECTOR {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                let mut encoded = Vec::new();
                encoded.extend_from_slice(bytes);
                (encoded.len(), encoded)
            }
            FieldValue::UnsignedList(values) => {
                if field.id == FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                let mut encoded = Vec::new();
                for value in values {
                    varint::encode(*value, &mut encoded);
                }
                (encoded.len(), encoded)
            }
            FieldValue::SignedList(values) => {
                if field.id == FIELD_SENC_INITIALIZATION_VECTOR {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                let mut encoded = Vec::new();
                for value in values {
                    varint::encode(zigzag_encode(*value), &mut encoded);
                }
                (encoded.len(), encoded)
            }
            FieldValue::UnsignedListBytes(bytes) => {
                if field.id != FIELD_DELTA_DELETED_LOCMAF_IDS
                    || header.kind != LocmafHeaderKind::Delta
                {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                // 非最小の vi64 を最短形へ正規化して書き直す
                let mut encoded = Vec::new();
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let (value, len) =
                        varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
                    varint::encode(value, &mut encoded);
                    rest = &rest[len..];
                }
                (encoded.len(), encoded)
            }
            FieldValue::SignedListBytes(bytes) => {
                if field.id == FIELD_SENC_INITIALIZATION_VECTOR
                    || header.kind != LocmafHeaderKind::Delta
                {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                // 非最小の vi64 を最短形へ正規化して書き直す
                let mut encoded = Vec::new();
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let (raw, len) =
                        varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
                    varint::encode(zigzag_encode(zigzag_decode(raw)), &mut encoded);
                    rest = &rest[len..];
                }
                (encoded.len(), encoded)
            }
            FieldValue::Scalar(_) | FieldValue::SignedScalar(_) => {
                return Err(LocmafError::InvalidFieldValue(field.id));
            }
        };
        varint::encode(length as u64, &mut block);
        block.extend_from_slice(&bytes);
    }

    varint::encode(block.len() as u64, buf);
    buf.extend_from_slice(&block);
    Ok(())
}

impl LocmafGroupState {
    /// effective 値の chunk から full header の Object を組み立てる
    ///
    /// draft-einarsson-moq-locmaf-02 §11.1 の emission rule に従って必要最小限の field を
    /// 出し、参照状態をこの chunk で置き換える。group の先頭、rawBoxes の直後、timeline の
    /// 不連続では呼び出し側が本メソッドを選ぶ (§7.1, §12.2)。
    ///
    /// # Errors
    ///
    /// - chunk のフィールドが相互に矛盾する、sample size の合計が mdat payload と
    ///   一致しない、sample 数が実装上限を超える: [`LocmafError::InvalidSampleSize`] /
    ///   [`LocmafError::InvalidSampleCount`] / [`LocmafError::ChunkMismatch`]
    /// - CENC の幅や合計が範囲外、protected track で per-sample IV が必要なのに CENC
    ///   情報が無い: [`LocmafError::InvalidCenc`]
    /// - 再構成対象の CENC field が保護されていない track にある:
    ///   [`LocmafError::CencOnUnprotectedTrack`]
    /// - genBox のサイズが不正、box または mdat が 32 bit のサイズに収まらない:
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::BoxSizeOverflow`] /
    ///   [`LocmafError::MdatTooLarge`]
    pub fn encode_full(&mut self, chunk: &LocmafChunk) -> Result<LocmafObject, LocmafError> {
        validate_chunk(chunk, &self.track_defaults)?;
        let fields = canonical_full_fields(chunk, &self.track_defaults)?;
        let full = full_state_from_fields(&fields)?;
        let header = Header {
            kind: LocmafHeaderKind::Full,
            fields,
        };
        self.reference = Some(full.fields);
        self.sequence_number = chunk.sequence_number;
        self.step = 0;
        self.base_media_decode_time = chunk.base_media_decode_time;
        self.previous_durations = chunk.sample_durations.clone();
        Ok(LocmafObject {
            body: ObjectBody::Chunk {
                gen_boxes: chunk.gen_boxes.clone(),
                header,
                mdat_payload: chunk.mdat_payload.clone(),
            },
        })
    }

    /// effective 値の chunk から delta header の Object を組み立てる
    ///
    /// draft-einarsson-moq-locmaf-02 §12 / §15.9: 参照状態から変わった field だけを出し、
    /// 参照状態から消えた field は `deltaDeletedLocmafIDs` で削除する。
    ///
    /// # Errors
    ///
    /// - 参照状態が無い: [`LocmafError::DeltaWithoutReference`]
    /// - chunk の BMDT が §12.2 の導出値と一致しない (full header を使うべき):
    ///   [`LocmafError::ChunkMismatch`]
    /// - chunk のフィールドが相互に矛盾する、sample 数が実装上限を超える:
    ///   [`LocmafError::InvalidSampleSize`] / [`LocmafError::InvalidSampleCount`]
    /// - CENC の幅や合計が範囲外、protected track で per-sample IV が必要なのに CENC
    ///   情報が無い: [`LocmafError::InvalidCenc`]
    /// - 再構成対象の CENC field が保護されていない track にある:
    ///   [`LocmafError::CencOnUnprotectedTrack`]
    /// - genBox のサイズが不正、box または mdat が 32 bit のサイズに収まらない:
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::BoxSizeOverflow`] /
    ///   [`LocmafError::MdatTooLarge`]
    pub fn encode_delta(&mut self, chunk: &LocmafChunk) -> Result<LocmafObject, LocmafError> {
        validate_chunk(chunk, &self.track_defaults)?;
        let old = self
            .reference
            .clone()
            .ok_or(LocmafError::DeltaWithoutReference)?;
        let fields = canonical_full_fields(chunk, &self.track_defaults)?;
        let new = full_state_from_fields(&fields)?.fields;
        // draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
        // duration の合計から導出される。ずれた chunk は full header で出す MUST があるため、
        // delta として受け付けない。
        let mut duration_sum = 0u64;
        for duration in &self.previous_durations {
            duration_sum = duration_sum
                .checked_add(*duration as u64)
                .ok_or(LocmafError::ChunkMismatch)?;
        }
        let derived_decode_time = self
            .base_media_decode_time
            .checked_add(duration_sum)
            .ok_or(LocmafError::ChunkMismatch)?;
        if derived_decode_time != chunk.base_media_decode_time {
            return Err(LocmafError::ChunkMismatch);
        }
        // draft-einarsson-moq-locmaf-02 §12.3: sequence number の差を step にする
        let step = chunk.sequence_number.wrapping_sub(self.sequence_number) as i32;
        let delta_fields = delta_fields_from_states(&old, &new, step, self.step);
        let header = Header {
            kind: LocmafHeaderKind::Delta,
            fields: delta_fields,
        };
        self.reference = Some(new);
        self.sequence_number = chunk.sequence_number;
        self.step = step;
        self.base_media_decode_time = chunk.base_media_decode_time;
        self.previous_durations = chunk.sample_durations.clone();
        Ok(LocmafObject {
            body: ObjectBody::Chunk {
                gen_boxes: chunk.gen_boxes.clone(),
                header,
                mdat_payload: chunk.mdat_payload.clone(),
            },
        })
    }
}

/// full header の canonical な field 列を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §11.1 の emission rule を実装する。effective 値から
/// 必要最小限の field を出し、field ID の昇順に並べる (§15.9)。
///
/// 呼び出し側が [`validate_chunk`] を通した chunk を渡す前提である。encoder の入口で
/// 1 回だけ検証する。
fn canonical_full_fields(
    chunk: &LocmafChunk,
    track_defaults: &LocmafTrackDefaults,
) -> Result<Vec<HeaderField>, LocmafError> {
    let n = chunk.sample_count as usize;
    let trex = &track_defaults.trex;
    let mut fields = Vec::new();

    // §11.1: trunSampleCount と tfdtBaseMediaDecodeTime は必ず出す
    push_scalar_field(
        &mut fields,
        FIELD_TRUN_SAMPLE_COUNT,
        chunk.sample_count as u64,
    );
    push_scalar_field(
        &mut fields,
        FIELD_TFDT_BASE_MEDIA_DECODE_TIME,
        chunk.base_media_decode_time,
    );
    // §11.1: sequence number は 0 でなければ出す
    if chunk.sequence_number != 0 {
        push_scalar_field(
            &mut fields,
            FIELD_MFHD_SEQUENCE_NUMBER,
            chunk.sequence_number as u64,
        );
    }
    // §11.1: sample description index は trex の既定値と異なるときだけ出す。
    // n == 0 でも effective 値として表現するが、§15.6 の「n == 0 では optional tfhd
    // default を出さない」に従い、再構成の tfhd には出さない (§15.4 との解釈)。
    if chunk.sample_description_index != trex.default_sample_description_index {
        push_scalar_field(
            &mut fields,
            FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX,
            chunk.sample_description_index as u64,
        );
    }

    if n > 0 {
        // §11.1: duration は全て同じなら tfhd の既定値、違えば per-sample リスト
        let uniform_duration = chunk
            .sample_durations
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
        if uniform_duration {
            let duration = chunk.sample_durations[0];
            if duration != trex.default_sample_duration {
                push_scalar_field(
                    &mut fields,
                    FIELD_TFHD_DEFAULT_SAMPLE_DURATION,
                    duration as u64,
                );
            }
        } else {
            push_unsigned_list_field(
                &mut fields,
                FIELD_TRUN_SAMPLE_DURATIONS,
                chunk.sample_durations.iter().map(|value| *value as u64),
            );
        }

        // §11.1 / §11.2: size は n > 1 のときだけ field を持つ
        if n > 1 {
            let uniform_size = chunk.sample_sizes.windows(2).all(|pair| pair[0] == pair[1]);
            if uniform_size {
                let size = chunk.sample_sizes[0];
                if size != trex.default_sample_size {
                    push_scalar_field(&mut fields, FIELD_TFHD_DEFAULT_SAMPLE_SIZE, size as u64);
                }
            } else {
                // 最後の sample size は mdat payload 長から導出するため n-1 個を運ぶ
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_TRUN_SAMPLE_SIZES,
                    chunk.sample_sizes[..n - 1]
                        .iter()
                        .map(|value| *value as u64),
                );
            }
        }

        // §11.1: flags は全 sample 同一、または先頭だけ異なる形に集約する
        let uniform_flags = chunk.sample_flags.windows(2).all(|pair| pair[0] == pair[1]);
        if uniform_flags {
            if chunk.sample_flags[0] != trex.default_sample_flags {
                push_scalar_field(
                    &mut fields,
                    FIELD_TFHD_DEFAULT_SAMPLE_FLAGS,
                    chunk.sample_flags[0] as u64,
                );
            }
        } else if n > 1
            && chunk.sample_flags[0] != chunk.sample_flags[1]
            && chunk.sample_flags[1..]
                .windows(2)
                .all(|pair| pair[0] == pair[1])
        {
            push_scalar_field(
                &mut fields,
                FIELD_TRUN_FIRST_SAMPLE_FLAGS,
                chunk.sample_flags[0] as u64,
            );
            if chunk.sample_flags[1] != trex.default_sample_flags {
                push_scalar_field(
                    &mut fields,
                    FIELD_TFHD_DEFAULT_SAMPLE_FLAGS,
                    chunk.sample_flags[1] as u64,
                );
            }
        } else {
            push_unsigned_list_field(
                &mut fields,
                FIELD_TRUN_SAMPLE_FLAGS,
                chunk.sample_flags.iter().map(|value| *value as u64),
            );
        }

        // §11.1: composition time offset は 0 でないものがあるときだけ出す
        if chunk
            .composition_time_offsets
            .iter()
            .any(|offset| *offset != 0)
        {
            fields.push(HeaderField {
                id: FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS,
                value: FieldValue::SignedList(
                    chunk
                        .composition_time_offsets
                        .iter()
                        .map(|value| *value as i64)
                        .collect(),
                ),
            });
        }

        // §11.1: CENC は senc が存在するときだけ field を出す
        if let Some(cenc) = &chunk.cenc {
            let tenc = track_defaults.protected_tenc()?;
            if cenc.per_sample_iv_size != tenc.default_per_sample_iv_size {
                push_scalar_field(
                    &mut fields,
                    FIELD_SENC_PER_SAMPLE_IV_SIZE,
                    cenc.per_sample_iv_size as u64,
                );
            }
            if cenc.per_sample_iv_size > 0 {
                fields.push(HeaderField {
                    id: FIELD_SENC_INITIALIZATION_VECTOR,
                    value: FieldValue::Bytes(cenc.initialization_vectors.clone()),
                });
            }
            if let Some(map) = &cenc.subsample_map {
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_SENC_SUBSAMPLE_COUNT,
                    map.counts.iter().map(|value| *value as u64),
                );
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_SENC_BYTES_OF_CLEAR_DATA,
                    map.bytes_of_clear_data.iter().map(|value| *value as u64),
                );
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_SENC_BYTES_OF_PROTECTED_DATA,
                    map.bytes_of_protected_data
                        .iter()
                        .map(|value| *value as u64),
                );
            }
        }
    }

    fields.sort_by_key(|field| field.id);
    Ok(fields)
}

/// 偶数 ID の scalar field を追加する
fn push_scalar_field(fields: &mut Vec<HeaderField>, id: u64, value: u64) {
    fields.push(HeaderField {
        id,
        value: FieldValue::Scalar(value),
    });
}

/// 奇数 ID の符号なしリスト field を追加する
fn push_unsigned_list_field(
    fields: &mut Vec<HeaderField>,
    id: u64,
    values: impl IntoIterator<Item = u64>,
) {
    fields.push(HeaderField {
        id,
        value: FieldValue::UnsignedList(values.into_iter().collect()),
    });
}

/// delta header に入れる field を 2 つの参照状態の差分から組み立てる
///
/// draft-einarsson-moq-locmaf-02 §12 / §15.9: 変化した field だけを出し、消えた field は
/// `deltaDeletedLocmafIDs` に列挙する。リストは長さが変わっただけでも changed として出す。
fn delta_fields_from_states(
    old: &StateFields,
    new: &StateFields,
    new_step: i32,
    old_step: i32,
) -> Vec<HeaderField> {
    let mut fields = Vec::new();
    let mut deleted = Vec::new();

    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX,
        new.sample_description_index,
        old.sample_description_index,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_DEFAULT_SAMPLE_DURATION,
        new.default_sample_duration,
        old.default_sample_duration,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_DEFAULT_SAMPLE_SIZE,
        new.default_sample_size,
        old.default_sample_size,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_DEFAULT_SAMPLE_FLAGS,
        new.default_sample_flags,
        old.default_sample_flags,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_FIRST_SAMPLE_FLAGS,
        new.first_sample_flags,
        old.first_sample_flags,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_COUNT,
        new.sample_count,
        old.sample_count,
    );
    push_scalar_u8_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_PER_SAMPLE_IV_SIZE,
        new.per_sample_iv_size,
        old.per_sample_iv_size,
    );

    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_SIZES,
        &new.sample_sizes,
        &old.sample_sizes,
    );
    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_DURATIONS,
        &new.sample_durations,
        &old.sample_durations,
    );
    push_i32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS,
        &new.composition_time_offsets,
        &old.composition_time_offsets,
    );
    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_FLAGS,
        &new.sample_flags,
        &old.sample_flags,
    );
    push_bytes_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_INITIALIZATION_VECTOR,
        &new.initialization_vector,
        &old.initialization_vector,
    );
    push_u16_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_SUBSAMPLE_COUNT,
        &new.subsample_count,
        &old.subsample_count,
    );
    push_u16_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_BYTES_OF_CLEAR_DATA,
        &new.bytes_of_clear_data,
        &old.bytes_of_clear_data,
    );
    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_BYTES_OF_PROTECTED_DATA,
        &new.bytes_of_protected_data,
        &old.bytes_of_protected_data,
    );

    // §12.3: step は ID 20 の差分だけで変え、削除 marker には入れない (§15.9)
    if new_step != old_step {
        fields.push(HeaderField {
            id: FIELD_MFHD_SEQUENCE_NUMBER_STEP,
            value: FieldValue::SignedScalar(new_step as i64 - old_step as i64),
        });
    }

    if !deleted.is_empty() {
        deleted.sort_unstable();
        let mut bytes = Vec::new();
        for id in &deleted {
            varint::encode(*id, &mut bytes);
        }
        fields.push(HeaderField {
            id: FIELD_DELTA_DELETED_LOCMAF_IDS,
            value: FieldValue::UnsignedListBytes(bytes),
        });
    }
    fields.sort_by_key(|field| field.id);
    fields
}

/// Option<u32> の scalar 差分を組み立てる
fn push_scalar_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: Option<u32>,
    old: Option<u32>,
) {
    match (new, old) {
        (Some(new), old) if old != Some(new) => fields.push(HeaderField {
            id,
            value: FieldValue::SignedScalar(new as i64 - old.unwrap_or(0) as i64),
        }),
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<u8> の scalar 差分を組み立てる
fn push_scalar_u8_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: Option<u8>,
    old: Option<u8>,
) {
    match (new, old) {
        (Some(new), old) if old != Some(new) => fields.push(HeaderField {
            id,
            value: FieldValue::SignedScalar(new as i64 - old.unwrap_or(0) as i64),
        }),
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<u32>> のリスト差分を組み立てる
fn push_u32_list_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<u32>>,
    old: &Option<Vec<u32>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => {
            let mut bytes = Vec::new();
            for (index, value) in new.iter().enumerate() {
                let previous = old.and_then(|list| list.get(index)).copied().unwrap_or(0);
                varint::encode(zigzag_encode(*value as i64 - previous as i64), &mut bytes);
            }
            fields.push(HeaderField {
                id,
                value: FieldValue::SignedListBytes(bytes),
            });
        }
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<u16>> のリスト差分を組み立てる
fn push_u16_list_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<u16>>,
    old: &Option<Vec<u16>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => {
            let mut bytes = Vec::new();
            for (index, value) in new.iter().enumerate() {
                let previous = old.and_then(|list| list.get(index)).copied().unwrap_or(0);
                varint::encode(zigzag_encode(*value as i64 - previous as i64), &mut bytes);
            }
            fields.push(HeaderField {
                id,
                value: FieldValue::SignedListBytes(bytes),
            });
        }
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<i32>> のリスト差分を組み立てる
fn push_i32_list_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<i32>>,
    old: &Option<Vec<i32>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => {
            let mut bytes = Vec::new();
            for (index, value) in new.iter().enumerate() {
                let previous = old.and_then(|list| list.get(index)).copied().unwrap_or(0);
                varint::encode(zigzag_encode(*value as i64 - previous as i64), &mut bytes);
            }
            fields.push(HeaderField {
                id,
                value: FieldValue::SignedListBytes(bytes),
            });
        }
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<u8>> の生バイト列差分を組み立てる
fn push_bytes_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<u8>>,
    old: &Option<Vec<u8>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => fields.push(HeaderField {
            id,
            value: FieldValue::Bytes(new.to_vec()),
        }),
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}
