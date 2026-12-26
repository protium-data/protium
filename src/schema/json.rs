//! JSON / NDJSON → Protium [`crate::Schema`] type inferrer.
//!
//! # Feature flag: `schema-json`
//!
//! ```toml
//! protium = { version = "0.1", features = ["schema-json"] }
//! ```
//!
//! # Input format
//!
//! Accepts either:
//! * A JSON **array** of objects: `[{...}, {...}, ...]`
//! * **NDJSON** (newline-delimited JSON): one object per line
//!
//! All top-level values must be JSON objects; other root shapes are rejected.
//!
//! # Type inference
//!
//! Every record is read, so a null, a new field or a different type anywhere in
//! the input is taken into account. For each field:
//!
//! | Observed JSON value(s) | Inferred [`crate::LogicalType`] |
//! |---|---|
//! | Integer numbers only | `Primitive(I64)`; `Primitive(U64)` if one is too large for it; `Utf8` if there are negative ones too |
//! | Float numbers only | `Primitive(F64)` |
//! | Boolean values only | `Bool` |
//! | Integer + Float | `Primitive(F64)` if it holds all the integers exactly, otherwise `Union` |
//! | Strings only | `Utf8`; `Uuid` if all are UUIDs in lower case with hyphens |
//! | Objects only | `Struct { fields }` (recursive); `Map` of texts if all are `{}` |
//! | Arrays only | `List { inner }` (element type merged across all rows) |
//! | `null` + one other type | `Nullable { inner: T }` |
//! | Several incompatible non-null types | `Union { variants }` |
//! | Only `null` values | `Utf8` (no usable type information) |
//!
//! If a field is **absent** in some records it is considered nullable.
//!
//! Integers that are too large for 64 bits count as strings, unless a float has all of
//! their digits. A field that has both kinds of them is `Utf8`.
//!
//! # Limitations
//!
//! * Values can be nested as deeply as types, which is 64 levels
//!   ([`crate::MAX_NESTED_DEPTH`]). Deeper ones are an error.
//! * Union variant names are fixed: `"bool"`, `"int"`, `"float"`, `"string"`,
//!   `"object"`, `"array"` — these become wire-frozen once written to a `.protium`
//!   file (per Protium Union semantics).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::map::{Entry, Map};
use serde_json::{Number, Value};

use crate::{
    ColumnSpec, DataType, FieldSpec, LogicalType, MAX_NESTED_DEPTH, ProtiumError, Result, Schema,
};

use super::encodings::default_encodings;
use super::record_type;
use super::row_view::{JsonValue, RowView};
use super::text::is_uuid;

/// How many levels of objects and arrays the value of a field can have. Types have fewer
/// ([`MAX_NESTED_DEPTH`]), but not every field becomes a column.
///
/// It has to stay below the limit of `serde_json`, which counts the record too: 127.
const JSON_MAX_DEPTH: usize = 124;

/// Integers up to here have an exact `f64`.
const MAX_EXACT_F64: u64 = 1 << 53;

/// The kinds of JSON values: booleans, integers, fractions, strings, objects and arrays.
const KINDS: usize = 6;

// ---------------------------------------------------------------------------
// Public options
// ---------------------------------------------------------------------------

/// Options controlling JSON schema inference.
#[derive(Debug, Clone)]
pub struct JsonInferOptions {
    /// Maximum number of records (objects) to look at. Default: all of them.
    ///
    /// With a lower limit, loading fails if a later record has a null or a type
    /// that the first ones did not show.
    pub max_records: usize,
    /// Maximum number of distinct non-null variant types in a field before
    /// falling back from [`LogicalType::Union`] to [`LogicalType::Utf8`], which cannot
    /// hold objects and arrays. Default: 6, which is all kinds of values that JSON has.
    pub max_union_variants: usize,
}

