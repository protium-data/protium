//! Bloom filters: written only on request, stored outside the footer, and read
//! only when asked for.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Cursor;

use protium::schema::encodings::default_encodings;
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, ContainmentFilter, DataType, DateUnit,
    FieldSpec, LogicalColumn, LogicalType, MinMaxValue, ProtiumError, ProtiumReader, ProtiumWriter,
    Schema, TimeUnit, f16, filter_might_contain_mmv,
};

const STRIPES: i64 = 3;
const ROWS: i64 = 1000;

fn ints() -> Vec<CoderSpec> {
    vec![
        CoderSpec::new("delta"),
        CoderSpec::new("leb128"),
        CoderSpec::new("zstd"),
    ]
}

fn i64_type() -> LogicalType {
    LogicalType::Primitive {
        data_type: DataType::I64,
    }
}

/// `id` and `other` have 1000 distinct values per stripe, `kind` has 5.
fn schema() -> Schema {
    Schema::new(vec![
        ColumnSpec::new("id", i64_type(), vec![ints()]),
        ColumnSpec::new("kind", i64_type(), vec![ints()]),
        ColumnSpec::new("other", i64_type(), vec![ints()]),
    ])
}

fn write(bloom: &[&str]) -> Vec<u8> {
    let registry = CoderRegistry::default();
    let mut w = ProtiumWriter::new(Cursor::new(Vec::new()), schema(), &registry)
        .unwrap()
        .with_bloom_filters(bloom)
        .unwrap();
    for stripe in 0..STRIPES {
        if stripe > 0 {
            w.finish_stripe().unwrap();
        }
        let ids: Vec<i64> = (0..ROWS).map(|i| i * STRIPES + stripe).collect();
        let kinds = ids.iter().map(|i| i % 5).collect();
        for (name, values) in [("id", ids.clone()), ("kind", kinds), ("other", ids)] {
            w.write_column(name, LogicalColumn::Primitive(ColumnData::I64(values)))
                .unwrap();
        }
    }
    w.finish().unwrap().into_inner()
}

fn open(bytes: &[u8]) -> ProtiumReader<Cursor<&[u8]>> {
    ProtiumReader::new(Cursor::new(bytes), &CoderRegistry::default()).unwrap()
}

fn filter(
    r: &mut ProtiumReader<Cursor<&[u8]>>,
    stripe: usize,
    name: &str,
) -> Option<ContainmentFilter> {
    r.stripe_column_filter(stripe, name).unwrap().remove(0)
}

#[test]
fn only_requested_columns_get_bloom_filters() {
    let plain = write(&[]);
    let mut r = open(&plain);
    assert_eq!(r.bloom_filter_bytes().unwrap(), 0);
    assert!(filter(&mut r, 0, "id").is_none());
    assert!(matches!(
        filter(&mut r, 0, "kind"),
        Some(ContainmentFilter::DistinctSet(set)) if set.len() == 5
    ));

    let with = write(&["id", "kind"]);
    let mut r = open(&with);
    assert!(matches!(
        filter(&mut r, 0, "id"),
        Some(ContainmentFilter::Bloom { .. })
    ));
    assert!(
        matches!(
            filter(&mut r, 0, "kind"),
            Some(ContainmentFilter::DistinctSet(_))
        ),
        "an exact set is smaller and better than a Bloom filter"
    );
    assert!(filter(&mut r, 0, "other").is_none());

    // The filters are the only difference, and they do not grow the footer by
    // more than their locations.
    let bloom_bytes = r.bloom_filter_bytes().unwrap();
    let ((h0, b0, f0), (h1, b1, f1)) = (open(&plain).region_sizes(), r.region_sizes());
    assert_eq!(h0, h1);
    assert_eq!(b0 + bloom_bytes, b1);
    assert!(f1 - f0 < 200, "footer grew from {f0} to {f1}");
}

