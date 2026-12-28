//! Avro schema names and their Protium types.

use std::collections::{HashMap, HashSet};

use crate::schema::{encodings::default_encodings, record_type};
use crate::{
    ColumnSpec, DataType, DateUnit, FieldSpec, LogicalType, MAX_NESTED_DEPTH, ProtiumError, Result,
    Schema, TimeUnit,
};

/// Convert an Avro `.avsc` top-level **record** to a Protium [`Schema`].
///
/// Each field of the top-level Avro record becomes a top-level [`ColumnSpec`]
/// in the resulting `Schema`. Nested Avro records become
/// [`LogicalType::Struct`] values inside their parent column's type.
///
/// Every column gets the [default encodings](crate::schema::encodings::default_encodings)
/// of its type.
///
/// # Errors
///
/// Returns [`ProtiumError::Schema`] if:
/// * The input is not valid JSON.
/// * The top-level type is not an Avro `record`.
/// * Any nested type-conversion fails (unknown type name, nested union,
///   depth exceeded, etc.).
pub fn avsc_to_schema(avsc: &str) -> Result<Schema> {
    let v: serde_json::Value = serde_json::from_str(avsc).map_err(|e| ProtiumError::Schema {
        column: "<root>".into(),
        reason: format!("invalid Avro .avsc JSON: {e}"),
    })?;
    let mut ctx = ParseContext::default();
    let columns = parse_record_as_columns(&v, &mut ctx, 0)?;
    let schema = Schema::new(columns);
    // validate() catches encoding-count mismatches and depth cap — fail fast.
    schema.validate()?;
    Ok(schema)
}

/// Convert any Avro `.avsc` type expression to a Protium [`LogicalType`].
///
/// Unlike [`avsc_to_schema`], this accepts any Avro type as the root (not
/// just records). Records produce [`LogicalType::Struct`].
///
/// This function is primarily useful for unit testing individual type
/// conversions or for embedding Avro sub-schemas into a larger
/// hand-crafted `Schema`.
///
/// # Errors
///
/// Same conditions as [`avsc_to_schema`], except the top-level type is not
/// required to be a `record`.
pub fn avsc_to_logical_type(avsc: &str) -> Result<LogicalType> {
    let v: serde_json::Value = serde_json::from_str(avsc).map_err(|e| ProtiumError::Schema {
        column: "<root>".into(),
        reason: format!("invalid Avro .avsc JSON: {e}"),
    })?;
    let mut ctx = ParseContext::default();
    parse_avro_type(&v, &mut ctx, 0)
}

// ---------------------------------------------------------------------------
// Internal parsing context
// ---------------------------------------------------------------------------

/// State threaded through the recursive Avro type parser.
#[derive(Default)]
struct ParseContext {
    /// Named Avro types (record, enum, fixed) seen so far, keyed by full name.
    /// Populated as types are encountered (inline definition before reference).
    named_types: HashMap<String, serde_json::Map<String, serde_json::Value>>,
    /// Full names currently being resolved — used to detect recursive schemas.
    resolving: HashSet<String>,
    /// The namespace of the record around the current type, empty without one. Names without
    /// a dot belong to it.
    namespace: String,
}

impl ParseContext {
    /// Remember a named type for references to it, and return its namespace.
    fn define(&mut self, obj: &serde_json::Map<String, serde_json::Value>) -> String {
        let text = |key| obj.get(key).and_then(|v| v.as_str());
        let outer = self.namespace.as_str();
        let Some(name) = text("name") else {
            return outer.to_string();
        };
        let (namespace, name) = match name.rsplit_once('.') {
            Some(parts) => parts,
            None => (text("namespace").unwrap_or(outer), name),
        };
        let namespace = namespace.to_string();
        let mut definition = obj.clone();
        // A reference can be in another namespace.
        definition.insert("namespace".into(), namespace.as_str().into());
        self.named_types
            .insert(full_name(&namespace, name), definition);
        namespace
    }

    /// The full name and the definition of the type that `name` refers to.
    fn find(&self, name: &str) -> Option<(&String, &serde_json::Map<String, serde_json::Value>)> {
        let types = &self.named_types;
        let nearby = types.get_key_value(&full_name(&self.namespace, name));
        let nearby = nearby.filter(|_| !name.contains('.'));
        nearby.or_else(|| types.get_key_value(name))
    }
}

fn full_name(namespace: &str, name: &str) -> String {
    match namespace {
        "" => name.to_string(),
        namespace => format!("{namespace}.{name}"),
    }
}

// ---------------------------------------------------------------------------
// Top-level record → Vec<ColumnSpec>
// ---------------------------------------------------------------------------