impl Default for JsonInferOptions {
    fn default() -> Self {
        Self {
            max_records: usize::MAX,
            max_union_variants: KINDS,
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Infer a Protium [`Schema`] from a JSON or NDJSON file at `path`.
pub fn schema_from_json(path: &Path) -> Result<Schema> {
    schema_from_json_with_options(path, &JsonInferOptions::default())
}

/// Infer a Protium [`Schema`] from a JSON or NDJSON file with custom options.
pub fn schema_from_json_with_options(path: &Path, opts: &JsonInferOptions) -> Result<Schema> {
    let mut inferrer = JsonInferrer::new(opts.clone());
    inferrer.add_reader(BufReader::new(File::open(path)?))?;
    inferrer.schema()
}

/// Infer a Protium [`Schema`] from an in-memory JSON or NDJSON string.
pub fn schema_from_json_str(json: &str) -> Result<Schema> {
    schema_from_json_str_with_options(json, &JsonInferOptions::default())
}

/// Infer a Protium [`Schema`] from an in-memory JSON or NDJSON string with custom options.
pub fn schema_from_json_str_with_options(json: &str, opts: &JsonInferOptions) -> Result<Schema> {
    let mut inferrer = JsonInferrer::new(opts.clone());
    inferrer.add(json)?;
    inferrer.schema()
}

/// Infers one [`Schema`] for the records of several JSON or NDJSON files.
///
/// The type of a field fits its values in all files.
#[derive(Debug)]
pub struct JsonInferrer {
    opts: JsonInferOptions,
    acc: ObjAcc,
}

impl JsonInferrer {
    /// Create an inferrer that has not seen any file.
    pub fn new(opts: JsonInferOptions) -> Self {
        Self {
            opts,
            acc: ObjAcc::default(),
        }
    }

    /// Take the records of one more file into account.
    pub fn add(&mut self, json: &str) -> Result<()> {
        self.add_reader(json.as_bytes())
    }

    /// Like [`JsonInferrer::add`], but keeps only one line of NDJSON in memory, or the text
    /// of a JSON array.
    pub fn add_reader(&mut self, json: impl BufRead) -> Result<()> {
        let left = self.opts.max_records - self.acc.total_records;
        for_each_record(json, None, left, |record| {
            self.acc.observe(&record);
            Ok(())
        })
    }

    /// The schema for the files so far. An error if they have no records with fields.
    pub fn schema(&self) -> Result<Schema> {
        if self.acc.fields.is_empty() {
            return Err(ProtiumError::Schema {
                column: "<json>".into(),
                reason: "JSON input has no objects with fields to infer a schema from".into(),
            });
        }
        let schema = Schema::new(columns_from_acc(&self.acc, &self.opts));
        schema.validate()?;
        Ok(schema)
    }
}

// ---------------------------------------------------------------------------
// Record parsing
// ---------------------------------------------------------------------------

/// Call `f` on up to `max_records` objects of a JSON array, or of NDJSON, which has one on
/// every line.
///
/// `input` is read once. Only one object at a time is in memory. The text of an array is
/// read completely, NDJSON line by line.
///
/// Integers that are too large for 64 bits are strings if a float does not have all of their
/// digits. So are fractions, but only where `schema` has decimals.
///
/// # Errors
///
/// [`ProtiumError::Format`] with the place in the file, for text that is not JSON and for
/// objects that have a name twice, because only one of the values could be kept.
/// [`ProtiumError::Schema`] for values that are not objects. The errors of `f`.
pub fn for_each_record<E: From<ProtiumError>>(
    mut input: impl BufRead,
    schema: Option<&Schema>,
    max_records: usize,
    mut f: impl FnMut(Map<String, Value>) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    // The type of a record, as far as it has decimals.
    let columns = schema.into_iter().flat_map(|schema| &schema.columns);
    let decimals = columns.filter(|c| has_decimals(&c.logical_type));
    let fields = decimals.map(|c| FieldSpec::new(&c.name, c.logical_type.clone(), Vec::new()));
    let lt = LogicalType::Struct {
        fields: fields.collect(),
    };
    let unreadable = |place: String, error: std::io::Error| {
        ProtiumError::Format(format!("JSON error {place}: {error}"))
    };
    let mut records = 0;
    let mut line = 0;
    let mut text = String::new();
    while records < max_records {
        text.clear();
        line += 1;
        let bytes = input.read_line(&mut text);
        if bytes.map_err(|e| unreadable(format!("at line {line}"), e))? == 0 {
            break;
        }
        // Some programs write a byte order mark first.
        if line == 1 && text.starts_with('\u{feff}') {
            text.remove(0);
        }
        if text.trim().is_empty() {
            continue;
        }
        if records == 0 && text.trim_start().starts_with('[') {
            let bytes = input.read_to_string(&mut text);
            bytes.map_err(|e| unreadable(format!("after line {line}"), e))?;
            return for_each_item(text.trim_end(), line, &lt, max_records, f);
        }
        // Without the line break, or the end of the record would be in the next line.
        let text = text.trim_end();
        let cut = "the object does not end in this line; write every object on one line, or \
                   all of them in one array";
        let (value, len) =
            parse_record(text, &lt).map_err(|e| with_place(e, text, 0, line, cut))?;
        let Value::Object(record) = value else {
            return Err(no_object(format!("NDJSON line {line} is not a JSON object")).into());
        };
        check_end(text, len, line, "there is more after the object")?;
        f(record)?;
        records += 1;
    }
    Ok(())
}

/// Call `f` on up to `max_records` objects of the array in `text`, whose first line is line
/// `first_line` of a file. The objects have type `lt`.
fn for_each_item<E: From<ProtiumError>>(
    text: &str,
    first_line: usize,
    lt: &LogicalType,
    max_records: usize,
    mut f: impl FnMut(Map<String, Value>) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    let cut = "the file ends inside of the array";
    let byte = |at: usize| text.as_bytes().get(at);
    let start = text.find('[').map_or(text.len(), |at| at + 1);
    let mut at = skip_space(text, start);
    let mut is_end = byte(at) == Some(&b']');
    let mut records = 0;
    while !is_end {
        if records == max_records {
            return Ok(());
        }
        let result = parse_record(&text[at..], lt);
        let (value, len) = result.map_err(|e| with_place(e, text, at, first_line, cut))?;
        let Value::Object(record) = value else {
            return Err(no_object("JSON array must contain only objects".into()).into());
        };
        f(record)?;
        records += 1;
        at = skip_space(text, at + len);
        is_end = match byte(at) {
            Some(b',') => {
                at = skip_space(text, at + 1);
                false
            }
            Some(b']') => true,
            Some(_) => {
                let reason = "expected `,` or `]` after an object";
                return Err(error_before(text, at + 1, first_line, reason).into());
            }
            None => return Err(error_before(text, at, first_line, cut).into()),
        };
    }
    let reason = "there is more after the array";
    check_end(text, at + 1, first_line, reason).map_err(E::from)
}

fn no_object(reason: String) -> ProtiumError {
    ProtiumError::Schema {
        column: "<json>".into(),
        reason,
    }
}

/// The position of the first character from `at` on that is not white space in JSON.
fn skip_space(text: &str, at: usize) -> usize {
    let is_space = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
    at + text.as_bytes()[at..]
        .iter()
        .take_while(|&b| is_space(b))
        .count()
}

/// Fail for `reason` if `text` has more than white space from `at` on.
fn check_end(text: &str, at: usize, first_line: usize, reason: &str) -> Result<()> {
    let next = skip_space(text, at);
    if next == text.len() {
        return Ok(());
    }
    Err(error_before(text, next + 1, first_line, reason))
}

/// Parse the record at the start of `json`, which has type `lt`. Returns it with the length of
/// its text.
///
/// serde_json makes floats of fractions, and of integers that are too large for
/// 64 bits. Here, integers that lose digits by that become strings, and so do fractions where
/// type `lt` has decimals.
fn parse_record(json: &str, lt: &LogicalType) -> serde_json::Result<(Value, usize)> {
    let read = |json: &str| {
        let mut parser = serde_json::Deserializer::from_str(json);
        let value = ValueReader { depth: 0 }.deserialize(&mut parser)?;
        serde_json::Result::Ok((value, parser.into_iter::<IgnoredAny>().byte_offset()))
    };
    let (mut value, len) = read(json)?;
    let json = &json[..len];
    if has_large_float(&value)
        && let Some(quoted) = quote_numbers(json, is_large_integer)
    {
        value = read(&quoted)?.0;
    }
    // Short fractions keep their digits, unless they have an exponent that is too small.
    let is_long = |number: &str| {
        let fraction = number.len() > 15 && number.contains('.');
        fraction || number.contains(['e', 'E']) || is_large_integer(number)
    };
    if has_decimals(lt)
        && let Some(quoted) = quote_numbers(json, is_long)
    {
        take_decimals(lt, &mut value, &mut read(&quoted)?.0);
    }
    Ok((value, len))
}

/// Take the decimals in `value`, which has type `lt`, from `quoted`, the same value with
/// strings for the numbers that lose digits.
fn take_decimals(lt: &LogicalType, value: &mut Value, quoted: &mut Value) {
    use LogicalType as T;
    match (lt, &mut *value, &mut *quoted) {
        (T::Decimal128 { .. } | T::Decimal256 { .. }, _, Value::String(_)) => {
            *value = quoted.take();
        }
        (T::Nullable { inner } | T::Dictionary { inner }, _, _) => {
            take_decimals(inner, value, quoted);
        }
        (T::List { inner }, Value::Array(values), Value::Array(quoted)) => {
            for (value, quoted) in values.iter_mut().zip(quoted) {
                take_decimals(inner, value, quoted);
            }
        }
        (T::Map { value: lt, .. }, Value::Object(values), Value::Object(quoted)) => {
            for (value, quoted) in values.values_mut().zip(quoted.values_mut()) {
                take_decimals(lt, value, quoted);
            }
        }
        (T::Struct { fields }, Value::Object(values), Value::Object(quoted)) => {
            for field in fields {
                let both = values.get_mut(&field.name).zip(quoted.get_mut(&field.name));
                if let Some((value, quoted)) = both {
                    take_decimals(&field.logical_type, value, quoted);
                }
            }
        }
        // Only objects and lists in a union can have decimals.
        (T::Union { variants }, Value::Object(_) | Value::Array(_), _) => {
            for (_, lt) in variants {
                take_decimals(lt, value, quoted);
            }
        }
        _ => {}
    }
}

/// Whether a type is a decimal, or has one inside.
fn has_decimals(lt: &LogicalType) -> bool {
    use LogicalType as T;
    match lt {
        T::Decimal128 { .. } | T::Decimal256 { .. } => true,
        T::Nullable { inner } | T::List { inner } | T::Dictionary { inner } => has_decimals(inner),
        T::Map { value, .. } => has_decimals(value),
        T::Struct { fields } => fields.iter().any(|f| has_decimals(&f.logical_type)),
        T::Union { variants } => variants.iter().any(|(_, lt)| has_decimals(lt)),
        _ => false,
    }
}

fn has_large_float(value: &Value) -> bool {
    match value {
        Value::Number(n) => is_large_float(n),
        Value::Array(items) => items.iter().any(has_large_float),
        Value::Object(fields) => fields.values().any(has_large_float),
        _ => false,
    }
}

/// Whether a number is a float that is too large for 64-bit integers.
fn is_large_float(number: &Number) -> bool {
    let float = number.as_f64().filter(|_| number.is_f64());
    float.is_some_and(|float| float.abs() >= 2f64.powi(63))
}

/// Whether `text` is an integer that is too large for 64 bits.
fn is_large_integer(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let is_integer = digits.len() > 18 && digits.bytes().all(|b| b.is_ascii_digit());
    is_integer && text.parse::<i64>().is_err() && text.parse::<u64>().is_err()
}

/// Put quotes around the numbers in `json` for which `is_long` is true, and which lose digits
/// as a float. `None` if there are none.
fn quote_numbers(json: &str, is_long: impl Fn(&str) -> bool) -> Option<String> {
    let of_number = |b: u8| matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E');
    let loses_digits = |number: &str| {
        let float = || Number::from_f64(number.parse().ok()?);
        is_long(number) && float().is_some_and(|f| digits(&f.to_string()).ne(digits(number)))
    };
    let mut quoted = String::new();
    // Where the part of `json` starts that is not in `quoted`.
    let mut rest = 0;
    let mut position = 0;
    while let Some(byte) = json.as_bytes().get(position) {
        match byte {
            b'"' => position += 1 + string_len(&json[position + 1..]),
            b'-' | b'0'..=b'9' => {
                let number = &json[position..];
                let len = number.bytes().take_while(|&b| of_number(b)).count();
                if loses_digits(&number[..len]) {
                    quoted.extend([&json[rest..position], "\"", &number[..len], "\""]);
                    rest = position + len;
                }
                position += len;
            }
            _ => position += 1,
        }
    }
    (rest > 0).then(|| quoted + &json[rest..])
}

/// The length of a JSON string with its last quote. `json` starts after the first one.
fn string_len(json: &str) -> usize {
    let mut escaped = false;
    let end = json.bytes().position(|byte| {
        let end = byte == b'"' && !escaped;
        escaped = byte == b'\\' && !escaped;
        end
    });
    end.map_or(json.len(), |end| end + 1)
}

/// The digits of a number, without the zeros at both ends.
fn digits(number: &str) -> impl Iterator<Item = char> {
    let (mantissa, _) = number.split_once(['e', 'E']).unwrap_or((number, ""));
    let digits = mantissa.trim_matches(['-', '0', '.']);
    digits.chars().filter(|&c| c != '.')
}

/// An error of `serde_json` in the part of `text` that begins at `at`. `cut` says what is
/// wrong if the text ends too early.
fn with_place(
    error: serde_json::Error,
    text: &str,
    at: usize,
    first_line: usize,
    cut: &str,
) -> ProtiumError {
    // `serde_json` counts lines and bytes from `at` on.
    let (line, column) = (error.line(), error.column());
    let error = error.to_string();
    let place = format!(" at line {line} column {column}");
    let reason = error.strip_suffix(&place).unwrap_or(&error);
    // The name of the column may come first.
    let reason = match reason.split_once("EOF while parsing") {
        Some((column, _)) => format!("{column}{cut}"),
        None => reason.to_owned(),
    };
    let lines = text[at..].split_inclusive('\n').map(str::len);
    let end = at + lines.take(line.saturating_sub(1)).sum::<usize>() + column;
    error_before(text, end, first_line, &reason)
}

/// An error at the character of `text` that ends at `end`. The first line of `text` is line
/// `first_line` of a file.
fn error_before(text: &str, end: usize, first_line: usize, reason: &str) -> ProtiumError {
    let before = text.char_indices().take_while(|(start, _)| *start < end);
    let (line, character) = before.fold((first_line, 0), |(line, n), (_, c)| match c {
        '\n' => (line + 1, 0),
        _ => (line, n + 1),
    });
    ProtiumError::Format(format!(
        "JSON error at line {line}, character {character}: {reason}"
    ))
}

/// Reads a [`Value`] like `serde_json`, but fails for a name that is in an object twice,
/// where `serde_json` keeps the last value.
#[derive(Clone, Copy)]
struct ValueReader {
    /// How many objects and arrays are around the value: 0 for a record.
    depth: usize,
}

type Parsed<E> = std::result::Result<Value, E>;

impl ValueReader {
    /// The reader for the values inside of an object or array.
    fn inner<E: Error>(self) -> std::result::Result<Self, E> {
        if self.depth > JSON_MAX_DEPTH {
            return Err(E::custom(format!(
                "its value is nested more than {MAX_NESTED_DEPTH} levels deep"
            )));
        }
        let depth = self.depth + 1;
        Ok(Self { depth })
    }
}

impl<'de> DeserializeSeed<'de> for ValueReader {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, value: D) -> Parsed<D::Error> {
        value.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ValueReader {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Parsed<E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Parsed<E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Parsed<E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Parsed<E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Parsed<E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Parsed<E> {
        Ok(value.into())
    }

    fn visit_string<E>(self, value: String) -> Parsed<E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Parsed<A::Error> {
        let inner = self.inner()?;
        let mut array = Vec::new();
        while let Some(item) = items.next_element_seed(inner)? {
            array.push(item);
        }
        Ok(Value::Array(array))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Parsed<A::Error> {
        let inner = self.inner()?;
        let mut object = Map::new();
        while let Some(name) = fields.next_key::<String>()? {
            let value = match fields.next_value_seed(inner) {
                // The fields of the records are the columns.
                Err(e) if self.depth == 0 => {
                    return Err(A::Error::custom(format!("column '{name}': {e}")));
                }
                value => value?,
            };
            match object.entry(name) {
                Entry::Vacant(place) => place.insert(value),
                Entry::Occupied(field) => {
                    let reason = format!("an object has the name '{}' twice", field.key());
                    return Err(A::Error::custom(reason));
                }
            };
        }
        Ok(Value::Object(object))
    }
}

// ---------------------------------------------------------------------------
// Type inference internals
// ---------------------------------------------------------------------------

/// Which basic JSON value kinds have been seen for one field.
///
/// Objects and arrays are tracked separately because merging their inner
/// structure requires recursive inference. `ArrAcc` is `Box`ed to break the
/// recursive type cycle (`FieldAcc → ArrAcc → FieldAcc`).
#[derive(Debug, Default)]
struct FieldAcc {
    seen_bool: bool,
    seen_int: bool,
    /// An integer that an `f64` may round.
    seen_wide_int: bool,
    /// An integer that is too large for an `i64`.
    seen_u64: bool,
    seen_negative: bool,
    seen_float: bool,
    seen_str: bool,
    /// A string that is not a UUID.
    seen_text: bool,
    /// A float or a string that is not an integer too large for 64 bits.
    seen_no_large_int: bool,
    seen_null: bool,
    obj_acc: Option<ObjAcc>,
    arr_acc: Option<Box<ArrAcc>>,
    /// Number of records in which this field appeared (used to detect
    /// fields that are absent in some records → nullable).
    record_count: usize,
}

/// Accumulator for nested JSON object fields.
#[derive(Debug, Default)]
struct ObjAcc {
    /// In the order in which they appeared.
    fields: Vec<(String, FieldAcc)>,
    /// The position of every name in `fields`.
    positions: HashMap<String, usize>,
    total_records: usize,
}

/// Accumulator for JSON array element types.
///
/// `inner` is `Box`ed to break the recursive cycle `FieldAcc → ArrAcc → FieldAcc`.
#[derive(Debug, Default)]
struct ArrAcc {
    inner: Box<FieldAcc>,
}

impl ObjAcc {
    /// Take one object into account.
    ///
    /// A field that is missing here is nullable: its `record_count` stays below
    /// `total_records`.
    fn observe(&mut self, obj: &Map<String, Value>) {
        self.total_records += 1;
        for (place, (name, value)) in obj.iter().enumerate() {
            // Most objects have the same fields in the same order.
            let same = |(field, _): &(String, FieldAcc)| field == name;
            let known = if self.fields.get(place).is_some_and(same) {
                Some(place)
            } else {
                self.positions.get(name).copied()
            };
            let position = known.unwrap_or_else(|| {
                self.positions.insert(name.clone(), self.fields.len());
                self.fields.push((name.clone(), FieldAcc::default()));
                self.fields.len() - 1
            });
            if let Some((_, field)) = self.fields.get_mut(position) {
                field.observe(value);
                field.record_count += 1;
            }
        }
    }
}

impl FieldAcc {
    fn int_type(&self) -> LogicalType {
        let data_type = if self.seen_u64 {
            DataType::U64
        } else {
            DataType::I64
        };
        LogicalType::Primitive { data_type }
    }

    fn observe(&mut self, v: &Value) {
        match v {
            Value::Null => self.seen_null = true,
            Value::Bool(_) => self.seen_bool = true,
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    self.seen_int = true;
                    let size = n.as_i64().map_or(u64::MAX, i64::unsigned_abs);
                    self.seen_wide_int |= size > MAX_EXACT_F64;
                    self.seen_u64 |= !n.is_i64();
                    self.seen_negative |= n.as_i64().is_some_and(i64::is_negative);
                } else {
                    self.seen_float = true;
                    self.seen_no_large_int |= !is_large_float(n);
                }
            }
            Value::String(s) => {
                self.seen_str = true;
                self.seen_text = self.seen_text || !is_uuid(s);
                self.seen_no_large_int = self.seen_no_large_int || !is_large_integer(s);
            }
            Value::Object(obj) => {
                self.obj_acc
                    .get_or_insert_with(ObjAcc::default)
                    .observe(obj);
            }
            Value::Array(arr) => {
                let acc = self
                    .arr_acc
                    .get_or_insert_with(|| Box::new(ArrAcc::default()));
                for elem in arr {
                    acc.inner.observe(elem);
                }
            }
        }
    }

    /// Convert the accumulated information to a [`LogicalType`].
    fn to_logical_type(&self, total_records: usize, max_union_variants: usize) -> LogicalType {
        let has_null = self.seen_null || (total_records > 0 && self.record_count < total_records);

        // Collect distinct non-null "kinds".
        let has_obj = self.obj_acc.is_some();
        let has_arr = self.arr_acc.is_some();

        let scalar_count = usize::from(self.seen_bool)
            + usize::from(self.seen_int)
            + usize::from(self.seen_float)
            + usize::from(self.seen_str);

        let total_kinds = scalar_count + usize::from(has_obj) + usize::from(has_arr);

        // No type of numbers has both, so all values are texts, as in CSV files.
        let texts = self.seen_negative && self.seen_u64 && !has_obj && !has_arr;

        let leaf = if total_kinds == 0 || texts {
            // Only nulls seen, or texts.
            LogicalType::Utf8
        } else if total_kinds == 1 {
            // Single non-null type.
            if has_obj {
                if let Some(acc) = self.obj_acc.as_ref() {
                    obj_acc_to_struct(acc, max_union_variants)
                } else {
                    LogicalType::Utf8
                }
            } else if has_arr {
                if let Some(acc) = self.arr_acc.as_ref() {
                    let inner = acc.inner.to_logical_type(0, max_union_variants);
                    LogicalType::List {
                        inner: Box::new(inner),
                    }
                } else {
                    LogicalType::Utf8
                }
            } else if self.seen_str && !self.seen_text {
                LogicalType::Uuid
            } else if self.seen_int {
                self.int_type()
            } else if self.seen_float {
                LogicalType::Primitive {
                    data_type: DataType::F64,
                }
            } else if self.seen_bool {
                LogicalType::Bool
            } else {
                LogicalType::Utf8
            }
        } else if total_kinds <= max_union_variants {
            let numbers = self.seen_int && self.seen_float && total_kinds == 2;
            let float_or_text = self.seen_float && self.seen_str && total_kinds == 2;
            if numbers && !self.seen_wide_int {
                LogicalType::Primitive {
                    data_type: DataType::F64,
                }
            } else if float_or_text && !self.seen_no_large_int {
                LogicalType::Utf8
            } else {
                // Incompatible types → Union (variant count ≤ max).
                build_union(self, max_union_variants)
            }
        } else {
            // Too many variants → fall back to Utf8.
            LogicalType::Utf8
        };

        if has_null {
            LogicalType::Nullable {
                inner: Box::new(leaf),
            }
        } else {
            leaf
        }
    }
}

fn obj_acc_to_struct(acc: &ObjAcc, max_union_variants: usize) -> LogicalType {
    let fields: Vec<FieldSpec> = acc
        .fields
        .iter()
        .map(|(name, field_acc)| {
            let lt = field_acc.to_logical_type(acc.total_records, max_union_variants);
            let enc = default_encodings(&lt);
            FieldSpec::new(name.clone(), lt, enc)
        })
        .collect();
    record_type(fields)
}

/// Build a Union from a multi-kind [`FieldAcc`].
///
/// Variant names use stable identifiers that become wire-frozen in the Protium schema.
fn build_union(acc: &FieldAcc, max_union_variants: usize) -> LogicalType {
    let mut variants: Vec<(String, LogicalType)> = Vec::new();
    if acc.seen_bool {
        variants.push(("bool".into(), LogicalType::Bool));
    }
    if acc.seen_int {
        variants.push(("int".into(), acc.int_type()));
    }
    if acc.seen_float {
        variants.push((
            "float".into(),
            LogicalType::Primitive {
                data_type: DataType::F64,
            },
        ));
    }
    if acc.seen_str {
        variants.push(("string".into(), LogicalType::Utf8));
    }
    if let Some(obj) = &acc.obj_acc {
        variants.push(("object".into(), obj_acc_to_struct(obj, max_union_variants)));
    }
    if let Some(arr) = &acc.arr_acc {
        let inner = arr.inner.to_logical_type(0, max_union_variants);
        variants.push((
            "array".into(),
            LogicalType::List {
                inner: Box::new(inner),
            },
        ));
    }
    if variants.len() > max_union_variants {
        return LogicalType::Utf8;
    }
    LogicalType::Union { variants }
}

// ---------------------------------------------------------------------------
// Top-level column accumulation
// ---------------------------------------------------------------------------

fn columns_from_acc(acc: &ObjAcc, opts: &JsonInferOptions) -> Vec<ColumnSpec> {
    acc.fields
        .iter()
        .map(|(name, field_acc)| {
            let lt = field_acc.to_logical_type(acc.total_records, opts.max_union_variants);
            let enc = default_encodings(&lt);
            ColumnSpec::new(name.clone(), lt, enc)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// JSON / NDJSON writer
// ---------------------------------------------------------------------------

/// Write a Protium schema + columns to NDJSON format (one JSON object per line).
///
/// Each row is emitted as `{"col1": value, "col2": value, ...}\n`.
/// Column order matches `schema.columns`.
///
/// ## Value encoding
///
/// | Protium type | JSON form |
/// |---|---|
/// | `Primitive(int)` | JSON number |
/// | `Primitive(float)` | JSON number (NaN and infinity → `null`) |
/// | `Utf8` | JSON string |
/// | `Binary` | JSON string (lowercase hex) |
/// | `Decimal128`, `Decimal256` | JSON string with all the fractional digits of its scale |
/// | `Date` | JSON string, `YYYY-MM-DD` |
/// | `Datetime` | JSON string, `YYYY-MM-DDTHH:MM:SSZ`, with fractional seconds in the column's unit when there are any |
/// | `Time`, `Duration` | JSON string, `HH:MM:SS`, with fractional seconds likewise |
/// | `Uuid` | JSON string in lower case with hyphens |
/// | `Nullable<T>` | `null` or T's form |
/// | `Struct` | JSON object |
/// | `List<T>` | JSON array |
/// | `Map<K,V>` | JSON object (keys coerced to string), with a name twice if the map has a key twice |
/// | `Union` | `{"variant_name": value}` |
///
/// # Errors
///
/// Returns [`ProtiumError::Schema`] if a column in `schema` is missing from
/// `columns` or if row counts are inconsistent.
pub fn write_json<W: std::io::Write>(
    schema: &Schema,
    columns: &std::collections::HashMap<String, crate::LogicalColumn>,
    mut writer: W,
) -> crate::Result<()> {
    use crate::ProtiumError;
    use serde::Serializer;
    use std::io::Write as IoWrite;

    // Resolve columns in schema order.
    let cols: Vec<(&str, &crate::LogicalColumn, &LogicalType)> = schema
        .columns
        .iter()
        .map(|spec| {
            let lc = columns
                .get(&spec.name)
                .ok_or_else(|| ProtiumError::Schema {
                    column: spec.name.clone(),
                    reason: "column present in schema but missing from data map".into(),
                })?;
            Ok((spec.name.as_str(), lc, &spec.logical_type))
        })
        .collect::<crate::Result<_>>()?;

    if cols.is_empty() {
        return Ok(());
    }

    let row_count = cols[0].1.row_count();
    for (name, lc, _) in &cols {
        if lc.row_count() != row_count {
            return Err(ProtiumError::Schema {
                column: (*name).to_string(),
                reason: format!(
                    "row count mismatch: expected {row_count}, got {}",
                    lc.row_count()
                ),
            });
        }
    }

    let views: Vec<(&str, RowView<'_>)> = cols
        .iter()
        .map(|(name, lc, lt)| Ok((*name, RowView::new(lc, lt)?)))
        .collect::<crate::Result<_>>()?;
    let mut line = Vec::new();
    for row in 0..row_count {
        line.clear();
        let values = views
            .iter()
            .map(|(name, view)| (name, JsonValue { view, row }));
        serde_json::Serializer::new(&mut line)
            .collect_map(values)
            .map_err(|e| ProtiumError::Format(format!("JSON serialisation error: {e}")))?;
        line.push(b'\n');
        IoWrite::write_all(&mut writer, &line).map_err(ProtiumError::Io)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests for write_json
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColumnData, ColumnSpec, DataType, LogicalColumn, LogicalType, Schema};
    use std::collections::HashMap;

    fn ndjson_rows(output: &[u8]) -> Vec<serde_json::Value> {
        String::from_utf8_lossy(output)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn write_json_basic() {
        use crate::schema::encodings::default_encodings;
        let lt_i64 = LogicalType::Primitive {
            data_type: DataType::I64,
        };
        let lt_utf8 = LogicalType::Utf8;
        let schema = Schema::new(vec![
            ColumnSpec::new("id".to_string(), lt_i64.clone(), default_encodings(&lt_i64)),
            ColumnSpec::new(
                "label".to_string(),
                lt_utf8.clone(),
                default_encodings(&lt_utf8),
            ),
        ]);
        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "id".to_string(),
            LogicalColumn::Primitive(ColumnData::I64(vec![10, 20])),
        );
        cols.insert(
            "label".to_string(),
            LogicalColumn::utf8(["x", "y"]).unwrap(),
        );

        let mut out = Vec::new();
        write_json(&schema, &cols, &mut out).unwrap();
        let rows = ndjson_rows(&out);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], serde_json::json!(10));
        assert_eq!(rows[0]["label"], serde_json::json!("x"));
        assert_eq!(rows[1]["id"], serde_json::json!(20));
    }

    #[test]
    fn write_json_nullable_null_cell() {
        use crate::schema::encodings::default_encodings;
        let lt = LogicalType::Nullable {
            inner: Box::new(LogicalType::Primitive {
                data_type: DataType::I32,
            }),
        };
        let schema = Schema::new(vec![ColumnSpec::new(
            "val".to_string(),
            lt.clone(),
            default_encodings(&lt),
        )]);
        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "val".to_string(),
            LogicalColumn::Nullable {
                present: vec![true, false, true],
                value: Box::new(LogicalColumn::Primitive(ColumnData::I32(vec![1, 3]))),
            },
        );

        let mut out = Vec::new();
        write_json(&schema, &cols, &mut out).unwrap();
        let rows = ndjson_rows(&out);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["val"], serde_json::json!(1));
        assert_eq!(rows[1]["val"], serde_json::Value::Null);
        assert_eq!(rows[2]["val"], serde_json::json!(3));
    }

    /// So that an array takes little more memory than its text.
    #[test]
    fn records_are_read_one_at_a_time() {
        for (open, between, close) in [("", "\n", ""), ("[", ",", "]"), ("\n [\n", ",\n", "\n]\n")]
        {
            let read = |records: &[&str], max_records| {
                let json = format!("{open}{}{close}", records.join(between));
                let mut ids = Vec::new();
                let result = for_each_record(json.as_bytes(), None, max_records, |record| {
                    ids.push(record["id"].to_string());
                    match record["id"] == 3 {
                        true => Err(ProtiumError::Format("three".into())),
                        false => Ok(()),
                    }
                });
                let error = result.err().map(|e| e.to_string());
                (ids.concat(), error.unwrap_or_default())
            };
            let (one, two) = (r#"{"id":1}"#, r#"{"id":2}"#);
            assert_eq!(read(&[], 9), Default::default());
            assert_eq!(read(&[one, two], 9), ("12".into(), String::new()));
            assert_eq!(read(&[one, two, "3"], 2), ("12".into(), String::new()));

            let (ids, error) = read(&[one, two, "{", one], 9);
            assert_eq!(ids, "12", "{error}");
            assert!(error.contains("JSON error at line"), "{error}");
            let (ids, error) = read(&[one, two, "3", one], 9);
            assert_eq!(ids, "12", "{error}");
            assert!(error.contains("object"), "{error}");
            // The errors of the function come out as they are.
            let stopped = read(&[one, r#"{"id":3}"#, two, "{"], 9);
            assert_eq!(stopped, ("13".into(), "file format: three".into()));
        }
    }

    #[test]
    fn errors_name_the_line_and_the_character() {
        for (json, place) in [
            (&b"{\"a\":1\n{\"a\":2}\n"[..], "at line 1, character 6: "),
            (b"{}\n\n {\"\xc3\xa4\":x}\r\n", "at line 3, character 7: "),
            (b"\n[{},\n {}\r\n\n", "at line 3, character 3: "),
            // Bytes that are not text.
            (b"{}\n\n{\"a\":\"\xff\"}\n", "at line 3: "),
            (b"\n[{},\n{\"a\":\"\xff\"}]\n", "after line 2: "),
        ] {
            let result = for_each_record(json, None, usize::MAX, |_| Ok::<_, ProtiumError>(()));
            let error = result.unwrap_err().to_string();
            assert!(error.contains(&format!("JSON error {place}")), "{error}");
        }
    }

    #[test]
    fn white_space_is_allowed_between_objects_and_nothing_else() {
        let count = |json: &str| {
            let mut records = 0;
            let result = for_each_record(json.as_bytes(), None, usize::MAX, |_| {
                records += 1;
                Ok::<_, ProtiumError>(())
            });
            result.map(|()| records).map_err(|e| e.to_string())
        };
        for (json, records) in [
            ("", 0),
            ("[]", 0),
            (" [ \n] \n\n", 0),
            ("[{}]", 1),
            ("\t[ {}\r\n,\n\n{\"a\":[{},[]]} , {} ]\n", 3),
            ("{}\n\n {} \r\n{}", 3),
        ] {
            assert_eq!(count(json), Ok(records), "{json:?}");
        }
        let separator = "expected `,` or `]` after an object";
        for (json, line, character, reason) in [
            ("[{} {}]", 1, 5, separator),
            ("[{},\n{\"ä\":\"ü\"}\n ;{}]", 3, 2, separator),
            ("[{},]", 1, 5, "expected value"),
            ("[,{}]", 1, 2, "expected value"),
            ("[{}]\n\n]", 3, 1, "there is more after the array"),
            ("[{}],{}", 1, 5, "there is more after the array"),
            ("{}\n{}{}", 2, 3, "there is more after the object"),
            ("\u{a0}[{}]é", 1, 6, "there is more after the array"),
            ("\u{a0}{}", 1, 1, "expected value"),
        ] {
            let error = format!("JSON error at line {line}, character {character}: {reason}");
            assert_eq!(
                count(json),
                Err(format!("file format: {error}")),
                "{json:?}"
            );
        }
    }

    /// Many programs write objects like that, to be read by people.
    #[test]
    fn errors_for_objects_that_do_not_end_say_what_to_do() {
        let one_line = "the object does not end in this line; write every object on one line, or \
                        all of them in one array";
        for (json, error) in [
            ("{\n  \"a\": 1\n}\n", format!("character 1: {one_line}")),
            (
                "{\"a\": {\n  \"b\": 1}}\n",
                format!("character 7: column 'a': {one_line}"),
            ),
            (
                "[{\"a\": 1},",
                "character 10: the file ends inside of the array".into(),
            ),
            (
                "[{\"a\": \"x",
                "character 9: column 'a': the file ends inside of the array".into(),
            ),
        ] {
            let result = for_each_record(json.as_bytes(), None, usize::MAX, |_| {
                Ok::<_, ProtiumError>(())
            });
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("file format: JSON error at line 1, {error}")
            );
        }
    }

    /// Programs for Windows write one.
    #[test]
    fn a_byte_order_mark_is_not_a_part_of_the_first_record() {
        for (json, count) in [
            ("\u{feff}{\"a\":1}\n{\"a\":1}\n", 2),
            ("\u{feff}[{\"a\":1}]", 1),
            ("\u{feff}\n{\"a\":1}", 1),
        ] {
            let mut records = Vec::new();
            for_each_record(json.as_bytes(), None, usize::MAX, |record| {
                records.push(serde_json::to_string(&record)?);
                Ok::<_, ProtiumError>(())
            })
            .unwrap();
            assert_eq!(records, vec!["{\"a\":1}"; count]);
        }
    }

    /// Parquet files can have maps like that.
    #[test]
    fn entries_of_a_map_with_the_same_key_are_all_written() {
        let lt = LogicalType::Map {
            key: Box::new(LogicalType::Utf8),
            value: Box::new(LogicalType::Bool),
        };
        let schema = Schema::new(vec![ColumnSpec::new("m", lt, vec![])]);
        let map = LogicalColumn::Map {
            offsets: vec![0, 0, 3],
            keys: Box::new(LogicalColumn::utf8(["a", "b", "a"]).unwrap()),
            values: Box::new(LogicalColumn::Bool(vec![true, true, false])),
        };
        let mut out = Vec::new();
        write_json(&schema, &HashMap::from([("m".to_owned(), map)]), &mut out).unwrap();
        let want = "{\"m\":{}}\n{\"m\":{\"a\":true,\"b\":true,\"a\":false}}\n";
        assert_eq!(String::from_utf8(out).unwrap(), want);
    }
}
