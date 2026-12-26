//! Avro `.avsc` → Protium [`crate::Schema`] converter.
//!
//! # Overview
//!
//! Parses an Avro schema specification (in JSON form, as produced by the Avro
//! IDL compiler or written by hand) and converts it to a Protium [`crate::Schema`] or
//! [`crate::LogicalType`].
//!
//! # Entry points
//!
//! * [`avsc_to_schema`] — convert a top-level Avro **record** to a Protium
//!   `Schema`. Each record field becomes a top-level [`crate::ColumnSpec`].
//! * [`avsc_to_logical_type`] — convert any Avro type expression to a
//!   [`crate::LogicalType`]. Useful when embedding the type inside a larger schema.
//!
//! # Avro → Protium type mapping
//!
//! | Avro type | Protium `LogicalType` |
//! |---|---|
//! | `boolean` | `Bool` |
//! | `int` | `Primitive(I32)` |
//! | `long` | `Primitive(I64)` |
//! | `float` | `Primitive(F32)` |
//! | `double` | `Primitive(F64)` |
//! | `bytes` | `Binary` |
//! | `string` | `Utf8` |
//! | `record` | `Struct { fields }`; a `Map` of texts if it has no fields |
//! | `array` | `List { inner }` |
//! | `map` | `Map { key: Utf8, value }` (Avro maps are always string-keyed) |
//! | `["null", T]` or `[T, "null"]` | `Nullable { inner: T }` |
//! | `[T]` (single element) | `T` (union wrapper stripped) |
//! | `[A, B, ...]` (no null, multiple) | `Union { variants }` |
//! | `["null", A, B, ...]` (null + multiple) | `Nullable { inner: Union { variants } }` |
//! | `enum` | `Dictionary { inner: Utf8 }` |
//! | `fixed` | `Binary` |
//!
//! # Avro logical types
//!
//! | Avro logicalType | Base Avro type | Protium `LogicalType` |
//! |---|---|---|
//! | `date` | `int` | `Date { Days }` |
//! | `time-millis` | `int` | `Time { Millis }` |
//! | `time-micros` | `long` | `Time { Micros }` |
//! | `timestamp-millis`, `-micros`, `-nanos` | `long` | `Datetime` in this unit, in UTC |
//! | `local-timestamp-millis`, `-micros`, `-nanos` | `long` | `Datetime` in this unit, without a time zone |
//! | `decimal` | `bytes` / `fixed` | `Decimal128`; `Decimal256` with more than 38 digits; `Binary` with more than 76 |
//! | `uuid` | `string` / `fixed` | `Uuid` |
//! | `duration` | `fixed` | `Binary` (12 bytes) |
//!
//! # Union variant naming
//!
//! For multi-variant non-null unions, variant names are derived as follows:
//! 1. A named Avro type (record, enum, fixed) uses its `name` field.
//! 2. A primitive type string uses the keyword itself (`"int"`, `"string"`, …).
//! 3. An `array` or `map` complex type uses `"array"` or `"map"`.
//! 4. A type with no identifiable name falls back to `"unknown"`.
//!
//! Variant names become wire-format-frozen in the resulting Protium schema (per
//! `Union` semantics).
//!
//! # Limitations
//!
//! * **Recursive schemas** (a record referencing itself, directly or
//!   transitively) are detected and rejected. Flatten the schema before
//!   conversion.
//! * **Avro `error` type** and **protocol definitions** are rejected; use
//!   `record` instead.
//! * **Nested unions** (union-inside-union) are rejected per the Avro spec.
//! * Named-type **forward references** (reference before definition) are not
//!   supported.
//! * The top-level input to [`avsc_to_schema`] must be a `record`.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::{
    BytesColumn, ColumnData, ColumnSpec, DataType, DateUnit, FieldSpec, LogicalColumn, LogicalType,
    MAX_NESTED_DEPTH, ProtiumError, Result, Schema, StringColumn, TimeUnit,
};

use super::encodings::default_encodings;
use super::record_type;
use super::row_view::RowView;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Avro Object Container File reader / writer
// ---------------------------------------------------------------------------

/// Read an Avro Object Container Format (`.avro`) file.
///
/// Returns the Protium [`Schema`] inferred from the file's embedded Avro schema,
/// and a [`HashMap`] of column name → [`LogicalColumn`] with the data for all
/// rows.
///
/// The tables in the [module documentation](self) say which type becomes which.
///
/// # Errors
///
/// Returns [`ProtiumError::Format`] if the file cannot be read, the embedded
/// schema cannot be converted, or any record value fails type conversion.
pub fn read_avro_data<P: AsRef<Path>>(path: P) -> Result<(Schema, HashMap<String, LogicalColumn>)> {
    use apache_avro::Reader;
    use std::fs::File;

    let path = path.as_ref();
    let file = File::open(path).map_err(|e| {
        ProtiumError::Format(format!("cannot open Avro file '{}': {e}", path.display()))
    })?;

    let reader = Reader::new(file).map_err(|e| {
        ProtiumError::Format(format!(
            "cannot open Avro reader for '{}': {e}",
            path.display()
        ))
    })?;

    // Extract the writer schema embedded in the OCF header and convert it to a
    // Protium schema via the existing avsc parser.
    let avro_schema = reader.writer_schema().clone();
    let schema_json = avro_schema_to_json(&avro_schema);
    let protium_schema = avsc_to_schema(&schema_json)?;

    // Accumulate all records.
    let mut all_rows: Vec<apache_avro::types::Value> = Vec::new();
    for result in reader {
        let value =
            result.map_err(|e| ProtiumError::Format(format!("error reading Avro record: {e}")))?;
        all_rows.push(value);
    }

    let columns = avro_rows_to_columns(&all_rows, &protium_schema, &avro_schema)?;
    Ok((protium_schema, columns))
}

/// The Protium schema of an Avro Object Container Format (`.avro`) file, from its header.
///
/// # Errors
///
/// Returns [`ProtiumError::Format`] if the file cannot be read or has a type that Protium
/// does not support.
pub fn read_avro_schema<P: AsRef<Path>>(path: P) -> Result<Schema> {
    let path = path.as_ref();
    let error =
        |e: &dyn std::fmt::Display| ProtiumError::Format(format!("'{}': {e}", path.display()));
    let file = std::fs::File::open(path).map_err(|e| error(&e))?;
    let reader = apache_avro::Reader::new(file).map_err(|e| error(&e))?;
    avsc_to_schema(&avro_schema_to_json(reader.writer_schema()))
}

/// Read an Avro Object Container Format (`.avro`) file in chunks.
///
/// Calls `on_chunk` with the columns of up to `chunk_rows` records at a time, so that only
/// these are in memory and not the whole file. Returns the schema of the file, which
/// [`read_avro_schema`] gives before any records are read.
///
/// # Errors
///
/// Returns [`ProtiumError::Format`] on any I/O, schema-parse, or type-
/// conversion error.
pub fn read_avro_data_chunked<P, F>(path: P, chunk_rows: usize, mut on_chunk: F) -> Result<Schema>
where
    P: AsRef<Path>,
    F: FnMut(HashMap<String, LogicalColumn>) -> Result<()>,
{
    use apache_avro::Reader;
    use std::fs::File;

    let path = path.as_ref();
    let file = File::open(path).map_err(|e| {
        ProtiumError::Format(format!("cannot open Avro file '{}': {e}", path.display()))
    })?;

    let reader = Reader::new(file).map_err(|e| {
        ProtiumError::Format(format!(
            "cannot open Avro reader for '{}': {e}",
            path.display()
        ))
    })?;

    let avro_schema = reader.writer_schema().clone();
    let schema_json = avro_schema_to_json(&avro_schema);
    let protium_schema = avsc_to_schema(&schema_json)?;

    let mut chunk: Vec<apache_avro::types::Value> = Vec::with_capacity(chunk_rows);
    for result in reader {
        let value =
            result.map_err(|e| ProtiumError::Format(format!("error reading Avro record: {e}")))?;
        chunk.push(value);
        if chunk.len() == chunk_rows {
            let columns = avro_rows_to_columns(&chunk, &protium_schema, &avro_schema)?;
            on_chunk(columns)?;
            chunk = Vec::with_capacity(chunk_rows);
        }
    }
    // Flush final partial chunk.
    if !chunk.is_empty() {
        let columns = avro_rows_to_columns(&chunk, &protium_schema, &avro_schema)?;
        on_chunk(columns)?;
    }

    Ok(protium_schema)
}

/// Write a Protium dataset to an Avro Object Container Format (`.avro`) file.
///
/// # Protium → Avro type mapping
///
/// | Protium `LogicalType` | Avro type |
/// |---|---|
/// | `Struct { fields }` | `record`, named after its field: `{field}_struct` |
/// | `List { inner }` | `array` |
/// | `Map { key: Utf8, value }` | `map` |
/// | `Nullable { inner }` | `["null", inner_type]` union |
/// | `Union { variants }` | union, with `null` first inside of a `Nullable` |
/// | `Dictionary { inner }` | the type of `inner` |
/// | `Bool` | `boolean` |
/// | `Primitive(I8 / I16 / I32 / U8 / U16)` | `int` |
/// | `Primitive(I64 / U32 / U64)` | `long` |
/// | `Primitive(F16 / F32)` | `float` |
/// | `Primitive(F64)` | `double` |
/// | `Utf8` | `string` |
/// | `Binary` | `bytes` |
/// | `Decimal128`, `Decimal256` | `decimal` over `bytes` |
/// | `Date` | `date` |
/// | `Datetime` | `timestamp-*` with a time zone, `local-timestamp-*` without one; seconds become milliseconds |
/// | `Time` | `time-millis`, also for seconds, or `time-micros`; `long` for nanoseconds |
/// | `Duration` | `long` |
/// | `Uuid` | `uuid` over `string` |
///
/// Compression: `Deflate` (matches the format-comparison report).
///
/// # Errors
///
/// Returns [`ProtiumError::Schema`] with the column
/// * before the file is created, if Avro does not allow a name or a type: names can only have
///   ASCII letters, digits and `_`, maps only keys of type `Utf8`, a union only variants of
///   different Avro types, none of which can be null or a union itself, and a `Nullable`
///   cannot contain another one;
/// * if a value does not fit, such as a `U64` above `i64::MAX`.
///
/// Returns [`ProtiumError::Format`] if the output file cannot be created or written.
pub fn write_avro_data<P: AsRef<Path>>(
    path: P,
    schema: &Schema,
    columns: &HashMap<String, LogicalColumn>,
) -> Result<()> {
    let path = path.as_ref();
    write_avro_to(schema, columns, || {
        std::fs::File::create(path).map_err(|e| {
            ProtiumError::Format(format!("cannot create Avro file '{}': {e}", path.display()))
        })
    })
}

