//! Split and rebuild columns in the physical order defined by the logical type.

use super::dictionary::validate_dict_indices;
use super::validation::schema_error;
use super::{DateUnit, FieldSpec, LogicalColumn, LogicalType};
use crate::core::{ColumnData, DataType, I256, ProtiumError, Result, Slice, SliceColumn};

impl LogicalColumn {
    /// Decompose this logical column into its ordered list of physical
    /// `ColumnData` parts, validated against `lt`.
    ///
    /// The physical part ordering matches [`LogicalType::physical_fields`].
    pub fn decompose(self, lt: &LogicalType) -> Result<Vec<ColumnData>> {
        self.check(lt)?;
        let mut parts = Vec::new();
        self.take_apart(&mut parts);
        Ok(parts)
    }

    /// The physical parts of a column that [`check`](Self::check) accepts.
    pub(in crate::core) fn take_apart(self, parts: &mut Vec<ColumnData>) {
        match self {
            Self::Primitive(values) => parts.push(values),
            Self::Utf8(texts) => parts.extend(lengths_and_data(texts)),
            Self::Binary(values) => parts.extend(lengths_and_data(values)),
            Self::Bool(values) => parts.push(ColumnData::U8(bools_to_bytes(&values))),
            Self::Date32 { values } => parts.push(ColumnData::I32(values)),
            Self::Date64 { values }
            | Self::Datetime { values }
            | Self::Time { values }
            | Self::Duration { values } => parts.push(ColumnData::I64(values)),
            Self::Decimal128 { values } => {
                parts.push(ColumnData::I64(
                    values.iter().map(|v| (v >> 64) as i64).collect(),
                ));
                parts.push(ColumnData::I64(values.iter().map(|&v| v as i64).collect()));
            }
            Self::Decimal256 { values } => {
                parts.extend(decimal256_words(&values).map(ColumnData::I64));
            }
            Self::Uuid(values) => {
                let bytes = values.iter().flat_map(|v| v.to_be_bytes());
                parts.push(ColumnData::Bytes(bytes.collect()));
            }
            Self::Struct { fields } => {
                for (_, column) in fields {
                    column.take_apart(parts);
                }
            }
            Self::List { offsets, values } => {
                parts.push(ColumnData::U32(lengths(&offsets)));
                values.take_apart(parts);
            }
            Self::Map {
                offsets,
                keys,
                values,
            } => {
                parts.push(ColumnData::U32(lengths(&offsets)));
                keys.take_apart(parts);
                values.take_apart(parts);
            }
            Self::Nullable { present, value } => {
                parts.push(ColumnData::U8(bools_to_bytes(&present)));
                value.take_apart(parts);
            }
            Self::Union { tags, variants } => {
                parts.push(ColumnData::U8(tags));
                for (_, values) in variants {
                    values.take_apart(parts);
                }
            }
            Self::Dictionary {
                dictionary,
                indices,
            } => {
                dictionary.take_apart(parts);
                parts.push(ColumnData::U32(indices));
            }
        }
    }