/// Parse an Avro record JSON value and return its fields as [`ColumnSpec`]s.
///
/// Each field becomes one top-level column; the field's type is recursively
/// converted.
fn parse_record_as_columns(
    v: &serde_json::Value,
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<Vec<ColumnSpec>> {
    let obj = v.as_object().ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "avsc_to_schema requires a JSON object at the top level".into(),
    })?;

    let type_str =
        obj.get("type")
            .and_then(|t| t.as_str())
            .ok_or_else(|| ProtiumError::Schema {
                column: "<root>".into(),
                reason: "top-level Avro object must have a string \"type\" field".into(),
            })?;

    if type_str != "record" {
        return Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: format!("avsc_to_schema requires a top-level Avro record, got \"{type_str}\""),
        });
    }

    // Register this record's name before parsing its fields so that later
    // fields in the same record can reference it (though self-recursive
    // references are still rejected via `ctx.resolving`).
    ctx.namespace = ctx.define(obj);

    let fields_val = obj.get("fields").ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro record missing required \"fields\" array".into(),
    })?;

    let fields_arr = fields_val.as_array().ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro record \"fields\" must be a JSON array".into(),
    })?;

    let mut columns = Vec::with_capacity(fields_arr.len());
    for field_val in fields_arr {
        let (name, lt) = parse_avro_field(field_val, ctx, depth)?;
        let encodings = default_encodings(&lt);
        columns.push(ColumnSpec::new(name, lt, encodings));
    }
    Ok(columns)
}

// ---------------------------------------------------------------------------
// Field parsing
// ---------------------------------------------------------------------------

/// Parse one Avro field object and return `(field_name, LogicalType)`.
fn parse_avro_field(
    v: &serde_json::Value,
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<(String, LogicalType)> {
    let obj = v.as_object().ok_or_else(|| ProtiumError::Schema {
        column: "<field>".into(),
        reason: "Avro field must be a JSON object".into(),
    })?;

    let name = obj
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or_else(|| ProtiumError::Schema {
            column: "<field>".into(),
            reason: "Avro field missing required \"name\" string".into(),
        })?
        .to_string();

    let type_val = obj.get("type").ok_or_else(|| ProtiumError::Schema {
        column: name.clone(),
        reason: "Avro field missing required \"type\"".into(),
    })?;

    let lt = parse_avro_type(type_val, ctx, depth).map_err(|e| {
        // Annotate schema errors with the field name for better diagnostics.
        match e {
            ProtiumError::Schema { column, reason }
                if column == "<root>" || column == "<union>" || column == "<field>" =>
            {
                ProtiumError::Schema {
                    column: name.clone(),
                    reason,
                }
            }
            other => other,
        }
    })?;

    Ok((name, lt))
}

// ---------------------------------------------------------------------------
// Core recursive type parser
// ---------------------------------------------------------------------------

/// Parse any Avro type expression: a string (primitive / named ref), an object
/// (complex type), or a JSON array (union).
///
/// Depth enforcement is delegated to the container-type parsers
/// (`parse_record_type`, `parse_array_type`, `parse_map_type`) which check
/// `depth >= MAX_NESTED_DEPTH` before recursing. No separate top-level guard
/// is needed here.
fn parse_avro_type(
    v: &serde_json::Value,
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<LogicalType> {
    match v {
        serde_json::Value::String(s) => parse_type_string(s, ctx, depth),
        serde_json::Value::Object(obj) => parse_type_object(obj, ctx, depth),
        serde_json::Value::Array(arr) => parse_union(arr, ctx, depth),
        other => Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: format!("unexpected JSON value for Avro type: {other}"),
        }),
    }
}

/// Handle a string-form Avro type: primitive keyword or named-type reference.
fn parse_type_string(s: &str, ctx: &mut ParseContext, depth: usize) -> Result<LogicalType> {
    match s {
        "null" => Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: "Avro \"null\" type is only valid inside a union".into(),
        }),
        "boolean" => Ok(LogicalType::Bool),
        "int" => Ok(LogicalType::Primitive {
            data_type: DataType::I32,
        }),
        "long" => Ok(LogicalType::Primitive {
            data_type: DataType::I64,
        }),
        "float" => Ok(LogicalType::Primitive {
            data_type: DataType::F32,
        }),
        "double" => Ok(LogicalType::Primitive {
            data_type: DataType::F64,
        }),
        "bytes" => Ok(LogicalType::Binary),
        "string" => Ok(LogicalType::Utf8),
        // Named-type reference: look up in the registry.
        name => {
            let (full_name, definition) = ctx.find(name).ok_or_else(|| ProtiumError::Schema {
                column: name.to_string(),
                reason: format!(
                    "unknown Avro named type \"{name}\"; \
                     define the type before referencing it"
                ),
            })?;
            let (full_name, definition) = (full_name.clone(), definition.clone());
            if !ctx.resolving.insert(full_name.clone()) {
                return Err(ProtiumError::Schema {
                    column: name.to_string(),
                    reason: format!(
                        "recursive Avro schema: type \"{name}\" references itself; \
                         flatten the schema before conversion"
                    ),
                });
            }
            let result = parse_type_object(&definition, ctx, depth);
            ctx.resolving.remove(&full_name);
            result
        }
    }
}