/// Like [`write_avro_data`], but to any writer.
///
/// # Errors
///
/// Returns [`ProtiumError::Format`] if a `Map` column has a non-`Utf8` key type or if
/// `writer` fails.
pub fn write_avro<W: std::io::Write>(
    schema: &Schema,
    columns: &HashMap<String, LogicalColumn>,
    writer: W,
) -> Result<()> {
    write_avro_to(schema, columns, || Ok(writer))
}

/// Calls `open` only if Avro can hold the schema.
fn write_avro_to<W: std::io::Write>(
    schema: &Schema,
    columns: &HashMap<String, LogicalColumn>,
    open: impl FnOnce() -> Result<W>,
) -> Result<()> {
    use apache_avro::{Codec, DeflateSettings, Schema as AvroSchema, Writer as AvroWriter};

    let avsc_json = protium_schema_to_avsc_json(schema)?;
    let avro_schema = AvroSchema::parse_str(&avsc_json).map_err(|e| {
        ProtiumError::Format(format!(
            "generated Avro schema is invalid: {e}\nschema JSON: {avsc_json}"
        ))
    })?;

    let codec = Codec::Deflate(DeflateSettings::default());
    let mut writer = AvroWriter::with_codec(&avro_schema, open()?, codec);

    let row_count = schema
        .columns
        .first()
        .and_then(|spec| columns.get(&spec.name))
        .map_or(0, LogicalColumn::row_count);
    let views = schema
        .columns
        .iter()
        .map(|spec| {
            let lc = columns.get(&spec.name).ok_or_else(|| {
                ProtiumError::Format(format!("column '{}' missing from data map", spec.name))
            })?;
            Ok((spec, RowView::new(lc, &spec.logical_type)?))
        })
        .collect::<Result<Vec<_>>>()?;

    for row_idx in 0..row_count {
        let mut record = apache_avro::types::Record::new(&avro_schema).ok_or_else(|| {
            ProtiumError::Format(
                "Avro schema is not a record — cannot create Record value".to_string(),
            )
        })?;
        for (col_spec, view) in &views {
            let avro_val = logical_column_to_avro_value(view, row_idx)
                .map_err(|e| in_row(row_idx, in_field(&col_spec.name, e)))?;
            record.put(&col_spec.name, avro_val);
        }
        writer.append(record).map_err(|e| {
            let row = row_idx + 1;
            ProtiumError::Format(format!("error appending Avro record at row {row}: {e}"))
        })?;
    }

    writer
        .into_inner()
        .map_err(|e| ProtiumError::Format(format!("error flushing Avro writer: {e}")))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Internal: Avro schema → JSON (for avsc_to_schema)
// ---------------------------------------------------------------------------

fn avro_schema_to_json(avro_schema: &apache_avro::Schema) -> String {
    serde_json::to_string(avro_schema)
        .unwrap_or_else(|_| r#"{"type":"record","name":"unknown","fields":[]}"#.to_string())
}

// ---------------------------------------------------------------------------
// Internal: Avro Value rows → Protium LogicalColumn per column
// ---------------------------------------------------------------------------

/// An Avro type, which has what the Protium type for it does not tell: the numbers of the
/// branches of a union, one of which may be null.
#[derive(Clone, Copy)]
struct AvroType<'a> {
    schema: &'a apache_avro::Schema,
    /// The types that others refer to by their name.
    names: &'a apache_avro::schema::NamesRef<'a>,
}

impl<'a> AvroType<'a> {
    fn new(schema: &'a apache_avro::Schema, names: &'a apache_avro::schema::NamesRef<'a>) -> Self {
        let schema = match schema {
            apache_avro::Schema::Ref { name } => names.get(name).copied().unwrap_or(schema),
            schema => schema,
        };
        Self { schema, names }
    }

    /// The types of the branches of a union, null included. No other type has any.
    fn branches(self) -> &'a [apache_avro::Schema] {
        match self.schema {
            apache_avro::Schema::Union(union) => union.variants(),
            _ => &[],
        }
    }

    /// The type of a field, of the items of an array, or of the values of a map.
    fn child(self, field: usize) -> Self {
        use apache_avro::Schema;
        let child = match self.schema {
            Schema::Record(record) => record.fields.get(field).map(|f| &f.schema),
            Schema::Array(array) => Some(array.items.as_ref()),
            Schema::Map(map) => Some(map.types.as_ref()),
            _ => None,
        };
        Self::new(child.unwrap_or(self.schema), self.names)
    }
}

fn avro_rows_to_columns(
    rows: &[apache_avro::types::Value],
    schema: &Schema,
    avro_schema: &apache_avro::Schema,
) -> Result<HashMap<String, LogicalColumn>> {
    let resolved = apache_avro::schema::ResolvedSchema::try_from(avro_schema)
        .map_err(|e| ProtiumError::Format(format!("invalid Avro schema: {e}")))?;
    let row_type = AvroType::new(avro_schema, resolved.get_names());
    let mut result = HashMap::with_capacity(schema.columns.len());
    for (i, col_spec) in schema.columns.iter().enumerate() {
        let col_values: Vec<&apache_avro::types::Value> = rows
            .iter()
            .map(|row| project_avro_field(row, &col_spec.name))
            .collect();
        let lc =
            avro_values_to_logical_column(&col_values, &col_spec.logical_type, row_type.child(i))
                .map_err(|e| match e {
                ProtiumError::Format(msg) => {
                    ProtiumError::Format(format!("column '{}': {msg}", col_spec.name))
                }
                other => other,
            })?;
        result.insert(col_spec.name.clone(), lc);
    }
    Ok(result)
}

fn project_avro_field<'a>(
    row: &'a apache_avro::types::Value,
    field_name: &str,
) -> &'a apache_avro::types::Value {
    static NULL_VALUE: apache_avro::types::Value = apache_avro::types::Value::Null;
    match row {
        apache_avro::types::Value::Record(fields) => fields
            .iter()
            .find(|(k, _)| k == field_name)
            .map(|(_, v)| v)
            .unwrap_or(&NULL_VALUE),
        _ => &NULL_VALUE,
    }
}

