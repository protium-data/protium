//! Rules for valid schemas and for the values of a logical column.

use std::collections::HashSet;
use std::str::FromStr;

use super::dictionary::validate_dict_indices;
use super::{
    ColumnSpec, DateUnit, FieldSpec, LogicalColumn, LogicalType, MAX_NESTED_DEPTH, Schema,
};
use crate::core::rows::can_group;
use crate::core::{I256, ProtiumError, Result};

fn is_valid_map_key_type(lt: &LogicalType) -> bool {
    matches!(
        lt,
        LogicalType::Primitive { .. }
            | LogicalType::Utf8
            | LogicalType::Binary
            | LogicalType::Bool
            | LogicalType::Decimal128 { .. }
            | LogicalType::Decimal256 { .. }
            | LogicalType::Date { .. }
            | LogicalType::Datetime { .. }
            | LogicalType::Time { .. }
            | LogicalType::Duration { .. }
            | LogicalType::Uuid
    )
}

impl ColumnSpec {
    pub(super) fn validate(&self) -> Result<()> {
        if self.name.is_empty() {
            return Err(empty_name());
        }
        match &self.logical_type {
            LogicalType::Unknown { reason } => {
                return Err(ProtiumError::Schema {
                    column: self.name.clone(),
                    reason: reason.clone(),
                });
            }
            LogicalType::Struct { .. } => {
                if !self.encodings.is_empty() {
                    return Err(ProtiumError::Schema {
                        column: self.name.clone(),
                        reason: "Struct column must have empty top-level encodings; \
                                 leaf encodings live in FieldSpec"
                            .into(),
                    });
                }
                validate_nested_type(&self.logical_type, &self.name, 0)?;
            }
            lt => {
                if let LogicalType::Map { key, .. } = lt
                    && !is_valid_map_key_type(key)
                {
                    return Err(ProtiumError::Schema {
                        column: self.name.clone(),
                        reason: "Map keys cannot be nested, nullable or a dictionary".into(),
                    });
                }
                let expected = lt.expected_encodings_len();
                if self.encodings.len() != expected {
                    return Err(ProtiumError::Schema {
                        column: self.name.clone(),
                        reason: format!(
                            "logical type expects {expected} encoding vectors, got {}",
                            self.encodings.len()
                        ),
                    });
                }
                validate_nested_type(lt, &self.name, 0)?;
            }
        }
        Ok(())
    }
}

fn empty_name() -> ProtiumError {
    ProtiumError::Schema {
        column: String::new(),
        reason: "empty column name".into(),
    }
}

fn validate_field_spec(field: &FieldSpec, column_name: &str, depth: usize) -> Result<()> {
    if field.name.is_empty() {
        return Err(ProtiumError::Schema {
            column: column_name.into(),
            reason: "struct field name cannot be empty".into(),
        });
    }
    match &field.logical_type {
        LogicalType::Struct { .. } => {
            if !field.encodings.is_empty() {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: format!(
                        "Struct field '{}' must have empty encodings; \
                         nested field encodings live in child FieldSpecs",
                        field.name
                    ),
                });
            }
            validate_nested_type(&field.logical_type, column_name, depth)?;
        }
        lt => {
            if let LogicalType::Map { key, .. } = lt
                && !is_valid_map_key_type(key)
            {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: format!(
                        "field '{}': Map keys cannot be nested, nullable or a dictionary",
                        field.name
                    ),
                });
            }
            let expected = lt.expected_encodings_len();
            if field.encodings.len() != expected {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: format!(
                        "field '{}' expects {expected} encoding vectors, got {}",
                        field.name,
                        field.encodings.len()
                    ),
                });
            }
            validate_nested_type(lt, column_name, depth)?;
        }
    }
    Ok(())
}

