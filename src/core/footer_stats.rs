//! Per-stripe column statistics and containment filters stored in the `.protium` footer.

use std::borrow::Cow;
use std::cmp::Ordering;

use super::int256::I256;
use super::rows::take_rows;
use super::schema::{DateUnit, LogicalColumn, TimeUnit};

mod bounds;
mod filters;

pub(super) use bounds::compute_stats_for_logical_column;
use filters::bloom_keys;
pub(super) use filters::compute_filters_for_logical_column;
pub(crate) use filters::equality_leaf;
pub use filters::{bloom_might_contain, filter_might_contain_mmv, min_max_value_to_hash_bytes};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum byte length for min/max string/binary statistics stored in the
/// footer. Values longer than this are silently truncated.
pub(super) const STATS_TRUNCATE_BYTES: usize = 256;

/// Most distinct values a [`ContainmentFilter::DistinctSet`] holds.
pub(super) const MAX_DISTINCT_SET_SIZE: usize = 256;

/// How many values of a leaf there must be for each one in its
/// [`ContainmentFilter::DistinctSet`]. With few rows, larger sets would take nearly as much
/// space as the data, and skipping so little data saves hardly any time.
pub(super) const VALUES_PER_DISTINCT: usize = 16;

/// Most string or binary bytes a [`ContainmentFilter::DistinctSet`] holds. The
/// sets live in the footer, which every reader loads, so long values must not
/// inflate it.
pub(super) const MAX_DISTINCT_SET_BYTES: usize = 8 * 1024;

/// Largest Bloom filter per stripe and physical column. Up to about 875 000
/// distinct values fit at a 1 % false-positive rate; beyond that the rate rises.
pub(super) const MAX_BLOOM_BYTES: usize = 1024 * 1024;

// ---------------------------------------------------------------------------
// MinMaxValue
// ---------------------------------------------------------------------------

/// A typed min or max value stored per physical column in the footer.
///
/// The footer stores only the values. Their types follow from the schema.
#[derive(Debug, Clone, PartialEq)]
pub enum MinMaxValue {
    /// Signed 8-bit integer.
    I8(i8),
    /// Signed 16-bit integer.
    I16(i16),
    /// Signed 32-bit integer.
    I32(i32),
    /// Signed 64-bit integer.
    I64(i64),
    /// Unsigned 8-bit integer.
    U8(u8),
    /// Unsigned 16-bit integer.
    U16(u16),
    /// Unsigned 32-bit integer.
    U32(u32),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// Boolean. `false` is less than `true`.
    Bool(bool),
    /// 16-bit float, widened (NaN excluded — if all values were NaN the field is absent).
    F16(f32),
    /// 32-bit float (NaN excluded — if all values were NaN the field is absent).
    F32(f32),
    /// 64-bit float (NaN excluded — if all values were NaN the field is absent).
    F64(f64),
    /// UTF-8 string. Truncated to 256 bytes if longer (respects UTF-8 boundaries).
    Utf8(String),
    /// Binary blob. Truncated to 256 bytes if longer.
    Binary(Vec<u8>),
    /// Decimal128 value stored as (high, low) i64 halves with precision/scale
    /// metadata for unambiguous reconstruction.
    ///
    /// The i128 value = `(high as i128) << 64 | (low as u64 as i128)`.
    Decimal128 {
        /// High 64 bits of the i128 value.
        high: i64,
        /// Low 64 bits of the i128 value (interpret as unsigned to reconstruct).
        low: i64,
        /// Decimal precision (number of significant digits).
        precision: u8,
        /// Decimal scale (digits after the decimal point).
        scale: u8,
    },
    /// Calendar date value.
    ///
    /// - `Days` unit: `value` is an `i32` cast to `i64` (days since 1970-01-01).
    /// - `Millis` unit: `value` is an `i64` (milliseconds since 1970-01-01).
    Date {
        /// Encoded date value (unit-dependent).
        value: i64,
        /// Calendar unit — `Days` or `Millis`.
        unit: DateUnit,
    },
    /// Timestamp value.
    ///
    /// `value` is an `i64` whose interpretation depends on `unit`.
    Datetime {
        /// Encoded timestamp value (unit-dependent).
        value: i64,
        /// Time unit — `Seconds`, `Millis`, `Micros`, or `Nanos`.
        unit: TimeUnit,
        /// Optional IANA time-zone identifier (e.g. `"UTC"`, `"America/New_York"`).
        timezone: Option<String>,
    },
    /// Time of day.
    Time {
        /// Units since midnight.
        value: i64,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Length of time.
    Duration {
        /// Number of units.
        value: i64,
        /// Time unit.
        unit: TimeUnit,
    },
    /// Decimal with more digits than `Decimal128`.
    Decimal256 {
        /// The unscaled value.
        value: I256,
        /// Decimal precision (number of significant digits).
        precision: u8,
        /// Decimal scale (digits after the decimal point).
        scale: u8,
    },
    /// UUID; see [`LogicalColumn::Uuid`].
    Uuid(u128),
}

impl MinMaxValue {
    fn is_nonfinite(&self) -> bool {
        match self {
            Self::F16(x) | Self::F32(x) => !x.is_finite(),
            Self::F64(x) => !x.is_finite(),
            _ => false,
        }
    }