/// `avro_type` is the type of the `values` in the file, `lt` the Protium type for it.
fn avro_values_to_logical_column(
    values: &[&apache_avro::types::Value],
    lt: &LogicalType,
    avro_type: AvroType<'_>,
) -> Result<LogicalColumn> {
    use apache_avro::types::Value as AV;

    // A union of a single type is that type.
    if let [only] = avro_type.branches() {
        let values: Vec<&AV> = values.iter().map(|value| avro_union_value(value)).collect();
        let only = AvroType::new(only, avro_type.names);
        return avro_values_to_logical_column(&values, lt, only);
    }

    match lt {
        LogicalType::Unknown { reason } => Err(ProtiumError::Format(reason.clone())),
        // ----------------------------------------------------------------
        // Primitive
        // ----------------------------------------------------------------
        LogicalType::Primitive { data_type } => {
            let col = match data_type {
                DataType::U8 => {
                    let v: Vec<u8> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_u8(val, i))
                        .collect::<Result<_>>()?;
                    ColumnData::U8(v)
                }
                DataType::I8 => {
                    let v: Vec<i8> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_i64(val, i).map(|x| x as i8))
                        .collect::<Result<_>>()?;
                    ColumnData::I8(v)
                }
                DataType::I16 => {
                    let v: Vec<i16> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_i64(val, i).map(|x| x as i16))
                        .collect::<Result<_>>()?;
                    ColumnData::I16(v)
                }
                DataType::I32 => {
                    let v: Vec<i32> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_i32(val, i))
                        .collect::<Result<_>>()?;
                    ColumnData::I32(v)
                }
                DataType::I64 => {
                    let v: Vec<i64> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_i64(val, i))
                        .collect::<Result<_>>()?;
                    ColumnData::I64(v)
                }
                DataType::U16 => {
                    let v: Vec<u16> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_i64(val, i).map(|x| x as u16))
                        .collect::<Result<_>>()?;
                    ColumnData::U16(v)
                }
                DataType::U32 => {
                    let v: Vec<u32> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_i64(val, i).map(|x| x as u32))
                        .collect::<Result<_>>()?;
                    ColumnData::U32(v)
                }
                DataType::U64 => {
                    let v: Vec<u64> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_i64(val, i).map(|x| x as u64))
                        .collect::<Result<_>>()?;
                    ColumnData::U64(v)
                }
                DataType::F16 => {
                    let v = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_f32(val, i).map(crate::f16::from_f32))
                        .collect::<Result<_>>()?;
                    ColumnData::F16(v)
                }
                DataType::F32 => {
                    let v: Vec<f32> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_f32(val, i))
                        .collect::<Result<_>>()?;
                    ColumnData::F32(v)
                }
                DataType::F64 => {
                    let v: Vec<f64> = values
                        .iter()
                        .enumerate()
                        .map(|(i, val)| avro_to_f64(val, i))
                        .collect::<Result<_>>()?;
                    ColumnData::F64(v)
                }
                DataType::Bytes => {
                    return Err(ProtiumError::Format(
                        "DataType::Bytes cannot be a Primitive logical type".to_string(),
                    ));
                }
            };
            Ok(LogicalColumn::Primitive(col))
        }

        // ----------------------------------------------------------------
        // Utf8
        // ----------------------------------------------------------------
        LogicalType::Utf8 => {
            let mut texts = StringColumn::with_capacity(values.len(), 0);
            for (i, value) in values.iter().enumerate() {
                texts.push(avro_to_str(value, i)?)?;
            }
            Ok(LogicalColumn::Utf8(texts))
        }

        // ----------------------------------------------------------------
        // Binary
        // ----------------------------------------------------------------
        LogicalType::Binary => {
            let mut blobs = BytesColumn::with_capacity(values.len(), 0);
            for (i, value) in values.iter().enumerate() {
                blobs.push(&avro_to_bytes(value, i)?)?;
            }
            Ok(LogicalColumn::Binary(blobs))
        }

        // ----------------------------------------------------------------
        // Nullable
        // ----------------------------------------------------------------
        LogicalType::Nullable { inner } => {
            // With several other types, the number of the branch tells which one it is.
            let several = matches!(inner.as_ref(), LogicalType::Union { .. });
            let mut present = Vec::with_capacity(values.len());
            let mut non_null: Vec<&AV> = Vec::new();
            for val in values {
                let inside = avro_union_value(val);
                let is_present = !matches!(inside, AV::Null);
                present.push(is_present);
                if is_present {
                    non_null.push(if several { val } else { inside });
                }
            }
            let mut branches = avro_type.branches().iter();
            let inner_type = match branches.find(|b| !matches!(b, apache_avro::Schema::Null)) {
                Some(branch) if !several => AvroType::new(branch, avro_type.names),
                _ => avro_type,
            };
            let value = avro_values_to_logical_column(&non_null, inner, inner_type)?;
            Ok(LogicalColumn::Nullable {
                present,
                value: Box::new(value),
            })
        }

        // ----------------------------------------------------------------
        // List
        // ----------------------------------------------------------------
        LogicalType::List { inner } => {
            let mut offsets: Vec<u32> = Vec::with_capacity(values.len() + 1);
            offsets.push(0);
            let mut flat_items: Vec<&AV> = Vec::new();
            for (i, val) in values.iter().enumerate() {
                match val {
                    AV::Array(arr) => {
                        flat_items.extend(arr.iter());
                        let len = u32::try_from(flat_items.len()).map_err(|_| {
                            ProtiumError::Format(format!("row {i}: list offset overflows u32"))
                        })?;
                        offsets.push(len);
                    }
                    other => {
                        return Err(ProtiumError::Format(format!(
                            "row {i}: expected Avro Array for List, got {:?}",
                            avro_value_kind(other)
                        )));
                    }
                }
            }
            let inner_col = avro_values_to_logical_column(&flat_items, inner, avro_type.child(0))?;
            Ok(LogicalColumn::List {
                offsets,
                values: Box::new(inner_col),
            })
        }

        // ----------------------------------------------------------------
        // Map
        // ----------------------------------------------------------------
        LogicalType::Map { value, .. } => {
            let mut offsets: Vec<u32> = Vec::with_capacity(values.len() + 1);
            offsets.push(0);
            // The keys of Avro maps are always strings.
            let mut keys = StringColumn::with_capacity(values.len(), 0);
            let mut flat_vals: Vec<&AV> = Vec::new();
            for (i, val) in values.iter().enumerate() {
                match val {
                    AV::Map(map) => {
                        // The library gives the entries in another order in every run.
                        let mut entries: Vec<_> = map.iter().collect();
                        entries.sort_unstable_by_key(|(k, _)| *k);
                        for (k, v) in entries {
                            keys.push(k)?;
                            flat_vals.push(v);
                        }
                    }
                    AV::Record(fields) if fields.is_empty() => {}
                    other => {
                        return Err(ProtiumError::Format(format!(
                            "row {i}: expected Avro Map, got {:?}",
                            avro_value_kind(other)
                        )));
                    }
                }
                let len = u32::try_from(flat_vals.len()).map_err(|_| {
                    ProtiumError::Format(format!("row {i}: map offset overflows u32"))
                })?;
                offsets.push(len);
            }
            let vals_col = avro_values_to_logical_column(&flat_vals, value, avro_type.child(0))?;
            Ok(LogicalColumn::Map {
                offsets,
                keys: Box::new(LogicalColumn::Utf8(keys)),
                values: Box::new(vals_col),
            })
        }

        // ----------------------------------------------------------------
        // Struct
        // ----------------------------------------------------------------
        LogicalType::Struct { fields } => {
            let mut field_columns: Vec<(String, LogicalColumn)> = Vec::with_capacity(fields.len());
            for (i, fspec) in fields.iter().enumerate() {
                let field_vals: Vec<&AV> = values
                    .iter()
                    .map(|row| project_avro_field(row, &fspec.name))
                    .collect();
                let fc = avro_values_to_logical_column(
                    &field_vals,
                    &fspec.logical_type,
                    avro_type.child(i),
                )
                .map_err(|e| match e {
                    ProtiumError::Format(msg) => {
                        ProtiumError::Format(format!("struct field '{}': {msg}", fspec.name))
                    }
                    other => other,
                })?;
                field_columns.push((fspec.name.clone(), fc));
            }
            Ok(LogicalColumn::Struct {
                fields: field_columns,
            })
        }

        // ----------------------------------------------------------------
        // Union
        // ----------------------------------------------------------------
        LogicalType::Union { variants } => {
            let n = variants.len();
            let mut tags: Vec<u8> = Vec::with_capacity(values.len());
            let mut variant_bufs: Vec<Vec<&AV>> = vec![Vec::new(); n];
            // Null has a number in the union too, but is not one of the variants.
            let is_null =
                |branch: &apache_avro::Schema| matches!(branch, apache_avro::Schema::Null);
            let null = avro_type.branches().iter().position(is_null);

            for (row_i, val) in values.iter().enumerate() {
                let AV::Union(branch, inner_val) = val else {
                    return Err(ProtiumError::Format(format!(
                        "row {row_i}: expected an Avro union, got {}",
                        avro_value_kind(val)
                    )));
                };
                let branch = *branch as usize;
                let tag = branch - usize::from(null.is_some_and(|null| null < branch));
                if tag >= n {
                    return Err(ProtiumError::Format(format!(
                        "row {row_i}: union variant index {tag} >= {n}"
                    )));
                }
                let tag_u8 = u8::try_from(tag).map_err(|_| {
                    ProtiumError::Format(format!(
                        "row {row_i}: union variant index {tag} exceeds u8::MAX"
                    ))
                })?;
                tags.push(tag_u8);
                variant_bufs[tag].push(inner_val);
            }

            let mut result_variants = Vec::with_capacity(n);
            let branches = avro_type.branches().iter().filter(|b| !is_null(b));
            for (((vname, vlt), vals), branch) in variants.iter().zip(&variant_bufs).zip(branches) {
                let variant_type = AvroType::new(branch, avro_type.names);
                let vc = avro_values_to_logical_column(vals, vlt, variant_type).map_err(
                    |e| match e {
                        ProtiumError::Format(msg) => {
                            ProtiumError::Format(format!("union variant '{vname}': {msg}"))
                        }
                        other => other,
                    },
                )?;
                result_variants.push((vname.clone(), vc));
            }
            Ok(LogicalColumn::Union {
                tags,
                variants: result_variants,
            })
        }

        // ----------------------------------------------------------------
        // Dictionary{inner} — recursive dictionary encoding
        // ----------------------------------------------------------------
        LogicalType::Dictionary { inner } => {
            match avro_values_to_logical_column(values, inner, avro_type)? {
                LogicalColumn::Utf8(strings) => LogicalColumn::dict_encode_utf8(&strings),
                LogicalColumn::Primitive(numbers) => LogicalColumn::dict_encode_primitive(numbers),
                // Neither Avro nor the optimizer makes dictionaries of other
                // types. Give every row its own entry.
                other => Ok(LogicalColumn::Dictionary {
                    indices: (0..other.row_count() as u32).collect(),
                    dictionary: Box::new(other),
                }),
            }
        }

        // ----------------------------------------------------------------
        // Semantic types
        // ----------------------------------------------------------------
        LogicalType::Decimal128 { .. } => {
            // Avro Bytes / Fixed: big-endian two's-complement i128.
            // When read via OCF, the library may return AV::Decimal (logical-typed).
            let mut out = Vec::with_capacity(values.len());
            for (i, val) in values.iter().enumerate() {
                let v = match val {
                    AV::Bytes(b) | AV::Fixed(_, b) => avro_bytes_to_i128(b),
                    AV::Long(n) => Some(i128::from(*n)),
                    AV::Int(n) => Some(i128::from(*n)),
                    AV::Decimal(d) => {
                        // Convert via big-endian bytes representation.
                        let bytes: Vec<u8> = d.try_into().map_err(|e| {
                            ProtiumError::Format(format!("row {i}: Avro Decimal→bytes failed: {e}"))
                        })?;
                        avro_bytes_to_i128(&bytes)
                    }
                    _ => {
                        return Err(ProtiumError::Format(format!(
                            "row {i}: expected Avro Bytes or Long for Decimal128, got {:?}",
                            avro_value_kind(val)
                        )));
                    }
                };
                out.push(v.ok_or_else(|| {
                    ProtiumError::Format(format!("row {i}: a decimal has more than 128 bits"))
                })?);
            }
            Ok(LogicalColumn::Decimal128 { values: out })
        }
        LogicalType::Bool => {
            let v: Vec<bool> = values
                .iter()
                .enumerate()
                .map(|(i, val)| match val {
                    AV::Boolean(b) => Ok(*b),
                    other => Err(ProtiumError::Format(format!(
                        "row {i}: expected an Avro boolean, got {}",
                        avro_value_kind(other)
                    ))),
                })
                .collect::<Result<_>>()?;
            Ok(LogicalColumn::Bool(v))
        }
        LogicalType::Date {
            unit: DateUnit::Days,
        } => {
            let mut out = Vec::with_capacity(values.len());
            for (i, val) in values.iter().enumerate() {
                let v = match val {
                    AV::Int(n) => *n,
                    AV::Long(n) => *n as i32,
                    // Avro OCF library decodes date-typed fields as AV::Date(i32).
                    AV::Date(n) => *n,
                    _ => {
                        return Err(ProtiumError::Format(format!(
                            "row {i}: expected Avro Int/Date for Date32, got {:?}",
                            avro_value_kind(val)
                        )));
                    }
                };
                out.push(v);
            }
            Ok(LogicalColumn::Date32 { values: out })
        }
        LogicalType::Date {
            unit: DateUnit::Millis,
        } => {
            let mut out = Vec::with_capacity(values.len());
            for (i, val) in values.iter().enumerate() {
                let v = match val {
                    AV::Long(n) => *n,
                    AV::Int(n) => *n as i64,
                    AV::Date(n) => *n as i64 * 86_400_000,
                    _ => {
                        return Err(ProtiumError::Format(format!(
                            "row {i}: expected Avro Long for Date64, got {:?}",
                            avro_value_kind(val)
                        )));
                    }
                };
                out.push(v);
            }
            Ok(LogicalColumn::Date64 { values: out })
        }
        LogicalType::Datetime { unit, .. } => {
            let mut out = Vec::with_capacity(values.len());
            for (i, val) in values.iter().enumerate() {
                let v = match val {
                    AV::Long(n) => *n,
                    AV::Int(n) => *n as i64,
                    // Avro OCF library may use specific logical-type variants.
                    AV::TimestampMillis(n) => match unit {
                        TimeUnit::Millis => *n,
                        TimeUnit::Micros => *n * 1_000,
                        TimeUnit::Nanos => *n * 1_000_000,
                        TimeUnit::Seconds => *n / 1_000,
                    },
                    AV::TimestampMicros(n) => match unit {
                        TimeUnit::Millis => *n / 1_000,
                        TimeUnit::Micros => *n,
                        TimeUnit::Nanos => *n * 1_000,
                        TimeUnit::Seconds => *n / 1_000_000,
                    },
                    AV::TimestampNanos(n) => match unit {
                        TimeUnit::Millis => *n / 1_000_000,
                        TimeUnit::Micros => *n / 1_000,
                        TimeUnit::Nanos => *n,
                        TimeUnit::Seconds => *n / 1_000_000_000,
                    },
                    AV::LocalTimestampMillis(n)
                    | AV::LocalTimestampMicros(n)
                    | AV::LocalTimestampNanos(n) => *n,
                    _ => {
                        return Err(ProtiumError::Format(format!(
                            "row {i}: expected Avro Long/Timestamp for Datetime, got {:?}",
                            avro_value_kind(val)
                        )));
                    }
                };
                out.push(v);
            }
            Ok(LogicalColumn::Datetime { values: out })
        }
        LogicalType::Time { unit } => {
            let mut out = Vec::with_capacity(values.len());
            for (i, val) in values.iter().enumerate() {
                out.push(match (val, unit) {
                    (AV::TimeMillis(n), TimeUnit::Millis) => i64::from(*n),
                    (AV::TimeMicros(n), TimeUnit::Micros) => *n,
                    _ => avro_to_i64(val, i)?,
                });
            }
            Ok(LogicalColumn::Time { values: out })
        }
        LogicalType::Duration { .. } => {
            let values = values
                .iter()
                .enumerate()
                .map(|(i, val)| avro_to_i64(val, i))
                .collect::<Result<_>>()?;
            Ok(LogicalColumn::Duration { values })
        }
        LogicalType::Decimal256 { .. } => {
            let mut out = Vec::with_capacity(values.len());
            for (i, val) in values.iter().enumerate() {
                let bytes = match val {
                    AV::Decimal(d) => d.try_into().map_err(|e| {
                        ProtiumError::Format(format!("row {i}: Avro Decimal→bytes failed: {e}"))
                    })?,
                    _ => avro_to_bytes(val, i)?,
                };
                out.push(crate::I256::from_be_slice(&bytes).ok_or_else(|| {
                    ProtiumError::Format(format!("row {i}: a decimal has more than 256 bits"))
                })?);
            }
            Ok(LogicalColumn::Decimal256 { values: out })
        }
        LogicalType::Uuid => {
            let mut out = Vec::with_capacity(values.len());
            for (i, val) in values.iter().enumerate() {
                let uuid = match val {
                    AV::Uuid(uuid) => Some(uuid.as_u128()),
                    AV::String(s) => crate::parse_uuid(s),
                    AV::Bytes(b) | AV::Fixed(_, b) => {
                        b.as_slice().try_into().ok().map(u128::from_be_bytes)
                    }
                    _ => None,
                };
                out.push(uuid.ok_or_else(|| {
                    ProtiumError::Format(format!("row {i}: expected a UUID, got {val:?}"))
                })?);
            }
            Ok(LogicalColumn::Uuid(out))
        }
    }
}

