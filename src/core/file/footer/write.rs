//! Write the compressed schema, metadata blocks and file trailer in order.

use std::io::Write;

use crate::core::error::{ProtiumError, Result};
use crate::core::file::parts::Body;
use crate::core::file::values::write_bytes;
use crate::core::file::{HEADER_LEN, METADATA_ZSTD_LEVEL};
use crate::core::footer_stats::{ContainmentFilter, PhysicalColumnStats};
use crate::core::schema::Schema;
use crate::core::varint::write_varint;

use super::blocks::{
    by_leaf, write_bloom_locations, write_groups, write_locations, write_statistics,
    write_value_sets,
};
use super::{BLOCK_SIZE, BlockKind, BloomLocation, StripeIndex};

/// Write the schema into the header of a self-contained file, and return the
/// CRC32C that goes into the footer.
pub(in crate::core::file) fn write_schema<W: Write>(dst: &mut W, schema: &Schema) -> Result<u32> {
    let compressed = compress(&schema.to_json()?)?;
    let schema_len: u32 = compressed
        .len()
        .try_into()
        .map_err(|_| ProtiumError::Format("compressed schema exceeds u32 length".into()))?;
    dst.write_all(&schema_len.to_le_bytes())?;
    dst.write_all(&compressed)?;
    Ok(crc32c::crc32c(&compressed))
}

fn compress(bytes: &[u8]) -> Result<Vec<u8>> {
    zstd::bulk::compress(bytes, METADATA_ZSTD_LEVEL)
        .map_err(|e| ProtiumError::Format(format!("zstd compress metadata: {e}")))
}

/// Writes metadata blocks and collects their entries in the footer.
struct BlockWriter<'a, W> {
    dst: &'a mut W,
    entries: Vec<u8>,
    count: u64,
}

impl<W: Write> BlockWriter<'_, W> {
    fn write(&mut self, kind: BlockKind, columns: usize, raw: &[u8]) -> Result<()> {
        let compressed = compress(raw)?;
        let stored = if compressed.len() < raw.len() {
            &compressed
        } else {
            raw
        };
        self.dst.write_all(stored)?;
        self.entries.push(kind as u8);
        write_varint(&mut self.entries, columns as u64);
        write_varint(&mut self.entries, stored.len() as u64);
        write_varint(&mut self.entries, raw.len() as u64);
        self.entries.extend(crc32c::crc32c(stored).to_le_bytes());
        self.count += 1;
        Ok(())
    }

    /// Write blocks with what `column` appends for every column.
    fn write_columns(
        &mut self,
        kind: BlockKind,
        columns: usize,
        column: impl Fn(&mut Vec<u8>, usize),
    ) -> Result<()> {
        let block_size = BLOCK_SIZE;
        #[cfg(test)]
        let block_size = super::future::block_size().unwrap_or(block_size);
        let mut raw = Vec::new();
        let mut first = 0;
        for next in 1..=columns {
            column(&mut raw, next - 1);
            if raw.len() >= block_size || next == columns {
                self.write(kind, next - first, &raw)?;
                raw.clear();
                first = next;
            }
        }
        Ok(())
    }
}

/// Write everything that follows the column data: the Bloom filters held in `stripes`,
/// the metadata blocks, the footer, and the trailer that repeats `header`.
///
/// The Bloom filters of one column are adjacent across stripes, because a query
/// needs all of them for the few columns it compares.
pub(in crate::core::file) fn write_tail<W: Write>(
    mut body: Body<W>,
    stripes: &[StripeIndex],
    writer: &str,
    page_rows: usize,
    schema_crc32c: Option<u32>,
    header: &[u8; HEADER_LEN],
) -> Result<W> {
    let columns = stripes.first().map_or(0, |s| s.columns.len());
    let mut blooms = Vec::with_capacity(columns);
    for column in 0..columns {
        let mut locations = Vec::new();
        for leaf in by_leaf(stripes, column) {
            let Some(ContainmentFilter::Bloom { bits, k, .. }) = &leaf.filter else {
                locations.push(None);
                continue;
            };
            locations.push(Some(BloomLocation {
                bits: body.add(bits)?,
                k: *k,
            }));
        }
        blooms.push(locations);
    }

    let mut dst = body.end();
    let mut blocks = BlockWriter {
        dst: &mut dst,
        entries: Vec::new(),
        count: 0,
    };
    let leaves = || {
        stripes
            .iter()
            .flat_map(|s| s.columns.iter().flat_map(|c| &c.leaves))
    };
    blocks.write_columns(BlockKind::Locations, columns, |out, column| {
        write_locations(out, stripes, column);
    })?;
    let known = |s: &PhysicalColumnStats| s.null_count.is_some() || s.min.is_some();
    if leaves().any(|leaf| known(&leaf.stats)) {
        blocks.write_columns(BlockKind::Statistics, columns, |out, column| {
            write_statistics(out, stripes, column);
        })?;
    }
    if leaves().any(|leaf| matches!(leaf.filter, Some(ContainmentFilter::DistinctSet(_)))) {
        blocks.write_columns(BlockKind::ValueSets, columns, |out, column| {
            write_value_sets(out, stripes, column);
        })?;
    }
    if blooms.iter().flatten().any(Option::is_some) {
        blocks.write_columns(BlockKind::BloomFilters, columns, |out, column| {
            write_bloom_locations(out, &blooms[column]);
        })?;
    }
    if stripes.iter().any(|stripe| !stripe.groups.is_empty()) {
        let mut raw = Vec::new();
        write_groups(&mut raw, stripes)?;
        blocks.write(BlockKind::Groups, 0, &raw)?;
    }

    let BlockWriter { entries, count, .. } = blocks;
    let mut footer = schema_crc32c.unwrap_or(0).to_le_bytes().to_vec();
    write_bytes(&mut footer, writer.as_bytes());
    write_varint(&mut footer, page_rows as u64);
    write_varint(&mut footer, stripes.len() as u64);
    for stripe in stripes {
        write_varint(&mut footer, stripe.row_count);
    }
    write_varint(&mut footer, count);
    footer.extend(entries);
    dst.write_all(&footer)?;
    dst.write_all(&(footer.len() as u64).to_le_bytes())?;
    dst.write_all(&crc32c::crc32c(&footer).to_le_bytes())?;
    dst.write_all(header)?;
    dst.flush()?;
    Ok(dst)
}
