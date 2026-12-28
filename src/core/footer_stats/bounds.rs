//! Compute bounds, null counts and finiteness for the physical leaves of a column.

use crate::core::coder::ColumnData;
use crate::core::float_order::{TotalOrder, finite_bounds};
use crate::core::int256::I256;
use crate::core::schema::{LogicalColumn, LogicalType};

use super::{MinMaxValue, PhysicalColumnStats, STATS_TRUNCATE_BYTES, used_entries};

/// Truncate a string to at most `STATS_TRUNCATE_BYTES` bytes, respecting
/// UTF-8 character boundaries.
fn truncate_str(s: &str) -> String {
    if s.len() <= STATS_TRUNCATE_BYTES {
        s.to_owned()
    } else {
        // Walk back to a valid UTF-8 boundary.
        let mut end = STATS_TRUNCATE_BYTES;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s[..end].to_owned()
    }
}

/// The part of a binary value that statistics keep.
fn truncate_bytes(b: &[u8]) -> &[u8] {
    &b[..b.len().min(STATS_TRUNCATE_BYTES)]
}

/// The statistics of a leaf without nulls whose values are described by `min` and `max`.
fn leaf_stats(min: Option<MinMaxValue>, max: Option<MinMaxValue>) -> PhysicalColumnStats {
    PhysicalColumnStats {
        min,
        max,
        null_count: Some(0),
        has_non_finite: None,
    }
}

/// The statistics of a leaf that holds structure, such as lengths, and not values.
fn structure_leaf() -> PhysicalColumnStats {
    leaf_stats(None, None)
}

/// The statistics of a leaf from its smallest and largest value.
fn bounded_leaf<'a, T: Ord + ?Sized + 'a>(
    values: impl IntoIterator<Item = &'a T, IntoIter: Clone>,
    to_value: impl Fn(&T) -> MinMaxValue,
) -> PhysicalColumnStats {
    let values = values.into_iter();
    leaf_stats(
        values.clone().min().map(&to_value),
        values.max().map(&to_value),
    )
}

/// The statistics of a leaf of floats.
///
/// NaN has no place between the other values, and infinities would make bounds useless,
/// so the bounds leave them out, and `has_non_finite` tells whether there are any. -0.0 is before 0.0, as in Arrow's
/// comparisons.
fn float_leaf<F: TotalOrder>(
    values: &[F],
    to_value: impl Fn(F) -> MinMaxValue,
) -> PhysicalColumnStats {
    let bounds = finite_bounds(values).map(|(min, max)| (to_value(min), to_value(max)));
    let (min, max) = bounds.unzip();
    // Without stopping early, so that the compiler can check many values at once.
    let any_not_finite = values.iter().fold(false, |any, x| any | !x.finite());
    PhysicalColumnStats {
        has_non_finite: Some(any_not_finite),
        ..leaf_stats(min, max)
    }
}

fn number_leaf(data: &ColumnData) -> PhysicalColumnStats {
    use MinMaxValue as V;
    match data {
        ColumnData::I8(v) => bounded_leaf(v, |&x| V::I8(x)),
        ColumnData::I16(v) => bounded_leaf(v, |&x| V::I16(x)),
        ColumnData::I32(v) => bounded_leaf(v, |&x| V::I32(x)),
        ColumnData::I64(v) => bounded_leaf(v, |&x| V::I64(x)),
        ColumnData::U8(v) => bounded_leaf(v, |&x| V::U8(x)),
        ColumnData::U16(v) => bounded_leaf(v, |&x| V::U16(x)),
        ColumnData::U32(v) => bounded_leaf(v, |&x| V::U32(x)),
        ColumnData::U64(v) => bounded_leaf(v, |&x| V::U64(x)),
        ColumnData::F16(v) => float_leaf(v, |x| V::F16(x.to_f32())),
        ColumnData::F32(v) => float_leaf(v, V::F32),
        ColumnData::F64(v) => float_leaf(v, V::F64),
        ColumnData::Bytes(_) => structure_leaf(),
    }
}