/// Recursively validate the structure of a logical type.
///
/// `depth` is the depth of `lt` in the type tree (0 = top-level column type).
/// Container types at depth ≥ [`MAX_NESTED_DEPTH`] are rejected.
///
/// Single authoritative location for:
/// - Struct/Union duplicate-name checking and field recursion
/// - Depth cap enforcement
/// - Map key-type restriction for nested Maps
/// - Union: zero-variant and >255-variant rejection, empty variant names
fn validate_nested_type(lt: &LogicalType, column_name: &str, depth: usize) -> Result<()> {
    match lt {
        LogicalType::Struct { fields } => {
            if depth >= MAX_NESTED_DEPTH {
                return depth_error(column_name);
            }
            let mut seen: HashSet<&str> = HashSet::new();
            for field in fields {
                if !seen.insert(field.name.as_str()) {
                    return Err(ProtiumError::Schema {
                        column: column_name.into(),
                        reason: format!("duplicate field name '{}'", field.name),
                    });
                }
                validate_field_spec(field, column_name, depth + 1)?;
            }
        }
        LogicalType::List { inner } => {
            if depth >= MAX_NESTED_DEPTH {
                return depth_error(column_name);
            }
            validate_nested_type(inner, column_name, depth + 1)?;
        }
        LogicalType::Map { key, value } => {
            if depth >= MAX_NESTED_DEPTH {
                return depth_error(column_name);
            }
            if !is_valid_map_key_type(key) {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "Map keys cannot be nested, nullable or a dictionary".into(),
                });
            }
            validate_nested_type(key, column_name, depth + 1)?;
            validate_nested_type(value, column_name, depth + 1)?;
        }
        LogicalType::Nullable { inner } => {
            if depth >= MAX_NESTED_DEPTH {
                return depth_error(column_name);
            }
            validate_nested_type(inner, column_name, depth + 1)?;
        }
        LogicalType::Dictionary { inner } => {
            if depth >= MAX_NESTED_DEPTH {
                return depth_error(column_name);
            }
            validate_nested_type(inner, column_name, depth + 1)?;
        }
        LogicalType::Union { variants } => {
            if depth >= MAX_NESTED_DEPTH {
                return depth_error(column_name);
            }
            if variants.is_empty() {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "Union must have at least one variant".into(),
                });
            }
            if variants.len() > 255 {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: format!(
                        "Union has {} variants; maximum is 255 (tag fits in U8)",
                        variants.len()
                    ),
                });
            }
            let mut seen: HashSet<&str> = HashSet::new();
            for (v_name, v_lt) in variants {
                if v_name.is_empty() {
                    return Err(ProtiumError::Schema {
                        column: column_name.into(),
                        reason: "Union variant name cannot be empty".into(),
                    });
                }
                if !seen.insert(v_name.as_str()) {
                    return Err(ProtiumError::Schema {
                        column: column_name.into(),
                        reason: format!("duplicate Union variant name '{v_name}'"),
                    });
                }
                validate_nested_type(v_lt, column_name, depth + 1)?;
            }
        }
        _ => {} // leaf types have no nested structure to validate
    }
    Ok(())
}

/// Check the precision and scale of all decimals in a type.
///
/// [`ColumnSpec::validate`] does not do this, because it also decides which columns of a file
/// can be read. How decimals are stored does not depend on their digits.
fn validate_decimals(lt: &LogicalType, column_name: &str) -> Result<()> {
    let (kind, most, precision, scale) = match lt {
        LogicalType::Decimal128 { precision, scale } => ("Decimal128", 38, *precision, *scale),
        LogicalType::Decimal256 { precision, scale } => ("Decimal256", 76, *precision, *scale),
        LogicalType::Nullable { inner }
        | LogicalType::List { inner }
        | LogicalType::Dictionary { inner } => return validate_decimals(inner, column_name),
        LogicalType::Map { key, value } => {
            validate_decimals(key, column_name)?;
            return validate_decimals(value, column_name);
        }
        LogicalType::Struct { fields } => {
            let mut types = fields.iter().map(|field| &field.logical_type);
            return types.try_for_each(|lt| validate_decimals(lt, column_name));
        }
        LogicalType::Union { variants } => {
            let mut types = variants.iter().map(|(_, lt)| lt);
            return types.try_for_each(|lt| validate_decimals(lt, column_name));
        }
        _ => return Ok(()),
    };
    let reason = if precision == 0 || precision > most {
        format!("the precision of a {kind} must be 1 to {most}, not {precision}")
    } else if scale > precision {
        format!("the scale of a {kind} must be at most its precision of {precision}, not {scale}")
    } else {
        return Ok(());
    };
    Err(ProtiumError::Schema {
        column: column_name.into(),
        reason,
    })
}

fn depth_error(column_name: &str) -> Result<()> {
    Err(ProtiumError::Schema {
        column: column_name.into(),
        reason: format!(
            "its type is nested more than {MAX_NESTED_DEPTH} levels deep; a list, a map, a \
             struct, a union and a value that can be null are one level each"
        ),
    })
}

