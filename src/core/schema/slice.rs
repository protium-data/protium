//! Copy row ranges while preserving compact child columns.

use super::LogicalColumn;
use crate::core::{ColumnData, ProtiumError, Result, Slice, SliceColumn};

fn slice_values<T: Slice + ?Sized>(
    values: &SliceColumn<T>,
    start: usize,
    len: usize,
) -> Result<SliceColumn<T>> {
    values
        .slice(start..start + len)
        .ok_or_else(|| ProtiumError::Format("a slice is longer than its column".into()))
}

impl ColumnData {
    /// Return the rows `[start..start+len)` as a fresh `ColumnData`.
    ///
    /// Returns a `Format` error if `start + len > self.len()`.
    pub fn slice(&self, start: usize, len: usize) -> crate::core::error::Result<Self> {
        let total = self.len();
        if start.saturating_add(len) > total {
            return Err(ProtiumError::Format(format!(
                "ColumnData::slice: start={start} + len={len} > total={total}"
            )));
        }
        Ok(match self {
            Self::I8(v) => Self::I8(v[start..start + len].to_vec()),
            Self::I16(v) => Self::I16(v[start..start + len].to_vec()),
            Self::I32(v) => Self::I32(v[start..start + len].to_vec()),
            Self::I64(v) => Self::I64(v[start..start + len].to_vec()),
            Self::U8(v) => Self::U8(v[start..start + len].to_vec()),
            Self::U16(v) => Self::U16(v[start..start + len].to_vec()),
            Self::U32(v) => Self::U32(v[start..start + len].to_vec()),
            Self::U64(v) => Self::U64(v[start..start + len].to_vec()),
            Self::F16(v) => Self::F16(v[start..start + len].to_vec()),
            Self::F32(v) => Self::F32(v[start..start + len].to_vec()),
            Self::F64(v) => Self::F64(v[start..start + len].to_vec()),
            Self::Bytes(v) => Self::Bytes(v[start..start + len].to_vec()),
        })
    }
}

