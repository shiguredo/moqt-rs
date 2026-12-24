//! 実受信経路で `to_vec` と `Bytes::clone` を比較する。
//!
//! 入力は `RecvChunk::Data` と同じく `Bytes` として setup で作り、計測区間に
//! `Vec<u8>` から `Bytes` への変換を含めない。payload の保持と drop は計測区間に含む。

use std::hint::black_box;
use std::time::Duration;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use shiguredo_moqt::stream::decoder::SubgroupStreamDecoder;
use shiguredo_moqt::stream::subgroup::{SubgroupHeader, SubgroupIdMode, SubgroupObject};

const SIZES: [usize; 5] = [100, 200, 400, 800, 1024];
const OBJECTS_PER_CHUNK: [usize; 2] = [1, 8];

fn header() -> SubgroupHeader {
    SubgroupHeader {
        track_alias: 1,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    }
}

fn build_chunks(payload_size: usize, objects_per_chunk: usize) -> Vec<Bytes> {
    let mut chunks = Vec::new();
    let mut first = true;
    for _ in 0..32 {
        let mut chunk = Vec::new();
        if first {
            chunk.extend_from_slice(&header().encode());
            first = false;
        }
        for _ in 0..objects_per_chunk {
            let object = SubgroupObject {
                object_id_delta: 0,
                payload_length: payload_size as u64,
                status: None,
            };
            object
                .encode(false, None, &mut chunk)
                .expect("encode object");
            chunk.extend(std::iter::repeat_n(0xABu8, payload_size));
        }
        chunks.push(Bytes::from(chunk));
    }
    chunks
}

fn decode_chunks(chunks: Vec<Bytes>, to_vec: bool) {
    let mut decoder = SubgroupStreamDecoder::new();
    let mut header_decoded = false;
    let mut awaiting_payload = false;
    let mut held_vec = Vec::new();
    let mut held_bytes = Vec::new();
    for chunk in chunks {
        decoder.push_bytes(chunk);
        if !header_decoded {
            header_decoded = decoder
                .try_decode_header()
                .expect("decode header")
                .is_some();
        }
        if !header_decoded {
            continue;
        }
        loop {
            if awaiting_payload {
                if let Some(payload) = decoder.try_read_payload() {
                    awaiting_payload = false;
                    if to_vec {
                        held_vec.push(payload.to_vec());
                    } else {
                        held_bytes.push(payload.clone());
                    }
                } else {
                    break;
                }
            } else {
                match decoder.try_decode_object().expect("decode object") {
                    Some(object) if object.payload_length > 0 => {
                        awaiting_payload = true;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
    }
    black_box(&held_vec);
    black_box(&held_bytes);
}

fn decode_audio_convert(c: &mut Criterion) {
    let mut group = c.benchmark_group("decode_audio_convert");
    group.sample_size(30);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(1));
    for objects_per_chunk in OBJECTS_PER_CHUNK {
        for size in SIZES {
            group.bench_function(format!("o{objects_per_chunk}_{size}_to_vec"), |b| {
                b.iter_batched(
                    || build_chunks(size, objects_per_chunk),
                    |chunks| decode_chunks(chunks, true),
                    BatchSize::SmallInput,
                );
            });
            group.bench_function(format!("o{objects_per_chunk}_{size}_clone"), |b| {
                b.iter_batched(
                    || build_chunks(size, objects_per_chunk),
                    |chunks| decode_chunks(chunks, false),
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}

criterion_group!(benches, decode_audio_convert);
criterion_main!(benches);
