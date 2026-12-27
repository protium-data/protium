//! Parse dates and times in the unit of the destination column.

use crate::{DateUnit, LogicalColumn, TimeUnit};

use super::number::is_canonical;

/// A whole number that is written the way numbers are printed, where `-0` is 0. `0830` is
/// not one, for example: it is a time of day, and not 830 seconds.
pub(super) fn parse_whole_number(s: &str) -> Option<i64> {
    let unsigned = s.strip_prefix('-').unwrap_or(s);
    s.parse().ok().filter(|_| is_canonical(unsigned))
}

/// A number of at most `len` digits, without a sign.
fn parse_digits(s: &str, len: usize) -> Option<i64> {
    let digits = s.len() <= len && s.bytes().all(|b| b.is_ascii_digit());
    s.parse().ok().filter(|_| digits)
}

/// Parse a time of day or a duration (`HH:MM:SS`, optionally with a fraction and,
/// for durations, a minus sign and more hours) as a count of `unit`s.
///
/// `None` if the text has another form, does not fit, or has fractional digits
/// that `unit` cannot hold. A leap second, `23:59:60`, does not fit either.
pub(super) fn parse_time(s: &str, unit: TimeUnit) -> Option<i64> {
    let (sign, s) = match s.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, s),
    };
    let (clock, fraction) = s.split_once('.').unwrap_or((s, ""));
    let mut parts = clock.split(':');
    let hours = parse_digits(parts.next()?, usize::MAX)?;
    let mut below_60 = || parse_digits(parts.next()?, 2).filter(|&n| n < 60);
    let (minutes, seconds) = (below_60()?, below_60()?);
    if parts.next().is_some() {
        return None;
    }
    let digits = usize::from(unit.digits());
    let fraction = fraction.trim_end_matches('0');
    let fraction = parse_digits(&format!("0{fraction:0<digits$}"), 1 + digits)?;
    let seconds = i128::from(hours) * 3600 + i128::from(minutes * 60 + seconds);
    let ticks = seconds * i128::from(unit.ticks_per_second()) + i128::from(fraction);
    i64::try_from(sign * ticks).ok()
}

pub(super) fn ticks_per_day(unit: TimeUnit) -> i64 {
    86_400 * unit.ticks_per_second()
}

const MILLIS_PER_DAY: i64 = 86_400_000;

/// Days since 1970-01-01 as a column of dates.
pub(super) fn dates(days: Vec<i64>, unit: DateUnit) -> LogicalColumn {
    let days = days.into_iter();
    match unit {
        DateUnit::Days => LogicalColumn::Date32 {
            values: days.map(|day| day as i32).collect(),
        },
        DateUnit::Millis => LogicalColumn::Date64 {
            values: days.map(|day| day * MILLIS_PER_DAY).collect(),
        },
    }
}

/// Parse a UTC datetime (ISO 8601 `YYYY-MM-DDTHH:MM:SS`, optionally with a
/// fraction and `Z`) as a count of `unit`s since the Unix epoch.
///
/// `None` if the text has another form, does not fit, or has fractional digits
/// that `unit` cannot hold.
pub(super) fn parse_datetime(s: &str, unit: TimeUnit) -> Option<i64> {
    let (date, time) = s.split_once('T')?;
    let day = ticks_per_day(unit);
    let time = parse_time(time.strip_suffix('Z').unwrap_or(time), unit)?;
    if !(0..day).contains(&time) {
        return None;
    }
    // In i128, because the start of the earliest day in nanoseconds does not fit.
    let ticks = i128::from(date_string_to_days(date)?) * i128::from(day) + i128::from(time);
    i64::try_from(ticks).ok()
}