impl LogicalColumn {
    /// Return the logical rows `[start..start+len)` as a fresh `LogicalColumn`
    /// of the same variant.
    ///
    /// For `Nullable` and `Union` the inner
    /// **compact** storage is sliced correctly — only the values that actually
    /// exist in the requested row range are copied.
    ///
    /// Returns a `Format` error if `start + len > self.row_count()`. A struct without fields
    /// has every range of rows, because it does not know how many there are.
    pub fn slice(&self, start: usize, len: usize) -> Result<Self> {
        if let Some(total) = self.known_row_count()
            && start.saturating_add(len) > total
        {
            return Err(ProtiumError::Format(format!(
                "LogicalColumn::slice: start={start} + len={len} > row_count={total}"
            )));
        }

        match self {
            // ---- Simple cases ------------------------------------------------
            Self::Primitive(cd) => Ok(Self::Primitive(cd.slice(start, len)?)),

            Self::Utf8(v) => Ok(Self::Utf8(slice_values(v, start, len)?)),

            Self::Binary(v) => Ok(Self::Binary(slice_values(v, start, len)?)),

            // ---- Semantic leaf types -----------------------------------------
            Self::Bool(v) => Ok(Self::Bool(v[start..start + len].to_vec())),
            Self::Decimal128 { values } => Ok(Self::Decimal128 {
                values: values[start..start + len].to_vec(),
            }),
            Self::Date32 { values } => Ok(Self::Date32 {
                values: values[start..start + len].to_vec(),
            }),
            Self::Date64 { values } => Ok(Self::Date64 {
                values: values[start..start + len].to_vec(),
            }),
            Self::Datetime { values } => Ok(Self::Datetime {
                values: values[start..start + len].to_vec(),
            }),
            Self::Time { values } => Ok(Self::Time {
                values: values[start..start + len].to_vec(),
            }),
            Self::Duration { values } => Ok(Self::Duration {
                values: values[start..start + len].to_vec(),
            }),
            Self::Decimal256 { values } => Ok(Self::Decimal256 {
                values: values[start..start + len].to_vec(),
            }),
            Self::Uuid(v) => Ok(Self::Uuid(v[start..start + len].to_vec())),

            // ---- Struct — recurse each field --------------------------------
            Self::Struct { fields } => {
                let sliced: Result<Vec<(String, LogicalColumn)>> = fields
                    .iter()
                    .map(|(name, col)| col.slice(start, len).map(|sc| (name.clone(), sc)))
                    .collect();
                Ok(Self::Struct { fields: sliced? })
            }

            // ---- List --------------------------------------------------------
            // offsets has len = row_count + 1.
            // The values range for rows [start..start+len] is
            //   offsets[start] .. offsets[start + len].
            // New offsets[i] = offsets[start + i] - offsets[start].
            Self::List { offsets, values } => {
                let base = offsets[start] as usize;
                let end = offsets[start + len] as usize;
                let value_len = end - base;
                let new_values = values.slice(base, value_len)?;
                let base32 = offsets[start];
                let new_offsets: Vec<u32> = offsets[start..=start + len]
                    .iter()
                    .map(|&o| o - base32)
                    .collect();
                Ok(Self::List {
                    offsets: new_offsets,
                    values: Box::new(new_values),
                })
            }

            // ---- Map ---------------------------------------------------------
            // Same shape as List but two children.
            Self::Map {
                offsets,
                keys,
                values,
            } => {
                let base = offsets[start] as usize;
                let end = offsets[start + len] as usize;
                let entry_len = end - base;
                let new_keys = keys.slice(base, entry_len)?;
                let new_values = values.slice(base, entry_len)?;
                let base32 = offsets[start];
                let new_offsets: Vec<u32> = offsets[start..=start + len]
                    .iter()
                    .map(|&o| o - base32)
                    .collect();
                Ok(Self::Map {
                    offsets: new_offsets,
                    keys: Box::new(new_keys),
                    values: Box::new(new_values),
                })
            }

            // ---- Nullable (recursive) ----------------------------------------
            // present[i] tells whether row i has a value.
            // value is compact: only rows where present[i]==true.
            // compact_offset = number of true bits before `start`.
            // n_present    = number of true bits in [start..start+len).
            Self::Nullable { present, value } => {
                let compact_offset = present[..start].iter().filter(|&&p| p).count();
                let n_present = present[start..start + len].iter().filter(|&&p| p).count();
                let new_value = value.slice(compact_offset, n_present)?;
                Ok(Self::Nullable {
                    present: present[start..start + len].to_vec(),
                    value: Box::new(new_value),
                })
            }

            // ---- Union -------------------------------------------------------
            // tags[i] is the variant index for row i (compact per-variant).
            // For each variant v, its storage holds only rows where tags[j]==v.
            // compact_offset_for_v = count of v-valued tags in tags[..start].
            // count_in_slice_for_v = count of v-valued tags in tags[start..start+len].
            Self::Union { tags, variants } => {
                let slice_tags = tags[start..start + len].to_vec();
                let sliced_variants: Result<Vec<(String, LogicalColumn)>> = variants
                    .iter()
                    .enumerate()
                    .map(|(v_idx, (v_name, v_col))| {
                        let compact_offset = tags[..start]
                            .iter()
                            .filter(|&&t| t as usize == v_idx)
                            .count();
                        let count_in_slice =
                            slice_tags.iter().filter(|&&t| t as usize == v_idx).count();
                        let new_v = v_col.slice(compact_offset, count_in_slice)?;
                        Ok((v_name.clone(), new_v))
                    })
                    .collect();
                Ok(Self::Union {
                    tags: slice_tags,
                    variants: sliced_variants?,
                })
            }

            // ---- Dictionary — dictionary stays intact; slice the indices ------
            Self::Dictionary {
                dictionary,
                indices,
            } => Ok(Self::Dictionary {
                dictionary: dictionary.clone(),
                indices: indices[start..start + len].to_vec(),
            }),
        }
    }
}

#[cfg(test)]
mod slice_tests {
    use super::*;

    fn prim_i32(v: Vec<i32>) -> LogicalColumn {
        LogicalColumn::Primitive(ColumnData::I32(v))
    }

    fn prim_u8(v: Vec<u8>) -> LogicalColumn {
        LogicalColumn::Primitive(ColumnData::U8(v))
    }

    // ---- ColumnData::slice --------------------------------------------------

    #[test]
    fn column_data_slice_basic() {
        let cd = ColumnData::I32(vec![10, 20, 30, 40, 50]);
        let s = cd.slice(1, 3).unwrap();
        assert_eq!(s, ColumnData::I32(vec![20, 30, 40]));
    }