/// Handle an object-form Avro type `{"type": "...", ...}`, dispatching on
/// the `type` field and applying any `logicalType` override.
fn parse_type_object(
    obj: &serde_json::Map<String, serde_json::Value>,
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<LogicalType> {
    let type_str = match obj.get("type") {
        Some(serde_json::Value::String(type_str)) => type_str,
        // The Avro library gives a `duration` as a type inside of a type.
        Some(inside @ serde_json::Value::Object(_)) => return parse_avro_type(inside, ctx, depth),
        _ => {
            return Err(ProtiumError::Schema {
                column: "<root>".into(),
                reason: "Avro type object missing string \"type\" field".into(),
            });
        }
    };

    let logical_type = obj.get("logicalType").and_then(|lt| lt.as_str());

    match type_str.as_str() {
        "null" => Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: "Avro \"null\" type is only valid inside a union".into(),
        }),
        "boolean" => Ok(LogicalType::Bool),
        "int" => match logical_type {
            Some("date") => Ok(LogicalType::Date {
                unit: DateUnit::Days,
            }),
            Some("time-millis") => Ok(LogicalType::Time {
                unit: TimeUnit::Millis,
            }),
            _ => Ok(LogicalType::Primitive {
                data_type: DataType::I32,
            }),
        },
        "long" => {
            // A `timestamp` is a point in time, a `local-timestamp` the time on a local clock.
            let datetime = |unit, timezone: Option<&str>| LogicalType::Datetime {
                unit,
                timezone: timezone.map(str::to_owned),
            };
            Ok(match logical_type {
                Some("timestamp-millis") => datetime(TimeUnit::Millis, Some("UTC")),
                Some("timestamp-micros") => datetime(TimeUnit::Micros, Some("UTC")),
                Some("timestamp-nanos") => datetime(TimeUnit::Nanos, Some("UTC")),
                Some("local-timestamp-millis") => datetime(TimeUnit::Millis, None),
                Some("local-timestamp-micros") => datetime(TimeUnit::Micros, None),
                Some("local-timestamp-nanos") => datetime(TimeUnit::Nanos, None),
                Some("time-micros") => LogicalType::Time {
                    unit: TimeUnit::Micros,
                },
                _ => LogicalType::Primitive {
                    data_type: DataType::I64,
                },
            })
        }
        "float" => Ok(LogicalType::Primitive {
            data_type: DataType::F32,
        }),
        "double" => Ok(LogicalType::Primitive {
            data_type: DataType::F64,
        }),
        "bytes" => match logical_type {
            Some("decimal") => {
                let precision = obj.get("precision").and_then(|v| v.as_u64()).unwrap_or(38);
                let scale = obj.get("scale").and_then(|v| v.as_u64()).unwrap_or(0);
                Ok(decimal_type(precision, scale))
            }
            _ => Ok(LogicalType::Binary),
        },
        "string" => match logical_type {
            Some("uuid") => Ok(LogicalType::Uuid),
            _ => Ok(LogicalType::Utf8),
        },
        "record" => parse_record_type(obj, ctx, depth),
        "enum" => parse_enum_type(obj, ctx),
        "array" => parse_array_type(obj, ctx, depth),
        "map" => parse_map_type(obj, ctx, depth),
        "fixed" => parse_fixed_type(obj, ctx, logical_type),
        "error" => Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: "Avro \"error\" type is not supported; use \"record\" instead".into(),
        }),
        other => Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: format!("unknown Avro type \"{other}\""),
        }),
    }
}

// ---------------------------------------------------------------------------
// Complex type parsers
// ---------------------------------------------------------------------------

