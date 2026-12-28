//! The footer and the metadata blocks before it: where the data of every column is, and
//! what is known about it.
//!
//! A file ends like this:
//!
//! ```text
//! [metadata block]*  [footer]  [footer length: u64] [CRC32C of the footer: u32] [header]
//! ```
//!
//! A metadata block holds one [kind](BlockKind) of information about some columns that
//! follow each other, for all stripes. Opening a file reads the footer, which says where
//! the blocks are, and reading a column needs only the blocks with that column. Integers
//! are varints unless a type is given, and fixed-size integers are little-endian.
//!
//! ```text
//! footer:
//!   CRC32C of the compressed schema: u32      0 if the schema is not in the file
//!   length and name of what wrote the file
//!   rows per page
//!   number of stripes
//!   row count                                 for every stripe
//!   number of blocks
//!   kind: u8, columns, length, uncompressed length, CRC32C: u32      for every block
//! ```
//!
//! The blocks are next to each other in this order, and the last one ends where the
//! footer starts. Those of one kind together cover all columns, each going on where the
//! one before stopped. A block is compressed with zstd, or stored as it is if its two
//! lengths are equal. Readers ignore kinds that they do not know below [`NEEDED`], and
//! refuse files with others.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::coders::zstd_coder::decompress_frame;
use crate::core::error::{ProtiumError, Result};
use crate::core::footer_stats::{ContainmentFilter, PhysicalColumnStats};
use crate::core::registry::CoderSpec;
use crate::core::varint::read_varint;

use super::check_crc32c;
use super::values::{ValueType, read_array, read_bytes};

mod blocks;
#[cfg(test)]
mod tests;
mod write;

#[cfg(test)]
use super::future;
use blocks::{
    read_bloom_locations, read_checksum, read_groups, read_locations, read_statistics,
    read_value_sets,
};
pub(super) use write::{write_schema, write_tail};

/// What the files of this version say about their writer. If a version ever writes
/// something wrong, readers can tell its files by this.
pub(super) const WRITER: &str = concat!("protium ", env!("CARGO_PKG_VERSION"));

/// Blocks end at the first column after this many bytes, before compression. Small
/// enough that reading one column of many does not take long.
const BLOCK_SIZE: usize = 32 * 1024;

/// The first kind of metadata block that is needed to read the data. The kinds below only
/// say something about it, and a reader may ignore them.
const NEEDED: u8 = 128;

/// What a metadata block holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum BlockKind {
    /// Bounds and null counts: [`write_statistics`].
    Statistics = 1,
    /// The distinct values of leaves that have few: [`write_value_sets`].
    ValueSets = 2,
    /// Where the Bloom filters are: [`write_bloom_locations`].
    BloomFilters = 3,
    /// Where the leaves are: [`write_locations`].
    Locations = NEEDED,
    /// The column groups of all stripes: [`write_groups`]. One block, which belongs to no
    /// column.
    Groups = NEEDED + 1,
}

// ---------------------------------------------------------------------------
// What a writer collects
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(super) struct StripeIndex {
    pub(super) row_count: u64,
    /// One entry per column.
    pub(super) columns: Vec<ColumnEntry>,
    pub(super) groups: Vec<GroupLocation>,
}

/// Everything about one column in one stripe.
#[derive(Debug, Clone, Default)]
pub(super) struct ColumnEntry {
    /// See [`ColumnLocation::pages`].
    pub(super) pages: usize,
    pub(super) leaves: Vec<LeafEntry>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct LeafEntry {
    pub(super) parts: Arc<LeafParts>,
    pub(super) stats: PhysicalColumnStats,
    pub(super) filter: Option<ContainmentFilter>,
}

/// Where a column of one stripe is.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ColumnLocation {
    /// The number of pages: as many as the rows need, or 1 if all of them are in one page.
    /// 0 if the rows are all equal, and the only page has just the first one.
    pub(super) pages: usize,
    pub(super) leaves: Vec<LeafParts>,
}

/// Where a leaf is.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct LeafParts {
    /// What is needed to decode any of the pages. Often empty.
    pub(super) shared: LeafLocation,
    /// The only entry of leaves that are not cut into pages.
    pub(super) pages: Vec<LeafLocation>,
}