    #[test]
    fn column_data_slice_empty() {
        let cd = ColumnData::U64(vec![1, 2, 3]);
        let s = cd.slice(1, 0).unwrap();
        assert_eq!(s, ColumnData::U64(vec![]));
    }

    #[test]
    fn column_data_slice_overflow() {
        let cd = ColumnData::I32(vec![1, 2, 3]);
        assert!(cd.slice(2, 2).is_err());
    }

    #[test]
    fn column_data_slice_full() {
        let cd = ColumnData::F64(vec![1.0, 2.0, 3.0]);
        assert_eq!(cd.slice(0, 3).unwrap(), cd);
    }

    // ---- Primitive ----------------------------------------------------------

    #[test]
    fn slice_primitive() {
        let col = prim_i32(vec![1, 2, 3, 4, 5]);
        let s = col.slice(1, 3).unwrap();
        assert_eq!(s, prim_i32(vec![2, 3, 4]));
    }

    #[test]
    fn slice_primitive_full() {
        let col = prim_i32(vec![10, 20, 30]);
        assert_eq!(col.slice(0, 3).unwrap(), col);
    }

    #[test]
    fn slice_primitive_empty() {
        let col = prim_i32(vec![10, 20, 30]);
        let s = col.slice(1, 0).unwrap();
        assert_eq!(s.row_count(), 0);
    }

    #[test]
    fn slice_primitive_overflow() {
        let col = prim_i32(vec![1, 2, 3]);
        assert!(col.slice(2, 2).is_err());
    }

    // ---- Utf8 ---------------------------------------------------------------

    #[test]
    fn slice_utf8() {
        let col = LogicalColumn::utf8(["alpha", "beta", "gamma", "delta"]).unwrap();
        let s = col.slice(1, 2).unwrap();
        assert_eq!(s, LogicalColumn::utf8(["beta", "gamma"]).unwrap());
    }

    // ---- Binary -------------------------------------------------------------

    #[test]
    fn slice_binary() {
        let col = LogicalColumn::binary(vec![vec![1, 2], vec![3, 4], vec![5, 6]]).unwrap();
        let s = col.slice(1, 1).unwrap();
        assert_eq!(s, LogicalColumn::binary(vec![vec![3, 4]]).unwrap());
    }

    // ---- Nullable -----------------------------------------------------------

    #[test]
    fn slice_nullable_primitive() {
        // 6 rows: T, F, T, T, F, T — values (compact): 0, 2, 3, 5
        let col = LogicalColumn::Nullable {
            present: vec![true, false, true, true, false, true],
            value: Box::new(prim_i32(vec![0, 2, 3, 5])),
        };
        // Slice rows 1..4 (present: F, T, T), values compact offset = 1 (one T before index 1)
        // n_present = 2
        let s = col.slice(1, 3).unwrap();
        assert_eq!(
            s,
            LogicalColumn::Nullable {
                present: vec![false, true, true],
                value: Box::new(prim_i32(vec![2, 3])),
            }
        );
    }

    #[test]
    fn slice_nullable_all_null() {
        let col = LogicalColumn::Nullable {
            present: vec![false, false, false],
            value: Box::new(prim_i32(vec![])),
        };
        let s = col.slice(0, 2).unwrap();
        assert_eq!(
            s,
            LogicalColumn::Nullable {
                present: vec![false, false],
                value: Box::new(prim_i32(vec![])),
            }
        );
    }

    #[test]
    fn slice_nullable_full() {
        let col = LogicalColumn::Nullable {
            present: vec![true, false, true],
            value: Box::new(prim_i32(vec![10, 30])),
        };
        assert_eq!(col.slice(0, 3).unwrap(), col);
    }

    // ---- Struct -------------------------------------------------------------

    #[test]
    fn slice_struct() {
        let col = LogicalColumn::Struct {
            fields: vec![
                ("a".to_string(), prim_i32(vec![1, 2, 3])),
                ("b".to_string(), prim_u8(vec![10, 20, 30])),
            ],
        };
        let s = col.slice(1, 2).unwrap();
        assert_eq!(
            s,
            LogicalColumn::Struct {
                fields: vec![
                    ("a".to_string(), prim_i32(vec![2, 3])),
                    ("b".to_string(), prim_u8(vec![20, 30])),
                ],
            }
        );
    }

    // ---- List ---------------------------------------------------------------