impl Schema {
    /// The columns of every group, by their position.
    pub(in crate::core) fn column_group_positions(&self) -> Result<Vec<Vec<usize>>> {
        let error = |name: &str, reason: &str| ProtiumError::Schema {
            column: name.into(),
            reason: reason.into(),
        };
        let mut used = HashSet::new();
        let mut groups = Vec::with_capacity(self.column_groups.len());
        for names in &self.column_groups {
            let mut columns = Vec::with_capacity(names.len());
            for name in names {
                let idx = self
                    .column_index(name)
                    .ok_or_else(|| error(name, "column of a group is not in the schema"))?;
                if !can_group(&self.columns[idx].logical_type) {
                    return Err(error(name, "nested columns cannot be in a column group"));
                }
                if !used.insert(idx) {
                    return Err(error(name, "column is in the column groups twice"));
                }
                columns.push(idx);
            }
            if columns.len() < 2 {
                let name = names.first().map_or("", String::as_str);
                return Err(error(name, "a column group needs at least two columns"));
            }
            groups.push(columns);
        }
        Ok(groups)
    }

    /// Validate all column specs and check for duplicate column names.
    pub fn validate(&self) -> Result<()> {
        for col in &self.columns {
            col.validate()?;
            validate_decimals(&col.logical_type, &col.name)?;
        }
        self.validate_names()
    }

    pub(super) fn validate_names(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for col in &self.columns {
            if col.name.is_empty() {
                return Err(empty_name());
            }
            if !seen.insert(col.name.as_str()) {
                return Err(ProtiumError::Schema {
                    column: col.name.clone(),
                    reason: "duplicate column name".into(),
                });
            }
        }
        self.column_group_positions()?;
        Ok(())
    }
}

impl LogicalColumn {
    /// Fail if this is not a column of type `lt`, or if its parts do not fit together.
    pub(crate) fn check(&self, lt: &LogicalType) -> Result<()> {
        self.check_with(lt, false)
    }

    /// Fail if [`ProtiumWriter::write_column`](crate::ProtiumWriter::write_column) would refuse
    /// this for a column of type `lt`, for example because a decimal has too many digits.
    pub fn validate(&self, lt: &LogicalType) -> Result<()> {
        self.check_with(lt, true)
    }

    fn check_with(&self, lt: &LogicalType, digits: bool) -> Result<()> {
        let inside = |place: &str, result: Result<()>| {
            result.map_err(|e| match e {
                ProtiumError::Schema { reason, .. } => {
                    schema_error(&format!("in {place}: {reason}"))
                }
                e => e,
            })
        };
        match (self, lt) {
            (Self::Primitive(values), LogicalType::Primitive { data_type }) => {
                if values.data_type() != *data_type {
                    return Err(schema_error(&format!(
                        "primitive type {:?} does not match schema {data_type:?}",
                        values.data_type(),
                    )));
                }
                Ok(())
            }
            (Self::Struct { fields }, LogicalType::Struct { fields: specs }) => {
                if fields.len() != specs.len() {
                    return Err(schema_error("Struct field count mismatch"));
                }
                let mut counts = fields
                    .iter()
                    .filter_map(|(name, column)| Some((name, column.known_row_count()?)));
                if let Some((first, rows)) = counts.next()
                    && let Some((name, other)) = counts.find(|&(_, other)| other != rows)
                {
                    return Err(schema_error(&format!(
                        "struct field '{name}' has {other} rows, but field '{first}' has {rows}"
                    )));
                }
                for ((name, column), spec) in fields.iter().zip(specs) {
                    if *name != spec.name {
                        return Err(schema_error(&format!(
                            "Struct field name mismatch: expected '{}', got '{name}'",
                            spec.name
                        )));
                    }
                    let place = format!("struct field '{name}'");
                    inside(&place, column.check_with(&spec.logical_type, digits))?;
                }
                Ok(())
            }
            (Self::List { offsets, values }, LogicalType::List { inner }) => {
                validate_offsets(offsets, values.row_count())?;
                inside("List inner", values.check_with(inner, digits))
            }
            (
                Self::Map {
                    offsets,
                    keys,
                    values,
                },
                LogicalType::Map {
                    key: key_type,
                    value: value_type,
                },
            ) => {
                let entries = keys.row_count();
                if values.row_count() != entries {
                    return Err(schema_error(&format!(
                        "Map keys has {entries} entries but values has {} entries",
                        values.row_count()
                    )));
                }
                validate_offsets(offsets, entries)?;
                inside("Map key", keys.check_with(key_type, digits))?;
                inside("Map value", values.check_with(value_type, digits))
            }
            (Self::Nullable { present, value }, LogicalType::Nullable { inner }) => {
                check_present(present, value)?;
                inside("Nullable inner", value.check_with(inner, digits))
            }
            (Self::Union { tags, variants }, LogicalType::Union { variants: specs }) => {
                let count = specs.len();
                if variants.len() != count {
                    return Err(schema_error(&format!(
                        "Union data has {} variants but schema has {count}",
                        variants.len()
                    )));
                }
                let mut rows = [0; 256];
                for &tag in tags {
                    rows[usize::from(tag)] += 1;
                }
                if let Some(tag) = (count..rows.len()).find(|&tag| rows[tag] > 0) {
                    return Err(schema_error(&format!(
                        "Union tag {tag} out of range for {count}-variant union"
                    )));
                }
                for (i, ((name, values), (expected, _))) in variants.iter().zip(specs).enumerate() {
                    if name != expected {
                        return Err(schema_error(&format!(
                            "Union variant name mismatch at index {i}: expected '{expected}', \
                             got '{name}'"
                        )));
                    }
                    if values.row_count() != rows[i] {
                        return Err(schema_error(&format!(
                            "Union variant '{name}' has {} rows but {} tags point to it",
                            values.row_count(),
                            rows[i]
                        )));
                    }
                }
                variants
                    .iter()
                    .zip(specs)
                    .try_for_each(|((_, values), (_, lt))| {
                        inside("Union variant", values.check_with(lt, digits))
                    })
            }
            (
                Self::Dictionary {
                    dictionary,
                    indices,
                },
                LogicalType::Dictionary { inner },
            ) => {
                validate_dict_indices(indices, dictionary.row_count())?;
                inside("Dictionary inner", dictionary.check_with(inner, digits))
            }
            // The highest precision is for all integers: DuckDB gives its 128-bit ones to Arrow
            // as decimals with 38 digits, although some have 39.
            (Self::Decimal128 { values }, LogicalType::Decimal128 { precision, scale })
                if digits && *precision < 38 =>
            {
                check_digits(values, *precision, *scale)
            }
            (Self::Decimal256 { values }, LogicalType::Decimal256 { precision, scale })
                if digits && *precision < 76 =>
            {
                check_digits(values, *precision, *scale)
            }
            (Self::Utf8(_), LogicalType::Utf8)
            | (Self::Binary(_), LogicalType::Binary)
            | (Self::Bool(_), LogicalType::Bool)
            | (Self::Uuid(_), LogicalType::Uuid)
            | (Self::Decimal128 { .. }, LogicalType::Decimal128 { .. })
            | (Self::Decimal256 { .. }, LogicalType::Decimal256 { .. })
            | (
                Self::Date32 { .. },
                LogicalType::Date {
                    unit: DateUnit::Days,
                },
            )
            | (
                Self::Date64 { .. },
                LogicalType::Date {
                    unit: DateUnit::Millis,
                },
            )
            | (Self::Datetime { .. }, LogicalType::Datetime { .. })
            | (Self::Time { .. }, LogicalType::Time { .. })
            | (Self::Duration { .. }, LogicalType::Duration { .. }) => Ok(()),
            _ => Err(schema_error("logical column shape does not match schema")),
        }
    }
}

