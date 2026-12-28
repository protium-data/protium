use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::core::coder::{ColumnData, DataType};
use crate::core::file::{HEADER_LEN, parts::Body, values::leaf_types};
use crate::core::footer_stats::{
    MinMaxValue, compute_filters_for_logical_column, compute_stats_for_logical_column,
};
use crate::core::schema::{DateUnit, FieldSpec, LogicalColumn, LogicalType, TimeUnit};

use super::blocks::{write_groups, write_locations, write_statistics, write_value_sets};
use super::*;

const HEADER: [u8; HEADER_LEN] = [7; HEADER_LEN];
/// The body is not looked at here.
const BODY: usize = 1 << 20;

fn types(columns: usize) -> Vec<Vec<Option<ValueType>>> {
    let number = Some(ValueType::Number(DataType::I64));
    // One leaf, two leaves, and none, like an empty struct.
    let column = |c: usize| match c % 3 {
        0 => vec![number.clone()],
        1 => vec![None, Some(ValueType::Utf8)],
        _ => vec![],
    };
    (0..columns).map(column).collect()
}

const PAGE_ROWS: usize = 100;

/// Every column has a leaf that is not cut into pages after the first.
fn paged(columns: usize) -> Vec<Vec<bool>> {
    let types = types(columns).into_iter();
    types
        .map(|leaves| (0..leaves.len()).map(|leaf| leaf == 0).collect())
        .collect()
}

fn location(seed: usize) -> LeafLocation {
    match seed % 300 {
        0 => LeafLocation::default(),
        length => LeafLocation {
            offset: (seed * 7919 % 100_000) as u64,
            length: length as u64,
            crc32c: seed as u32 * 65_537,
        },
    }
}

/// The parts of a leaf in a column with 0, 1 or 4 pages.
fn parts(seed: usize, pages: usize, paged: bool) -> LeafParts {
    if pages < 2 || !paged {
        return LeafParts {
            shared: LeafLocation::default(),
            pages: vec![location(seed)],
        };
    }
    LeafParts {
        shared: location(seed * 300 % 900),
        pages: (0..pages).map(|page| location(seed + page)).collect(),
    }
}

/// Entries that differ, and where everything is missing now and then.
fn entry(ty: &Option<ValueType>, seed: usize, parts: LeafParts) -> LeafEntry {
    let value = |i: usize| match ty {
        Some(ValueType::Utf8) => MinMaxValue::Utf8(format!("text {i:06}")),
        _ => MinMaxValue::I64(i as i64 * 31 - 5000),
    };
    let known = ty.is_some() && !seed.is_multiple_of(5);
    LeafEntry {
        parts: Arc::new(parts),
        stats: PhysicalColumnStats {
            min: known.then(|| value(seed)),
            max: known.then(|| value(seed + seed % 3)),
            null_count: (!seed.is_multiple_of(4)).then_some((seed % 3) as u64),
            has_non_finite: [None, Some(false), Some(true)][seed % 3],
        },
        filter: match seed % 7 {
            1 if known => Some(ContainmentFilter::DistinctSet(
                (seed..seed + 5).map(value).collect(),
            )),
            2 if known => Some(ContainmentFilter::Bloom {
                bits: vec![seed as u8; 16],
                m: 128,
                k: 3,
            }),
            _ => None,
        },
    }
}

fn stripes(columns: usize, count: usize) -> Vec<StripeIndex> {
    let types = types(columns);
    let mut seed = 0;
    (0..count)
        .map(|stripe| StripeIndex {
            row_count: 1000 + stripe as u64,
            columns: types
                .iter()
                .enumerate()
                .map(|(column, leaves)| {
                    let pages = [4, 1, 0][(stripe + column / 3) % 3];
                    let leaves = leaves.iter().enumerate().map(|(leaf, ty)| {
                        seed += 1;
                        entry(ty, seed, parts(seed, pages, leaf == 0))
                    });
                    let leaves = leaves.collect();
                    ColumnEntry { pages, leaves }
                })
                .collect(),
            groups: (0..stripe % 3)
                .map(|group| GroupLocation {
                    columns: vec![group, group + 3],
                    distinct: 17,
                    row_numbers: parts(stripe, 1 + group * 3, true),
                    encoding: vec![CoderSpec::new("zstd").with_param("level", 6)],
                })
                .collect(),
        })
        .collect()
}

fn write(stripes: &[StripeIndex]) -> Vec<u8> {
    let mut body = Body::new(Vec::new());
    body.add(&[0; BODY]).unwrap();
    write_tail(body, stripes, "test 1", PAGE_ROWS, Some(42), &HEADER).unwrap()
}

