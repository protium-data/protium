//! Look up statistics, filters and storage costs by column and stripe.

use std::collections::HashSet;
use std::io::{Read, Seek};
use std::sync::Arc;

use crate::core::error::Result;
use crate::core::file::footer::{ColumnLocation, LeafParts};
use crate::core::footer_stats::{
    ColumnFilters, ContainmentFilter, PhysicalColumnStats, compute_stats_for_logical_column,
    equality_leaf,
};

use super::ProtiumReader;

impl<R: Read + Seek> ProtiumReader<R> {
    /// Per-stripe per-physical-column statistics for a logical column.
    ///
    /// Returns one [`PhysicalColumnStats`] per **physical** leaf of the
    /// logical column, in the same order as
    /// `Schema::column().logical_type.physical_fields()`. All fields inside are `None`
    /// for files written without statistics.
    ///
    /// # Errors
    ///
    /// Returns an error if the column or stripe does not exist, or if the statistics
    /// cannot be read.
    pub fn stripe_column_stats(
        &mut self,
        stripe_idx: usize,
        column_name: &str,
    ) -> Result<Vec<PhysicalColumnStats>> {
        let column = self.locate(column_name, stripe_idx)?;
        let leaves = self.leaf_count(column);
        let meta = &self.meta;
        Ok(match meta.footer.statistics(&mut self.inner, column)? {
            Some(stats) => stats[stripe_idx * leaves..][..leaves].to_vec(),
            None => vec![PhysicalColumnStats::default(); leaves],
        })
    }

    /// Compute what [`stripe_column_stats`](ProtiumReader::stripe_column_stats) returns from
    /// the data, for files written without statistics.
    ///
    /// # Errors
    ///
    /// Returns an error if the column or stripe does not exist, or if the data is damaged.
    pub fn compute_stripe_column_stats(
        &mut self,
        stripe_idx: usize,
        column_name: &str,
    ) -> Result<Vec<PhysicalColumnStats>> {
        let column = self.locate(column_name, stripe_idx)?;
        let data = self.read_column_piece(column, stripe_idx)?;
        let logical_type = &self.meta.schema.columns[column].logical_type;
        Ok(compute_stats_for_logical_column(&data, logical_type))
    }

    /// The equality filters of a logical column in one stripe.
    ///
    /// Returns one `Option<ContainmentFilter>` per **physical** leaf of the
    /// logical column, in the same order as
    /// `Schema::column().logical_type.physical_fields()`. `None` means the leaf
    /// has no filter, so any value might be present.
    ///
    /// Sets of distinct values come from the footer; Bloom filters are read from
    /// the file.
    ///
    /// # Errors
    ///
    /// Returns an error if the column or stripe does not exist, or if a Bloom
    /// filter cannot be read or fails its CRC32C check.
    pub fn stripe_column_filter(
        &mut self,
        stripe_idx: usize,
        column_name: &str,
    ) -> Result<Vec<Option<ContainmentFilter>>> {
        let col_idx = self.locate(column_name, stripe_idx)?;
        let leaves = self.leaf_count(col_idx);
        (0..leaves)
            .map(|leaf| self.leaf_filter(stripe_idx, col_idx, leaf))
            .collect()
    }

    /// Load the equality filters of one column for all stripes. If its type has no
    /// such filter, [`ColumnFilters::might_contain_any`] keeps every stripe.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown column or if a filter cannot be read or verified.
    pub fn column_filters(&mut self, name: &str) -> Result<ColumnFilters> {
        let column = self.locate(name, 0)?;
        let Some(leaf) = equality_leaf(&self.meta.schema.columns[column].logical_type) else {
            return Ok(ColumnFilters(vec![None; self.stripe_count()]));
        };
        let filters = (0..self.stripe_count()).map(|stripe| self.leaf_filter(stripe, column, leaf));
        Ok(ColumnFilters(filters.collect::<Result<_>>()?))
    }

    pub(super) fn leaf_filter(
        &mut self,
        stripe_idx: usize,
        col_idx: usize,
        leaf: usize,
    ) -> Result<Option<ContainmentFilter>> {
        let entry = stripe_idx * self.leaf_count(col_idx) + leaf;
        let meta = &self.meta;
        let blooms = meta.footer.bloom_filters(&mut self.inner, col_idx)?;
        if let Some(bloom) = blooms.and_then(|blooms| blooms[entry]) {
            let name = &meta.schema.columns[col_idx].name;
            let filter = bloom.read(&mut self.inner, meta.body_start, name, stripe_idx)?;
            return Ok(Some(filter));
        }
        let sets = meta.footer.value_sets(&mut self.inner, col_idx)?;
        Ok(sets.and_then(|sets| sets[entry].clone()))
    }

    /// The columns with a type that this version knows. What the metadata says about the
    /// others cannot be understood.
    fn known_columns(&self) -> impl Iterator<Item = usize> + use<R> {
        let meta = Arc::clone(&self.meta);
        (0..meta.pipelines.len()).filter(move |&column| meta.unknown_type(column).is_none())
    }

