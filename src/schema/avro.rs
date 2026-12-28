//! Avro `.avsc` → Protium [`crate::Schema`] converter.
//!
//! # Overview
//!
//! Parses an Avro schema specification (in JSON form, as produced by the Avro
//! IDL compiler or written by hand) and converts it to a Protium [`crate::Schema`] or
//! [`crate::LogicalType`].
//!
//! # Entry points
//!
//! * [`avsc_to_schema`] — convert a top-level Avro **record** to a Protium
//!   `Schema`. Each record field becomes a top-level [`crate::ColumnSpec`].
//! * [`avsc_to_logical_type`] — convert any Avro type expression to a
//!   [`crate::LogicalType`]. Useful when embedding the type inside a larger schema.
//!
//! # Avro → Protium type mapping
//!
//! | Avro type | Protium `LogicalType` |
//! |---|---|
//! | `boolean` | `Bool` |
//! | `int` | `Primitive(I32)` |
//! | `long` | `Primitive(I64)` |
//! | `float` | `Primitive(F32)` |
//! | `double` | `Primitive(F64)` |
//! | `bytes` | `Binary` |
//! | `string` | `Utf8` |
//! | `record` | `Struct { fields }`; a `Map` of texts if it has no fields |
//! | `array` | `List { inner }` |
//! | `map` | `Map { key: Utf8, value }` (Avro maps are always string-keyed) |
//! | `["null", T]` or `[T, "null"]` | `Nullable { inner: T }` |
//! | `[T]` (single element) | `T` (union wrapper stripped) |
//! | `[A, B, ...]` (no null, multiple) | `Union { variants }` |
//! | `["null", A, B, ...]` (null + multiple) | `Nullable { inner: Union { variants } }` |
//! | `enum` | `Dictionary { inner: Utf8 }` |
//! | `fixed` | `Binary` |
//!
//! # Avro logical types
//!
//! | Avro logicalType | Base Avro type | Protium `LogicalType` |
//! |---|---|---|
//! | `date` | `int` | `Date { Days }` |
//! | `time-millis` | `int` | `Time { Millis }` |
//! | `time-micros` | `long` | `Time { Micros }` |
//! | `timestamp-millis`, `-micros`, `-nanos` | `long` | `Datetime` in this unit, in UTC |
//! | `local-timestamp-millis`, `-micros`, `-nanos` | `long` | `Datetime` in this unit, without a time zone |
//! | `decimal` | `bytes` / `fixed` | `Decimal128`; `Decimal256` with more than 38 digits; `Binary` with more than 76 |
//! | `uuid` | `string` / `fixed` | `Uuid` |
//! | `duration` | `fixed` | `Binary` (12 bytes) |
//!
//! # Union variant naming
//!
//! For multi-variant non-null unions, variant names are derived as follows:
//! 1. A named Avro type (record, enum, fixed) uses its `name` field.
//! 2. A primitive type string uses the keyword itself (`"int"`, `"string"`, …).
//! 3. An `array` or `map` complex type uses `"array"` or `"map"`.
//! 4. A type with no identifiable name falls back to `"unknown"`.
//!
//! Variant names become wire-format-frozen in the resulting Protium schema (per
//! `Union` semantics).
//!
//! # Limitations
//!
//! * **Recursive schemas** (a record referencing itself, directly or
//!   transitively) are detected and rejected. Flatten the schema before
//!   conversion.
//! * **Avro `error` type** and **protocol definitions** are rejected; use
//!   `record` instead.
//! * **Nested unions** (union-inside-union) are rejected per the Avro spec.
//! * Named-type **forward references** (reference before definition) are not
//!   supported.
//! * The top-level input to [`avsc_to_schema`] must be a `record`.

mod parse;
mod read;
mod write;

pub use parse::{avsc_to_logical_type, avsc_to_schema};
pub use read::{read_avro_data, read_avro_data_chunked, read_avro_schema};
pub use write::{write_avro, write_avro_data};

#[cfg(test)]
mod data_tests;
