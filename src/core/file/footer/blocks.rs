//! Encode and decode the uncompressed payload of each metadata block.

use crate::core::error::Result;
use crate::core::file::values::{
    ValueType, read_array, read_bytes, read_sorted, read_value, write_bytes, write_sorted,
    write_value,
};
use crate::core::footer_stats::{ContainmentFilter, PhysicalColumnStats};
use crate::core::varint::{read_varint, write_varint};

use super::{
    BloomLocation, ColumnEntry, ColumnLocation, GroupLocation, LeafEntry, LeafLocation, LeafParts,
    StripeIndex,
};

/// A location is stored as its length and, unless that is 0, the distance from the end of
/// the one before, zigzag-encoded. Most distances are 0. Negative ones lead to bytes that
/// are shared with something before, and the next distance is not counted from there but
/// from the same place. The checksums come after all locations, without those of length 0.
#[derive(Default)]
struct LocationList {
    end: u64,
    checksums: Vec<u8>,
}

impl LocationList {
    fn write(&mut self, out: &mut Vec<u8>, location: &LeafLocation) {
        write_varint(out, location.length);
        if location.length == 0 {
            return;
        }
        let distance = location.offset.wrapping_sub(self.end) as i64;
        write_varint(out, ((distance << 1) ^ (distance >> 63)) as u64);
        if distance >= 0 {
            self.end = location.offset + location.length;
        }
        self.checksums.extend(location.crc32c.to_le_bytes());
    }

    /// The checksum is not known yet.
    fn read(&mut self, src: &mut &[u8]) -> Option<LeafLocation> {
        let length = read_varint(src)?;
        if length == 0 {
            return Some(LeafLocation::default());
        }
        let bits = read_varint(src)?;
        let distance = (bits >> 1) as i64 ^ -((bits & 1) as i64);
        let offset = self.end.wrapping_add(distance as u64);
        let end = offset.checked_add(length)?;
        if distance >= 0 {
            self.end = end;
        }
        Some(LeafLocation {
            offset,
            length,
            crc32c: 0,
        })
    }

    /// The leaves of a column: first what is needed for all pages or is not cut, and then
    /// page after page.
    fn write_leaves<'a>(
        &mut self,
        out: &mut Vec<u8>,
        leaves: impl Iterator<Item = &'a LeafParts> + Clone,
    ) {
        for leaf in leaves.clone() {
            match &leaf.pages[..] {
                [page] => self.write(out, page),
                _ => self.write(out, &leaf.shared),
            }
        }
        let cut = leaves.filter(|leaf| leaf.pages.len() > 1);
        let pages = cut.clone().map(|leaf| leaf.pages.len()).max();
        for page in 0..pages.unwrap_or(0) {
            for leaf in cut.clone() {
                self.write(out, &leaf.pages[page]);
            }
        }
    }

    /// `paged` tells which leaves are cut into pages.
    fn read_leaves(
        &mut self,
        src: &mut &[u8],
        pages: usize,
        paged: &[bool],
    ) -> Option<Vec<LeafParts>> {
        let cut = |leaf: usize| pages > 1 && paged[leaf];
        let cut_leaves = (0..paged.len()).filter(|&leaf| cut(leaf)).count();
        // Every location needs at least one byte.
        if cut_leaves.checked_mul(pages)? > src.len() {
            return None;
        }
        let mut leaves = Vec::with_capacity(paged.len());
        for leaf in 0..paged.len() {
            let location = self.read(src)?;
            leaves.push(if cut(leaf) {
                LeafParts {
                    shared: location,
                    pages: Vec::with_capacity(pages),
                }
            } else {
                LeafParts {
                    shared: LeafLocation::default(),
                    pages: vec![location],
                }
            });
        }
        if cut_leaves > 0 {
            for _ in 0..pages {
                for (i, leaf) in leaves.iter_mut().enumerate() {
                    if cut(i) {
                        leaf.pages.push(self.read(src)?);
                    }
                }
            }
        }
        Some(leaves)
    }
}

