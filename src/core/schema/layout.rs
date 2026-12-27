//! Map a logical type to its ordered physical fields and encoding slots.

use super::{DateUnit, LogicalType};
use crate::core::DataType;

/// One physical (leaf) column produced by decomposing a logical type.
///
/// Each [`LogicalType`] decomposes into an ordered list of `PhysicalField`s via
/// [`LogicalType::physical_fields`]. The `role` becomes the dotted column name
/// in the footer index (e.g., `"lengths"`, `"data"`, `"present"`, `"item.values"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalField {
    /// Dotted role name (e.g. `"lengths"`, `"item.values"`, `"key.data"`).
    pub role: String,
    /// Physical [`DataType`] for this leaf.
    pub data_type: DataType,
}

impl LogicalType {
    /// Return the ordered list of physical storage fields this logical type
    /// decomposes into. Each field has a `role` label and a [`DataType`].
    ///
    /// The ordering is canonical and must not change — it matches the
    /// `encodings` slot ordering in [`crate::ColumnSpec`] and [`crate::FieldSpec`].
    pub fn physical_fields(&self) -> Vec<PhysicalField> {
        match self {
            Self::Primitive { data_type } => vec![PhysicalField {
                role: "values".to_string(),
                data_type: *data_type,
            }],
            Self::Utf8 | Self::Binary => vec![
                PhysicalField {
                    role: "lengths".to_string(),
                    data_type: DataType::U32,
                },
                PhysicalField {
                    role: "data".to_string(),
                    data_type: DataType::Bytes,
                },
            ],
            Self::Struct { fields } => {
                let mut result = Vec::new();
                for field in fields {
                    for pf in field.logical_type.physical_fields() {
                        result.push(PhysicalField {
                            role: format!("{}.{}", field.name, pf.role),
                            data_type: pf.data_type,
                        });
                    }
                }
                result
            }
            Self::List { inner } => {
                let mut result = vec![PhysicalField {
                    role: "lengths".to_string(),
                    data_type: DataType::U32,
                }];
                for pf in inner.physical_fields() {
                    result.push(PhysicalField {
                        role: format!("item.{}", pf.role),
                        data_type: pf.data_type,
                    });
                }
                result
            }
            Self::Map { key, value } => {
                let mut result = vec![PhysicalField {
                    role: "lengths".to_string(),
                    data_type: DataType::U32,
                }];
                for pf in key.physical_fields() {
                    result.push(PhysicalField {
                        role: format!("key.{}", pf.role),
                        data_type: pf.data_type,
                    });
                }
                for pf in value.physical_fields() {
                    result.push(PhysicalField {
                        role: format!("value.{}", pf.role),
                        data_type: pf.data_type,
                    });
                }
                result
            }
            Self::Nullable { inner } => {
                let mut result = vec![PhysicalField {
                    role: "present".to_string(),
                    data_type: DataType::U8,
                }];
                for pf in inner.physical_fields() {
                    result.push(PhysicalField {
                        role: format!("item.{}", pf.role),
                        data_type: pf.data_type,
                    });
                }
                result
            }
            Self::Union { variants } => {
                let mut result = vec![PhysicalField {
                    role: "tag".to_string(),
                    data_type: DataType::U8,
                }];
                for (v_name, v_lt) in variants {
                    for pf in v_lt.physical_fields() {
                        result.push(PhysicalField {
                            role: format!("v_{}.{}", v_name, pf.role),
                            data_type: pf.data_type,
                        });
                    }
                }
                result
            }
            // Semantic type extensions — decompose into existing primitive leaves.
            Self::Bool => vec![PhysicalField {
                role: "values".to_string(),
                data_type: DataType::U8,
            }],
            Self::Decimal128 { .. } => vec![
                PhysicalField {
                    role: "high".to_string(),
                    data_type: DataType::I64,
                },
                PhysicalField {
                    role: "low".to_string(),
                    data_type: DataType::I64,
                },
            ],
            Self::Date {
                unit: DateUnit::Days,
            } => vec![PhysicalField {
                role: "values".to_string(),
                data_type: DataType::I32,
            }],
            Self::Date {
                unit: DateUnit::Millis,
            } => vec![PhysicalField {
                role: "values".to_string(),
                data_type: DataType::I64,
            }],
            Self::Datetime { .. } | Self::Time { .. } | Self::Duration { .. } => {
                vec![PhysicalField {
                    role: "values".to_string(),
                    data_type: DataType::I64,
                }]
            }
            Self::Decimal256 { .. } => ["high", "mid_high", "mid_low", "low"]
                .map(|role| PhysicalField {
                    role: role.to_string(),
                    data_type: DataType::I64,
                })
                .into(),
            Self::Uuid => vec![PhysicalField {
                role: "uuid".to_string(),
                data_type: DataType::Bytes,
            }],
            Self::Dictionary { inner } => {
                let mut result = inner.physical_fields();
                result.push(PhysicalField {
                    role: "indices".to_string(),
                    data_type: DataType::U32,
                });
                result
            }
            Self::Unknown { .. } => Vec::new(),
        }
    }

    /// Expected number of entries in `ColumnSpec::encodings` for this type.
    ///
    /// - `Struct`: 0 (encodings in FieldSpec).
    /// - `List { inner }`: 1 + inner.
    /// - `Map { key, value }`: 1 + key + value.
    /// - `Nullable { inner }`: 1 + inner.
    /// - `Union { variants }`: 1 (tag) + sum of each variant's encoding count.
    /// - leaf types: `physical_fields().len()`.
    pub fn expected_encodings_len(&self) -> usize {
        match self {
            Self::Struct { .. } => 0,
            Self::List { inner } => 1 + inner.expected_encodings_len(),
            Self::Map { key, value } => {
                1 + key.expected_encodings_len() + value.expected_encodings_len()
            }
            Self::Nullable { inner } => 1 + inner.expected_encodings_len(),
            Self::Union { variants } => {
                1 + variants
                    .iter()
                    .map(|(_, lt)| lt.expected_encodings_len())
                    .sum::<usize>()
            }
            Self::Dictionary { inner } => inner.expected_encodings_len() + 1,
            _ => self.physical_fields().len(),
        }
    }
}
