//! Source-format → Protium schema conversion tools.
//!
//! Converts external schema and data formats into Protium [`crate::Schema`]
//! objects suitable for use with [`crate::ProtiumWriter`] / [`crate::ProtiumReader`].
//!
//! # Adapters (feature flags)
//!
//! | Feature | Module | Entry point |
//! |---|---|---|
//! | `schema-avro` *(default)* | `avro` | `avsc_to_schema` |
//! | `schema-csv` | `csv` | `csv::schema_from_csv` |
//! | `schema-json` | `json` | `json::schema_from_json` |
//! | `schema-parquet` | `parquet` | `parquet::schema_from_parquet` |
//! | `schema-asn1` | `asn1` | `asn1::Asn1Modules::schema`, `asn1::Asn1Modules::ber_decoder` |
//!
//! Cargo.toml examples:
//! ```toml
//! # All adapters:
//! protium = { version = "0.2", features = ["schema-avro", "schema-csv", "schema-json", "schema-parquet", "schema-asn1"] }
//! # CSV only (no Avro):
//! protium = { version = "0.2", default-features = false, features = ["schema-csv"] }
//! ```
//!
//! # Architecture
//!
//! The adapters read other formats into Protium's types, and write them back. They
//! are not needed to read and write `.protium` files.  Format-specific dependencies (e.g. `csv`, `parquet`) are optional
//! and stay out of the default dependency closure.
//!
//! # Default encoding policy
//!
//! All adapters call `encodings::default_encodings` — a single shared
//! module — to assign sensible per-type compression pipelines.  See that
//! module for the full policy table.

/// Shared default-encoding policy used by every format adapter.
///
/// See [`encodings::default_encodings`] for the full policy table.
pub mod encodings;

#[cfg(any(
    feature = "schema-avro",
    feature = "schema-csv",
    feature = "schema-json"
))]
mod row_view;

#[cfg(any(feature = "schema-csv", feature = "schema-json"))]
/// Shared text formats for CSV and JSON.
pub mod text;

/// The columns that an export writes, in the order of `schema`, and how many rows they have.
///
/// Fails if one is missing, does not have its type or has another number of rows.
#[cfg(any(
    feature = "schema-avro",
    feature = "schema-csv",
    feature = "schema-json",
    feature = "schema-parquet"
))]
fn columns_in_order<'a>(
    schema: &'a crate::Schema,
    columns: &'a std::collections::HashMap<String, crate::LogicalColumn>,
) -> crate::Result<(
    Vec<(&'a crate::ColumnSpec, &'a crate::LogicalColumn)>,
    usize,
)> {
    let mut rows = None;
    let ordered = schema.columns.iter().map(|spec| {
        let error = |reason| crate::ProtiumError::Schema {
            column: spec.name.clone(),
            reason,
        };
        let column = columns.get(&spec.name);
        let column = column.ok_or_else(|| error("the data does not have this column".into()))?;
        let result = column.check(&spec.logical_type);
        result.map_err(|e| crate::core::file::in_column(&spec.name, e))?;
        let (count, expected) = (column.row_count(), *rows.get_or_insert(column.row_count()));
        if count != expected {
            return Err(error(format!(
                "it has {count} rows, but the first column has {expected}"
            )));
        }
        Ok((spec, column))
    });
    let ordered = ordered.collect::<crate::Result<_>>()?;
    Ok((ordered, rows.unwrap_or(0)))
}

/// The type of records with these fields. Without any it is a map of texts, because a
/// struct knows how many rows it has only from its fields.
#[cfg(any(feature = "schema-avro", feature = "schema-json"))]
fn record_type(fields: Vec<crate::FieldSpec>) -> crate::LogicalType {
    use crate::LogicalType::{Map, Struct, Utf8};
    if fields.is_empty() {
        return Map {
            key: Box::new(Utf8),
            value: Box::new(Utf8),
        };
    }
    Struct { fields }
}

/// Avro `.avsc` → Protium [`crate::Schema`] parser.
///
/// Feature flag: `schema-avro` (default).
#[cfg(feature = "schema-avro")]
pub mod avro;

/// CSV type-inferrer.
///
/// Feature flag: `schema-csv`.
#[cfg(feature = "schema-csv")]
pub mod csv;

/// ASN.1 modules → Protium [`crate::Schema`] converter, and a reader for BER and DER.
///
/// Feature flag: `schema-asn1`.
#[cfg(feature = "schema-asn1")]
pub mod asn1;

/// JSON / NDJSON type-inferrer.
///
/// Feature flag: `schema-json`.
#[cfg(feature = "schema-json")]
pub mod json;

/// Parquet schema → Protium [`crate::Schema`] translator.
///
/// Feature flag: `schema-parquet`.
#[cfg(feature = "schema-parquet")]
pub mod parquet;

// Convenience re-exports from the Avro adapter.
#[cfg(feature = "schema-avro")]
pub use avro::{
    avsc_to_logical_type, avsc_to_schema, read_avro_data, read_avro_data_chunked, read_avro_schema,
    write_avro, write_avro_data,
};
