//! Encodings that were chosen on some rows accept any other rows, and give them back.
#![no_main]

use std::io::Cursor;

use arbitrary::Unstructured;
use libfuzzer_sys::{Corpus, fuzz_target};
use protium::optimizer::{Optimizer, reshape_to_schema_type};
use protium::{CoderRegistry, ProtiumReader, ProtiumWriter};
use protium_fuzz::table::{below, column, logical_type, rows};

fn run(u: &mut Unstructured) -> Option<()> {
    let types: Vec<_> = (0..1 + below(u, 2)).map(|_| logical_type(u, 1)).collect();
    let names = ["c0", "c1"];
    let sizes = [1, 2, 20, 100, 200];
    let sample_rows = sizes[below(u, 5)];
    let other_rows = sizes[below(u, 5)];
    let mut sample = Vec::new();
    let mut other = Vec::new();
    for (name, lt) in names.iter().zip(&types) {
        sample.push((
            (*name).to_owned(),
            lt.clone(),
            column(u, lt, sample_rows).ok()?,
        ));
        other.push(column(u, lt, other_rows).ok()?);
    }
    let schema = Optimizer::new().with_threads(1).optimize(sample);
    let schema = schema.unwrap_or_else(|e| panic!("{e}: {types:?}"));

    let registry = CoderRegistry::default();
    let writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema.clone(), &registry).unwrap();
    let mut writer = writer.with_threads(1);
    for (spec, data) in schema.columns.iter().zip(&other) {
        let data = reshape_to_schema_type(data.clone(), &spec.logical_type).unwrap();
        writer.write_column(&spec.name, data).unwrap();
    }
    let file = writer.finish().unwrap().into_inner();
    let mut reader = ProtiumReader::new(Cursor::new(file), &registry).unwrap();
    for (spec, data) in schema.columns.iter().zip(&other) {
        assert_eq!(rows(&reader.read_column(&spec.name).unwrap()), rows(data));
    }
    Some(())
}

fuzz_target!(|input: &[u8]| -> Corpus {
    match run(&mut Unstructured::new(input)) {
        Some(()) => Corpus::Keep,
        None => Corpus::Reject,
    }
});
