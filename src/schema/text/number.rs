//! Number syntax and precision checks shared by inference and conversion.

use crate::{ColumnData, DataType, ProtiumError, Result, StringColumn, f16};

/// Whether `value` is only digits, after an optional sign.
pub(in crate::schema) fn is_integer(value: &str) -> bool {
    let digits = value.strip_prefix(['-', '+']).unwrap_or(value);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Whether an integer is written the way that numbers are printed.
pub(in crate::schema) fn is_canonical(integer: &str) -> bool {
    let digits = integer.strip_prefix('-').unwrap_or(integer);
    integer == "0" || !digits.starts_with(['0', '+'])
}

/// Whether `float` is the number in `text`, apart from its last digits. It is not if the
/// number is so large that the float is infinite, or so small that the float is 0.
#[inline]
pub(in crate::schema) fn is_in_range(text: &str, float: f64) -> bool {
    let has = |digits: std::ops::RangeInclusive<u8>| {
        let mut number = text.bytes().take_while(|c| !matches!(c, b'e' | b'E'));
        number.any(|c| digits.contains(&c))
    };
    match float {
        f64::INFINITY | f64::NEG_INFINITY => !has(b'0'..=b'9'),
        0.0 => !has(b'1'..=b'9'),
        _ => true,
    }
}

/// Whether a float is the number that `text` says. Text with fewer digits than the type
/// has is, such as `0.1`; integers must be exact, and other numbers in the range of the
/// type. `printed` gives the digits of types with fewer than an `f64`.
fn is_exact(text: &str, value: f64, printed: Option<&dyn Fn() -> String>) -> bool {
    if is_integer(text) {
        // A float can print the original digits even when its value is a different
        // integer. The upper bound must be strict because the cast saturates at 2^127.
        let same = match text.parse::<i128>() {
            Ok(n) => value < i128::MAX as f64 && value >= i128::MIN as f64 && value as i128 == n,
            Err(_) => value.is_finite() && format!("{value:.0}") == text,
        };
        return is_canonical(text) && same;
    }
    if !is_in_range(text, value) {
        return false;
    }
    let Some(printed) = printed else {
        return true;
    };
    let exact = text.parse::<f64>();
    exact == Ok(value) || value.is_nan() || printed().parse() == exact
}

/// Keep the shortest representation unless the integer parser would reject it.
/// For example, 2^63 as an f64 prints as 9223372036854776000. The decimal point
/// tells the reader to interpret those digits as a floating-point literal.
#[cfg(feature = "schema-csv")]
pub(in crate::schema) fn csv_float<T: Copy + Into<f64> + std::fmt::Display>(value: &T) -> String {
    let mut text = value.to_string();
    let number = (*value).into();
    // Below 2^24, even f32 can represent every integer. The f16 range is smaller.
    if text == "-0"
        || (number.abs() >= f64::from(1u32 << f32::MANTISSA_DIGITS)
            && is_integer(&text)
            && !is_exact(&text, number, None))
    {
        text.push_str(".0");
    }
    text
}

/// Parse a slice of string values into a [`ColumnData`] of the requested type. Values
/// that the type would change are an error.
pub(super) fn parse_primitive_vec(values: &StringColumn, dt: DataType) -> Result<ColumnData> {
    macro_rules! parse {
        ($rust_ty:ty, $ctor:ident, $exact:expr) => {{
            let v: Vec<$rust_ty> = values
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let value = s.parse::<$rust_ty>().map_err(|_| {
                        ProtiumError::Format(format!(
                            "row {i}: cannot parse {:?} as {}",
                            s,
                            stringify!($rust_ty)
                        ))
                    })?;
                    if !$exact(s, value) {
                        return Err(ProtiumError::Format(format!(
                            "row {i}: {} would change {s:?}",
                            stringify!($rust_ty)
                        )));
                    }
                    Ok(value)
                })
                .collect::<Result<_>>()?;
            Ok(ColumnData::$ctor(v))
        }};
    }

    match dt {
        DataType::I8 => parse!(i8, I8, |s: &str, _| is_canonical(s)),
        DataType::I16 => parse!(i16, I16, |s: &str, _| is_canonical(s)),
        DataType::I32 => parse!(i32, I32, |s: &str, _| is_canonical(s)),
        DataType::I64 => parse!(i64, I64, |s: &str, _| is_canonical(s)),
        DataType::U8 => parse!(u8, U8, |s: &str, _| is_canonical(s)),
        DataType::U16 => parse!(u16, U16, |s: &str, _| is_canonical(s)),
        DataType::U32 => parse!(u32, U32, |s: &str, _| is_canonical(s)),
        DataType::U64 => parse!(u64, U64, |s: &str, _| is_canonical(s)),
        DataType::F16 => {
            parse!(f16, F16, |s: &str, v: f16| {
                is_exact(s, v.into(), Some(&|| v.to_string()))
            })
        }
        DataType::F32 => {
            parse!(f32, F32, |s: &str, v: f32| {
                is_exact(s, v.into(), Some(&|| v.to_string()))
            })
        }
        DataType::F64 => parse!(f64, F64, |s: &str, v: f64| is_exact(s, v, None)),
        DataType::Bytes => Err(ProtiumError::Format(
            "DataType::Bytes is an internal type and cannot be loaded".into(),
        )),
    }
}
