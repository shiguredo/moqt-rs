//! LOCMAF の Object codec と正規化再構成のテスト
//!
//! 根拠は draft-einarsson-moq-locmaf-02 §7〜§15 と §18 である。golden bytes は
//! 仕様から手で組み立て、各バイト列の意味 (box 名、サイズ、flag、field ID など) を
//! コメントで説明する。実装の内部関数は使わず、公開 API だけで検証する。

use shiguredo_moqt::locmaf::{
    LocmafChunk, LocmafError, LocmafGenBox, LocmafGroupState, LocmafObject, LocmafTencDefaults,
    LocmafTrackDefaults, LocmafTrexDefaults,
};

// ─── トラックの既定値 ──────────────────────────────────────────────────────

/// テスト用の音声トラックの既定値
///
/// trex は固定長 audio を想定し、duration を 1024、size と flags を 0 にする。
/// tenc は `None` なので保護されていない track である。
fn audio_defaults() -> LocmafTrackDefaults {
    LocmafTrackDefaults {
        track_id: 1,
        timescale: 48_000,
        handler_type: *b"soun",
        has_edit_list: false,
        trex: LocmafTrexDefaults {
            default_sample_description_index: 1,
            default_sample_duration: 1024,
            default_sample_size: 0,
            default_sample_flags: 0,
        },
        tenc: None,
    }
}

/// trex.default_sample_size だけを差し替えた音声トラックの既定値
///
/// §15.6.1 の「uniform size が trex の既定値と等しいときは tfhd に size を出さない」
/// 分岐を、追加の field を出さずに検証するために使う。
fn audio_defaults_with_sample_size(default_sample_size: u32) -> LocmafTrackDefaults {
    let mut defaults = audio_defaults();
    defaults.trex.default_sample_size = default_sample_size;
    defaults
}

/// テスト用の映像トラックの既定値
///
/// §15.6 の trun version は hdlr が `vide` かどうかと elst の有無で決まるため、
/// `has_edit_list` を指定できるようにする。
fn video_defaults(has_edit_list: bool) -> LocmafTrackDefaults {
    LocmafTrackDefaults {
        track_id: 1,
        timescale: 90_000,
        handler_type: *b"vide",
        has_edit_list,
        trex: LocmafTrexDefaults {
            default_sample_description_index: 1,
            default_sample_duration: 1024,
            default_sample_size: 0,
            default_sample_flags: 0,
        },
        tenc: None,
    }
}

/// 保護された音声トラックの既定値
///
/// tenc.default_isProtected = 1 とし、per-sample IV のサイズだけを指定する (§13.2)。
fn protected_audio_defaults(per_sample_iv_size: u8) -> LocmafTrackDefaults {
    let mut defaults = audio_defaults();
    defaults.tenc = Some(LocmafTencDefaults {
        default_is_protected: true,
        default_per_sample_iv_size: per_sample_iv_size,
        ..LocmafTencDefaults::unprotected()
    });
    defaults
}

// ─── chunk の組み立て ──────────────────────────────────────────────────────

/// sample サイズと duration を指定して chunk を組み立てる
///
/// mdat payload は sample サイズの合計と同じ長さの 0xAB で埋める。他の値は
/// 音声トラックの既定値に合わせて 0 にする。
fn audio_chunk(sample_sizes: &[u32], sample_durations: &[u32]) -> LocmafChunk {
    let payload_len = sample_sizes.iter().map(|size| *size as usize).sum();
    chunk_with_payload(sample_sizes, sample_durations, payload_len)
}

/// mdat payload の長さを明示して chunk を組み立てる
///
/// sample サイズの合計と payload 長が食い違う不正な chunk を作れるようにする。
fn chunk_with_payload(
    sample_sizes: &[u32],
    sample_durations: &[u32],
    mdat_payload_len: usize,
) -> LocmafChunk {
    let sample_count = sample_sizes.len();
    LocmafChunk {
        sample_count: sample_count as u32,
        base_media_decode_time: 0,
        sequence_number: 0,
        sample_description_index: 1,
        sample_durations: sample_durations.to_vec(),
        sample_sizes: sample_sizes.to_vec(),
        sample_flags: vec![0; sample_count],
        composition_time_offsets: vec![0; sample_count],
        cenc: None,
        gen_boxes: Vec::new(),
        mdat_payload: vec![0xAB; mdat_payload_len].into(),
    }
}

// ─── vi64 と property block の組み立て ─────────────────────────────────────

/// vi64 の最小形を返す (draft-ietf-moq-transport-23 §8.1)
fn vi64(value: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    shiguredo_moqt::varint::encode(value, &mut buf);
    buf
}

/// 偶数 ID のスカラー field を property block に追記する (§7.3)
fn push_scalar_field(block: &mut Vec<u8>, field_id: u64, value: u64) {
    block.extend_from_slice(&vi64(field_id));
    block.extend_from_slice(&vi64(value));
}

/// 奇数 ID の長さ付きバイト列 field を property block に追記する (§7.3)
fn push_bytes_field(block: &mut Vec<u8>, field_id: u64, bytes: &[u8]) {
    block.extend_from_slice(&vi64(field_id));
    block.extend_from_slice(&vi64(bytes.len() as u64));
    block.extend_from_slice(bytes);
}

