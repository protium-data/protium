//! Column and field declarations, schema construction and projection.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{DateUnit, LogicalType, TimeUnit};
use crate::core::{CoderSpec, DataType, ProtiumError, Result};

/// Current schema JSON version written by new files.
///
/// This is embedded in every `.protium` schema JSON as `"version": 1`.  Readers
/// use this to gate forward-compatibility checks — a reader that knows only
/// version 1 rejects files with a higher version number.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

fn default_version() -> u32 {
    CURRENT_SCHEMA_VERSION
}

/// Top-level schema: version + ordered list of column specifications.
///
/// Serializes to / from JSON and is embedded in every `.protium` file header.
/// Build with [`Schema::new`] or deserialize from JSON with [`Schema::from_json`].
///
/// # Example
///
/// ```rust
/// use protium::{Schema, ColumnSpec, LogicalType, DataType, CoderSpec};
///
/// let schema = Schema::new(vec![
///     ColumnSpec {
///         name: "id".into(),
///         logical_type: LogicalType::Primitive { data_type: DataType::I64 },
///         encodings: vec![vec![CoderSpec::new("pcodec")]],
///     },
///     ColumnSpec {
///         name: "label".into(),
///         logical_type: LogicalType::Utf8,
///         // One for the lengths of the texts, and one for their bytes.
///         encodings: vec![vec![CoderSpec::new("pcodec")], vec![CoderSpec::new("zstd")]],
///     },
/// ]);
/// assert_eq!(schema.columns.len(), 2);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    /// Schema format version — currently always [`CURRENT_SCHEMA_VERSION`].
    /// A reader rejects any schema whose version it does not support, so this
    /// is the forward-compatibility lever for breaking schema-JSON changes.
    #[serde(default = "default_version")]
    pub version: u32,
    /// Ordered list of top-level column specifications.
    pub columns: Vec<ColumnSpec>,
    /// Names of columns that repeat together. See [`Schema::with_column_groups`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_groups: Vec<Vec<String>>,
    /// Texts that mean null in CSV files. See [`Schema::with_null_values`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub null_values: Vec<String>,
}

/// A single top-level logical column in a [`Schema`].
///
/// `encodings` has one `Vec<CoderSpec>` per physical leaf produced by
/// `logical_type.physical_fields()`. For `Struct` types, `encodings` is
/// empty — leaf encodings live in child [`FieldSpec::encodings`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSpec {
    /// Column name. Must be unique within a schema.
    pub name: String,
    /// Logical type — determines the physical leaf decomposition.
    pub logical_type: LogicalType,
    /// Encoding pipeline for each physical leaf, in declaration order.
    ///
    /// Must have the same length as `logical_type.physical_fields()`
    /// (or zero for `Struct` top-level columns).
    pub encodings: Vec<Vec<CoderSpec>>,
}

/// A named field inside a [`LogicalType::Struct`].
///
/// Mirrors [`ColumnSpec`] but lives inside a `Struct` type rather than at
/// the top level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    /// Field name within the struct. Must be unique within the parent struct.
    pub name: String,
    /// Logical type of this field.
    pub logical_type: LogicalType,
    /// Encoding pipeline for each physical leaf of this field.
    pub encodings: Vec<Vec<CoderSpec>>,
}

impl FieldSpec {
    /// Construct a [`FieldSpec`] with an explicit encoding list.
    pub fn new(
        name: impl Into<String>,
        logical_type: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self {
            name: name.into(),
            logical_type,
            encodings,
        }
    }

    /// Construct a primitive field with a single pipeline.
    pub fn primitive(name: impl Into<String>, data_type: DataType, coders: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Primitive { data_type }, vec![coders])
    }

    /// Construct a UTF-8 string field with separate `lengths` and `data` pipelines.
    pub fn utf8(name: impl Into<String>, lengths: Vec<CoderSpec>, data: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Utf8, vec![lengths, data])
    }

    /// Construct a nested struct field.
    pub fn struct_field(name: impl Into<String>, fields: Vec<FieldSpec>) -> Self {
        Self::new(name, LogicalType::Struct { fields }, vec![])
    }

    /// Construct a list field with the given inner type and encoding list.
    pub fn list(
        name: impl Into<String>,
        inner: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self::new(
            name,
            LogicalType::List {
                inner: Box::new(inner),
            },
            encodings,
        )
    }

    /// Construct a map field with the given key/value types and encoding list.
    pub fn map(
        name: impl Into<String>,
        key: LogicalType,
        value: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self::new(
            name,
            LogicalType::Map {
                key: Box::new(key),
                value: Box::new(value),
            },
            encodings,
        )
    }

    /// Construct a nullable wrapper field.
    pub fn nullable(
        name: impl Into<String>,
        inner: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self::new(
            name,
            LogicalType::Nullable {
                inner: Box::new(inner),
            },
            encodings,
        )
    }
}