    /// Whether this may be a shortened prefix of the original value.
    ///
    /// Truncation backs up to a UTF-8 boundary, so a cut string is at most
    /// three bytes shorter than the limit.
    fn may_be_truncated(&self) -> bool {
        match self {
            Self::Utf8(s) => s.len() + 3 >= STATS_TRUNCATE_BYTES,
            Self::Binary(bytes) => bytes.len() >= STATS_TRUNCATE_BYTES,
            _ => false,
        }
    }

    /// Compare two values of the same type. Floats are ordered as by [`f64::total_cmp`].
    pub fn total_cmp(&self, other: &Self) -> Ordering {
        mmv_cmp(self, other)
    }
}

// ---------------------------------------------------------------------------
// PhysicalColumnStats
// ---------------------------------------------------------------------------

/// Per-physical-column statistics returned by [`crate::ProtiumReader::stripe_column_stats`].
///
/// These are read directly from the footer metadata — no column data I/O is
/// performed. All fields are `None` for files written before stats were added,
/// or for columns where stats were disabled at write time.
///
/// `min` and `max` describe the data for display. They are not always bounds:
/// NaN and infinities are left out of them, and long strings are truncated. Use
/// [`lower_bound`](Self::lower_bound) and [`upper_bound`](Self::upper_bound) to
/// decide whether a stripe can be skipped.
#[derive(Debug, Clone, Default)]
pub struct PhysicalColumnStats {
    /// Minimum finite value across non-null rows. `None` if there is none.
    pub min: Option<MinMaxValue>,
    /// Maximum finite value across non-null rows. `None` if there is none.
    pub max: Option<MinMaxValue>,
    /// Number of null rows for this physical column. For non-nullable types
    /// this is always `Some(0)`. `None` if stats were not computed.
    pub null_count: Option<u64>,
    /// For float columns, whether any row is NaN or infinite. `None` for other
    /// types, or if stats were disabled.
    pub has_non_finite: Option<bool>,
}

impl PhysicalColumnStats {
    /// A value no non-null row sorts before, or `None` if none is known.
    pub fn lower_bound(&self) -> Option<&MinMaxValue> {
        self.min.as_ref().filter(|v| self.covers_all_rows(v))
    }

    /// A value no non-null row sorts after, or `None` if none is known.
    pub fn upper_bound(&self) -> Option<&MinMaxValue> {
        // A truncated string is a prefix, so it sorts before the original.
        self.max
            .as_ref()
            .filter(|v| self.covers_all_rows(v) && !v.may_be_truncated())
    }

    /// The smallest value present, or `None` if it is not known exactly.
    pub fn exact_min(&self) -> Option<&MinMaxValue> {
        self.lower_bound().filter(|v| !v.may_be_truncated())
    }

    /// The largest value present, or `None` if it is not known exactly.
    pub fn exact_max(&self) -> Option<&MinMaxValue> {
        self.upper_bound()
    }

