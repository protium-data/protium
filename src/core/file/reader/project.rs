//! Copy the encoded parts of selected columns into a new file.

use std::io::{Read, Seek, Write};
use std::sync::Arc;

use crate::core::error::{ProtiumError, Result};
use crate::core::file::file_header;
use crate::core::file::footer::{
    ColumnEntry, LeafEntry, LeafParts, StripeIndex, write_schema, write_tail,
};
use crate::core::file::parts::{Body, StoredLeaves};
use crate::core::file::writer::resolve_and_validate_pipelines;
use crate::core::pages::EncodedLeaf;
use crate::core::registry::CoderRegistry;

use super::ProtiumReader;

impl<R: Read + Seek> ProtiumReader<R> {
    /// Project a subset of columns into a new `.protium` file (a column "slice").
    ///
    /// Writes `columns` (in the given order) to `dst` as a fresh self-contained
    /// file whose schema is [`Schema::project`]ed to exactly those columns,
    /// preserving each column's encodings and the source's stripe boundaries.
    /// Returns the `dst` sink (like
    /// [`ProtiumWriter::finish`](crate::ProtiumWriter::finish)).
    ///
    /// The encoded bytes are copied as they are, so no coder runs. Checksums,
    /// smallest and largest values, null counts and filters stay the same too.
    /// Only the byte offsets are new.
    /// The columns of a group stay in it, also when only some of them are kept.
    /// Every leaf's CRC is re-checked against the source footer during the copy,
    /// so corruption surfaces here rather than being propagated. Works for every
    /// logical type, including `Dictionary` columns in multi-stripe files.
    ///
    /// `registry` is used only to validate that the projected schema resolves
    /// (every kept column's pipeline is buildable); no encoding is performed.
    ///
    /// Errors if `columns` is empty, or any name is absent / requested twice.
    ///
    /// [`Schema::project`]: crate::Schema::project
    pub fn project_to<W: Write>(
        &mut self,
        columns: &[&str],
        mut dst: W,
        registry: &CoderRegistry,
    ) -> Result<W> {
        if columns.is_empty() {
            return Err(ProtiumError::Schema {
                column: "<projection>".into(),
                reason: "projection must select at least one column".into(),
            });
        }
        let subset = self.meta.schema.project(columns)?;
        // Validate the projected schema resolves with this registry (no encode).
        resolve_and_validate_pipelines(&subset, registry)?;

        // Source column indices for the kept columns, in output order.
        let mut col_indices = Vec::with_capacity(columns.len());
        for &name in columns {
            let idx = self
                .meta
                .schema
                .column_index(name)
                .ok_or_else(|| ProtiumError::Schema {
                    column: name.into(),
                    reason: "column not in schema".into(),
                })?;
            col_indices.push(idx);
        }

        // The columns of a group stay in it.
        let kept = |old| col_indices.iter().position(|&ci| ci == old);
        let groups = self.meta.groups.iter().map(|groups| {
            let groups = groups.iter().filter_map(|group| {
                let mut group = group.clone();
                group.columns = group.columns.into_iter().filter_map(kept).collect();
                (!group.columns.is_empty()).then_some(group)
            });
            groups.collect::<Vec<_>>()
        });
        let groups: Vec<_> = groups.collect();

        // --- Write the self-contained header ---
        let header = file_header(0);
        dst.write_all(&header)?;
        let schema_crc32c = write_schema(&mut dst, &subset)?;
        let mut body = Body::new(dst);

        // --- Copy leaf bytes verbatim, recomputing offsets, reusing metadata ---
        let meta = Arc::clone(&self.meta);
        let mut stored = StoredLeaves::default();
        let mut new_stripes = Vec::with_capacity(groups.len());
        for (stripe_idx, mut groups) in groups.into_iter().enumerate() {
            let mut new_columns = Vec::with_capacity(col_indices.len());
            for (&column, name) in col_indices.iter().zip(columns) {
                let stats = self.stripe_column_stats(stripe_idx, name)?;
                let location = &meta.footer.locations(&mut self.inner, column)?[stripe_idx];
                let pages = location.leaves.iter().map(|leaf| leaf.pages.len()).max();
                let pages: Vec<usize> = (0..pages.unwrap_or(0)).collect();
                let leaves = self.leaf_parts(column, stripe_idx, location, &pages)?;
                let leaves: Vec<_> = leaves.into_iter().map(encoded_leaf).collect();
                let parts = stored.write(&mut body, &leaves)?;
                let mut leaves = Vec::with_capacity(parts.len());
                for (leaf, (parts, stats)) in parts.into_iter().zip(stats).enumerate() {
                    leaves.push(LeafEntry {
                        parts,
                        stats,
                        filter: self.leaf_filter(stripe_idx, column, leaf)?,
                    });
                }
                new_columns.push(ColumnEntry {
                    pages: location.pages,
                    leaves,
                });
            }
            for group in &mut groups {
                let numbers = &group.row_numbers;
                let pages = 0..numbers.pages.len();
                let numbers = self.row_number_parts(stripe_idx, numbers, pages)?;
                let parts = stored.write(&mut body, &[encoded_leaf(numbers)])?;
                if let Some(parts) = parts.first() {
                    group.row_numbers = LeafParts::clone(parts);
                }
            }
            new_stripes.push(StripeIndex {
                row_count: self.meta.footer.row_counts[stripe_idx],
                columns: new_columns,
                groups,
            });
        }

        write_tail(
            body,
            &new_stripes,
            // It encoded the data, which is copied as it is.
            &meta.footer.writer,
            meta.footer.page_rows,
            Some(schema_crc32c),
            &header,
        )
    }
}

/// A leaf from what its pages share and all of its pages.
fn encoded_leaf(mut parts: Vec<Vec<u8>>) -> EncodedLeaf {
    let pages = parts.split_off(1);
    EncodedLeaf::new(parts.pop().unwrap_or_default(), pages)
}
