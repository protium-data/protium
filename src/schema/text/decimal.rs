//! Parse the decimal digits at the requested scale before narrowing the storage type.

use crate::I256;

use super::number::{is_canonical, is_integer};

/// Parse a decimal number (`"12.345"`, `"-0.01"`, `"42"`, `"1e-7"`) as the
/// integer that a decimal with `scale` fractional digits stores for it.
///
/// `None` if the text is not a number, has more digits than `precision`, or has more
/// fractional digits than `scale` that are not zero. Integers must be written the way
/// numbers are printed, like those in integer columns, but `-0` is 0.
pub(super) fn parse_decimal128_str(s: &str, precision: u8, scale: u8) -> Option<i128> {
    parse_decimal256_str(s, precision, scale).and_then(|v| i128::try_from(v).ok())
}

/// Like [`parse_decimal128_str`], for 256 bits.
pub(super) fn parse_decimal256_str(s: &str, precision: u8, scale: u8) -> Option<I256> {
    let s = s.trim();
    let unsigned = s.strip_prefix('-').unwrap_or(s);
    if is_integer(unsigned) && !is_canonical(unsigned) {
        return None;
    }
    let (mantissa, exponent) = match s.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (s, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut digits = format!("{int}{frac}");
    if digits.parse::<I256>().ok()? == I256::default() {
        return Some(I256::default());
    }
    let shift = i32::from(scale)
        .checked_add(exponent)?
        .checked_sub(i32::try_from(frac.len()).ok()?)?;
    // No 256-bit integer has more than 77 digits.
    let zeros = usize::try_from(shift.unsigned_abs())
        .ok()
        .filter(|&n| n <= 100)?;
    if shift >= 0 {
        digits.push_str(&"0".repeat(zeros));
    } else {
        let end = digits.len().checked_sub(zeros)?;
        if digits.split_off(end).bytes().any(|b| b != b'0') {
            return None;
        }
    }
    if digits.trim_start_matches(['-', '+', '0']).len() > usize::from(precision) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decimals_are_read_at_their_scale() {
        for (text, scale, want) in [
            ("12.34", 2, Some(1234)),
            ("12.3", 2, Some(1230)),
            ("12", 2, Some(1200)),
            ("-0.05", 2, Some(-5)),
            ("-.5", 1, Some(-5)),
            ("1e-7", 8, Some(10)),
            ("1.5E3", 0, Some(1500)),
            ("1.230", 2, Some(123)),
            ("1.234", 2, None),
            ("1.-2", 2, None),
            ("", 2, None),
            ("abc", 2, None),
            ("1e99", 2, None),
        ] {
            assert_eq!(parse_decimal128_str(text, 38, scale), want, "{text:?}");
        }
    }

    #[test]
    fn decimals_have_at_most_their_precision() {
        for (text, precision, scale, want) in [
            ("999.99", 5, 2, Some(99_999)),
            ("-999.99", 5, 2, Some(-99_999)),
            ("000999.99000", 5, 2, Some(99_999)),
            ("0.01", 1, 2, Some(1)),
            ("99999e-2", 5, 2, Some(99_999)),
            ("0", 1, 2, Some(0)),
            ("1000", 5, 2, None),
            ("-1000.00", 5, 2, None),
            ("1e3", 5, 2, None),
            ("100000e-2", 5, 2, None),
        ] {
            let text = (text, precision, scale);
            assert_eq!(
                parse_decimal128_str(text.0, precision, scale),
                want,
                "{text:?}"
            );
        }
        let nines = "9".repeat(76);
        assert!(parse_decimal256_str(&nines, 76, 0).is_some());
        assert_eq!(parse_decimal256_str(&nines, 75, 0), None);
        assert_eq!(parse_decimal256_str(&nines, 76, 1), None);
    }

    /// As in columns of integers, where `007` is not 7.
    #[test]
    fn decimals_are_written_like_numbers() {
        for (text, want) in [
            ("0", Some(0)),
            // The same number, as floats are printed.
            ("-0", Some(0)),
            ("-0.00", Some(0)),
            ("-7", Some(-700)),
            ("7.5", Some(750)),
            (".5", Some(50)),
            ("5.", Some(500)),
            ("007", None),
            ("-07", None),
            ("00", None),
            ("-00", None),
            ("+7", None),
            (" 7", Some(700)),
            ("7.5 ", Some(750)),
            ("7 .5", None),
            ("1e 2", None),
        ] {
            assert_eq!(parse_decimal128_str(text, 5, 2), want, "{text:?}");
        }
    }
}
