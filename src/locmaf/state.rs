//! in-group の full / delta 参照状態と差分適用
//!
//! draft-einarsson-moq-locmaf-02 §11〜§12 の削除 marker、スカラー差分、リスト差分を
//! [`StateFields`](super::StateFields) へ適用する。公開型の定義は親モジュールに置き、
//! 本モジュールは private な実装だけを持つ。外部へは公開しない。

use super::{
    FIELD_DELTA_DELETED_LOCMAF_IDS, FIELD_MFHD_SEQUENCE_NUMBER, FIELD_MFHD_SEQUENCE_NUMBER_STEP,
    FIELD_SENC_BYTES_OF_CLEAR_DATA, FIELD_SENC_BYTES_OF_PROTECTED_DATA,
    FIELD_SENC_INITIALIZATION_VECTOR, FIELD_SENC_PER_SAMPLE_IV_SIZE, FIELD_SENC_SUBSAMPLE_COUNT,
    FIELD_TFDT_BASE_MEDIA_DECODE_TIME, FIELD_TFHD_DEFAULT_SAMPLE_DURATION,
    FIELD_TFHD_DEFAULT_SAMPLE_FLAGS, FIELD_TFHD_DEFAULT_SAMPLE_SIZE,
    FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX, FIELD_TRUN_FIRST_SAMPLE_FLAGS,
    FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS, FIELD_TRUN_SAMPLE_COUNT,
    FIELD_TRUN_SAMPLE_DURATIONS, FIELD_TRUN_SAMPLE_FLAGS, FIELD_TRUN_SAMPLE_SIZES, FieldValue,
    FullState, HeaderField, LocmafError, LocmafTrexDefaults, MAX_SAMPLES_PER_CHUNK,
    MAX_SUBSAMPLE_TOTAL, StateFields, count_vi64_elements, decode_signed_list,
};
use crate::varint;
use alloc::{vec, vec::Vec};

impl StateFields {
    /// delta の削除 marker で指定された field を落とす
    fn clear(&mut self, id: u64) {
        match id {
            FIELD_TRUN_SAMPLE_SIZES => self.sample_sizes = None,
            FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX => self.sample_description_index = None,
            FIELD_TRUN_SAMPLE_DURATIONS => self.sample_durations = None,
            FIELD_TFHD_DEFAULT_SAMPLE_DURATION => self.default_sample_duration = None,
            FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => self.composition_time_offsets = None,
            FIELD_TFHD_DEFAULT_SAMPLE_SIZE => self.default_sample_size = None,
            FIELD_TRUN_SAMPLE_FLAGS => self.sample_flags = None,
            FIELD_TFHD_DEFAULT_SAMPLE_FLAGS => self.default_sample_flags = None,
            FIELD_SENC_INITIALIZATION_VECTOR => self.initialization_vector = None,
            FIELD_SENC_SUBSAMPLE_COUNT => self.subsample_count = None,
            FIELD_TRUN_FIRST_SAMPLE_FLAGS => self.first_sample_flags = None,
            FIELD_SENC_BYTES_OF_CLEAR_DATA => self.bytes_of_clear_data = None,
            FIELD_SENC_BYTES_OF_PROTECTED_DATA => self.bytes_of_protected_data = None,
            FIELD_SENC_PER_SAMPLE_IV_SIZE => self.per_sample_iv_size = None,
            // ID 14 (sample count) は既定値が無く削除できないため、削除 marker の適用時に
            // apply_delta_fields が拒否する。ここでは未知 ID と ID 14 を無視する。
            _ => {}
        }
    }

    /// CENC の field を 1 つでも表現しているか
    pub(super) fn has_cenc_fields(&self) -> bool {
        self.initialization_vector.is_some()
            || self.subsample_count.is_some()
            || self.bytes_of_clear_data.is_some()
            || self.bytes_of_protected_data.is_some()
            || self.per_sample_iv_size.is_some()
    }

