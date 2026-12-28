//! Build and query exact sets and Bloom filters for physical leaves.

use std::hash::Hash;

use foldhash::HashSet;

use crate::core::coder::ColumnData;
use crate::core::float_order::TotalOrder;
use crate::core::schema::{DateUnit, LogicalColumn, LogicalType};

use super::{
    ContainmentFilter, MAX_BLOOM_BYTES, MAX_DISTINCT_SET_BYTES, MAX_DISTINCT_SET_SIZE, MinMaxValue,
    VALUES_PER_DISTINCT, mmv_cmp, used_entries,
};

/// Murmur-inspired 64-bit finaliser (MurmurHash2_64 body).
///
/// Produces a stable, high-quality 64-bit hash from a byte slice.  Not
/// cryptographic; only used for Bloom filter bit-position derivation.
fn murmur64(data: &[u8]) -> u64 {
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    const R: u32 = 47;
    let mut h: u64 = 0xe17a_1465u64 ^ (data.len() as u64).wrapping_mul(M);
    let (chunks, rem) = data.as_chunks::<8>();
    for &chunk in chunks {
        let mut k = u64::from_le_bytes(chunk);
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h ^= k;
        h = h.wrapping_mul(M);
    }
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= (b as u64) << (i * 8);
        }
        h ^= tail;
        h = h.wrapping_mul(M);
    }
    h ^= h >> R;
    h = h.wrapping_mul(M);
    h ^= h >> R;
    h
}

/// The bit positions of a key in a Bloom filter of `m` bits with `k` hash
/// functions, given the key's hash.
///
/// The second hash is derived from the first, and the two are combined as
/// `h1 + i * h2`, so a key is hashed once and only its 64-bit hash is needed to
/// insert it.
fn bloom_positions(h1: u64, m: u32, k: u8) -> impl Iterator<Item = usize> {
    let h2 = murmur64(&h1.to_le_bytes());
    (0..k as u64).map(move |i| (h1.wrapping_add(i.wrapping_mul(h2)) % m as u64) as usize)
}

/// Build a Bloom filter over the hashes of the distinct keys.
///
/// Sizing: `m = ceil(9.585 * n)` bits rounded to the next multiple of 64,
/// then capped at `MAX_BLOOM_BYTES * 8` bits.
/// `k = max(1, round((m / n) * ln(2)))`.
fn build_bloom(hashes: &HashSet<u64>) -> ContainmentFilter {
    let n = hashes.len().max(1);
    // m = ceil(-n * ln(0.01) / ln(2)^2) ≈ 9.585 * n bits
    let m_raw = (9.585_f64 * n as f64).ceil() as usize;
    let m_bits = (m_raw.div_ceil(64) * 64).min(MAX_BLOOM_BYTES * 8);
    let m = m_bits as u32;
    let k = ((m as f64 / n as f64) * std::f64::consts::LN_2)
        .round()
        .clamp(1.0, 30.0) as u8;

    let mut bits = vec![0u8; m_bits / 8];
    for &hash in hashes {
        for pos in bloom_positions(hash, m, k) {
            bits[pos / 8] |= 1 << (pos % 8);
        }
    }
    ContainmentFilter::Bloom { bits, m, k }
}

/// Query whether `key` bytes might be present in a Bloom filter.
///
/// Returns `true` if all k bits are set (might be present, with FPP ≈1 %).
/// Returns `false` only if at least one bit is unset (definitely not present).
pub fn bloom_might_contain(bits: &[u8], m: u32, k: u8, key: &[u8]) -> bool {
    bloom_positions(murmur64(key), m, k).all(|pos| bits[pos / 8] & (1 << (pos % 8)) != 0)
}

