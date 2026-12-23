//! in-group の参照状態を管理して effective 値の chunk を導出する
//!
//! draft-einarsson-moq-locmaf-02 §11.2 / §12.2 / §12.3 / §15.1 の派生をまとめ、
//! [`LocmafGroupState`](super::LocmafGroupState) の `apply` と chunk の組み立てを扱う。
//! 公開型の定義は親モジュールに置き、本モジュールは `impl` と private ヘルパだけを持つ。
//! 外部へは公開しない。

use super::reconstruct::validate_chunk;
use super::state::{apply_delta_fields, full_state_from_fields};
use super::{
    FIELD_TRUN_SAMPLE_COUNT, LocmafCenc, LocmafChunk, LocmafError, LocmafGenBox, LocmafGroupState,
    LocmafHeaderKind, LocmafObject, LocmafSubsampleMap, LocmafTrackDefaults, LocmafTrexDefaults,
    MAX_MDAT_PAYLOAD, ObjectBody, StateFields,
};
use alloc::{vec, vec::Vec};
use bytes::Bytes;

impl LocmafGroupState {
    /// 再構成の既定値から空の group state を作る
    pub fn new(track_defaults: LocmafTrackDefaults) -> Self {
        Self {
            track_defaults,
            reference: None,
            sequence_number: 0,
            step: 0,
            base_media_decode_time: 0,
            previous_durations: Vec::new(),
        }
    }

    /// in-group の参照状態を捨てる
    ///
    /// Object 欠落を検出した場合や、新しい group を開始する場合に呼ぶ (§3)。
    pub fn reset(&mut self) {
        self.reference = None;
        self.sequence_number = 0;
        self.step = 0;
        self.base_media_decode_time = 0;
        self.previous_durations.clear();
    }

    /// delta header を適用できる参照状態があるか
    pub fn has_reference(&self) -> bool {
        self.reference.is_some()
    }

    /// LOCMAF Object を参照状態に適用し、effective 値の chunk を返す
    ///
    /// rawBoxes Object は参照状態を reset し、`Ok(None)` を返す (§9.3)。full header は
    /// 参照を置き換え、delta header は参照との差分を適用する (§12)。参照の無い delta
    /// header は [`LocmafError::DeltaWithoutReference`] で拒否する。
    ///
    /// # Errors
    ///
    /// - Object の要素列・field・リスト長が仕様に反する
    /// - 保護されていない track に CENC の field が現れた
    /// - sample 数が実装上の防御的上限 (65,536) を超えた
    /// - delta の参照状態が無い
    pub fn apply(&mut self, object: &LocmafObject) -> Result<Option<LocmafChunk>, LocmafError> {
        let (gen_boxes, header, mdat_payload) = match &object.body {
            ObjectBody::RawBoxes(_) => {
                // rawBoxes Object は in-group の delta state を reset する (§9.3)
                self.reset();
                return Ok(None);
            }
            ObjectBody::Chunk {
                gen_boxes,
                header,
                mdat_payload,
            } => (gen_boxes, header, mdat_payload),
        };

        match header.kind {
            LocmafHeaderKind::Full => {
                let full = full_state_from_fields(&header.fields)?;
                let sample_count = full
                    .fields
                    .sample_count
                    .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
                let chunk = build_chunk(
                    &full.fields,
                    sample_count,
                    full.base_media_decode_time,
                    full.sequence_number,
                    gen_boxes,
                    mdat_payload,
                    &self.track_defaults,
                )?;
                self.reference = Some(full.fields);
                self.sequence_number = full.sequence_number;
                self.step = 0;
                self.base_media_decode_time = full.base_media_decode_time;
                self.previous_durations = chunk.sample_durations.clone();
                Ok(Some(chunk))
            }
            LocmafHeaderKind::Delta => {
                let mut fields = self
                    .reference
                    .clone()
                    .ok_or(LocmafError::DeltaWithoutReference)?;
                let mut step = self.step;
                apply_delta_fields(&mut fields, &header.fields, &mut step)?;
                let sample_count = fields
                    .sample_count
                    .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;

                // draft-einarsson-moq-locmaf-02 §12.2: 直前の chunk の effective な sample
                // duration の合計を BMDT に足す
                let mut duration_sum = 0u64;
                for duration in &self.previous_durations {
                    duration_sum = duration_sum
                        .checked_add(*duration as u64)
                        .ok_or(LocmafError::ChunkMismatch)?;
                }
                let base_media_decode_time = self
                    .base_media_decode_time
                    .checked_add(duration_sum)
                    .ok_or(LocmafError::ChunkMismatch)?;
                // draft-einarsson-moq-locmaf-02 §12.3: 直前の値 + step (mod 2^32)
                let sequence_number = self.sequence_number.wrapping_add(step as u32);

                let chunk = build_chunk(
                    &fields,
                    sample_count,
                    base_media_decode_time,
                    sequence_number,
                    gen_boxes,
                    mdat_payload,
                    &self.track_defaults,
                )?;
                self.reference = Some(fields);
                self.sequence_number = sequence_number;
                self.step = step;
                self.base_media_decode_time = base_media_decode_time;
                self.previous_durations = chunk.sample_durations.clone();
                Ok(Some(chunk))
            }
        }
    }
}

