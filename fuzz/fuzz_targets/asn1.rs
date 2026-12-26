//! Any ASN.1 modules, and any bytes as records in BER: errors, or columns that fit the schema.
//! In the input, a zero byte ends the modules, and the records follow.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::{Corpus, fuzz_target};
use protium::schema::asn1::Asn1Modules;
use protium::{CoderRegistry, ProtiumReader, ProtiumWriter};
use protium_fuzz::table;

fuzz_target!(|input: &[u8]| -> Corpus {
    let end = input
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(input.len());
    let records = input.get(end + 1..).unwrap_or_default();
    let Ok(text) = str::from_utf8(&input[..end]) else {
        return Corpus::Reject;
    };
    let mut modules = Asn1Modules::new();
    if modules.add(text).is_err() {
        return Corpus::Keep;
    }
    let registry = CoderRegistry::default();
    for name in modules.file_types().iter().take(3) {
        let Ok(decoder) = modules.ber_decoder(name) else {
            continue;
        };
        let decoder = decoder.skip_unknown(records.len() % 2 == 0);
        let schema = decoder.schema().clone();
        let writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema.clone(), &registry);
        let mut writer = writer.unwrap().with_threads(1);
        let mut reader = decoder.reader(records);
        let mut all = vec![Vec::new(); schema.columns.len()];
        while let Ok(Some(columns)) = reader.next_chunk(20) {
            if columns.first().is_none_or(|column| column.row_count() == 0) {
                break;
            }
            for ((spec, column), all) in schema.columns.iter().zip(columns).zip(&mut all) {
                all.extend(table::rows(&column));
                writer.write_column(&spec.name, column).unwrap();
            }
            writer.finish_stripe().unwrap();
        }
        if all.first().is_some_and(|rows| !rows.is_empty()) {
            let file = writer.finish().unwrap();
            let mut reader = ProtiumReader::new(file, &registry).unwrap();
            for (spec, all) in schema.columns.iter().zip(all) {
                assert_eq!(table::rows(&reader.read_column(&spec.name).unwrap()), all);
            }
        }
        // A type with alternatives can be read by alternative as well.
        let mut reader = decoder.reader(records);
        while let Ok(Some((kind, columns))) = reader.next_chunk_of_one_type(20) {
            assert_eq!(columns.len(), decoder.record_types()[kind].1.columns.len());
        }
    }
    Corpus::Keep
});
