//! Locate the pages for a set of row ranges and decode their physical leaves.

use std::io::{Read, Seek};
use std::ops::Range;
use std::sync::Arc;

#[cfg(feature = "arrow")]
use crate::core::coder::NumbersMut;
use crate::core::coder::{ColumnData, DataType, MAX_RUN};
use crate::core::error::{ProtiumError, Result};
use crate::core::file::footer::{ColumnLocation, LeafLocation, LeafParts};
use crate::core::file::in_column;
use crate::core::file::parts::read_parts;
use crate::core::pipeline::Pipeline;
use crate::core::rows::{can_group, take_rows};
#[cfg(feature = "arrow")]
use crate::core::schema::{DateUnit, TimeUnit, bytes_to_bools};
use crate::core::schema::{LogicalColumn, LogicalType};

use super::{COLUMN_GROUP, DistinctPages, ProtiumReader};

/// How many row numbers a reader keeps: 64 MB. Beyond that it starts again.
const MAX_ROW_NUMBERS: usize = 16 << 20;

impl<R: Read + Seek> ProtiumReader<R> {
    pub(super) fn read_column_piece(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
    ) -> Result<LogicalColumn> {
        let rows = self.meta.footer.row_counts[stripe_idx] as usize;
        self.read_ranges(col_idx, stripe_idx, std::slice::from_ref(&(0..rows)))
    }

    /// Read some rows of a column in one stripe, which must have them. The ranges must be
    /// in order and must not overlap.
    pub(super) fn read_ranges(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        ranges: &[Range<usize>],
    ) -> Result<LogicalColumn> {
        let ranges = || ranges.iter().filter(|rows| !rows.is_empty());
        let count: usize = ranges().map(|rows| rows.len()).sum();
        let meta = Arc::clone(&self.meta);
        meta.pipelines(col_idx)?;
        let location = &meta.footer.locations(&mut self.inner, col_idx)?[stripe_idx];
        let groups = &meta.groups[stripe_idx];
        let group = groups
            .iter()
            .position(|group| group.columns.contains(&col_idx));
        // A group stores only its distinct rows.
        let stored_rows = match group {
            Some(group) => groups[group].distinct as usize,
            None => meta.footer.row_counts[stripe_idx] as usize,
        };
        let name = &meta.schema.columns[col_idx].name;
        let invalid = |reason: &str| ProtiumError::Corrupted {
            coder: name.clone(),
            reason: format!("stripe {stripe_idx} {reason}"),
        };

        if location.pages == 0 {
            let valid = (1..=MAX_RUN).contains(&stored_rows)
                && can_group(&meta.schema.columns[col_idx].logical_type);
            if !valid {
                return Err(invalid("cannot have a single row"));
            }
            // The footer alone does not prove that a group has so many rows.
            if let Some(group) = group {
                for rows in ranges() {
                    self.row_numbers(stripe_idx, group, rows)?;
                }
            }
            let first = self.read_pages(col_idx, stripe_idx, location, (1, 1), &[0], 1)?;
            return take_rows(&first, &vec![0; count]);
        }
        let page_rows = match location.pages {
            1 => stored_rows.max(1),
            pages if pages == stored_rows.div_ceil(meta.footer.page_rows) => meta.footer.page_rows,
            pages => return Err(invalid(&format!("cannot have {pages} pages"))),
        };

        let Some(group) = group else {
            let mut pages = Vec::new();
            // Where the pages with a range start, counted in pages that are read.
            let mut starts = Vec::new();
            for rows in ranges() {
                let first = rows.start / page_rows;
                // The range before can end in the same page.
                let known = pages.last() == Some(&first);
                starts.push(pages.len() - usize::from(known));
                pages.extend(first + usize::from(known)..rows.end.div_ceil(page_rows));
            }
            // Without any row, a page tells the type.
            if pages.is_empty() {
                pages.push(0);
            }
            let end = |(rows, &start): (&Range<usize>, &usize)| {
                start * page_rows + rows.start % page_rows + rows.len()
            };
            let end = ranges().zip(&starts).last().map_or(0, end);
            let stored = (stored_rows, page_rows);
            let column = self.read_pages(col_idx, stripe_idx, location, stored, &pages, end)?;
            if count == column.row_count() {
                return Ok(column);
            }
            if count == 0 {
                return column.slice(0, 0);
            }
            let pieces = ranges().zip(starts).map(|(rows, start)| {
                column.slice(start * page_rows + rows.start % page_rows, rows.len())
            });
            return self.join_pieces(col_idx, pieces.collect::<Result<_>>()?);
        };

        let mut ids = Arc::new(Vec::new());
        for rows in ranges() {
            let more = self.row_numbers(stripe_idx, group, rows)?;
            if more.len() == count {
                ids = more;
            } else {
                Arc::make_mut(&mut ids).extend_from_slice(&more);
            }
        }
        let page_count = stored_rows.div_ceil(page_rows).max(1);
        let mut needed = vec![page_count == 1; page_count];
        if page_count > 1 {
            for &id in ids.iter() {
                *needed
                    .get_mut(id as usize / page_rows)
                    .ok_or_else(|| invalid("has a row number out of range"))? = true;
            }
            // Without any row, a page tells the type.
            needed[0] |= ids.is_empty();
        }
        let mut pages: Vec<usize> = (0..page_count).filter(|&page| needed[page]).collect();
        let place = (stripe_idx, col_idx);
        let known = self
            .distinct_rows
            .as_mut()
            .and_then(|kept| kept.remove(&place));
        let table = match known {
            Some(known) if pages.iter().all(|p| known.pages.binary_search(p).is_ok()) => {
                pages = known.pages;
                known.values
            }
            other => {
                // If the rows before needed other pages, the next ones will too.
                if other.is_some() {
                    pages = (0..page_count).collect();
                }
                let stored = (stored_rows, page_rows);
                self.read_pages(col_idx, stripe_idx, location, stored, &pages, stored_rows)?
            }
        };
        if pages.len() < page_count {
            // How many rows are left out before every page.
            let mut skipped = vec![0; page_count];
            let mut missing = 0usize;
            for (page, skipped) in skipped.iter_mut().enumerate() {
                *skipped = missing;
                missing += if pages.binary_search(&page).is_ok() {
                    0
                } else {
                    page_rows
                };
            }
            let of_table = ids.iter().map(|&id| {
                let id = id as usize;
                (id - skipped[id / page_rows]) as u32
            });
            ids = Arc::new(of_table.collect());
        }
        let rows = take_rows(&table, &ids);
        if let Some(kept) = &mut self.distinct_rows {
            let values = table;
            kept.insert(place, DistinctPages { pages, values });
        }
        rows
    }