/// Fill in the checksum of a location, unless its length is 0.
fn fill_checksum(src: &mut &[u8], location: &mut LeafLocation) -> Option<()> {
    if location.length > 0 {
        location.crc32c = read_checksum(src)?;
    }
    Some(())
}

/// Fill in all checksums, in the order of [`LocationList::write_leaves`].
fn fill_checksums(src: &mut &[u8], leaves: &mut [LeafParts]) -> Option<()> {
    let mut pages = 0;
    for leaf in leaves.iter_mut() {
        match &mut leaf.pages[..] {
            [page] => fill_checksum(src, page)?,
            cut => {
                pages = cut.len();
                fill_checksum(src, &mut leaf.shared)?;
            }
        }
    }
    for page in 0..pages {
        for leaf in leaves.iter_mut().filter(|leaf| leaf.pages.len() > 1) {
            fill_checksum(src, &mut leaf.pages[page])?;
        }
    }
    Some(())
}

pub(super) fn read_checksum(src: &mut &[u8]) -> Option<u32> {
    read_array(src).map(u32::from_le_bytes)
}

/// For every stripe the number of pages of a column and the locations of its leaves, see
/// [`LocationList`].
pub(super) fn write_locations(out: &mut Vec<u8>, stripes: &[StripeIndex], column: usize) {
    let mut list = LocationList::default();
    for stripe in stripes {
        let ColumnEntry { pages, leaves } = &stripe.columns[column];
        write_varint(out, *pages as u64);
        list.write_leaves(out, leaves.iter().map(|leaf| &*leaf.parts));
    }
    out.extend(list.checksums);
}

/// `paged` has one entry per leaf.
pub(super) fn read_locations(
    src: &mut &[u8],
    stripes: usize,
    paged: &[bool],
) -> Option<Vec<ColumnLocation>> {
    let mut list = LocationList::default();
    let mut columns = Vec::with_capacity(stripes);
    for _ in 0..stripes {
        let pages = usize::try_from(read_varint(src)?).ok()?;
        let leaves = list.read_leaves(src, pages, paged)?;
        columns.push(ColumnLocation { pages, leaves });
    }
    for column in &mut columns {
        fill_checksums(src, &mut column.leaves)?;
    }
    Some(columns)
}

/// What is known about a leaf in a stripe: the first byte of its statistics.
mod known {
    pub(super) const NULL_COUNT: u8 = 1;
    /// The null count is not 0, and follows.
    pub(super) const NULLS: u8 = 1 << 1;
    pub(super) const MIN: u8 = 1 << 2;
    pub(super) const MAX: u8 = 1 << 3;
    /// The maximum is the minimum and is not stored.
    pub(super) const MAX_IS_MIN: u8 = 1 << 4;
    /// Whether there are NaN or infinite values.
    pub(super) const FINITENESS: u8 = 1 << 5;
    pub(super) const NON_FINITE: u8 = 1 << 6;
}

/// For every leaf of a column and every stripe a byte with the flags in [`known`], and
/// then in the same order the null counts and bounds that the flags announce.
pub(super) fn write_statistics(out: &mut Vec<u8>, stripes: &[StripeIndex], column: usize) {
    let mut values = Vec::new();
    for stats in by_leaf(stripes, column).map(|leaf| &leaf.stats) {
        let mut flags = 0;
        if let Some(nulls) = stats.null_count {
            flags |= known::NULL_COUNT;
            if nulls > 0 {
                flags |= known::NULLS;
                write_varint(&mut values, nulls);
            }
        }
        if let Some(min) = &stats.min {
            flags |= known::MIN;
            write_value(&mut values, min);
        }
        if let Some(max) = &stats.max {
            flags |= known::MAX;
            let same = |min| encoded(min) == encoded(max);
            if stats.min.as_ref().is_some_and(same) {
                flags |= known::MAX_IS_MIN;
            } else {
                write_value(&mut values, max);
            }
        }
        if let Some(non_finite) = stats.has_non_finite {
            flags |= known::FINITENESS;
            if non_finite {
                flags |= known::NON_FINITE;
            }
        }
        out.push(flags);
    }
    out.extend(values);
}