/// The bytes of a value that a Bloom filter hashes.
///
/// Numbers are little-endian in the width of their type, with `f16` as `f32`. Dates, times
/// and durations are the integers that they are stored as, whatever their unit is. Decimals
/// and UUIDs are big-endian, and texts and byte strings are what they are.
pub fn min_max_value_to_hash_bytes(v: &MinMaxValue) -> Vec<u8> {
    match v {
        MinMaxValue::I8(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::I16(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::I32(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::I64(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::U8(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::U16(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::U32(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::U64(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::Bool(x) => vec![u8::from(*x)],
        MinMaxValue::F16(x) | MinMaxValue::F32(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::F64(x) => x.to_le_bytes().to_vec(),
        MinMaxValue::Utf8(s) => s.as_bytes().to_vec(),
        MinMaxValue::Binary(bytes) => bytes.clone(),
        MinMaxValue::Decimal128 { high, low, .. } => {
            [high.to_be_bytes(), low.to_be_bytes()].concat()
        }
        // The days of a column are `i32`.
        MinMaxValue::Date {
            value,
            unit: DateUnit::Days,
        } => (*value as i32).to_le_bytes().to_vec(),
        MinMaxValue::Date { value, .. }
        | MinMaxValue::Datetime { value, .. }
        | MinMaxValue::Time { value, .. }
        | MinMaxValue::Duration { value, .. } => value.to_le_bytes().to_vec(),
        MinMaxValue::Decimal256 { value, .. } => value.to_be_bytes().to_vec(),
        MinMaxValue::Uuid(x) => x.to_be_bytes().to_vec(),
    }
}

/// What to look for in a Bloom filter to find a value: its bytes, and for a zero of a float
/// also the bytes of the other zero, which is the same number.
pub(super) fn bloom_keys(value: &MinMaxValue) -> impl Iterator<Item = Vec<u8>> {
    let other_zero = match *value {
        MinMaxValue::F16(x) if x == 0.0 => Some(MinMaxValue::F16(-x)),
        MinMaxValue::F32(x) if x == 0.0 => Some(MinMaxValue::F32(-x)),
        MinMaxValue::F64(x) if x == 0.0 => Some(MinMaxValue::F64(-x)),
        _ => None,
    };
    let other_zero = other_zero.map(|zero| min_max_value_to_hash_bytes(&zero));
    std::iter::once(min_max_value_to_hash_bytes(value)).chain(other_zero)
}

/// Query a `ContainmentFilter` for a `MinMaxValue` key.
///
/// Returns `true` if the value **might** be in the filter (conservative),
/// `false` only if it is definitely absent. The two zeros of floats are the same value.
///
/// NaN and infinities always return `true`, since the filters leave them out.
/// The value must have the type of the column. Filters hold dates, times and durations as
/// integers, which can be asked for too.
pub fn filter_might_contain_mmv(filter: &ContainmentFilter, value: &MinMaxValue) -> bool {
    if value.is_nonfinite() {
        return true;
    }
    match filter {
        ContainmentFilter::DistinctSet(set) => {
            let integer = match *value {
                MinMaxValue::Date {
                    value,
                    unit: DateUnit::Days,
                } => match i32::try_from(value) {
                    Ok(days) => Some(MinMaxValue::I32(days)),
                    // No column can have it.
                    Err(_) => return false,
                },
                MinMaxValue::Date { value, .. }
                | MinMaxValue::Datetime { value, .. }
                | MinMaxValue::Time { value, .. }
                | MinMaxValue::Duration { value, .. } => Some(MinMaxValue::I64(value)),
                _ => None,
            };
            set.contains(integer.as_ref().unwrap_or(value))
        }
        ContainmentFilter::Bloom { bits, m, k } => {
            bloom_keys(value).any(|key| bloom_might_contain(bits, *m, *k, &key))
        }
    }
}

/// Which filter a leaf can get.
#[derive(Clone, Copy)]
struct FilterLimits {
    /// The most distinct values of an exact set.
    distinct: usize,
    /// Whether a leaf with more of them gets a Bloom filter.
    bloom: bool,
    /// Whether these are the limits for the entries of a dictionary, which stand for more rows.
    of_entries: bool,
}

impl FilterLimits {
    /// The limits for a leaf with a number of `values`.
    fn new(values: usize, bloom: bool) -> Self {
        let distinct = match bloom {
            // A Bloom filter for so few values is often larger, and says less.
            true => MAX_DISTINCT_SET_SIZE,
            false => (values / VALUES_PER_DISTINCT).min(MAX_DISTINCT_SET_SIZE),
        };
        Self {
            distinct,
            bloom,
            of_entries: false,
        }
    }
}

/// Build the filter for one physical column of one stripe.
///
/// Few distinct values give an exact set. More give a Bloom filter if `limits`
/// allow it, and otherwise nothing, in which case the rest of `values` is not read.
///
/// `K` is what the values are compared by. `text_len` tells how many bytes a value
/// takes in a set, beyond a fixed size.
fn build_filter<K: Copy + Eq + Hash>(
    mut values: impl Iterator<Item = K>,
    text_len: impl Fn(K) -> usize,
    to_value: impl Fn(K) -> MinMaxValue,
    limits: FilterLimits,
) -> Option<ContainmentFilter> {
    let mut set: HashSet<K> = HashSet::default();
    let mut text_bytes = 0;
    let mut last = None;
    while let Some(v) = values.next() {
        // Most values are the same as the one before.
        if last == Some(v) {
            continue;
        }
        last = Some(v);
        if !set.insert(v) {
            continue;
        }
        text_bytes += text_len(v);
        if set.len() > limits.distinct || text_bytes > MAX_DISTINCT_SET_BYTES {
            if !limits.bloom {
                return None;
            }
            let hash = |v: K| murmur64(&min_max_value_to_hash_bytes(&to_value(v)));
            let mut hashes: HashSet<u64> = set.into_iter().map(hash).collect();
            hashes.extend(values.map(hash));
            return Some(build_bloom(&hashes));
        }
    }
    if set.is_empty() {
        return None;
    }
    let mut sorted: Vec<MinMaxValue> = set.into_iter().map(to_value).collect();
    // Equal data must give equal files.
    sorted.sort_by(mmv_cmp);
    Some(ContainmentFilter::DistinctSet(sorted))
}

/// [`build_filter`] for numbers and other values of a fixed size.
fn build_number_filter<K: Copy + Eq + Hash>(
    values: impl Iterator<Item = K>,
    to_value: impl Fn(K) -> MinMaxValue,
    limits: FilterLimits,
) -> Option<ContainmentFilter> {
    build_filter(values, |_| 0, to_value, limits)
}

/// [`build_filter`] for floats, told apart by their bits. NaN and infinities are left
/// out, as in the bounds. A lookup cannot rule them out.
fn build_float_filter<F: TotalOrder>(
    values: &[F],
    to_value: impl Fn(F) -> MinMaxValue,
    limits: FilterLimits,
) -> Option<ContainmentFilter> {
    build_number_filter(
        values.iter().filter(|x| x.finite()).map(|x| x.to_key()),
        |key| to_value(F::from_key(key)),
        limits,
    )
}

/// The physical leaf that holds a column's values, for types with at most one
/// value per row that filters can track.
///
/// `None` for nested types, for decimals, whose values are split in several leaves,
/// and for `Bool`, whose min/max already say which values occur.
pub(crate) fn equality_leaf(lt: &LogicalType) -> Option<usize> {
    match lt {
        LogicalType::Primitive { .. }
        | LogicalType::Date { .. }
        | LogicalType::Datetime { .. }
        | LogicalType::Time { .. }
        | LogicalType::Duration { .. }
        | LogicalType::Uuid => Some(0),
        // Offsets come first.
        LogicalType::Utf8 | LogicalType::Binary => Some(1),
        // The present bitmap comes first.
        LogicalType::Nullable { inner } => equality_leaf(inner).map(|leaf| leaf + 1),
        // The dictionary comes first; its entries are the column's values.
        LogicalType::Dictionary { inner } => equality_leaf(inner),
        _ => None,
    }
}

/// Compute a `ContainmentFilter` from a `ColumnData` leaf.
///
/// Returns `None` for `Bytes` leaves (no typed values to hash) or empty slices.
fn compute_filter_for_column_data(
    data: &ColumnData,
    limits: FilterLimits,
) -> Option<ContainmentFilter> {
    use MinMaxValue as V;
    match data {
        ColumnData::I8(v) => build_number_filter(v.iter().copied(), V::I8, limits),
        ColumnData::I16(v) => build_number_filter(v.iter().copied(), V::I16, limits),
        ColumnData::I32(v) => build_number_filter(v.iter().copied(), V::I32, limits),
        ColumnData::I64(v) => build_number_filter(v.iter().copied(), V::I64, limits),
        ColumnData::U8(v) => build_number_filter(v.iter().copied(), V::U8, limits),
        ColumnData::U16(v) => build_number_filter(v.iter().copied(), V::U16, limits),
        ColumnData::U32(v) => build_number_filter(v.iter().copied(), V::U32, limits),
        ColumnData::U64(v) => build_number_filter(v.iter().copied(), V::U64, limits),
        ColumnData::F16(v) => build_float_filter(v, |x| V::F16(x.to_f32()), limits),
        ColumnData::F32(v) => build_float_filter(v, V::F32, limits),
        ColumnData::F64(v) => build_float_filter(v, V::F64, limits),
        ColumnData::Bytes(_) => None,
    }
}

/// Compute containment filters for a `LogicalColumn`.
///
/// `bloom` allows a Bloom filter where there are too many values for an exact set.
/// Returns one `Option<ContainmentFilter>` per physical leaf in the same order
/// as `LogicalType::physical_fields()`.  Returns `None` for offset/bitmap leaves
/// and nested types (same policy as min/max stats).
pub(in crate::core) fn compute_filters_for_logical_column(
    data: &LogicalColumn,
    lt: &LogicalType,
    bloom: bool,
) -> Vec<Option<ContainmentFilter>> {
    leaf_filters(data, lt, FilterLimits::new(data.row_count(), bloom))
}

fn leaf_filters(
    data: &LogicalColumn,
    lt: &LogicalType,
    limits: FilterLimits,
) -> Vec<Option<ContainmentFilter>> {
    // The columns in lists, maps, unions and columns with nulls have their own number of values.
    let inside = |column: &LogicalColumn, lt: &LogicalType| {
        let limits = match limits.of_entries {
            true => limits,
            false => FilterLimits::new(column.row_count(), limits.bloom),
        };
        leaf_filters(column, lt, limits)
    };
    match (data, lt) {
        // --- Primitive leaf ---
        (LogicalColumn::Primitive(d), _) => {
            vec![compute_filter_for_column_data(d, limits)]
        }
        // --- Utf8 ---
        (LogicalColumn::Utf8(strings), LogicalType::Utf8) => {
            // lengths leaf: no filter
            let filter = build_filter(
                strings.iter(),
                str::len,
                |s| MinMaxValue::Utf8(s.to_owned()),
                limits,
            );
            vec![None, filter]
        }
        // --- Binary ---
        (LogicalColumn::Binary(blobs), LogicalType::Binary) => {
            // lengths leaf: no filter; data leaf: Binary
            let filter = build_filter(
                blobs.iter(),
                <[u8]>::len,
                |b| MinMaxValue::Binary(b.to_vec()),
                limits,
            );
            vec![None, filter]
        }
        // --- Dictionary{inner} ---
        (
            LogicalColumn::Dictionary {
                dictionary,
                indices,
            },
            LogicalType::Dictionary { inner },
        ) => {
            // The dictionary has every value once, but stands for all rows. None is for the
            // trailing indices leaf.
            let limits = FilterLimits {
                of_entries: true,
                ..limits
            };
            let mut result = match used_entries(dictionary, indices) {
                Some(entries) => leaf_filters(&entries, inner, limits),
                None => vec![None; inner.physical_field_count()],
            };
            result.push(None); // indices leaf: no filter
            result
        }
        // --- Struct: recurse ---
        (
            LogicalColumn::Struct { fields: col_fields },
            LogicalType::Struct {
                fields: spec_fields,
            },
        ) => {
            let mut result = Vec::new();
            for ((_, col), spec) in col_fields.iter().zip(spec_fields.iter()) {
                result.extend(leaf_filters(col, &spec.logical_type, limits));
            }
            result
        }
        // --- List: lengths + inner ---
        (LogicalColumn::List { values, .. }, LogicalType::List { inner }) => {
            let mut result = vec![None]; // lengths
            result.extend(inside(values, inner));
            result
        }
        // --- Map: lengths + keys + values ---
        (LogicalColumn::Map { keys, values, .. }, LogicalType::Map { key, value }) => {
            let mut result = vec![None]; // lengths
            result.extend(inside(keys, key));
            result.extend(inside(values, value));
            result
        }
        // --- Nullable (recursive): present + inner ---
        (LogicalColumn::Nullable { value, .. }, LogicalType::Nullable { inner }) => {
            let mut result = vec![None]; // present bitmap
            result.extend(inside(value, inner));
            result
        }
        // --- Union: tag + per-variant ---
        (
            LogicalColumn::Union {
                variants: col_variants,
                ..
            },
            LogicalType::Union {
                variants: spec_variants,
            },
        ) => {
            let mut result = vec![None]; // tag
            for ((_, col), (_, spec_lt)) in col_variants.iter().zip(spec_variants.iter()) {
                result.extend(inside(col, spec_lt));
            }
            result
        }
        // --- Decimal128: two I64 leaves ---
        (LogicalColumn::Decimal128 { .. }, LogicalType::Decimal128 { .. }) => {
            // Decimal128 splits into two i64 halves — equality on split representation
            // is not meaningful, so skip filters for this type.
            vec![None, None]
        }
        // --- Date32 ---
        (LogicalColumn::Date32 { values }, _) => {
            let values = values.iter().copied();
            vec![build_number_filter(values, MinMaxValue::I32, limits)]
        }
        // --- Date64 ---
        (LogicalColumn::Date64 { values }, _) => {
            let values = values.iter().copied();
            vec![build_number_filter(values, MinMaxValue::I64, limits)]
        }
        // --- Datetime ---
        (
            LogicalColumn::Datetime { values }
            | LogicalColumn::Time { values }
            | LogicalColumn::Duration { values },
            _,
        ) => {
            let values = values.iter().copied();
            vec![build_number_filter(values, MinMaxValue::I64, limits)]
        }
        (LogicalColumn::Uuid(values), _) => {
            let values = values.iter().copied();
            vec![build_number_filter(values, MinMaxValue::Uuid, limits)]
        }
        // Fallback: no filters.
        _ => lt.physical_fields().iter().map(|_| None).collect(),
    }
}
