//! Isolate table I/O from process startup and format inference in the CLI.

use std::io::Cursor;
use std::path::Path;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use protium::schema::parquet::ParquetReader;
use protium::{CoderRegistry, LogicalColumn, ProtiumReader, ProtiumWriter, Schema};

fn write(schema: &Schema, columns: Vec<LogicalColumn>, registry: &CoderRegistry) -> Vec<u8> {
    assert_eq!(schema.columns.len(), columns.len());
    let mut writer = ProtiumWriter::new(Vec::new(), schema.clone(), registry).unwrap();
    for (spec, values) in schema.columns.iter().zip(columns) {
        writer.write_column(&spec.name, values).unwrap();
    }
    writer.finish().unwrap()
}

fn table_io(c: &mut Criterion) {
    let registry = CoderRegistry::default();
    for name in ["dtu-4g", "ucc-4g"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("data")
            .join(format!("{name}.parquet"));
        let read = || {
            let mut reader = ParquetReader::open(&path).unwrap();
            let chunk = reader.next_chunk(usize::MAX).unwrap().unwrap();
            (reader.schema().clone(), chunk)
        };
        let (schema, table) = read();
        let data = write(&schema, table.columns.clone(), &registry);
        let mut reader = ProtiumReader::new(Cursor::new(&data), &registry).unwrap();
        let speed = &table.columns[schema.column_index("Speed").unwrap()];
        assert_eq!(&reader.read_column("Speed").unwrap(), speed);

        // A fixed sequence keeps the page and offset distribution identical.
        let offsets: Vec<_> = (0..64).map(|i| (i * 104729) % table.rows).collect();
        for &row in &offsets {
            let start = row as u64;
            assert_eq!(
                reader.read_rows("Speed", start..start + 1).unwrap(),
                speed.slice(row, 1).unwrap()
            );
        }

        let mut group = c.benchmark_group(name);
        group.throughput(Throughput::Elements(table.rows as u64));
        group.bench_function("parquet", |b| b.iter(read));
        group.bench_function("write", |b| {
            b.iter_batched(
                || table.columns.clone(),
                |columns| write(&schema, columns, &registry),
                BatchSize::PerIteration,
            )
        });
        group.bench_function("read_column", |b| {
            b.iter(|| reader.read_column("Speed").unwrap())
        });
        group.throughput(Throughput::Elements(1));
        group.bench_function("read_row", |b| {
            let mut rows = offsets.iter().cycle();
            b.iter(|| {
                let row = *rows.next().unwrap() as u64;
                reader.read_rows("Speed", row..row + 1).unwrap()
            })
        });
        group.finish();
    }
}

criterion_group!(benches, table_io);
criterion_main!(benches);
