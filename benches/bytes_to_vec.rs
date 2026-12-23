//! `Bytes::to_vec`、`Bytes::clone`、`Vec::clone` の時間を比較する。

use std::hint::black_box;
use std::time::Duration;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};

const SIZES: [usize; 6] = [100, 200, 400, 800, 1024, 4096];

fn unique_bytes(size: usize) -> Bytes {
    Bytes::from(vec![0xABu8; size])
}

fn shared_bytes(size: usize) -> Bytes {
    let data = unique_bytes(size);
    let shared = data.clone();
    black_box(data);
    shared
}

fn bytes_to_vec(c: &mut Criterion) {
    let mut group = c.benchmark_group("bytes_to_vec");
    group.sample_size(30);
    group.warm_up_time(Duration::from_secs(2));
    group.measurement_time(Duration::from_secs(5));

    for size in SIZES {
        group.bench_function(format!("unique_to_vec_{size}"), |b| {
            b.iter_batched(
                || unique_bytes(size),
                |bytes| black_box(bytes.to_vec()),
                BatchSize::SmallInput,
            );
        });
        group.bench_function(format!("unique_clone_{size}"), |b| {
            b.iter_batched(
                || unique_bytes(size),
                |bytes| black_box(bytes.clone()),
                BatchSize::SmallInput,
            );
        });
        group.bench_function(format!("shared_to_vec_{size}"), |b| {
            b.iter_batched(
                || shared_bytes(size),
                |bytes| black_box(bytes.to_vec()),
                BatchSize::SmallInput,
            );
        });
        group.bench_function(format!("shared_clone_{size}"), |b| {
            b.iter_batched(
                || shared_bytes(size),
                |bytes| black_box(bytes.clone()),
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bytes_to_vec);
criterion_main!(benches);
