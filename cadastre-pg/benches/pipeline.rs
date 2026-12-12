//! Benchmarks de la conversion d'une archive en lignes PostGIS

use std::path::Path;

use cadastre_pg::config::Config;
use cadastre_pg::record::Encoder;
use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;

fn bench_encode(c: &mut Criterion) {
    let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../edigeo/tests/fixtures/2026-09/edigeo-39001000AB01.tar.bz2");
    let parsed = edigeo::parse(&archive).unwrap();
    let name = parsed.archive.clone().unwrap();
    let layout = Config::load("full").unwrap().layout().unwrap();

    let mut group = c.benchmark_group("encode");
    for (label, srid, precision) in [("EPSG:4326", 4326, 7), ("EPSG:2154 (natif)", 2154, 2)] {
        let encoder = Encoder::new(layout.clone(), srid, precision);
        group.bench_function(label, |b| {
            b.iter(|| encoder.encode(black_box(&parsed), &name, "bench").unwrap())
        });
    }
    group.finish();
}

criterion_group!(benches, bench_encode);
criterion_main!(benches);
