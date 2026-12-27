//! Logical values in memory and their row counts.

use super::validation::schema_error;
use super::{DateUnit, LogicalType};
use crate::core::{BytesColumn, ColumnData, I256, Result, StringColumn};

/// A full logical column's worth of values.
#[derive(Debug, Clone, PartialEq)]
pub enum LogicalColumn {
    /// A flat column of primitive (non-string, non-binary) values.
    Primitive(ColumnData),
    /// A column of UTF-8 strings.
    Utf8(StringColumn),
    /// A column of arbitrary byte blobs.
    Binary(BytesColumn),
    /// Composite struct value. `fields` is a `(name, value)` list in
    /// schema-declaration order; all fields must have the same row count.
    Struct {
        /// Ordered `(field_name, column)` pairs matching the schema's field
        /// declarations.
        fields: Vec<(String, LogicalColumn)>,
    },
    /// Variable-length list. `offsets` has length N + 1; `offsets[i]..offsets[i+1]`
    /// is row i's element range in `values`.
    List {
        /// Row start/end offsets into `values`. Length is N + 1.
        offsets: Vec<u32>,
        /// Flat buffer of all list elements across all rows.
        values: Box<LogicalColumn>,
    },
    /// Key→value map with shared offsets. `offsets` has length N + 1; `keys` and
    /// `values` are 1:1 aligned by flat index within each row's range.
    Map {
        /// Row start/end offsets. Length is N + 1.
        offsets: Vec<u32>,
        /// Flat buffer of all map keys across all rows.
        keys: Box<LogicalColumn>,
        /// Flat buffer of all map values across all rows (parallel to `keys`).
        values: Box<LogicalColumn>,
    },
    /// Nullable wrapper. `present` has length = logical row count;
    /// `value` holds **only the non-null rows**, compacted.
    Nullable {
        /// `true` = non-null for each logical row.
        present: Vec<bool>,
        /// Compacted non-null values — length equals the number of `true`
        /// entries in `present`.
        value: Box<LogicalColumn>,
    },
    /// Tagged union. `tags[i]` is the variant index (0-based) for row i.
    /// `variants[v]` holds **only the rows where `tags[j] == v`**, compacted.
    /// `variants[v].row_count()` must equal the number of `v`-valued tags.
    Union {
        /// Per-row variant index (0-based).
        tags: Vec<u8>,
        /// `(variant_name, compacted_column)` pairs in declaration order.
        variants: Vec<(String, LogicalColumn)>,
    },

    // Semantic type extensions — mirrors the `LogicalType` additions.
    /// A column of booleans.
    Bool(Vec<bool>),

    /// Fixed-precision 128-bit decimal. Each `i128` value is the integer
    /// representation (value × 10^(-scale)).  On write this is split into
    /// two `i64` physical leaves (high 64 bits + low 64 bits); on read they
    /// are re-assembled.
    Decimal128 {
        /// The decimal values as unscaled `i128` integers.
        values: Vec<i128>,
    },

    /// Calendar date backed by `i32` days since 1970-01-01 (`Date { unit: Days }`).
    Date32 {
        /// Days since Unix epoch (1970-01-01) for each row.
        values: Vec<i32>,
    },

    /// Calendar date backed by `i64` milliseconds since 1970-01-01 (`Date { unit: Millis }`).
    Date64 {
        /// Milliseconds since Unix epoch for each row.
        values: Vec<i64>,
    },

    /// Timestamp; unit and timezone live in the schema's [`LogicalType::Datetime`].
    Datetime {
        /// Timestamp ticks (unit from schema) since Unix epoch for each row.
        values: Vec<i64>,
    },

    /// Times of day; the unit lives in the schema's [`LogicalType::Time`].
    Time {
        /// Units since midnight for each row.
        values: Vec<i64>,
    },

    /// Durations; the unit lives in the schema's [`LogicalType::Duration`].
    Duration {
        /// Number of units for each row.
        values: Vec<i64>,
    },

    /// Fixed-precision 256-bit decimals.
    Decimal256 {
        /// The decimal values as unscaled integers.
        values: Vec<I256>,
    },

    /// UUIDs. The first byte of a UUID is the highest byte of its integer, so they
    /// sort like their text. See [`parse_uuid`](crate::parse_uuid) and
    /// [`format_uuid`](crate::format_uuid).
    Uuid(Vec<u128>),