/// effective 値から [`LocmafChunk`] を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §11.2 / §12.2 / §12.3 / §15.1 の派生をまとめて行い、
/// 最後に [`LocmafChunk`] の相互整合を検証する。
fn build_chunk(
    fields: &StateFields,
    sample_count: u32,
    base_media_decode_time: u64,
    sequence_number: u32,
    gen_boxes: &[LocmafGenBox],
    mdat_payload: &Bytes,
    track_defaults: &LocmafTrackDefaults,
) -> Result<LocmafChunk, LocmafError> {
    let sample_durations = fields.effective_durations(sample_count, &track_defaults.trex)?;
    let sample_flags = fields.effective_flags(sample_count, &track_defaults.trex)?;
    let composition_time_offsets = fields.effective_composition_time_offsets(sample_count)?;
    let sample_sizes = derive_sample_sizes(
        fields,
        sample_count,
        mdat_payload.len(),
        &track_defaults.trex,
    )?;
    let sample_description_index = fields
        .sample_description_index
        .unwrap_or(track_defaults.trex.default_sample_description_index);
    let cenc = resolve_cenc(fields, sample_count, track_defaults)?;
    let chunk = LocmafChunk {
        sample_count,
        base_media_decode_time,
        sequence_number,
        sample_description_index,
        sample_durations,
        sample_sizes,
        sample_flags,
        composition_time_offsets,
        cenc,
        gen_boxes: gen_boxes.to_vec(),
        mdat_payload: mdat_payload.clone(),
    };
    validate_chunk(&chunk, track_defaults)?;
    Ok(chunk)
}

/// sample size を mdat payload の長さから導出する
///
/// draft-einarsson-moq-locmaf-02 §11.2 の分岐をそのまま実装する。ID 1 が無い場合の
/// 最終 sample size は mdat payload の長さから決まり、n == 1 では trex の既定値を参照しない。
fn derive_sample_sizes(
    fields: &StateFields,
    sample_count: u32,
    mdat_payload_len: usize,
    trex: &LocmafTrexDefaults,
) -> Result<Vec<u32>, LocmafError> {
    let n = sample_count as usize;
    let payload_len = mdat_payload_len as u64;
    if payload_len > MAX_MDAT_PAYLOAD {
        return Err(LocmafError::MdatTooLarge);
    }
    if n == 0 {
        // draft-einarsson-moq-locmaf-02 §11.2: n == 0 なら mdat payload も空でなければ
        // ならず、trunSampleSizes を持てない
        if fields.sample_sizes.is_some() {
            return Err(LocmafError::InvalidSampleCount);
        }
        if payload_len != 0 {
            return Err(LocmafError::InvalidSampleSize);
        }
        return Ok(Vec::new());
    }

    if n == 1 {
        // draft-einarsson-moq-locmaf-02 §11.2 の「n == 1 では ID 1 / ID 6 を省略する」は
        // encoder に対する MUST であり、同じ節の受信側 MUST reject 一覧には含まれない。
        // 受信側は、値が P と矛盾しない decode 等価な冗長 field を受理する。ID 1 が
        // present な場合は §11.2 の MUST NOT consult に従い ID 6 を参照しない。
        if let Some(listed) = &fields.sample_sizes {
            if !listed.is_empty() {
                return Err(LocmafError::InvalidListLength);
            }
            // §11.2: ID 1 が present なら、その chunk では ID 6 などの他の size 源を
            // 参照してはならない (MUST NOT)。n == 1 の ID 1 は空リストなので size は P。
        } else if let Some(size) = fields.default_sample_size
            && u64::from(size) != payload_len
        {
            return Err(LocmafError::InvalidSampleSize);
        }
        let size = u32::try_from(payload_len).map_err(|_| LocmafError::InvalidSampleSize)?;
        return Ok(vec![size]);
    }

    if let Some(listed) = &fields.sample_sizes {
        if listed.len() != n - 1 {
            return Err(LocmafError::InvalidListLength);
        }
        let mut sum = 0u64;
        for size in listed {
            sum = sum
                .checked_add(*size as u64)
                .ok_or(LocmafError::InvalidSampleSize)?;
        }
        if sum > payload_len {
            return Err(LocmafError::InvalidSampleSize);
        }
        let last = payload_len - sum;
        let last = u32::try_from(last).map_err(|_| LocmafError::InvalidSampleSize)?;
        let mut sizes = listed.clone();
        sizes.push(last);
        return Ok(sizes);
    }

    if let Some(size) = fields.default_sample_size {
        let expected = (n as u64)
            .checked_mul(size as u64)
            .ok_or(LocmafError::InvalidSampleSize)?;
        if expected != payload_len {
            return Err(LocmafError::InvalidSampleSize);
        }
        return Ok(vec![size; n]);
    }

    if trex.default_sample_size != 0 {
        let size = trex.default_sample_size;
        let expected = (n as u64)
            .checked_mul(size as u64)
            .ok_or(LocmafError::InvalidSampleSize)?;
        if expected != payload_len {
            return Err(LocmafError::InvalidSampleSize);
        }
        return Ok(vec![size; n]);
    }

    if payload_len == 0 {
        // 0 サイズの sample を n 個運ぶ event track など (§11.2)
        return Ok(vec![0; n]);
    }

    Err(LocmafError::InvalidSampleSize)
}