    /// Reuse decoded pages of distinct rows when reading a column group in several
    /// steps. Off by default. The cache can grow with the number of stripes read.
    /// Passing `false` frees the cached pages.
    pub fn cache_distinct_rows(&mut self, enabled: bool) {
        if enabled {
            self.distinct_rows.get_or_insert_default();
        } else {
            self.distinct_rows = None;
        }
    }

    /// Read a column of numbers in a whole stripe into `out`, which must have room for its rows.
    /// Returns `None` if the column has other values, or stores them in a way that takes more
    /// than decoding, and if something is wrong with the pages. `read_ranges` reads them all,
    /// and says what is wrong.
    #[cfg(feature = "arrow")]
    pub(crate) fn read_numbers(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        out: NumbersMut<'_>,
    ) -> Result<Option<Numbers>> {
        let meta = Arc::clone(&self.meta);
        let (Some(spec), Some(&rows)) = (
            meta.schema.columns.get(col_idx),
            meta.footer.row_counts.get(stripe_idx),
        ) else {
            return Ok(None);
        };
        let rows = rows as usize;
        let (nullable, number) = match &spec.logical_type {
            LogicalType::Nullable { inner } => (true, &**inner),
            other => (false, other),
        };
        let grouped = meta.groups[stripe_idx]
            .iter()
            .any(|group| group.columns.contains(&col_idx));
        if rows == 0 || grouped || rows != out.len() || number_type(number) != Some(out.data_type())
        {
            return Ok(None);
        }
        let pipelines = meta.pipelines(col_idx)?;
        let location = &meta.footer.locations(&mut self.inner, col_idx)?[stripe_idx];
        if location.pages != 1 && location.pages != rows.div_ceil(meta.footer.page_rows) {
            return Ok(None);
        }
        let pages: Vec<usize> = (0..location.pages).collect();
        let mut leaves = self.leaf_parts(col_idx, stripe_idx, location, &pages)?;
        let ([.., pipeline], Some(values)) = (pipelines, leaves.pop()) else {
            return Ok(None);
        };
        let in_leaf = |e: ProtiumError| ProtiumError::Schema {
            column: spec.name.clone(),
            reason: format!("leaf 'values': {e}"),
        };
        let present = match (nullable, pipelines, leaves.pop()) {
            (true, [flags, _], Some(parts)) => {
                let ColumnData::U8(flags) = decode_leaf(flags, parts).map_err(in_leaf)? else {
                    return Ok(None);
                };
                let present = bytes_to_bools(&flags, rows, "present");
                present.map_err(|e| in_column(&spec.name, e))?
            }
            _ => Vec::new(),
        };
        if !present.contains(&false) {
            decode_leaf_into(pipeline, values, out).map_err(in_leaf)?;
            return Ok(Some(Numbers::InPlace));
        }
        let values = decode_leaf(pipeline, values).map_err(in_leaf)?;
        Ok(Some(Numbers::WithNulls { present, values }))
    }

