//! Reading `.protium` files.

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Seek};
use std::ops::Range;
use std::sync::Arc;

use crate::core::error::{ProtiumError, Result};
use crate::core::pipeline::Pipeline;
use crate::core::schema::{LogicalColumn, LogicalType, Schema};

use super::concat::concat_logical_columns;
use super::footer::{Footer, GroupLocation};
use super::in_column;

mod decode;
mod open;
mod project;
mod statistics;

#[cfg(feature = "arrow")]
pub(crate) use decode::{Numbers, number_type};

/// Reads a `.protium` file column-by-column, stripe-by-stripe.
///
/// Obtain one via [`ProtiumReader::new`]. Call [`read_column`] to decode a
/// full logical column across all stripes, or [`read_column_at_stripe`] for a
/// single stripe.
///
/// [`read_column`]: ProtiumReader::read_column
/// [`read_column_at_stripe`]: ProtiumReader::read_column_at_stripe
pub struct ProtiumReader<R: Read + Seek> {
    inner: R,
    meta: Arc<MetadataInner>,
    /// Row numbers of column groups, which all columns of a group need.
    row_numbers: HashMap<RowNumbersKey, Arc<Vec<u32>>>,
    /// Distinct rows of column groups, for every stripe and column. `None` if they are not kept.
    distinct_rows: Option<HashMap<(usize, usize), DistinctPages>>,
}

/// Some pages of the distinct rows that a column has in a group.
struct DistinctPages {
    pages: Vec<usize>,
    values: LogicalColumn,
}

/// Which row numbers: those of a stripe, of a group in it, and of some pages.
type RowNumbersKey = (usize, usize, Range<usize>);

/// What errors in a column group name.
const COLUMN_GROUP: &str = "<column group>";

/// The parsed header and footer of a `.protium` file.
///
/// Where the columns are, their statistics and their filters are read when a column is
/// first needed, and are then kept for all readers with the same metadata. A caller
/// that needs several readers over one file (for example one per stripe, on
/// different threads) should open it once, take [`ProtiumReader::metadata`], and
/// build the others with [`ProtiumReader::from_metadata`].
///
/// Cloning only bumps a reference count.
#[derive(Clone)]
pub struct FileMetadata(Arc<MetadataInner>);

impl FileMetadata {
    /// The file's schema.
    pub fn schema(&self) -> &Schema {
        &self.0.schema
    }

    /// Total number of rows in the file.
    pub fn row_count(&self) -> u64 {
        self.0.footer.row_counts.iter().sum()
    }

    /// Row counts in file order, one per stripe.
    pub fn stripe_row_counts(&self) -> &[u64] {
        &self.0.footer.row_counts
    }

    /// The page size in rows chosen by the writer. The last page can be shorter.
    /// Some columns store a whole stripe in one page.
    pub fn page_rows(&self) -> usize {
        self.0.footer.page_rows
    }
}

impl fmt::Debug for FileMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileMetadata")
            .field("columns", &self.0.schema.columns.len())
            .field("stripes", &self.0.footer.stripes())
            .field("file_len", &self.0.file_len)
            .finish_non_exhaustive()
    }
}

struct MetadataInner {
    schema: Schema,
    /// For every column its pipelines, or why this version cannot read it.
    pipelines: Vec<std::result::Result<Vec<Pipeline>, String>>,
    body_start: u64,
    /// Total file size in bytes at open time. Used by
    /// [`ProtiumReader::region_sizes`] and to detect a replaced file in
    /// [`ProtiumReader::from_metadata`].
    file_len: u64,
    footer: Footer,
    /// The column groups of every stripe.
    groups: Vec<Vec<GroupLocation>>,
    /// Pipelines of the row numbers, per stripe and group, or why this version cannot read
    /// them.
    group_pipelines: Vec<Vec<std::result::Result<Pipeline, String>>>,
    /// On-disk format generation.
    version: u8,
    /// Whether the schema is stored externally (catalog mode).
    external_schema: bool,
}

impl MetadataInner {
    /// The pipelines of a column, or an error if this version cannot read it.
    fn pipelines(&self, column: usize) -> Result<&[Pipeline]> {
        let pipelines = self.pipelines[column].as_deref();
        pipelines.map_err(|reason| self.not_readable(&self.schema.columns[column].name, reason))
    }

    /// What this version does not know about the type of a column, or `None`.
    fn unknown_type(&self, column: usize) -> Option<&str> {
        match &self.schema.columns[column].logical_type {
            LogicalType::Unknown { reason } => Some(reason),
            _ => None,
        }
    }

    fn not_readable(&self, column: &str, reason: &str) -> ProtiumError {
        ProtiumError::Schema {
            column: column.into(),
            reason: format!(
                "this version of protium cannot read it: {reason}. The file was written by {}",
                self.footer.writer
            ),
        }
    }
}