impl LeafParts {
    pub(super) fn iter(&self) -> impl Iterator<Item = &LeafLocation> {
        std::iter::once(&self.shared).chain(&self.pages)
    }

    pub(super) fn length(&self) -> u64 {
        self.iter().map(|part| part.length).sum()
    }
}

/// Where some bytes are. Offsets start at the body.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct LeafLocation {
    pub(super) offset: u64,
    pub(super) length: u64,
    pub(super) crc32c: u32,
}

/// A Bloom filter in the section between the column data and the metadata blocks. The
/// stored bytes are the bit array; its length gives the number of bits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct BloomLocation {
    pub(super) bits: LeafLocation,
    /// Number of hash functions.
    pub(super) k: u8,
}

/// Columns of a stripe that are stored as a table of their distinct rows. Their leaves
/// hold the table, but statistics and filters describe the whole column.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct GroupLocation {
    /// Positions in the schema.
    pub(super) columns: Vec<usize>,
    /// Rows in the table.
    pub(super) distinct: u64,
    /// The row of the table for every row of the stripe, as `U32`. In one page, or in as
    /// many as the rows of the stripe need.
    pub(super) row_numbers: LeafParts,
    pub(super) encoding: Vec<CoderSpec>,
}

impl LeafLocation {
    /// Compare the checksum with that of `bytes`. An error says whose they are, such as the
    /// name of a column, and `what` they are.
    pub(super) fn check(&self, bytes: &[u8], owner: &str, what: fmt::Arguments) -> Result<()> {
        check_crc32c(bytes, self.crc32c).map_err(|actual| ProtiumError::Corrupted {
            coder: owner.into(),
            reason: format!(
                "{what} CRC32C mismatch: stored {:#x}, computed {actual:#x}",
                self.crc32c
            ),
        })
    }
}

impl BloomLocation {
    /// Read the filter of a `column` in a `stripe`, which errors name.
    pub(super) fn read<R: Read + Seek>(
        &self,
        inner: &mut R,
        body_start: u64,
        column: &str,
        stripe: usize,
    ) -> Result<ContainmentFilter> {
        let LeafLocation { offset, length, .. } = self.bits;
        inner.seek(SeekFrom::Start(body_start + offset))?;
        let mut bits = vec![0u8; length as usize];
        inner.read_exact(&mut bits)?;
        self.bits
            .check(&bits, column, format_args!("stripe {stripe} Bloom filter"))?;
        let m = u32::try_from(length.saturating_mul(8))
            .ok()
            .filter(|&m| m > 0)
            .ok_or_else(|| ProtiumError::Corrupted {
                coder: column.into(),
                reason: format!("stripe {stripe} Bloom filter cannot have {length} bytes"),
            })?;
        Ok(ContainmentFilter::Bloom { bits, m, k: self.k })
    }
}

pub(super) fn corrupted(reason: impl Into<String>) -> ProtiumError {
    ProtiumError::Corrupted {
        coder: "<footer>".into(),
        reason: reason.into(),
    }
}

/// The end of a file, which a reader keeps so that it needs no further reads for blocks
/// that are in there.
pub(super) struct Tail {
    pub(super) start: u64,
    pub(super) bytes: Vec<u8>,
}

/// A metadata block in the file.
struct Block {
    /// From the start of the file.
    offset: u64,
    length: u64,
    raw_length: u64,
    crc32c: u32,
}

impl Block {
    fn read<R: Read + Seek>(&self, inner: &mut R, tail: &Tail) -> Result<Vec<u8>> {
        let mut buffer = Vec::new();
        let kept = self.offset.checked_sub(tail.start).and_then(|start| {
            tail.bytes
                .get(start as usize..)?
                .get(..self.length as usize)
        });
        let stored = match kept {
            Some(bytes) => bytes,
            None => {
                inner.seek(SeekFrom::Start(self.offset))?;
                buffer.resize(self.length as usize, 0);
                inner.read_exact(&mut buffer)?;
                &buffer
            }
        };
        check_crc32c(stored, self.crc32c).map_err(|actual| {
            corrupted(format!(
                "metadata CRC32C mismatch: stored {:#x}, computed {actual:#x}",
                self.crc32c
            ))
        })?;
        if self.length == self.raw_length {
            return Ok(stored.to_vec());
        }
        let raw = decompress_frame(stored)?;
        if raw.len() as u64 != self.raw_length {
            return Err(corrupted("metadata has the wrong length"));
        }
        Ok(raw)
    }
}