/// Parse an Avro `record` → [`LogicalType::Struct`], or a map of texts if it has no fields.
fn parse_record_type(
    obj: &serde_json::Map<String, serde_json::Value>,
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<LogicalType> {
    if depth >= MAX_NESTED_DEPTH {
        return Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: format!("Avro schema nesting exceeds the maximum depth of {MAX_NESTED_DEPTH}"),
        });
    }

    // Register this record under its name so later fields can reference it.
    let namespace = ctx.define(obj);
    let outer = std::mem::replace(&mut ctx.namespace, namespace);

    let fields_val = obj.get("fields").ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro record missing required \"fields\" array".into(),
    })?;

    let fields_arr = fields_val.as_array().ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro record \"fields\" must be a JSON array".into(),
    })?;

    let mut field_specs = Vec::with_capacity(fields_arr.len());
    for field_val in fields_arr {
        let (name, lt) = parse_avro_field(field_val, ctx, depth + 1)?;
        let encodings = default_encodings(&lt);
        field_specs.push(FieldSpec::new(name, lt, encodings));
    }
    ctx.namespace = outer;

    Ok(record_type(field_specs))
}

/// Parse an Avro `enum` → [`LogicalType::Dictionary`]`{ inner: Utf8 }`.
///
/// The enum's `symbols` array defines the dictionary entries.
fn parse_enum_type(
    obj: &serde_json::Map<String, serde_json::Value>,
    ctx: &mut ParseContext,
) -> Result<LogicalType> {
    // Validate the symbols field exists and is an array.
    let symbols_val = obj.get("symbols").ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro enum missing required \"symbols\" array".into(),
    })?;
    symbols_val.as_array().ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro enum \"symbols\" must be a JSON array".into(),
    })?;

    // Register this enum under its name for later references.
    ctx.define(obj);

    Ok(LogicalType::Dictionary {
        inner: Box::new(LogicalType::Utf8),
    })
}

/// Parse an Avro `array` → [`LogicalType::List`].
fn parse_array_type(
    obj: &serde_json::Map<String, serde_json::Value>,
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<LogicalType> {
    if depth >= MAX_NESTED_DEPTH {
        return Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: format!("Avro schema nesting exceeds the maximum depth of {MAX_NESTED_DEPTH}"),
        });
    }

    let items = obj.get("items").ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro array missing required \"items\" field".into(),
    })?;

    let inner = parse_avro_type(items, ctx, depth + 1)?;
    Ok(LogicalType::List {
        inner: Box::new(inner),
    })
}