    /// sample_count と各リストの長さが整合するか検証する
    fn validate_list_lengths(&self, sample_count: u32) -> Result<(), LocmafError> {
        let n = sample_count as usize;
        for list in [
            self.sample_durations.as_ref().map(Vec::len),
            self.composition_time_offsets.as_ref().map(Vec::len),
            self.sample_flags.as_ref().map(Vec::len),
            self.subsample_count.as_ref().map(Vec::len),
        ]
        .into_iter()
        .flatten()
        {
            if list != n {
                return Err(LocmafError::InvalidListLength);
            }
        }
        if let Some(sizes) = &self.sample_sizes {
            // draft-einarsson-moq-locmaf-02 §10.3 / §11.2: ID 1 は n-1 個で、
            // n == 0 のときは現れない
            if n == 0 || sizes.len() != n - 1 {
                return Err(LocmafError::InvalidListLength);
            }
        }
        let total = self.subsample_total()?;
        for list_len in [
            self.bytes_of_clear_data.as_ref().map(Vec::len),
            self.bytes_of_protected_data.as_ref().map(Vec::len),
        ] {
            match list_len {
                Some(len) if len == total => {}
                Some(_) => return Err(LocmafError::InvalidListLength),
                None if total != 0 => return Err(LocmafError::InvalidListLength),
                None => {}
            }
        }
        Ok(())
    }

    /// sub-sample 数の合計を返す
    pub(super) fn subsample_total(&self) -> Result<usize, LocmafError> {
        let mut total = 0usize;
        if let Some(counts) = &self.subsample_count {
            for count in counts {
                total = total
                    .checked_add(*count as usize)
                    .ok_or(LocmafError::InvalidListLength)?;
            }
        }
        Ok(total)
    }

    /// effective な sample duration 列を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: field 3、field 4、trex の順にフォールバックする。
    pub(super) fn effective_durations(
        &self,
        sample_count: u32,
        trex: &LocmafTrexDefaults,
    ) -> Result<Vec<u32>, LocmafError> {
        let n = sample_count as usize;
        if let Some(durations) = &self.sample_durations {
            if durations.len() != n {
                return Err(LocmafError::InvalidListLength);
            }
            return Ok(durations.clone());
        }
        let duration = self
            .default_sample_duration
            .unwrap_or(trex.default_sample_duration);
        Ok(vec![duration; n])
    }

    /// effective な sample flags 列を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: field 7、field 12 (i == 0)、field 8、trex の
    /// 順にフォールバックする。
    pub(super) fn effective_flags(
        &self,
        sample_count: u32,
        trex: &LocmafTrexDefaults,
    ) -> Result<Vec<u32>, LocmafError> {
        let n = sample_count as usize;
        if let Some(flags) = &self.sample_flags {
            if flags.len() != n {
                return Err(LocmafError::InvalidListLength);
            }
            return Ok(flags.clone());
        }
        let default = self
            .default_sample_flags
            .unwrap_or(trex.default_sample_flags);
        let mut flags = vec![default; n];
        if let Some(first) = self.first_sample_flags
            && !flags.is_empty()
        {
            flags[0] = first;
        }
        Ok(flags)
    }

    /// effective な composition time offset 列を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: field 5 が無い場合は全て 0 である。
    pub(super) fn effective_composition_time_offsets(
        &self,
        sample_count: u32,
    ) -> Result<Vec<i32>, LocmafError> {
        let n = sample_count as usize;
        if let Some(offsets) = &self.composition_time_offsets {
            if offsets.len() != n {
                return Err(LocmafError::InvalidListLength);
            }
            return Ok(offsets.clone());
        }
        Ok(vec![0; n])
    }
}