/// Compute per-leaf statistics for a `LogicalColumn` before it is decomposed
/// into `ColumnData` parts.
///
/// Returns one entry per physical field in the same order as
/// `logical_type.physical_fields()`. For non-leaf-bearing roles (e.g. the
/// `present` bitmap of a Nullable, lengths of a List) the entry has no bounds.
pub(in crate::core) fn compute_stats_for_logical_column(
    data: &LogicalColumn,
    lt: &LogicalType,
) -> Vec<PhysicalColumnStats> {
    use LogicalColumn as LC;
    use LogicalType as LT;
    match (data, lt) {
        (LC::Primitive(d), _) => {
            vec![number_leaf(d)]
        }
        // [lengths, data]
        (LC::Utf8(strings), LT::Utf8) => {
            let data = bounded_leaf(strings, |s| MinMaxValue::Utf8(truncate_str(s)));
            vec![structure_leaf(), data]
        }
        (LC::Binary(blobs), LT::Binary) => {
            let data = bounded_leaf(blobs, |b| MinMaxValue::Binary(truncate_bytes(b).to_vec()));
            vec![structure_leaf(), data]
        }
        // The dictionary's entries are the column's values. The indices come last.
        (
            LC::Dictionary {
                dictionary,
                indices,
            },
            LT::Dictionary { inner },
        ) => {
            let mut result = match used_entries(dictionary, indices) {
                Some(entries) => compute_stats_for_logical_column(&entries, inner),
                None => vec![PhysicalColumnStats::default(); inner.physical_field_count()],
            };
            result.push(structure_leaf());
            result
        }
        (LC::Struct { fields: columns }, LT::Struct { fields: specs }) => columns
            .iter()
            .zip(specs)
            .flat_map(|((_, col), spec)| compute_stats_for_logical_column(col, &spec.logical_type))
            .collect(),
        // Offsets come first.
        (LC::List { values, .. }, LT::List { inner }) => {
            let mut result = vec![structure_leaf()];
            result.extend(compute_stats_for_logical_column(values, inner));
            result
        }
        (LC::Map { keys, values, .. }, LT::Map { key, value }) => {
            let mut result = vec![structure_leaf()];
            result.extend(compute_stats_for_logical_column(keys, key));
            result.extend(compute_stats_for_logical_column(values, value));
            result
        }
        // The null flags come first and count the nulls. The rest describes the values
        // that are not null.
        (LC::Nullable { present, value }, LT::Nullable { inner }) => {
            let null_count = present.iter().filter(|&&p| !p).count() as u64;
            let mut result = vec![PhysicalColumnStats {
                null_count: Some(null_count),
                ..structure_leaf()
            }];
            result.extend(compute_stats_for_logical_column(value, inner));
            result
        }
        // The tags come first.
        (LC::Union { variants, .. }, LT::Union { variants: specs }) => {
            let mut result = vec![structure_leaf()];
            for ((_, col), (_, spec)) in variants.iter().zip(specs) {
                result.extend(compute_stats_for_logical_column(col, spec));
            }
            result
        }
        (LC::Bool(values), LT::Bool) => vec![bounded_leaf(values, |&v| MinMaxValue::Bool(v))],
        // The leaves hold the two halves of the values. The first one has the bounds of
        // the whole values.
        (LC::Decimal128 { values }, LT::Decimal128 { precision, scale }) => {
            let to_value = |&v: &i128| MinMaxValue::Decimal128 {
                high: (v >> 64) as i64,
                low: v as i64,
                precision: *precision,
                scale: *scale,
            };
            vec![bounded_leaf(values, to_value), structure_leaf()]
        }
        (LC::Date32 { values }, LT::Date { unit }) => {
            let to_value = |&value: &i32| MinMaxValue::Date {
                value: value.into(),
                unit: *unit,
            };
            vec![bounded_leaf(values, to_value)]
        }
        (LC::Date64 { values }, LT::Date { unit }) => {
            let to_value = |&value: &i64| MinMaxValue::Date { value, unit: *unit };
            vec![bounded_leaf(values, to_value)]
        }
        (LC::Datetime { values }, LT::Datetime { unit, timezone }) => {
            let to_value = |&value: &i64| MinMaxValue::Datetime {
                value,
                unit: *unit,
                timezone: timezone.clone(),
            };
            vec![bounded_leaf(values, to_value)]
        }
        (LC::Time { values }, LT::Time { unit }) => {
            let to_value = |&value: &i64| MinMaxValue::Time { value, unit: *unit };
            vec![bounded_leaf(values, to_value)]
        }
        (LC::Duration { values }, LT::Duration { unit }) => {
            let to_value = |&value: &i64| MinMaxValue::Duration { value, unit: *unit };
            vec![bounded_leaf(values, to_value)]
        }
        // The first of the four leaves has the bounds of the whole values.
        (LC::Decimal256 { values }, LT::Decimal256 { precision, scale }) => {
            let to_value = |&value: &I256| MinMaxValue::Decimal256 {
                value,
                precision: *precision,
                scale: *scale,
            };
            let mut stats = vec![structure_leaf(); 4];
            stats[0] = bounded_leaf(values, to_value);
            stats
        }
        (LC::Uuid(values), LT::Uuid) => vec![bounded_leaf(values, |&v| MinMaxValue::Uuid(v))],
        // The data does not match the type, which decomposing it will report.
        _ => vec![PhysicalColumnStats::default(); lt.physical_field_count()],
    }
}
