//! File information and verification work with or without PyArrow.

use std::path::PathBuf;

use protium::{ColumnSpec, LogicalType, MinMaxValue, PhysicalColumnStats};
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::{Reader, open_reader};

/// Check every column, including its values, checksums and filters.
///
/// Returns None on success. Raises ValueError on the first failure.
#[pyfunction]
pub(crate) fn verify(py: Python<'_>, path: PathBuf) -> PyResult<()> {
    py.detach(|| {
        let mut reader = open_reader(&path)?;
        let metadata = reader.metadata();
        for column in &metadata.schema().columns {
            let name = &column.name;
            reader.verify_column(name).map_err(|error| {
                PyValueError::new_err(format!("cannot verify {path:?}, column {name:?}: {error}"))
            })?;
        }
        Ok(())
    })
}

/// Read file sizes, row counts and stored column statistics as a dict.
///
/// No column data is decoded. Missing or inexact statistics are None.
/// Use verify to check the data as well.
#[pyfunction]
pub(crate) fn read_metadata(py: Python<'_>, path: PathBuf) -> PyResult<Py<PyDict>> {
    let (reader, columns) = py.detach(|| {
        let mut reader = open_reader(&path)?;
        let metadata = reader.metadata();
        let columns = metadata
            .schema()
            .columns
            .iter()
            .map(|column| column_stats(&mut reader, column))
            .collect::<protium::Result<Vec<_>>>()
            .map_err(|error| PyValueError::new_err(format!("cannot read {path:?}: {error}")))?;
        Ok::<_, PyErr>((reader, columns))
    })?;

    let info = PyDict::new(py);
    info.set_item("format_version", reader.version_str())?;
    info.set_item("written_by", reader.written_by())?;
    info.set_item("num_rows", reader.row_count())?;
    info.set_item("num_columns", columns.len())?;
    info.set_item("num_stripes", reader.stripe_count())?;
    info.set_item("stripe_row_counts", reader.stripe_row_counts())?;
    info.set_item("page_rows", reader.metadata().page_rows())?;
    let (header, body, footer) = reader.region_sizes();
    info.set_item("header_bytes", header)?;
    info.set_item("body_bytes", body)?;
    info.set_item("footer_bytes", footer)?;
    info.set_item("size_bytes", header + body + footer)?;

    let by_name = PyDict::new(py);
    for column in columns {
        let stats = PyDict::new(py);
        stats.set_item("encoded_bytes", column.encoded_bytes)?;
        stats.set_item("null_count", column.null_count)?;
        stats.set_item("min", value(py, column.min)?)?;
        stats.set_item("max", value(py, column.max)?)?;
        by_name.set_item(column.name, stats)?;
    }
    info.set_item("columns", by_name)?;
    Ok(info.unbind())
}

#[derive(Default)]
struct ColumnStats {
    name: String,
    encoded_bytes: Option<u64>,
    null_count: Option<u64>,
    min: Option<MinMaxValue>,
    max: Option<MinMaxValue>,
}

fn column_stats(reader: &mut Reader, column: &ColumnSpec) -> protium::Result<ColumnStats> {
    let name = &column.name;
    let ty = &column.logical_type;
    let mut stats = ColumnStats {
        name: name.clone(),
        ..Default::default()
    };
    if matches!(ty, LogicalType::Unknown { .. }) {
        return Ok(stats);
    }
    stats.encoded_bytes = Some(reader.column_byte_size(name)?);
    stats.null_count = Some(0);
    let nullable = matches!(ty, LogicalType::Nullable { .. });
    let mut exact = has_scalar_bounds(ty);
    for (stripe, &rows) in reader.metadata().stripe_row_counts().iter().enumerate() {
        if !nullable && !exact {
            break;
        }
        let leaves = reader.stripe_column_stats(stripe, name)?;
        // Only the outer null flags count missing rows. Child nulls belong to their values.
        let nulls = if nullable {
            leaves.first().and_then(|leaf| leaf.null_count)
        } else {
            Some(0)
        };
        stats.null_count = stats
            .null_count
            .zip(nulls)
            .and_then(|(a, b)| a.checked_add(b));
        if exact && nulls != Some(rows) {
            exact = stats.include_bounds(&leaves);
        }
    }
    Ok(stats)
}

impl ColumnStats {
    // A missing bound in even one nonempty stripe rules out a file-wide answer.
    fn include_bounds(&mut self, leaves: &[PhysicalColumnStats]) -> bool {
        let bounds = leaves
            .iter()
            .find_map(|leaf| leaf.exact_min().zip(leaf.exact_max()));
        let Some((min, max)) = bounds else {
            self.min = None;
            self.max = None;
            return false;
        };
        if self
            .min
            .as_ref()
            .is_none_or(|old| min.total_cmp(old).is_lt())
        {
            self.min = Some(min.clone());
        }
        if self
            .max
            .as_ref()
            .is_none_or(|old| max.total_cmp(old).is_gt())
        {
            self.max = Some(max.clone());
        }
        true
    }
}

// A nested field's bounds say nothing about the order of its parent values.
fn has_scalar_bounds(ty: &LogicalType) -> bool {
    match ty {
        LogicalType::Nullable { inner } | LogicalType::Dictionary { inner } => {
            has_scalar_bounds(inner)
        }
        LogicalType::Primitive { .. }
        | LogicalType::Bool
        | LogicalType::Utf8
        | LogicalType::Binary => true,
        _ => false,
    }
}

fn value(py: Python<'_>, bound: Option<MinMaxValue>) -> PyResult<Py<PyAny>> {
    use MinMaxValue::*;
    match bound {
        Some(I8(v)) => v.into_py_any(py),
        Some(I16(v)) => v.into_py_any(py),
        Some(I32(v)) => v.into_py_any(py),
        Some(I64(v)) => v.into_py_any(py),
        Some(U8(v)) => v.into_py_any(py),
        Some(U16(v)) => v.into_py_any(py),
        Some(U32(v)) => v.into_py_any(py),
        Some(U64(v)) => v.into_py_any(py),
        Some(F16(v) | F32(v)) => v.into_py_any(py),
        Some(F64(v)) => v.into_py_any(py),
        Some(Bool(v)) => v.into_py_any(py),
        Some(Utf8(v)) => v.into_py_any(py),
        Some(Binary(v)) => v.into_py_any(py),
        _ => Ok(py.None()),
    }
}