/// The value inside of a union, or `value` itself if it is not from a union.
fn avro_union_value(value: &apache_avro::types::Value) -> &apache_avro::types::Value {
    match value {
        apache_avro::types::Value::Union(_, inside) => inside,
        value => value,
    }
}

// ---------------------------------------------------------------------------
// Avro value extraction helpers
// ---------------------------------------------------------------------------

/// Decode a big-endian two's-complement byte slice of any length into an `i128`.
/// `None` if the value does not fit.
fn avro_bytes_to_i128(b: &[u8]) -> Option<i128> {
    crate::I256::from_be_slice(b)?.try_into().ok()
}

/// Returns a short human-readable name for the variant of an `apache_avro` Value,
/// used in error messages to avoid calling `std::mem::discriminant` on a non-enum.
fn avro_value_kind(v: &apache_avro::types::Value) -> &'static str {
    use apache_avro::types::Value as AV;
    match v {
        AV::Null => "Null",
        AV::Boolean(_) => "Boolean",
        AV::Int(_) => "Int",
        AV::Long(_) => "Long",
        AV::Float(_) => "Float",
        AV::Double(_) => "Double",
        AV::Bytes(_) => "Bytes",
        AV::String(_) => "String",
        AV::Fixed(_, _) => "Fixed",
        AV::Enum(_, _) => "Enum",
        AV::Union(_, _) => "Union",
        AV::Array(_) => "Array",
        AV::Map(_) => "Map",
        AV::Record(_) => "Record",
        AV::Date(_) => "Date",
        AV::Decimal(_) => "Decimal",
        AV::TimeMillis(_) => "TimeMillis",
        AV::TimeMicros(_) => "TimeMicros",
        AV::TimestampMillis(_) => "TimestampMillis",
        AV::TimestampMicros(_) => "TimestampMicros",
        AV::LocalTimestampMillis(_) => "LocalTimestampMillis",
        AV::LocalTimestampMicros(_) => "LocalTimestampMicros",
        AV::Duration(_) => "Duration",
        AV::Uuid(_) => "Uuid",
        AV::BigDecimal(_) => "BigDecimal",
        AV::TimestampNanos(_) => "TimestampNanos",
        AV::LocalTimestampNanos(_) => "LocalTimestampNanos",
    }
}

fn avro_to_u8(val: &apache_avro::types::Value, row: usize) -> Result<u8> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Boolean(b) => Ok(if *b { 1 } else { 0 }),
        AV::Int(n) => Ok(*n as u8),
        AV::Long(n) => Ok(*n as u8),
        AV::Enum(idx, _) => Ok(*idx as u8),
        other => Err(ProtiumError::Format(format!(
            "row {row}: expected boolean/int for U8, got {other:?}"
        ))),
    }
}

fn avro_to_i32(val: &apache_avro::types::Value, row: usize) -> Result<i32> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Int(n) => Ok(*n),
        AV::Long(n) => Ok(*n as i32),
        AV::Boolean(b) => Ok(if *b { 1 } else { 0 }),
        AV::Enum(idx, _) => Ok(*idx as i32),
        other => Err(ProtiumError::Format(format!(
            "row {row}: expected int for I32, got {other:?}"
        ))),
    }
}

fn avro_to_i64(val: &apache_avro::types::Value, row: usize) -> Result<i64> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Long(n) => Ok(*n),
        AV::Int(n) => Ok(*n as i64),
        AV::Boolean(b) => Ok(if *b { 1 } else { 0 }),
        AV::Enum(idx, _) => Ok(*idx as i64),
        other => Err(ProtiumError::Format(format!(
            "row {row}: expected long/int for I64, got {other:?}"
        ))),
    }
}

fn avro_to_f32(val: &apache_avro::types::Value, row: usize) -> Result<f32> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Float(f) => Ok(*f),
        AV::Double(d) => Ok(*d as f32),
        AV::Int(n) => Ok(*n as f32),
        AV::Long(n) => Ok(*n as f32),
        other => Err(ProtiumError::Format(format!(
            "row {row}: expected float for F32, got {other:?}"
        ))),
    }
}

fn avro_to_f64(val: &apache_avro::types::Value, row: usize) -> Result<f64> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Double(d) => Ok(*d),
        AV::Float(f) => Ok(*f as f64),
        AV::Int(n) => Ok(*n as f64),
        AV::Long(n) => Ok(*n as f64),
        other => Err(ProtiumError::Format(format!(
            "row {row}: expected double/float for F64, got {other:?}"
        ))),
    }
}

fn avro_to_str(val: &apache_avro::types::Value, row: usize) -> Result<&str> {
    use apache_avro::types::Value as AV;
    match val {
        AV::String(s) | AV::Enum(_, s) => Ok(s),
        other => Err(ProtiumError::Format(format!(
            "row {row}: expected string/enum for Utf8, got {other:?}"
        ))),
    }
}

