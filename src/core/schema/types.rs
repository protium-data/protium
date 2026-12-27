//! Logical types and the units that give stored numbers their meaning.

use serde::{Deserialize, Serialize};

use super::FieldSpec;
use crate::core::DataType;

/// Unit for [`LogicalType::Date`] values.
///
/// The names in JSON (`"days"`, `"millis"`) and the physical integer
/// backing are **wire-format-frozen** — they appear in every `.protium` schema JSON
/// that uses a `Date` column.  Do not rename or repurpose these variants;
/// add new variants with new names if a different backing is needed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum DateUnit {
    /// `i32` days since 1970-01-01 (matches Arrow `Date32`).
    Days,
    /// `i64` milliseconds since 1970-01-01 00:00:00 UTC (matches Arrow `Date64`).
    Millis,
}

/// Unit for [`LogicalType::Datetime`], [`LogicalType::Time`] and
/// [`LogicalType::Duration`] values.
///
/// The names in JSON (`"seconds"`, `"millis"`, `"micros"`, `"nanos"`) are
/// **wire-format-frozen**.  All values are backed by an `i64`
/// regardless of unit.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum TimeUnit {
    /// Seconds.
    Seconds,
    /// Milliseconds.
    Millis,
    /// Microseconds.
    Micros,
    /// Nanoseconds.
    Nanos,
}

/// Maximum nesting depth for recursive type validation.
///
/// Container types (Struct, List, Map, Nullable, Union) at depth ≥ this value
/// are rejected by [`crate::Schema::validate`]. Top-level column type is depth 0;
/// each container nesting level adds 1.
///
/// **Public** so consumers (notably the Avro parser)
/// can fail fast at conversion time rather than waiting for
/// `Schema::validate()`. The constant is part of the public API contract —
/// changing the value is a semver-breaking change.
pub const MAX_NESTED_DEPTH: usize = 64;

