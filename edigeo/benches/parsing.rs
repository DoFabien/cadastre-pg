//! Benchmarks du parsing EDIGEO sur les archives de test

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use std::hint::black_box;
use std::path::Path;

fn bench_parse(c: &mut Criterion) {
    let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/2026-09/edigeo-39001000AB01.tar.bz2");
    let size = std::fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);

    let mut group = c.benchmark_group("parse");
    group.throughput(Throughput::Bytes(size));
    group.bench_function("archive complète (bzip2 + parsing)", |b| {
        b.iter(|| edigeo::parse(black_box(&archive)).unwrap())
    });

    let extracted = edigeo::archive::extract(&archive).unwrap();
    group.bench_function("parsing seul", |b| {
        b.iter(|| edigeo::parse_archive(black_box(&extracted)).unwrap())
    });
    group.finish();
}

criterion_group!(benches, bench_parse);
criterion_main!(benches);