    /// Dictionary-encoded column. `dictionary` holds the distinct values
    /// (`dictionary.row_count()` == cardinality); `indices[i]` is the 0-based
    /// dictionary slot for logical row `i`. `indices.len()` == logical row count.
    ///
    /// This is the recursive dictionary-encoded column variant.
    Dictionary {
        /// The distinct values. [`Self::dict_encode_utf8`] keeps the order of first
        /// appearance, [`Self::dict_encode_primitive`] sorts them.
        dictionary: Box<LogicalColumn>,
        /// Per-row index into `dictionary` (0-based). Length equals the logical row count.
        indices: Vec<u32>,
    },
}

impl LogicalColumn {
    /// A text column. Fails beyond 4 GiB of text.
    pub fn utf8<V: AsRef<str>>(values: impl IntoIterator<Item = V>) -> Result<Self> {
        StringColumn::from_values(values).map(Self::Utf8)
    }

    /// A column of byte strings. Fails beyond 4 GiB.
    pub fn binary<V: AsRef<[u8]>>(values: impl IntoIterator<Item = V>) -> Result<Self> {
        BytesColumn::from_values(values).map(Self::Binary)
    }

    /// A column of type `lt` without rows. Fails for a type that this version does not know.
    pub fn empty(lt: &LogicalType) -> Result<Self> {
        let empty = |lt: &LogicalType| Self::empty(lt).map(Box::new);
        Ok(match lt {
            LogicalType::Primitive { data_type } => Self::Primitive(ColumnData::empty(*data_type)),
            LogicalType::Utf8 => Self::Utf8(StringColumn::new()),
            LogicalType::Binary => Self::Binary(BytesColumn::new()),
            LogicalType::Bool => Self::Bool(Vec::new()),
            LogicalType::Date {
                unit: DateUnit::Days,
            } => Self::Date32 { values: Vec::new() },
            LogicalType::Date {
                unit: DateUnit::Millis,
            } => Self::Date64 { values: Vec::new() },
            LogicalType::Datetime { .. } => Self::Datetime { values: Vec::new() },
            LogicalType::Time { .. } => Self::Time { values: Vec::new() },
            LogicalType::Duration { .. } => Self::Duration { values: Vec::new() },
            LogicalType::Decimal128 { .. } => Self::Decimal128 { values: Vec::new() },
            LogicalType::Decimal256 { .. } => Self::Decimal256 { values: Vec::new() },
            LogicalType::Uuid => Self::Uuid(Vec::new()),
            LogicalType::Struct { fields } => Self::Struct {
                fields: fields
                    .iter()
                    .map(|field| Ok((field.name.clone(), Self::empty(&field.logical_type)?)))
                    .collect::<Result<_>>()?,
            },
            LogicalType::List { inner } => Self::List {
                offsets: vec![0],
                values: empty(inner)?,
            },
            LogicalType::Map { key, value } => Self::Map {
                offsets: vec![0],
                keys: empty(key)?,
                values: empty(value)?,
            },
            LogicalType::Nullable { inner } => Self::Nullable {
                present: Vec::new(),
                value: empty(inner)?,
            },
            LogicalType::Union { variants } => Self::Union {
                tags: Vec::new(),
                variants: variants
                    .iter()
                    .map(|(name, lt)| Ok((name.clone(), Self::empty(lt)?)))
                    .collect::<Result<_>>()?,
            },
            LogicalType::Dictionary { inner } => Self::Dictionary {
                dictionary: empty(inner)?,
                indices: Vec::new(),
            },
            LogicalType::Unknown { reason } => return Err(schema_error(reason)),
        })
    }

    /// Return the number of logical rows this column holds. A struct without fields does not
    /// know it and has 0.
    pub fn row_count(&self) -> usize {
        self.known_row_count().unwrap_or(0)
    }

    /// The number of rows, or `None` for a struct without fields, or with only such structs
    /// as fields.
    pub(super) fn known_row_count(&self) -> Option<usize> {
        Some(match self {
            Self::Primitive(d) => d.len(),
            Self::Utf8(v) => v.len(),
            Self::Binary(v) => v.len(),
            Self::Dictionary { indices, .. } => indices.len(),
            Self::Struct { fields } => {
                return fields.iter().find_map(|(_, col)| col.known_row_count());
            }
            Self::List { offsets, .. } | Self::Map { offsets, .. } => {
                offsets.len().saturating_sub(1)
            }
            Self::Nullable { present, .. } => present.len(),
            Self::Union { tags, .. } => tags.len(),
            // Semantic types
            Self::Bool(v) => v.len(),
            Self::Decimal128 { values } => values.len(),
            Self::Date32 { values } => values.len(),
            Self::Date64 { values } => values.len(),
            Self::Datetime { values } | Self::Time { values } | Self::Duration { values } => {
                values.len()
            }
            Self::Decimal256 { values } => values.len(),
            Self::Uuid(v) => v.len(),
        })
    }
}
