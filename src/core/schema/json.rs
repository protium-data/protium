//! Read embedded schemas, including columns written by newer versions.

use serde::Deserialize;
use serde_json::Value;

use super::{CURRENT_SCHEMA_VERSION, ColumnSpec, LogicalType, MAX_NESTED_DEPTH, Schema};
use crate::core::{ProtiumError, Result};

/// Parse the JSON of a schema. It has up to three levels for one of a type, more than
/// `serde_json` allows by default for types with [`MAX_NESTED_DEPTH`] levels.
pub(in crate::core) fn parse_json<'a, T: Deserialize<'a>>(json: &'a [u8]) -> serde_json::Result<T> {
    match serde_json::from_slice(json) {
        // The parser is recursive. Without a limit, a damaged file could use up the stack.
        Err(error) if error.is_syntax() && json_depth(json) <= 4 * MAX_NESTED_DEPTH => {
            let mut parser = serde_json::Deserializer::from_slice(json);
            parser.disable_recursion_limit();
            let value = T::deserialize(&mut parser)?;
            parser.end()?;
            Ok(value)
        }
        result => result,
    }
}

/// How many objects and arrays of `json` are inside of each other at most.
fn json_depth(json: &[u8]) -> usize {
    let (mut depth, mut deepest) = (0usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for byte in json {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'{' | b'[' if !in_string => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b'}' | b']' if !in_string => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

impl Schema {
    /// Serialize this schema to JSON bytes (embedded in the `.protium` header).
    pub fn to_json(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    /// Deserialize a schema from JSON bytes and validate it.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let schema: Schema = parse_json(bytes)?;
        if schema.version != CURRENT_SCHEMA_VERSION {
            return Err(ProtiumError::Format(format!(
                "unsupported schema version {} (this build supports {CURRENT_SCHEMA_VERSION})",
                schema.version
            )));
        }
        schema.validate()?;
        Ok(schema)
    }

    /// Read the schema of a file. Columns that this version does not understand, because a
    /// later one wrote them, get the type [`LogicalType::Unknown`] instead of an error, so
    /// that the others can be read. Decimals may have digits that [`validate`](Self::validate)
    /// refuses.
    pub(crate) fn from_file(json: &[u8]) -> Result<Self> {
        let error = match Self::from_json(json) {
            Ok(schema) => return Ok(schema),
            Err(error) => error,
        };
        let mut rest: Value = parse_json(json)?;
        let columns = rest.get_mut("columns").and_then(Value::as_array_mut);
        let Some(columns) = columns.map(std::mem::take) else {
            return Err(error);
        };
        let read = |column: Value| {
            let name = column.get("name").and_then(Value::as_str);
            let name = name.unwrap_or_default().to_owned();
            let spec = serde_json::from_value::<ColumnSpec>(column).map_err(|e| e.to_string());
            let valid = spec.and_then(|spec| match spec.validate() {
                Ok(()) => Ok(spec),
                Err(ProtiumError::Schema { reason, .. }) => Err(reason),
                Err(e) => Err(e.to_string()),
            });
            valid.unwrap_or_else(|reason| ColumnSpec {
                name,
                logical_type: LogicalType::Unknown { reason },
                encodings: Vec::new(),
            })
        };
        let columns: Vec<_> = columns.into_iter().map(read).collect();
        let mut schema: Schema = serde_json::from_value(rest)?;
        schema.columns = columns;
        // What is wrong is not a column.
        if schema.version != CURRENT_SCHEMA_VERSION {
            return Err(error);
        }
        schema.validate_names()?;
        Ok(schema)
    }
}