    /// Read and decode some pages of a column, which stores `rows` rows in pages of
    /// `page_rows`. Returns the rows of these pages one after the other. Only the first `end`
    /// of them are needed, and the others can be missing.
    fn read_pages(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        location: &ColumnLocation,
        (rows, page_rows): (usize, usize),
        pages: &[usize],
        end: usize,
    ) -> Result<LogicalColumn> {
        let leaves = self.leaf_parts(col_idx, stripe_idx, location, pages)?;
        let spec = &self.meta.schema.columns[col_idx];
        let fields = spec.logical_type.physical_fields();
        let pipelines = self.meta.pipelines(col_idx)?;
        let of_page = |&page: &usize| page_rows.min(rows - page * page_rows);
        let mut rows: usize = pages.iter().map(of_page).sum();

        let nullable = matches!(spec.logical_type, LogicalType::Nullable { .. });
        let cut = end < rows && ends_with_numbers(&spec.logical_type);
        // How many values of the last leaf are needed.
        let mut count = end;
        let mut decoded = Vec::with_capacity(leaves.len());
        for (i, ((parts, field), pipeline)) in
            leaves.into_iter().zip(&fields).zip(pipelines).enumerate()
        {
            let last = i + 1 == fields.len();
            let leaf = if cut && last {
                decode_leaf_start(pipeline, parts, count)
            } else {
                decode_leaf(pipeline, parts)
            };
            let mut leaf = leaf.map_err(|e| ProtiumError::Schema {
                column: spec.name.clone(),
                reason: format!("leaf '{}': {e}", field.role),
            })?;
            if cut && nullable && i == 0 {
                let ColumnData::U8(flags) = &mut leaf else {
                    return Err(in_column(&spec.name, wrong_flags()));
                };
                if flags.len() != rows {
                    return Err(in_column(&spec.name, wrong_flags()));
                }
                flags.truncate(end);
                count = flags.iter().filter(|&&flag| flag != 0).count();
            }
            decoded.push(leaf);
        }
        if cut {
            rows = end;
        }
        LogicalColumn::compose(decoded, &spec.logical_type, rows)
            .map_err(|e| in_column(&spec.name, e))
    }

