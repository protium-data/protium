//! CSV → Protium [`crate::Schema`] type inferrer.
//!
//! # Feature flag: `schema-csv`
//!
//! ```toml
//! protium = { version = "0.2", features = ["schema-csv"] }
//! ```
//!
//! # Algorithm
//!
//! Reads the **entire** CSV, so that the type of a column fits all of its values. To get
//! one schema for several files, use [`crate::schema::csv::CsvInferrer`].
//! The first type that holds for every non-null value of a column is taken:
//!
//! 1. Integers that an `i64` gives back as they are written → `DataType::I64`
//! 2. Numbers → `DataType::F64`
//! 3. UUIDs in lower case with hyphens → `LogicalType::Uuid`
//! 4. Anything else → `LogicalType::Utf8`
//!
//! Integers that a number type would change make the column `Utf8`: those with leading
//! zeros or a plus sign (`007`, `+49`), those too long for an `i64`, and those beyond
//! 2^53 in a column that also has fractions. So do numbers that are out of the range of
//! an `f64`, such as `1e400`.
//!
//! A column without a name in the header is called `col_0`, `col_1`, … after its
//! position; see [`crate::schema::csv::column_names`].
//!
//! Blank lines are not rows. The fields that a short row does not have are empty, and a
//! row with more fields than the first line is an error, unless the additional ones are
//! empty.
//!
//! Default null sentinels: `""`, `"NULL"`, `"null"`, `"NA"`.
//!
//! # Limitations
//!
//! * Only flat schemas — no nested types inferred from CSV values.
//! * All columns are either `Primitive(I64)`, `Primitive(F64)`, `Uuid` or `Utf8`.
//! * An all-null column defaults to `Utf8` (not enough information to infer).

use std::collections::HashSet;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;
use std::rc::Rc;

use crate::{
    ColumnData, ColumnSpec, DataType, LogicalColumn, LogicalType, ProtiumError, Result, Schema,
};

use super::columns_in_order;
use super::encodings::default_encodings;
use super::row_view::{JsonValue, PresenceIndex, RowView};
use super::text::number::{csv_float, is_canonical, is_in_range, is_integer};
use super::text::{hex_encode, is_uuid};

// ---------------------------------------------------------------------------
// Public options
// ---------------------------------------------------------------------------

/// Options controlling CSV schema inference.
#[derive(Debug, Clone)]
pub struct CsvInferOptions {
    /// Whether the first row is a header row with column names. Default: `true`.
    pub has_header: bool,
    /// Field delimiter byte. Default: `b','`.
    pub delimiter: u8,
    /// Values that are treated as null / missing. Default: `["", "NULL", "null", "NA"]`.
    pub null_values: Vec<String>,
}