/// The filters of a file with one column and one stripe.
fn filters_of(lt: LogicalType, values: LogicalColumn, bloom: bool) -> Vec<bool> {
    let encodings = default_encodings(&lt);
    let schema = Schema::new(vec![ColumnSpec::new("x", lt, encodings)]);
    let registry = CoderRegistry::default();
    let mut writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema, &registry).unwrap();
    if bloom {
        writer = writer.with_bloom_filters(&["x"]).unwrap();
    }
    writer.write_column("x", values).unwrap();
    let bytes = writer.finish().unwrap().into_inner();
    let filters = open(&bytes).stripe_column_filter(0, "x").unwrap();
    let is_set = |f| matches!(f, ContainmentFilter::DistinctSet(set) if set.len() == 100);
    filters.into_iter().flatten().map(is_set).collect()
}

/// All values say more than a Bloom filter, and are often smaller.
#[test]
fn few_values_are_stored_instead_of_a_bloom_filter() {
    let values = LogicalColumn::Primitive(ColumnData::I64((0..1000).map(|i| i % 100).collect()));
    assert_eq!(filters_of(i64_type(), values.clone(), true), [true]);
    assert!(filters_of(i64_type(), values, false).is_empty());
}

#[test]
fn entries_of_a_dictionary_stand_for_all_rows() {
    let entries = LogicalColumn::Primitive(ColumnData::I64((0..100).collect()));
    let nullable = LogicalType::Nullable {
        inner: Box::new(i64_type()),
    };
    for (inner, entries) in [
        (i64_type(), entries.clone()),
        (
            nullable,
            LogicalColumn::Nullable {
                present: (0..101).map(|i| i < 100).collect(),
                value: Box::new(entries),
            },
        ),
    ] {
        let count = entries.row_count() as u32;
        let values = LogicalColumn::Dictionary {
            dictionary: Box::new(entries),
            indices: (0..2000).map(|row| row % count).collect(),
        };
        let lt = LogicalType::Dictionary {
            inner: Box::new(inner),
        };
        assert_eq!(filters_of(lt.clone(), values, false), [true], "{lt:?}");
    }
}

#[test]
fn bloom_filters_separate_stripes() {
    let bytes = write(&["id"]);
    let mut r = open(&bytes);
    let filters: Vec<ContainmentFilter> = (0..STRIPES as usize)
        .map(|s| filter(&mut r, s, "id").unwrap())
        .collect();
    let mut false_positives = 0;
    for value in 0..ROWS * STRIPES {
        for (stripe, f) in filters.iter().enumerate() {
            let hit = filter_might_contain_mmv(f, &MinMaxValue::I64(value));
            if value % STRIPES == stripe as i64 {
                assert!(hit, "stripe {stripe} contains {value}");
            } else {
                false_positives += i64::from(hit);
            }
        }
    }
    // Sized for 1 %.
    let rate = false_positives as f64 / (ROWS * STRIPES * (STRIPES - 1)) as f64;
    assert!(rate < 0.02, "false-positive rate {rate}");
}

fn float_filter(first: f32, others: u16, data_type: DataType) -> ContainmentFilter {
    let values = (1..=others).flat_map(|v| [f32::from(v); 20]);
    let values = std::iter::once(first).chain(values);
    let values = match data_type {
        DataType::F16 => ColumnData::F16(values.map(f16::from_f32).collect()),
        DataType::F32 => ColumnData::F32(values.collect()),
        _ => ColumnData::F64(values.map(f64::from).collect()),
    };
    let lt = LogicalType::Primitive { data_type };
    let encodings = protium::schema::encodings::default_encodings(&lt);
    let schema = Schema::new(vec![ColumnSpec::new("x", lt, encodings)]);
    let mut w = ProtiumWriter::new(Cursor::new(Vec::new()), schema, &CoderRegistry::default())
        .unwrap()
        .with_bloom_filters(&["x"])
        .unwrap();
    w.write_column("x", LogicalColumn::Primitive(values))
        .unwrap();
    let bytes = w.finish().unwrap().into_inner();
    filter(&mut open(&bytes), 0, "x").unwrap()
}