    /// Reconstruct a `LogicalColumn` from its physical `parts`, given the
    /// logical type `lt` and the original `row_count`.
    ///
    /// This is the inverse of [`decompose`]; `parts` must be in the same order
    /// as [`LogicalType::physical_fields`] returns.
    ///
    /// [`decompose`]: LogicalColumn::decompose
    pub fn compose(parts: Vec<ColumnData>, lt: &LogicalType, row_count: usize) -> Result<Self> {
        /// Pull the next physical part from the iterator, returning a typed
        /// error if the iterator is unexpectedly exhausted.
        fn take_part(it: &mut std::vec::IntoIter<ColumnData>) -> Result<ColumnData> {
            it.next()
                .ok_or_else(|| schema_error("internal: missing physical column part"))
        }

        let fields = lt.physical_fields();
        if parts.len() != fields.len() {
            return Err(schema_error(&format!(
                "expected {} physical parts for {lt:?}, got {}",
                fields.len(),
                parts.len()
            )));
        }
        match lt {
            LogicalType::Unknown { reason } => Err(schema_error(reason)),
            LogicalType::Primitive { data_type } => {
                let mut it = parts.into_iter();
                let v = take_part(&mut it)?;
                check_type(&v, *data_type)?;
                if v.len() != row_count {
                    return Err(schema_error(&format!(
                        "{} values for {row_count} rows",
                        v.len()
                    )));
                }
                Ok(Self::Primitive(v))
            }
            LogicalType::Utf8 => {
                let mut it = parts.into_iter();
                let (lengths, data) = (take_part(&mut it)?, take_part(&mut it)?);
                from_lengths(lengths, data, row_count).map(Self::Utf8)
            }
            LogicalType::Binary => {
                let mut it = parts.into_iter();
                let (lengths, data) = (take_part(&mut it)?, take_part(&mut it)?);
                from_lengths(lengths, data, row_count).map(Self::Binary)
            }
            LogicalType::Struct {
                fields: spec_fields,
            } => {
                let mut it = parts.into_iter();
                let mut result_fields = Vec::with_capacity(spec_fields.len());
                for spec_field in spec_fields {
                    let leaf_count = spec_field.logical_type.physical_fields().len();
                    let field_parts: Vec<ColumnData> = it.by_ref().take(leaf_count).collect();
                    if field_parts.len() != leaf_count {
                        return Err(schema_error(&format!(
                            "insufficient parts for struct field '{}'",
                            spec_field.name
                        )));
                    }
                    let col =
                        LogicalColumn::compose(field_parts, &spec_field.logical_type, row_count)
                            .map_err(|e| match e {
                                ProtiumError::Schema { reason, .. } => schema_error(&format!(
                                    "in struct field '{}': {reason}",
                                    spec_field.name
                                )),
                                other => other,
                            })?;
                    result_fields.push((spec_field.name.clone(), col));
                }
                Ok(Self::Struct {
                    fields: result_fields,
                })
            }
            LogicalType::List { inner } => {
                let mut it = parts.into_iter();
                // ok_or_else instead of unwrap since parts.len() was only checked against
                // physical_fields().len(), and we need to be safe if inner is empty.
                let lengths = expect_u32(
                    it.next()
                        .ok_or_else(|| schema_error("List lengths missing"))?,
                )?;
                let offsets = offsets(&lengths, row_count)?;
                let inner_count = offsets.last().copied().unwrap_or(0) as usize;
                let inner_parts: Vec<ColumnData> = it.collect();
                let values = LogicalColumn::compose(inner_parts, inner, inner_count).map_err(
                    |e| match e {
                        ProtiumError::Schema { reason, .. } => {
                            schema_error(&format!("in List inner: {reason}"))
                        }
                        other => other,
                    },
                )?;
                Ok(Self::List {
                    offsets,
                    values: Box::new(values),
                })
            }
            LogicalType::Map { key, value } => {
                let mut it = parts.into_iter();
                let lengths = expect_u32(
                    it.next()
                        .ok_or_else(|| schema_error("Map lengths missing"))?,
                )?;
                let offsets = offsets(&lengths, row_count)?;
                let entry_count = offsets.last().copied().unwrap_or(0) as usize;
                let key_leaf_count = key.physical_fields().len();
                let key_parts: Vec<ColumnData> = it.by_ref().take(key_leaf_count).collect();
                if key_parts.len() != key_leaf_count {
                    return Err(schema_error("insufficient parts for Map keys"));
                }
                let keys_col =
                    LogicalColumn::compose(key_parts, key, entry_count).map_err(|e| match e {
                        ProtiumError::Schema { reason, .. } => {
                            schema_error(&format!("in Map key: {reason}"))
                        }
                        other => other,
                    })?;
                let value_parts: Vec<ColumnData> = it.collect();
                let values_col = LogicalColumn::compose(value_parts, value, entry_count).map_err(
                    |e| match e {
                        ProtiumError::Schema { reason, .. } => {
                            schema_error(&format!("in Map value: {reason}"))
                        }
                        other => other,
                    },
                )?;
                Ok(Self::Map {
                    offsets,
                    keys: Box::new(keys_col),
                    values: Box::new(values_col),
                })
            }
            LogicalType::Nullable { inner } => {
                let mut it = parts.into_iter();
                let present_bytes = expect_u8(
                    it.next()
                        .ok_or_else(|| schema_error("Nullable present missing"))?,
                )?;
                let present = bytes_to_bools(&present_bytes, row_count, "present")?;
                let present_count = present.iter().filter(|&&p| p).count();
                let inner_parts: Vec<ColumnData> = it.collect();
                let value = LogicalColumn::compose(inner_parts, inner, present_count).map_err(
                    |e| match e {
                        ProtiumError::Schema { reason, .. } => {
                            schema_error(&format!("in Nullable inner: {reason}"))
                        }
                        other => other,
                    },
                )?;
                Ok(Self::Nullable {
                    present,
                    value: Box::new(value),
                })
            }
            LogicalType::Union {
                variants: spec_variants,
            } => {
                let mut it = parts.into_iter();
                let tag_bytes =
                    expect_u8(it.next().ok_or_else(|| schema_error("Union tag missing"))?)?;
                if tag_bytes.len() != row_count {
                    return Err(schema_error("Union tag length mismatch"));
                }
                let n_variants = spec_variants.len();
                if let Some(&bad) = tag_bytes.iter().find(|&&t| (t as usize) >= n_variants) {
                    return Err(schema_error(&format!(
                        "Union tag {bad} out of range for {n_variants}-variant union"
                    )));
                }
                let mut result_variants = Vec::with_capacity(n_variants);
                for (v_idx, (v_name, v_lt)) in spec_variants.iter().enumerate() {
                    let v_count = tag_bytes.iter().filter(|&&t| t as usize == v_idx).count();
                    let leaf_count = v_lt.physical_fields().len();
                    let v_parts: Vec<ColumnData> = it.by_ref().take(leaf_count).collect();
                    if v_parts.len() != leaf_count {
                        return Err(schema_error(&format!(
                            "insufficient physical parts for union variant '{v_name}'"
                        )));
                    }
                    let v_col =
                        LogicalColumn::compose(v_parts, v_lt, v_count).map_err(|e| match e {
                            ProtiumError::Schema { reason, .. } => {
                                schema_error(&format!("in union variant '{v_name}': {reason}"))
                            }
                            other => other,
                        })?;
                    result_variants.push((v_name.clone(), v_col));
                }
                Ok(Self::Union {
                    tags: tag_bytes,
                    variants: result_variants,
                })
            }
            // --- Bool ---
            LogicalType::Bool => {
                let mut it = parts.into_iter();
                let bytes = expect_u8(take_part(&mut it)?)?;
                Ok(Self::Bool(bytes_to_bools(&bytes, row_count, "Bool")?))
            }
            // --- Decimal128 ---
            LogicalType::Decimal128 { .. } => {
                let mut it = parts.into_iter();
                let highs = expect_i64(take_part(&mut it)?)?;
                let lows = expect_i64(take_part(&mut it)?)?;
                if highs.len() != row_count || lows.len() != row_count {
                    return Err(schema_error("Decimal128 high/low leaf length mismatch"));
                }
                let values: Vec<i128> = highs
                    .into_iter()
                    .zip(lows)
                    .map(|(h, l)| ((h as i128) << 64) | (l as u64 as i128))
                    .collect();
                Ok(Self::Decimal128 { values })
            }
            // --- Date (Days) ---
            LogicalType::Date {
                unit: DateUnit::Days,
            } => {
                let mut it = parts.into_iter();
                let vals = expect_i32(take_part(&mut it)?)?;
                if vals.len() != row_count {
                    return Err(schema_error("Date32 leaf length mismatch"));
                }
                Ok(Self::Date32 { values: vals })
            }
            // --- Date (Millis) ---
            LogicalType::Date {
                unit: DateUnit::Millis,
            } => {
                let mut it = parts.into_iter();
                let vals = expect_i64(take_part(&mut it)?)?;
                if vals.len() != row_count {
                    return Err(schema_error("Date64 leaf length mismatch"));
                }
                Ok(Self::Date64 { values: vals })
            }
            // --- Datetime ---
            LogicalType::Datetime { .. } => {
                let mut it = parts.into_iter();
                let vals = expect_i64(take_part(&mut it)?)?;
                if vals.len() != row_count {
                    return Err(schema_error("Datetime leaf length mismatch"));
                }
                Ok(Self::Datetime { values: vals })
            }
            LogicalType::Time { .. } | LogicalType::Duration { .. } => {
                let mut it = parts.into_iter();
                let values = expect_i64(take_part(&mut it)?)?;
                if values.len() != row_count {
                    return Err(schema_error("time leaf length mismatch"));
                }
                Ok(match lt {
                    LogicalType::Time { .. } => Self::Time { values },
                    _ => Self::Duration { values },
                })
            }
            // --- Decimal256 ---
            LogicalType::Decimal256 { .. } => {
                let mut it = parts.into_iter();
                let mut word = || {
                    let word = expect_i64(take_part(&mut it)?)?;
                    if word.len() != row_count {
                        return Err(schema_error("Decimal256 leaf length mismatch"));
                    }
                    Ok(word)
                };
                let words = [word()?, word()?, word()?, word()?];
                let values = (0..row_count)
                    .map(|row| I256::from_words([0, 1, 2, 3].map(|w| words[w][row])))
                    .collect();
                Ok(Self::Decimal256 { values })
            }
            // --- Uuid ---
            LogicalType::Uuid => {
                let mut it = parts.into_iter();
                let data = expect_bytes(take_part(&mut it)?)?;
                let (uuids, rest) = data.as_chunks::<16>();
                if uuids.len() != row_count || !rest.is_empty() {
                    return Err(schema_error("Uuid leaf length mismatch"));
                }
                Ok(Self::Uuid(
                    uuids.iter().map(|&b| u128::from_be_bytes(b)).collect(),
                ))
            }
            // --- Dictionary ---
            LogicalType::Dictionary { inner } => {
                let inner_leaf_count = inner.physical_fields().len();
                // Last part is the indices leaf.
                let mut it = parts.into_iter();
                let inner_parts: Vec<ColumnData> = it.by_ref().take(inner_leaf_count).collect();
                let indices_cd = it
                    .next()
                    .ok_or_else(|| schema_error("Dictionary indices missing"))?;
                let indices = expect_u32(indices_cd)?;
                if indices.len() != row_count {
                    return Err(schema_error(&format!(
                        "Dictionary indices length {} != row_count {row_count}",
                        indices.len()
                    )));
                }
                if inner_parts.len() != inner_leaf_count {
                    return Err(schema_error("insufficient parts for Dictionary inner type"));
                }
                // Recover the cardinality (the dictionary's own row count) from the inner leaves.
                let cardinality = parts_logical_row_count(&inner_parts, inner)?;
                let dictionary = LogicalColumn::compose(inner_parts, inner, cardinality).map_err(
                    |e| match e {
                        ProtiumError::Schema { reason, .. } => {
                            schema_error(&format!("in Dictionary inner: {reason}"))
                        }
                        other => other,
                    },
                )?;
                // Validate that every index is within cardinality bounds.
                validate_dict_indices(&indices, cardinality)?;
                Ok(Self::Dictionary {
                    dictionary: Box::new(dictionary),
                    indices,
                })
            }
        }
    }
}

