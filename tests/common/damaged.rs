//! Columns that do not have their type, or whose parts do not fit together.

use protium::schema::encodings::default_encodings;
use protium::{ColumnData, DataType, FieldSpec, LogicalColumn, LogicalType};

type Column = (LogicalType, LogicalColumn);

fn numbers(rows: usize) -> LogicalColumn {
    LogicalColumn::Primitive(ColumnData::I64((0..rows as i64).collect()))
}

fn struct_type(names: &[&str], lt: &LogicalType) -> LogicalType {
    let field = |name: &&str| FieldSpec::new(*name, lt.clone(), default_encodings(lt));
    LogicalType::Struct {
        fields: names.iter().map(field).collect(),
    }
}

fn damaged_columns_alone() -> Vec<Column> {
    use LogicalColumn as C;
    use LogicalType as T;
    let int = || T::Primitive {
        data_type: DataType::I64,
    };
    let some = |rows| Box::new(numbers(rows));
    let mut columns = vec![
        (T::Utf8, numbers(3)),
        (int(), C::Primitive(ColumnData::I32(vec![1, 2, 3]))),
    ];
    for present in [vec![true; 2], vec![true; 4], vec![true, false, true]] {
        let lt = T::Nullable {
            inner: Box::new(int()),
        };
        columns.push((
            lt,
            C::Nullable {
                present,
                value: some(3),
            },
        ));
    }
    for offsets in [vec![], vec![0], vec![1, 3], vec![0, 4], vec![0, 4, 3]] {
        let lt = T::List {
            inner: Box::new(int()),
        };
        columns.push((
            lt,
            C::List {
                offsets,
                values: some(3),
            },
        ));
    }
    let map = || T::Map {
        key: Box::new(int()),
        value: Box::new(int()),
    };
    for (offsets, keys, values) in [
        (vec![0, 3], 2, 3),
        (vec![0, 3], 3, 2),
        (vec![0, 4], 3, 3),
        (vec![0, 4, 3], 3, 3),
    ] {
        columns.push((
            map(),
            C::Map {
                offsets,
                keys: some(keys),
                values: some(values),
            },
        ));
    }
    for fields in [
        vec![("a", 3)],
        vec![("a", 3), ("c", 3)],
        vec![("a", 3), ("b", 4)],
    ] {
        let fields = fields.into_iter();
        let fields = fields.map(|(name, rows)| (name.to_owned(), numbers(rows)));
        let fields = fields.collect();
        columns.push((struct_type(&["a", "b"], &int()), C::Struct { fields }));
    }
    let named = |variants: &[(&str, usize)]| -> Vec<(String, LogicalColumn)> {
        let variants = variants.iter();
        variants
            .map(|&(name, rows)| (name.to_owned(), numbers(rows)))
            .collect()
    };
    for (tags, variants) in [
        (vec![0, 1, 2], named(&[("a", 1), ("b", 1)])),
        (vec![0, 1, 1], named(&[("a", 1), ("b", 1)])),
        (vec![0, 1, 1], named(&[("a", 2), ("b", 2)])),
        (vec![0, 1, 1], named(&[("a", 1), ("c", 2)])),
        (vec![0, 0, 0], named(&[("a", 3)])),
    ] {
        let lt = T::Union {
            variants: vec![("a".into(), int()), ("b".into(), int())],
        };
        columns.push((lt, C::Union { tags, variants }));
    }
    for indices in [vec![3; 5], vec![0, 0, 3], vec![u32::MAX]] {
        let lt = T::Dictionary {
            inner: Box::new(int()),
        };
        columns.push((
            lt,
            C::Dictionary {
                dictionary: some(3),
                indices,
            },
        ));
    }
    columns
}

/// Every function that takes a column and its type must refuse these.
pub fn damaged_columns() -> Vec<Column> {
    let mut all = Vec::new();
    for (lt, column) in damaged_columns_alone() {
        let rows = column.row_count();
        let nullable = LogicalType::Nullable {
            inner: Box::new(lt.clone()),
        };
        let list = LogicalType::List {
            inner: Box::new(lt.clone()),
        };
        let value = || Box::new(column.clone());
        all.push((
            nullable,
            LogicalColumn::Nullable {
                present: [vec![true; rows], vec![false]].concat(),
                value: value(),
            },
        ));
        all.push((
            list,
            LogicalColumn::List {
                offsets: vec![0, rows as u32],
                values: value(),
            },
        ));
        let fields = vec![("x".to_owned(), column.clone())];
        all.push((struct_type(&["x"], &lt), LogicalColumn::Struct { fields }));
        all.push((lt, column));
    }
    all
}
