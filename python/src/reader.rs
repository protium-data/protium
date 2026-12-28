//! Projected Arrow reads, either for a whole table or one batch at a time.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::datatypes::{Schema as ArrowSchema, SchemaRef};
use arrow::pyarrow::ToPyArrow;
use arrow::record_batch::{RecordBatch, RecordBatchOptions};
use protium::arrow::{decode_dictionaries, read_batches, schema_to_arrow, to_arrow_array_as};
use protium::{ProtiumError, Schema};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::{Reader, open_reader, protium_err};

/// Return the pyarrow.Schema that read_table would produce, without reading any column data.
#[pyfunction]
pub(crate) fn read_schema(py: Python<'_>, path: PathBuf) -> PyResult<Py<PyAny>> {
    let reader = open_reader(&path)?;
    let schema = decoded_schema(reader.schema())?;
    Ok(schema.to_pyarrow(py)?.unbind())
}

fn decoded_schema(schema: &Schema) -> PyResult<ArrowSchema> {
    let encoded = schema_to_arrow(schema).map_err(protium_err)?;
    Ok(decode_dictionaries(&encoded, |_| true))
}

fn projection(
    path: &Path,
    full_schema: &Schema,
    columns: Option<Vec<String>>,
) -> PyResult<(Vec<usize>, SchemaRef)> {
    let projected: Vec<usize> = match &columns {
        None => {
            let indices = (0..full_schema.columns.len()).collect();
            return Ok((indices, Arc::new(decoded_schema(full_schema)?)));
        }
        Some(names) => names
            .iter()
            .map(|name| {
                let position = full_schema.column_index(name);
                position.ok_or_else(|| {
                    PyValueError::new_err(format!("column {name:?} not found in {path:?}"))
                })
            })
            .collect::<PyResult<_>>()?,
    };

    let specs = projected.iter().map(|&i| full_schema.columns[i].clone());
    let proj_schema = Schema::new(specs.collect());
    Ok((projected, Arc::new(decoded_schema(&proj_schema)?)))
}

/// Read a ``.protium`` file into a pyarrow Table: all of it, or only some columns and rows.
///
/// Parameters
/// ----------
/// path : str | os.PathLike
///     A ``.protium`` file. Its schema must be inside, not in a catalog.
/// columns : list[str], optional
///     When given, only these columns are decoded (column pruning — Protium
///     reads only the bytes for the requested columns). Order is preserved.
/// stripe_range : tuple[int, int], optional
///     ``(start, end)`` half-open stripe index range. When given, only stripes
///     ``start..end`` are read. Defaults to all stripes.
/// row_range : tuple[int, int], optional
///     ``(start, end)`` half-open range of rows, counted from the start of the file. Only
///     the pages with these rows are decoded, so a few rows take far less time than a
///     stripe. Not together with ``stripe_range``.
/// threads : int, optional
///     Use at most this many threads. The default is one.
///
/// Returns
/// -------
/// pyarrow.Table
///     A table with one chunk per stripe. Nullable, nested, and semantic
///     columns are reconstructed via Protium's Arrow bridge.
#[pyfunction]
#[pyo3(signature = (path, columns=None, stripe_range=None, row_range=None, threads=1))]
pub(crate) fn read_table(
    py: Python<'_>,
    path: PathBuf,
    columns: Option<Vec<String>>,
    stripe_range: Option<(usize, usize)>,
    row_range: Option<(u64, u64)>,
    threads: usize,
) -> PyResult<Py<PyAny>> {
    let protium_reader = open_reader(&path)?;
    let (projected, arrow_schema) = projection(&path, protium_reader.schema(), columns)?;
    let metadata = protium_reader.metadata();
    let batch_rows: Vec<_> =
        selected_stripes(metadata.stripe_row_counts(), stripe_range, row_range)?
            .map(|stripe| stripe.rows)
            .collect();
    // Other Python threads can run while this one works.
    let batches = py
        .detach(|| {
            read_batches(
                &metadata,
                || File::open(&path).map(BufReader::new),
                &projected,
                &batch_rows,
                &arrow_schema,
                threads,
            )
        })
        .map_err(protium_err)?;

    // Assemble a pyarrow.Table from the batches (one chunk per stripe).
    let pa = py.import("pyarrow")?;
    let table_cls = pa.getattr("Table")?;
    let py_schema = arrow_schema.to_pyarrow(py)?;

    let py_batches = PyList::empty(py);
    for b in &batches {
        py_batches.append(b.to_pyarrow(py)?)?;
    }
    let kwargs = PyDict::new(py);
    kwargs.set_item("schema", py_schema)?;
    let table = table_cls.call_method("from_batches", (py_batches,), Some(&kwargs))?;
    Ok(table.into())
}

/// A range in file coordinates and the offset needed to read it within a stripe.
struct Stripe {
    index: usize,
    first_row: u64,
    rows: Range<u64>,
}