/// full header の field を絶対値の参照状態に変換する
///
/// draft-einarsson-moq-locmaf-02 §11: full header は絶対値を運び、ID 14 (trunSampleCount)
/// と ID 10 (tfdtBaseMediaDecodeTime) を必ず持つ。リスト長は ID 14 から決まる。
pub(super) fn full_state_from_fields(fields: &[HeaderField]) -> Result<FullState, LocmafError> {
    let mut state = StateFields::default();
    let mut base_media_decode_time = None;
    let mut sequence_number = None;
    for field in fields {
        match field.id {
            FIELD_TRUN_SAMPLE_SIZES => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.sample_sizes = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX => {
                state.sample_description_index = Some(scalar_u32(field)?);
            }
            FIELD_TRUN_SAMPLE_DURATIONS => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.sample_durations = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_TFHD_DEFAULT_SAMPLE_DURATION => {
                state.default_sample_duration = Some(scalar_u32(field)?);
            }
            FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
                let FieldValue::SignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.composition_time_offsets = Some(signed_list_i32(values, field.id)?);
            }
            FIELD_TFHD_DEFAULT_SAMPLE_SIZE => {
                state.default_sample_size = Some(scalar_u32(field)?);
            }
            FIELD_TRUN_SAMPLE_FLAGS => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.sample_flags = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_TFHD_DEFAULT_SAMPLE_FLAGS => {
                state.default_sample_flags = Some(scalar_u32(field)?);
            }
            FIELD_SENC_INITIALIZATION_VECTOR => {
                let FieldValue::Bytes(bytes) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.initialization_vector = Some(bytes.clone());
            }
            FIELD_TFDT_BASE_MEDIA_DECODE_TIME => {
                base_media_decode_time = Some(scalar_u64(field)?);
            }
            FIELD_SENC_SUBSAMPLE_COUNT => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.subsample_count = Some(unsigned_list_u16(values, field.id)?);
            }
            FIELD_TRUN_FIRST_SAMPLE_FLAGS => {
                state.first_sample_flags = Some(scalar_u32(field)?);
            }
            FIELD_SENC_BYTES_OF_CLEAR_DATA => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.bytes_of_clear_data = Some(unsigned_list_u16(values, field.id)?);
            }
            FIELD_TRUN_SAMPLE_COUNT => {
                state.sample_count = Some(scalar_u32(field)?);
            }
            FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.bytes_of_protected_data = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_SENC_PER_SAMPLE_IV_SIZE => {
                let FieldValue::Scalar(value) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.per_sample_iv_size = Some(
                    u8::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(field.id))?,
                );
            }
            FIELD_MFHD_SEQUENCE_NUMBER => {
                // draft-einarsson-moq-locmaf-02 §10.1: 0xFFFFFFFF を超える値は拒否する
                sequence_number =
                    Some(scalar_u32(field).map_err(|_| LocmafError::InvalidSequenceNumber)?);
            }
            FIELD_MFHD_SEQUENCE_NUMBER_STEP | FIELD_DELTA_DELETED_LOCMAF_IDS => {
                return Err(LocmafError::InvalidHeaderKind(field.id));
            }
            // 未知 ID は decode で保持していない
            _ => return Err(LocmafError::InvalidFieldValue(field.id)),
        }
    }

    let sample_count = state
        .sample_count
        .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
    if sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }
    let base_media_decode_time = base_media_decode_time.ok_or(
        LocmafError::MissingRequiredField(FIELD_TFDT_BASE_MEDIA_DECODE_TIME),
    )?;
    state.validate_list_lengths(sample_count)?;
    Ok(FullState {
        fields: state,
        base_media_decode_time,
        sequence_number: sequence_number.unwrap_or(0),
    })
}

/// 偶数 ID の scalar 値を u32 として取り出す
fn scalar_u32(field: &HeaderField) -> Result<u32, LocmafError> {
    let FieldValue::Scalar(value) = &field.value else {
        return Err(LocmafError::InvalidFieldValue(field.id));
    };
    u32::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(field.id))
}

/// 偶数 ID の scalar 値を u64 として取り出す
fn scalar_u64(field: &HeaderField) -> Result<u64, LocmafError> {
    match &field.value {
        FieldValue::Scalar(value) => Ok(*value),
        _ => Err(LocmafError::InvalidFieldValue(field.id)),
    }
}

/// 符号なし vi64 列を u32 の列に変換する
fn unsigned_list_u32(values: &[u64], id: u64) -> Result<Vec<u32>, LocmafError> {
    values
        .iter()
        .map(|value| u32::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(id)))
        .collect()
}

/// 符号なし vi64 列を u16 の列に変換する
fn unsigned_list_u16(values: &[u64], id: u64) -> Result<Vec<u16>, LocmafError> {
    values
        .iter()
        .map(|value| u16::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(id)))
        .collect()
}

/// 符号付き vi64 列を i32 の列に変換する
fn signed_list_i32(values: &[i64], id: u64) -> Result<Vec<i32>, LocmafError> {
    values
        .iter()
        .map(|value| i32::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(id)))
        .collect()
}

/// 削除 marker に列挙された 1 つの field ID を参照状態へ適用する
fn apply_deleted_field_id(
    state: &mut StateFields,
    step: &mut i32,
    id: u64,
) -> Result<(), LocmafError> {
    match id {
        // sample count には既定値が無いため削除できない
        FIELD_TRUN_SAMPLE_COUNT => Err(LocmafError::InvalidFieldValue(FIELD_TRUN_SAMPLE_COUNT)),
        // step は削除 marker で 0 にできる (§12.3)
        FIELD_MFHD_SEQUENCE_NUMBER_STEP => {
            *step = 0;
            Ok(())
        }
        // ID 10 / 18 は delta の表現対象ではなく、ID 27 自身も状態に無い
        FIELD_TFDT_BASE_MEDIA_DECODE_TIME
        | FIELD_MFHD_SEQUENCE_NUMBER
        | FIELD_DELTA_DELETED_LOCMAF_IDS => Ok(()),
        other => {
            state.clear(other);
            Ok(())
        }
    }
}

