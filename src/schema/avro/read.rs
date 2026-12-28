//! Read records using the branch numbers from the embedded Avro schema.

use std::collections::HashMap;
use std::path::Path;

use crate::{
    BytesColumn, ColumnData, DataType, DateUnit, LogicalColumn, LogicalType, ProtiumError, Result,
    Schema, StringColumn, TimeUnit,
};

use super::avsc_to_schema;

/// Read an Avro Object Container Format (`.avro`) file.
///
/// Returns the Protium [`Schema`] inferred from the file's embedded Avro schema,
/// and a [`HashMap`] of column name → [`LogicalColumn`] with the data for all
/// rows.
///
/// The tables in the [module documentation](crate::schema::avro) say which type becomes which.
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

    let columns = avro_rows_to_columns(&all_rows, 0, &protium_schema, &avro_schema)?;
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
    let mut first_row = 0;
    for result in reader {
        let value =
            result.map_err(|e| ProtiumError::Format(format!("error reading Avro record: {e}")))?;
        chunk.push(value);
        if chunk.len() == chunk_rows {
            let columns = avro_rows_to_columns(&chunk, first_row, &protium_schema, &avro_schema)?;
            on_chunk(columns)?;
            first_row += chunk.len();
            chunk = Vec::with_capacity(chunk_rows);
        }
    }
    // Flush final partial chunk.
    if !chunk.is_empty() {
        let columns = avro_rows_to_columns(&chunk, first_row, &protium_schema, &avro_schema)?;
        on_chunk(columns)?;
    }

    Ok(protium_schema)
}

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

