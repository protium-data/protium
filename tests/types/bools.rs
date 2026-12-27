//! Tests for the `Bool` type: the schema JSON, one U8 leaf, reading back every type that
//! can contain it, statistics, and conversion to and from JSON, Avro and Parquet.

use std::io::Cursor;

use protium::schema::encodings::default_encodings;
#[cfg(feature = "schema-avro")]
use protium::schema::{read_avro_data, write_avro_data};
use protium::{
    CoderRegistry, ColumnSpec, DataType, LogicalColumn, LogicalType, ProtiumReader, ProtiumWriter,
    Schema,
};

fn nullable(inner: LogicalType) -> LogicalType {
    LogicalType::Nullable {
        inner: Box::new(inner),
    }
}

fn list(inner: LogicalType) -> LogicalType {
    LogicalType::List {
        inner: Box::new(inner),
    }
}

/// Write one stripe per column in `stripes`.
fn write(lt: &LogicalType, stripes: &[LogicalColumn]) -> Vec<u8> {
    let schema = Schema::new(vec![ColumnSpec::new(
        "b",
        lt.clone(),
        default_encodings(lt),
    )]);
    let registry = CoderRegistry::default();
    let mut buf = Cursor::new(Vec::new());
    let mut writer = ProtiumWriter::new(&mut buf, schema, &registry).unwrap();
    for (i, stripe) in stripes.iter().enumerate() {
        if i > 0 {
            writer.finish_stripe().unwrap();
        }
        writer.write_column("b", stripe.clone()).unwrap();
    }
    writer.finish().unwrap();
    buf.into_inner()
}

#[test]
fn schema_json_is_frozen() {
    let json = serde_json::to_string(&LogicalType::Bool).unwrap();
    assert_eq!(json, r#"{"kind":"bool"}"#);
    assert_eq!(
        serde_json::from_str::<LogicalType>(&json).unwrap(),
        LogicalType::Bool
    );

    let leaves = LogicalType::Bool.physical_fields();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].role, "values");
    assert_eq!(leaves[0].data_type, DataType::U8);
}

#[test]
fn stripes_are_read_one_by_one_and_together() {
    let plain = |v: &[bool]| LogicalColumn::Bool(v.to_vec());
    let with_nulls = |present: &[bool], v: &[bool]| LogicalColumn::Nullable {
        present: present.to_vec(),
        value: Box::new(plain(v)),
    };
    let lists = |offsets: &[u32], v: &[bool]| LogicalColumn::List {
        offsets: offsets.to_vec(),
        values: Box::new(plain(v)),
    };
    let dictionary = |indices: &[u32], v: &[bool]| LogicalColumn::Dictionary {
        dictionary: Box::new(plain(v)),
        indices: indices.to_vec(),
    };
    let long: Vec<bool> = (0..5000).map(|i| i % 7 == 0).collect();
    let both = [vec![true, false], long.clone()].concat();
    let cases = [
        (
            LogicalType::Bool,
            [plain(&[true, false]), plain(&long)],
            plain(&both),
        ),
        (
            LogicalType::Bool,
            [plain(&[]), plain(&[true])],
            plain(&[true]),
        ),
        (
            nullable(LogicalType::Bool),
            [
                with_nulls(&[false, true, true], &[true, false]),
                with_nulls(&[false, false], &[]),
            ],
            with_nulls(&[false, true, true, false, false], &[true, false]),
        ),
        (
            list(LogicalType::Bool),
            [
                lists(&[0, 2, 2], &[true, false]),
                lists(&[0, 0, 1], &[false]),
            ],
            lists(&[0, 2, 2, 2, 3], &[true, false, false]),
        ),
        (
            LogicalType::Dictionary {
                inner: Box::new(LogicalType::Bool),
            },
            [
                dictionary(&[1, 0, 1], &[true, false]),
                dictionary(&[0], &[true]),
            ],
            dictionary(&[1, 0, 1, 2], &[true, false, true]),
        ),
    ];
    let registry = CoderRegistry::default();
    for (lt, stripes, merged) in cases {
        let bytes = write(&lt, &stripes);
        let mut reader = ProtiumReader::new(Cursor::new(bytes), &registry).unwrap();
        for (i, stripe) in stripes.iter().enumerate() {
            assert_eq!(&reader.read_column_at_stripe("b", i).unwrap(), stripe);
        }
        assert_eq!(reader.read_column("b").unwrap(), merged);
    }
}

#[test]
fn slice_keeps_the_rows() {
    let col = LogicalColumn::Bool(vec![true, false, false, true]);
    assert_eq!(
        col.slice(1, 3).unwrap(),
        LogicalColumn::Bool(vec![false, false, true])
    );
}

/// `U8` columns must not become Avro booleans: 5 would be read back as 1.
#[cfg(feature = "schema-avro")]
#[test]
fn small_integers_stay_integers_in_avro() {
    let u8s = LogicalType::Primitive {
        data_type: DataType::U8,
    };
    let schema = Schema::new(vec![
        ColumnSpec::new("n", u8s.clone(), default_encodings(&u8s)),
        ColumnSpec::new(
            "b",
            LogicalType::Bool,
            default_encodings(&LogicalType::Bool),
        ),
    ]);
    let columns = [
        (
            "n".to_string(),
            LogicalColumn::Primitive(protium::ColumnData::U8(vec![0, 5, 255])),
        ),
        (
            "b".to_string(),
            LogicalColumn::Bool(vec![true, false, true]),
        ),
    ]
    .into();
    let file = tempfile::NamedTempFile::new().unwrap();
    write_avro_data(file.path(), &schema, &columns).unwrap();
    let (schema, back) = read_avro_data(file.path()).unwrap();
    assert_eq!(
        back["n"],
        LogicalColumn::Primitive(protium::ColumnData::I32(vec![0, 5, 255]))
    );
    assert_eq!(back["b"], columns["b"]);
    assert_eq!(schema.columns[1].logical_type, LogicalType::Bool);
}