impl ColumnSpec {
    /// Construct a [`ColumnSpec`] with an explicit encoding list.
    pub fn new(
        name: impl Into<String>,
        logical_type: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self {
            name: name.into(),
            logical_type,
            encodings,
        }
    }

    /// Construct a primitive column with a single pipeline.
    pub fn primitive(name: impl Into<String>, data_type: DataType, coders: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Primitive { data_type }, vec![coders])
    }

    /// Construct a UTF-8 string column.
    pub fn utf8(name: impl Into<String>, lengths: Vec<CoderSpec>, data: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Utf8, vec![lengths, data])
    }

    /// Construct a binary column.
    pub fn binary(name: impl Into<String>, lengths: Vec<CoderSpec>, data: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Binary, vec![lengths, data])
    }

    /// Construct a struct column (leaf encodings live in child `FieldSpec`s).
    pub fn struct_col(name: impl Into<String>, fields: Vec<FieldSpec>) -> Self {
        Self::new(name, LogicalType::Struct { fields }, vec![])
    }

    /// Construct a list column.
    pub fn list(
        name: impl Into<String>,
        inner: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self::new(
            name,
            LogicalType::List {
                inner: Box::new(inner),
            },
            encodings,
        )
    }

    /// Construct a map column.
    pub fn map(
        name: impl Into<String>,
        key: LogicalType,
        value: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self::new(
            name,
            LogicalType::Map {
                key: Box::new(key),
                value: Box::new(value),
            },
            encodings,
        )
    }

    /// Construct a nullable column.
    pub fn nullable(
        name: impl Into<String>,
        inner: LogicalType,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self::new(
            name,
            LogicalType::Nullable {
                inner: Box::new(inner),
            },
            encodings,
        )
    }

    /// Union column. `encodings[0]` = tag pipeline (U8 input);
    /// `encodings[1..]` = per-variant coders in declaration order (Struct variants
    /// contribute 0 entries; their leaf encodings live in FieldSpec).
    pub fn union(
        name: impl Into<String>,
        variants: Vec<(String, LogicalType)>,
        encodings: Vec<Vec<CoderSpec>>,
    ) -> Self {
        Self::new(name, LogicalType::Union { variants }, encodings)
    }

    /// Decimal128 column with two I64 leaves (high + low).
    /// `high_enc` and `low_enc` are the pipelines for the two physical leaves.
    pub fn decimal128(
        name: impl Into<String>,
        precision: u8,
        scale: u8,
        high_enc: Vec<CoderSpec>,
        low_enc: Vec<CoderSpec>,
    ) -> Self {
        Self::new(
            name,
            LogicalType::Decimal128 { precision, scale },
            vec![high_enc, low_enc],
        )
    }

    /// Boolean column. `enc` is the pipeline for its U8 leaf.
    pub fn bool(name: impl Into<String>, enc: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Bool, vec![enc])
    }

    /// Date column backed by `i32` days (matches Arrow `Date32`).
    pub fn date32(name: impl Into<String>, enc: Vec<CoderSpec>) -> Self {
        Self::new(
            name,
            LogicalType::Date {
                unit: DateUnit::Days,
            },
            vec![enc],
        )
    }

    /// Date column backed by `i64` milliseconds (matches Arrow `Date64`).
    pub fn date64(name: impl Into<String>, enc: Vec<CoderSpec>) -> Self {
        Self::new(
            name,
            LogicalType::Date {
                unit: DateUnit::Millis,
            },
            vec![enc],
        )
    }

    /// Datetime column. Unit and timezone live in the schema type.
    pub fn datetime(
        name: impl Into<String>,
        unit: TimeUnit,
        timezone: Option<String>,
        enc: Vec<CoderSpec>,
    ) -> Self {
        Self::new(name, LogicalType::Datetime { unit, timezone }, vec![enc])
    }

    /// Time-of-day column.
    pub fn time(name: impl Into<String>, unit: TimeUnit, enc: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Time { unit }, vec![enc])
    }

    /// Duration column.
    pub fn duration(name: impl Into<String>, unit: TimeUnit, enc: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Duration { unit }, vec![enc])
    }

    /// Decimal256 column. `enc` has the pipelines for its four I64 leaves, from
    /// the highest word to the lowest.
    pub fn decimal256(
        name: impl Into<String>,
        precision: u8,
        scale: u8,
        enc: [Vec<CoderSpec>; 4],
    ) -> Self {
        Self::new(
            name,
            LogicalType::Decimal256 { precision, scale },
            enc.into(),
        )
    }

    /// UUID column. `encoding` is the pipeline for its bytes, 16 per row; it can start
    /// with the coder `uuid`.
    pub fn uuid(name: impl Into<String>, encoding: Vec<CoderSpec>) -> Self {
        Self::new(name, LogicalType::Uuid, vec![encoding])
    }
}