fn avro_to_bytes(val: &apache_avro::types::Value, row: usize) -> Result<Vec<u8>> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Bytes(b) => Ok(b.clone()),
        AV::Fixed(_, b) => Ok(b.clone()),
        AV::String(s) => Ok(s.as_bytes().to_vec()),
        AV::Duration(d) => Ok(<[u8; 12]>::from(*d).to_vec()),
        other => Err(ProtiumError::Format(format!(
            "row {row}: expected bytes/fixed for Binary, got {other:?}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Internal: Protium Schema → Avro JSON schema
// ---------------------------------------------------------------------------

/// Where a type is in the schema, and the names of the records before it.
#[derive(Default)]
struct AvroNames<'a> {
    /// The column, and the fields and variants inside of it that lead to the type.
    path: Vec<&'a str>,
    /// How many records have a name so far. Avro lets a file define every name only once.
    records: HashMap<String, usize>,
}

impl AvroNames<'_> {
    /// The name for a record at the current path: `{field}_struct`, with a number if others
    /// have this name. No record gets the number of another one, because the names without
    /// a number never end in one.
    fn next_record(&mut self) -> String {
        let field = self.path.last().copied().unwrap_or_default();
        let mut name = field.replace(|c: char| !is_avro_name_char(c), "_");
        if name.starts_with(|c: char| c.is_ascii_digit()) {
            name.insert(0, '_');
        }
        name.push_str("_struct");
        let count = self.records.entry(name.clone()).or_default();
        *count += 1;
        match *count {
            1 => name,
            n => format!("{name}_{n}"),
        }
    }

    /// The error for a type that Avro does not have.
    fn refuse(&self, reason: impl Into<String>) -> ProtiumError {
        ProtiumError::Schema {
            column: self.path.join("."),
            reason: reason.into(),
        }
    }
}

fn is_avro_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// How many arrays and objects may be inside of each other in the JSON of a schema. The Avro
/// library cannot read files with more.
const MAX_JSON_DEPTH: usize = 127;

fn json_depth(value: &serde_json::Value) -> usize {
    let deepest = match value {
        serde_json::Value::Array(items) => items.iter().map(json_depth).max(),
        serde_json::Value::Object(fields) => fields.values().map(json_depth).max(),
        _ => return 0,
    };
    1 + deepest.unwrap_or(0)
}

fn protium_schema_to_avsc_json(schema: &Schema) -> Result<String> {
    let mut names = AvroNames::default();
    let mut fields = Vec::with_capacity(schema.columns.len());
    for col in &schema.columns {
        let field = avro_field(&col.name, &col.logical_type, &mut names)?;
        // The field is inside of the record and its list of fields.
        if json_depth(&field) + 2 > MAX_JSON_DEPTH {
            return Err(ProtiumError::Schema {
                column: col.name.clone(),
                reason: "its values are nested too deeply for Avro; use Parquet or JSON instead"
                    .into(),
            });
        }
        fields.push(field);
    }
    let record = serde_json::json!({
        "type": "record",
        "name": "ProtiumRecord",
        "fields": fields,
    });
    serde_json::to_string(&record)
        .map_err(|e| ProtiumError::Format(format!("cannot serialize Avro schema JSON: {e}")))
}

/// The Avro field for a column or for a field of a struct.
fn avro_field<'a>(
    name: &'a str,
    lt: &'a LogicalType,
    names: &mut AvroNames<'a>,
) -> Result<serde_json::Value> {
    names.path.push(name);
    if name.is_empty()
        || name.starts_with(|c: char| c.is_ascii_digit())
        || !name.chars().all(is_avro_name_char)
    {
        return Err(names.refuse(
            "Avro does not allow this name, only letters (a-z, A-Z), digits and _, \
             without a digit at the start; use Parquet or JSON instead",
        ));
    }
    let avro_type = protium_lt_to_avro_json(lt, names)?;
    names.path.pop();
    Ok(serde_json::json!({ "name": name, "type": avro_type }))
}

fn protium_lt_to_avro_json<'a>(
    lt: &'a LogicalType,
    names: &mut AvroNames<'a>,
) -> Result<serde_json::Value> {
    const NULL_INSIDE: &str = "Avro does not allow a value that can be null inside of another \
                               one or of a union; use JSON instead";
    let is_null = |branch: Option<&serde_json::Value>| branch.is_some_and(|b| b == "null");
    match lt {
        LogicalType::Unknown { reason } => Err(names.refuse(reason)),
        LogicalType::Primitive { data_type } => Ok(serde_json::Value::String(
            protium_dt_to_avro_type_name(*data_type).to_string(),
        )),
        LogicalType::Utf8 => Ok(serde_json::Value::String("string".into())),
        LogicalType::Binary => Ok(serde_json::Value::String("bytes".into())),
        LogicalType::Nullable { inner } => {
            let mut branches = vec![serde_json::Value::String("null".into())];
            match protium_lt_to_avro_json(inner, names)? {
                // Null becomes one more branch of the union.
                serde_json::Value::Array(union) if is_null(union.first()) => {
                    return Err(names.refuse(NULL_INSIDE));
                }
                serde_json::Value::Array(union) => branches.extend(union),
                inner => branches.push(inner),
            }
            Ok(serde_json::Value::Array(branches))
        }
        LogicalType::List { inner } => {
            let items_json = protium_lt_to_avro_json(inner, names)?;
            Ok(serde_json::json!({ "type": "array", "items": items_json }))
        }
        LogicalType::Map { key, value } => {
            if !matches!(key.as_ref(), LogicalType::Utf8) {
                return Err(names.refuse(
                    "the keys of its map are not text, and Avro has no others; \
                     use Parquet or JSON instead",
                ));
            }
            let values_json = protium_lt_to_avro_json(value, names)?;
            Ok(serde_json::json!({ "type": "map", "values": values_json }))
        }
        LogicalType::Struct { fields } => {
            let name = names.next_record();
            let avro_fields = fields
                .iter()
                .map(|fspec| avro_field(&fspec.name, &fspec.logical_type, names))
                .collect::<Result<Vec<_>>>()?;
            Ok(serde_json::json!({
                "type": "record",
                "name": name,
                "fields": avro_fields,
            }))
        }
        LogicalType::Union { variants } => {
            let mut branches: Vec<serde_json::Value> = Vec::with_capacity(variants.len());
            for (name, vlt) in variants {
                names.path.push(name);
                let branch = protium_lt_to_avro_json(vlt, names)?;
                if let serde_json::Value::Array(union) = &branch {
                    return Err(names.refuse(if is_null(union.first()) {
                        NULL_INSIDE
                    } else {
                        "Avro does not allow a union inside of a union; \
                         use Parquet or JSON instead"
                    }));
                }
                names.path.pop();
                // A union can have several records, because they have names.
                let kind = avro_base_type(&branch);
                let same = branches.iter().position(|b| avro_base_type(b) == kind);
                if let Some(other) = same.filter(|_| kind != "record") {
                    return Err(names.refuse(format!(
                        "the variants '{}' and '{name}' both have the type {kind} in Avro, \
                         which allows every type only once in a union; \
                         use Parquet or JSON instead",
                        variants[other].0
                    )));
                }
                branches.push(branch);
            }
            Ok(serde_json::Value::Array(branches))
        }
        // Dictionary{inner} — serialize as the inner type (expand on Avro round-trip).
        LogicalType::Dictionary { inner } => protium_lt_to_avro_json(inner, names),

        LogicalType::Bool => Ok(serde_json::Value::String("boolean".into())),
        // Semantic types — emit Avro logical type annotations.
        LogicalType::Decimal128 { precision, scale } => Ok(serde_json::json!({
            "type": "bytes",
            "logicalType": "decimal",
            "precision": precision,
            "scale": scale,
        })),
        // Avro has dates in days only.
        LogicalType::Date { .. } => Ok(serde_json::json!({ "type": "int", "logicalType": "date" })),
        // Avro has no seconds, and no names of time zones: a `timestamp` is a point in time,
        // a `local-timestamp` the time on a local clock.
        LogicalType::Datetime { unit, timezone } => {
            let kind = match timezone {
                Some(_) => "timestamp",
                None => "local-timestamp",
            };
            let suffix = match unit {
                TimeUnit::Seconds | TimeUnit::Millis => "millis",
                TimeUnit::Micros => "micros",
                TimeUnit::Nanos => "nanos",
            };
            let logical_type = format!("{kind}-{suffix}");
            Ok(serde_json::json!({ "type": "long", "logicalType": logical_type }))
        }
        LogicalType::Time { unit } => Ok(match unit {
            TimeUnit::Seconds | TimeUnit::Millis => {
                serde_json::json!({ "type": "int", "logicalType": "time-millis" })
            }
            TimeUnit::Micros => {
                serde_json::json!({ "type": "long", "logicalType": "time-micros" })
            }
            TimeUnit::Nanos => serde_json::Value::String("long".into()),
        }),
        // An Avro `duration` counts months, days and milliseconds.
        LogicalType::Duration { .. } => Ok(serde_json::Value::String("long".into())),
        LogicalType::Decimal256 { precision, scale } => Ok(serde_json::json!({
            "type": "bytes",
            "logicalType": "decimal",
            "precision": precision,
            "scale": scale,
        })),
        LogicalType::Uuid => Ok(serde_json::json!({ "type": "string", "logicalType": "uuid" })),
    }
}

/// The type of `avro_type` without its logical type, which is what a union compares.
fn avro_base_type(avro_type: &serde_json::Value) -> &str {
    let base = avro_type.get("type").unwrap_or(avro_type);
    base.as_str().unwrap_or_default()
}