/// Parse an Avro `map` → [`LogicalType::Map`] with [`LogicalType::Utf8`] key.
///
/// Avro maps are always string-keyed per the Avro specification.
fn parse_map_type(
    obj: &serde_json::Map<String, serde_json::Value>,
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<LogicalType> {
    if depth >= MAX_NESTED_DEPTH {
        return Err(ProtiumError::Schema {
            column: "<root>".into(),
            reason: format!("Avro schema nesting exceeds the maximum depth of {MAX_NESTED_DEPTH}"),
        });
    }

    let values_val = obj.get("values").ok_or_else(|| ProtiumError::Schema {
        column: "<root>".into(),
        reason: "Avro map missing required \"values\" field".into(),
    })?;

    let value_lt = parse_avro_type(values_val, ctx, depth + 1)?;
    Ok(LogicalType::Map {
        key: Box::new(LogicalType::Utf8),
        value: Box::new(value_lt),
    })
}

/// Parse an Avro `fixed` → [`LogicalType::Binary`], or the type of a decimal or UUID.
///
/// The fixed size is validated but not stored in the `LogicalType` since there
/// is no `Binary(size)` variant.
fn parse_fixed_type(
    obj: &serde_json::Map<String, serde_json::Value>,
    ctx: &mut ParseContext,
    logical_type: Option<&str>,
) -> Result<LogicalType> {
    // size is required by the Avro spec.
    obj.get("size")
        .and_then(|s| s.as_u64())
        .ok_or_else(|| ProtiumError::Schema {
            column: "<root>".into(),
            reason: "Avro fixed missing required integer \"size\" field".into(),
        })?;

    // Register this fixed type under its name.
    ctx.define(obj);

    if logical_type == Some("uuid") {
        return Ok(LogicalType::Uuid);
    }
    // Avro `decimal` logicalType on `fixed` → a decimal when precision is present.
    if matches!(logical_type, Some("decimal"))
        && let Some(precision) = obj.get("precision").and_then(|v| v.as_u64())
    {
        let scale = obj.get("scale").and_then(|v| v.as_u64()).unwrap_or(0);
        return Ok(decimal_type(precision, scale));
    }

    Ok(LogicalType::Binary)
}

// ---------------------------------------------------------------------------
// Union parser
// ---------------------------------------------------------------------------

/// The type for decimals with `precision` digits, `Binary` if there is none. Avro demands
/// it also for a scale that is not possible.
fn decimal_type(precision: u64, scale: u64) -> LogicalType {
    match (u8::try_from(precision), u8::try_from(scale)) {
        (Ok(precision @ 1..=38), Ok(scale)) if scale <= precision => {
            LogicalType::Decimal128 { precision, scale }
        }
        (Ok(precision @ 39..=76), Ok(scale)) if scale <= precision => {
            LogicalType::Decimal256 { precision, scale }
        }
        _ => LogicalType::Binary,
    }
}

/// Parse an Avro union (JSON array of type expressions).
///
/// Canonicalization rules:
/// * `["null"]` — rejected (no usable type).
/// * `[T]` (single non-null) — unwrap: return `parse(T)`.
/// * `["null", T]` / `[T, "null"]` — canonicalize to `Nullable { inner: T }`.
/// * `["null", A, B, …]` (null + multiple non-null) — produce
///   `Nullable { inner: Union { variants } }` where variants come from the
///   non-null entries.
/// * `[A, B, …]` (all non-null) — produce `Union { variants }`.
///
/// Nested unions (a union as an element of another union) are rejected per
/// the Avro specification.
///
/// Variant names follow the rules documented in [`avro_variant_name`].
fn parse_union(
    arr: &[serde_json::Value],
    ctx: &mut ParseContext,
    depth: usize,
) -> Result<LogicalType> {
    // Reject union-inside-union (Avro spec §Union).
    for item in arr {
        if item.is_array() {
            return Err(ProtiumError::Schema {
                column: "<union>".into(),
                reason: "nested Avro unions are not permitted per the Avro specification".into(),
            });
        }
    }

    if arr.is_empty() {
        return Err(ProtiumError::Schema {
            column: "<union>".into(),
            reason: "Avro union must contain at least one type".into(),
        });
    }

    // Single-element union.
    if arr.len() == 1 {
        if arr[0].as_str() == Some("null") {
            return Err(ProtiumError::Schema {
                column: "<union>".into(),
                reason: "a union of only \"null\" has no usable Protium representation".into(),
            });
        }
        return parse_avro_type(&arr[0], ctx, depth);
    }

    // Separate null branches from non-null branches (preserving order of
    // non-null items for deterministic variant naming).
    let has_null = arr.iter().any(|v| v.as_str() == Some("null"));
    let non_null: Vec<&serde_json::Value> =
        arr.iter().filter(|v| v.as_str() != Some("null")).collect();

    // ["null", T] or [T, "null"] → Nullable(T).
    if has_null && non_null.len() == 1 {
        let inner = parse_avro_type(non_null[0], ctx, depth)?;
        return Ok(LogicalType::Nullable {
            inner: Box::new(inner),
        });
    }

    // Multiple non-null variants → Union (possibly wrapped in Nullable).
    let mut variants: Vec<(String, LogicalType)> = Vec::with_capacity(non_null.len());
    for item in &non_null {
        let name = avro_variant_name(item, ctx);
        let lt = parse_avro_type(item, ctx, depth)?;
        variants.push((name, lt));
    }

    let union_lt = LogicalType::Union { variants };

    if has_null {
        // ["null", A, B, …]: outer Nullable carries the null branch.
        Ok(LogicalType::Nullable {
            inner: Box::new(union_lt),
        })
    } else {
        Ok(union_lt)
    }
}

/// Derive a stable variant name for an Avro type appearing in a union.
///
/// Naming rule (in priority order):
/// 1. Named types (record, enum, fixed), also references to them: use the type's `name` field.
/// 2. Primitive string keywords (`"int"`, `"string"`, etc.): use the keyword.
/// 3. Complex types without a `name` field: use the `type` keyword
///    (`"array"`, `"map"`).
/// 4. Fallback: `"unknown"`.
///
/// These names become **wire-format-frozen** variant identifiers in the
/// resulting Protium `Union` schema. Changing them produces an incompatible
/// schema (per `Union` semantics).
fn avro_variant_name(v: &serde_json::Value, ctx: &ParseContext) -> String {
    let obj = match v {
        serde_json::Value::String(s) => match ctx.find(s) {
            Some((_, definition)) => definition,
            None => return s.clone(),
        },
        serde_json::Value::Object(obj) => obj,
        _ => return "unknown".to_string(),
    };
    // Named type: use its declared name.
    if let Some(name) = obj.get("name").and_then(|n| n.as_str()) {
        return name.to_string();
    }
    match obj.get("type") {
        // Unnamed complex type: use the type keyword.
        Some(serde_json::Value::String(type_kw)) => type_kw.clone(),
        Some(inside @ serde_json::Value::Object(_)) => avro_variant_name(inside, ctx),
        _ => "unknown".to_string(),
    }
}