#[test]
fn filters_cannot_rule_out_non_finite_values() {
    for number in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
        for (ty, key) in [
            (DataType::F16, MinMaxValue::F16(number)),
            (DataType::F32, MinMaxValue::F32(number)),
            (DataType::F64, MinMaxValue::F64(f64::from(number))),
        ] {
            for count in [10, 300] {
                let filter = float_filter(number, count, ty);
                assert!(filter_might_contain_mmv(&filter, &key), "{key:?}, {count}");
            }
        }
    }
}

/// `0.0 = -0.0` is true, but their bytes are not the same.
#[test]
fn both_zeros_are_found() {
    for zero in [0.0, -0.0] {
        for (data_type, value) in [
            (DataType::F16, MinMaxValue::F16 as fn(f32) -> MinMaxValue),
            (DataType::F32, MinMaxValue::F32),
            (DataType::F64, |x| MinMaxValue::F64(x.into())),
        ] {
            let set = float_filter(zero, 10, data_type);
            let bloom = float_filter(zero, 300, data_type);
            assert!(matches!(set, ContainmentFilter::DistinctSet(_)));
            assert!(matches!(bloom, ContainmentFilter::Bloom { .. }));
            for filter in [&set, &bloom] {
                assert!(filter_might_contain_mmv(filter, &value(0.0)));
                assert!(filter_might_contain_mmv(filter, &value(-0.0)));
                assert!(!filter_might_contain_mmv(filter, &value(-1.0)));
            }
        }
    }
}

#[test]
fn repeated_values_do_not_enlarge_the_filter() {
    let schema = Schema::new(vec![ColumnSpec::new("id", i64_type(), vec![ints()])]);
    let registry = CoderRegistry::default();
    let mut w = ProtiumWriter::new(Cursor::new(Vec::new()), schema, &registry)
        .unwrap()
        .with_bloom_filters(&["id"])
        .unwrap();
    let values = (0..100_000).map(|i| i % 1000).collect();
    w.write_column("id", LogicalColumn::Primitive(ColumnData::I64(values)))
        .unwrap();
    let bytes = w.finish().unwrap().into_inner();
    // 1000 distinct values at 1.2 bytes each.
    let size = open(&bytes).bloom_filter_bytes().unwrap();
    assert!((1100..1300).contains(&size), "{size} bytes");
}

#[test]
fn long_values_do_not_fill_the_footer() {
    let schema = Schema::new(vec![ColumnSpec::new(
        "payload",
        LogicalType::Utf8,
        vec![vec![CoderSpec::new("leb128")], vec![CoderSpec::new("zstd")]],
    )]);
    let registry = CoderRegistry::default();
    let mut w = ProtiumWriter::new(Cursor::new(Vec::new()), schema, &registry).unwrap();
    let values = (0..100).map(|i| format!("{i}").repeat(2000));
    w.write_column("payload", LogicalColumn::utf8(values).unwrap())
        .unwrap();
    let bytes = w.finish().unwrap().into_inner();
    let filters = open(&bytes).stripe_column_filter(0, "payload").unwrap();
    assert_eq!(filters, vec![None, None]);
}

#[test]
fn unsupported_requests_are_rejected() {
    let schema = Schema::new(vec![
        ColumnSpec::new("id", i64_type(), vec![ints()]),
        ColumnSpec::new(
            "nested",
            LogicalType::Struct {
                fields: vec![FieldSpec::new("a", i64_type(), vec![ints()])],
            },
            vec![],
        ),
        ColumnSpec::new(
            "price",
            LogicalType::Decimal128 {
                precision: 10,
                scale: 2,
            },
            vec![ints(), ints()],
        ),
    ]);
    let registry = CoderRegistry::default();
    for (column, reason) in [
        ("missing", "not in schema"),
        ("nested", "cannot have a Bloom filter"),
        ("price", "cannot have a Bloom filter"),
    ] {
        let err = ProtiumWriter::new(Cursor::new(Vec::new()), schema.clone(), &registry)
            .unwrap()
            .with_bloom_filters(&["id", column])
            .unwrap_err();
        assert!(
            matches!(&err, ProtiumError::Schema { column: c, reason: r }
                if c == column && r.contains(reason)),
            "{column}: {err}"
        );
    }
}

