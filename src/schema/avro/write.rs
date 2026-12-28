//! Map Protium schemas and values to Avro records.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;

use crate::schema::{columns_in_order, row_view::RowView};
use crate::{
    ColumnData, DataType, DateUnit, LogicalColumn, LogicalType, ProtiumError, Result, Schema,
    TimeUnit,
};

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

/// Calls `open` only if Avro can hold the schema, and if the columns fit it.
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

    let (columns, row_count) = columns_in_order(schema, columns)?;
    let views = columns
        .into_iter()
        .map(|(spec, column)| Ok((spec, RowView::new(column, &spec.logical_type)?)))
        .collect::<Result<Vec<_>>>()?;

    let codec = Codec::Deflate(DeflateSettings::default());
    let mut writer = AvroWriter::with_codec(&avro_schema, open()?, codec);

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

pub(super) fn protium_schema_to_avsc_json(schema: &Schema) -> Result<String> {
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