/// 参照状態から effective な CENC 情報を解決する
///
/// draft-einarsson-moq-locmaf-02 §15.8: per-sample IV サイズは ID 16、無ければ tenc の
/// 既定値を使う。保護されていない track に CENC の field が現れた場合は拒否する (§10.4)。
/// n == 0 の chunk は per-sample の補助情報を持たず、`None` を返す。
fn resolve_cenc(
    fields: &StateFields,
    sample_count: u32,
    track_defaults: &LocmafTrackDefaults,
) -> Result<Option<LocmafCenc>, LocmafError> {
    if !fields.has_cenc_fields() {
        // CENC field を持たない chunk は、保護されていない track と、per-sample IV を
        // 必要としない protected track (cbcs の constant IV) では正当である。
        // draft-einarsson-moq-locmaf-02 §13.1: per-sample IV を持つ scheme (cenc / cbc1 /
        // cens) は every chunk で sencInitializationVector (ID 9) を運ぶ。tenc の既定 IV
        // サイズが 0 より大きいのに CENC field が 1 つも無い chunk は malformed である。
        let Some(tenc) = track_defaults
            .tenc
            .as_ref()
            .filter(|tenc| tenc.default_is_protected)
        else {
            return Ok(None);
        };
        if sample_count > 0 && tenc.default_per_sample_iv_size > 0 {
            return Err(LocmafError::InvalidCenc);
        }
        return Ok(None);
    }
    let tenc = track_defaults.protected_tenc()?;
    let per_sample_iv_size = fields
        .per_sample_iv_size
        .unwrap_or(tenc.default_per_sample_iv_size);
    let initialization_vectors = fields.initialization_vector.clone().unwrap_or_default();
    let expected_iv_len = (sample_count as usize)
        .checked_mul(per_sample_iv_size as usize)
        .ok_or(LocmafError::InvalidCenc)?;
    if initialization_vectors.len() != expected_iv_len {
        return Err(LocmafError::InvalidCenc);
    }
    if sample_count == 0 {
        // per-sample の値が無いため、再構成対象の CENC box は無い
        return Ok(None);
    }
    let map_present = fields.subsample_count.is_some()
        || fields.bytes_of_clear_data.is_some()
        || fields.bytes_of_protected_data.is_some();
    let subsample_map = if map_present {
        let counts = fields.subsample_count.clone().unwrap_or_default();
        if counts.len() != sample_count as usize {
            return Err(LocmafError::InvalidCenc);
        }
        let total = fields.subsample_total()?;
        let bytes_of_clear_data = fields.bytes_of_clear_data.clone().unwrap_or_default();
        let bytes_of_protected_data = fields.bytes_of_protected_data.clone().unwrap_or_default();
        if bytes_of_clear_data.len() != total || bytes_of_protected_data.len() != total {
            return Err(LocmafError::InvalidCenc);
        }
        Some(LocmafSubsampleMap {
            counts,
            bytes_of_clear_data,
            bytes_of_protected_data,
        })
    } else {
        None
    };
    // per_sample_iv_size == 0 で subsample map も無い場合、tenc の既定値も 0 なら
    // 明示的な上書きは情報を持たないため、CENC 情報なしとして扱う。
    if per_sample_iv_size == 0 && subsample_map.is_none() && tenc.default_per_sample_iv_size == 0 {
        return Ok(None);
    }
    // tenc の既定値と異なる明示的な 0 は「per-sample 補助情報なし」を表し、再構成時に
    // CENC box を出さない。
    Ok(Some(LocmafCenc {
        per_sample_iv_size,
        initialization_vectors,
        subsample_map,
    }))
}