fn selected_stripes(
    counts: &[u64],
    stripe_range: Option<(usize, usize)>,
    row_range: Option<(u64, u64)>,
) -> PyResult<impl Iterator<Item = Stripe> + '_> {
    if row_range.is_some() && stripe_range.is_some() {
        return Err(PyValueError::new_err(
            "give either stripe_range or row_range",
        ));
    }
    let (start, end) = stripe_range.unwrap_or((0, counts.len()));
    let selected = counts.get(start..end).ok_or_else(|| {
        PyValueError::new_err(format!(
            "stripe_range ({start}, {end}) out of bounds (have {} stripes)",
            counts.len()
        ))
    })?;
    if let Some((from, to)) = row_range {
        let total: u64 = counts.iter().sum();
        if from > to || to > total {
            return Err(PyValueError::new_err(format!(
                "row_range ({from}, {to}) out of bounds (have {total} rows)"
            )));
        }
    }

    let mut next_row: u64 = counts[..start].iter().sum();
    Ok(selected.iter().enumerate().filter_map(move |(i, count)| {
        let first_row = next_row;
        next_row += count;
        let mut rows = first_row..next_row;
        if let Some((from, to)) = row_range {
            rows = first_row.max(from)..next_row.min(to);
            if rows.is_empty() {
                return None;
            }
        }
        Some(Stripe {
            index: start + i,
            first_row,
            rows,
        })
    }))
}

/// Yield pyarrow.RecordBatch objects with at most batch_size rows each.
///
/// Columns and half-open row or stripe ranges work as in read_table. Each batch
/// ends at or before a stripe boundary. Call close() if you stop reading early.
#[pyfunction]
#[pyo3(signature = (path, batch_size=65_536, columns=None, stripe_range=None, row_range=None))]
pub(crate) fn iter_batches(
    py: Python<'_>,
    path: PathBuf,
    batch_size: i64,
    columns: Option<Vec<String>>,
    stripe_range: Option<(usize, usize)>,
    row_range: Option<(u64, u64)>,
) -> PyResult<BatchIterator> {
    if batch_size <= 0 {
        return Err(PyValueError::new_err("batch_size must be positive"));
    }
    let reader = open_reader(&path)?;
    let (columns, schema) = projection(&path, reader.schema(), columns)?;
    let stripes = selected_stripes(
        reader.metadata().stripe_row_counts(),
        stripe_range,
        row_range,
    )?
    .filter(|s| !s.rows.is_empty())
    .collect();
    py.import("pyarrow")?;
    Ok(BatchIterator {
        path,
        reader: Some(reader),
        columns,
        schema,
        stripes,
        batch_size: batch_size as u64,
    })
}

#[pyclass(module = "pyprotium")]
pub(crate) struct BatchIterator {
    path: PathBuf,
    // Keep the open file so replacing the path cannot change the data between batches.
    reader: Option<Reader>,
    columns: Vec<usize>,
    schema: SchemaRef,
    stripes: VecDeque<Stripe>,
    batch_size: u64,
}

#[pymethods]
impl BatchIterator {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        let Some(mut reader) = self.reader.take() else {
            return Ok(None);
        };
        let Some(stripe) = self.stripes.front_mut() else {
            return Ok(None);
        };
        let start = stripe.rows.start;
        let end = start.saturating_add(self.batch_size).min(stripe.rows.end);
        let rows = (start - stripe.first_row) as usize..(end - stripe.first_row) as usize;
        let index = stripe.index;
        stripe.rows.start = end;
        if stripe.rows.is_empty() {
            self.stripes.pop_front();
        }
        let batch = py
            .detach(|| self.read_batch(&mut reader, index, rows))
            .map_err(|error| {
                PyValueError::new_err(format!("cannot read {:?}: {error}", self.path))
            })?;
        let batch = batch.to_pyarrow(py)?;
        // An error ends the iterator too. Never silently skip the failed batch.
        if !self.stripes.is_empty() {
            self.reader = Some(reader);
        }
        Ok(Some(batch.unbind()))
    }

    /// Release the file and end iteration.
    fn close(&mut self) {
        self.reader = None;
    }
}

impl BatchIterator {
    fn read_batch(
        &self,
        reader: &mut Reader,
        stripe: usize,
        rows: Range<usize>,
    ) -> protium::Result<RecordBatch> {
        let meta = reader.metadata();
        let mut arrays = Vec::with_capacity(self.columns.len());
        for (field, &column) in self.columns.iter().enumerate() {
            let spec = &meta.schema().columns[column];
            let values =
                reader.read_rows_at_stripe(&spec.name, stripe, std::slice::from_ref(&rows))?;
            let ty = self.schema.field(field).data_type();
            let array = to_arrow_array_as(values, &spec.logical_type, ty).map_err(|error| {
                ProtiumError::Schema {
                    column: spec.name.clone(),
                    reason: error.to_string(),
                }
            })?;
            arrays.push(array);
        }
        // A projection with no columns still has a row count.
        let options = RecordBatchOptions::new().with_row_count(Some(rows.len()));
        RecordBatch::try_new_with_options(self.schema.clone(), arrays, &options)
            .map_err(|error| ProtiumError::Format(error.to_string()))
    }
}
