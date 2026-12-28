use std::collections::HashMap;

use tempfile::NamedTempFile;

use crate::schema::encodings::default_encodings;
use crate::{
    ColumnData, ColumnSpec, DataType, DateUnit, FieldSpec, LogicalColumn, LogicalType, Schema,
};

use super::write::protium_schema_to_avsc_json;
use super::*;

fn mk_schema(columns: Vec<ColumnSpec>) -> Schema {
    Schema::new(columns)
}

fn number(data_type: DataType) -> LogicalType {
    LogicalType::Primitive { data_type }
}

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

fn record(fields: Vec<(&str, LogicalType)>) -> LogicalType {
    let fields = fields.into_iter().map(|(name, lt)| {
        let encodings = default_encodings(&lt);
        FieldSpec::new(name, lt, encodings)
    });
    LogicalType::Struct {
        fields: fields.collect(),
    }
}

fn union(variants: Vec<(&str, LogicalType)>) -> LogicalType {
    let variants = variants.into_iter().map(|(name, lt)| (name.into(), lt));
    LogicalType::Union {
        variants: variants.collect(),
    }
}

fn schema_of(columns: Vec<(&str, LogicalType)>) -> Schema {
    let specs = columns.into_iter().map(|(name, lt)| {
        let encodings = default_encodings(&lt);
        ColumnSpec::new(name, lt, encodings)
    });
    Schema::new(specs.collect())
}

/// The message for a column that cannot be written.
fn refused(name: &str, lt: LogicalType, column: LogicalColumn) -> String {
    let file = NamedTempFile::new().unwrap();
    let columns = HashMap::from([(name.to_owned(), column)]);
    write_avro_data(file.path(), &schema_of(vec![(name, lt)]), &columns)
        .expect_err("the column should be refused")
        .to_string()
}

#[test]
fn unsigned_numbers_too_large_for_avro_are_an_error_with_column_row_and_value() {
    let numbers = |v| LogicalColumn::Primitive(ColumnData::U64(v));
    let largest = i64::MAX as u64;
    assert_eq!(
        refused(
            "n",
            number(DataType::U64),
            numbers(vec![largest, largest + 1])
        ),
        "schema column 'n': row 2 has 9223372036854775808, which is too large for Avro: \
             it has no unsigned numbers; use Parquet or JSON instead"
    );

    // Row 1 is null, row 2 has three numbers.
    let lt = nullable(record(vec![("all", list(number(DataType::U64)))]));
    let column = LogicalColumn::Nullable {
        present: vec![false, true],
        value: Box::new(LogicalColumn::Struct {
            fields: vec![(
                "all".into(),
                LogicalColumn::List {
                    offsets: vec![0, 3],
                    values: Box::new(numbers(vec![1, 2, u64::MAX])),
                },
            )],
        }),
    };
    let message = refused("nested", lt, column);
    assert!(
        message.starts_with("schema column 'nested.all': row 2 has 18446744073709551615,"),
        "{message}"
    );

    let schema = schema_of(vec![("n", number(DataType::U64))]);
    let columns = HashMap::from([("n".to_owned(), numbers(vec![0, largest]))]);
    let file = NamedTempFile::new().unwrap();
    write_avro_data(file.path(), &schema, &columns).unwrap();
    let (_, back) = read_avro_data(file.path()).unwrap();
    assert_eq!(
        back["n"],
        LogicalColumn::Primitive(ColumnData::I64(vec![0, i64::MAX]))
    );
}

