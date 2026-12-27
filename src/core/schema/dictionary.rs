//! Dictionary construction, index validation and expansion.

use std::hash::Hash;

use super::LogicalColumn;
use super::validation::schema_error;
use crate::core::float_order::TotalOrder;
use crate::core::{ColumnData, Result, StringColumn};

impl LogicalColumn {
    /// Dictionary-encode texts into a `Dictionary { inner: Utf8 }` column.
    pub fn dict_encode_utf8<V: AsRef<str>>(values: impl IntoIterator<Item = V>) -> Result<Self> {
        let values = values.into_iter();
        let mut dictionary = StringColumn::new();
        let mut map: foldhash::HashMap<String, u32> = foldhash::HashMap::default();
        let mut indices = Vec::with_capacity(values.size_hint().0);
        for value in values {
            let value = value.as_ref();
            let index = match map.get(value) {
                Some(&index) => index,
                None => {
                    let index = map.len() as u32;
                    dictionary.push(value)?;
                    map.insert(value.to_owned(), index);
                    index
                }
            };
            indices.push(index);
        }
        Ok(Self::Dictionary {
            dictionary: Box::new(LogicalColumn::Utf8(dictionary)),
            indices,
        })
    }

    /// Dictionary-encode numbers into a `Dictionary { inner: Primitive(T) }` column.
    /// Returns an error for bytes.
    ///
    /// The dictionary is in ascending order: neighbouring values get neighbouring
    /// indices, which compress better when a column changes slowly. Floats are told
    /// apart by their bits, so both zeros and every NaN come back unchanged.
    pub fn dict_encode_primitive(values: ColumnData) -> Result<Self> {
        fn encode<T: Copy, K: Copy + Ord + Hash>(
            xs: &[T],
            key: impl Fn(T) -> K,
        ) -> (Vec<T>, Vec<u32>) {
            let mut slots: foldhash::HashMap<K, u32> = foldhash::HashMap::default();
            let mut distinct: Vec<(K, T, u32)> = Vec::new();
            let mut indices = Vec::with_capacity(xs.len());
            for &x in xs {
                let k = key(x);
                indices.push(*slots.entry(k).or_insert_with(|| {
                    let slot = distinct.len() as u32;
                    distinct.push((k, x, slot));
                    slot
                }));
            }
            distinct.sort_unstable_by_key(|&(k, ..)| k);
            let mut rank = vec![0u32; distinct.len()];
            for (r, &(.., slot)) in distinct.iter().enumerate() {
                rank[slot as usize] = r as u32;
            }
            for i in &mut indices {
                *i = rank[*i as usize];
            }
            (distinct.into_iter().map(|(_, x, _)| x).collect(), indices)
        }
        macro_rules! encode_as {
            ($variant:ident, $xs:expr, $key:expr) => {{
                let (dictionary, indices) = encode(&$xs, $key);
                (ColumnData::$variant(dictionary), indices)
            }};
        }
        let (dictionary, indices) = match values {
            ColumnData::I8(xs) => encode_as!(I8, xs, |x| x),
            ColumnData::I16(xs) => encode_as!(I16, xs, |x| x),
            ColumnData::I32(xs) => encode_as!(I32, xs, |x| x),
            ColumnData::I64(xs) => encode_as!(I64, xs, |x| x),
            ColumnData::U8(xs) => encode_as!(U8, xs, |x| x),
            ColumnData::U16(xs) => encode_as!(U16, xs, |x| x),
            ColumnData::U32(xs) => encode_as!(U32, xs, |x| x),
            ColumnData::U64(xs) => encode_as!(U64, xs, |x| x),
            ColumnData::F16(xs) => encode_as!(F16, xs, TotalOrder::to_key),
            ColumnData::F32(xs) => encode_as!(F32, xs, TotalOrder::to_key),
            ColumnData::F64(xs) => encode_as!(F64, xs, TotalOrder::to_key),
            ColumnData::Bytes(_) => {
                return Err(schema_error("dict_encode_primitive only supports numbers"));
            }
        };
        Ok(Self::Dictionary {
            dictionary: Box::new(LogicalColumn::Primitive(dictionary)),
            indices,
        })
    }

    /// Expand a `Dictionary { inner: Utf8 }` column back into its texts.
    ///
    /// Returns an error if `self` is not `Dictionary { inner: Utf8 }` or if
    /// any index is out of bounds.
    pub fn materialize_dict_utf8(&self) -> Result<StringColumn> {
        match self {
            Self::Dictionary {
                dictionary,
                indices,
            } => match &**dictionary {
                Self::Utf8(strings) => {
                    validate_dict_indices(indices, strings.len())?;
                    strings.take(indices.iter().map(|&i| i as usize))
                }
                _ => Err(schema_error(
                    "materialize_dict_utf8: dictionary inner is not Utf8",
                )),
            },
            _ => Err(schema_error("not a Dictionary{Utf8} column")),
        }
    }
}

pub(super) fn validate_dict_indices(indices: &[u32], dict_len: usize) -> Result<()> {
    // Without an early end, so that the compiler can check many at once.
    let largest = indices.iter().fold(0, |max, &index| max.max(index));
    if !indices.is_empty() && largest as usize >= dict_len {
        return Err(schema_error(&format!(
            "dict index {largest} out of range for dictionary of size {dict_len}"
        )));
    }
    Ok(())
}
