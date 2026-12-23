//! `Bytes::to_vec`、`Bytes::clone`、`Vec::clone` の時間を比較する。

use std::hint::black_box;
use std::time::Duration;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};

const SIZES: [usize; 5] = [100, 1024, 4096, 8192, 20480];

fn shared_bytes(size: usize) -> Bytes {
    let data = Bytes::from(vec![0xABu8; size]);
    // 参照カウントを共有状態にしてから計測する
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
        group.bench_function(format!("to_vec_{size}"), |b| {
            b.iter_batched(
                || shared_bytes(size),
                |bytes| black_box(bytes.to_vec()),
                BatchSize::SmallInput,
            );
        });
        group.bench_function(format!("bytes_clone_{size}"), |b| {
            b.iter_batched(
                || shared_bytes(size),
                |bytes| black_box(bytes.clone()),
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