#[test]
fn names_and_types_that_avro_does_not_have_are_refused_before_writing() {
    let int = || number(DataType::I64);
    let same = union(vec![
        ("count", int()),
        ("size", number(DataType::U64)),
        ("name", LogicalType::Utf8),
    ]);
    let map = |key| LogicalType::Map {
        key: Box::new(key),
        value: Box::new(int()),
    };
    let name = "Avro does not allow this name, only letters (a-z, A-Z), digits and _, \
                    without a digit at the start; use Parquet or JSON instead";
    let refused = [
        ("s-GWAddress", int(), "s-GWAddress", name),
        ("LTE band", int(), "LTE band", name),
        ("4g", int(), "4g", name),
        ("größe", int(), "größe", name),
        (
            "a",
            list(record(vec![("b", nullable(record(vec![("c.d", int())])))])),
            "a.b.c.d",
            name,
        ),
        (
            "u",
            same,
            "u",
            "the variants 'count' and 'size' both have the type long in Avro, which allows \
                 every type only once in a union; use Parquet or JSON instead",
        ),
        (
            "u",
            record(vec![(
                "v",
                union(vec![
                    (
                        "day",
                        LogicalType::Date {
                            unit: DateUnit::Days,
                        },
                    ),
                    ("number", number(DataType::I32)),
                ]),
            )]),
            "u.v",
            "the variants 'day' and 'number' both have the type int in Avro, which allows \
                 every type only once in a union; use Parquet or JSON instead",
        ),
        (
            "u",
            union(vec![("a", nullable(int())), ("b", LogicalType::Utf8)]),
            "u.a",
            "Avro does not allow a value that can be null inside of another one or of a \
                 union; use JSON instead",
        ),
        (
            "u",
            nullable(LogicalType::Dictionary {
                inner: Box::new(nullable(LogicalType::Utf8)),
            }),
            "u",
            "Avro does not allow a value that can be null inside of another one or of a \
                 union; use JSON instead",
        ),
        (
            "u",
            union(vec![
                ("a", union(vec![("x", int()), ("y", LogicalType::Utf8)])),
                ("b", LogicalType::Bool),
            ]),
            "u.a",
            "Avro does not allow a union inside of a union; use Parquet or JSON instead",
        ),
        (
            "m",
            map(int()),
            "m",
            "the keys of its map are not text, and Avro has no others; use Parquet or JSON \
                 instead",
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (name, lt, path, reason) in refused {
        let file = dir.path().join("out.avro");
        // Checked before the data is looked at.
        let error = write_avro_data(&file, &schema_of(vec![(name, lt)]), &HashMap::new());
        assert_eq!(
            error.unwrap_err().to_string(),
            format!("schema column '{path}': {reason}")
        );
        assert!(!file.exists(), "'{path}' left a file");
    }
}

/// `depth` structs inside of each other, all of which can be null.
fn nested_records(depth: usize) -> (LogicalType, LogicalColumn) {
    let mut nested = (
        number(DataType::I64),
        LogicalColumn::Primitive(ColumnData::I64(vec![7])),
    );
    for _ in 0..depth {
        let (lt, column) = nested;
        nested = (
            nullable(record(vec![("a", lt)])),
            LogicalColumn::Nullable {
                present: vec![true],
                value: Box::new(LogicalColumn::Struct {
                    fields: vec![("a".into(), column)],
                }),
            },
        );
    }
    nested
}

#[test]
fn values_nested_too_deeply_for_the_avro_library_are_refused_before_writing() {
    let (lt, column) = nested_records(31);
    let schema = schema_of(vec![("a", lt)]);
    let columns = HashMap::from([("a".to_owned(), column)]);
    let file = NamedTempFile::new().unwrap();
    write_avro_data(file.path(), &schema, &columns).unwrap();
    let (_, back) = read_avro_data(file.path()).unwrap();
    assert_eq!(back, columns);

    let (lt, column) = nested_records(32);
    assert_eq!(
        refused("a", lt, column),
        "schema column 'a': its values are nested too deeply for Avro; \
             use Parquet or JSON instead"
    );
}

#[test]
fn entries_of_avro_maps_are_read_in_the_order_of_their_keys() {
    let lt = LogicalType::Map {
        key: Box::new(LogicalType::Utf8),
        value: Box::new(number(DataType::I64)),
    };
    let schema = schema_of(vec![("m", lt)]);
    let map = |keys: Vec<String>, values: Vec<i64>| LogicalColumn::Map {
        offsets: vec![0, 0, 20],
        keys: Box::new(LogicalColumn::utf8(keys).unwrap()),
        values: Box::new(LogicalColumn::Primitive(ColumnData::I64(values))),
    };
    let written = map(
        (0..20).rev().map(|i| format!("k{i:02}")).collect(),
        (0..20).rev().collect(),
    );
    let file = NamedTempFile::new().unwrap();
    let columns = HashMap::from([("m".to_owned(), written)]);
    write_avro_data(file.path(), &schema, &columns).unwrap();
    let (_, back) = read_avro_data(file.path()).unwrap();
    let want = map(
        (0..20).map(|i| format!("k{i:02}")).collect(),
        (0..20).collect(),
    );
    assert_eq!(back["m"], want);
}

/// The Avro library would keep one of them.
#[test]
fn entries_of_a_map_with_the_same_key_are_refused_for_avro() {
    let lt = list(LogicalType::Map {
        key: Box::new(LogicalType::Utf8),
        value: Box::new(number(DataType::I64)),
    });
    let maps = LogicalColumn::List {
        offsets: vec![0, 1, 2],
        values: Box::new(LogicalColumn::Map {
            offsets: vec![0, 1, 4],
            keys: Box::new(LogicalColumn::utf8(["a", "a", "b", "a"]).unwrap()),
            values: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3, 4]))),
        }),
    };
    assert_eq!(
        refused("m", lt, maps),
        "schema column 'm': row 2 has the key 'a' twice in a map, and Avro keeps only one \
             of them; use Parquet or JSON instead"
    );
}