#[test]
fn filters_disabled_wins_over_a_bloom_request() {
    let registry = CoderRegistry::default();
    let mut w = ProtiumWriter::new(Cursor::new(Vec::new()), schema(), &registry)
        .unwrap()
        .with_filters_disabled()
        .with_bloom_filters(&["id"])
        .unwrap();
    for name in ["id", "kind", "other"] {
        let values = (0..ROWS).collect();
        w.write_column(name, LogicalColumn::Primitive(ColumnData::I64(values)))
            .unwrap();
    }
    let bytes = w.finish().unwrap().into_inner();
    let mut r = open(&bytes);
    assert_eq!(r.bloom_filter_bytes().unwrap(), 0);
    assert!(filter(&mut r, 0, "kind").is_none());
}

#[test]
fn slices_keep_bloom_filters() {
    let bytes = write(&["id", "other"]);
    let sliced = open(&bytes)
        .project_to(
            &["other", "kind"],
            Cursor::new(Vec::new()),
            &CoderRegistry::default(),
        )
        .unwrap()
        .into_inner();
    let (mut source, mut slice) = (open(&bytes), open(&sliced));
    assert_eq!(
        source.bloom_filter_bytes().unwrap(),
        2 * slice.bloom_filter_bytes().unwrap()
    );
    for stripe in 0..STRIPES as usize {
        for name in ["other", "kind"] {
            assert_eq!(
                filter(&mut slice, stripe, name).unwrap(),
                filter(&mut source, stripe, name).unwrap(),
            );
        }
    }
    assert_eq!(
        slice.read_column("other").unwrap(),
        source.read_column("other").unwrap()
    );
}

#[test]
fn damaged_filter_is_reported_and_data_stays_readable() {
    let mut bytes = write(&["id"]);
    let (_, _, footer) = open(&bytes).region_sizes();
    let last_filter_byte = bytes.len() - footer as usize - 1;
    bytes[last_filter_byte] ^= 0xff;

    let mut r = open(&bytes);
    let last = STRIPES as usize - 1;
    assert!(r.stripe_column_filter(0, "id").is_ok());
    let err = r.stripe_column_filter(last, "id").unwrap_err();
    assert!(matches!(err, ProtiumError::Corrupted { .. }), "{err}");
    let err = err.to_string();
    assert!(err.contains("'id'") && err.contains("stripe 2"), "{err}");
    let copied = r.project_to(&["id"], Vec::new(), &CoderRegistry::default());
    assert_eq!(copied.unwrap_err().to_string(), err);
    assert!(r.read_column("id").is_ok());
    assert!(r.stripe_column_filter(last + 1, "id").is_err());
}