/// Recover the number of logical rows that the physical `parts` represent for
/// `lt`, without having access to the original `row_count` parameter.
///
/// This is used in [`LogicalColumn::compose`] for `Dictionary` columns:
/// the dictionary's own row count (cardinality) differs from the logical row
/// count of the outer column, and must be reconstructed from the inner leaves.
fn parts_logical_row_count(parts: &[ColumnData], lt: &LogicalType) -> Result<usize> {
    if parts.is_empty() {
        // A struct without fields.
        return Ok(0);
    }
    match lt {
        LogicalType::Unknown { reason } => Err(schema_error(reason)),
        // Primitive leaf: row count = length of the single leaf.
        LogicalType::Primitive { .. }
        | LogicalType::Bool
        | LogicalType::Date { .. }
        | LogicalType::Datetime { .. }
        | LogicalType::Time { .. }
        | LogicalType::Duration { .. } => Ok(parts[0].len()),
        // Several leaves of equal length.
        LogicalType::Decimal128 { .. } | LogicalType::Decimal256 { .. } => Ok(parts[0].len()),
        // 16 bytes per row.
        LogicalType::Uuid => Ok(parts[0].len() / 16),
        // Utf8 / Binary / List / Map: first leaf is the lengths; one entry per row.
        LogicalType::Utf8
        | LogicalType::Binary
        | LogicalType::List { .. }
        | LogicalType::Map { .. } => Ok(parts[0].len()),
        // Nullable: first leaf is the U8 present bitmap; one entry per row.
        LogicalType::Nullable { .. } => Ok(parts[0].len()),
        // Struct: recurse on the first field that has leaves (all fields share row count).
        LogicalType::Struct { fields } => {
            let leaves = |field: &FieldSpec| field.logical_type.physical_fields().len();
            let Some(field) = fields.iter().find(|&field| leaves(field) > 0) else {
                return Ok(0);
            };
            let field_parts = &parts[..leaves(field).min(parts.len())];
            parts_logical_row_count(field_parts, &field.logical_type)
        }
        // Union: first leaf is the U8 tag; one entry per row.
        LogicalType::Union { .. } => Ok(parts[0].len()),
        // Dictionary{inner}: last leaf is the indices.
        LogicalType::Dictionary { .. } => {
            if parts.is_empty() {
                return Err(schema_error(
                    "parts_logical_row_count: Dictionary needs at least 1 part",
                ));
            }
            let indices = expect_u32(parts[parts.len() - 1].clone())?;
            Ok(indices.len())
        }
    }
}