    fn covers_all_rows(&self, v: &MinMaxValue) -> bool {
        match v {
            MinMaxValue::F16(_) | MinMaxValue::F32(_) | MinMaxValue::F64(_) => {
                self.has_non_finite == Some(false)
            }
            _ => true,
        }
    }
}

// ---------------------------------------------------------------------------
// ContainmentFilter
// ---------------------------------------------------------------------------

/// Per-physical-column containment filter for equality pushdown.
///
/// Answers "might this stripe contain value x", so `WHERE col = x` and
/// `WHERE col IN (...)` can skip stripes.
///
/// The writer records a `DistinctSet` for every column that has few distinct
/// values in a stripe: at most 256, and at most one for every 16 rows. It is
/// stored in the footer. A `Bloom` filter for columns with more values is written
/// only on request ([`crate::ProtiumWriter::with_bloom_filters`]) and is stored
/// outside the footer, so readers that do not use it do not load it.
///
/// # False negatives
///
/// Use [`filter_might_contain_mmv`] for lookups. Neither filter stores NaN or infinity.
/// For other values, `DistinctSet` is exact. `Bloom` may have false positives (about 1 % unless
/// the stripe exceeds the size limit) but **never** false negatives — if a value
/// is present it will always be reported as `might_contain = true`.
#[derive(Debug, Clone, PartialEq)]
pub enum ContainmentFilter {
    /// Exact set of distinct values.
    /// Lookup is `O(N)` where N ≤ 256.
    DistinctSet(Vec<MinMaxValue>),
    /// Probabilistic membership filter.
    ///
    /// Uses two independent 64-bit hashes (Murmur2/64-style) derived with the
    /// `(h1 + i * h2)` trick to generate `k` bit positions.  Achieves ≈1 %
    /// FPP for the default sizing (`k ≈ 7`, `m ≈ 9.585 × n` bits).
    Bloom {
        /// Raw bit array — `bits.len() == m / 8`.
        bits: Vec<u8>,
        /// Number of bits in the filter (always a multiple of 64).
        m: u32,
        /// Number of hash functions (typically 7 for 1 % FPP).
        k: u8,
    },
}

/// Equality filters for a column in file order. See [`crate::ProtiumReader::column_filters`].
#[derive(Debug)]
pub struct ColumnFilters(pub(super) Vec<Option<ContainmentFilter>>);

impl ColumnFilters {
    /// One answer per stripe. Only `false` rules out a match. Missing filters, NaN and
    /// infinities give `true`. Values must have the column's type, as for
    /// [`filter_might_contain_mmv`].
    pub fn might_contain_any<'a>(
        &'a self,
        values: &'a [MinMaxValue],
    ) -> impl Iterator<Item = bool> + 'a {
        // Encode the keys once for all stripes, and only if a Bloom filter needs them.
        let keys = std::cell::LazyCell::new(move || {
            values.iter().flat_map(bloom_keys).collect::<Vec<_>>()
        });
        let unknown = values.iter().any(MinMaxValue::is_nonfinite);
        self.0.iter().map(move |filter| {
            unknown
                || match filter {
                    None => true,
                    Some(ContainmentFilter::Bloom { bits, m, k }) => keys
                        .iter()
                        .any(|key| bloom_might_contain(bits, *m, *k, key)),
                    Some(set) => values.iter().any(|v| filter_might_contain_mmv(set, v)),
                }
        })
    }
}

/// The entries of a dictionary that rows use. `None` if some are not used and the entries are
/// nested.
fn used_entries<'a>(
    dictionary: &'a LogicalColumn,
    indices: &[u32],
) -> Option<Cow<'a, LogicalColumn>> {
    let mut used = vec![false; dictionary.row_count()];
    let mut unused = used.len();
    for &index in indices {
        // Most dictionaries are used soon, and the rest of the rows makes no difference.
        if unused == 0 {
            break;
        }
        let entry = used.get_mut(index as usize)?;
        unused -= usize::from(!*entry);
        *entry = true;
    }
    if unused == 0 {
        return Some(Cow::Borrowed(dictionary));
    }
    let numbered = (0..).zip(used).filter(|&(_, used)| used);
    let numbers: Vec<u32> = numbered.map(|(number, _)| number).collect();
    take_rows(dictionary, &numbers).ok().map(Cow::Owned)
}