/// delta header の削除と差分を参照状態に適用する
///
/// draft-einarsson-moq-locmaf-02 §12.4: 削除を差分より先に適用する。リストの長さは
/// 新しい trunSampleCount から決まり、長くなった部分は絶対値、短くなった部分は切り捨てる
/// (§12.1.1)。
pub(super) fn apply_delta_fields(
    state: &mut StateFields,
    fields: &[HeaderField],
    step: &mut i32,
) -> Result<(), LocmafError> {
    // 1. 削除 marker を差分より先に適用する (§12.4)
    if let Some(field) = fields
        .iter()
        .find(|field| field.id == FIELD_DELTA_DELETED_LOCMAF_IDS)
    {
        match &field.value {
            FieldValue::UnsignedList(ids) => {
                for id in ids {
                    apply_deleted_field_id(state, step, *id)?;
                }
            }
            FieldValue::UnsignedListBytes(bytes) => {
                // 削除対象の一覧を確保せず、wire の先頭から順に適用する
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let (id, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
                    rest = &rest[len..];
                    apply_deleted_field_id(state, step, id)?;
                }
            }
            _ => return Err(LocmafError::InvalidFieldValue(field.id)),
        }
    }

    // 2. スカラーの差分を適用する
    for field in fields {
        if field.id % 2 != 0 {
            continue;
        }
        let FieldValue::SignedScalar(delta) = &field.value else {
            return Err(LocmafError::InvalidFieldValue(field.id));
        };
        apply_scalar_delta(state, field.id, *delta, step)?;
    }

    let sample_count = state
        .sample_count
        .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
    if sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }

    // 3. per-sample リストを依存順に適用する。ID 11 が ID 13 / 15 の長さを決める。
    for id in [
        FIELD_TRUN_SAMPLE_SIZES,
        FIELD_TRUN_SAMPLE_DURATIONS,
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS,
        FIELD_TRUN_SAMPLE_FLAGS,
        FIELD_SENC_SUBSAMPLE_COUNT,
    ] {
        // ID 1 だけは n-1 個で、n == 0 のときは現れない (§10.3, §11.2)
        if id == FIELD_TRUN_SAMPLE_SIZES {
            if sample_count == 0 {
                // n == 0 では ID 1 自体が malformed である。運ばれていない場合は、
                // 参照状態に残った ID 1 を切り捨てる (§12.1.1: current shorter なら
                // receiver は len(current) に切り詰める)。
                if fields
                    .iter()
                    .any(|field| field.id == FIELD_TRUN_SAMPLE_SIZES)
                {
                    return Err(LocmafError::InvalidSampleCount);
                }
                truncate_state_list(state, FIELD_TRUN_SAMPLE_SIZES, 0);
                continue;
            }
            apply_list_delta(state, fields, id, sample_count as usize - 1)?;
        } else {
            apply_list_delta(state, fields, id, sample_count as usize)?;
        }
    }
    let subsample_total = state.subsample_total()?;
    if subsample_total > MAX_SUBSAMPLE_TOTAL {
        // §15.8: 1 sample あたり 42 個を超えると、per_sample_IV_size >= 0 のもとで
        // aux_size = per_sample_IV_size + 2 + 6 * count が 255 を超える。
        // 13 / 15 のリストを確保する前に、malformed な総数をここで拒否する。
        return Err(LocmafError::InvalidCenc);
    }
    for id in [
        FIELD_SENC_BYTES_OF_CLEAR_DATA,
        FIELD_SENC_BYTES_OF_PROTECTED_DATA,
    ] {
        apply_list_delta(state, fields, id, subsample_total)?;
    }

    // 4. 生バイト列は上書きする (§12.1)
    if let Some(field) = fields
        .iter()
        .find(|field| field.id == FIELD_SENC_INITIALIZATION_VECTOR)
    {
        let FieldValue::Bytes(bytes) = &field.value else {
            return Err(LocmafError::InvalidFieldValue(field.id));
        };
        state.initialization_vector = Some(bytes.clone());
    }

    // 5. 適用後のリスト長を検証する
    state.validate_list_lengths(sample_count)?;
    Ok(())
}