    #[test]
    fn slice_list() {
        // 4 rows: [1,2], [3], [], [4,5,6]
        let col = LogicalColumn::List {
            offsets: vec![0, 2, 3, 3, 6],
            values: Box::new(prim_i32(vec![1, 2, 3, 4, 5, 6])),
        };
        // Slice rows 1..3: [3], []  → values = [3], offsets = [0,1,1]
        let s = col.slice(1, 2).unwrap();
        assert_eq!(
            s,
            LogicalColumn::List {
                offsets: vec![0, 1, 1],
                values: Box::new(prim_i32(vec![3])),
            }
        );
    }

    #[test]
    fn slice_list_full() {
        let col = LogicalColumn::List {
            offsets: vec![0, 2, 3, 3, 6],
            values: Box::new(prim_i32(vec![1, 2, 3, 4, 5, 6])),
        };
        assert_eq!(col.slice(0, 4).unwrap(), col);
    }

    // ---- Map ----------------------------------------------------------------

    #[test]
    fn slice_map() {
        // 3 rows: {1→10}, {2→20, 3→30}, {}
        let col = LogicalColumn::Map {
            offsets: vec![0, 1, 3, 3],
            keys: Box::new(prim_i32(vec![1, 2, 3])),
            values: Box::new(prim_i32(vec![10, 20, 30])),
        };
        // Slice rows 1..2: {2→20, 3→30} → entries=[2,3],[20,30], offsets=[0,2]
        let s = col.slice(1, 1).unwrap();
        assert_eq!(
            s,
            LogicalColumn::Map {
                offsets: vec![0, 2],
                keys: Box::new(prim_i32(vec![2, 3])),
                values: Box::new(prim_i32(vec![20, 30])),
            }
        );
    }

    // ---- Union --------------------------------------------------------------

    #[test]
    fn slice_union() {
        // 5 rows with 2 variants (0 = int, 1 = str)
        // tags = [0, 1, 0, 0, 1]
        // variant 0 (compact): rows 0,2,3 → values [10, 30, 40]
        // variant 1 (compact): rows 1,4   → strings ["a","b"]
        let col = LogicalColumn::Union {
            tags: vec![0, 1, 0, 0, 1],
            variants: vec![
                ("int".to_string(), prim_i32(vec![10, 30, 40])),
                ("str".to_string(), LogicalColumn::utf8(["a", "b"]).unwrap()),
            ],
        };
        // Slice rows 1..4 (inclusive end=4, len=3): tags=[1,0,0]
        // variant 0 offset=1 (one 0-tag before index 1), count_in_slice=2 → [30,40]
        // variant 1 offset=1 (one 1-tag before index 1), count_in_slice=1 → ["a"]
        let s = col.slice(1, 3).unwrap();
        assert_eq!(
            s,
            LogicalColumn::Union {
                tags: vec![1, 0, 0],
                variants: vec![
                    ("int".to_string(), prim_i32(vec![30, 40])),
                    ("str".to_string(), LogicalColumn::utf8(["a"]).unwrap()),
                ],
            }
        );
    }

    // ---- Dict ---------------------------------------------------------------

    #[test]
    fn slice_dict_utf8() {
        let col = LogicalColumn::Dictionary {
            dictionary: Box::new(LogicalColumn::utf8(["x", "y", "z"]).unwrap()),
            indices: vec![0, 1, 2, 0, 1],
        };
        let s = col.slice(1, 3).unwrap();
        assert_eq!(
            s,
            LogicalColumn::Dictionary {
                dictionary: Box::new(LogicalColumn::utf8(["x", "y", "z",]).unwrap()),
                indices: vec![1, 2, 0],
            }
        );
    }

    // ---- Semantic types -----------------------------------------------------

    #[test]
    fn slice_decimal128() {
        let col = LogicalColumn::Decimal128 {
            values: vec![100i128, 200, 300],
        };
        let s = col.slice(1, 2).unwrap();
        assert_eq!(
            s,
            LogicalColumn::Decimal128 {
                values: vec![200, 300]
            }
        );
    }

    #[test]
    fn slice_date32() {
        let col = LogicalColumn::Date32 {
            values: vec![0i32, 1, 2, 3],
        };
        assert_eq!(
            col.slice(2, 2).unwrap(),
            LogicalColumn::Date32 { values: vec![2, 3] }
        );
    }

    #[test]
    fn slice_datetime() {
        let col = LogicalColumn::Datetime {
            values: vec![1000i64, 2000, 3000],
        };
        assert_eq!(col.slice(0, 3).unwrap(), col);
    }
}