/// Map a `MinMaxValue` variant to a stable integer discriminant for ordering.
fn mmv_discriminant(v: &MinMaxValue) -> u8 {
    match v {
        MinMaxValue::I8(_) => 0,
        MinMaxValue::I16(_) => 1,
        MinMaxValue::I32(_) => 2,
        MinMaxValue::I64(_) => 3,
        MinMaxValue::U8(_) => 4,
        MinMaxValue::U16(_) => 5,
        MinMaxValue::U32(_) => 6,
        MinMaxValue::U64(_) => 7,
        MinMaxValue::F32(_) => 8,
        MinMaxValue::F64(_) => 9,
        MinMaxValue::Utf8(_) => 10,
        MinMaxValue::Binary(_) => 11,
        MinMaxValue::Decimal128 { .. } => 12,
        MinMaxValue::Date { .. } => 13,
        MinMaxValue::Datetime { .. } => 14,
        MinMaxValue::Bool(_) => 15,
        MinMaxValue::F16(_) => 16,
        MinMaxValue::Time { .. } => 17,
        MinMaxValue::Duration { .. } => 18,
        MinMaxValue::Decimal256 { .. } => 19,
        MinMaxValue::Uuid(_) => 20,
    }
}

/// Total ordering for `MinMaxValue` used to produce a canonical sort order
/// within a `DistinctSet`.  Same-variant values are compared by value;
/// cross-variant ordering falls back to discriminant comparison.
///
/// # Semantic variant handling
///
/// - `Decimal128`: reconstructs the i128 and compares.  Requires same
///   `(precision, scale)` — if they differ the writer invariant is violated;
///   falls back to discriminant ordering.
/// - `Date`: requires same `unit`; compares `value` directly (both represent
///   the same epoch scale).  Unit mismatch → discriminant fallback.
/// - `Datetime`: requires same `unit` and `timezone`; compares `value`.
///   Unit or timezone mismatch → discriminant fallback.
pub(super) fn mmv_cmp(a: &MinMaxValue, b: &MinMaxValue) -> Ordering {
    use MinMaxValue::*;
    match (a, b) {
        (I8(x), I8(y)) => x.cmp(y),
        (I16(x), I16(y)) => x.cmp(y),
        (I32(x), I32(y)) => x.cmp(y),
        (I64(x), I64(y)) => x.cmp(y),
        (U8(x), U8(y)) => x.cmp(y),
        (U16(x), U16(y)) => x.cmp(y),
        (U32(x), U32(y)) => x.cmp(y),
        (U64(x), U64(y)) => x.cmp(y),
        (Bool(x), Bool(y)) => x.cmp(y),
        (F16(x), F16(y)) | (F32(x), F32(y)) => x.total_cmp(y),
        (F64(x), F64(y)) => x.total_cmp(y),
        (Utf8(x), Utf8(y)) => x.cmp(y),
        (Binary(x), Binary(y)) => x.cmp(y),
        // Decimal128: same precision/scale → compare reconstructed i128.
        (
            Decimal128 {
                high: ah,
                low: al,
                precision: ap,
                scale: as_,
            },
            Decimal128 {
                high: bh,
                low: bl,
                precision: bp,
                scale: bs,
            },
        ) if ap == bp && as_ == bs => {
            let av: i128 = ((*ah as i128) << 64) | (*al as u64 as i128);
            let bv: i128 = ((*bh as i128) << 64) | (*bl as u64 as i128);
            av.cmp(&bv)
        }
        // Date: same unit → compare values directly (same epoch + same scale).
        (
            Date {
                value: av,
                unit: au,
            },
            Date {
                value: bv,
                unit: bu,
            },
        ) if au == bu => av.cmp(bv),
        // Datetime: same unit AND timezone → compare values.
        (
            Datetime {
                value: av,
                unit: au,
                timezone: atz,
            },
            Datetime {
                value: bv,
                unit: bu,
                timezone: btz,
            },
        ) if au == bu && atz == btz => av.cmp(bv),
        (Time { value: x, unit: ux }, Time { value: y, unit: uy })
        | (Duration { value: x, unit: ux }, Duration { value: y, unit: uy })
            if ux == uy =>
        {
            x.cmp(y)
        }
        (
            Decimal256 {
                value: x,
                precision: px,
                scale: sx,
            },
            Decimal256 {
                value: y,
                precision: py,
                scale: sy,
            },
        ) if (px, sx) == (py, sy) => x.cmp(y),
        (Uuid(x), Uuid(y)) => x.cmp(y),
        // Mixed variants or mismatched semantic metadata: stable ordering by discriminant.
        _ => mmv_discriminant(a).cmp(&mmv_discriminant(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::coder::{ColumnData, DataType};
    use crate::core::schema::LogicalType;

    #[test]
    fn a_set_needs_sixteen_values_for_each_entry() {
        let number = LogicalType::Primitive {
            data_type: DataType::I64,
        };
        let numbers = |count: usize, different: usize| {
            let values = (0..count).map(|i| (i % different) as i64).collect();
            ColumnData::I64(values)
        };
        // The size of the set of a leaf, or 0 without one.
        let size = |data: LogicalColumn, lt: &LogicalType, leaf: usize| {
            match &compute_filters_for_logical_column(&data, lt, false)[leaf] {
                Some(ContainmentFilter::DistinctSet(values)) => values.len(),
                Some(ContainmentFilter::Bloom { .. }) => panic!("nobody asked for a Bloom filter"),
                None => 0,
            }
        };
        for (rows, different, stored) in [
            (15, 1, 0),
            (16, 1, 1),
            (100, 6, 6),
            (100, 7, 0),
            (4095, 256, 0),
            (4096, 256, 256),
            (100_000, 257, 0),
        ] {
            let column = LogicalColumn::Primitive(numbers(rows, different));
            assert_eq!(size(column, &number, 0), stored, "{different} in {rows}");
        }

        // A dictionary has every value once, but its rows count.
        let lt = LogicalType::Dictionary {
            inner: Box::new(number.clone()),
        };
        for (rows, stored) in [(63, 0), (64, 4)] {
            let column = LogicalColumn::dict_encode_primitive(numbers(rows, 4)).unwrap();
            assert_eq!(size(column, &lt, 0), stored, "{rows} rows");
        }

        // Of a column with nulls, only the values that are there count.
        let lt = LogicalType::Nullable {
            inner: Box::new(number.clone()),
        };
        for (values, stored) in [(63, 0), (64, 4)] {
            let column = LogicalColumn::Nullable {
                present: (0..1000).map(|row| row < values).collect(),
                value: Box::new(LogicalColumn::Primitive(numbers(values, 4))),
            };
            assert_eq!(size(column, &lt, 1), stored, "{values} values");
        }
    }

    /// Verify `mmv_cmp` for `Decimal128`: same precision/scale → compare by value.
    #[test]
    fn mmv_cmp_decimal128_same_scale() {
        let small = MinMaxValue::Decimal128 {
            high: 0,
            low: 100,
            precision: 10,
            scale: 2,
        };
        let large = MinMaxValue::Decimal128 {
            high: 0,
            low: 200,
            precision: 10,
            scale: 2,
        };
        let neg = MinMaxValue::Decimal128 {
            high: -1,
            low: i64::MAX,
            precision: 10,
            scale: 2,
        };

        assert_eq!(mmv_cmp(&small, &small), std::cmp::Ordering::Equal);
        assert_eq!(mmv_cmp(&small, &large), std::cmp::Ordering::Less);
        assert_eq!(mmv_cmp(&large, &small), std::cmp::Ordering::Greater);
        // A negative i128 (high = -1 means the top 64 bits are all 1s in two's-complement).
        assert_eq!(mmv_cmp(&neg, &small), std::cmp::Ordering::Less);
    }

    /// Decimal128 with different precision/scale → discriminant fallback (Equal by discriminant).
    #[test]
    fn mmv_cmp_decimal128_different_scale_falls_back() {
        let a = MinMaxValue::Decimal128 {
            high: 0,
            low: 100,
            precision: 10,
            scale: 2,
        };
        let b = MinMaxValue::Decimal128 {
            high: 0,
            low: 200,
            precision: 12,
            scale: 4,
        };
        // Both have discriminant 12 → fallback compares discriminant(12) == discriminant(12) → Equal.
        assert_eq!(mmv_cmp(&a, &b), std::cmp::Ordering::Equal);
    }

    /// `Date` variants with same unit: compare by value.
    #[test]
    fn mmv_cmp_date_same_unit() {
        let d1 = MinMaxValue::Date {
            value: 100,
            unit: DateUnit::Days,
        };
        let d2 = MinMaxValue::Date {
            value: 200,
            unit: DateUnit::Days,
        };
        assert_eq!(mmv_cmp(&d1, &d2), std::cmp::Ordering::Less);
        assert_eq!(mmv_cmp(&d2, &d1), std::cmp::Ordering::Greater);
        assert_eq!(mmv_cmp(&d1, &d1), std::cmp::Ordering::Equal);
    }

    /// `Date` variants with different units: discriminant fallback → Equal.
    #[test]
    fn mmv_cmp_date_different_unit_falls_back() {
        let d_days = MinMaxValue::Date {
            value: 100,
            unit: DateUnit::Days,
        };
        let d_ms = MinMaxValue::Date {
            value: 100,
            unit: DateUnit::Millis,
        };
        // Both discriminant 13 → Equal on fallback.
        assert_eq!(mmv_cmp(&d_days, &d_ms), std::cmp::Ordering::Equal);
    }

    /// `Datetime` with same unit and timezone: compare by value.
    #[test]
    fn mmv_cmp_datetime_same_unit_tz() {
        let t1 = MinMaxValue::Datetime {
            value: 1_000,
            unit: TimeUnit::Millis,
            timezone: Some("UTC".into()),
        };
        let t2 = MinMaxValue::Datetime {
            value: 2_000,
            unit: TimeUnit::Millis,
            timezone: Some("UTC".into()),
        };
        assert_eq!(mmv_cmp(&t1, &t2), std::cmp::Ordering::Less);
        assert_eq!(mmv_cmp(&t2, &t1), std::cmp::Ordering::Greater);
        assert_eq!(mmv_cmp(&t1, &t1), std::cmp::Ordering::Equal);
    }

    /// `Datetime` with different unit: discriminant fallback → Equal.
    #[test]
    fn mmv_cmp_datetime_different_unit_falls_back() {
        let t_ms = MinMaxValue::Datetime {
            value: 1_000,
            unit: TimeUnit::Millis,
            timezone: None,
        };
        let t_us = MinMaxValue::Datetime {
            value: 1_000_000,
            unit: TimeUnit::Micros,
            timezone: None,
        };
        assert_eq!(mmv_cmp(&t_ms, &t_us), std::cmp::Ordering::Equal);
    }

    /// `Datetime` with different timezone: discriminant fallback → Equal.
    #[test]
    fn mmv_cmp_datetime_different_tz_falls_back() {
        let t_utc = MinMaxValue::Datetime {
            value: 1_000,
            unit: TimeUnit::Millis,
            timezone: Some("UTC".into()),
        };
        let t_ny = MinMaxValue::Datetime {
            value: 1_000,
            unit: TimeUnit::Millis,
            timezone: Some("America/New_York".into()),
        };
        assert_eq!(mmv_cmp(&t_utc, &t_ny), std::cmp::Ordering::Equal);
    }

    /// Cross-variant ordering uses discriminant.
    #[test]
    fn mmv_cmp_cross_variant() {
        let i8_val = MinMaxValue::I8(0);
        let i16_val = MinMaxValue::I16(0);
        // discriminant(I8) = 0 < discriminant(I16) = 1
        assert_eq!(mmv_cmp(&i8_val, &i16_val), std::cmp::Ordering::Less);
    }
}