impl Default for CsvInferOptions {
    fn default() -> Self {
        Self {
            has_header: true,
            delimiter: b',',
            null_values: vec![
                String::new(),
                "NULL".to_string(),
                "null".to_string(),
                "NA".to_string(),
            ],
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Infer a Protium [`Schema`] from a CSV file at `path`.
///
/// Uses the default inference options.
///
/// # Errors
///
/// Returns [`ProtiumError::Io`] if the file cannot be opened, [`ProtiumError::Format`]
/// for CSV parse errors, or [`ProtiumError::Schema`] if the resulting schema
/// fails validation.
pub fn schema_from_csv(path: &Path) -> Result<Schema> {
    schema_from_csv_with_options(path, &CsvInferOptions::default())
}

/// Infer a Protium [`Schema`] from a CSV file with custom [`CsvInferOptions`].
pub fn schema_from_csv_with_options(path: &Path, opts: &CsvInferOptions) -> Result<Schema> {
    let mut inferrer = CsvInferrer::new(opts.clone());
    inferrer.add_reader(File::open(path)?)?;
    inferrer.schema()
}

/// Infer a Protium [`Schema`] from an in-memory CSV string.
///
/// Equivalent to [`schema_from_csv`] but accepts the CSV data as a `&str`.
/// Primarily used in tests and when the CSV is already loaded into memory.
pub fn schema_from_csv_str(csv: &str) -> Result<Schema> {
    schema_from_csv_str_with_options(csv, &CsvInferOptions::default())
}

/// Infer a Protium [`Schema`] from an in-memory CSV string with custom options.
pub fn schema_from_csv_str_with_options(csv: &str, opts: &CsvInferOptions) -> Result<Schema> {
    let mut inferrer = CsvInferrer::new(opts.clone());
    inferrer.add(csv)?;
    inferrer.schema()
}

/// Read CSV from `input`, which needs no buffer. Rows can have different numbers of fields.
///
/// # Errors
///
/// Returns [`ProtiumError::Io`] if the start of `input` cannot be read.
// Public only for the program, which is a crate of its own.
#[doc(hidden)]
pub fn reader(
    mut input: impl Read,
    delimiter: u8,
    has_headers: bool,
) -> Result<csv::Reader<impl Read>> {
    // The csv crate finds no rows if the first read, from a pipe, gives a byte order mark and
    // nothing else. A mark has three bytes.
    let mut start = Vec::new();
    input.by_ref().take(4).read_to_end(&mut start)?;
    Ok(csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(has_headers)
        .flexible(true)
        .from_reader(Cursor::new(start).chain(input)))
}

/// The column names for the fields of a CSV header.
///
/// These are the fields themselves, except that an empty one, which a schema cannot
/// have, becomes `col_` and its position, counted from 0. Programs that write the row
/// numbers of a table often leave the name of that column empty.
pub fn column_names<'a>(header: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let header: Vec<&str> = header.into_iter().collect();
    header
        .iter()
        .enumerate()
        .map(|(i, &field)| {
            let mut name = field.to_string();
            if name.is_empty() {
                name = format!("col_{i}");
                while header.contains(&name.as_str()) {
                    name.push('_');
                }
            }
            name
        })
        .collect()
}

/// Check that a row has no more fields than the first line, which has one for each of the
/// `columns`. Additional fields may be empty: some programs end every row with a
/// delimiter.
///
/// `row` is the number of the row, for the message.
///
/// # Errors
///
/// Returns [`ProtiumError::Format`] if there is a value without a column.
// Public only for the program, which is a crate of its own.
#[doc(hidden)]
pub fn check_fields(row: usize, record: &csv::StringRecord, columns: usize) -> Result<()> {
    let fields = record.len();
    if fields <= columns || record.iter().skip(columns).all(str::is_empty) {
        return Ok(());
    }
    Err(ProtiumError::Format(format!(
        "row {row} has {fields} fields, but the first line has {columns}. Check the \
         delimiter, and put texts that contain it in quotes"
    )))
}

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

/// Column type accumulator.
///
/// Tracks the widest type that has been inferred from non-null values and
/// whether any null sentinel was seen.
#[derive(Debug)]
struct ColState {
    has_null: bool,
    /// Whether there is an integer that an `f64` may round.
    has_wide_int: bool,
    kind: ScalarKind,
}

/// Type tag for a CSV column — ordered from most specific to least specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarKind {
    /// No non-null values seen yet (column might be all-null).
    None,
    /// All non-null values are integers that an `i64` gives back unchanged.
    Int,
    /// Some non-null values need `f64` but not wider.
    Float,
    /// All non-null values are UUIDs.
    Uuid,
    /// At least one value requires a string representation.
    Utf8,
}

impl ColState {
    fn new() -> Self {
        Self {
            has_null: false,
            has_wide_int: false,
            kind: ScalarKind::None,
        }
    }

    /// Update state for a single cell value.
    fn update(&mut self, value: &str, null_values: &[String]) {
        if null_values.iter().any(|nv| nv == value) {
            self.has_null = true;
            return;
        }
        if self.kind == ScalarKind::Utf8 {
            return;
        }
        let new_kind = if is_integer(value) {
            match value.parse::<i64>() {
                Ok(n) if is_canonical(value) => {
                    self.has_wide_int |= n.unsigned_abs() > MAX_EXACT_F64;
                    ScalarKind::Int
                }
                _ => ScalarKind::Utf8,
            }
        } else if value.parse().is_ok_and(|float| is_in_range(value, float)) {
            ScalarKind::Float
        } else if is_uuid(value) {
            ScalarKind::Uuid
        } else {
            ScalarKind::Utf8
        };
        self.kind = match (self.kind, new_kind) {
            (ScalarKind::None, k) => k,
            (ScalarKind::Int, ScalarKind::Int) => ScalarKind::Int,
            (ScalarKind::Uuid, ScalarKind::Uuid) => ScalarKind::Uuid,
            (ScalarKind::Int, ScalarKind::Float)
            | (ScalarKind::Float, ScalarKind::Int)
            | (ScalarKind::Float, ScalarKind::Float) => ScalarKind::Float,
            _ => ScalarKind::Utf8,
        };
    }

