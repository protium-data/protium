//! Any text as CSV, as JSON and as an Avro schema: an error, or a schema that files can have.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::{Corpus, fuzz_target};
use protium::schema::avsc_to_schema;
use protium::schema::csv::schema_from_csv_str;
use protium::schema::json::schema_from_json_str;
use protium::{CoderRegistry, ProtiumWriter, Schema, schema_hash};

fuzz_target!(|text: &[u8]| -> Corpus {
    let Ok(text) = str::from_utf8(text) else {
        return Corpus::Reject;
    };
    let schemas = [
        schema_from_csv_str(text),
        schema_from_json_str(text),
        avsc_to_schema(text),
    ];
    for schema in schemas.into_iter().flatten() {
        let json = schema.to_json().unwrap();
        assert_eq!(Schema::from_json(&json).unwrap(), schema);
        schema_hash(&schema).unwrap();
        let registry = CoderRegistry::default();
        ProtiumWriter::new(Cursor::new(Vec::new()), schema, &registry).unwrap();
    }
    Corpus::Keep
});