/// `rows` are those of the file from the row with the index `first_row` on.
fn avro_rows_to_columns(
    rows: &[apache_avro::types::Value],
    first_row: usize,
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
        let convert = |values: &[&_]| {
            avro_values_to_logical_column(values, &col_spec.logical_type, row_type.child(i))
        };
        let lc = convert(&col_values).map_err(|e| {
            // The error can be about a value deep inside of a row. Look for the first row that
            // cannot be converted alone.
            let errors = col_values.iter().map(|value| convert(&[value]).err());
            let first = errors.enumerate().find_map(|(row, e)| Some((row, e?)));
            let (place, e) = match first {
                Some((row, e)) => (format!(": row {}", first_row + row + 1), e),
                None => (String::new(), e),
            };
            match e {
                ProtiumError::Format(msg) => {
                    ProtiumError::Format(format!("column '{}'{place}: {msg}", col_spec.name))
                }
                other => other,
            }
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
                        .map(|val| avro_to_u8(val))
                        .collect::<Result<_>>()?;
                    ColumnData::U8(v)
                }
                DataType::I8 => {
                    let v: Vec<i8> = values
                        .iter()
                        .map(|val| avro_to_i64(val).map(|x| x as i8))
                        .collect::<Result<_>>()?;
                    ColumnData::I8(v)
                }
                DataType::I16 => {
                    let v: Vec<i16> = values
                        .iter()
                        .map(|val| avro_to_i64(val).map(|x| x as i16))
                        .collect::<Result<_>>()?;
                    ColumnData::I16(v)
                }
                DataType::I32 => {
                    let v: Vec<i32> = values
                        .iter()
                        .map(|val| avro_to_i32(val))
                        .collect::<Result<_>>()?;
                    ColumnData::I32(v)
                }
                DataType::I64 => {
                    let v: Vec<i64> = values
                        .iter()
                        .map(|val| avro_to_i64(val))
                        .collect::<Result<_>>()?;
                    ColumnData::I64(v)
                }
                DataType::U16 => {
                    let v: Vec<u16> = values
                        .iter()
                        .map(|val| avro_to_i64(val).map(|x| x as u16))
                        .collect::<Result<_>>()?;
                    ColumnData::U16(v)
                }
                DataType::U32 => {
                    let v: Vec<u32> = values
                        .iter()
                        .map(|val| avro_to_i64(val).map(|x| x as u32))
                        .collect::<Result<_>>()?;
                    ColumnData::U32(v)
                }
                DataType::U64 => {
                    let v: Vec<u64> = values
                        .iter()
                        .map(|val| avro_to_i64(val).map(|x| x as u64))
                        .collect::<Result<_>>()?;
                    ColumnData::U64(v)
                }
                DataType::F16 => {
                    let v = values
                        .iter()
                        .map(|val| avro_to_f32(val).map(crate::f16::from_f32))
                        .collect::<Result<_>>()?;
                    ColumnData::F16(v)
                }
                DataType::F32 => {
                    let v: Vec<f32> = values
                        .iter()
                        .map(|val| avro_to_f32(val))
                        .collect::<Result<_>>()?;
                    ColumnData::F32(v)
                }
                DataType::F64 => {
                    let v: Vec<f64> = values
                        .iter()
                        .map(|val| avro_to_f64(val))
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
            for value in values {
                texts.push(avro_to_str(value)?)?;
            }
            Ok(LogicalColumn::Utf8(texts))
        }

        // ----------------------------------------------------------------
        // Binary
        // ----------------------------------------------------------------
        LogicalType::Binary => {
            let mut blobs = BytesColumn::with_capacity(values.len(), 0);
            for value in values {
                blobs.push(&avro_to_bytes(value)?)?;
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
            for val in values {
                match val {
                    AV::Array(arr) => {
                        flat_items.extend(arr.iter());
                        let len = u32::try_from(flat_items.len()).map_err(|_| {
                            ProtiumError::Format("list offset overflows u32".into())
                        })?;
                        offsets.push(len);
                    }
                    other => {
                        return Err(ProtiumError::Format(format!(
                            "expected Avro Array for List, got {:?}",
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
            for val in values {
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
                            "expected Avro Map, got {:?}",
                            avro_value_kind(other)
                        )));
                    }
                }
                let len = u32::try_from(flat_vals.len())
                    .map_err(|_| ProtiumError::Format("map offset overflows u32".into()))?;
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

            for val in values {
                let AV::Union(branch, inner_val) = val else {
                    return Err(ProtiumError::Format(format!(
                        "expected an Avro union, got {}",
                        avro_value_kind(val)
                    )));
                };
                let branch = *branch as usize;
                let tag = branch - usize::from(null.is_some_and(|null| null < branch));
                if tag >= n {
                    return Err(ProtiumError::Format(format!(
                        "union variant index {tag} >= {n}"
                    )));
                }
                let tag_u8 = u8::try_from(tag).map_err(|_| {
                    ProtiumError::Format(format!("union variant index {tag} exceeds u8::MAX"))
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
            for val in values {
                let v = match val {
                    AV::Bytes(b) | AV::Fixed(_, b) => avro_bytes_to_i128(b),
                    AV::Long(n) => Some(i128::from(*n)),
                    AV::Int(n) => Some(i128::from(*n)),
                    AV::Decimal(d) => {
                        // Convert via big-endian bytes representation.
                        let bytes: Vec<u8> = d.try_into().map_err(|e| {
                            ProtiumError::Format(format!("Avro Decimal→bytes failed: {e}"))
                        })?;
                        avro_bytes_to_i128(&bytes)
                    }
                    _ => {
                        return Err(ProtiumError::Format(format!(
                            "expected Avro Bytes or Long for Decimal128, got {:?}",
                            avro_value_kind(val)
                        )));
                    }
                };
                out.push(v.ok_or_else(|| {
                    ProtiumError::Format("a decimal has more than 128 bits".into())
                })?);
            }
            Ok(LogicalColumn::Decimal128 { values: out })
        }
        LogicalType::Bool => {
            let v: Vec<bool> = values
                .iter()
                .map(|val| match val {
                    AV::Boolean(b) => Ok(*b),
                    other => Err(ProtiumError::Format(format!(
                        "expected an Avro boolean, got {}",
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
            for val in values {
                let v = match val {
                    AV::Int(n) => *n,
                    AV::Long(n) => *n as i32,
                    // Avro OCF library decodes date-typed fields as AV::Date(i32).
                    AV::Date(n) => *n,
                    _ => {
                        return Err(ProtiumError::Format(format!(
                            "expected Avro Int/Date for Date32, got {:?}",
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
            for val in values {
                let v = match val {
                    AV::Long(n) => *n,
                    AV::Int(n) => *n as i64,
                    AV::Date(n) => *n as i64 * 86_400_000,
                    _ => {
                        return Err(ProtiumError::Format(format!(
                            "expected Avro Long for Date64, got {:?}",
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
            for val in values {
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
                            "expected Avro Long/Timestamp for Datetime, got {:?}",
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
            for val in values {
                out.push(match (val, unit) {
                    (AV::TimeMillis(n), TimeUnit::Millis) => i64::from(*n),
                    (AV::TimeMicros(n), TimeUnit::Micros) => *n,
                    _ => avro_to_i64(val)?,
                });
            }
            Ok(LogicalColumn::Time { values: out })
        }
        LogicalType::Duration { .. } => {
            let values = values
                .iter()
                .map(|val| avro_to_i64(val))
                .collect::<Result<_>>()?;
            Ok(LogicalColumn::Duration { values })
        }
        LogicalType::Decimal256 { .. } => {
            let mut out = Vec::with_capacity(values.len());
            for val in values {
                let bytes = match val {
                    AV::Decimal(d) => d.try_into().map_err(|e| {
                        ProtiumError::Format(format!("Avro Decimal→bytes failed: {e}"))
                    })?,
                    _ => avro_to_bytes(val)?,
                };
                out.push(crate::I256::from_be_slice(&bytes).ok_or_else(|| {
                    ProtiumError::Format("a decimal has more than 256 bits".into())
                })?);
            }
            Ok(LogicalColumn::Decimal256 { values: out })
        }
        LogicalType::Uuid => {
            let mut out = Vec::with_capacity(values.len());
            for val in values {
                let uuid = match val {
                    AV::Uuid(uuid) => Some(uuid.as_u128()),
                    AV::String(s) => crate::parse_uuid(s),
                    AV::Bytes(b) | AV::Fixed(_, b) => {
                        b.as_slice().try_into().ok().map(u128::from_be_bytes)
                    }
                    _ => None,
                };
                out.push(uuid.ok_or_else(|| {
                    ProtiumError::Format(format!("expected a UUID, got {val:?}"))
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

fn avro_to_u8(val: &apache_avro::types::Value) -> Result<u8> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Boolean(b) => Ok(if *b { 1 } else { 0 }),
        AV::Int(n) => Ok(*n as u8),
        AV::Long(n) => Ok(*n as u8),
        AV::Enum(idx, _) => Ok(*idx as u8),
        other => Err(ProtiumError::Format(format!(
            "expected boolean/int for U8, got {other:?}"
        ))),
    }
}

fn avro_to_i32(val: &apache_avro::types::Value) -> Result<i32> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Int(n) => Ok(*n),
        AV::Long(n) => Ok(*n as i32),
        AV::Boolean(b) => Ok(if *b { 1 } else { 0 }),
        AV::Enum(idx, _) => Ok(*idx as i32),
        other => Err(ProtiumError::Format(format!(
            "expected int for I32, got {other:?}"
        ))),
    }
}

fn avro_to_i64(val: &apache_avro::types::Value) -> Result<i64> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Long(n) => Ok(*n),
        AV::Int(n) => Ok(*n as i64),
        AV::Boolean(b) => Ok(if *b { 1 } else { 0 }),
        AV::Enum(idx, _) => Ok(*idx as i64),
        other => Err(ProtiumError::Format(format!(
            "expected long/int for I64, got {other:?}"
        ))),
    }
}

fn avro_to_f32(val: &apache_avro::types::Value) -> Result<f32> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Float(f) => Ok(*f),
        AV::Double(d) => Ok(*d as f32),
        AV::Int(n) => Ok(*n as f32),
        AV::Long(n) => Ok(*n as f32),
        other => Err(ProtiumError::Format(format!(
            "expected float for F32, got {other:?}"
        ))),
    }
}

fn avro_to_f64(val: &apache_avro::types::Value) -> Result<f64> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Double(d) => Ok(*d),
        AV::Float(f) => Ok(*f as f64),
        AV::Int(n) => Ok(*n as f64),
        AV::Long(n) => Ok(*n as f64),
        other => Err(ProtiumError::Format(format!(
            "expected double/float for F64, got {other:?}"
        ))),
    }
}

fn avro_to_str(val: &apache_avro::types::Value) -> Result<&str> {
    use apache_avro::types::Value as AV;
    match val {
        AV::String(s) | AV::Enum(_, s) => Ok(s),
        other => Err(ProtiumError::Format(format!(
            "expected string/enum for Utf8, got {other:?}"
        ))),
    }
}

fn avro_to_bytes(val: &apache_avro::types::Value) -> Result<Vec<u8>> {
    use apache_avro::types::Value as AV;
    match val {
        AV::Bytes(b) => Ok(b.clone()),
        AV::Fixed(_, b) => Ok(b.clone()),
        AV::String(s) => Ok(s.as_bytes().to_vec()),
        AV::Duration(d) => Ok(<[u8; 12]>::from(*d).to_vec()),
        other => Err(ProtiumError::Format(format!(
            "expected bytes/fixed for Binary, got {other:?}"
        ))),
    }
}