#[test]
fn structs_with_the_same_name_get_names_of_their_own_in_avro() {
    let x = || record(vec![("x", number(DataType::I64))]);
    let schema = schema_of(vec![
        ("a", record(vec![("pos", x())])),
        ("b", record(vec![("pos", record(vec![("pos", x())]))])),
        ("pos", list(x())),
        // Would clash if only a number was added to the name of the field.
        ("pos_struct_2", x()),
        (
            "u",
            union(vec![("4g", x()), ("a-b", x()), ("a_b", x()), ("pos", x())]),
        ),
    ]);
    let json: serde_json::Value =
        serde_json::from_str(&protium_schema_to_avsc_json(&schema).unwrap()).unwrap();
    fn names(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(o) => {
                if o.get("type").is_some_and(|t| t == "record") {
                    out.push(o["name"].as_str().unwrap().to_owned());
                }
                let fields = o.get("fields").into_iter();
                let types = o.get("type").into_iter().chain(o.get("items"));
                fields.chain(types).for_each(|v| names(v, out));
            }
            serde_json::Value::Array(a) => a.iter().for_each(|v| names(v, out)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    names(&json, &mut found);
    assert_eq!(
        found,
        [
            "ProtiumRecord",
            "a_struct",
            "pos_struct",
            "b_struct",
            "pos_struct_2",
            "pos_struct_3",
            "pos_struct_4",
            "pos_struct_2_struct",
            "_4g_struct",
            "a_b_struct",
            "a_b_struct_2",
            "pos_struct_5",
        ]
    );
    apache_avro::Schema::parse_str(&json.to_string()).unwrap();
}

// 1. Round-trip flat record: int + string
#[test]
fn roundtrip_flat_record() {
    let lt_id = LogicalType::Primitive {
        data_type: DataType::I32,
    };
    let lt_label = LogicalType::Utf8;
    let schema = mk_schema(vec![
        ColumnSpec::new("id", lt_id.clone(), default_encodings(&lt_id)),
        ColumnSpec::new("label", lt_label.clone(), default_encodings(&lt_label)),
    ]);

    let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
    cols.insert(
        "id".into(),
        LogicalColumn::Primitive(ColumnData::I32(vec![1, 2, 3, 4, 5])),
    );
    cols.insert(
        "label".into(),
        LogicalColumn::utf8(["alpha", "beta", "gamma", "delta", "epsilon"]).unwrap(),
    );

    let tmp = NamedTempFile::new().unwrap();
    write_avro_data(tmp.path(), &schema, &cols).expect("write_avro_data failed");

    let (schema2, cols2) = read_avro_data(tmp.path()).expect("read_avro_data failed");
    assert_eq!(schema2.columns.len(), 2);

    let ids = match &cols2["id"] {
        LogicalColumn::Primitive(ColumnData::I32(v)) => v.clone(),
        other => panic!("expected I32, got {other:?}"),
    };
    assert_eq!(ids, vec![1, 2, 3, 4, 5]);

    let labels = match &cols2["label"] {
        LogicalColumn::Utf8(v) => v.clone(),
        other => panic!("expected Utf8, got {other:?}"),
    };
    assert_eq!(labels, vec!["alpha", "beta", "gamma", "delta", "epsilon"]);
}

// 2. Round-trip nullable: Nullable<I64>
#[test]
fn roundtrip_nullable_i64() {
    let lt_inner = LogicalType::Primitive {
        data_type: DataType::I64,
    };
    let lt = LogicalType::Nullable {
        inner: Box::new(lt_inner),
    };
    let schema = mk_schema(vec![ColumnSpec::new(
        "maybe_long",
        lt.clone(),
        default_encodings(&lt),
    )]);

    let present = vec![true, false, true, true, false];
    let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
    cols.insert(
        "maybe_long".into(),
        LogicalColumn::Nullable {
            present: present.clone(),
            value: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![10, 30, 40]))),
        },
    );

    let tmp = NamedTempFile::new().unwrap();
    write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

    let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
    match &cols2["maybe_long"] {
        LogicalColumn::Nullable { present: p2, value } => {
            assert_eq!(*p2, present);
            match value.as_ref() {
                LogicalColumn::Primitive(ColumnData::I64(v)) => {
                    assert_eq!(*v, vec![10, 30, 40]);
                }
                other => panic!("expected I64 values, got {other:?}"),
            }
        }
        other => panic!("expected Nullable, got {other:?}"),
    }
}