/// 偶数 ID のスカラー差分を適用する
fn apply_scalar_delta(
    state: &mut StateFields,
    id: u64,
    delta: i64,
    step: &mut i32,
) -> Result<(), LocmafError> {
    match id {
        FIELD_MFHD_SEQUENCE_NUMBER_STEP => {
            let value = (*step as i64)
                .checked_add(delta)
                .ok_or(LocmafError::InvalidSequenceNumberStep)?;
            *step = i32::try_from(value).map_err(|_| LocmafError::InvalidSequenceNumberStep)?;
        }
        FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX => {
            apply_u32_delta(&mut state.sample_description_index, delta, id)?;
        }
        FIELD_TFHD_DEFAULT_SAMPLE_DURATION => {
            apply_u32_delta(&mut state.default_sample_duration, delta, id)?;
        }
        FIELD_TFHD_DEFAULT_SAMPLE_SIZE => {
            apply_u32_delta(&mut state.default_sample_size, delta, id)?;
        }
        FIELD_TFHD_DEFAULT_SAMPLE_FLAGS => {
            apply_u32_delta(&mut state.default_sample_flags, delta, id)?;
        }
        FIELD_TRUN_FIRST_SAMPLE_FLAGS => {
            apply_u32_delta(&mut state.first_sample_flags, delta, id)?;
        }
        FIELD_TRUN_SAMPLE_COUNT => {
            apply_u32_delta(&mut state.sample_count, delta, id)?;
        }
        FIELD_SENC_PER_SAMPLE_IV_SIZE => {
            let base = state.per_sample_iv_size.unwrap_or(0) as i64;
            let value = base
                .checked_add(delta)
                .ok_or(LocmafError::InvalidFieldValue(id))?;
            state.per_sample_iv_size =
                Some(u8::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
        }
        // ID 10 / 18 は delta に現れ得ない (parse で拒否済み)
        _ => {}
    }
    Ok(())
}

/// Option<u32> に差分を加える
///
/// field が無い場合の前回値は 0 である (draft-einarsson-moq-locmaf-02 §12.1)。
fn apply_u32_delta(current: &mut Option<u32>, delta: i64, id: u64) -> Result<(), LocmafError> {
    let base = current.unwrap_or(0) as i64;
    let value = base
        .checked_add(delta)
        .ok_or(LocmafError::InvalidFieldValue(id))?;
    *current = Some(u32::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    Ok(())
}

/// 参照状態のリストを新しい長さへ切り詰める
///
/// draft-einarsson-moq-locmaf-02 §12.1.1: current shorter の位置には bytes が運ばれない
/// ため、delta にそのリストが無くても継承したリストを len(current) に切り詰める。
/// ID 1 は n <= 1 で表現しないため、期待長 0 のときは field 自体を落とす (§10.3, §11.2)。
fn truncate_state_list(state: &mut StateFields, id: u64, expected_len: usize) {
    match id {
        FIELD_TRUN_SAMPLE_SIZES => {
            if expected_len == 0 {
                state.sample_sizes = None;
            } else if let Some(list) = &mut state.sample_sizes {
                list.truncate(expected_len);
            }
        }
        FIELD_TRUN_SAMPLE_DURATIONS => {
            if let Some(list) = &mut state.sample_durations {
                list.truncate(expected_len);
            }
        }
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
            if let Some(list) = &mut state.composition_time_offsets {
                list.truncate(expected_len);
            }
        }
        FIELD_TRUN_SAMPLE_FLAGS => {
            if let Some(list) = &mut state.sample_flags {
                list.truncate(expected_len);
            }
        }
        FIELD_SENC_SUBSAMPLE_COUNT => {
            if let Some(list) = &mut state.subsample_count {
                list.truncate(expected_len);
            }
        }
        FIELD_SENC_BYTES_OF_CLEAR_DATA => {
            if let Some(list) = &mut state.bytes_of_clear_data {
                list.truncate(expected_len);
            }
        }
        FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
            if let Some(list) = &mut state.bytes_of_protected_data {
                list.truncate(expected_len);
            }
        }
        _ => {}
    }
}

