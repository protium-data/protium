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

    /// Number of pipelines stored directly in a column or field specification.
    /// A struct stores its pipelines in the specifications of its fields.
    pub fn expected_encodings_len(&self) -> usize {
        self.count_slots(Slots::Encodings)
    }

    /// Count all leaves without allocating a vector or building dotted role names.
    pub(in crate::core) fn physical_field_count(&self) -> usize {
        self.count_slots(Slots::PhysicalFields)
    }

    fn count_slots(&self, slots: Slots) -> usize {
        match self {
            Self::Struct { fields } => match slots {
                Slots::Encodings => 0,
                Slots::PhysicalFields => fields
                    .iter()
                    .map(|field| field.logical_type.physical_field_count())
                    .sum(),
            },
            Self::List { inner } | Self::Nullable { inner } | Self::Dictionary { inner } => {
                1 + inner.count_slots(slots)
            }
            Self::Map { key, value } => 1 + key.count_slots(slots) + value.count_slots(slots),
            Self::Union { variants } => {
                1 + variants
                    .iter()
                    .map(|(_, lt)| lt.count_slots(slots))
                    .sum::<usize>()
            }
            Self::Primitive { .. }
            | Self::Bool
            | Self::Date { .. }
            | Self::Datetime { .. }
            | Self::Time { .. }
            | Self::Duration { .. }
            | Self::Uuid => 1,
            Self::Utf8 | Self::Binary | Self::Decimal128 { .. } => 2,
            Self::Decimal256 { .. } => 4,
            Self::Unknown { .. } => 0,
        }
    }
}

#[derive(Clone, Copy)]
enum Slots {
    Encodings,
    PhysicalFields,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FieldSpec, TimeUnit};

    #[test]
    fn counts_match_the_layout_and_respect_struct_encoding_ownership() {
        use LogicalType::*;
        let unit = TimeUnit::Micros;
        let leaves = [
            Primitive {
                data_type: DataType::U64,
            },
            Utf8,
            Binary,
            Bool,
            Uuid,
            Decimal128 {
                precision: 8,
                scale: 2,
            },
            Decimal256 {
                precision: 48,
                scale: 4,
            },
            Date {
                unit: DateUnit::Days,
            },
            Date {
                unit: DateUnit::Millis,
            },
            Datetime {
                unit,
                timezone: None,
            },
            Time { unit },
            Duration { unit },
            Unknown {
                reason: "future type".into(),
            },
        ];
        for leaf in leaves {
            let count = leaf.physical_fields().len();
            assert_eq!(leaf.physical_field_count(), count, "{leaf:?}");
            assert_eq!(leaf.expected_encodings_len(), count, "{leaf:?}");
        }

        let record = Struct {
            fields: vec![
                FieldSpec::utf8("name", vec![], vec![]),
                FieldSpec::primitive("id", DataType::U32, vec![]),
            ],
        };
        let empty = Struct { fields: vec![] };
        assert_eq!(empty.physical_field_count(), 0);
        assert_eq!(record.expected_encodings_len(), 0);
        let nested = Map {
            key: Box::new(Utf8),
            value: Box::new(List {
                inner: Box::new(Nullable {
                    inner: Box::new(Union {
                        variants: vec![
                            ("record".into(), record),
                            (
                                "label".into(),
                                Dictionary {
                                    inner: Box::new(Binary),
                                },
                            ),
                        ],
                    }),
                }),
            }),
        };
        // Map lengths and key, list lengths, presence, tag, dictionary and indices.
        assert_eq!(nested.expected_encodings_len(), 9);
        // The record adds three physical fields with their own encodings.
        assert_eq!(nested.physical_field_count(), 12);
        assert_eq!(
            nested.physical_field_count(),
            nested.physical_fields().len()
        );
    }
}