/// The physical columns of texts or byte strings: the length of every value, and all their
/// bytes.
pub(crate) fn lengths_and_data<T: Slice + ?Sized>(values: SliceColumn<T>) -> [ColumnData; 2] {
    let (offsets, data) = values.into_parts();
    [ColumnData::U32(lengths(&offsets)), ColumnData::Bytes(data)]
}

/// The inverse of [`lengths_and_data`].
fn from_lengths<T: Slice + ?Sized>(
    lengths: ColumnData,
    data: ColumnData,
    row_count: usize,
) -> Result<SliceColumn<T>> {
    let offsets = offsets(&expect_u32(lengths)?, row_count)?;
    let data = expect_bytes(data)?;
    if offsets.last().map(|&end| end as usize) != Some(data.len()) {
        return Err(schema_error(
            "the lengths of the values do not fit their bytes",
        ));
    }
    SliceColumn::from_parts(offsets, data).map_err(|e| match e {
        ProtiumError::Format(reason) => schema_error(&reason),
        e => e,
    })
}

fn wrong_number_of_lengths(lengths: usize, row_count: usize) -> ProtiumError {
    schema_error(&format!("{lengths} lengths for {row_count} rows"))
}

/// How many items every row has. `offsets` are valid.
pub(crate) fn lengths(offsets: &[u32]) -> Vec<u32> {
    offsets.windows(2).map(|w| w[1] - w[0]).collect()
}