    /// Read some pages of a column and compare their checksums. Returns for every leaf what
    /// its pages share, and the pages.
    pub(super) fn leaf_parts(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        location: &ColumnLocation,
        pages: &[usize],
    ) -> Result<Vec<Vec<Vec<u8>>>> {
        let spec = &self.meta.schema.columns[col_idx];
        // What needs to be read for every leaf: what its pages share, and pages.
        let mut wanted: Vec<LeafLocation> = Vec::new();
        for leaf in &location.leaves {
            wanted.push(leaf.shared);
            match &leaf.pages[..] {
                [page] => wanted.push(*page),
                all => wanted.extend(pages.iter().map(|&page| all[page])),
            }
        }
        let parts = read_parts(&mut self.inner, self.meta.body_start, &wanted)
            .map_err(|e| while_reading(&spec.name, stripe_idx, &e))?;
        let mut parts = parts.into_iter().zip(&wanted);

        // Leaf-path names (dotted), so that errors tell which leaf of a nested type is
        // damaged.
        let fields = spec.logical_type.physical_fields();
        let mut leaves = Vec::with_capacity(fields.len());
        for (leaf, field) in location.leaves.iter().zip(&fields) {
            let count = if leaf.pages.len() == 1 {
                1
            } else {
                pages.len()
            };
            let of_leaf: Vec<_> = parts.by_ref().take(1 + count).collect();
            for (bytes, location) in &of_leaf {
                if location.length > 0 {
                    location.check(
                        bytes,
                        &spec.name,
                        format_args!("stripe {stripe_idx} leaf '{}'", field.role),
                    )?;
                }
            }
            leaves.push(of_leaf.into_iter().map(|(bytes, _)| bytes).collect());
        }
        Ok(leaves)
    }

    /// The row numbers of a column group for some rows of a stripe, at least one.
    fn row_numbers(
        &mut self,
        stripe_idx: usize,
        group_idx: usize,
        rows: &Range<usize>,
    ) -> Result<Arc<Vec<u32>>> {
        let meta = Arc::clone(&self.meta);
        let location = &meta.groups[stripe_idx][group_idx].row_numbers;
        let stripe_rows = meta.footer.row_counts[stripe_idx] as usize;
        let invalid = |what: &str| ProtiumError::Corrupted {
            coder: COLUMN_GROUP.into(),
            reason: format!("stripe {stripe_idx} does not have {what}"),
        };
        let page_rows = match location.pages.len() {
            1 => stripe_rows.max(1),
            pages if pages == stripe_rows.div_ceil(meta.footer.page_rows) => meta.footer.page_rows,
            _ => return Err(invalid("the right number of pages")),
        };
        let pages = rows.start / page_rows..rows.end.div_ceil(page_rows);
        let wanted = (pages.end * page_rows).min(stripe_rows) - pages.start * page_rows;
        // From the row numbers of these pages, or of more.
        let exactly = |ids: &Arc<Vec<u32>>, pages: &Range<usize>| {
            if rows.len() == ids.len() {
                return Arc::clone(ids);
            }
            let start = rows.start - pages.start * page_rows;
            Arc::new(ids[start..start + rows.len()].to_vec())
        };

        let known = self.row_numbers.iter().find(|((stripe, group, known), _)| {
            (*stripe, *group) == (stripe_idx, group_idx)
                && known.start <= pages.start
                && pages.end <= known.end
        });
        if let Some(((_, _, pages), ids)) = known {
            return Ok(exactly(ids, pages));
        }
        let bytes = self.row_number_parts(stripe_idx, location, pages.clone())?;
        let pipeline = &meta.group_pipelines[stripe_idx][group_idx];
        let pipeline = pipeline
            .as_ref()
            .map_err(|reason| meta.not_readable(COLUMN_GROUP, reason))?;
        let ids = match decode_leaf(pipeline, bytes)? {
            ColumnData::U32(ids) if ids.len() == wanted => Arc::new(ids),
            _ => return Err(invalid(&format!("{stripe_rows} row numbers"))),
        };
        let exact = exactly(&ids, &pages);
        let kept: usize = self.row_numbers.values().map(|ids| ids.len()).sum();
        if kept + wanted > MAX_ROW_NUMBERS {
            self.row_numbers.clear();
        }
        self.row_numbers.insert((stripe_idx, group_idx, pages), ids);
        Ok(exact)
    }