/// Logical column type.
///
/// The names in the JSON form, such as `kind`, are part of the file format and do not change.
/// Types can contain each other in any way: a nullable list of structs is a `Nullable` with
/// a `List` with a `Struct`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LogicalType {
    /// A single primitive scalar column (integer or float).
    ///
    /// Physical: one leaf `values: data_type`.
    Primitive {
        /// The physical scalar type (`I8`..`U64`, `F16`, `F32`, `F64`).
        data_type: DataType,
    },
    /// Variable-length UTF-8 strings.
    ///
    /// Physical: `[lengths: U32, data: Bytes]`.
    Utf8,
    /// Variable-length binary blobs.
    ///
    /// Physical: `[lengths: U32, data: Bytes]`.
    Binary,
    /// Composite type. `ColumnSpec::encodings` must be empty; leaf encodings
    /// live in child `FieldSpec::encodings`.
    Struct {
        /// Ordered list of named fields in this struct.
        fields: Vec<FieldSpec>,
    },
    /// Recursive list. Physical: `lengths: U32` + inner leaves (prefix `"item."`).
    List {
        /// Element type of the list.
        inner: Box<LogicalType>,
    },
    /// Key→value map with shared lengths.
    /// Physical: `lengths: U32` + key leaves (`"key."`) + value leaves (`"value."`).
    Map {
        /// Key type: any but `Struct`, `List`, `Map`, `Union`, `Nullable` and `Dictionary`.
        key: Box<LogicalType>,
        /// Value type (any `LogicalType`).
        value: Box<LogicalType>,
    },
    /// Nullable wrapper.
    ///
    /// Physical: `present: U8` (1 = non-null, 0 = null) + inner leaves
    /// (`"item."` prefix). Inner values are stored in **compact** form —
    /// only non-null rows appear in the inner column's storage.
    Nullable {
        /// The inner (non-null) element type.
        inner: Box<LogicalType>,
    },
    /// Tagged union. Each row holds exactly one variant's value, selected by
    /// `tag: U8` (0..variants.len()-1). Must have 1..=255 variants.
    ///
    /// Physical layout: `tag: U8` followed by the concatenated physical leaves
    /// of each variant in declaration order, each prefixed `"v_{name}."`.
    /// Each variant's data is **compacted** — only rows where
    /// `tag == variant_index` appear in that variant's storage.
    ///
    /// **Wire-format commitment**: on-disk JSON is
    /// `{"kind":"union","variants":[["name0",{...type...}],["name1",{...}],...]}`.
    /// Variant names are positional and **frozen** alongside the variant index —
    /// renaming a variant in a new schema produces an incompatible wire format.
    ///
    /// **Avro `["null", T]`** is canonicalized to `Nullable(T)` at import time
    /// and never represented as a `Union` (enforced by the Avro parser).
    Union {
        /// Named variants: `(variant_name, type)` pairs.  Names are positional
        /// and wire-format-frozen once any `.protium` file is written.
        variants: Vec<(String, LogicalType)>,
    },

    /// Dictionary-encoded column: `indices` reference distinct values held in a
    /// dictionary column of `inner` type.
    ///
    /// The recursive dictionary-encoded column type —
    /// `inner` may be any `LogicalType`.
    ///
    /// Physical layout: `inner.physical_fields()` first (verbatim, in order),
    /// then one trailing `indices: U32` leaf.
    ///
    /// **Wire-format-frozen**: on-disk JSON `{"kind":"dictionary","inner":{...}}`.
    /// The discriminant `"dictionary"` and the field name `"inner"` must never
    /// change — they appear in every `.protium` schema JSON that uses this type.
    Dictionary {
        /// The type of the dictionary entries (distinct values).
        inner: Box<LogicalType>,
    },

    // -----------------------------------------------------------------------
    // Semantic type extensions (recursive vocabulary — not new physical types;
    // each decomposes into existing `DataType` leaves so the codec is
    // unchanged.  The `"kind"` discriminant values, inner field names, and
    // enum member names for `DateUnit` / `TimeUnit` are wire-format-frozen
    // the same way coder IDs are — never rename or repurpose them.
    // -----------------------------------------------------------------------
    /// True or false.
    ///
    /// **Wire-format-frozen**: on-disk JSON `{"kind":"bool"}`.
    ///
    /// Physical leaf: `[values: U8]` (1 = true, 0 = false).
    Bool,

    /// Fixed-precision decimal backed by a 128-bit integer split into two
    /// `i64` leaves (`high` = upper 64 bits, `low` = lower 64 bits, both
    /// as signed two's-complement with the high word carrying the sign).
    ///
    /// `precision` is the total number of significant decimal digits (1..=38).
    /// `scale` is the number of digits to the right of the decimal point
    /// (0..=precision).
    ///
    /// **Wire-format-frozen**: on-disk JSON
    /// `{"kind":"decimal128","precision":N,"scale":M}`.
    /// The discriminant `"decimal128"` (snake_case via `rename_all`) and field
    /// names `"precision"`, `"scale"` must never change.
    ///
    /// Physical leaves: `[high: I64, low: I64]`.
    Decimal128 {
        /// Total number of significant decimal digits (1..=38).
        precision: u8,
        /// Number of digits to the right of the decimal point (0..=precision).
        scale: u8,
    },

    /// Calendar date with no time-of-day component.
    ///
    /// `unit` selects the integer backing:
    /// - `Days` → `i32` days since 1970-01-01 (Arrow `Date32`)
    /// - `Millis` → `i64` milliseconds since 1970-01-01 (Arrow `Date64`)
    ///
    /// **Wire-format-frozen**: on-disk JSON `{"kind":"date","unit":"days"}` etc.
    ///
    /// Physical leaves: `[values: I32]` for `Days`, `[values: I64]` for `Millis`.
    Date {
        /// Integer backing (`Days` = `i32` since epoch, `Millis` = `i64` since epoch).
        unit: DateUnit,
    },

    /// Timestamp — date + time + optional timezone.
    ///
    /// `unit` gives the resolution (`Seconds` / `Millis` / `Micros` / `Nanos`).
    /// `timezone` is an optional IANA timezone name (`"UTC"`,
    /// `"America/Los_Angeles"`, …). `None` means the timezone is unspecified
    /// (local time or "wall clock" semantics — matching Arrow's semantics for
    /// timestamp columns without explicit timezone).
    ///
    /// **Wire-format-frozen**: on-disk JSON
    /// `{"kind":"datetime","unit":"millis","timezone":"UTC"}` etc.
    ///
    /// Physical leaf: `[values: I64]` (one `i64` per row regardless of unit).
    Datetime {
        /// Time resolution (`Seconds`, `Millis`, `Micros`, or `Nanos`).
        unit: TimeUnit,
        /// Optional IANA timezone name (`"UTC"`, `"America/New_York"`, …).
        /// `None` means unspecified / wall-clock time.
        timezone: Option<String>,
    },

    /// Time of day, without a date or timezone, counted from midnight.
    ///
    /// **Wire-format-frozen**: on-disk JSON `{"kind":"time","unit":"micros"}` etc.
    ///
    /// Physical leaf: `[values: I64]`.
    Time {
        /// Time resolution.
        unit: TimeUnit,
    },

    /// Length of time. It may be negative.
    ///
    /// **Wire-format-frozen**: on-disk JSON `{"kind":"duration","unit":"micros"}` etc.
    ///
    /// Physical leaf: `[values: I64]`.
    Duration {
        /// Time resolution.
        unit: TimeUnit,
    },

    /// Fixed-precision decimal backed by a 256-bit integer, for more digits
    /// than [`LogicalType::Decimal128`] holds.
    ///
    /// **Wire-format-frozen**: on-disk JSON
    /// `{"kind":"decimal256","precision":N,"scale":M}`.
    ///
    /// Physical leaves: `[high: I64, mid_high: I64, mid_low: I64, low: I64]`,
    /// the 64-bit words of the integer in two's complement.
    Decimal256 {
        /// Total number of significant decimal digits (1..=76).
        precision: u8,
        /// Number of digits to the right of the decimal point (0..=precision).
        scale: u8,
    },

    /// UUID of any version.
    ///
    /// **Wire-format-frozen**: on-disk JSON `{"kind":"uuid"}`.
    ///
    /// Physical leaf: `[uuid: Bytes]`, 16 bytes per row in the order of the text form.
    Uuid,

    /// A type that this version does not know, or a column that is described in another way
    /// than it knows: the file is from a later version. Such a column cannot be read, but
    /// the others can. Only a whole column has this type, and it is never written.
    #[serde(skip)]
    Unknown {
        /// What this version does not understand.
        reason: String,
    },
}