/// The inverse of [`lengths`].
fn offsets(lengths: &[u32], row_count: usize) -> Result<Vec<u32>> {
    if lengths.len() != row_count {
        return Err(wrong_number_of_lengths(lengths.len(), row_count));
    }
    let sum: u64 = lengths.iter().map(|&length| u64::from(length)).sum();
    if u32::try_from(sum).is_err() {
        return Err(schema_error("the lengths of the rows are too large"));
    }
    let mut offsets = Vec::with_capacity(row_count + 1);
    let mut end = 0;
    offsets.push(end);
    offsets.extend(lengths.iter().map(|&length| {
        end += length;
        end
    }));
    Ok(offsets)
}

fn bools_to_bytes(values: &[bool]) -> Vec<u8> {
    values.iter().map(|&b| b as u8).collect()
}

pub(crate) fn bytes_to_bools(bytes: &[u8], row_count: usize, what: &str) -> Result<Vec<bool>> {
    if bytes.len() != row_count {
        return Err(schema_error(&format!(
            "{what} column length {} != row_count {row_count}",
            bytes.len()
        )));
    }
    Ok(bytes.iter().map(|&b| b != 0).collect())
}

fn check_type(d: &ColumnData, expected: DataType) -> Result<()> {
    if d.data_type() != expected {
        return Err(schema_error(&format!(
            "expected physical type {expected:?}, got {:?}",
            d.data_type()
        )));
    }
    Ok(())
}

