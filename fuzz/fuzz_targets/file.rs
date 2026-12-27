//! Any schema, metadata and data in a file: opening and reading it gives errors, or other
//! values where nothing can tell. It never panics, and a column always has as many rows as
//! the file says.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use protium::{CoderRegistry, ProtiumReader, Result};

fn read_all(file: &[u8]) -> Result<()> {
    let registry = CoderRegistry::default();
    let mut reader = ProtiumReader::new(Cursor::new(file), &registry)?;
    let rows = reader.row_count();
    // Equal values take no space, so few bytes can stand for more rows than fit in memory.
    if rows > 1 << 20 {
        return Ok(());
    }
    let names: Vec<String> = reader.column_names().map(str::to_owned).collect();
    let _ = (reader.shared_bytes(), reader.bloom_filter_bytes());
    let _ = (reader.column_byte_sizes(), reader.region_sizes());
    for name in names.iter().take(4) {
        for stripe in 0..reader.stripe_count().min(4) {
            if let Ok(column) = reader.read_column_at_stripe(name, stripe) {
                let rows = reader.stripe_row_count(stripe);
                assert_eq!(Some(column.row_count() as u64), rows, "{name}");
                protium_fuzz::table::rows(&column);
            }
            let _ = reader.stripe_column_stats(stripe, name);
            let _ = reader.stripe_column_filter(stripe, name);
            let _ = reader.stripe_column_groups(stripe);
        }
        let middle = rows / 3..rows / 2;
        if let Ok(column) = reader.read_rows(name, middle.clone()) {
            assert_eq!(column.row_count() as u64, middle.end - middle.start);
        }
        if let Ok(column) = reader.read_column(name) {
            assert_eq!(column.row_count() as u64, rows);
        }
    }
    for stripe in 0..reader.stripe_count().min(2) {
        let _ = reader.read_record_batch(stripe);
    }
    let some: Vec<&str> = names.iter().map(String::as_str).step_by(2).collect();
    reader.project_to(&some, Cursor::new(Vec::new()), &registry)?;
    Ok(())
}

fuzz_target!(|parts: &[u8]| {
    let _ = read_all(&protium_fuzz::parts::join(parts));
});
