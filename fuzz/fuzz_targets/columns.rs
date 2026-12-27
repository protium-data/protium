//! Columns of any types and with any values: what was written is read again, as a whole, by
//! stripe, by row, after a projection, and through Arrow. Statistics and filters never leave
//! out a value that is there. Columns whose parts do not fit together are refused.
#![no_main]

use std::cmp::Ordering;
use std::io::Cursor;

use arbitrary::Unstructured;
use libfuzzer_sys::{Corpus, fuzz_target};
use protium::arrow::{
    decode_dictionaries, from_arrow_array, schema_from_arrow, schema_to_arrow, to_arrow_array,
    to_arrow_array_as,
};
use protium::{
    CoderRegistry, LogicalColumn, MinMaxValue, ProtiumReader, ProtiumWriter, Result, Schema,
    filter_might_contain_mmv,
};
use protium_fuzz::table::{
    below, column, damage, one_kind_of_null, one_kind_of_null_in_arrow, rows, schema, values,
};

struct Options {
    page_rows: usize,
    bloom: bool,
}

fn write(
    schema: &Schema,
    stripes: &[Vec<LogicalColumn>],
    options: &Options,
    threads: usize,
) -> Result<Vec<u8>> {
    let registry = CoderRegistry::default();
    let writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema.clone(), &registry)?;
    let mut writer = writer
        .with_page_rows(options.page_rows)
        .with_threads(threads);
    if options.bloom {
        writer = writer.with_bloom_filters(&["c0"])?;
    }
    for (i, stripe) in stripes.iter().enumerate() {
        if i > 0 {
            writer.finish_stripe()?;
        }
        for (spec, data) in schema.columns.iter().zip(stripe) {
            writer.write_column(&spec.name, data.clone())?;
        }
    }
    Ok(writer.finish()?.into_inner())
}

fn compare(a: &MinMaxValue, b: &MinMaxValue) -> Ordering {
    use MinMaxValue as V;
    match (a, b) {
        (V::I8(a), V::I8(b)) => a.cmp(b),
        (V::I16(a), V::I16(b)) => a.cmp(b),
        (V::I32(a), V::I32(b)) => a.cmp(b),
        (V::I64(a), V::I64(b)) => a.cmp(b),
        (V::U8(a), V::U8(b)) => a.cmp(b),
        (V::U16(a), V::U16(b)) => a.cmp(b),
        (V::U32(a), V::U32(b)) => a.cmp(b),
        (V::U64(a), V::U64(b)) => a.cmp(b),
        (V::F16(a), V::F16(b)) | (V::F32(a), V::F32(b)) => a.total_cmp(b),
        (V::F64(a), V::F64(b)) => a.total_cmp(b),
        (V::Utf8(a), V::Utf8(b)) => a.cmp(b),
        (V::Binary(a), V::Binary(b)) => a.cmp(b),
        (V::Uuid(a), V::Uuid(b)) => a.cmp(b),
        (V::Date { value: a, .. }, V::Date { value: b, .. })
        | (V::Datetime { value: a, .. }, V::Datetime { value: b, .. })
        | (V::Time { value: a, .. }, V::Time { value: b, .. })
        | (V::Duration { value: a, .. }, V::Duration { value: b, .. }) => a.cmp(b),
        _ => panic!("values of different types: {a:?}, {b:?}"),
    }
}

