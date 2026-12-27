//! Coders after each other, alone and in pages: they give back the values that they got, and
//! any other bytes are errors or other values.
#![no_main]

use arbitrary::Unstructured;
use libfuzzer_sys::{Corpus, fuzz_target};
use protium::{CoderRegistry, ColumnData, DataType, LogicalColumn, Pipeline};
use protium_fuzz::table::{below, coders, column_data, number_type, rows};

/// The last one is more than one run of equal values can have.
const ROWS: [usize; 9] = [0, 1, 2, 7, 64, 65, 200, 1025, 20_000];

fn same(a: &ColumnData, b: &ColumnData) -> bool {
    let text = |data: &ColumnData| rows(&LogicalColumn::Primitive(data.clone()));
    a.data_type() == b.data_type() && text(a) == text(b)
}

fn run(u: &mut Unstructured) -> Option<()> {
    let input_type = match below(u, 6) {
        0 => DataType::Bytes,
        _ => number_type(u),
    };
    let registry = CoderRegistry::default();
    let mut stages = Vec::new();
    let mut stage_type = input_type;
    for spec in coders(u) {
        let stage = registry.build(&spec, stage_type).ok()?;
        stage_type = stage.produced_output_type();
        stages.push(stage);
    }
    let pipeline = Pipeline::new(input_type, stages).ok()?;
    match below(u, 3) {
        0 => {
            let rows = ROWS[below(u, ROWS.len())];
            let data = column_data(u, input_type, rows).ok()?;
            let encoded = pipeline.encode(data.clone()).ok()?;
            assert!(same(&pipeline.decode(encoded).unwrap(), &data), "{data:?}");
        }
        1 => {
            let mut pages = Vec::new();
            for _ in 0..1 + below(u, 4) {
                let rows = ROWS[below(u, ROWS.len())];
                pages.push(column_data(u, input_type, rows).ok()?);
            }
            let (shared, encoded) = pipeline.encode_pages(pages.clone()).ok()?;
            let decoded = pipeline.decode_pages(&shared, encoded).unwrap();
            assert_eq!(decoded.len(), pages.len());
            assert!(
                decoded.iter().zip(&pages).all(|(a, b)| same(a, b)),
                "{pages:?}"
            );
        }
        _ if stage_type != DataType::Bytes => return None,
        _ => {
            let shared = below(u, u.len().min(64) + 1);
            let shared = u.bytes(shared).ok()?;
            let bytes = u.bytes(u.len()).ok()?;
            let _ = pipeline.decode(ColumnData::Bytes(bytes.to_vec()));
            let (a, b) = bytes.split_at(bytes.len() / 2);
            let _ = pipeline.decode_pages(shared, vec![a.to_vec(), b.to_vec()]);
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