/// The blocks of one kind. Each is read and decoded when one of its columns is first
/// needed, and then kept.
struct ColumnBlocks<T> {
    blocks: Vec<ColumnBlock<T>>,
}

struct ColumnBlock<T> {
    first_column: usize,
    columns: usize,
    block: Block,
    /// One entry per column.
    content: OnceLock<Vec<T>>,
    /// Held while the content is read.
    reading: Mutex<()>,
}

impl<T> ColumnBlocks<T> {
    /// What the file has about a column, or `None` if it has no blocks of this kind.
    /// `decode` takes the entry of a column from the start of the bytes.
    fn column<R: Read + Seek>(
        &self,
        inner: &mut R,
        tail: &Tail,
        column: usize,
        decode: impl Fn(&mut &[u8], usize) -> Option<T>,
    ) -> Result<Option<&T>> {
        let after = |b: &ColumnBlock<T>| b.first_column <= column;
        let Some(block) = self.blocks.partition_point(after).checked_sub(1) else {
            return Ok(None);
        };
        let block = &self.blocks[block];
        let content = match block.content.get() {
            Some(content) => content,
            None => block.read(inner, tail, decode)?,
        };
        Ok(content.get(column - block.first_column))
    }
}

impl<T> ColumnBlock<T> {
    fn read<R: Read + Seek>(
        &self,
        inner: &mut R,
        tail: &Tail,
        decode: impl Fn(&mut &[u8], usize) -> Option<T>,
    ) -> Result<&Vec<T>> {
        // All threads need it at the same time. One reads it, and the others wait.
        let _reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(content) = self.content.get() {
            return Ok(content);
        }
        let raw = self.block.read(inner, tail)?;
        #[cfg(test)]
        let raw = super::damage::of_metadata(raw);
        let mut src = &raw[..];
        let columns = self.first_column..self.first_column + self.columns;
        let content: Option<Vec<T>> = columns.map(|column| decode(&mut src, column)).collect();
        let content = content
            .filter(|_| src.is_empty())
            .ok_or_else(|| corrupted("invalid metadata"))?;
        Ok(self.content.get_or_init(|| content))
    }
}

/// The footer, and the metadata blocks as far as they were needed.
///
/// Lists about a column have an entry for every stripe, or for every leaf of every stripe
/// in the order stripe, leaf.
pub(super) struct Footer {
    /// See [`WRITER`].
    pub(super) writer: String,
    pub(super) page_rows: usize,
    pub(super) row_counts: Vec<u64>,
    /// Where the metadata blocks start, from the start of the file.
    pub(super) blocks_start: u64,
    body_length: u64,
    /// For every column, see [`leaf_types`](super::values::leaf_types).
    leaf_types: Vec<Vec<Option<ValueType>>>,
    /// For every column, see [`paged_leaves`](crate::core::pages::paged_leaves).
    paged_leaves: Vec<Vec<bool>>,
    tail: Tail,
    locations: ColumnBlocks<Vec<ColumnLocation>>,
    statistics: ColumnBlocks<Vec<PhysicalColumnStats>>,
    value_sets: ColumnBlocks<Vec<Option<ContainmentFilter>>>,
    bloom_filters: ColumnBlocks<Vec<Option<BloomLocation>>>,
    groups: Option<Block>,
}

impl Footer {
    /// The CRC32C of the compressed schema that the footer has.
    pub(super) fn schema_checksum(mut footer: &[u8]) -> Result<u32> {
        read_checksum(&mut footer).ok_or_else(|| ProtiumError::Format("invalid footer".into()))
    }