    fn to_logical_type(&self) -> LogicalType {
        let leaf = match self.kind {
            ScalarKind::Int => LogicalType::Primitive {
                data_type: DataType::I64,
            },
            ScalarKind::Float if !self.has_wide_int => LogicalType::Primitive {
                data_type: DataType::F64,
            },
            ScalarKind::Uuid => LogicalType::Uuid,
            // Also for columns without any value.
            ScalarKind::Float | ScalarKind::Utf8 | ScalarKind::None => LogicalType::Utf8,
        };
        if self.has_null {
            LogicalType::Nullable {
                inner: Box::new(leaf),
            }
        } else {
            leaf
        }
    }
}

/// Integers up to here have an exact `f64`.
const MAX_EXACT_F64: u64 = 1 << 53;

/// Infers one [`Schema`] for the rows of several CSV files.
///
/// The type of a column fits its values in all files. A column that some files do not
/// have is nullable.
#[derive(Debug)]
pub struct CsvInferrer {
    opts: CsvInferOptions,
    columns: Vec<(String, ColState)>,
    files: usize,
}

impl CsvInferrer {
    /// Create an inferrer that has not seen any file.
    pub fn new(opts: CsvInferOptions) -> Self {
        Self {
            opts,
            columns: Vec::new(),
            files: 0,
        }
    }

    /// Take the rows of one more file into account.
    pub fn add(&mut self, csv: &str) -> Result<()> {
        self.add_reader(csv.as_bytes())
    }

    /// Like [`CsvInferrer::add`], but keeps only one row in memory. `csv` needs no buffer.
    pub fn add_reader(&mut self, csv: impl Read) -> Result<()> {
        let opts = &self.opts;
        let mut reader = reader(csv, opts.delimiter, opts.has_header)?;
        // Without a header, this is the first row, which is read as a row too.
        let first = reader
            .headers()
            .map_err(|e| ProtiumError::Format(format!("CSV header error: {e}")))?;
        let names = if opts.has_header {
            column_names(first)
        } else {
            (0..first.len()).map(|i| format!("col_{i}")).collect()
        };
        if names.is_empty() {
            return Err(ProtiumError::Schema {
                column: "<csv>".into(),
                reason: "CSV has no columns (empty input or header with no fields)".into(),
            });
        }
        let places = places(&mut self.columns, names, self.files > 0);
        self.files += 1;

        let parse_error =
            |row, e| ProtiumError::Format(format!("CSV parse error at row {row}: {e}"));
        let mut record = csv::StringRecord::new();
        let mut row = 1;
        while reader
            .read_record(&mut record)
            .map_err(|e| parse_error(row, e))?
        {
            check_fields(row, &record, places.len())?;
            row += 1;
            for (i, &place) in places.iter().enumerate() {
                // Fields that a short row does not have are null.
                let field = record.get(i).unwrap_or("");
                if let Some((_, state)) = self.columns.get_mut(place) {
                    state.update(field, &opts.null_values);
                }
            }
        }
        Ok(())
    }

    /// The schema for the files so far.
    pub fn schema(&self) -> Result<Schema> {
        let columns = self.columns.iter().map(|(name, state)| {
            let lt = state.to_logical_type();
            let encodings = default_encodings(&lt);
            ColumnSpec::new(name.clone(), lt, encodings)
        });
        let schema = Schema::new(columns.collect());
        schema.validate()?;
        Ok(schema)
    }
}

/// The positions in `columns` of the columns of a file. New ones are added at the end.
/// Columns that only some files have become nullable.
fn places(columns: &mut Vec<(String, ColState)>, names: Vec<String>, more: bool) -> Vec<usize> {
    let known = columns.len();
    let mut found = vec![false; known];
    let mut places = Vec::with_capacity(names.len());
    for name in names {
        let place = columns[..known].iter().position(|(n, _)| *n == name);
        // A second column with the same name is added too. The schema is then invalid.
        let place = place.filter(|&i| !std::mem::replace(&mut found[i], true));
        places.push(place.unwrap_or(columns.len()));
        if place.is_none() {
            let mut state = ColState::new();
            state.has_null = more;
            columns.push((name, state));
        }
    }
    for ((_, state), found) in columns.iter_mut().zip(found) {
        state.has_null |= !found;
    }
    places
}

// ---------------------------------------------------------------------------
// CSV writer — options
// ---------------------------------------------------------------------------

/// Options for [`write_csv_with_options`].
#[derive(Debug, Clone)]
pub struct CsvWriteOptions {
    /// When `true`, return an error instead of JSON-stringifying [`LogicalColumn::List`],
    /// [`LogicalColumn::Map`], and [`LogicalColumn::Union`] columns, also inside of
    /// structs, dictionaries and values that can be null.
    ///
    /// [`LogicalColumn::Struct`] flattens to dotted sub-columns regardless of this flag,
    /// except in the values of a dictionary, which are JSON too.
    pub strict: bool,
    /// Field delimiter byte. Default: `b','`.
    pub delimiter: u8,
}

impl Default for CsvWriteOptions {
    fn default() -> Self {
        Self {
            strict: false,
            delimiter: b',',
        }
    }
}

// ---------------------------------------------------------------------------
// CSV writer — internal flat column representation
// ---------------------------------------------------------------------------

/// A single flat CSV column produced by expanding the top-level schema.
///
/// For `Struct` types we recursively expand into one `FlatCol` per leaf field,
/// naming them `parent.field` (or `parent.middle.leaf` for deeper nesting).
/// For other types each top-level column maps to exactly one `FlatCol`.
struct FlatCol<'a> {
    /// Header label for this CSV column.
    header: String,
    /// The innermost column that supplies data for this flat column.
    source: RowView<'a>,
    /// The `Nullable<Struct>` wrappers around `source`, outermost first. Each
    /// one's bitmap is indexed by the rows its predecessor kept, so they are
    /// applied in order.
    gates: Vec<Rc<PresenceIndex<'a>>>,
}