/// Convert an ISO 8601 `YYYY-MM-DD` date string to days since Unix epoch.
/// Uses the proleptic Gregorian calendar (inverse of `days_to_date_string`).
///
/// `None` for days that do not exist, and for years with fewer than four characters:
/// `24-05-01` is not in the year 24.
pub(super) fn date_string_to_days(s: &str) -> Option<i64> {
    // From the right, because a year before 0 starts with a minus sign.
    let mut parts = s.rsplitn(3, '-');
    let day = parse_digits(parts.next()?, 2)?;
    let month = parse_digits(parts.next()?, 2)?;
    let year: i64 = parts.next().filter(|y| y.len() >= 4)?.parse().ok()?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=days).contains(&day) || !(-1_000_000..=1_000_000).contains(&year) {
        return None;
    }
    // Days since 0000-03-01, with the leap day at the end of each year.
    let y = if month <= 2 { year - 1 } else { year };
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let leap_days = y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400);
    Some(365 * y + leap_days + day_of_year - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates_must_exist() {
        for (text, want) in [
            ("1970-01-01", Some(0)),
            ("1969-12-31", Some(-1)),
            ("2024-02-29", Some(19_782)),
            ("2000-02-29", Some(11_016)),
            ("2024-12-31", Some(20_088)),
            ("2024-5-1", Some(19_844)),
            ("0000-01-01", Some(-719_528)),
            // As the exports write them.
            ("-001-12-31", Some(-719_529)),
            ("10000-01-01", Some(2_932_897)),
            ("2023-02-29", None),
            ("1900-02-29", None),
            ("2024-02-30", None),
            ("2024-04-31", None),
            ("2024-01-32", None),
            ("2024-01-00", None),
            ("2024-13-01", None),
            ("2024-00-01", None),
            // The year is missing, or its century.
            ("05-01", None),
            ("24-05-01", None),
            ("5-1-24", None),
            ("2024-+5-01", None),
            ("2024-005-01", None),
            ("2024--5-01", None),
            ("20240501", None),
            ("", None),
        ] {
            assert_eq!(date_string_to_days(text), want, "{text:?}");
        }
    }

    #[test]
    fn times_and_durations_are_read_in_their_unit() {
        for (text, unit, want) in [
            ("23:59:59", TimeUnit::Seconds, Some(86_399)),
            ("1:2:3", TimeUnit::Seconds, Some(3_723)),
            ("1:02:03.5", TimeUnit::Millis, Some(3_723_500)),
            ("-100:00:00", TimeUnit::Seconds, Some(-360_000)),
            ("-2562047788015:12:55.808", TimeUnit::Millis, Some(i64::MIN)),
            ("00:00:00.5", TimeUnit::Seconds, None),
            // No number is a leap second.
            ("23:59:60", TimeUnit::Seconds, None),
            ("23:60:00", TimeUnit::Seconds, None),
            ("12:30:005", TimeUnit::Seconds, None),
            ("12:30:05.5e1", TimeUnit::Seconds, None),
            ("12:30:+5", TimeUnit::Seconds, None),
            ("12:30", TimeUnit::Seconds, None),
            ("1:12:30:05", TimeUnit::Seconds, None),
        ] {
            assert_eq!(parse_time(text, unit), want, "{text:?}");
        }
    }

    #[test]
    fn datetimes_are_read_in_their_unit() {
        let day = 1_714_521_600;
        for (text, unit, want) in [
            ("2024-05-01T00:00:00Z", TimeUnit::Seconds, Some(day)),
            (
                "2024-05-01T00:00:00",
                TimeUnit::Micros,
                Some(day * 1_000_000),
            ),
            (
                "2024-05-01T00:00:00.5Z",
                TimeUnit::Millis,
                Some(day * 1_000 + 500),
            ),
            ("1969-12-31T23:59:59.999999Z", TimeUnit::Micros, Some(-1)),
            (
                "1677-09-21T00:12:43.145224192Z",
                TimeUnit::Nanos,
                Some(i64::MIN),
            ),
            ("2024-05-01T00:00:00.0001Z", TimeUnit::Millis, None),
            ("2024-05-01T00:00:00+02:00", TimeUnit::Millis, None),
            ("2024-05-01T25:00:00Z", TimeUnit::Millis, None),
            ("9999-01-01T00:00:00Z", TimeUnit::Nanos, None),
            ("2024-05-01T1:2:3Z", TimeUnit::Seconds, Some(day + 3_723)),
            ("2024-13-01T00:00:00Z", TimeUnit::Millis, None),
            ("2024-02-30T00:00:00Z", TimeUnit::Millis, None),
            ("2024-05-01T24:00:00Z", TimeUnit::Millis, None),
            ("2024-05-01T-1:00:00Z", TimeUnit::Millis, None),
            ("2024-05-01T 1:00:00Z", TimeUnit::Millis, None),
            ("2016-12-31T23:59:60Z", TimeUnit::Millis, None),
            ("2024-05-01T00:00:00.5e1Z", TimeUnit::Millis, None),
            ("日期日期日期日期T00:00:00Z", TimeUnit::Millis, None),
        ] {
            assert_eq!(parse_datetime(text, unit), want, "{text:?}");
        }
    }
}
