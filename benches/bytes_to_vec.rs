//! `Bytes::to_vec`、`Bytes::clone`、`Vec::clone` の時間を比較する。
//!
//! unique は Shared 表現へ昇格していない `Bytes` を毎回作り直す。shared は 2 つの
//! ハンドルで共有している `Bytes` を毎回作り、計測中は両方を保持する。

use std::hint::black_box;
use std::time::Duration;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};

const SIZES: [usize; 8] = [100, 200, 400, 800, 1024, 4096, 8192, 20480];

fn unique_bytes(size: usize) -> Bytes {
    Bytes::from(vec![0xABu8; size])
}

fn shared_bytes(size: usize) -> (Bytes, Bytes) {
    let data = unique_bytes(size);
    let shared = data.clone();
    (shared, data)
}

fn bytes_to_vec(c: &mut Criterion) {
    let mut group = c.benchmark_group("bytes_to_vec");
    group.sample_size(30);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(1));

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
                |(bytes, keep)| {
                    let out = black_box(bytes.to_vec());
                    black_box(&keep);
                    out
                },
                BatchSize::SmallInput,
            );
        });
        group.bench_function(format!("shared_clone_{size}"), |b| {
            b.iter_batched(
                || shared_bytes(size),
                |(bytes, keep)| {
                    let out = black_box(bytes.clone());
                    black_box(&keep);
                    out
                },
                BatchSize::SmallInput,
            );
        });
        group.bench_function(format!("vec_clone_{size}"), |b| {
            b.iter_batched(
                || vec![0xABu8; size],
                |data| black_box(data.clone()),
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bytes_to_vec);
criterion_main!(benches);