fn encoded(value: &crate::core::MinMaxValue) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_value(&mut bytes, value);
    bytes
}

/// `types` has one entry per leaf.
pub(super) fn read_statistics(
    src: &mut &[u8],
    stripes: usize,
    types: &[Option<ValueType>],
) -> Option<Vec<PhysicalColumnStats>> {
    let (flags, rest) = src.split_at_checked(stripes.checked_mul(types.len())?)?;
    *src = rest;
    let mut by_leaf = Vec::with_capacity(flags.len());
    for (i, &flags) in flags.iter().enumerate() {
        let ty = types[i / stripes].as_ref();
        let has = |flag| flags & flag != 0;
        let null_count = match (has(known::NULL_COUNT), has(known::NULLS)) {
            (true, true) => Some(read_varint(src)?),
            (true, false) => Some(0),
            _ => None,
        };
        let min = match has(known::MIN) {
            true => Some(read_value(src, ty?)?),
            false => None,
        };
        let max = match (has(known::MAX), has(known::MAX_IS_MIN)) {
            (true, true) => Some(min.clone()?),
            (true, false) => Some(read_value(src, ty?)?),
            _ => None,
        };
        by_leaf.push(PhysicalColumnStats {
            min,
            max,
            null_count,
            has_non_finite: has(known::FINITENESS).then(|| has(known::NON_FINITE)),
        });
    }
    Some(by_stripe(by_leaf, stripes))
}

/// For every leaf of a column and every stripe the distinct values, see
/// [`write_sorted`]. Without a set there are 0 of them.
pub(super) fn write_value_sets(out: &mut Vec<u8>, stripes: &[StripeIndex], column: usize) {
    for leaf in by_leaf(stripes, column) {
        match &leaf.filter {
            Some(ContainmentFilter::DistinctSet(values)) => write_sorted(out, values),
            _ => write_varint(out, 0),
        }
    }
}

/// See [`ValueType::in_filters`] for their types.
pub(super) fn read_value_sets(
    src: &mut &[u8],
    stripes: usize,
    types: &[Option<ValueType>],
) -> Option<Vec<Option<ContainmentFilter>>> {
    let mut by_leaf = Vec::with_capacity(stripes * types.len());
    for ty in types {
        let ty = ty.as_ref().map(ValueType::in_filters);
        for _ in 0..stripes {
            let values = match &ty {
                Some(ty) => read_sorted(src, ty)?,
                None if read_varint(src)? == 0 => Vec::new(),
                None => return None,
            };
            by_leaf.push((!values.is_empty()).then_some(ContainmentFilter::DistinctSet(values)));
        }
    }
    Some(by_stripe(by_leaf, stripes))
}

/// For every leaf of a column and every stripe the number of hash functions as a byte,
/// which is 0 without a filter, and then the locations of the filters, see
/// [`LocationList`].
pub(super) fn write_bloom_locations(out: &mut Vec<u8>, filters: &[Option<BloomLocation>]) {
    out.extend(filters.iter().map(|f| f.map_or(0, |f| f.k)));
    let mut list = LocationList::default();
    for filter in filters.iter().flatten() {
        list.write(out, &filter.bits);
    }
    out.extend(list.checksums);
}