impl<R: Read + Seek> fmt::Debug for ProtiumReader<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProtiumReader")
            .field("schema", &self.meta.schema)
            .field("version", &self.meta.version)
            .field("written_by", &self.meta.footer.writer)
            .field("stripes", &self.meta.footer.stripes())
            .field("total_rows", &self.row_count())
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek> ProtiumReader<R> {
    /// Returns the schema embedded in this file.
    pub fn schema(&self) -> &Schema {
        &self.meta.schema
    }

    /// The program that wrote this file and its version, such as `protium 0.1.0`. For a
    /// file with columns of another one, see [`project_to`](ProtiumReader::project_to), it
    /// is what wrote that one.
    pub fn written_by(&self) -> &str {
        &self.meta.footer.writer
    }

    /// Total row count across all stripes.
    pub fn row_count(&self) -> u64 {
        self.meta.footer.row_counts.iter().sum()
    }

    /// Number of stripes in this file.
    pub fn stripe_count(&self) -> usize {
        self.meta.footer.stripes()
    }

    /// Row count for a specific stripe (0-indexed).
    ///
    /// Returns `None` if `stripe_idx` is out of range.
    pub fn stripe_row_count(&self, stripe_idx: usize) -> Option<u64> {
        self.meta.footer.row_counts.get(stripe_idx).copied()
    }

    /// Per-stripe row counts, in order.
    pub fn stripe_row_counts(&self) -> Vec<u64> {
        self.meta.footer.row_counts.clone()
    }

    fn leaf_count(&self, column: usize) -> usize {
        self.meta.footer.leaf_count(column)
    }

    /// The index of a column, after checking that `stripe_idx` exists too.
    fn locate(&self, column_name: &str, stripe_idx: usize) -> Result<usize> {
        let col_idx =
            self.meta
                .schema
                .column_index(column_name)
                .ok_or_else(|| ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "column not in schema".into(),
                })?;
        if stripe_idx >= self.stripe_count() {
            return Err(ProtiumError::Format(format!(
                "stripe index {stripe_idx} out of range (have {})",
                self.stripe_count()
            )));
        }
        match self.meta.unknown_type(col_idx) {
            Some(reason) => Err(self.meta.not_readable(column_name, reason)),
            None => Ok(col_idx),
        }
    }

    /// Return a human-readable format descriptor for display (e.g. `protium
    /// stats`): the generation plus the storage mode, such as
    /// `"v1"` (self-contained) or `"v1 (catalog)"`.
    pub fn version_str(&self) -> String {
        if self.meta.external_schema {
            format!("v{} (catalog)", self.meta.version)
        } else {
            format!("v{}", self.meta.version)
        }
    }

    /// Read a logical column at a specific stripe (0-indexed).
    pub fn read_column_at_stripe(
        &mut self,
        name: &str,
        stripe_idx: usize,
    ) -> Result<LogicalColumn> {
        let idx = self.locate(name, stripe_idx)?;
        self.read_column_piece(idx, stripe_idx)
    }

    /// Read the given rows of a column. Rows are counted from the start of the file.
    ///
    /// Only the pages with these rows are read and decoded, so a few rows of a large file
    /// take far less time than a stripe. See
    /// [`with_page_rows`](crate::ProtiumWriter::with_page_rows).
    ///
    /// # Errors
    ///
    /// Returns an error if the column or a row does not exist, or if the data is damaged.
    pub fn read_rows(&mut self, name: &str, rows: Range<u64>) -> Result<LogicalColumn> {
        let column = self.locate(name, 0)?;
        if rows.start > rows.end || rows.end > self.row_count() {
            return Err(ProtiumError::Format(format!(
                "rows {}..{} out of range (have {})",
                rows.start,
                rows.end,
                self.row_count()
            )));
        }
        let mut pieces = Vec::new();
        let mut start = 0;
        for (stripe, count) in self.stripe_row_counts().into_iter().enumerate() {
            let from = rows.start.clamp(start, start + count) - start;
            let to = rows.end.clamp(start, start + count) - start;
            start += count;
            if from < to {
                let rows = from as usize..to as usize;
                pieces.push(self.read_ranges(column, stripe, std::slice::from_ref(&rows))?);
            }
        }
        if pieces.is_empty() {
            return self.read_ranges(column, 0, &[]);
        }
        self.join_pieces(column, pieces)
    }

    /// Read a logical column across *all* stripes, concatenating results.
    ///
    /// Each stripe of a `Dictionary` column has its own dictionary. They are
    /// merged into one, and the indices refer to the merged dictionary.
    pub fn read_column(&mut self, name: &str) -> Result<LogicalColumn> {
        let idx = self
            .meta
            .schema
            .column_index(name)
            .ok_or_else(|| ProtiumError::Schema {
                column: name.into(),
                reason: "column not in schema".into(),
            })?;
        let stripe_count = self.stripe_count();
        if stripe_count == 1 {
            return self.read_column_piece(idx, 0);
        }

        let mut pieces = Vec::with_capacity(stripe_count);
        for s_idx in 0..stripe_count {
            pieces.push(self.read_column_piece(idx, s_idx)?);
        }
        self.join_pieces(idx, pieces)
    }

    /// Read everything that the file has about a column, the values and the metadata, and
    /// compare all checksums.
    ///
    /// # Errors
    ///
    /// Returns an error if the column does not exist, or if anything is damaged.
    pub fn verify_column(&mut self, name: &str) -> Result<()> {
        let column = self.locate(name, 0)?;
        let meta = Arc::clone(&self.meta);
        meta.footer.statistics(&mut self.inner, column)?;
        meta.footer.value_sets(&mut self.inner, column)?;
        for stripe in 0..self.stripe_count() {
            self.read_column_piece(column, stripe)?;
            for leaf in 0..self.leaf_count(column) {
                self.leaf_filter(stripe, column, leaf)?;
            }
        }
        Ok(())
    }

    fn join_pieces(&self, column: usize, mut pieces: Vec<LogicalColumn>) -> Result<LogicalColumn> {
        if pieces.len() == 1
            && let Some(piece) = pieces.pop()
        {
            return Ok(piece);
        }
        let spec = &self.meta.schema.columns[column];
        concat_logical_columns(pieces, &spec.logical_type).map_err(|e| in_column(&spec.name, e))
    }

    /// Read all columns across all stripes into a `name → LogicalColumn` map.
    ///
    /// Equivalent to calling [`read_column`] for every column name. Returns an
    /// error if any column fails to decode.
    ///
    /// [`read_column`]: ProtiumReader::read_column
    pub fn read_all(&mut self) -> Result<HashMap<String, LogicalColumn>> {
        let names: Vec<String> = self
            .meta
            .schema
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let mut out = HashMap::with_capacity(names.len());
        for name in names {
            let data = self.read_column(&name)?;
            out.insert(name, data);
        }
        Ok(out)
    }

    /// Read one stripe as an Arrow `RecordBatch`.
    ///
    /// Convenience for callers that want to pipe Protium data through
    /// Arrow-native consumers (DataFusion, polars, Arrow Flight, etc.).
    ///
    /// Uses [`ProtiumReader::read_column_at_stripe`] per column under the hood,
    /// then converts each [`LogicalColumn`] to an Arrow array using
    /// [`crate::arrow::to_arrow_array`], and wraps the result in a
    /// `RecordBatch` with the schema returned by
    /// [`crate::arrow::schema_to_arrow`].
    ///
    /// # Dict columns
    ///
    /// Dict columns are safe to use here because this method reads one stripe
    /// at a time — each stripe's dictionary is self-contained.
    ///
    /// # Errors
    ///
    /// Returns an error if `stripe_idx` is out of range, if any column fails
    /// to decode, or if any [`LogicalColumn`] → Arrow conversion fails.
    #[cfg(feature = "arrow")]
    pub fn read_record_batch(
        &mut self,
        stripe_idx: usize,
    ) -> Result<arrow::record_batch::RecordBatch> {
        use crate::arrow::{file_column_to_arrow, schema_to_arrow};

        if stripe_idx >= self.stripe_count() {
            return Err(ProtiumError::Format(format!(
                "stripe index {stripe_idx} out of range (have {})",
                self.stripe_count()
            )));
        }

        let arrow_schema = Arc::new(schema_to_arrow(&self.meta.schema)?);
        let col_count = self.meta.schema.columns.len();
        let mut arrays = Vec::with_capacity(col_count);

        for i in 0..col_count {
            let spec = &self.meta.schema.columns[i];
            let name = spec.name.clone();
            let lt = spec.logical_type.clone();
            let col = self.read_column_piece(i, stripe_idx)?;
            let target = arrow_schema.field(i).data_type();
            let arr = file_column_to_arrow(col, &lt, target).map_err(|e| ProtiumError::Schema {
                column: name.clone(),
                reason: format!("Arrow conversion failed: {e}"),
            })?;
            arrays.push(arr);
        }

        arrow::record_batch::RecordBatch::try_new(arrow_schema, arrays)
            .map_err(|e| ProtiumError::Format(format!("RecordBatch::try_new: {e}")))
    }

    /// Read disjoint ranges of one column. Row zero is the first row of the stripe.
    /// Ranges exclude their end. Reading them together lets the reader decode a shared
    /// page only once. See [`FileMetadata::page_rows`].
    ///
    /// # Errors
    ///
    /// The column and stripe must exist. Ranges must be in order, within the stripe
    /// and free of overlap. Damaged data also returns an error.
    pub fn read_rows_at_stripe(
        &mut self,
        name: &str,
        stripe_idx: usize,
        ranges: &[Range<usize>],
    ) -> Result<LogicalColumn> {
        let column = self.locate(name, stripe_idx)?;
        let count = self.meta.footer.row_counts[stripe_idx];
        let mut next = 0;
        for rows in ranges {
            if rows.start < next || rows.end < rows.start || rows.end as u64 > count {
                return Err(ProtiumError::Format(format!(
                    "column '{name}', stripe {stripe_idx}: invalid or unordered range {rows:?} \
                     (have {count} rows)"
                )));
            }
            next = rows.end;
        }
        self.read_ranges(column, stripe_idx, ranges)
    }
}