pub(super) fn schema_error(msg: &str) -> ProtiumError {
    ProtiumError::Schema {
        column: "<unspecified>".into(),
        reason: msg.into(),
    }
}

fn validate_offsets(offsets: &[u32], values_len: usize) -> Result<()> {
    let Some(&last) = offsets.last() else {
        return Err(schema_error("offsets cannot be empty"));
    };
    if offsets[0] != 0 {
        return Err(schema_error("offsets[0] must be 0"));
    }
    if (last as usize) != values_len {
        return Err(schema_error(&format!(
            "last offset {last} does not match values len {values_len}",
        )));
    }
    for w in offsets.windows(2) {
        if w[1] < w[0] {
            return Err(schema_error("offsets must be non-decreasing"));
        }
    }
    Ok(())
}

fn check_present(present: &[bool], value: &LogicalColumn) -> Result<()> {
    let rows = present.iter().filter(|&&p| p).count();
    match value.known_row_count() {
        Some(values) if values != rows => Err(schema_error(&format!(
            "{values} values for {rows} rows that are not null"
        ))),
        None if rows > 0 => Err(schema_error("a struct without fields can only be null")),
        _ => Ok(()),
    }
}

/// Fail if a value of a decimal column has more than `precision` digits.
fn check_digits<T>(values: &[T], precision: u8, scale: u8) -> Result<()>
where
    T: Copy + Ord + FromStr + Into<I256>,
{
    let highest = "9".repeat(precision.into());
    let lowest = format!("-{highest}");
    let (Ok(lowest), Ok(highest)) = (lowest.parse::<T>(), highest.parse::<T>()) else {
        // The integers of this type have fewer digits.
        return Ok(());
    };
    match values.iter().find(|&v| *v < lowest || *v > highest) {
        Some(&value) => {
            let value = value.into().to_decimal_string(scale);
            Err(schema_error(&format!(
                "{value} has more than {precision} digits"
            )))
        }
        None => Ok(()),
    }
}
