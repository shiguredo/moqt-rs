//! effective 値から正規形の CMAF chunk を再構成する
//!
//! draft-einarsson-moq-locmaf-02 §15 の box 順と各 box の固定値を組み立てる。
//! 公開型 [`LocmafChunk`](super::LocmafChunk) の定義は親モジュールに置き、本モジュールは
//! `reconstruct` の `impl` と private ヘルパだけを持つ。外部へは公開しない。

use super::{
    LocmafCenc, LocmafChunk, LocmafError, LocmafTrackDefaults, MAX_BOX_SIZE, MAX_MDAT_PAYLOAD,
    MAX_SAMPLES_PER_CHUNK, SAIO_LEN, SENC_AUX_OFFSET_FROM_BOX_START, SENC_USE_SUBSAMPLES,
    TFHD_DEFAULT_BASE_IS_MOOF, TFHD_DEFAULT_SAMPLE_DURATION_PRESENT,
    TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT, TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
    TFHD_SAMPLE_DESCRIPTION_INDEX_PRESENT, TRUN_DATA_OFFSET_PRESENT,
    TRUN_FIRST_SAMPLE_FLAGS_PRESENT, TRUN_SAMPLE_CTO_PRESENT, TRUN_SAMPLE_DURATION_PRESENT,
    TRUN_SAMPLE_FLAGS_PRESENT, TRUN_SAMPLE_SIZE_PRESENT,
};
use alloc::vec::Vec;

