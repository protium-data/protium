//! Build and check the pipeline of each physical field in schema order.

use super::{ColumnSpec, LogicalType, Schema};
use crate::core::{CoderRegistry, CoderSpec, DataType, Pipeline, ProtiumError, Result};

impl Schema {
    /// Build the physical [`Pipeline`]s for a single column using `registry`.
    ///
    /// Returns an error if the column is not in the schema or if any coder
    /// in the column's encodings list is unregistered or misconfigured.
    pub fn resolve_column(&self, name: &str, registry: &CoderRegistry) -> Result<Vec<Pipeline>> {
        let spec = self.column(name).ok_or_else(|| ProtiumError::Schema {
            column: name.into(),
            reason: "column not found".into(),
        })?;
        build_physical_pipelines(spec, registry)
    }

    /// Build physical [`Pipeline`]s for every column. Returns one
    /// `Vec<Pipeline>` per column, in schema order.
    pub fn resolve_all(&self, registry: &CoderRegistry) -> Result<Vec<Vec<Pipeline>>> {
        self.columns
            .iter()
            .map(|spec| build_physical_pipelines(spec, registry))
            .collect()
    }
}

/// Build the physical [`Pipeline`]s for a column.
pub(in crate::core) fn build_physical_pipelines(
    spec: &ColumnSpec,
    registry: &CoderRegistry,
) -> Result<Vec<Pipeline>> {
    build_pipelines_for_type(&spec.logical_type, &spec.encodings, &spec.name, registry)
}

fn build_pipelines_for_type(
    lt: &LogicalType,
    encodings: &[Vec<CoderSpec>],
    column_name: &str,
    registry: &CoderRegistry,
) -> Result<Vec<Pipeline>> {
    match lt {
        LogicalType::Unknown { reason } => Err(ProtiumError::Schema {
            column: column_name.into(),
            reason: reason.clone(),
        }),
        LogicalType::Struct { fields } => {
            let mut result = Vec::new();
            for field_spec in fields {
                result.extend(build_pipelines_for_type(
                    &field_spec.logical_type,
                    &field_spec.encodings,
                    column_name,
                    registry,
                )?);
            }
            Ok(result)
        }
        LogicalType::List { inner } => {
            if encodings.is_empty() {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "List requires at least one encoding vector (for lengths)".into(),
                });
            }
            let mut result = vec![build_single_pipeline(
                DataType::U32,
                &encodings[0],
                column_name,
                registry,
            )?];
            result.extend(build_pipelines_for_type(
                inner,
                &encodings[1..],
                column_name,
                registry,
            )?);
            Ok(result)
        }
        LogicalType::Map { key, value } => {
            if encodings.is_empty() {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "Map requires at least one encoding vector (for lengths)".into(),
                });
            }
            let key_enc_len = key.expected_encodings_len();
            let mut result = vec![build_single_pipeline(
                DataType::U32,
                &encodings[0],
                column_name,
                registry,
            )?];
            result.extend(build_pipelines_for_type(
                key,
                &encodings[1..1 + key_enc_len],
                column_name,
                registry,
            )?);
            result.extend(build_pipelines_for_type(
                value,
                &encodings[1 + key_enc_len..],
                column_name,
                registry,
            )?);
            Ok(result)
        }
        LogicalType::Nullable { inner } => {
            if encodings.is_empty() {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "Nullable requires at least one encoding vector (for present bitmap)"
                        .into(),
                });
            }
            let mut result = vec![build_single_pipeline(
                DataType::U8,
                &encodings[0],
                column_name,
                registry,
            )?];
            result.extend(build_pipelines_for_type(
                inner,
                &encodings[1..],
                column_name,
                registry,
            )?);
            Ok(result)
        }
        LogicalType::Union { variants } => {
            if encodings.is_empty() {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "Union requires at least one encoding vector (for tag)".into(),
                });
            }
            let mut result = vec![build_single_pipeline(
                DataType::U8,
                &encodings[0],
                column_name,
                registry,
            )?];
            let mut offset = 1usize;
            for (_, v_lt) in variants {
                let v_enc_len = v_lt.expected_encodings_len();
                result.extend(build_pipelines_for_type(
                    v_lt,
                    &encodings[offset..offset + v_enc_len],
                    column_name,
                    registry,
                )?);
                offset += v_enc_len;
            }
            Ok(result)
        }
        LogicalType::Dictionary { inner } => {
            let inner_enc_len = inner.expected_encodings_len();
            if encodings.len() < inner_enc_len + 1 {
                return Err(ProtiumError::Schema {
                    column: column_name.into(),
                    reason: format!(
                        "Dictionary requires {} encoding vectors (inner) + 1 (indices), got {}",
                        inner_enc_len,
                        encodings.len()
                    ),
                });
            }
            let mut result = build_pipelines_for_type(
                inner,
                &encodings[..inner_enc_len],
                column_name,
                registry,
            )?;
            result.push(build_single_pipeline(
                DataType::U32,
                &encodings[inner_enc_len],
                column_name,
                registry,
            )?);
            Ok(result)
        }
        _ => {
            let fields = lt.physical_fields();
            fields
                .iter()
                .zip(encodings.iter())
                .map(|(field, coders)| {
                    build_single_pipeline(field.data_type, coders, column_name, registry).map_err(
                        |e| match e {
                            ProtiumError::Schema { reason, .. } => ProtiumError::Schema {
                                column: column_name.into(),
                                reason: format!("physical field '{}': {reason}", field.role),
                            },
                            other => other,
                        },
                    )
                })
                .collect()
        }
    }
}

pub(in crate::core) fn build_single_pipeline(
    input_type: DataType,
    coders: &[CoderSpec],
    column_name: &str,
    registry: &CoderRegistry,
) -> Result<Pipeline> {
    let mut stages = Vec::with_capacity(coders.len());
    let mut current_type = input_type;
    for coder_spec in coders {
        let stage = registry
            .build(coder_spec, current_type)
            .map_err(|e| ProtiumError::Schema {
                column: column_name.into(),
                reason: e.to_string(),
            })?;
        current_type = stage.produced_output_type();
        stages.push(stage);
    }
    Pipeline::new(input_type, stages).map_err(|e| ProtiumError::Schema {
        column: column_name.into(),
        reason: e.to_string(),
    })
}