/// Where the footer is, without the trailer.
fn footer_range(file: &[u8]) -> std::ops::Range<usize> {
    let end = file.len() - 12 - HEADER_LEN;
    let length = u64::from_le_bytes(file[end..end + 8].try_into().unwrap());
    end - length as usize..end
}

fn open(file: &[u8], columns: usize) -> Result<Footer> {
    let range = footer_range(file);
    // The blocks are not in the tail, so they are read from the file.
    let tail = Tail {
        start: range.start as u64,
        bytes: file[range.clone()].to_vec(),
    };
    assert_eq!(Footer::schema_checksum(&tail.bytes)?, 42);
    Footer::parse(tail, range.len(), 0, types(columns), paged(columns))
}

fn check(file: &[u8], stripes: &[StripeIndex]) {
    let columns = stripes[0].columns.len();
    let footer = open(file, columns).unwrap();
    assert_eq!(footer.writer, "test 1");
    assert_eq!(footer.page_rows, PAGE_ROWS);
    let mut file = Cursor::new(file);
    assert!(
        footer
            .row_counts
            .iter()
            .eq(stripes.iter().map(|s| &s.row_count))
    );
    let groups = footer.groups(&mut file).unwrap();
    assert!(groups.iter().eq(stripes.iter().map(|s| &s.groups)));
    for column in (0..columns).rev() {
        let expected = || stripes.iter().flat_map(|s| &s.columns[column].leaves);
        let locations = footer.locations(&mut file, column).unwrap();
        assert_eq!(locations.len(), stripes.len());
        for (location, stripe) in locations.iter().zip(stripes) {
            let expected = &stripe.columns[column];
            assert_eq!(location.pages, expected.pages);
            let leaves = expected.leaves.iter().map(|leaf| &*leaf.parts);
            assert!(location.leaves.iter().eq(leaves));
        }
        let stats = footer.statistics(&mut file, column).unwrap().unwrap();
        let expected_stats: Vec<_> = expected().map(|leaf| &leaf.stats).collect();
        assert_eq!(format!("{stats:?}"), format!("{expected_stats:?}"));
        let sets = footer.value_sets(&mut file, column).unwrap().unwrap();
        assert_eq!(sets.len(), expected().count());
        let blooms = footer.bloom_filters(&mut file, column).unwrap();
        // Without a single filter there are no blocks for them.
        let blooms = blooms.map_or(vec![None; sets.len()], <[_]>::to_vec);
        for ((set, bloom), leaf) in sets.iter().zip(blooms).zip(expected()) {
            let filter = match bloom {
                Some(bloom) => Some(bloom.read(&mut file, 0, "c", 0).unwrap()),
                None => set.clone(),
            };
            assert_eq!(filter, leaf.filter);
        }
    }
}

#[test]
fn everything_comes_back() {
    for (columns, count) in [(1, 1), (6, 1), (6, 40), (4000, 3)] {
        let stripes = stripes(columns, count);
        let file = write(&stripes);
        let blocks = open(&file, columns).unwrap().locations.blocks.len();
        assert_eq!(blocks > 1, columns == 4000, "{blocks} blocks");
        // One column does not have both kinds of filters.
        if columns > 1 {
            check(&file, &stripes);
        }
    }
}

/// All threads that read a file need the same metadata at the same time.
#[test]
fn threads_decode_a_block_once() {
    let file = write(&stripes(6, 40));
    let footer = open(&file, 6).unwrap();
    let decoded = AtomicUsize::new(0);
    let decode = |src: &mut &[u8], column: usize| {
        decoded.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(1));
        read_locations(src, footer.stripes(), &footer.paged_leaves[column])
    };
    let read = || {
        let mut file = Cursor::new(&file);
        let locations = &footer.locations;
        let locations = locations.column(&mut file, &footer.tail, 0, decode);
        assert_eq!(locations.unwrap().unwrap().len(), 40);
    };
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(read);
        }
    });
    assert_eq!(decoded.load(Ordering::Relaxed), 6);
}

/// `file` with 6 columns and 2 stripes, and another metadata block.
fn with_block(file: &[u8], kind: u8) -> Vec<u8> {
    let footer = footer_range(file);
    let blocks_start = open(file, 6).unwrap().blocks_start as usize;

    // CRC32C, "test 1" with its length, rows per page, 2 stripes with row counts of 2
    // bytes, and the number of blocks.
    let count_at = footer.start + 4 + 7 + 1 + 1 + 2 * 2;
    let mut changed = file[footer.clone()].to_vec();
    changed[count_at - footer.start] += 1;
    let block = [kind, 0, 3, 3, 0, 0, 0, 0];
    changed.splice(
        count_at - footer.start + 1..count_at - footer.start + 1,
        block,
    );

    let mut new = file[..blocks_start].to_vec();
    new.extend([1, 2, 3]);
    new.extend(&file[blocks_start..footer.start]);
    new.extend(&changed);
    new.extend((changed.len() as u64).to_le_bytes());
    new.extend([0; 4]);
    new.extend(HEADER);
    new
}