pub(super) fn read_bloom_locations(
    src: &mut &[u8],
    stripes: usize,
    leaves: usize,
) -> Option<Vec<Option<BloomLocation>>> {
    let (hashes, rest) = src.split_at_checked(stripes.checked_mul(leaves)?)?;
    *src = rest;
    let count = hashes.iter().filter(|&&k| k > 0).count();
    let mut list = LocationList::default();
    let locations: Option<Vec<_>> = (0..count).map(|_| list.read(src)).collect();
    let mut locations = locations?;
    for location in &mut locations {
        fill_checksum(src, location)?;
    }
    let mut locations = locations.into_iter();
    let filters = hashes.iter().map(|&k| {
        let bits = if k > 0 { locations.next() } else { None };
        bits.map(|bits| BloomLocation { bits, k })
    });
    Some(by_stripe(filters.collect(), stripes))
}

/// For every stripe the number of groups, and for every group the number of its columns,
/// their positions in the schema, the number of distinct rows, the number of pages of the
/// row numbers, where these are, see [`LocationList`], and their encoding as JSON with its
/// length.
pub(super) fn write_groups(out: &mut Vec<u8>, stripes: &[StripeIndex]) -> Result<()> {
    for stripe in stripes {
        write_varint(out, stripe.groups.len() as u64);
        for group in &stripe.groups {
            write_varint(out, group.columns.len() as u64);
            for &column in &group.columns {
                write_varint(out, column as u64);
            }
            write_varint(out, group.distinct);
            write_varint(out, group.row_numbers.pages.len() as u64);
            let mut list = LocationList::default();
            list.write_leaves(out, std::iter::once(&group.row_numbers));
            out.extend(list.checksums);
            write_bytes(out, &serde_json::to_vec(&group.encoding)?);
        }
    }
    Ok(())
}

pub(super) fn read_groups(src: &mut &[u8], stripes: usize) -> Option<Vec<Vec<GroupLocation>>> {
    let list = |src: &mut &[u8]| {
        let count = usize::try_from(read_varint(src)?).ok()?;
        // Every entry needs at least one byte.
        (count <= src.len()).then_some(count)
    };
    let mut all = Vec::with_capacity(stripes);
    for _ in 0..stripes {
        let mut groups = Vec::new();
        for _ in 0..list(src)? {
            let columns = (0..list(src)?)
                .map(|_| usize::try_from(read_varint(src)?).ok())
                .collect::<Option<_>>()?;
            let distinct = read_varint(src)?;
            let pages = usize::try_from(read_varint(src)?).ok()?;
            let mut row_numbers = LocationList::default().read_leaves(src, pages, &[true])?;
            fill_checksums(src, &mut row_numbers)?;
            groups.push(GroupLocation {
                columns,
                distinct,
                row_numbers: row_numbers.pop()?,
                encoding: serde_json::from_slice(read_bytes(src)?).ok()?,
            });
        }
        all.push(groups);
    }
    Some(all)
}

/// The leaves of a column in the order leaf, stripe. What the stripes know about a leaf is
/// similar, so this compresses better than the order stripe, leaf.
pub(super) fn by_leaf(stripes: &[StripeIndex], column: usize) -> impl Iterator<Item = &LeafEntry> {
    let leaves = stripes
        .first()
        .map_or(0, |s| s.columns[column].leaves.len());
    let of_leaf = move |leaf: usize| {
        let entries = stripes.iter().map(move |s| &s.columns[column].leaves);
        entries.map(move |leaves| &leaves[leaf])
    };
    (0..leaves).flat_map(of_leaf)
}

/// Change the order leaf, stripe to stripe, leaf.
fn by_stripe<T>(by_leaf: Vec<T>, stripes: usize) -> Vec<T> {
    let leaves = by_leaf.len() / stripes.max(1);
    let mut entries: Vec<(usize, T)> = by_leaf
        .into_iter()
        .enumerate()
        .map(|(i, entry)| (i % stripes * leaves + i / stripes, entry))
        .collect();
    entries.sort_unstable_by_key(|&(place, _)| place);
    entries.into_iter().map(|(_, entry)| entry).collect()
}