// 3. Round-trip nested record: Struct { id: I64, address: Struct { city, zip } }
#[test]
fn roundtrip_nested_struct() {
    let lt_id = LogicalType::Primitive {
        data_type: DataType::I64,
    };
    let lt_city = LogicalType::Utf8;
    let lt_zip = LogicalType::Utf8;
    let lt_addr = LogicalType::Struct {
        fields: vec![
            FieldSpec::new("city", lt_city.clone(), default_encodings(&lt_city)),
            FieldSpec::new("zip", lt_zip.clone(), default_encodings(&lt_zip)),
        ],
    };
    let schema = mk_schema(vec![
        ColumnSpec::new("id", lt_id.clone(), default_encodings(&lt_id)),
        ColumnSpec::new("address", lt_addr.clone(), default_encodings(&lt_addr)),
    ]);

    let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
    cols.insert(
        "id".into(),
        LogicalColumn::Primitive(ColumnData::I64(vec![100, 200])),
    );
    cols.insert(
        "address".into(),
        LogicalColumn::Struct {
            fields: vec![
                (
                    "city".into(),
                    LogicalColumn::utf8(["Paris", "Berlin"]).unwrap(),
                ),
                (
                    "zip".into(),
                    LogicalColumn::utf8(["75001", "10115"]).unwrap(),
                ),
            ],
        },
    );

    let tmp = NamedTempFile::new().unwrap();
    write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

    let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
    match &cols2["address"] {
        LogicalColumn::Struct { fields } => {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].0, "city");
            assert!(
                matches!(&fields[0].1, LogicalColumn::Utf8(v) if *v == vec!["Paris", "Berlin"])
            );
            assert_eq!(fields[1].0, "zip");
            assert!(matches!(&fields[1].1, LogicalColumn::Utf8(v) if *v == vec!["75001", "10115"]));
        }
        other => panic!("expected Struct, got {other:?}"),
    }
}