    /// Read some pages of the row numbers of a column group and compare their checksums.
    /// Returns what the pages share, and the pages.
    pub(super) fn row_number_parts(
        &mut self,
        stripe_idx: usize,
        location: &LeafParts,
        pages: Range<usize>,
    ) -> Result<Vec<Vec<u8>>> {
        let mut wanted = vec![location.shared];
        wanted.extend(&location.pages[pages]);
        let parts = read_parts(&mut self.inner, self.meta.body_start, &wanted)
            .map_err(|e| while_reading(COLUMN_GROUP, stripe_idx, &e))?;
        for (bytes, location) in parts.iter().zip(&wanted) {
            if location.length > 0 {
                location.check(
                    bytes,
                    COLUMN_GROUP,
                    format_args!("stripe {stripe_idx} row numbers"),
                )?;
            }
        }
        Ok(parts)
    }
}

/// `error` with the column whose bytes could not be read, and the stripe.
fn while_reading(column: &str, stripe_idx: usize, error: &ProtiumError) -> ProtiumError {
    ProtiumError::Schema {
        column: column.into(),
        reason: format!("reading the bytes of stripe {stripe_idx}: {error}"),
    }
}

/// Decode what the pages of a leaf share and at least one page.
fn decode_leaf(pipeline: &Pipeline, mut parts: Vec<Vec<u8>>) -> Result<ColumnData> {
    let mut pages = parts.split_off(1);
    let shared = parts.pop().unwrap_or_default();
    if shared.is_empty()
        && pages.len() == 1
        && let Some(page) = pages.pop()
    {
        return pipeline.decode(ColumnData::Bytes(page));
    }
    pipeline.decode_joined(&shared, pages)
}

/// Like [`decode_leaf`], but returns only the first `count` values.
fn decode_leaf_start(
    pipeline: &Pipeline,
    mut parts: Vec<Vec<u8>>,
    count: usize,
) -> Result<ColumnData> {
    let pages = parts.split_off(1);
    let shared = parts.pop().unwrap_or_default();
    pipeline
        .decode_start(&shared, pages, count)?
        .slice(0, count)
}

fn wrong_flags() -> ProtiumError {
    ProtiumError::Format("the null flags do not match the rows".into())
}

/// Whether the last leaf of a column has a number for every row that is not null. Then the
/// first rows do not need the rest of that leaf.
fn ends_with_numbers(lt: &LogicalType) -> bool {
    let inner = match lt {
        LogicalType::Nullable { inner } => inner,
        other => other,
    };
    match inner {
        LogicalType::Primitive { data_type } => *data_type != DataType::Bytes,
        LogicalType::Date { .. }
        | LogicalType::Datetime { .. }
        | LogicalType::Time { .. }
        | LogicalType::Duration { .. }
        // The number of an entry.
        | LogicalType::Dictionary { .. } => true,
        _ => false,
    }
}

/// Like [`decode_leaf`], but writes the values to `out`.
#[cfg(feature = "arrow")]
fn decode_leaf_into(
    pipeline: &Pipeline,
    mut parts: Vec<Vec<u8>>,
    out: NumbersMut<'_>,
) -> Result<()> {
    let pages = parts.split_off(1);
    pipeline.decode_into(&parts.pop().unwrap_or_default(), pages, out)
}

/// The numbers of a column that [`ProtiumReader::read_numbers`] has read.
#[cfg(feature = "arrow")]
pub(crate) enum Numbers {
    /// Every row has a value, and they are where the caller wants them.
    InPlace,
    /// Some rows are null. `values` has the numbers of the others.
    WithNulls {
        present: Vec<bool>,
        values: ColumnData,
    },
}

/// How a column is stored that has one number for every row, and Arrow has it the same way.
#[cfg(feature = "arrow")]
pub(crate) fn number_type(lt: &LogicalType) -> Option<DataType> {
    Some(match lt {
        LogicalType::Primitive { data_type } if *data_type != DataType::Bytes => *data_type,
        LogicalType::Date {
            unit: DateUnit::Days,
        } => DataType::I32,
        LogicalType::Date { .. } | LogicalType::Datetime { .. } | LogicalType::Duration { .. } => {
            DataType::I64
        }
        LogicalType::Time {
            unit: TimeUnit::Micros | TimeUnit::Nanos,
        } => DataType::I64,
        _ => return None,
    })
}
