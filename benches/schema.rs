//! Schema and column operations on the first 1,024 rows of each measurement table.
//! The Parquet reader and the copies needed to repeat a consuming call run outside the timer.

use std::hint::black_box;
use std::path::Path;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use protium::LogicalColumn;
use protium::schema::parquet::ParquetReader;

fn schema_benchmarks(c: &mut Criterion) {
    for name in ["dtu-4g", "ucc-4g"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("data")
            .join(format!("{name}.parquet"));
        let mut reader = ParquetReader::open(&path).unwrap();
        let chunk = reader.next_chunk(1024).unwrap().unwrap();
        let schema = reader.schema();
        assert_eq!(chunk.columns.len(), schema.columns.len());
        let parts: Vec<_> = chunk
            .columns
            .iter()
            .zip(&schema.columns)
            .map(|(values, spec)| values.clone().decompose(&spec.logical_type).unwrap())
            .collect();
        let mut group = c.benchmark_group(name);
        group.bench_function("validate", |b| {
            b.iter(|| black_box(schema).validate().unwrap())
        });
        group.bench_function("decompose", |b| {
            b.iter_batched(
                || chunk.columns.clone(),
                |columns| {
                    columns
                        .into_iter()
                        .zip(&schema.columns)
                        .map(|(values, spec)| values.decompose(&spec.logical_type).unwrap())
                        .collect::<Vec<_>>()
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function("compose", |b| {
            b.iter_batched(
                || parts.clone(),
                |columns| {
                    columns
                        .into_iter()
                        .zip(&schema.columns)
                        .map(|(parts, spec)| {
                            LogicalColumn::compose(parts, &spec.logical_type, chunk.rows).unwrap()
                        })
                        .collect::<Vec<_>>()
                },
                BatchSize::LargeInput,
            );
        });
        group.finish();
    }
}

criterion_group!(benches, schema_benchmarks);
criterion_main!(benches);