impl LocmafChunk {
    /// 正規形の CMAF chunk を組み立てる
    ///
    /// draft-einarsson-moq-locmaf-02 §15: genBox 列、moof、mdat の順に並べ、moof の中は
    /// mfhd → traf、traf の中は tfhd → tfdt → trun → saiz → saio → senc の順にする。
    /// 出力は effective 値だけで決まり、同じ値からは常に同じ bytes になる。
    ///
    /// # Errors
    ///
    /// - [`LocmafChunk`] の各フィールドが相互に矛盾する、sample size の合計が mdat
    ///   payload の長さと一致しない、sample 数が実装上の防御的上限 (65,536) を超える:
    ///   [`LocmafError::ChunkMismatch`] / [`LocmafError::InvalidSampleSize`] /
    ///   [`LocmafError::InvalidSampleCount`]
    /// - CENC の幅や合計が仕様の範囲を外れる、protected track で per-sample IV が必要な
    ///   のに CENC 情報が無い: [`LocmafError::InvalidCenc`]
    /// - 保護されていない track に CENC 情報がある:
    ///   [`LocmafError::CencOnUnprotectedTrack`]
    /// - 再構成した box が 32 bit のサイズに収まらない、genBox のサイズが不正、mdat
    ///   payload が 32 bit のサイズに収まらない: [`LocmafError::BoxSizeOverflow`] /
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::MdatTooLarge`]
    ///
    /// 生成する bytes は LOCMAF の bounds を満たすが、box_name ごとの ISO BMFF の構造は
    /// 検証していない。draft-einarsson-moq-locmaf-02 §18 に従い、media pipeline に渡す前に
    /// 呼び出し側が box の構造を検証すること。
    pub fn reconstruct(
        &self,
        track_defaults: &LocmafTrackDefaults,
    ) -> Result<Vec<u8>, LocmafError> {
        validate_chunk(self, track_defaults)?;
        let n = self.sample_count as usize;

        let mut output = Vec::new();
        for gen_box in &self.gen_boxes {
            output.extend_from_slice(&make_box(gen_box.box_name, &gen_box.payload)?);
        }

        // 15.3 mfhd: version=0, flags=0
        let mut mfhd_payload = Vec::new();
        mfhd_payload.extend_from_slice(&0u32.to_be_bytes());
        mfhd_payload.extend_from_slice(&self.sequence_number.to_be_bytes());
        let mfhd_box = make_box(*b"mfhd", &mfhd_payload)?;

        // 15.4 tfhd: version=0, default-base-is-moof を立てる
        let tfhd_payload = build_tfhd_payload(self, track_defaults);
        let tfhd_box = make_box(*b"tfhd", &tfhd_payload)?;

        // 15.5 tfdt: version=1 (64 bit BMDT), flags=0
        let mut tfdt_payload = Vec::new();
        tfdt_payload.extend_from_slice(&(1u32 << 24).to_be_bytes());
        tfdt_payload.extend_from_slice(&self.base_media_decode_time.to_be_bytes());
        let tfdt_box = make_box(*b"tfdt", &tfdt_payload)?;

        // 15.6 trun: version は composition time offset と track の種別から決まる
        let trun_version = self.canonical_trun_version(track_defaults);
        let trun_payload = build_trun_payload(self, trun_version);
        let trun_box = make_box(*b"trun", &trun_payload)?;

        // traf の先頭から trun までの位置を控え、data_offset を後で埋める
        let mut traf_children = Vec::new();
        traf_children.extend_from_slice(&tfhd_box);
        traf_children.extend_from_slice(&tfdt_box);
        let trun_start = traf_children.len();
        traf_children.extend_from_slice(&trun_box);

        // 15.8 CENC: saiz → saio → senc の順に append する。per-sample の補助情報が
        // 無い (per_sample_iv_size == 0 かつ subsample map なし) 場合は 3 box を出さない。
        if let Some(cenc) = &self.cenc
            && (cenc.per_sample_iv_size > 0 || cenc.subsample_map.is_some())
        {
            let saiz_payload = build_saiz_payload(cenc, n)?;
            let saiz_box = make_box(*b"saiz", &saiz_payload)?;
            append_cenc_boxes(&mut traf_children, cenc, n, &mfhd_box, &saiz_box)?;
        }

        let traf_box = make_box(*b"traf", &traf_children)?;
        let mut moof_payload = Vec::new();
        moof_payload.extend_from_slice(&mfhd_box);
        moof_payload.extend_from_slice(&traf_box);
        let mut moof = make_box(*b"moof", &moof_payload)?;

        // 15.7 data_offset = moof_size + 8。moof のサイズは固定なので値を後から埋める。
        let data_offset = (moof.len() as u64)
            .checked_add(8)
            .ok_or(LocmafError::BoxSizeOverflow)?;
        if data_offset > u64::from(u32::MAX) {
            return Err(LocmafError::BoxSizeOverflow);
        }
        let data_offset_pos = 8usize
            .checked_add(mfhd_box.len())
            .and_then(|value| value.checked_add(8))
            .and_then(|value| value.checked_add(trun_start))
            .and_then(|value| value.checked_add(16))
            .ok_or(LocmafError::BoxSizeOverflow)?;
        let data_offset_bytes = (data_offset as u32).to_be_bytes();
        let end = data_offset_pos
            .checked_add(4)
            .ok_or(LocmafError::BoxSizeOverflow)?;
        let slot = moof
            .get_mut(data_offset_pos..end)
            .ok_or(LocmafError::BoxSizeOverflow)?;
        slot.copy_from_slice(&data_offset_bytes);

        output.extend_from_slice(&moof);

        // 15.7 mdat のヘッダは uint32be(8 + len(P)) | 'mdat'
        output.extend_from_slice(&make_box(*b"mdat", &self.mdat_payload)?);
        Ok(output)
    }

    /// canonical trun の version を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.6: 負の composition time offset があれば 1、
    /// 無くても hdlr が `vide` で elst を持たない track なら 1、それ以外は 0。
    fn canonical_trun_version(&self, track_defaults: &LocmafTrackDefaults) -> u32 {
        if self
            .composition_time_offsets
            .iter()
            .any(|offset| *offset < 0)
        {
            return 1;
        }
        if track_defaults.is_video() && !track_defaults.has_edit_list {
            return 1;
        }
        0
    }
}

/// CENC の saiz / saio / senc を traf に追加する
fn append_cenc_boxes(
    traf_children: &mut Vec<u8>,
    cenc: &LocmafCenc,
    sample_count: usize,
    mfhd_box: &[u8],
    saiz_box: &[u8],
) -> Result<(), LocmafError> {
    // saiz は呼び出し側が作った box を使う
    traf_children.extend_from_slice(saiz_box);

    // saio の offset は moof 内の senc の先頭 + 16 (§15.8)
    let senc_offset_in_moof = 8usize
        .checked_add(mfhd_box.len())
        .and_then(|value| value.checked_add(traf_children.len()))
        .and_then(|value| value.checked_add(SAIO_LEN))
        .and_then(|value| value.checked_add(8))
        .ok_or(LocmafError::BoxSizeOverflow)?;
    let saio_offset = senc_offset_in_moof
        .checked_add(SENC_AUX_OFFSET_FROM_BOX_START as usize)
        .ok_or(LocmafError::BoxSizeOverflow)?;
    let saio_offset = u32::try_from(saio_offset).map_err(|_| LocmafError::BoxSizeOverflow)?;
    let mut saio_payload = Vec::new();
    saio_payload.extend_from_slice(&0u32.to_be_bytes());
    saio_payload.extend_from_slice(&1u32.to_be_bytes());
    saio_payload.extend_from_slice(&saio_offset.to_be_bytes());
    let saio_box = make_box(*b"saio", &saio_payload)?;
    traf_children.extend_from_slice(&saio_box);

    // senc
    let senc_payload = build_senc_payload(cenc, sample_count)?;
    let senc_box = make_box(*b"senc", &senc_payload)?;
    traf_children.extend_from_slice(&senc_box);
    Ok(())
}

/// tfhd の payload を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §15.4: default-base-is-moof を立て、base-data-offset は
/// 立てない。各 optional default は effective 値が必要とするときだけ出す。n == 0 の
/// event-only chunk は optional default を出さない (§15.6)。
fn build_tfhd_payload(chunk: &LocmafChunk, track_defaults: &LocmafTrackDefaults) -> Vec<u8> {
    let n = chunk.sample_count as usize;
    let trex = &track_defaults.trex;
    let mut flags = TFHD_DEFAULT_BASE_IS_MOOF;
    let mut optional = Vec::new();
    // §15.6: n == 0 の chunk は optional な tfhd default を出さない。§15.4 の
    // sample-description-index の条件より優先し、n == 0 では ID 2 を再構成しない。
    if n > 0 {
        if chunk.sample_description_index != trex.default_sample_description_index {
            flags |= TFHD_SAMPLE_DESCRIPTION_INDEX_PRESENT;
            optional.extend_from_slice(&chunk.sample_description_index.to_be_bytes());
        }
        let uniform_duration = chunk
            .sample_durations
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
        if uniform_duration && chunk.sample_durations[0] != trex.default_sample_duration {
            flags |= TFHD_DEFAULT_SAMPLE_DURATION_PRESENT;
            optional.extend_from_slice(&chunk.sample_durations[0].to_be_bytes());
        }
        let uniform_size = chunk.sample_sizes.windows(2).all(|pair| pair[0] == pair[1]);
        if uniform_size && chunk.sample_sizes[0] != trex.default_sample_size {
            flags |= TFHD_DEFAULT_SAMPLE_SIZE_PRESENT;
            optional.extend_from_slice(&chunk.sample_sizes[0].to_be_bytes());
        }
        if let Some(covered) = covered_sample_flags(chunk)
            && covered != trex.default_sample_flags
        {
            flags |= TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT;
            optional.extend_from_slice(&covered.to_be_bytes());
        }
    }
    let mut payload = Vec::new();
    payload.extend_from_slice(&flags.to_be_bytes());
    payload.extend_from_slice(&track_defaults.track_id.to_be_bytes());
    payload.extend_from_slice(&optional);
    payload
}

/// tfhd の default が覆う sample flags を返す
///
/// 全 sample が同じならその値、先頭だけ異なり残りが同じなら残りの値。それ以外は `None`。
fn covered_sample_flags(chunk: &LocmafChunk) -> Option<u32> {
    let n = chunk.sample_count as usize;
    if n == 0 {
        return None;
    }
    if chunk.sample_flags.windows(2).all(|pair| pair[0] == pair[1]) {
        return Some(chunk.sample_flags[0]);
    }
    if n > 1
        && chunk.sample_flags[0] != chunk.sample_flags[1]
        && chunk.sample_flags[1..]
            .windows(2)
            .all(|pair| pair[0] == pair[1])
    {
        return Some(chunk.sample_flags[1]);
    }
    None
}

/// trun の payload を組み立てる
///
/// data_offset は呼び出し側が moof のサイズを確定した後に埋めるため 0 で置く。
fn build_trun_payload(chunk: &LocmafChunk, version: u32) -> Vec<u8> {
    let n = chunk.sample_count as usize;
    let mut flags = TRUN_DATA_OFFSET_PRESENT;
    let first_sample_flags = n > 1
        && chunk.sample_flags[0] != chunk.sample_flags[1]
        && chunk.sample_flags[1..]
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
    let sample_duration = n > 1
        && !chunk
            .sample_durations
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
    let sample_size = n > 1 && !chunk.sample_sizes.windows(2).all(|pair| pair[0] == pair[1]);
    let sample_flags = if first_sample_flags {
        false
    } else {
        n > 1 && !chunk.sample_flags.windows(2).all(|pair| pair[0] == pair[1])
    };
    let composition_time_offsets = n > 0
        && chunk
            .composition_time_offsets
            .iter()
            .any(|offset| *offset != 0);
    if first_sample_flags {
        flags |= TRUN_FIRST_SAMPLE_FLAGS_PRESENT;
    }
    if sample_duration {
        flags |= TRUN_SAMPLE_DURATION_PRESENT;
    }
    if sample_size {
        flags |= TRUN_SAMPLE_SIZE_PRESENT;
    }
    if sample_flags {
        flags |= TRUN_SAMPLE_FLAGS_PRESENT;
    }
    if composition_time_offsets {
        flags |= TRUN_SAMPLE_CTO_PRESENT;
    }

    let mut payload = Vec::new();
    payload.extend_from_slice(&(((version & 0xFF) << 24) | flags).to_be_bytes());
    payload.extend_from_slice(&(n as u32).to_be_bytes());
    payload.extend_from_slice(&0u32.to_be_bytes());
    if first_sample_flags {
        payload.extend_from_slice(&chunk.sample_flags[0].to_be_bytes());
    }
    for index in 0..n {
        if sample_duration {
            payload.extend_from_slice(&chunk.sample_durations[index].to_be_bytes());
        }
        if sample_size {
            payload.extend_from_slice(&chunk.sample_sizes[index].to_be_bytes());
        }
        if sample_flags {
            payload.extend_from_slice(&chunk.sample_flags[index].to_be_bytes());
        }
        if composition_time_offsets {
            // version 0 では unsigned、version 1 では signed の 32 bit として同じ bit 列
            payload
                .extend_from_slice(&(chunk.composition_time_offsets[index] as u32).to_be_bytes());
        }
    }
    payload
}

/// saiz の payload を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §15.8: 各 sample の aux_size が全て同じなら
/// default_sample_info_size に集約し、違えば 8 bit の sample_info_size 配列を出す。
fn build_saiz_payload(cenc: &LocmafCenc, sample_count: usize) -> Result<Vec<u8>, LocmafError> {
    let aux_sizes = aux_info_sizes(cenc, sample_count)?;
    let default = aux_sizes
        .first()
        .copied()
        .filter(|first| aux_sizes.iter().all(|size| size == first));
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&[default.unwrap_or(0)]);
    payload.extend_from_slice(&(sample_count as u32).to_be_bytes());
    if default.is_none() {
        payload.extend_from_slice(&aux_sizes);
    }
    Ok(payload)
}

/// 各 sample の saiz の aux_size を返す
fn aux_info_sizes(cenc: &LocmafCenc, sample_count: usize) -> Result<Vec<u8>, LocmafError> {
    let mut sizes = Vec::new();
    match &cenc.subsample_map {
        Some(map) => {
            for index in 0..sample_count {
                let count = *map.counts.get(index).ok_or(LocmafError::InvalidCenc)? as u32;
                let aux = cenc.per_sample_iv_size as u32 + 2 + 6 * count;
                sizes.push(u8::try_from(aux).map_err(|_| LocmafError::InvalidCenc)?);
            }
        }
        None => {
            for _ in 0..sample_count {
                sizes.push(cenc.per_sample_iv_size);
            }
        }
    }
    Ok(sizes)
}

/// senc の payload を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §15.8: flags は subsample map を持つ場合だけ
/// senc_use_subsamples を立てる。saiz / saio は運ばないため、ここで運び直さない。
fn build_senc_payload(cenc: &LocmafCenc, sample_count: usize) -> Result<Vec<u8>, LocmafError> {
    let flags = if cenc.subsample_map.is_some() {
        SENC_USE_SUBSAMPLES
    } else {
        0
    };
    let mut payload = Vec::new();
    payload.extend_from_slice(&flags.to_be_bytes());
    payload.extend_from_slice(&(sample_count as u32).to_be_bytes());
    let iv_size = cenc.per_sample_iv_size as usize;
    let mut flat_index = 0usize;
    for index in 0..sample_count {
        if iv_size > 0 {
            let start = index.checked_mul(iv_size).ok_or(LocmafError::InvalidCenc)?;
            let end = start.checked_add(iv_size).ok_or(LocmafError::InvalidCenc)?;
            payload.extend_from_slice(
                cenc.initialization_vectors
                    .get(start..end)
                    .ok_or(LocmafError::InvalidCenc)?,
            );
        }
        if let Some(map) = &cenc.subsample_map {
            let count = *map.counts.get(index).ok_or(LocmafError::InvalidCenc)?;
            payload.extend_from_slice(&count.to_be_bytes());
            for _ in 0..count {
                let clear = *map
                    .bytes_of_clear_data
                    .get(flat_index)
                    .ok_or(LocmafError::InvalidCenc)?;
                let protected = *map
                    .bytes_of_protected_data
                    .get(flat_index)
                    .ok_or(LocmafError::InvalidCenc)?;
                payload.extend_from_slice(&clear.to_be_bytes());
                payload.extend_from_slice(&protected.to_be_bytes());
                flat_index += 1;
            }
        }
    }
    Ok(payload)
}

/// ISO BMFF の box を組み立てる
fn make_box(box_name: [u8; 4], payload: &[u8]) -> Result<Vec<u8>, LocmafError> {
    let box_size = 8u64
        .checked_add(payload.len() as u64)
        .ok_or(LocmafError::BoxSizeOverflow)?;
    if box_size > MAX_BOX_SIZE {
        return Err(LocmafError::BoxSizeOverflow);
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(&(box_size as u32).to_be_bytes());
    buf.extend_from_slice(&box_name);
    buf.extend_from_slice(payload);
    Ok(buf)
}

/// [`LocmafChunk`] の各フィールドが相互に整合するか検証する
///
/// draft-einarsson-moq-locmaf-02 §18: 再構成した box を media pipeline に渡す前に、
/// リスト長、sample size、CENC の幅と合計、mdat 長などの bounds と well-formedness を
/// 検証する。
pub(super) fn validate_chunk(
    chunk: &LocmafChunk,
    track_defaults: &LocmafTrackDefaults,
) -> Result<(), LocmafError> {
    if chunk.sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }
    let n = chunk.sample_count as usize;
    if chunk.sample_durations.len() != n
        || chunk.sample_sizes.len() != n
        || chunk.sample_flags.len() != n
        || chunk.composition_time_offsets.len() != n
    {
        return Err(LocmafError::ChunkMismatch);
    }
    if chunk.mdat_payload.len() as u64 > MAX_MDAT_PAYLOAD {
        return Err(LocmafError::MdatTooLarge);
    }
    for gen_box in &chunk.gen_boxes {
        gen_box.reconstructed_len()?;
    }
    if n == 0 {
        if !chunk.mdat_payload.is_empty() {
            return Err(LocmafError::InvalidSampleSize);
        }
    } else {
        let mut sum = 0u64;
        for size in &chunk.sample_sizes {
            sum = sum
                .checked_add(*size as u64)
                .ok_or(LocmafError::InvalidSampleSize)?;
        }
        if sum != chunk.mdat_payload.len() as u64 {
            return Err(LocmafError::InvalidSampleSize);
        }
    }

    let Some(cenc) = &chunk.cenc else {
        // 保護された track で per-sample IV が必要な場合、CENC 情報を持たない chunk は
        // 再構成できない (§13.1, §15.8)。cbcs のように tenc の既定 IV サイズが 0 の
        // track だけが補助情報なしの chunk を許す。
        if chunk.sample_count > 0
            && track_defaults.is_protected()
            && track_defaults.protected_tenc()?.default_per_sample_iv_size > 0
        {
            return Err(LocmafError::InvalidCenc);
        }
        return Ok(());
    };
    // 保護されていない track の CENC field は拒否する (§10.4)
    if !track_defaults.is_protected() {
        return Err(LocmafError::CencOnUnprotectedTrack);
    }
    if n == 0 {
        return Err(LocmafError::InvalidCenc);
    }
    if cenc.per_sample_iv_size == 0
        && cenc.subsample_map.is_none()
        && track_defaults.protected_tenc()?.default_per_sample_iv_size == 0
    {
        // tenc の既定 IV サイズが 0 のときの明示的な 0 は冗長であり、decode 経路では
        // None に正規化される。手組みの chunk では None を使うよう拒否する。
        return Err(LocmafError::InvalidCenc);
    }
    let expected_iv_len = n
        .checked_mul(cenc.per_sample_iv_size as usize)
        .ok_or(LocmafError::InvalidCenc)?;
    if cenc.initialization_vectors.len() != expected_iv_len {
        return Err(LocmafError::InvalidCenc);
    }
    if let Some(map) = &cenc.subsample_map {
        if map.counts.len() != n {
            return Err(LocmafError::InvalidCenc);
        }
        let mut total = 0usize;
        for count in &map.counts {
            total = total
                .checked_add(*count as usize)
                .ok_or(LocmafError::InvalidCenc)?;
        }
        if map.bytes_of_clear_data.len() != total || map.bytes_of_protected_data.len() != total {
            return Err(LocmafError::InvalidCenc);
        }
        let mut flat_index = 0usize;
        for index in 0..n {
            let count = map.counts[index] as usize;
            let aux_size = cenc.per_sample_iv_size as u32 + 2 + 6 * count as u32;
            if aux_size > 255 {
                return Err(LocmafError::InvalidCenc);
            }
            if count > 0 {
                let mut sum = 0u64;
                for _ in 0..count {
                    sum = sum
                        .checked_add(map.bytes_of_clear_data[flat_index] as u64)
                        .and_then(|value| {
                            value.checked_add(map.bytes_of_protected_data[flat_index] as u64)
                        })
                        .ok_or(LocmafError::InvalidCenc)?;
                    flat_index += 1;
                }
                if sum != chunk.sample_sizes[index] as u64 {
                    return Err(LocmafError::InvalidCenc);
                }
            }
        }
    }
    Ok(())
}
