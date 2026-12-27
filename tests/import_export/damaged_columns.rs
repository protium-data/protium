//! Columns that do not fit their type are errors, and never other values.

#![cfg(any(
    feature = "arrow",
    all(
        feature = "schema-csv",
        feature = "schema-json",
        feature = "schema-parquet",
        feature = "schema-avro"
    )
))]

#[path = "../common/damaged.rs"]
mod damaged;

use protium::schema::encodings::default_encodings;
use protium::{ColumnSpec, Schema};

use damaged::damaged_columns;

#[test]
#[cfg(feature = "arrow")]
fn damaged_columns_are_no_arrow_arrays() {
    use protium::arrow::{decode_dictionaries, schema_to_arrow, to_arrow_array, to_arrow_array_as};

    for (lt, column) in damaged_columns() {
        let result = to_arrow_array(column.clone(), &lt);
        assert!(result.is_err(), "{lt:?}: {column:?}");

        let spec = ColumnSpec::new("c", lt.clone(), default_encodings(&lt));
        let schema = schema_to_arrow(&Schema::new(vec![spec])).unwrap();
        let schema = decode_dictionaries(&schema, |_| true);
        let result = to_arrow_array_as(column.clone(), &lt, schema.field(0).data_type());
        assert!(result.is_err(), "{lt:?}: {column:?}");
    }
}

#[test]
#[cfg(all(
    feature = "schema-csv",
    feature = "schema-json",
    feature = "schema-parquet",
    feature = "schema-avro"
))]
fn damaged_columns_are_not_exported() {
    use protium::schema::{csv::write_csv, json::write_json, parquet::write_parquet, write_avro};
    use protium::{LogicalColumn, LogicalType};
    use std::collections::HashMap;

    let export = |schema: &Schema, columns: &HashMap<String, LogicalColumn>| {
        let mut files = [const { Vec::new() }; 4];
        let [csv, json, parquet, avro] = &mut files;
        let results = [
            write_csv(schema, columns, csv),
            write_json(schema, columns, json),
            write_parquet(schema, columns, parquet),
            write_avro(schema, columns, avro),
        ];
        for (result, file) in results.iter().zip(&files) {
            assert!(file.is_empty(), "{result:?}: {columns:?}");
        }
        results.map(|result| result.unwrap_err().to_string())
    };
    for (lt, column) in damaged_columns() {
        let spec = ColumnSpec::new("c", lt.clone(), default_encodings(&lt));
        let columns = HashMap::from([("c".to_owned(), column)]);
        let errors = export(&Schema::new(vec![spec]), &columns);
        // Avro and Parquet do not have some of the types.
        for error in &errors[..2] {
            assert!(error.contains("column 'c'"), "{error}");
            assert_eq!(*error, errors[0], "{columns:?}");
        }
    }
    // Every column is right, but not the table.
    let column = |rows| LogicalColumn::Bool(vec![true; rows]);
    let spec = |name| {
        ColumnSpec::new(
            name,
            LogicalType::Bool,
            default_encodings(&LogicalType::Bool),
        )
    };
    let schema = Schema::new(vec![spec("a"), spec("b")]);
    let mut columns = HashMap::from([("a".to_owned(), column(3)), ("b".to_owned(), column(2))]);
    for error in export(&schema, &columns) {
        let want = "column 'b': it has 2 rows, but the first column has 3";
        assert!(error.contains(want), "{error}");
    }
    columns.remove("b");
    for error in export(&schema, &columns) {
        assert!(
            error.contains("column 'b': the data does not have this column"),
            "{error}"
        );
    }
}