#[test]
fn rows_are_written_when_the_first_field_has_no_fields() {
    let number = LogicalType::Primitive {
        data_type: DataType::I64,
    };
    let empty = LogicalType::Struct { fields: vec![] };
    let lt = LogicalType::Struct {
        fields: vec![
            FieldSpec::new("empty", empty, vec![]),
            FieldSpec::new("n", number.clone(), default_encodings(&number)),
        ],
    };
    let schema = mk_schema(vec![ColumnSpec::new("s", lt, vec![])]);
    let column = LogicalColumn::Struct {
        fields: vec![
            ("empty".into(), LogicalColumn::Struct { fields: vec![] }),
            (
                "n".into(),
                LogicalColumn::Primitive(ColumnData::I64(vec![1, 2])),
            ),
        ],
    };
    let columns = HashMap::from([("s".to_string(), column)]);

    let tmp = NamedTempFile::new().unwrap();
    write_avro_data(tmp.path(), &schema, &columns).expect("write failed");

    let (_, read) = read_avro_data(tmp.path()).expect("read failed");
    assert_eq!(read["s"].row_count(), 2);
}

// 4. Round-trip array: List<I64>
#[test]
fn roundtrip_list_i64() {
    let lt_inner = LogicalType::Primitive {
        data_type: DataType::I64,
    };
    let lt = LogicalType::List {
        inner: Box::new(lt_inner),
    };
    let schema = mk_schema(vec![ColumnSpec::new(
        "nums",
        lt.clone(),
        default_encodings(&lt),
    )]);

    let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
    cols.insert(
        "nums".into(),
        LogicalColumn::List {
            offsets: vec![0, 3, 3, 5],
            values: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![
                10, 20, 30, 40, 50,
            ]))),
        },
    );

    let tmp = NamedTempFile::new().unwrap();
    write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

    let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
    match &cols2["nums"] {
        LogicalColumn::List { offsets, values } => {
            assert_eq!(*offsets, vec![0, 3, 3, 5]);
            assert!(
                matches!(values.as_ref(), LogicalColumn::Primitive(ColumnData::I64(v)) if *v == vec![10, 20, 30, 40, 50])
            );
        }
        other => panic!("expected List, got {other:?}"),
    }
}

// 5. Round-trip map: Map<Utf8, I64>
#[test]
fn roundtrip_map_utf8_i64() {
    let lt = LogicalType::Map {
        key: Box::new(LogicalType::Utf8),
        value: Box::new(LogicalType::Primitive {
            data_type: DataType::I64,
        }),
    };
    let schema = mk_schema(vec![ColumnSpec::new(
        "scores",
        lt.clone(),
        default_encodings(&lt),
    )]);

    // 2 rows: {"a": 1, "b": 2} and {"c": 3}
    let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
    cols.insert(
        "scores".into(),
        LogicalColumn::Map {
            offsets: vec![0, 2, 3],
            keys: Box::new(LogicalColumn::utf8(["a", "b", "c"]).unwrap()),
            values: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3]))),
        },
    );

    let tmp = NamedTempFile::new().unwrap();
    write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

    let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
    match &cols2["scores"] {
        LogicalColumn::Map {
            offsets,
            keys,
            values,
        } => {
            assert_eq!(offsets.len(), 3);
            assert_eq!(offsets[0], 0);
            assert_eq!(offsets[2], 3);
            assert!(matches!(keys.as_ref(), LogicalColumn::Utf8(_)));
            assert!(matches!(
                values.as_ref(),
                LogicalColumn::Primitive(ColumnData::I64(_))
            ));
        }
        other => panic!("expected Map, got {other:?}"),
    }
}
