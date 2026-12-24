#![no_main]

use libfuzzer_sys::fuzz_target;
use bytes::Bytes;

use shiguredo_moqt::locmaf::{
    LocmafCenc, LocmafChunk, LocmafGroupState, LocmafObject, LocmafTencDefaults,
    LocmafTrackDefaults, LocmafTrexDefaults,
};

/// 固定の track 既定値を作る
fn track_defaults(tenc: Option<LocmafTencDefaults>) -> LocmafTrackDefaults {
    LocmafTrackDefaults {
        track_id: 1,
        timescale: 90_000,
        handler_type: *b"vide",
        has_edit_list: false,
        trex: LocmafTrexDefaults {
            default_sample_description_index: 1,
            default_sample_duration: 1024,
            default_sample_size: 0,
            default_sample_flags: 0,
        },
        tenc,
    }
}

/// 参照状態を作るための 1 sample の chunk
fn reference_chunk(defaults: &LocmafTrackDefaults) -> LocmafChunk {
    let iv_size = defaults
        .tenc
        .as_ref()
        .filter(|tenc| tenc.default_is_protected)
        .map_or(0, |tenc| tenc.default_per_sample_iv_size);
    LocmafChunk {
        sample_count: 1,
        base_media_decode_time: 0,
        sequence_number: 0,
        sample_description_index: defaults.trex.default_sample_description_index,
        sample_durations: vec![defaults.trex.default_sample_duration],
        sample_sizes: vec![0],
        sample_flags: vec![0],
        composition_time_offsets: vec![0],
        cenc: if iv_size > 0 {
            Some(LocmafCenc {
                per_sample_iv_size: iv_size,
                initialization_vectors: vec![0; iv_size as usize],
                subsample_map: None,
            })
        } else {
            None
        },
        gen_boxes: Vec::new(),
        mdat_payload: Vec::new().into(),
    }
}

fuzz_target!(|data: &[u8]| {
    // LOCMAF Object payload の decode と decode_bytes が任意入力で panic しないこと。
    let decoded = LocmafObject::decode(data);
    let decoded_bytes = LocmafObject::decode_bytes(Bytes::copy_from_slice(data));
    // decode できた Object の encode が panic しないこと。
    if let Ok(object) = &decoded {
        let _ = object.encode();
    }
    if let Ok(object) = &decoded_bytes {
        let _ = object.encode();
    }
    let Ok(object_bytes) = decoded_bytes else {
        return;
    };

    // 未保護 / per-sample IV あり / constant IV の 3 種類の track で参照状態を作り、
    // fuzz 入力を full または delta として適用する。成功した chunk は再構成も行い、
    // CENC の解決と senc / saiz / saio の組み立てまで panic しないことを確認する。
    let defaults_list = [
        track_defaults(None),
        track_defaults(Some(LocmafTencDefaults {
            default_is_protected: true,
            default_per_sample_iv_size: 8,
            ..LocmafTencDefaults::unprotected()
        })),
        track_defaults(Some(LocmafTencDefaults {
            default_is_protected: true,
            default_per_sample_iv_size: 0,
            ..LocmafTencDefaults::unprotected()
        })),
    ];
    for defaults in defaults_list {
        let mut state = LocmafGroupState::new(defaults.clone());
        let reference = reference_chunk(&defaults);
        let Ok(reference_object) = state.encode_full(&reference) else {
            continue;
        };
        if state.apply(&reference_object).is_err() {
            continue;
        }
        if let Ok(Some(chunk)) = state.apply(&object_bytes) {
            let _ = chunk.reconstruct(&defaults);
        }
    }
});