impl Schema {
    /// Create a new schema from an ordered list of column specs.
    pub fn new(columns: Vec<ColumnSpec>) -> Self {
        Self {
            version: CURRENT_SCHEMA_VERSION,
            columns,
            column_groups: Vec::new(),
            null_values: Vec::new(),
        }
    }

    /// Store columns that repeat together, such as the operator, the frequency and the
    /// position of a cell, as a table of their distinct rows and a row number per row.
    ///
    /// Each stripe has its own table. A group is only used in the stripes that it makes
    /// smaller, so the groups of one file can be used for others of the same kind.
    /// Readers see the same columns either way, but reading one column of a group also
    /// needs the row numbers.
    ///
    /// [`Schema::validate`] fails if a column is not in the schema, is in two groups, or
    /// is nested (`Struct`, `List`, `Map`, `Union`), and if a group has fewer than two
    /// columns. [`Optimizer`](crate::optimizer::Optimizer) chooses groups by itself.
    pub fn with_column_groups(mut self, groups: Vec<Vec<String>>) -> Self {
        self.column_groups = groups;
        self
    }

    /// Name the texts that mean null in the CSV files that the schema is for, such as
    /// `-`. The empty text always means null.
    ///
    /// `protium convert --schema` uses them. If there are none, `NULL`, `null` and `NA`
    /// mean null. They say nothing about the data in a `.protium` file, which has real nulls.
    pub fn with_null_values(mut self, texts: Vec<String>) -> Self {
        self.null_values = texts;
        self
    }

    /// Look up a column spec by name, returning `None` if not found.
    pub fn column(&self, name: &str) -> Option<&ColumnSpec> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// Look up a column's 0-based position in the schema, returning `None`
    /// if not found.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// Build a new schema containing only `names`, in the given order,
    /// preserving each column's logical type and encodings, the texts that mean null, and
    /// the column groups that still have at least two columns.
    ///
    /// This is the schema-level half of a column projection ("slice"): pair it
    /// with [`crate::ProtiumReader::project_to`] to write a subset `.protium` file.
    /// Errors if any name is absent from this schema, or appears more than once.
    pub fn project(&self, names: &[&str]) -> Result<Schema> {
        let mut seen = HashSet::new();
        let mut columns = Vec::with_capacity(names.len());
        for &name in names {
            if !seen.insert(name) {
                return Err(ProtiumError::Schema {
                    column: name.into(),
                    reason: "column requested more than once in projection".into(),
                });
            }
            let spec = self.column(name).ok_or_else(|| ProtiumError::Schema {
                column: name.into(),
                reason: "column not in schema".into(),
            })?;
            columns.push(spec.clone());
        }
        let mut groups = self.column_groups.clone();
        for group in &mut groups {
            group.retain(|name| seen.contains(name.as_str()));
        }
        groups.retain(|group| group.len() > 1);
        let schema = Schema::new(columns).with_column_groups(groups);
        Ok(schema.with_null_values(self.null_values.clone()))
    }
}