/// Later versions may add blocks that this one does not know.
#[test]
fn unknown_blocks_are_ignored_unless_they_are_needed() {
    let stripes = stripes(6, 2);
    let file = write(&stripes);
    for kind in [0, 4, NEEDED - 1] {
        check(&with_block(&file, kind), &stripes);
    }
    for kind in [NEEDED + 2, 255] {
        let error = open(&with_block(&file, kind), 6).err().unwrap().to_string();
        let expected = format!("(metadata kind {kind}). It was written by test 1");
        assert!(error.contains(&expected), "{error}");
    }
    // There is one list of column groups.
    assert!(open(&with_block(&file, BlockKind::Groups as u8), 6).is_err());
}

#[test]
fn damaged_blocks_are_errors() {
    let stripes = stripes(6, 2);
    let file = write(&stripes);
    let blocks = open(&file, 6).unwrap().blocks_start as usize..footer_range(&file).start;
    for at in blocks {
        let mut file = file.clone();
        file[at] ^= 1;
        let footer = open(&file, 6).unwrap();
        let mut file = Cursor::new(&file);
        let damaged = [
            footer.locations(&mut file, 0).is_err(),
            footer.statistics(&mut file, 0).is_err(),
            footer.value_sets(&mut file, 0).is_err(),
            footer.bloom_filters(&mut file, 0).is_err(),
            footer.groups(&mut file).is_err(),
        ];
        assert_eq!(damaged.iter().filter(|&&d| d).count(), 1, "{at}");
    }
}

/// A file can claim any number of pages for a struct without fields.
#[test]
fn pages_of_a_column_without_leaves_take_no_time() {
    let mut stripes = stripes(3, 1);
    assert!(stripes[0].columns[2].leaves.is_empty());
    stripes[0].columns[2].pages = usize::MAX;
    check(&write(&stripes), &stripes);
}

/// Without the checksums, wrong bytes are an error or give wrong values, but nothing
/// worse.
#[test]
fn wrong_bytes_do_not_panic() {
    let stripes = stripes(6, 3);
    let types = types(6);
    let mut contents: Vec<Vec<u8>> = vec![Vec::new(); 5];
    write_locations(&mut contents[0], &stripes, 1);
    write_statistics(&mut contents[1], &stripes, 1);
    write_value_sets(&mut contents[2], &stripes, 1);
    write_groups(&mut contents[3], &stripes).unwrap();
    contents[4] = file_footer(&stripes);
    let decode = |i: usize, bytes: &[u8]| {
        let src = &mut &bytes[..];
        match i {
            0 => read_locations(src, 3, &paged(6)[1]).is_some(),
            1 => read_statistics(src, 3, &types[1]).is_some(),
            2 => read_value_sets(src, 3, &types[1]).is_some(),
            3 => read_groups(src, 3).is_some(),
            _ => {
                let tail = Tail {
                    start: BODY as u64,
                    bytes: bytes.to_vec(),
                };
                Footer::parse(tail, bytes.len(), 0, types.clone(), paged(6)).is_ok()
            }
        }
    };
    for (i, content) in contents.iter().enumerate() {
        assert!(decode(i, content), "{i}");
        for len in 0..content.len() {
            assert!(!decode(i, &content[..len]), "{i} {len}");
        }
        for at in 0..content.len() {
            for byte in [0, 1, 0x7f, 0x80, 0xff] {
                let mut content = content.clone();
                content[at] = byte;
                decode(i, &content);
            }
        }
    }
}