fn expect_u32(d: ColumnData) -> Result<Vec<u32>> {
    if let ColumnData::U32(v) = d {
        Ok(v)
    } else {
        Err(schema_error(&format!(
            "expected U32, got {:?}",
            d.data_type()
        )))
    }
}

fn expect_u8(d: ColumnData) -> Result<Vec<u8>> {
    if let ColumnData::U8(v) = d {
        Ok(v)
    } else {
        Err(schema_error(&format!(
            "expected U8, got {:?}",
            d.data_type()
        )))
    }
}

fn expect_bytes(d: ColumnData) -> Result<Vec<u8>> {
    if let ColumnData::Bytes(v) = d {
        Ok(v)
    } else {
        Err(schema_error(&format!(
            "expected Bytes, got {:?}",
            d.data_type()
        )))
    }
}

/// The 64-bit words of decimals, from the highest to the lowest.
fn decimal256_words(values: &[I256]) -> [Vec<i64>; 4] {
    [0, 1, 2, 3].map(|word| values.iter().map(|v| v.to_words()[word]).collect())
}

fn expect_i64(d: ColumnData) -> Result<Vec<i64>> {
    if let ColumnData::I64(v) = d {
        Ok(v)
    } else {
        Err(schema_error(&format!(
            "expected I64, got {:?}",
            d.data_type()
        )))
    }
}

fn expect_i32(d: ColumnData) -> Result<Vec<i32>> {
    if let ColumnData::I32(v) = d {
        Ok(v)
    } else {
        Err(schema_error(&format!(
            "expected I32, got {:?}",
            d.data_type()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::TimeUnit;
    /// A page with too few or too many values must not move the rows behind it.
    #[test]
    fn a_wrong_number_of_values_is_an_error() {
        let millis = TimeUnit::Millis;
        let i64s = || ColumnData::I64(vec![7; 3]);
        let cases: Vec<(LogicalType, Vec<ColumnData>)> = vec![
            (
                LogicalType::Primitive {
                    data_type: DataType::I64,
                },
                vec![i64s()],
            ),
            (LogicalType::Bool, vec![ColumnData::U8(vec![1; 3])]),
            (
                LogicalType::Utf8,
                vec![
                    ColumnData::U32(vec![1; 3]),
                    ColumnData::Bytes(b"abc".to_vec()),
                ],
            ),
            (
                LogicalType::Decimal128 {
                    precision: 5,
                    scale: 2,
                },
                vec![i64s(), i64s()],
            ),
            (
                LogicalType::Decimal256 {
                    precision: 50,
                    scale: 2,
                },
                vec![i64s(), i64s(), i64s(), i64s()],
            ),
            (
                LogicalType::Date {
                    unit: DateUnit::Days,
                },
                vec![ColumnData::I32(vec![7; 3])],
            ),
            (
                LogicalType::Date {
                    unit: DateUnit::Millis,
                },
                vec![i64s()],
            ),
            (LogicalType::Time { unit: millis }, vec![i64s()]),
            (LogicalType::Duration { unit: millis }, vec![i64s()]),
            (LogicalType::Uuid, vec![ColumnData::Bytes(vec![7; 48])]),
        ];
        for (lt, leaves) in cases {
            for rows in [2, 4] {
                let result = LogicalColumn::compose(leaves.clone(), &lt, rows);
                assert!(result.is_err(), "{lt:?} with {rows} rows");
            }
            let column = LogicalColumn::compose(leaves, &lt, 3).unwrap();
            assert_eq!(column.row_count(), 3, "{lt:?}");
        }
    }
}