    /// Bytes of all Bloom filters.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata of a column cannot be read.
    pub fn bloom_filter_bytes(&mut self) -> Result<u64> {
        let meta = &self.meta;
        let mut total = 0;
        for column in self.known_columns() {
            let blooms = meta.footer.bloom_filters(&mut self.inner, column)?;
            let blooms = blooms.into_iter().flatten().flatten();
            total += blooms.map(|bloom| bloom.bits.length).sum::<u64>();
        }
        Ok(total)
    }

    /// Bytes saved because equal physical columns are stored once.
    ///
    /// [`column_byte_sizes`](ProtiumReader::column_byte_sizes) and
    /// [`group_bytes`](ProtiumReader::group_bytes) count such bytes every time they are
    /// used, so their sum exceeds the stored bytes by this much.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata of a column cannot be read.
    pub fn shared_bytes(&mut self) -> Result<u64> {
        let meta = &self.meta;
        let mut seen = HashSet::new();
        let mut shared = 0;
        let mut count = |leaf: &LeafParts| {
            for location in leaf.iter() {
                if location.length > 0 && !seen.insert(location.offset) {
                    shared += location.length;
                }
            }
        };
        for column in self.known_columns() {
            let locations = meta.footer.locations(&mut self.inner, column)?;
            let leaves = locations.iter().flat_map(|location| &location.leaves);
            leaves.for_each(&mut count);
        }
        let groups = meta.groups.iter().flatten();
        groups.for_each(|group| count(&group.row_numbers));
        Ok(shared)
    }

    /// Bytes of the row numbers of column groups, which belong to no single column.
    /// Zero if the file has no groups. See [`Schema::with_column_groups`](crate::Schema::with_column_groups).
    pub fn group_bytes(&self) -> u64 {
        let groups = self.meta.groups.iter().flatten();
        groups.map(|g| g.row_numbers.length()).sum()
    }

    /// The column groups of a stripe: the names of their columns, and how many distinct
    /// rows they have. Empty if `stripe_idx` is out of range.
    pub fn stripe_column_groups(&self, stripe_idx: usize) -> Vec<(Vec<&str>, u64)> {
        let name = |&column: &usize| self.meta.schema.columns[column].name.as_str();
        let groups = self.meta.groups.get(stripe_idx);
        groups
            .into_iter()
            .flatten()
            .map(|g| (g.columns.iter().map(name).collect(), g.distinct))
            .collect()
    }

    /// Iterator over all logical column names in schema order.
    pub fn column_names(&self) -> impl Iterator<Item = &str> {
        self.meta.schema.columns.iter().map(|c| c.name.as_str())
    }

    /// Per-stripe per-logical-column on-disk byte size summary.
    ///
    /// Returns a vector of `(column_name, total_encoded_bytes_across_stripes)`
    /// in schema column order. The byte count is the sum of all physical-leaf
    /// encoded sizes for that logical column, across every stripe. This is the
    /// **on-disk** encoded size, not the in-memory decoded size. Bytes that several
    /// columns share (see [`shared_bytes`](ProtiumReader::shared_bytes)) count for each.
    ///
    /// Useful for `protium stats` and any other tool that needs to understand
    /// the storage breakdown of a `.protium` file without reading the column data.
    /// Columns of a [type that this version does not know](crate::LogicalType::Unknown) are left
    /// out.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata of a column cannot be read.
    pub fn column_byte_sizes(&mut self) -> Result<Vec<(String, u64)>> {
        let meta = &self.meta;
        self.known_columns()
            .map(|column| {
                let locations = meta.footer.locations(&mut self.inner, column)?;
                let name = &meta.schema.columns[column].name;
                Ok((name.clone(), total_length(locations)))
            })
            .collect()
    }

    /// The entry of [`column_byte_sizes`](ProtiumReader::column_byte_sizes) for one column.
    /// Only this column's metadata is read. An unknown column or unreadable metadata
    /// returns an error.
    pub fn column_byte_size(&mut self, name: &str) -> Result<u64> {
        let column = self.locate(name, 0)?;
        let locations = self.meta.footer.locations(&mut self.inner, column)?;
        Ok(total_length(locations))
    }

    /// Approximate on-disk region sizes: `(header_bytes, body_bytes, footer_bytes)`.
    ///
    /// - `header_bytes` = byte offset where the body starts (everything before
    ///   the first stripe: magic + schema slot).
    /// - `body_bytes` = total file size minus header and footer regions. This
    ///   includes [`bloom_filter_bytes`](ProtiumReader::bloom_filter_bytes).
    /// - `footer_bytes` = everything after that: the metadata of the columns, the footer
    ///   and the 21-byte trailer.
    pub fn region_sizes(&self) -> (u64, u64, u64) {
        let meta = &self.meta;
        let blocks_start = meta.footer.blocks_start;
        (
            meta.body_start,
            blocks_start - meta.body_start,
            meta.file_len - blocks_start,
        )
    }
}

fn total_length(locations: &[ColumnLocation]) -> u64 {
    let leaves = locations.iter().flat_map(|location| &location.leaves);
    leaves.map(LeafParts::length).sum()
}