fn protium_dt_to_avro_type_name(dt: DataType) -> &'static str {
    match dt {
        DataType::I8 | DataType::I16 | DataType::I32 | DataType::U8 | DataType::U16 => "int",
        DataType::I64 | DataType::U32 | DataType::U64 => "long",
        DataType::F16 | DataType::F32 => "float",
        DataType::F64 => "double",
        DataType::Bytes => "bytes",
    }
}

// ---------------------------------------------------------------------------
// Internal: Protium LogicalColumn → Avro Value (row-oriented)
// ---------------------------------------------------------------------------

/// An error about one value: the row "has …". The callers add the fields that lead to the
/// value, its column and its row.
fn row_has(what: impl Into<String>) -> ProtiumError {
    ProtiumError::Schema {
        column: String::new(),
        reason: what.into(),
    }
}

/// `error` about a value in the column, field or variant `name`.
fn in_field(name: &str, error: ProtiumError) -> ProtiumError {
    match error {
        ProtiumError::Schema { column, reason } => ProtiumError::Schema {
            column: match column.as_str() {
                "" => name.to_owned(),
                inner => format!("{name}.{inner}"),
            },
            reason,
        },
        other => other,
    }
}

/// `error` about a value in the row with the index `row_idx`.
fn in_row(row_idx: usize, error: ProtiumError) -> ProtiumError {
    match error {
        ProtiumError::Schema { column, reason } => ProtiumError::Schema {
            column,
            reason: format!("row {} has {reason}", row_idx + 1),
        },
        other => other,
    }
}

fn logical_column_to_avro_value(
    view: &RowView<'_>,
    row_idx: usize,
) -> Result<apache_avro::types::Value> {
    use apache_avro::types::Value as AV;

    match (view.col, view.lt) {
        (LogicalColumn::Primitive(cd), LogicalType::Primitive { .. }) => {
            column_data_row_to_avro(cd, row_idx)
        }
        (LogicalColumn::Utf8(v), LogicalType::Utf8) => {
            Ok(AV::String(v.get(row_idx).unwrap_or_default().to_owned()))
        }
        (LogicalColumn::Binary(v), LogicalType::Binary) => {
            Ok(AV::Bytes(v.get(row_idx).unwrap_or_default().to_owned()))
        }
        (LogicalColumn::Nullable { .. }, LogicalType::Nullable { .. }) => {
            match view.compact(row_idx) {
                Some(idx) => Ok(
                    match logical_column_to_avro_value(&view.children[0], idx)? {
                        // The variants of a union follow null in one Avro union.
                        AV::Union(branch, value) => AV::Union(branch + 1, value),
                        value => AV::Union(1, Box::new(value)),
                    },
                ),
                None => Ok(AV::Union(0, Box::new(AV::Null))),
            }
        }
        (LogicalColumn::List { offsets, .. }, LogicalType::List { .. }) => {
            let start = offsets.get(row_idx).copied().unwrap_or(0) as usize;
            let end = offsets.get(row_idx + 1).copied().unwrap_or(start as u32) as usize;
            let mut items = Vec::with_capacity(end - start);
            for item_idx in start..end {
                items.push(logical_column_to_avro_value(&view.children[0], item_idx)?);
            }
            Ok(AV::Array(items))
        }
        (LogicalColumn::Map { offsets, .. }, LogicalType::Map { .. }) => {
            let start = offsets.get(row_idx).copied().unwrap_or(0) as usize;
            let end = offsets.get(row_idx + 1).copied().unwrap_or(start as u32) as usize;
            let mut map = HashMap::new();
            for pair_idx in start..end {
                let k = avro_value_to_map_key(&logical_column_to_avro_value(
                    &view.children[0],
                    pair_idx,
                )?)?;
                let v = logical_column_to_avro_value(&view.children[1], pair_idx)?;
                match map.entry(k) {
                    Entry::Vacant(place) => place.insert(v),
                    Entry::Occupied(entry) => {
                        return Err(row_has(format!(
                            "the key '{}' twice in a map, and Avro keeps only one of them; use \
                             Parquet or JSON instead",
                            entry.key()
                        )));
                    }
                };
            }
            Ok(AV::Map(map))
        }
        (LogicalColumn::Struct { fields }, LogicalType::Struct { .. }) => {
            let mut record_fields = Vec::with_capacity(fields.len());
            for ((fname, _), child) in fields.iter().zip(&view.children) {
                let fval =
                    logical_column_to_avro_value(child, row_idx).map_err(|e| in_field(fname, e))?;
                record_fields.push((fname.clone(), fval));
            }
            Ok(AV::Record(record_fields))
        }
        (LogicalColumn::Union { tags, variants }, LogicalType::Union { .. }) => {
            let tag = tags.get(row_idx).copied().unwrap_or(0) as usize;
            let compact = view
                .compact(row_idx)
                .ok_or_else(|| row_has(format!("no variant with the number {tag}")))?;
            let inner_val = logical_column_to_avro_value(&view.children[tag], compact)
                .map_err(|e| in_field(&variants[tag].0, e))?;
            Ok(AV::Union(tag as u32, Box::new(inner_val)))
        }
        (LogicalColumn::Dictionary { indices, .. }, LogicalType::Dictionary { .. }) => {
            let slot = indices
                .get(row_idx)
                .ok_or_else(|| row_has("no dictionary entry"))?;
            logical_column_to_avro_value(&view.children[0], *slot as usize)
        }
        // Semantic types
        (LogicalColumn::Bool(v), LogicalType::Bool) => {
            Ok(AV::Boolean(v.get(row_idx).copied().unwrap_or(false)))
        }
        (LogicalColumn::Decimal128 { values }, LogicalType::Decimal128 { .. }) => {
            // Big-endian two's-complement i128.
            let v = values.get(row_idx).copied().unwrap_or(0i128);
            Ok(AV::Decimal(v.to_be_bytes().into()))
        }
        (
            LogicalColumn::Date32 { values },
            LogicalType::Date {
                unit: DateUnit::Days,
            },
        ) => {
            let v = values.get(row_idx).copied().unwrap_or(0i32);
            Ok(AV::Int(v))
        }
        (
            LogicalColumn::Date64 { values },
            LogicalType::Date {
                unit: DateUnit::Millis,
            },
        ) => {
            let v = values.get(row_idx).copied().unwrap_or(0i64);
            i32::try_from(v.div_euclid(86_400_000))
                .map(AV::Int)
                .map_err(|_| row_has("a date that is too far from 1970 for Avro; use JSON instead"))
        }
        (LogicalColumn::Datetime { values }, LogicalType::Datetime { unit, timezone }) => {
            let v = values.get(row_idx).copied().unwrap_or(0i64);
            Ok(match unit {
                TimeUnit::Seconds => AV::Long(v.checked_mul(1_000).ok_or_else(|| {
                    row_has("a time that is too far from 1970 for Avro; use JSON instead")
                })?),
                TimeUnit::Millis | TimeUnit::Micros => AV::Long(v),
                TimeUnit::Nanos if timezone.is_some() => AV::TimestampNanos(v),
                TimeUnit::Nanos => AV::LocalTimestampNanos(v),
            })
        }
        (LogicalColumn::Time { values }, LogicalType::Time { unit }) => {
            let v = values.get(row_idx).copied().unwrap_or(0i64);
            let millis = match unit {
                TimeUnit::Seconds => v.checked_mul(1_000),
                TimeUnit::Millis => Some(v),
                TimeUnit::Micros => return Ok(AV::TimeMicros(v)),
                TimeUnit::Nanos => return Ok(AV::Long(v)),
            };
            millis
                .and_then(|v| i32::try_from(v).ok())
                .map(AV::TimeMillis)
                .ok_or_else(|| {
                    row_has("a time of day that is too large for Avro; use JSON instead")
                })
        }
        (LogicalColumn::Duration { values }, LogicalType::Duration { .. }) => {
            Ok(AV::Long(values.get(row_idx).copied().unwrap_or(0i64)))
        }
        (LogicalColumn::Decimal256 { values }, LogicalType::Decimal256 { .. }) => {
            let v = values.get(row_idx).copied().unwrap_or_default();
            Ok(AV::Decimal(v.to_be_bytes().into()))
        }
        (LogicalColumn::Uuid(values), LogicalType::Uuid) => {
            let v = values.get(row_idx).copied().unwrap_or(0);
            Ok(AV::Uuid(apache_avro::Uuid::from_u128(v)))
        }
        (_, lt) => Err(row_has(format!("data that does not match the type {lt:?}"))),
    }
}

fn column_data_row_to_avro(cd: &ColumnData, row: usize) -> Result<apache_avro::types::Value> {
    use apache_avro::types::Value as AV;
    Ok(match cd {
        ColumnData::U8(v) => AV::Int(*v.get(row).unwrap_or(&0) as i32),
        ColumnData::I8(v) => AV::Int(*v.get(row).unwrap_or(&0) as i32),
        ColumnData::I16(v) => AV::Int(*v.get(row).unwrap_or(&0) as i32),
        ColumnData::I32(v) => AV::Int(*v.get(row).unwrap_or(&0)),
        ColumnData::I64(v) => AV::Long(*v.get(row).unwrap_or(&0)),
        ColumnData::U16(v) => AV::Int(*v.get(row).unwrap_or(&0) as i32),
        ColumnData::U32(v) => AV::Long(*v.get(row).unwrap_or(&0) as i64),
        ColumnData::U64(v) => {
            let number = *v.get(row).unwrap_or(&0);
            AV::Long(i64::try_from(number).map_err(|_| {
                row_has(format!(
                    "{number}, which is too large for Avro: it has no unsigned numbers; \
                     use Parquet or JSON instead"
                ))
            })?)
        }
        ColumnData::F16(v) => AV::Float(v.get(row).map_or(0.0, |x| x.to_f32())),
        ColumnData::F32(v) => AV::Float(*v.get(row).unwrap_or(&0.0)),
        ColumnData::F64(v) => AV::Double(*v.get(row).unwrap_or(&0.0)),
        ColumnData::Bytes(v) => AV::Bytes(v.clone()),
    })
}