/// 奇数 ID のリスト差分を適用する
///
/// 新しいリスト長は `expected_len` で決まる。wire の要素数が `expected_len` と一致しない
/// 場合は malformed である。差分は前回値との和で、前回値が無い要素は絶対値として扱う。
fn apply_list_delta(
    state: &mut StateFields,
    fields: &[HeaderField],
    id: u64,
    expected_len: usize,
) -> Result<(), LocmafError> {
    let Some(field) = fields.iter().find(|field| field.id == id) else {
        // draft-einarsson-moq-locmaf-02 §12.1.1: リストが短くなったとき、current shorter の
        // 位置には bytes が運ばれない。field が delta に無くても、継承したリストを
        // 新しい長さへ切り詰める。長さが足りない場合は validate_list_lengths が拒否する。
        truncate_state_list(state, id, expected_len);
        return Ok(());
    };
    match &field.value {
        FieldValue::SignedList(values) => {
            if values.len() != expected_len {
                return Err(LocmafError::InvalidListLength);
            }
            apply_list_delta_values(state, id, values)
        }
        FieldValue::SignedListBytes(bytes) => {
            // §18: 要素を確保する前に wire の要素数を期待長へ照合する
            if count_vi64_elements(bytes)? != expected_len {
                return Err(LocmafError::InvalidListLength);
            }
            let values = decode_signed_list(bytes)?;
            apply_list_delta_values(state, id, &values)
        }
        _ => Err(LocmafError::InvalidFieldValue(id)),
    }
}

/// 復号済みの差分リストを参照状態へ適用する
fn apply_list_delta_values(
    state: &mut StateFields,
    id: u64,
    values: &[i64],
) -> Result<(), LocmafError> {
    match id {
        FIELD_TRUN_SAMPLE_SIZES => {
            state.sample_sizes = Some(delta_list_u32(&state.sample_sizes, values, id)?);
        }
        FIELD_TRUN_SAMPLE_DURATIONS => {
            state.sample_durations = Some(delta_list_u32(&state.sample_durations, values, id)?);
        }
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
            state.composition_time_offsets =
                Some(delta_list_i32(&state.composition_time_offsets, values, id)?);
        }
        FIELD_TRUN_SAMPLE_FLAGS => {
            state.sample_flags = Some(delta_list_u32(&state.sample_flags, values, id)?);
        }
        FIELD_SENC_SUBSAMPLE_COUNT => {
            state.subsample_count = Some(delta_list_u16(&state.subsample_count, values, id)?);
        }
        FIELD_SENC_BYTES_OF_CLEAR_DATA => {
            state.bytes_of_clear_data =
                Some(delta_list_u16(&state.bytes_of_clear_data, values, id)?);
        }
        FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
            state.bytes_of_protected_data =
                Some(delta_list_u32(&state.bytes_of_protected_data, values, id)?);
        }
        _ => return Err(LocmafError::InvalidFieldValue(id)),
    }
    Ok(())
}

/// u32 のリストに差分を適用する
fn delta_list_u32(
    previous: &Option<Vec<u32>>,
    values: &[i64],
    id: u64,
) -> Result<Vec<u32>, LocmafError> {
    let previous = previous.as_deref().unwrap_or(&[]);
    let mut result = Vec::new();
    for (index, delta) in values.iter().enumerate() {
        let base = previous.get(index).copied().unwrap_or(0) as i128;
        let value = base + *delta as i128;
        result.push(u32::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    }
    Ok(result)
}

/// u16 のリストに差分を適用する
fn delta_list_u16(
    previous: &Option<Vec<u16>>,
    values: &[i64],
    id: u64,
) -> Result<Vec<u16>, LocmafError> {
    let previous = previous.as_deref().unwrap_or(&[]);
    let mut result = Vec::new();
    for (index, delta) in values.iter().enumerate() {
        let base = previous.get(index).copied().unwrap_or(0) as i128;
        let value = base + *delta as i128;
        result.push(u16::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    }
    Ok(result)
}

/// i32 のリストに差分を適用する
fn delta_list_i32(
    previous: &Option<Vec<i32>>,
    values: &[i64],
    id: u64,
) -> Result<Vec<i32>, LocmafError> {
    let previous = previous.as_deref().unwrap_or(&[]);
    let mut result = Vec::new();
    for (index, delta) in values.iter().enumerate() {
        let base = previous.get(index).copied().unwrap_or(0) as i128;
        let value = base + *delta as i128;
        result.push(i32::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    }
    Ok(result)
}
