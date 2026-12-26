//! Columns that do not fit their type are errors, and never other values.

#![cfg(feature = "arrow")]

#[path = "../common/damaged.rs"]
mod damaged;

use protium::arrow::{decode_dictionaries, schema_to_arrow, to_arrow_array, to_arrow_array_as};
use protium::schema::encodings::default_encodings;
use protium::{ColumnSpec, Schema};

use damaged::damaged_columns;

#[test]
fn damaged_columns_are_no_arrow_arrays() {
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