impl FlatCol<'_> {
    /// Format the cell for logical row `row`; empty if any wrapper is null.
    fn cell_at(&self, row: usize) -> Result<String> {
        let mut idx = row;
        for gate in &self.gates {
            match gate.compact(idx) {
                Some(compacted) => idx = compacted,
                None => return Ok(String::new()),
            }
        }
        format_cell(&self.source, idx)
    }
}

/// Recursively flatten a top-level schema column into [`FlatCol`] entries.
///
/// `prefix` is the dotted name accumulated so far (column name at the top level).
///
/// For `Struct { fields }` we recurse into each field.  For
/// `Nullable { inner: Struct }` we recurse into each struct field carrying the
/// present bitmap along so all leaf sub-columns emit empty cells when the struct
/// row is null.  All other types produce exactly one `FlatCol`.
///
/// `gates` holds the presence index of every `Nullable<Struct>` wrapper entered
/// so far, outermost first.
fn flatten_column<'a>(
    prefix: &str,
    lc: &'a LogicalColumn,
    lt: &'a LogicalType,
    gates: &[Rc<PresenceIndex<'a>>],
    opts: &CsvWriteOptions,
    flat: &mut Vec<FlatCol<'a>>,
) -> Result<()> {
    match (lc, lt) {
        // ── Struct → recurse into fields (no extra nullability context) ───────
        (LogicalColumn::Struct { fields }, LogicalType::Struct { fields: types }) => {
            for ((field_name, field_col), spec) in fields.iter().zip(types) {
                let child_prefix = format!("{prefix}.{field_name}");
                flatten_column(
                    &child_prefix,
                    field_col,
                    &spec.logical_type,
                    gates,
                    opts,
                    flat,
                )?;
            }
        }

        // ── Nullable<Struct> → flatten struct fields, propagate nullability ──
        (LogicalColumn::Nullable { present, value }, LogicalType::Nullable { inner })
            if matches!(value.as_ref(), LogicalColumn::Struct { .. }) =>
        {
            // Leaf sub-columns must know when any enclosing struct row is null.
            let mut inner_gates = gates.to_vec();
            inner_gates.push(Rc::new(PresenceIndex::new(present)));
            flatten_column(prefix, value, inner, &inner_gates, opts, flat)?;
        }

        // ── Everything else → one flat column ────────────────────────────────
        // `format_cell` handles the other Nullable variants recursively.
        _ => {
            if opts.strict
                && let Some(type_name) = json_cell_type(lt)
            {
                return Err(ProtiumError::Schema {
                    column: prefix.to_string(),
                    reason: format!(
                        "CSV strict mode: column '{prefix}' has type {type_name} which cannot \
                         be losslessly represented in CSV; remove --csv-strict to \
                         JSON-stringify, or use --to json / --to parquet for full fidelity"
                    ),
                });
            }
            flat.push(FlatCol {
                header: prefix.to_string(),
                source: RowView::new(lc, lt)?,
                gates: gates.to_vec(),
            });
        }
    }
    Ok(())
}