fn avro_value_to_map_key(val: &apache_avro::types::Value) -> Result<String> {
    use apache_avro::types::Value as AV;
    match val {
        AV::String(s) => Ok(s.clone()),
        AV::Enum(_, s) => Ok(s.clone()),
        other => Err(ProtiumError::Format(format!(
            "map key must be a string, got {other:?}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Unit tests for read_avro_data / write_avro_data
// ---------------------------------------------------------------------------

#[cfg(test)]
mod data_tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::NamedTempFile;

    fn mk_schema(columns: Vec<ColumnSpec>) -> Schema {
        Schema::new(columns)
    }

    fn number(data_type: DataType) -> LogicalType {
        LogicalType::Primitive { data_type }
    }

    fn nullable(inner: LogicalType) -> LogicalType {
        LogicalType::Nullable {
            inner: Box::new(inner),
        }
    }

    fn list(inner: LogicalType) -> LogicalType {
        LogicalType::List {
            inner: Box::new(inner),
        }
    }

    fn record(fields: Vec<(&str, LogicalType)>) -> LogicalType {
        let fields = fields.into_iter().map(|(name, lt)| {
            let encodings = default_encodings(&lt);
            FieldSpec::new(name, lt, encodings)
        });
        LogicalType::Struct {
            fields: fields.collect(),
        }
    }

    fn union(variants: Vec<(&str, LogicalType)>) -> LogicalType {
        let variants = variants.into_iter().map(|(name, lt)| (name.into(), lt));
        LogicalType::Union {
            variants: variants.collect(),
        }
    }

    fn schema_of(columns: Vec<(&str, LogicalType)>) -> Schema {
        let specs = columns.into_iter().map(|(name, lt)| {
            let encodings = default_encodings(&lt);
            ColumnSpec::new(name, lt, encodings)
        });
        Schema::new(specs.collect())
    }

    /// The message for a column that cannot be written.
    fn refused(name: &str, lt: LogicalType, column: LogicalColumn) -> String {
        let file = NamedTempFile::new().unwrap();
        let columns = HashMap::from([(name.to_owned(), column)]);
        write_avro_data(file.path(), &schema_of(vec![(name, lt)]), &columns)
            .expect_err("the column should be refused")
            .to_string()
    }

    #[test]
    fn unsigned_numbers_too_large_for_avro_are_an_error_with_column_row_and_value() {
        let numbers = |v| LogicalColumn::Primitive(ColumnData::U64(v));
        let largest = i64::MAX as u64;
        assert_eq!(
            refused(
                "n",
                number(DataType::U64),
                numbers(vec![largest, largest + 1])
            ),
            "schema column 'n': row 2 has 9223372036854775808, which is too large for Avro: \
             it has no unsigned numbers; use Parquet or JSON instead"
        );

        // Row 1 is null, row 2 has three numbers.
        let lt = nullable(record(vec![("all", list(number(DataType::U64)))]));
        let column = LogicalColumn::Nullable {
            present: vec![false, true],
            value: Box::new(LogicalColumn::Struct {
                fields: vec![(
                    "all".into(),
                    LogicalColumn::List {
                        offsets: vec![0, 3],
                        values: Box::new(numbers(vec![1, 2, u64::MAX])),
                    },
                )],
            }),
        };
        let message = refused("nested", lt, column);
        assert!(
            message.starts_with("schema column 'nested.all': row 2 has 18446744073709551615,"),
            "{message}"
        );

        let schema = schema_of(vec![("n", number(DataType::U64))]);
        let columns = HashMap::from([("n".to_owned(), numbers(vec![0, largest]))]);
        let file = NamedTempFile::new().unwrap();
        write_avro_data(file.path(), &schema, &columns).unwrap();
        let (_, back) = read_avro_data(file.path()).unwrap();
        assert_eq!(
            back["n"],
            LogicalColumn::Primitive(ColumnData::I64(vec![0, i64::MAX]))
        );
    }

    #[test]
    fn names_and_types_that_avro_does_not_have_are_refused_before_writing() {
        let int = || number(DataType::I64);
        let same = union(vec![
            ("count", int()),
            ("size", number(DataType::U64)),
            ("name", LogicalType::Utf8),
        ]);
        let map = |key| LogicalType::Map {
            key: Box::new(key),
            value: Box::new(int()),
        };
        let name = "Avro does not allow this name, only letters (a-z, A-Z), digits and _, \
                    without a digit at the start; use Parquet or JSON instead";
        let refused = [
            ("s-GWAddress", int(), "s-GWAddress", name),
            ("LTE band", int(), "LTE band", name),
            ("4g", int(), "4g", name),
            ("größe", int(), "größe", name),
            (
                "a",
                list(record(vec![("b", nullable(record(vec![("c.d", int())])))])),
                "a.b.c.d",
                name,
            ),
            (
                "u",
                same,
                "u",
                "the variants 'count' and 'size' both have the type long in Avro, which allows \
                 every type only once in a union; use Parquet or JSON instead",
            ),
            (
                "u",
                record(vec![(
                    "v",
                    union(vec![
                        (
                            "day",
                            LogicalType::Date {
                                unit: DateUnit::Days,
                            },
                        ),
                        ("number", number(DataType::I32)),
                    ]),
                )]),
                "u.v",
                "the variants 'day' and 'number' both have the type int in Avro, which allows \
                 every type only once in a union; use Parquet or JSON instead",
            ),
            (
                "u",
                union(vec![("a", nullable(int())), ("b", LogicalType::Utf8)]),
                "u.a",
                "Avro does not allow a value that can be null inside of another one or of a \
                 union; use JSON instead",
            ),
            (
                "u",
                nullable(LogicalType::Dictionary {
                    inner: Box::new(nullable(LogicalType::Utf8)),
                }),
                "u",
                "Avro does not allow a value that can be null inside of another one or of a \
                 union; use JSON instead",
            ),
            (
                "u",
                union(vec![
                    ("a", union(vec![("x", int()), ("y", LogicalType::Utf8)])),
                    ("b", LogicalType::Bool),
                ]),
                "u.a",
                "Avro does not allow a union inside of a union; use Parquet or JSON instead",
            ),
            (
                "m",
                map(int()),
                "m",
                "the keys of its map are not text, and Avro has no others; use Parquet or JSON \
                 instead",
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (name, lt, path, reason) in refused {
            let file = dir.path().join("out.avro");
            // Checked before the data is looked at.
            let error = write_avro_data(&file, &schema_of(vec![(name, lt)]), &HashMap::new());
            assert_eq!(
                error.unwrap_err().to_string(),
                format!("schema column '{path}': {reason}")
            );
            assert!(!file.exists(), "'{path}' left a file");
        }
    }

    /// `depth` structs inside of each other, all of which can be null.
    fn nested_records(depth: usize) -> (LogicalType, LogicalColumn) {
        let mut nested = (
            number(DataType::I64),
            LogicalColumn::Primitive(ColumnData::I64(vec![7])),
        );
        for _ in 0..depth {
            let (lt, column) = nested;
            nested = (
                nullable(record(vec![("a", lt)])),
                LogicalColumn::Nullable {
                    present: vec![true],
                    value: Box::new(LogicalColumn::Struct {
                        fields: vec![("a".into(), column)],
                    }),
                },
            );
        }
        nested
    }

    #[test]
    fn values_nested_too_deeply_for_the_avro_library_are_refused_before_writing() {
        let (lt, column) = nested_records(31);
        let schema = schema_of(vec![("a", lt)]);
        let columns = HashMap::from([("a".to_owned(), column)]);
        let file = NamedTempFile::new().unwrap();
        write_avro_data(file.path(), &schema, &columns).unwrap();
        let (_, back) = read_avro_data(file.path()).unwrap();
        assert_eq!(back, columns);

        let (lt, column) = nested_records(32);
        assert_eq!(
            refused("a", lt, column),
            "schema column 'a': its values are nested too deeply for Avro; \
             use Parquet or JSON instead"
        );
    }

    #[test]
    fn entries_of_avro_maps_are_read_in_the_order_of_their_keys() {
        let lt = LogicalType::Map {
            key: Box::new(LogicalType::Utf8),
            value: Box::new(number(DataType::I64)),
        };
        let schema = schema_of(vec![("m", lt)]);
        let map = |keys: Vec<String>, values: Vec<i64>| LogicalColumn::Map {
            offsets: vec![0, 0, 20],
            keys: Box::new(LogicalColumn::utf8(keys).unwrap()),
            values: Box::new(LogicalColumn::Primitive(ColumnData::I64(values))),
        };
        let written = map(
            (0..20).rev().map(|i| format!("k{i:02}")).collect(),
            (0..20).rev().collect(),
        );
        let file = NamedTempFile::new().unwrap();
        let columns = HashMap::from([("m".to_owned(), written)]);
        write_avro_data(file.path(), &schema, &columns).unwrap();
        let (_, back) = read_avro_data(file.path()).unwrap();
        let want = map(
            (0..20).map(|i| format!("k{i:02}")).collect(),
            (0..20).collect(),
        );
        assert_eq!(back["m"], want);
    }

    /// The Avro library would keep one of them.
    #[test]
    fn entries_of_a_map_with_the_same_key_are_refused_for_avro() {
        let lt = list(LogicalType::Map {
            key: Box::new(LogicalType::Utf8),
            value: Box::new(number(DataType::I64)),
        });
        let maps = LogicalColumn::List {
            offsets: vec![0, 1, 2],
            values: Box::new(LogicalColumn::Map {
                offsets: vec![0, 1, 4],
                keys: Box::new(LogicalColumn::utf8(["a", "a", "b", "a"]).unwrap()),
                values: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3, 4]))),
            }),
        };
        assert_eq!(
            refused("m", lt, maps),
            "schema column 'm': row 2 has the key 'a' twice in a map, and Avro keeps only one \
             of them; use Parquet or JSON instead"
        );
    }

    #[test]
    fn structs_with_the_same_name_get_names_of_their_own_in_avro() {
        let x = || record(vec![("x", number(DataType::I64))]);
        let schema = schema_of(vec![
            ("a", record(vec![("pos", x())])),
            ("b", record(vec![("pos", record(vec![("pos", x())]))])),
            ("pos", list(x())),
            // Would clash if only a number was added to the name of the field.
            ("pos_struct_2", x()),
            (
                "u",
                union(vec![("4g", x()), ("a-b", x()), ("a_b", x()), ("pos", x())]),
            ),
        ]);
        let json: serde_json::Value =
            serde_json::from_str(&protium_schema_to_avsc_json(&schema).unwrap()).unwrap();
        fn names(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(o) => {
                    if o.get("type").is_some_and(|t| t == "record") {
                        out.push(o["name"].as_str().unwrap().to_owned());
                    }
                    let fields = o.get("fields").into_iter();
                    let types = o.get("type").into_iter().chain(o.get("items"));
                    fields.chain(types).for_each(|v| names(v, out));
                }
                serde_json::Value::Array(a) => a.iter().for_each(|v| names(v, out)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        names(&json, &mut found);
        assert_eq!(
            found,
            [
                "ProtiumRecord",
                "a_struct",
                "pos_struct",
                "b_struct",
                "pos_struct_2",
                "pos_struct_3",
                "pos_struct_4",
                "pos_struct_2_struct",
                "_4g_struct",
                "a_b_struct",
                "a_b_struct_2",
                "pos_struct_5",
            ]
        );
        apache_avro::Schema::parse_str(&json.to_string()).unwrap();
    }

    // 1. Round-trip flat record: int + string
    #[test]
    fn roundtrip_flat_record() {
        let lt_id = LogicalType::Primitive {
            data_type: DataType::I32,
        };
        let lt_label = LogicalType::Utf8;
        let schema = mk_schema(vec![
            ColumnSpec::new("id", lt_id.clone(), default_encodings(&lt_id)),
            ColumnSpec::new("label", lt_label.clone(), default_encodings(&lt_label)),
        ]);

        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "id".into(),
            LogicalColumn::Primitive(ColumnData::I32(vec![1, 2, 3, 4, 5])),
        );
        cols.insert(
            "label".into(),
            LogicalColumn::utf8(["alpha", "beta", "gamma", "delta", "epsilon"]).unwrap(),
        );

        let tmp = NamedTempFile::new().unwrap();
        write_avro_data(tmp.path(), &schema, &cols).expect("write_avro_data failed");

        let (schema2, cols2) = read_avro_data(tmp.path()).expect("read_avro_data failed");
        assert_eq!(schema2.columns.len(), 2);

        let ids = match &cols2["id"] {
            LogicalColumn::Primitive(ColumnData::I32(v)) => v.clone(),
            other => panic!("expected I32, got {other:?}"),
        };
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);

        let labels = match &cols2["label"] {
            LogicalColumn::Utf8(v) => v.clone(),
            other => panic!("expected Utf8, got {other:?}"),
        };
        assert_eq!(labels, vec!["alpha", "beta", "gamma", "delta", "epsilon"]);
    }

    // 2. Round-trip nullable: Nullable<I64>
    #[test]
    fn roundtrip_nullable_i64() {
        let lt_inner = LogicalType::Primitive {
            data_type: DataType::I64,
        };
        let lt = LogicalType::Nullable {
            inner: Box::new(lt_inner),
        };
        let schema = mk_schema(vec![ColumnSpec::new(
            "maybe_long",
            lt.clone(),
            default_encodings(&lt),
        )]);

        let present = vec![true, false, true, true, false];
        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "maybe_long".into(),
            LogicalColumn::Nullable {
                present: present.clone(),
                value: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![10, 30, 40]))),
            },
        );

        let tmp = NamedTempFile::new().unwrap();
        write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

        let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
        match &cols2["maybe_long"] {
            LogicalColumn::Nullable { present: p2, value } => {
                assert_eq!(*p2, present);
                match value.as_ref() {
                    LogicalColumn::Primitive(ColumnData::I64(v)) => {
                        assert_eq!(*v, vec![10, 30, 40]);
                    }
                    other => panic!("expected I64 values, got {other:?}"),
                }
            }
            other => panic!("expected Nullable, got {other:?}"),
        }
    }

    // 3. Round-trip nested record: Struct { id: I64, address: Struct { city, zip } }
    #[test]
    fn roundtrip_nested_struct() {
        let lt_id = LogicalType::Primitive {
            data_type: DataType::I64,
        };
        let lt_city = LogicalType::Utf8;
        let lt_zip = LogicalType::Utf8;
        let lt_addr = LogicalType::Struct {
            fields: vec![
                FieldSpec::new("city", lt_city.clone(), default_encodings(&lt_city)),
                FieldSpec::new("zip", lt_zip.clone(), default_encodings(&lt_zip)),
            ],
        };
        let schema = mk_schema(vec![
            ColumnSpec::new("id", lt_id.clone(), default_encodings(&lt_id)),
            ColumnSpec::new("address", lt_addr.clone(), default_encodings(&lt_addr)),
        ]);

        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "id".into(),
            LogicalColumn::Primitive(ColumnData::I64(vec![100, 200])),
        );
        cols.insert(
            "address".into(),
            LogicalColumn::Struct {
                fields: vec![
                    (
                        "city".into(),
                        LogicalColumn::utf8(["Paris", "Berlin"]).unwrap(),
                    ),
                    (
                        "zip".into(),
                        LogicalColumn::utf8(["75001", "10115"]).unwrap(),
                    ),
                ],
            },
        );

        let tmp = NamedTempFile::new().unwrap();
        write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

        let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
        match &cols2["address"] {
            LogicalColumn::Struct { fields } => {
                assert_eq!(fields.len(), 2);
                assert_eq!(fields[0].0, "city");
                assert!(
                    matches!(&fields[0].1, LogicalColumn::Utf8(v) if *v == vec!["Paris", "Berlin"])
                );
                assert_eq!(fields[1].0, "zip");
                assert!(
                    matches!(&fields[1].1, LogicalColumn::Utf8(v) if *v == vec!["75001", "10115"])
                );
            }
            other => panic!("expected Struct, got {other:?}"),
        }
    }

    #[test]
    fn rows_are_written_when_the_first_field_has_no_fields() {
        let number = LogicalType::Primitive {
            data_type: DataType::I64,
        };
        let empty = LogicalType::Struct { fields: vec![] };
        let lt = LogicalType::Struct {
            fields: vec![
                FieldSpec::new("empty", empty, vec![]),
                FieldSpec::new("n", number.clone(), default_encodings(&number)),
            ],
        };
        let schema = mk_schema(vec![ColumnSpec::new("s", lt, vec![])]);
        let column = LogicalColumn::Struct {
            fields: vec![
                ("empty".into(), LogicalColumn::Struct { fields: vec![] }),
                (
                    "n".into(),
                    LogicalColumn::Primitive(ColumnData::I64(vec![1, 2])),
                ),
            ],
        };
        let columns = HashMap::from([("s".to_string(), column)]);

        let tmp = NamedTempFile::new().unwrap();
        write_avro_data(tmp.path(), &schema, &columns).expect("write failed");

        let (_, read) = read_avro_data(tmp.path()).expect("read failed");
        assert_eq!(read["s"].row_count(), 2);
    }

    // 4. Round-trip array: List<I64>
    #[test]
    fn roundtrip_list_i64() {
        let lt_inner = LogicalType::Primitive {
            data_type: DataType::I64,
        };
        let lt = LogicalType::List {
            inner: Box::new(lt_inner),
        };
        let schema = mk_schema(vec![ColumnSpec::new(
            "nums",
            lt.clone(),
            default_encodings(&lt),
        )]);

        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "nums".into(),
            LogicalColumn::List {
                offsets: vec![0, 3, 3, 5],
                values: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![
                    10, 20, 30, 40, 50,
                ]))),
            },
        );

        let tmp = NamedTempFile::new().unwrap();
        write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

        let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
        match &cols2["nums"] {
            LogicalColumn::List { offsets, values } => {
                assert_eq!(*offsets, vec![0, 3, 3, 5]);
                assert!(
                    matches!(values.as_ref(), LogicalColumn::Primitive(ColumnData::I64(v)) if *v == vec![10, 20, 30, 40, 50])
                );
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    // 5. Round-trip map: Map<Utf8, I64>
    #[test]
    fn roundtrip_map_utf8_i64() {
        let lt = LogicalType::Map {
            key: Box::new(LogicalType::Utf8),
            value: Box::new(LogicalType::Primitive {
                data_type: DataType::I64,
            }),
        };
        let schema = mk_schema(vec![ColumnSpec::new(
            "scores",
            lt.clone(),
            default_encodings(&lt),
        )]);

        // 2 rows: {"a": 1, "b": 2} and {"c": 3}
        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "scores".into(),
            LogicalColumn::Map {
                offsets: vec![0, 2, 3],
                keys: Box::new(LogicalColumn::utf8(["a", "b", "c"]).unwrap()),
                values: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3]))),
            },
        );

        let tmp = NamedTempFile::new().unwrap();
        write_avro_data(tmp.path(), &schema, &cols).expect("write failed");

        let (_schema2, cols2) = read_avro_data(tmp.path()).expect("read failed");
        match &cols2["scores"] {
            LogicalColumn::Map {
                offsets,
                keys,
                values,
            } => {
                assert_eq!(offsets.len(), 3);
                assert_eq!(offsets[0], 0);
                assert_eq!(offsets[2], 3);
                assert!(matches!(keys.as_ref(), LogicalColumn::Utf8(_)));
                assert!(matches!(
                    values.as_ref(),
                    LogicalColumn::Primitive(ColumnData::I64(_))
                ));
            }
            other => panic!("expected Map, got {other:?}"),
        }
    }
}