/// The types that follow from the schema are those of the values.
#[test]
fn statistics_of_every_type_come_back() {
    use LogicalColumn as C;
    use LogicalType as T;
    let times = || vec![-5i64, 7, 7, 1 << 40];
    let unit = TimeUnit::Micros;
    let decimals = || vec![-5i128, 0, 1 << 90];
    let (precision, scale) = (38, 4);
    let number = |data_type| T::Primitive { data_type };
    let nullable = |inner| T::Nullable {
        inner: Box::new(inner),
    };
    let utf8 = || C::utf8(["a", "", "é", &"x".repeat(300)]).unwrap();
    let mut cases = vec![
        (T::Bool, C::Bool(vec![true, false])),
        (T::Utf8, utf8()),
        (
            T::Binary,
            C::binary(vec![vec![0, 255], vec![7; 300]]).unwrap(),
        ),
        (T::Uuid, C::Uuid(vec![1, u128::MAX, 5])),
        (
            T::Date {
                unit: DateUnit::Days,
            },
            C::Date32 {
                values: vec![-3, 20_000],
            },
        ),
        (
            T::Date {
                unit: DateUnit::Millis,
            },
            C::Date64 { values: times() },
        ),
        (
            T::Datetime {
                unit,
                timezone: Some("UTC".into()),
            },
            C::Datetime { values: times() },
        ),
        (T::Time { unit }, C::Time { values: times() }),
        (T::Duration { unit }, C::Duration { values: times() }),
        (
            T::Decimal128 { precision, scale },
            C::Decimal128 { values: decimals() },
        ),
        (
            T::Decimal256 { precision, scale },
            C::Decimal256 {
                values: decimals().into_iter().map(Into::into).collect(),
            },
        ),
        (
            nullable(T::Dictionary {
                inner: Box::new(T::Utf8),
            }),
            C::Nullable {
                present: vec![true, false, true],
                value: Box::new(C::Dictionary {
                    dictionary: Box::new(utf8()),
                    indices: vec![0, 3],
                }),
            },
        ),
        (
            T::List {
                inner: Box::new(number(DataType::I64)),
            },
            C::List {
                offsets: vec![0, 1, 4],
                values: Box::new(C::Primitive(ColumnData::I64(times()))),
            },
        ),
        (
            T::Map {
                key: Box::new(T::Utf8),
                value: Box::new(T::Time { unit }),
            },
            C::Map {
                offsets: vec![0, 4],
                keys: Box::new(utf8()),
                values: Box::new(C::Time { values: times() }),
            },
        ),
        (
            T::Struct {
                fields: vec![
                    FieldSpec::new("a", T::Uuid, vec![]),
                    FieldSpec::new("b", nullable(T::Bool), vec![]),
                ],
            },
            C::Struct {
                fields: vec![
                    ("a".into(), C::Uuid(vec![3, 4])),
                    (
                        "b".into(),
                        C::Nullable {
                            present: vec![false, true],
                            value: Box::new(C::Bool(vec![true])),
                        },
                    ),
                ],
            },
        ),
        (
            T::Union {
                variants: vec![("t".into(), T::Utf8), ("n".into(), number(DataType::F64))],
            },
            C::Union {
                tags: vec![0, 1, 0, 0, 0],
                variants: vec![
                    ("t".into(), utf8()),
                    ("n".into(), C::Primitive(ColumnData::F64(vec![1.5]))),
                ],
            },
        ),
    ];
    for numbers in [
        ColumnData::I8(vec![-7, 3]),
        ColumnData::I16(vec![-7, 3]),
        ColumnData::I32(vec![-7, 3]),
        ColumnData::I64(vec![-7, 3]),
        ColumnData::U8(vec![7, 3]),
        ColumnData::U16(vec![7, 3]),
        ColumnData::U32(vec![7, 3]),
        ColumnData::U64(vec![7, u64::MAX]),
        ColumnData::F16(vec![half::f16::from_f32(0.5), half::f16::NAN]),
        ColumnData::F32(vec![0.1, f32::INFINITY]),
        ColumnData::F64(vec![-0.0, 0.1]),
    ] {
        cases.push((number(numbers.data_type()), C::Primitive(numbers)));
    }

    for (lt, column) in cases {
        let stats = compute_stats_for_logical_column(&column, &lt);
        let filters = compute_filters_for_logical_column(&column, &lt, false);
        assert_eq!(column.decompose(&lt).unwrap().len(), stats.len());
        let leaves = stats.into_iter().zip(filters);
        let leaves = leaves.map(|(stats, filter)| LeafEntry {
            parts: Arc::default(),
            stats,
            filter,
        });
        let stripe = [StripeIndex {
            row_count: 1,
            columns: vec![ColumnEntry {
                pages: 1,
                leaves: leaves.collect(),
            }],
            groups: Vec::new(),
        }];
        let mut bytes = Vec::new();
        write_statistics(&mut bytes, &stripe, 0);
        write_value_sets(&mut bytes, &stripe, 0);
        let src = &mut &bytes[..];
        let types = leaf_types(&lt);
        let stats = read_statistics(src, 1, &types).unwrap();
        let sets = read_value_sets(src, 1, &types).unwrap();
        assert!(src.is_empty());
        let written = &stripe[0].columns[0].leaves;
        assert_eq!((stats.len(), sets.len()), (written.len(), written.len()));
        for ((stats, set), leaf) in stats.iter().zip(&sets).zip(written) {
            assert_eq!(format!("{stats:?}"), format!("{:?}", leaf.stats), "{lt:?}");
            assert_eq!(format!("{set:?}"), format!("{:?}", leaf.filter), "{lt:?}");
        }
    }
}

fn file_footer(stripes: &[StripeIndex]) -> Vec<u8> {
    let file = write(stripes);
    file[footer_range(&file)].to_vec()
}