    /// `tail` ends with the footer, which has `length` bytes. The body starts at
    /// `body_start`, and the schema has columns with `leaf_types` and `paged_leaves`.
    pub(super) fn parse(
        tail: Tail,
        length: usize,
        body_start: u64,
        leaf_types: Vec<Vec<Option<ValueType>>>,
        paged_leaves: Vec<Vec<bool>>,
    ) -> Result<Self> {
        let columns = leaf_types.len();
        let start = tail.start + (tail.bytes.len() - length) as u64;
        let mut src = &tail.bytes[tail.bytes.len() - length..];
        let invalid = || ProtiumError::Format("invalid footer".into());
        let src = &mut src;
        let count = |src: &mut &[u8]| {
            let count = usize::try_from(read_varint(src)?).ok()?;
            // Every entry needs at least one byte.
            (count <= src.len()).then_some(count)
        };

        // Compared before, see `schema_checksum`.
        read_checksum(src).ok_or_else(invalid)?;
        let writer = read_bytes(src)
            .and_then(|name| String::from_utf8(name.to_vec()).ok())
            .ok_or_else(invalid)?;
        let page_rows = read_varint(src)
            .and_then(|rows| usize::try_from(rows).ok())
            .filter(|&rows| rows > 0)
            .ok_or_else(invalid)?;
        let stripes = count(src).ok_or_else(invalid)?;
        let row_counts: Option<Vec<u64>> = (0..stripes).map(|_| read_varint(src)).collect();
        let row_counts = row_counts.ok_or_else(invalid)?;
        if row_counts.is_empty() {
            return Err(ProtiumError::Format("footer has no stripes".into()));
        }
        if row_counts
            .iter()
            .try_fold(0u64, |sum, &rows| sum.checked_add(rows))
            .is_none()
        {
            return Err(invalid());
        }

        let mut entries = Vec::new();
        let mut total = 0u64;
        for _ in 0..count(src).ok_or_else(invalid)? {
            let mut entry = || {
                let [kind] = read_array(src)?;
                let columns = usize::try_from(read_varint(src)?).ok()?;
                let block = Block {
                    offset: total,
                    length: read_varint(src)?,
                    raw_length: read_varint(src)?,
                    crc32c: read_checksum(src)?,
                };
                total = total.checked_add(block.length)?;
                Some((kind, columns, block))
            };
            entries.push(entry().ok_or_else(invalid)?);
        }
        let blocks_start = start
            .checked_sub(total)
            .filter(|&blocks_start| src.is_empty() && blocks_start >= body_start)
            .ok_or_else(invalid)?;

        let mut footer = Self {
            writer,
            page_rows,
            row_counts,
            blocks_start,
            body_length: blocks_start - body_start,
            leaf_types,
            paged_leaves,
            tail,
            locations: ColumnBlocks { blocks: Vec::new() },
            statistics: ColumnBlocks { blocks: Vec::new() },
            value_sets: ColumnBlocks { blocks: Vec::new() },
            bloom_filters: ColumnBlocks { blocks: Vec::new() },
            groups: None,
        };
        fn add<T>(blocks: &mut ColumnBlocks<T>, columns: usize, block: Block) {
            let first_column = blocks
                .blocks
                .last()
                .map_or(0, |b| b.first_column.saturating_add(b.columns));
            blocks.blocks.push(ColumnBlock {
                first_column,
                columns,
                block,
                content: OnceLock::new(),
                reading: Mutex::new(()),
            });
        }
        for (kind, columns, mut block) in entries {
            block.offset += blocks_start;
            match kind {
                k if k == BlockKind::Locations as u8 => add(&mut footer.locations, columns, block),
                k if k == BlockKind::Statistics as u8 => {
                    add(&mut footer.statistics, columns, block);
                }
                k if k == BlockKind::ValueSets as u8 => {
                    add(&mut footer.value_sets, columns, block);
                }
                k if k == BlockKind::BloomFilters as u8 => {
                    add(&mut footer.bloom_filters, columns, block);
                }
                k if k == BlockKind::Groups as u8 => {
                    if footer.groups.replace(block).is_some() {
                        return Err(invalid());
                    }
                }
                NEEDED.. => {
                    return Err(ProtiumError::Format(format!(
                        "the file needs something that this version of protium does not know \
                         (metadata kind {kind}). It was written by {}",
                        footer.writer
                    )));
                }
                _ => {}
            }
        }
        fn covered<T>(blocks: &ColumnBlocks<T>) -> usize {
            blocks
                .blocks
                .iter()
                .fold(0, |sum: usize, b| sum.saturating_add(b.columns))
        }
        let optional = [
            covered(&footer.statistics),
            covered(&footer.value_sets),
            covered(&footer.bloom_filters),
        ];
        if covered(&footer.locations) != columns || optional.iter().any(|&c| c != 0 && c != columns)
        {
            return Err(ProtiumError::Format(format!(
                "the footer does not describe the {columns} columns of the schema"
            )));
        }
        Ok(footer)
    }

