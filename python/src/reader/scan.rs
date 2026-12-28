//! Apply predicates before loading other columns. All offsets here are within a stripe.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::File;
use std::io::BufReader;
use std::num::NonZero;
use std::ops::Range;
use std::path::Path;
use std::thread;

use arrow::array::{ArrayRef, BooleanArray, BooleanBufferBuilder};
use arrow::buffer::BooleanBuffer;
use arrow::compute::{FilterBuilder, FilterPredicate};
use arrow::datatypes::{DataType, SchemaRef};
use arrow::record_batch::{RecordBatch, RecordBatchOptions};
use protium::arrow::to_arrow_array_as;
use protium::{ProtiumError, Result};

use super::Stripe;
use crate::Reader;
use crate::filters::Filters;

pub(super) struct Scan {
    pub columns: Vec<usize>,
    pub schema: SchemaRef,
    pub filters: Filters,
}

impl Scan {
    pub fn read(
        &self,
        reader: &mut Reader,
        stripe: usize,
        rows: Range<usize>,
        groups: &[usize],
    ) -> Result<Option<RecordBatch>> {
        let mut decoded = HashMap::new();
        let mut count = rows.len();
        let selection = if self.filters.is_empty() {
            None
        } else {
            let mask = self.matches(reader, stripe, &rows, groups, &mut decoded)?;
            count = mask.count_set_bits();
            if count == 0 {
                return Ok(None);
            }
            (count < rows.len() && !self.columns.is_empty())
                .then(|| Selection::new(mask, rows.start, reader.metadata().page_rows(), count))
        };

        let mut arrays = Vec::with_capacity(self.columns.len());
        for (field, &column) in self.columns.iter().enumerate() {
            let ty = self.schema.field(field).data_type();
            let array = match (decoded.get(&column), &selection) {
                (Some(array), None) => array.clone(),
                (Some(array), Some(s)) => apply(&s.original, array)?,
                (None, None) => {
                    read_column(reader, stripe, column, ty, std::slice::from_ref(&rows))?
                }
                (None, Some(s)) => {
                    let array = read_column(reader, stripe, column, ty, &s.ranges)?;
                    apply(&s.compact, &array)?
                }
            };
            arrays.push(array);
        }
        // A projection with no columns still has a row count.
        let options = RecordBatchOptions::new().with_row_count(Some(count));
        RecordBatch::try_new_with_options(self.schema.clone(), arrays, &options)
            .map(Some)
            .map_err(|error| ProtiumError::Format(error.to_string()))
    }

    fn matches(
        &self,
        reader: &mut Reader,
        stripe: usize,
        rows: &Range<usize>,
        groups: &[usize],
        decoded: &mut HashMap<usize, ArrayRef>,
    ) -> Result<BooleanBuffer> {
        let mut result = BooleanBuffer::new_unset(rows.len());
        for &group in groups {
            let mut matching = BooleanBuffer::new_set(rows.len());
            for condition in self.filters.group(group) {
                let array = match decoded.entry(condition.column) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(read_column(
                        reader,
                        stripe,
                        condition.column,
                        &condition.data_type,
                        std::slice::from_ref(rows),
                    )?),
                };
                matching &= &condition.evaluate(array.as_ref())?;
                if matching.count_set_bits() == 0 {
                    break;
                }
            }
            result |= &matching;
            if result.count_set_bits() == rows.len() {
                break;
            }
        }
        Ok(result)
    }
}

fn read_column(
    reader: &mut Reader,
    stripe: usize,
    column: usize,
    ty: &DataType,
    rows: &[Range<usize>],
) -> Result<ArrayRef> {
    let meta = reader.metadata();
    let spec = &meta.schema().columns[column];
    let values = reader.read_rows_at_stripe(&spec.name, stripe, rows)?;
    to_arrow_array_as(values, &spec.logical_type, ty).map_err(|error| ProtiumError::Schema {
        column: spec.name.clone(),
        reason: error.to_string(),
    })
}

fn apply(filter: &FilterPredicate, array: &ArrayRef) -> Result<ArrayRef> {
    filter
        .filter(array.as_ref())
        .map_err(|error| ProtiumError::Format(error.to_string()))
}

struct Selection {
    // A predicate column already in memory has all the rows in this batch.
    original: FilterPredicate,
    // The other columns have only the ranges we asked the file reader for.
    ranges: Vec<Range<usize>>,
    compact: FilterPredicate,
}

impl Selection {
    fn new(mask: BooleanBuffer, start: usize, page_rows: usize, count: usize) -> Self {
        // Merge hits on the same page. Alternating matches would otherwise create
        // a separate logical column for every second row before concatenation.
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for (from, to) in mask.set_slices() {
            let hit = start + from..start + to;
            if let Some(last) = ranges.last_mut()
                && (last.end - 1) / page_rows == hit.start / page_rows
            {
                last.end = hit.end;
            } else {
                ranges.push(hit);
            }
        }
        let mut compact = BooleanBufferBuilder::new(count);
        for range in &ranges {
            compact.append_buffer(&mask.slice(range.start - start, range.len()));
        }
        let predicate = |bits| FilterBuilder::new(&BooleanArray::from(bits)).build();
        Self {
            original: predicate(mask),
            ranges,
            compact: predicate(compact.finish()),
        }
    }
}

impl Scan {
    pub fn table(
        &self,
        reader: Reader,
        path: &Path,
        stripes: &[Stripe],
        threads: usize,
    ) -> Result<Vec<RecordBatch>> {
        let workers = threads
            .min(stripes.len())
            .min(thread::available_parallelism().map_or(1, NonZero::get));
        if workers <= 1 {
            return self.read_stripes(reader, stripes);
        }
        // Give each worker a separate file cursor. Join in file order and leave
        // no thread pool behind when Python forks.
        let metadata = reader.metadata();
        thread::scope(|scope| {
            let mut work = Vec::new();
            for chunk in stripes.chunks(stripes.len().div_ceil(workers)) {
                let reader =
                    Reader::from_metadata(BufReader::new(File::open(path)?), metadata.clone())?;
                work.push(
                    thread::Builder::new()
                        .spawn_scoped(scope, move || self.read_stripes(reader, chunk))?,
                );
            }
            let mut batches = Vec::new();
            for worker in work {
                let result = worker
                    .join()
                    .map_err(|_| ProtiumError::Format("filter worker failed".into()))?;
                batches.extend(result?);
            }
            Ok(batches)
        })
    }

    fn read_stripes(&self, mut reader: Reader, stripes: &[Stripe]) -> Result<Vec<RecordBatch>> {
        let mut batches = Vec::new();
        for stripe in stripes {
            let groups = self.filters.candidates(&mut reader, stripe.index)?;
            if groups.is_empty() {
                continue;
            }
            let rows = stripe.local_rows(stripe.rows.clone())?;
            if let Some(batch) = self.read(&mut reader, stripe.index, rows, &groups)? {
                batches.push(batch);
            }
        }
        Ok(batches)
    }
}