fn run(u: &mut Unstructured) -> Option<()> {
    let options = Options {
        page_rows: [1, 3, 64, 16_384][below(u, 4)],
        bloom: below(u, 3) == 0,
    };
    let (threads, start, count) = (1 + below(u, 8), below(u, 300), below(u, 300));
    let schema = schema(u);
    let stripes = (0..1 + below(u, 3)).map(|_| {
        let rows = [1, 2, 3, 20, 100, 300][below(u, 6)];
        let columns = schema
            .columns
            .iter()
            .map(|spec| column(u, &spec.logical_type, rows));
        columns.collect::<arbitrary::Result<Vec<_>>>()
    });
    let mut stripes: Vec<_> = stripes.collect::<arbitrary::Result<_>>().ok()?;
    if below(u, 8) == 0 {
        let stripe = below(u, stripes.len());
        let column = below(u, schema.columns.len());
        if damage(u, &mut stripes[stripe][column]) {
            let written = write(&schema, &stripes, &options, 1);
            assert!(written.is_err(), "{:?}", stripes[stripe][column]);
        }
        return Some(());
    }
    // Some encodings do not fit the type or the data.
    let file = write(&schema, &stripes, &options, 1).ok()?;
    if threads > 6 {
        assert!(
            file == write(&schema, &stripes, &options, 3).unwrap(),
            "another file"
        );
    }

    let registry = CoderRegistry::default();
    let mut reader = ProtiumReader::new(Cursor::new(&file[..]), &registry).unwrap();
    let mut first_column = Vec::new();
    let plain = schema_to_arrow(&schema).map(|schema| decode_dictionaries(&schema, |_| true));
    for (c, spec) in schema.columns.iter().enumerate() {
        let mut all = Vec::new();
        for (s, stripe) in stripes.iter().enumerate() {
            let want = rows(&stripe[c]);
            let read = reader.read_column_at_stripe(&spec.name, s).unwrap();
            assert_eq!(rows(&read), want);
            if let Some(values) = values(&stripe[c], &spec.logical_type) {
                for leaf in reader.stripe_column_stats(s, &spec.name).unwrap() {
                    let in_order = |a, b| compare(a, b) != Ordering::Greater;
                    if let Some(low) = leaf.lower_bound() {
                        assert!(
                            values.iter().all(|v| in_order(low, v)),
                            "{low:?} {values:?}"
                        );
                    }
                    if let Some(high) = leaf.upper_bound() {
                        assert!(
                            values.iter().all(|v| in_order(v, high)),
                            "{high:?} {values:?}"
                        );
                    }
                }
                for filter in reader
                    .stripe_column_filter(s, &spec.name)
                    .unwrap()
                    .iter()
                    .flatten()
                {
                    let found = |v| filter_might_contain_mmv(filter, v);
                    assert!(values.iter().all(found), "{filter:?} {values:?}");
                }
            }
            if let Ok(array) = to_arrow_array(read.clone(), &spec.logical_type) {
                let back = from_arrow_array(&array, &spec.logical_type).unwrap();
                let same = one_kind_of_null(rows(&back)) == one_kind_of_null(want.clone());
                assert!(same, "through Arrow: {want:?}, {back:?}");

                let plain = plain.as_ref().unwrap();
                let plain_type = &schema_from_arrow(plain).unwrap().columns[c].logical_type;
                let target = plain.field(c).data_type();
                match to_arrow_array_as(read, &spec.logical_type, target) {
                    Ok(array) => {
                        let back = from_arrow_array(&array, plain_type).unwrap();
                        let found = one_kind_of_null_in_arrow(rows(&back));
                        let same = found == one_kind_of_null_in_arrow(want.clone());
                        assert!(same, "without dictionaries: {want:?}, {back:?}");
                    }
                    // Only dictionaries of unions can.
                    Err(e) => assert!(e.to_string().contains("unions cannot be null"), "{e}"),
                }
            }
            all.extend(want);
        }
        let read = reader.read_column(&spec.name).unwrap();
        assert_eq!(rows(&read), all, "the whole column");
        let (start, end) = (start.min(all.len()), (start + count).min(all.len()));
        let read = reader
            .read_rows(&spec.name, start as u64..end as u64)
            .unwrap();
        assert_eq!(rows(&read), all[start..end], "rows {start} to {end}");
        if c == 0 {
            first_column = all;
        }
    }

    let mut projected = Cursor::new(Vec::new());
    reader
        .project_to(&["c0"], &mut projected, &registry)
        .unwrap();
    let mut reader = ProtiumReader::new(projected, &registry).unwrap();
    assert_eq!(
        rows(&reader.read_column("c0").unwrap()),
        first_column,
        "after a projection"
    );
    Some(())
}

fuzz_target!(|input: &[u8]| -> Corpus {
    match run(&mut Unstructured::new(input)) {
        Some(()) => Corpus::Keep,
        None => Corpus::Reject,
    }
});
