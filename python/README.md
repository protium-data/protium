# pyprotium

Reads and writes [Protium](https://github.com/protium-data/protium) files with PyArrow, pandas and
NumPy. `.protium` is a columnar file format. Measurements, such as those of mobile networks, need
about half as much space in it as in Parquet.

## Install

Use Python 3.9 or later. To run all the examples, install the pandas extra. It includes PyArrow.

```bash
python -m pip install "pyprotium[pandas]"
```

For Arrow tables, batches and filters without pandas, use `python -m pip install "pyprotium[arrow]"`.
For the [NumPy functions](#without-pyarrow), `read_metadata` and `verify`, use
`python -m pip install pyprotium`.

## Write and read a file

```python
import pandas as pd
import pyprotium

df = pd.DataFrame({
    "cell": [101, 102, 103],
    "operator": ["A", "B", "A"],
    "rsrp": [-95.5, -101.0, None],
})
pyprotium.write_table("cells.protium", df)

table = pyprotium.read_table("cells.protium", columns=["cell", "rsrp"])   # a pyarrow.Table
print(table.to_pandas())
```

```text
   cell   rsrp
0   101  -95.5
1   102 -101.0
2   103    NaN
```

## Build from source

To build from source, install [Rust](https://rustup.rs) 1.88 or later.

```bash
git clone https://github.com/protium-data/protium && cd protium/python
python3 -m venv .venv && source .venv/bin/activate
pip install maturin numpy pyarrow pandas
maturin develop --release
```

Use `--release` for performance. The table functions, `read_schema`, `iter_batches` and
`optimize_schema` need PyArrow 16 or later. The [NumPy functions](#without-pyarrow),
`read_metadata` and `verify` work without it.

On x86-64, this library runs on every CPU. If yours has AVX2, like most since 2015, reading takes
about 20 % less time when it is built for it, more or less depending on the data:

```bash
RUSTFLAGS="-C target-feature=+avx2,+bmi1,+bmi2,+lzcnt" maturin develop --release
```

Wheels for x86-64 contain both libraries, and `import pyprotium` chooses the right one. The
environment variable `PYPROTIUM_DISABLE_AVX2=1` turns the faster one off.

## Write tables

`write_table(path, table)` takes a pyarrow `Table` or `RecordBatch`, or a pandas `DataFrame`. The
path is a `str` or a `pathlib.Path`. A file that is there already is replaced when the new one is
complete, so it stays if anything goes wrong.

| Parameter | Default | Meaning |
|---|---|---|
| `optimize` | `True` | Measures several encodings for every column and takes the smallest. `False` is faster, but the files are larger |
| `sample_rows` | `100_000` | How many rows to measure. They are spread over the table. `0` means all |
| `zstd_level` | `None` | The level where zstd is used, 1 to 22. By default 3, or 7 where that saves more than 3 % |
| `schema` | `None` | Encodings that `optimize_schema` has chosen before |
| `stripe_rows` | `None` | Rows per stripe, by default 131,072. `0` puts all into one |
| `bloom_filters` | `None` | Names of columns used for equality tests, such as subscriber IDs. Python and SQL can then skip stripes without the value |
| `threads` | `None` | The most threads to use, by default one per CPU |

To write many files of one kind, choose the encodings once. This saves most of the time:

```python
days = {"monday.protium": df, "tuesday.protium": df}
schema = pyprotium.optimize_schema(days["monday.protium"])   # JSON text, can be kept in a file
for path, day in days.items():
    pyprotium.write_table(path, day, schema=schema)
```

The table for `optimize_schema` should be about as large as one of the files. The columns and their
types must be the same as in the files, but new values are fine. `sample_rows`, `zstd_level` and
`threads` work as for `write_table`, and `protium convert --schema` reads the result too.

## Inspect and verify files

`read_metadata(path)` returns a dict without decoding any column data.
`read_schema(path)` returns the PyArrow schema you would get from `read_table`. Dictionary
columns appear with the type of their values. Use `optimize_schema` above to choose encodings.

```python
info = pyprotium.read_metadata("cells.protium")
print(info["num_rows"], info["num_columns"], info["num_stripes"])
print(info["columns"]["rsrp"]["null_count"])
print(pyprotium.read_schema("cells.protium").names)
pyprotium.verify("cells.protium")
```

```text
3 3 1
1
['cell', 'operator', 'rsrp']
```

The dict also contains `format_version`, `written_by`, `stripe_row_counts`, `page_rows`,
`size_bytes`, `header_bytes`, `body_bytes` and `footer_bytes`. The body includes Bloom filters.
Each column has `encoded_bytes`, `null_count`, `min` and `max`. Shared bytes count for each
column that uses them. Null counts describe the outer column. Bounds are available for
numbers, booleans, strings and binary values when the file records exact values in every
stripe that has data. Missing or uncertain statistics are `None`.

`verify(path)` reads and checks every column, including checksums and filters. It returns
`None` on success and raises `ValueError` on the first failure. All these functions require
a file with its schema inside. For an external catalog, use the CLI to make a self-contained copy.

## Read tables

`read_table(path)` returns a pyarrow `Table`. It reads only the parts of the file that it needs:

| Parameter | Default | Meaning |
|---|---|---|
| `columns` | `None` | Names of columns, in the order that you want. By default all |
| `row_range` | `None` | `(start, end)`: the rows from `start` up to, but not including, `end` |
| `stripe_range` | `None` | The same for stripes |
| `threads` | `1` | The most threads to use |
| `filters` | `None` | Keep matching rows within the selected range. Pass this argument by name |

Use `iter_batches` to process a large file without holding the whole table in memory.
It yields PyArrow `RecordBatch` objects. Each batch has at most `batch_size` rows
(65,536 by default) and ends at or before a stripe boundary. Empty selections yield no
batches. You can use `columns`, `filters` and either `row_range` or `stripe_range` as above.
The iterator keeps the file open. Call `close()` if you stop early.

```python
for batch in pyprotium.iter_batches("cells.protium", batch_size=2, columns=["cell"]):
    print(batch.column(0).to_pylist())
```

```text
[101, 102]
[103]
```

On Linux, the columns of numbers of a large unfiltered table share blocks of memory. A block is in use as long
as one of its columns is, so a single column that you keep can hold up to 32 MiB of others. To keep
only that one, copy it, for example with `pyarrow.compute.take`, or read only the columns that you
need.

For SQL, see the [DuckDB
extension](https://github.com/protium-data/protium/blob/main/duckdb/README.md) and [`protium
sql`](https://github.com/protium-data/protium-cli/blob/main/docs/CLI.md#sql).

## Filter rows

Both `read_table` and `iter_batches` accept a list of conditions. All conditions in the
list must hold. You can filter on columns that you leave out of the result.

```python
weak = pyprotium.read_table(
    "cells.protium",
    columns=["cell"],
    filters=[("operator", "==", "B"), ("rsrp", "<", -100)],
)
print(weak["cell"].to_pylist())
```

```text
[102]
```

For OR, give a list of lists. A row that matches several lists appears once, in file order.
The following example keeps weak readings and rows that lack a reading.

```python
conditions = [[("rsrp", "<", -100)], [("rsrp", "is null")]]
for batch in pyprotium.iter_batches("cells.protium", columns=["cell"], filters=conditions):
    print(batch.column(0).to_pylist())
```

```text
[102, 103]
```

- Use `==`, `!=`, `<`, `<=`, `>` or `>=` with one value. Use `in` or `not in` with a
  list or tuple of values. Use the type of the column, such as a Python `datetime` for
  a timestamp, a `Decimal` for a decimal or 16 bytes for a UUID.
- Nulls fail all comparisons, including `!=` and `not in`. Use `is null` or `is not null`
  with no value or with `None`. Nested columns support these two tests only.
- Floating point comparisons treat the two zeroes as equal. NaN matches `!=` and
  `not in` only. Integer values must fit the column. A comparison with a float keeps
  the precision of the Python float.

Ranges refer to the original file. The reader uses statistics, sets of distinct values
and Bloom filters to rule out stripes. It checks the remaining rows before reading
pages of the other requested columns. To read all rows, omit `filters` or pass `None`.

## Types

| Written | Read |
|---|---|
| integers, floats (16, 32 and 64 bits), bool, string, binary, date32, date64, timestamp, time32, time64, duration, decimal128, decimal256, uuid, struct, list, map, dense union | the same |
| dictionary, and categories of pandas | their values |
| large_string, string_view | string |
| large_binary, binary_view, fixed_size_binary | binary |
| large_list | list |

- Other types are an error, such as fixed_size_list, sparse union and intervals.
- A column without any value often has the type `null`, which is an error too. Give it a type first,
  for example with `table.cast`, or `df.astype({"note": "string"})` in pandas.
- The index of a data frame is not written, and neither is metadata of the table or its fields.

## Without pyarrow

```python
import numpy as np

pyprotium.write_protium("signal.protium", {
    "time": np.arange(1000),
    "city": ["Oslo", "Rome"] * 500,
})
columns = pyprotium.read_protium("signal.protium")   # a dict with an array and a list
print(columns["time"][:3], columns["city"][:3])

packed = pyprotium.compress(np.arange(100_000))      # bytes
print(len(packed), "bytes for", len(pyprotium.decompress(packed)), "numbers")
```

```text
[0 1 2] ['Oslo', 'Rome', 'Oslo']
42 bytes for 100000 numbers
```

`write_protium` takes arrays of numbers or `bool`, and lists of `str` or of `bytes`, all without
nulls. It does not measure encodings, so `write_table` often makes files of half the size.
`read_protium` reads files with such columns only. For nulls, dates and nested data, use
`read_table`.

## Errors

Files that do not exist or are damaged, unknown columns, and tables that do not fit a schema are a
`ValueError`. If a file cannot be written, it is a `RuntimeError`.

How the wheels are built and published is described in
[PACKAGING.md](https://github.com/protium-data/protium/blob/main/python/PACKAGING.md).
