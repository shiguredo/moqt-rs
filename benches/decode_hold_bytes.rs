//! 受信した Subgroup の `push_bytes` と payload の取り出しを計測する。
//!
//! 入力は `RecvChunk::Data` と同じく `Bytes` として setup で作り、計測区間に
//! `Vec<u8>` から `Bytes` への変換を含めない。

use std::hint::black_box;
use std::time::Duration;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use shiguredo_moqt::stream::decoder::SubgroupStreamDecoder;
use shiguredo_moqt::stream::subgroup::{SubgroupHeader, SubgroupIdMode, SubgroupObject};

const OBJECT_COUNT: usize = 32;
const SIZES: [usize; 6] = [100, 1024, 4096, 8192, 20480, 81920];

fn build_chunks(payload_size: usize, object_count: usize) -> Vec<Bytes> {
    let header = SubgroupHeader {
        track_alias: 1,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    let mut chunks = Vec::with_capacity(object_count);
    for index in 0..object_count {
        let mut chunk = Vec::new();
        if index == 0 {
            chunk.extend_from_slice(&header.encode());
        }
        let object = SubgroupObject {
            object_id_delta: 0,
            payload_length: payload_size as u64,
            status: None,
        };
        object
            .encode(false, None, &mut chunk)
            .expect("encode object");
        chunk.extend(std::iter::repeat_n(0xABu8, payload_size));
        chunks.push(Bytes::from(chunk));
    }
    chunks
}

fn decode_chunks(chunks: Vec<Bytes>, hold: bool) {
    let mut decoder = SubgroupStreamDecoder::new();
    let mut held = Vec::new();
    let mut header_decoded = false;
    let mut awaiting_payload = false;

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
                    if hold {
                        held.push(payload);
                    } else {
                        black_box(&payload);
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
    black_box(&held);
}

fn decode_hold(c: &mut Criterion) {
    let mut group = c.benchmark_group("decode_hold");
    group.sample_size(30);
    group.warm_up_time(Duration::from_secs(2));
    group.measurement_time(Duration::from_secs(5));
    for size in SIZES {
        group.bench_function(format!("{size}_drop"), |b| {
            b.iter_batched(
                || build_chunks(size, OBJECT_COUNT),
                |chunks| decode_chunks(chunks, false),
                BatchSize::SmallInput,
            );
        });
        group.bench_function(format!("{size}_hold"), |b| {
            b.iter_batched(
                || build_chunks(size, OBJECT_COUNT),
                |chunks| decode_chunks(chunks, true),
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, decode_hold);
criterion_main!(benches);
