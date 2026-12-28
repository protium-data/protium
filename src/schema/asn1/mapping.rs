//! Map resolved ASN.1 types to logical types and top-level columns.

use crate::schema::encodings::default_encodings;
use crate::{ColumnSpec, DataType, FieldSpec, LogicalType, Result, Schema};

use super::{Node, NodeField, NodeKind, schema_error};

impl Node {
    pub(super) fn logical_type(&self) -> LogicalType {
        match &self.kind {
            NodeKind::Bool | NodeKind::Null => LogicalType::Bool,
            NodeKind::I64 => primitive(DataType::I64),
            NodeKind::U64 => primitive(DataType::U64),
            NodeKind::Real => primitive(DataType::F64),
            NodeKind::Text(_) => LogicalType::Utf8,
            NodeKind::BigInteger | NodeKind::Bytes(_) | NodeKind::Open => LogicalType::Binary,
            NodeKind::Known(known, _) => {
                let mut parts = known.parts();
                match (parts.len(), parts.pop()) {
                    (1, Some((_, only))) => only,
                    (_, last) => LogicalType::Struct {
                        fields: parts
                            .into_iter()
                            .chain(last)
                            .map(|(name, logical_type)| field_spec(name.into(), logical_type))
                            .collect(),
                    },
                }
            }
            // Keep what a later version may put here.
            NodeKind::Struct(fields) if fields.is_empty() => LogicalType::Binary,
            NodeKind::Struct(fields) => LogicalType::Struct {
                fields: fields
                    .iter()
                    .flat_map(NodeField::columns)
                    .map(|(name, logical_type)| field_spec(name, logical_type))
                    .collect(),
            },
            NodeKind::Choice(fields) => LogicalType::Union {
                variants: fields
                    .iter()
                    .map(|field| (field.name.clone(), field.logical_type()))
                    .collect(),
            },
            NodeKind::List(inner) => LogicalType::List {
                inner: Box::new(inner.logical_type()),
            },
        }
    }
}

impl NodeField {
    fn logical_type(&self) -> LogicalType {
        self.optional(self.node.logical_type())
    }

    fn optional(&self, inner: LogicalType) -> LogicalType {
        if self.nullable && !matches!(inner, LogicalType::Nullable { .. }) {
            LogicalType::Nullable {
                inner: Box::new(inner),
            }
        } else {
            inner
        }
    }

    /// The columns for a component of a `SEQUENCE` or `SET`.
    fn columns(&self) -> Vec<(String, LogicalType)> {
        match &self.node.kind {
            NodeKind::Known(known, _) => known
                .parts()
                .into_iter()
                .enumerate()
                .map(|(i, (part, t))| (part_name(&self.name, i, part), self.optional(t)))
                .collect(),
            _ => vec![(self.name.clone(), self.logical_type())],
        }
    }
}

/// The name of a column with a part of a value. Names in ASN.1 have no underscores, so it
/// cannot be that of another component.
pub(super) fn part_name(component: &str, index: usize, part: &str) -> String {
    if index == 0 {
        component.to_string()
    } else {
        format!("{component}_{part}")
    }
}

fn field_spec(name: String, logical_type: LogicalType) -> FieldSpec {
    let encodings = default_encodings(&logical_type);
    FieldSpec::new(name, logical_type, encodings)
}

fn column(name: &str, logical_type: LogicalType) -> ColumnSpec {
    let encodings = default_encodings(&logical_type);
    ColumnSpec::new(name, logical_type, encodings)
}

/// The alternatives of a `CHOICE`, each with the schema of its records alone. Empty for
/// other types.
pub(super) fn alternative_schemas(node: &Node) -> Result<Vec<(String, Schema)>> {
    let NodeKind::Choice(fields) = &node.kind else {
        return Ok(Vec::new());
    };
    fields
        .iter()
        .map(|field| {
            let schema = match &field.node.kind {
                NodeKind::Struct(fields) if !fields.is_empty() => {
                    node_schema(&field.name, &field.node)?
                }
                _ => Schema::new(vec![column(&field.name, field.logical_type())]),
            };
            Ok((field.name.clone(), schema))
        })
        .collect()
}

/// See [`Asn1Modules::schema`].
pub(super) fn node_schema(type_name: &str, node: &Node) -> Result<Schema> {
    let columns = match &node.kind {
        NodeKind::Struct(fields) if fields.is_empty() => {
            return Err(schema_error(type_name, "the type has no components"));
        }
        NodeKind::Struct(fields) => fields
            .iter()
            .flat_map(NodeField::columns)
            .map(|(name, logical_type)| column(&name, logical_type))
            .collect(),
        NodeKind::Choice(_) => {
            let name = type_name.rsplit('.').next().unwrap_or(type_name);
            vec![column(name, node.logical_type())]
        }
        _ => {
            return Err(schema_error(
                type_name,
                "only a SEQUENCE, SET or CHOICE can become a schema",
            ));
        }
    };
    let schema = Schema::new(columns);
    schema.validate()?;
    Ok(schema)
}

fn primitive(data_type: DataType) -> LogicalType {
    LogicalType::Primitive { data_type }
}
