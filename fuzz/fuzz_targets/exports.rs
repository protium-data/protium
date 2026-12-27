//! Columns of any types as JSON, CSV, Avro and Parquet: an error, or a file that other readers
//! accept, with all rows. A column that has its type again after reading has its values too.
//! Columns whose parts do not fit together are refused.
#![no_main]

use std::collections::HashMap;
use std::path::PathBuf;

use arbitrary::Unstructured;
use libfuzzer_sys::{Corpus, fuzz_target};
use protium::arrow::to_arrow_array;
use protium::schema::csv::write_csv;
use protium::schema::json::{schema_from_json_str, write_json};
use protium::schema::parquet::{ParquetReader, write_parquet};
use protium::schema::{read_avro_data, write_avro};
use protium::{LogicalColumn, Schema};
use protium_fuzz::table::{below, column, damage, one_kind_of_null, rows_with_sorted_maps, schema};

/// A file that only this process has. Avro and Parquet files are read by their paths.
fn temporary_file(bytes: &[u8]) -> PathBuf {
    let name = format!("protium-fuzz-{}", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn compare(
    schema: &Schema,
    written: &HashMap<String, LogicalColumn>,
    read_schema: &Schema,
    read: &HashMap<String, LogicalColumn>,
) {
    for spec in &schema.columns {
        let (written, read) = (&written[&spec.name], &read[&spec.name]);
        assert_eq!(written.row_count(), read.row_count(), "{}", spec.name);
        if read_schema.column(&spec.name).unwrap().logical_type == spec.logical_type {
            let rows = |column| one_kind_of_null(rows_with_sorted_maps(column));
            assert_eq!(rows(read), rows(written), "{spec:?}");
        }
    }
}

fn run(u: &mut Unstructured) -> Option<()> {
    let format = below(u, 4);
    let count = [1, 2, 3, 20, 100][below(u, 5)];
    let schema = schema(u);
    let mut columns = HashMap::new();
    for spec in &schema.columns {
        columns.insert(
            spec.name.clone(),
            column(u, &spec.logical_type, count).ok()?,
        );
    }
    let mut out = Vec::new();
    if below(u, 8) == 0 {
        let spec = &schema.columns[below(u, schema.columns.len())];
        let column = columns.get_mut(&spec.name).unwrap();
        if damage(u, column) {
            let column = column.clone();
            let written = match format {
                0 => write_json(&schema, &columns, &mut out),
                1 => write_csv(&schema, &columns, &mut out),
                2 => write_avro(&schema, &columns, &mut out),
                _ => write_parquet(&schema, &columns, &mut out),
            };
            assert!(
                written.is_err(),
                "format {format}: {:?}, {column:?}",
                spec.logical_type
            );
            let array = to_arrow_array(column, &spec.logical_type);
            assert!(array.is_err(), "{:?}: {array:?}", spec.logical_type);
        }
        return Some(());
    }
    match format {
        0 => {
            write_json(&schema, &columns, &mut out).ok()?;
            let text = String::from_utf8(out).unwrap();
            assert_eq!(text.lines().count(), count);
            for line in text.lines() {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(record.as_object().unwrap().len(), schema.columns.len());
            }
            // Maps can have a key twice, or an empty one. Structs cannot.
            if let Err(error) = schema_from_json_str(&text) {
                let error = error.to_string();
                assert!(
                    error.contains("twice") || error.contains("empty"),
                    "{error}: {text}"
                );
            }
        }
        1 => {
            write_csv(&schema, &columns, &mut out).ok()?;
            let mut reader = csv::Reader::from_reader(&out[..]);
            // The reader does not return empty lines.
            if reader.headers().unwrap().len() > 1 {
                assert_eq!(reader.records().map(Result::unwrap).count(), count);
            }
        }
        2 => {
            write_avro(&schema, &columns, &mut out).ok()?;
            let path = temporary_file(&out);
            let (read_schema, read) = read_avro_data(&path).unwrap();
            compare(&schema, &columns, &read_schema, &read);
        }
        _ => {
            write_parquet(&schema, &columns, &mut out).ok()?;
            let mut reader = ParquetReader::open(&temporary_file(&out)).unwrap();
            let read_schema = reader.schema().clone();
            let chunk = reader.next_chunk(usize::MAX).unwrap().unwrap();
            let names = read_schema.columns.iter().map(|spec| spec.name.clone());
            let read = names.zip(chunk.columns).collect();
            compare(&schema, &columns, &read_schema, &read);
        }
    }
    Some(())
}

fuzz_target!(|input: &[u8]| -> Corpus {
    match run(&mut Unstructured::new(input)) {
        Some(()) => Corpus::Keep,
        None => Corpus::Reject,
    }
});