/// Sets and Bloom filters are asked with the values that statistics have.
#[test]
fn values_of_every_type_are_found() {
    use LogicalColumn as LC;
    use LogicalType as LT;
    use MinMaxValue as V;
    let (days, unit) = (DateUnit::Days, TimeUnit::Millis);
    let timezone = Some("UTC".to_owned());
    // Long, and with the same start.
    let blob = |n: i64| [&[7; 400][..], &n.to_be_bytes()].concat();
    let ints = |count: i64| (0..count).map(|n| n * 5 - 100);
    // A set needs 16 rows for each of its values.
    let rows = |count: i64| ints(count).flat_map(|n| [n; 16]);
    let columns = |count: i64| {
        let values: Vec<i64> = rows(count).collect();
        let dates = rows(count).map(|n| n as i32).collect();
        let datetime = LT::Datetime {
            unit,
            timezone: timezone.clone(),
        };
        let millis = DateUnit::Millis;
        [
            (LT::Date { unit: days }, LC::Date32 { values: dates }),
            (
                LT::Date { unit: millis },
                LC::Date64 {
                    values: values.clone(),
                },
            ),
            (
                datetime,
                LC::Datetime {
                    values: values.clone(),
                },
            ),
            (
                LT::Time { unit },
                LC::Time {
                    values: values.clone(),
                },
            ),
            (LT::Duration { unit }, LC::Duration { values }),
            (LT::Uuid, LC::Uuid(rows(count).map(|n| n as u128).collect())),
            (LT::Binary, LC::binary(rows(count).map(blob)).unwrap()),
        ]
    };
    let value = |column: usize, value: i64| match column {
        0 => V::Date { value, unit: days },
        1 => V::Date {
            value,
            unit: DateUnit::Millis,
        },
        2 => V::Datetime {
            value,
            unit,
            timezone: timezone.clone(),
        },
        3 => V::Time { value, unit },
        4 => V::Duration { value, unit },
        5 => V::Uuid(value as u128),
        _ => V::Binary(blob(value)),
    };
    let registry = CoderRegistry::default();
    for (count, bloom) in [(15, false), (1000, true)] {
        let columns = columns(count);
        let spec = |(i, (lt, _)): (usize, &(LogicalType, LogicalColumn))| {
            let leaves = lt.physical_fields();
            let encodings = leaves.iter().map(|leaf| match leaf.data_type {
                DataType::Bytes => vec![CoderSpec::new("zstd")],
                _ => vec![CoderSpec::new("pcodec")],
            });
            let encodings = encodings.take(lt.expected_encodings_len()).collect();
            let uuid = vec![vec![CoderSpec::new("uuid")]];
            let encodings = if *lt == LT::Uuid { uuid } else { encodings };
            ColumnSpec::new(i.to_string(), lt.clone(), encodings)
        };
        let schema = Schema::new(columns.iter().enumerate().map(spec).collect());
        let names: Vec<String> = (0..columns.len()).map(|i| i.to_string()).collect();
        let writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema, &registry).unwrap();
        let mut writer = writer.with_bloom_filters(&names).unwrap();
        for (name, (_, column)) in names.iter().zip(columns) {
            writer.write_column(name, column).unwrap();
        }
        let file = writer.finish().unwrap().into_inner();
        let mut reader = open(&file);
        for (i, name) in names.iter().enumerate() {
            let filters = reader.stripe_column_filter(0, name).unwrap();
            let filter = filters.into_iter().flatten().next().unwrap();
            let is_bloom = matches!(filter, ContainmentFilter::Bloom { .. });
            assert_eq!(is_bloom, bloom, "column {i}");
            let found = |n: i64| filter_might_contain_mmv(&filter, &value(i, n));
            assert!(ints(count).all(found), "column {i}");
            let wrong = ints(count).filter(|n| found(n + 1)).count();
            assert!(wrong < 50, "column {i}: {wrong} values too many");
        }
    }
}

#[test]
fn column_filters_agree_with_individual_stripes() {
    let bytes = write(&["id"]);
    let mut reader = open(&bytes);
    assert_eq!(reader.metadata().page_rows(), protium::DEFAULT_PAGE_ROWS);
    assert!(reader.column_filters("missing").is_err());
    for name in ["id", "kind", "other"] {
        let filters = reader.column_filters(name).unwrap();
        for keys in [vec![1, 2], vec![-1, -2], vec![0, 100, 2100]] {
            let keys: Vec<_> = keys.into_iter().map(MinMaxValue::I64).collect();
            let expected = (0..STRIPES as usize).map(|stripe| {
                filter(&mut reader, stripe, name)
                    .is_none_or(|f| keys.iter().any(|key| filter_might_contain_mmv(&f, key)))
            });
            assert!(filters.might_contain_any(&keys).eq(expected), "{name}");
        }
    }
}