    pub(super) fn stripes(&self) -> usize {
        self.row_counts.len()
    }

    pub(super) fn leaf_count(&self, column: usize) -> usize {
        self.leaf_types[column].len()
    }

    /// One entry per stripe.
    pub(super) fn locations<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<&[ColumnLocation]> {
        let decode = |src: &mut &[u8], column: usize| {
            let locations = read_locations(src, self.stripes(), &self.paged_leaves[column])?;
            let mut parts = locations.iter().flat_map(|l| &l.leaves);
            parts.all(|leaf| self.inside(leaf)).then_some(locations)
        };
        self.locations
            .column(inner, &self.tail, column, decode)?
            .map(Vec::as_slice)
            .ok_or_else(|| corrupted("a column has no location"))
    }

    /// Whether all parts of a leaf are in the body.
    fn inside(&self, leaf: &LeafParts) -> bool {
        let end = |part: &LeafLocation| part.offset.checked_add(part.length);
        leaf.iter()
            .all(|part| end(part).is_some_and(|end| end <= self.body_length))
    }

    /// `None` if the file has no statistics.
    pub(super) fn statistics<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<Option<&[PhysicalColumnStats]>> {
        let decode = |src: &mut &[u8], column: usize| {
            read_statistics(src, self.stripes(), &self.leaf_types[column])
        };
        let found = self.statistics.column(inner, &self.tail, column, decode)?;
        Ok(found.map(Vec::as_slice))
    }

    /// `None` if the file has no sets of distinct values.
    pub(super) fn value_sets<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<Option<&[Option<ContainmentFilter>]>> {
        let decode = |src: &mut &[u8], column: usize| {
            read_value_sets(src, self.stripes(), &self.leaf_types[column])
        };
        let found = self.value_sets.column(inner, &self.tail, column, decode)?;
        Ok(found.map(Vec::as_slice))
    }

    /// `None` if the file has no Bloom filters.
    pub(super) fn bloom_filters<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<Option<&[Option<BloomLocation>]>> {
        let decode = |src: &mut &[u8], column: usize| {
            let filters = read_bloom_locations(src, self.stripes(), self.leaf_types[column].len())?;
            let inside = |f: &BloomLocation| f.bits.offset + f.bits.length <= self.body_length;
            filters.iter().flatten().all(inside).then_some(filters)
        };
        let found = self
            .bloom_filters
            .column(inner, &self.tail, column, decode)?;
        Ok(found.map(Vec::as_slice))
    }

    /// The column groups of every stripe.
    pub(super) fn groups<R: Read + Seek>(&self, inner: &mut R) -> Result<Vec<Vec<GroupLocation>>> {
        let Some(block) = &self.groups else {
            return Ok(vec![Vec::new(); self.stripes()]);
        };
        let raw = block.read(inner, &self.tail)?;
        #[cfg(test)]
        let raw = super::damage::of_metadata(raw);
        let mut src = &raw[..];
        let inside = |g: &GroupLocation| self.inside(&g.row_numbers);
        read_groups(&mut src, self.stripes())
            .filter(|groups| src.is_empty() && groups.iter().flatten().all(inside))
            .ok_or_else(|| corrupted("invalid column groups"))
    }
}