/// The type whose values [`format_cell`] writes as JSON, if `lt` is or holds one.
fn json_cell_type(lt: &LogicalType) -> Option<&'static str> {
    match lt {
        LogicalType::Struct { .. } => Some("Struct"),
        LogicalType::List { .. } => Some("List"),
        LogicalType::Map { .. } => Some("Map"),
        LogicalType::Union { .. } => Some("Union"),
        LogicalType::Nullable { inner } | LogicalType::Dictionary { inner } => {
            json_cell_type(inner)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// CSV writer — public API
// ---------------------------------------------------------------------------

/// Write a Protium schema + columns to CSV format.
///
/// Emits a header row with column names (in `schema.columns` order), then one
/// row per logical row with cells formatted according to each column's
/// [`LogicalType`]:
///
/// - **Primitive**: Display representation (e.g. `42`, `3.14`).
/// - **Utf8**: the string, CSV-quoted if it contains commas, quotes, or newlines.
/// - **Binary**: lowercase hex encoding.
/// - **Decimal128**, **Decimal256**: all the fractional digits of its scale (`12.30`).
/// - **Date**: `YYYY-MM-DD`.
/// - **Datetime**: `YYYY-MM-DDTHH:MM:SS`, with fractional seconds in the
///   column's unit when there are any, and a `Z` at the end if it has a time zone.
/// - **Time**, **Duration**: `HH:MM:SS`, with fractional seconds likewise.
/// - **Uuid**: lowercase with hyphens.
/// - **Nullable\<T\>**: empty cell when null, T-formatted when present.
/// - **Struct**: flattened to dotted sub-columns (`addr.street`, `addr.zip`).
///   Nested structs concatenate: `user.addr.street` etc. See
///   [`write_csv_with_options`] for the full flattening rules.
/// - **List / Map / Union**: serialised as a
///   compact JSON string. This is a lossy representation — it round-trips
///   through JSON, not back through Protium's type system.
///
/// Equivalent to `write_csv_with_options(schema, columns, writer, &CsvWriteOptions::default())`.
///
/// # Errors
///
/// Returns [`ProtiumError::Schema`] if a column referenced in `schema` is
/// missing from `columns` or does not have its type, or if the row count is inconsistent.
pub fn write_csv<W: std::io::Write>(
    schema: &Schema,
    columns: &std::collections::HashMap<String, LogicalColumn>,
    writer: W,
) -> Result<()> {
    write_csv_with_options(schema, columns, writer, &CsvWriteOptions::default())
}

/// Write a Protium schema + columns to CSV format with custom [`CsvWriteOptions`].
///
/// Struct columns are always flattened to dotted sub-columns (e.g. `addr.street`).
/// When `options.strict` is `true`, List / Map / Union columns produce an error
/// instead of being JSON-stringified, also inside of other types.
///
/// # Errors
///
/// Returns [`ProtiumError::Schema`] if:
/// - A column referenced in `schema` is missing from `columns`, or does not have its type.
/// - Row counts are inconsistent across top-level columns.
/// - `options.strict` is `true` and a cell would have to hold JSON.
/// - Two columns would have the same name, such as `addr.zip` and the field `zip` of
///   the struct `addr`.
pub fn write_csv_with_options<W: std::io::Write>(
    schema: &Schema,
    columns: &std::collections::HashMap<String, LogicalColumn>,
    mut writer: W,
    options: &CsvWriteOptions,
) -> Result<()> {
    use std::io::Write as IoWrite;

    let (columns, row_count) = columns_in_order(schema, columns)?;
    if columns.is_empty() {
        return Ok(());
    }

    // Flatten all top-level columns into a list of FlatCol entries.
    let mut flat: Vec<FlatCol<'_>> = Vec::new();
    for (spec, column) in columns {
        let lt = &spec.logical_type;
        flatten_column(&spec.name, column, lt, &[], options, &mut flat)?;
    }
    let mut names = HashSet::with_capacity(flat.len());
    if let Some(second) = flat.iter().find(|fc| !names.insert(fc.header.as_str())) {
        return Err(ProtiumError::Schema {
            column: second.header.clone(),
            reason: "two columns would have this name in a CSV file, where the fields of a \
                     struct are columns with a dot in the name; use JSON or Parquet instead"
                .into(),
        });
    }

    // Build a csv::Writer wrapping our writer.
    let mut csv_wtr = csv::WriterBuilder::new()
        .delimiter(options.delimiter)
        .from_writer(vec![]);

    // Header row.
    let header: Vec<&str> = flat.iter().map(|fc| fc.header.as_str()).collect();
    csv_wtr
        .write_record(&header)
        .map_err(|e| ProtiumError::Format(format!("CSV write error: {e}")))?;

    // Data rows.
    let mut record = Vec::with_capacity(flat.len());
    for row in 0..row_count {
        record.clear();
        for fc in &flat {
            record.push(fc.cell_at(row)?);
        }
        csv_wtr
            .write_record(&record)
            .map_err(|e| ProtiumError::Format(format!("CSV write error: {e}")))?;
    }

    let data = csv_wtr
        .into_inner()
        .map_err(|e| ProtiumError::Format(format!("CSV flush error: {e}")))?;
    IoWrite::write_all(&mut writer, &data).map_err(ProtiumError::Io)?;
    Ok(())
}

/// Format a single cell for the given column at the given row index.
///
/// This is called from [`FlatCol::cell_at`] after null-checks and compaction
/// have already been applied — `row` indexes the view's own column.
fn format_cell(view: &RowView<'_>, row: usize) -> Result<String> {
    Ok(match view.col {
        LogicalColumn::Primitive(cd) => format_column_data_cell(cd, row),
        LogicalColumn::Utf8(v) => v.get(row).unwrap_or_default().to_owned(),
        LogicalColumn::Binary(v) => v.get(row).map(hex_encode).unwrap_or_default(),
        LogicalColumn::Nullable { .. } => match view.compact(row) {
            Some(idx) => format_cell(&view.children[0], idx)?,
            None => String::new(),
        },
        // Semantic types — render as human-readable strings.
        LogicalColumn::Bool(v) => v.get(row).map(|b| b.to_string()).unwrap_or_default(),
        LogicalColumn::Decimal128 { .. }
        | LogicalColumn::Date32 { .. }
        | LogicalColumn::Date64 { .. }
        | LogicalColumn::Datetime { .. }
        | LogicalColumn::Time { .. }
        | LogicalColumn::Duration { .. }
        | LogicalColumn::Decimal256 { .. }
        | LogicalColumn::Uuid(_) => view.text(row).unwrap_or_default(),
        // Dictionary{inner}: look up the dictionary entry for this row's index.
        LogicalColumn::Dictionary { indices, .. } => {
            let idx = indices.get(row).copied().unwrap_or(0) as usize;
            format_cell(&view.children[0], idx)?
        }
        // Nested / complex types: stringify as compact JSON.
        LogicalColumn::Struct { .. }
        | LogicalColumn::List { .. }
        | LogicalColumn::Map { .. }
        | LogicalColumn::Union { .. } => serde_json::to_string(&JsonValue { view, row })
            .map_err(|e| ProtiumError::Format(format!("CSV write error: {e}")))?,
    })
}

/// Format a [`ColumnData`] value at `row` as a display string.
fn format_column_data_cell(cd: &ColumnData, row: usize) -> String {
    match cd {
        ColumnData::I8(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::I16(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::I32(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::I64(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::U8(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::U16(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::U32(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::U64(v) => v.get(row).map(|x| x.to_string()).unwrap_or_default(),
        ColumnData::F16(v) => v.get(row).map(csv_float).unwrap_or_default(),
        ColumnData::F32(v) => v.get(row).map(csv_float).unwrap_or_default(),
        ColumnData::F64(v) => v.get(row).map(csv_float).unwrap_or_default(),
        ColumnData::Bytes(v) => hex_encode(v.as_slice()),
    }
}

// ---------------------------------------------------------------------------
// Unit tests for write_csv
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColumnData, ColumnSpec, DataType, LogicalColumn, LogicalType, Schema};
    use std::collections::HashMap;

    fn flat_schema() -> Schema {
        Schema::new(vec![
            ColumnSpec::new(
                "id".to_string(),
                LogicalType::Primitive {
                    data_type: DataType::I64,
                },
                vec![vec![]],
            ),
            ColumnSpec::new("name".to_string(), LogicalType::Utf8, vec![vec![]]),
            ColumnSpec::new(
                "score".to_string(),
                LogicalType::Primitive {
                    data_type: DataType::F64,
                },
                vec![vec![]],
            ),
        ])
    }

    #[test]
    fn write_csv_basic_roundtrip() {
        let schema = flat_schema();
        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "id".to_string(),
            LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3])),
        );
        cols.insert(
            "name".to_string(),
            LogicalColumn::utf8(["alice", "bob", "carol"]).unwrap(),
        );
        cols.insert(
            "score".to_string(),
            LogicalColumn::Primitive(ColumnData::F64(vec![1.0, 2.5, 3.99])),
        );

        let mut out = Vec::new();
        write_csv(&schema, &cols, &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("id,name,score\n"), "missing header: {s}");
        assert!(s.contains("1,alice,1"), "row 0 missing: {s}");
        assert!(s.contains("2,bob,2.5"), "row 1 missing: {s}");
    }

    #[test]
    fn csv_float_text_parses_back_with_the_same_schema() {
        use crate::{StringColumn, f16};

        for values in [
            ColumnData::F64(vec![2_f64.powi(63), -2_f64.powi(63), f64::MAX, -0.0, 0.1]),
            ColumnData::F32(vec![2_f32.powi(63), -2_f32.powi(63), f32::MAX, -0.0, 0.1]),
            ColumnData::F16(vec![f16::MAX, f16::NEG_ZERO, f16::from_f32(0.1)]),
        ] {
            let dt = values.data_type();
            let schema = Schema::new(vec![ColumnSpec::primitive("n", dt, vec![])]);
            let columns = HashMap::from([("n".into(), LogicalColumn::Primitive(values))]);
            let mut out = Vec::new();
            write_csv(&schema, &columns, &mut out).unwrap();
            let csv = String::from_utf8(out).unwrap();
            let text = StringColumn::from_values(csv.lines().skip(1)).unwrap();
            let lt = &schema.columns[0].logical_type;
            let back = crate::schema::text::parse_column(&text, lt, &[]).unwrap();
            assert_eq!(back, columns["n"], "{dt:?}");
            assert!(csv.lines().any(|s| s == "-0.0"));
        }
    }

    #[test]
    fn write_csv_nullable_empty_cell() {
        use crate::schema::encodings::default_encodings;
        let lt = LogicalType::Nullable {
            inner: Box::new(LogicalType::Primitive {
                data_type: DataType::I32,
            }),
        };
        let schema = Schema::new(vec![ColumnSpec::new(
            "x".to_string(),
            lt.clone(),
            default_encodings(&lt),
        )]);
        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "x".to_string(),
            LogicalColumn::Nullable {
                present: vec![true, false, true],
                value: Box::new(LogicalColumn::Primitive(ColumnData::I32(vec![10, 30]))),
            },
        );

        let mut out = Vec::new();
        write_csv(&schema, &cols, &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let rows: Vec<&str> = s.lines().collect();
        assert_eq!(rows.len(), 4); // header + 3 data
        // The csv crate emits an empty string as "" (quoted); parse it back to verify it round-trips as empty.
        let parsed: Vec<Vec<String>> = rows[1..]
            .iter()
            .map(|row| {
                csv::ReaderBuilder::new()
                    .has_headers(false)
                    .from_reader(row.as_bytes())
                    .records()
                    .next()
                    .unwrap()
                    .unwrap()
                    .iter()
                    .map(|f| f.to_string())
                    .collect()
            })
            .collect();
        assert_eq!(parsed[1][0], ""); // null row produces empty cell
    }

    /// The cells of a CSV file with one column.
    fn cells(lt: LogicalType, column: LogicalColumn) -> Vec<String> {
        let schema = Schema::new(vec![ColumnSpec::new("v", lt, vec![])]);
        let mut out = Vec::new();
        write_csv(&schema, &HashMap::from([("v".into(), column)]), &mut out).unwrap();
        csv::Reader::from_reader(out.as_slice())
            .records()
            .map(|record| record.unwrap()[0].to_owned())
            .collect()
    }

    #[test]
    fn numbers_in_lists_maps_and_unions_are_exact() {
        use ColumnData::*;
        let numbers = [
            (I8(vec![i8::MIN, i8::MAX]), "[-128,127]"),
            (I16(vec![i16::MIN, i16::MAX]), "[-32768,32767]"),
            (I32(vec![i32::MIN, i32::MAX]), "[-2147483648,2147483647]"),
            (
                I64(vec![i64::MIN, i64::MAX]),
                "[-9223372036854775808,9223372036854775807]",
            ),
            (U8(vec![0, u8::MAX]), "[0,255]"),
            (U16(vec![0, u16::MAX]), "[0,65535]"),
            (U32(vec![0, u32::MAX]), "[0,4294967295]"),
            (U64(vec![0, u64::MAX]), "[0,18446744073709551615]"),
            (
                F16([-0.5, 65504.0].map(crate::f16::from_f32).into()),
                "[-0.5,65504.0]",
            ),
            (F32(vec![-0.5, 0.1]), "[-0.5,0.1]"),
            (F64(vec![0.1, -1.5]), "[0.1,-1.5]"),
            // JSON does not have these.
            (F64(vec![f64::NAN, f64::INFINITY]), "[null,null]"),
        ];
        for (values, want) in numbers {
            let inner = Box::new(LogicalType::Primitive {
                data_type: values.data_type(),
            });
            let list = LogicalColumn::List {
                offsets: vec![0, 2],
                values: Box::new(LogicalColumn::Primitive(values)),
            };
            assert_eq!(cells(LogicalType::List { inner }, list), [want]);
        }

        let u64s = || LogicalColumn::Primitive(U64(vec![u64::MAX]));
        let number = || LogicalType::Primitive {
            data_type: DataType::U64,
        };
        let map = LogicalType::Map {
            key: Box::new(number()),
            value: Box::new(number()),
        };
        let entries = LogicalColumn::Map {
            offsets: vec![0, 1],
            keys: Box::new(u64s()),
            values: Box::new(u64s()),
        };
        assert_eq!(
            cells(map, entries),
            [r#"{"18446744073709551615":18446744073709551615}"#]
        );
        let union = LogicalType::Union {
            variants: vec![("n".into(), number())],
        };
        let values = LogicalColumn::Union {
            tags: vec![0],
            variants: vec![("n".into(), u64s())],
        };
        assert_eq!(cells(union, values), [r#"{"n":18446744073709551615}"#]);
    }

    #[test]
    fn keys_of_maps_are_the_text_of_the_value() {
        let strings = LogicalColumn::utf8(["a \"b\"", "3"]).unwrap();
        let entries: [(LogicalType, _, _); 4] = [
            (LogicalType::Utf8, strings, r#"{"a \"b\"":true,"3":true}"#),
            (
                LogicalType::Primitive {
                    data_type: DataType::F32,
                },
                LogicalColumn::Primitive(ColumnData::F32(vec![0.1, f32::NAN])),
                r#"{"0.1":true,"null":true}"#,
            ),
            (
                LogicalType::Bool,
                LogicalColumn::Bool(vec![true, false]),
                r#"{"true":true,"false":true}"#,
            ),
            (
                LogicalType::List {
                    inner: Box::new(LogicalType::Bool),
                },
                LogicalColumn::List {
                    offsets: vec![0, 0, 2],
                    values: Box::new(LogicalColumn::Bool(vec![true, false])),
                },
                r#"{"[]":true,"[true,false]":true}"#,
            ),
        ];
        for (key, keys, want) in entries {
            let map = LogicalType::Map {
                key: Box::new(key),
                value: Box::new(LogicalType::Bool),
            };
            let entries = LogicalColumn::Map {
                offsets: vec![0, 2],
                keys: Box::new(keys),
                values: Box::new(LogicalColumn::Bool(vec![true; 2])),
            };
            assert_eq!(cells(map, entries), [want]);
        }
    }

    /// Parquet files can have maps like that.
    #[test]
    fn entries_of_a_map_with_the_same_key_are_all_written() {
        let map = LogicalType::Map {
            key: Box::new(LogicalType::Utf8),
            value: Box::new(LogicalType::Bool),
        };
        let entries = LogicalColumn::Map {
            offsets: vec![0, 0, 3],
            keys: Box::new(LogicalColumn::utf8(["a", "b", "a"]).unwrap()),
            values: Box::new(LogicalColumn::Bool(vec![true, true, false])),
        };
        let want = ["{}", r#"{"a":true,"b":true,"a":false}"#];
        assert_eq!(cells(map, entries), want);
    }

    #[test]
    fn write_csv_binary_hex() {
        use crate::schema::encodings::default_encodings;
        let lt = LogicalType::Binary;
        let schema = Schema::new(vec![ColumnSpec::new(
            "blob".to_string(),
            lt.clone(),
            default_encodings(&lt),
        )]);
        let mut cols: HashMap<String, LogicalColumn> = HashMap::new();
        cols.insert(
            "blob".to_string(),
            LogicalColumn::binary(vec![vec![0xde, 0xad], vec![0xbe, 0xef]]).unwrap(),
        );

        let mut out = Vec::new();
        write_csv(&schema, &cols, &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("dead"), "expected hex encoding: {s}");
        assert!(s.contains("beef"), "expected hex encoding: {s}");
    }
}
