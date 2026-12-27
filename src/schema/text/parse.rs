//! Read a flat column using the same rules for each text format.

use crate::optimizer::reshape_to_schema_type;
use crate::{LogicalColumn, LogicalType, ProtiumError, Result, StringColumn};

use super::decimal::{parse_decimal128_str, parse_decimal256_str};
use super::number::parse_primitive_vec;
use super::temporal::{
    date_string_to_days, dates, parse_datetime, parse_time, parse_whole_number, ticks_per_day,
};

/// The bytes for hexadecimal digits, two for each byte. `None` if `s` has anything else.
pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| char::from(c).to_digit(16);
    let (pairs, rest) = s.as_bytes().as_chunks();
    let bytes = pairs
        .iter()
        .map(|&[high, low]| Some((digit(high)? << 4 | digit(low)?) as u8));
    bytes.collect::<Option<_>>().filter(|_| rest.is_empty())
}

/// Convert accumulated string values to a [`LogicalColumn`] given a target
/// [`LogicalType`].
///
/// For nullable columns, each string in `nulls` represents a null. For other columns,
/// every input is a value. Fails if a value does not fit the requested type.
///
/// Only flat types are supported:
/// - `Primitive { data_type }`
/// - `Utf8`
/// - `Binary`, as hexadecimal digits
/// - `Bool`
/// - `Decimal128`, `Decimal256`, `Date`, `Datetime`, `Time`, `Duration`, `Uuid`
/// - `Dictionary` and `Nullable` of these
///
/// Other types return an error with a clear message.
pub fn parse_column(
    values: &StringColumn,
    lt: &LogicalType,
    nulls: &[String],
) -> Result<LogicalColumn> {
    match lt {
        LogicalType::Unknown { reason } => Err(ProtiumError::Format(reason.clone())),
        LogicalType::Primitive { data_type } => {
            let cd = parse_primitive_vec(values, *data_type)?;
            Ok(LogicalColumn::Primitive(cd))
        }
        LogicalType::Utf8 => Ok(LogicalColumn::Utf8(values.clone())),
        LogicalType::Binary => {
            let blobs = values.iter().enumerate().map(|(i, s)| {
                hex_decode(s).ok_or_else(|| {
                    ProtiumError::Format(format!("row {i}: {s:?} is not in hexadecimal digits"))
                })
            });
            LogicalColumn::binary(blobs.collect::<Result<Vec<_>>>()?)
        }
        LogicalType::Nullable { inner } => match inner.as_ref() {
            // Nullable<Dictionary<T>>: the optimizer can promote the inner of a
            // nullable column. Load as Nullable<T> (T = the dict's inner), then
            // dict-encode the inner via reshape.
            LogicalType::Dictionary { inner: dict_inner } => {
                let nullable_plain = LogicalType::Nullable {
                    inner: dict_inner.clone(),
                };
                let plain = parse_column(values, &nullable_plain, nulls)?;
                reshape_to_schema_type(plain, lt)
            }
            inner => {
                let (present, non_null_strs) = split_nullable(values, nulls)?;
                Ok(LogicalColumn::Nullable {
                    present,
                    value: Box::new(parse_column(&non_null_strs, inner, nulls)?),
                })
            }
        },
        // Structured types are not supported by the flat loader.
        LogicalType::Struct { .. }
        | LogicalType::List { .. }
        | LogicalType::Map { .. }
        | LogicalType::Union { .. } => Err(ProtiumError::Format(format!(
            "a flat column of text cannot represent {lt:?}"
        ))),
        LogicalType::Dictionary { inner } => {
            // The optimizer can promote a column to Dictionary. Load the plain
            // inner column then dict-encode it to match the schema.
            let inner_col = parse_column(values, inner, nulls)?;
            reshape_to_schema_type(inner_col, lt)
        }
        // Semantic types: parse from string representation.
        LogicalType::Bool => parse_bools(values),
        LogicalType::Decimal128 { precision, scale } => {
            let values = values
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    parse_decimal128_str(s, *precision, *scale).ok_or_else(|| {
                        ProtiumError::Format(format!("row {i}: cannot parse {s:?} as {lt:?}"))
                    })
                })
                .collect::<Result<_>>()?;
            Ok(LogicalColumn::Decimal128 { values })
        }
        LogicalType::Date { unit } => {
            let days = values.iter().enumerate().map(|(i, s)| {
                date_string_to_days(s.trim()).ok_or_else(|| {
                    ProtiumError::Format(format!("row {i}: cannot parse {s:?} as a date"))
                })
            });
            Ok(dates(days.collect::<Result<_>>()?, *unit))
        }
        LogicalType::Datetime { unit, .. } => {
            let v: Vec<i64> = values
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    parse_whole_number(s)
                        .or_else(|| parse_datetime(s.trim(), *unit))
                        .ok_or_else(|| {
                            ProtiumError::Format(format!(
                                "row {i}: cannot parse {s:?} as Datetime ({unit:?})"
                            ))
                        })
                })
                .collect::<Result<_>>()?;
            Ok(LogicalColumn::Datetime { values: v })
        }
        LogicalType::Time { unit } | LogicalType::Duration { unit } => {
            let is_time = matches!(lt, LogicalType::Time { .. });
            let day = ticks_per_day(*unit);
            let values = values
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    parse_whole_number(s)
                        .or_else(|| parse_time(s.trim(), *unit))
                        .filter(|value| !is_time || (0..day).contains(value))
                        .ok_or_else(|| {
                            ProtiumError::Format(format!("row {i}: cannot parse {s:?} as {lt:?}"))
                        })
                })
                .collect::<Result<_>>()?;
            Ok(if is_time {
                LogicalColumn::Time { values }
            } else {
                LogicalColumn::Duration { values }
            })
        }
        LogicalType::Decimal256 { precision, scale } => {
            let values = values
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    parse_decimal256_str(s, *precision, *scale).ok_or_else(|| {
                        ProtiumError::Format(format!("row {i}: cannot parse {s:?} as {lt:?}"))
                    })
                })
                .collect::<Result<_>>()?;
            Ok(LogicalColumn::Decimal256 { values })
        }
        LogicalType::Uuid => {
            let values = values
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    crate::parse_uuid(s.trim()).ok_or_else(|| {
                        ProtiumError::Format(format!("row {i}: cannot parse {s:?} as a UUID"))
                    })
                })
                .collect::<Result<_>>()?;
            Ok(LogicalColumn::Uuid(values))
        }
    }
}

fn parse_bools(values: &StringColumn) -> Result<LogicalColumn> {
    let bools: Vec<bool> = values
        .iter()
        .enumerate()
        .map(|(i, s)| match s {
            "true" | "True" | "TRUE" | "1" => Ok(true),
            "false" | "False" | "FALSE" | "0" => Ok(false),
            _ => Err(ProtiumError::Format(format!(
                "row {i}: expected true or false, got {s:?}"
            ))),
        })
        .collect::<Result<_>>()?;
    Ok(LogicalColumn::Bool(bools))
}

/// Split nullable: return `(present_bitmap, non_null_values)`.
///
/// `present[i] = true` means row `i` is not null; the non-null values are
/// collected in order into `non_null_values` (same contract as `LogicalColumn`
/// nullable variants).
fn split_nullable(values: &StringColumn, nulls: &[String]) -> Result<(Vec<bool>, StringColumn)> {
    let mut present = Vec::with_capacity(values.len());
    let mut non_null = StringColumn::with_capacity(values.len(), values.data().len());
    for value in values {
        let is_null = nulls.iter().any(|null| null == value);
        present.push(!is_null);
        if !is_null {
            non_null.push(value)?;
        }
    }
    Ok((present, non_null))
}