/// 奇数 ID の符号なし vi64 リスト field を property block に追記する (§7.3)
fn push_list_field(block: &mut Vec<u8>, field_id: u64, values: &[u64]) {
    let mut payload = Vec::new();
    for value in values {
        payload.extend_from_slice(&vi64(*value));
    }
    push_bytes_field(block, field_id, &payload);
}

/// 奇数 ID の zigzag vi64 リスト field を property block に追記する (§7.3, §7.4)
fn push_signed_list_field(block: &mut Vec<u8>, field_id: u64, values: &[i64]) {
    let mut payload = Vec::new();
    for value in values {
        payload.extend_from_slice(&vi64(zigzag(*value)));
    }
    push_bytes_field(block, field_id, &payload);
}

/// §7.4 の zigzag 写像 `z = (n << 1) ^ (n >> 63)`
fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// full header の必須 field (ID 10 = tfdtBaseMediaDecodeTime、ID 14 = trunSampleCount)
/// だけを持つ property block を組み立てる (§10.3, §11.1)
fn minimal_full_block(sample_count: u64, base_media_decode_time: u64) -> Vec<u8> {
    let mut block = Vec::new();
    push_scalar_field(&mut block, 10, base_media_decode_time);
    push_scalar_field(&mut block, 14, sample_count);
    block
}

// ─── 要素と Object の組み立て ──────────────────────────────────────────────

/// genBox 要素 (element_type = 1) を組み立てる (§8.1)
fn gen_box_element(box_name: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut element = vi64(1);
    // box_size は box_name (4 バイト) と payload の合計である
    element.extend_from_slice(&vi64(4 + payload.len() as u64));
    element.extend_from_slice(&box_name);
    element.extend_from_slice(payload);
    element
}

/// full header 要素 (element_type = 2) を組み立てる (§7.2)
fn full_header_element(block: &[u8]) -> Vec<u8> {
    let mut element = vi64(2);
    element.extend_from_slice(&vi64(block.len() as u64));
    element.extend_from_slice(block);
    element
}

/// delta header 要素 (element_type = 3) を組み立てる (§7.2)
fn delta_header_element(block: &[u8]) -> Vec<u8> {
    let mut element = vi64(3);
    element.extend_from_slice(&vi64(block.len() as u64));
    element.extend_from_slice(block);
    element
}

/// rawBoxes 要素 (element_type = 4) を組み立てる (§9.1)
fn raw_boxes_element(boxes: &[u8]) -> Vec<u8> {
    let mut element = vi64(4);
    element.extend_from_slice(boxes);
    element
}

/// full header の Object payload を組み立てる
fn full_object(block: &[u8], mdat_payload: &[u8]) -> Vec<u8> {
    let mut object = full_header_element(block);
    object.extend_from_slice(mdat_payload);
    object
}

/// delta header の Object payload を組み立てる
fn delta_object(block: &[u8], mdat_payload: &[u8]) -> Vec<u8> {
    let mut object = delta_header_element(block);
    object.extend_from_slice(mdat_payload);
    object
}

/// ISO BMFF の box (size | type | payload) を組み立てる
fn iso_box(box_name: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut box_bytes = (8 + payload.len() as u32).to_be_bytes().to_vec();
    box_bytes.extend_from_slice(&box_name);
    box_bytes.extend_from_slice(payload);
    box_bytes
}

// ─── Object の適用 ─────────────────────────────────────────────────────────

/// full header の Object payload を decode し、空の group state に適用する
///
/// デコード時のエラーと、apply 時のエラーの両方をそのまま返す。
fn apply_full_with(
    payload: &[u8],
    track_defaults: &LocmafTrackDefaults,
) -> Result<LocmafChunk, LocmafError> {
    let object = LocmafObject::decode(payload)?;
    let mut state = LocmafGroupState::new(track_defaults.clone());
    let applied = state.apply(&object)?;
    Ok(applied.expect("full header の Object は chunk を返すこと"))
}

/// 音声トラックの既定値で full header の Object を適用する
fn apply_full(payload: &[u8]) -> Result<LocmafChunk, LocmafError> {
    apply_full_with(payload, &audio_defaults())
}

/// Object を encode して decode し直す
fn roundtrip_object(object: &LocmafObject) -> LocmafObject {
    let bytes = object.encode().expect("Object の encode に成功すること");
    LocmafObject::decode(&bytes).expect("encode した Object を decode できること")
}

/// 再構成した bytes の中で box 名が現れる位置から、box の先頭 (size field) を求める
///
/// テスト用の bytes は box 名と衝突しない payload だけを使う。
fn find_box(bytes: &[u8], box_name: [u8; 4]) -> usize {
    let type_offset = bytes
        .windows(4)
        .position(|window| window == box_name)
        .expect("探している box 名が bytes に含まれること");
    type_offset
        .checked_sub(4)
        .expect("box 名の前に 4 バイトの size field があること")
}

// ─── テストモジュール ──────────────────────────────────────────────────────

#[path = "test_locmaf/element.rs"]
mod element;

#[path = "test_locmaf/group.rs"]
mod group;

#[path = "test_locmaf/sample_sizes.rs"]
mod sample_sizes;

#[path = "test_locmaf/encode.rs"]
mod encode;

#[path = "test_locmaf/reconstruct.rs"]
mod reconstruct;

#[path = "test_locmaf/cenc.rs"]
mod cenc;

#[path = "test_locmaf/accessors.rs"]
mod accessors;
