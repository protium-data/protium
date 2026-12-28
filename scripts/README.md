# Scripts

Downloads and measurements, and at the end two scripts for releases. The
[benchmark guide](../docs/BENCHMARKS.md) says in which order to measure, and which script makes
which table of the [performance report](../docs/PERFORMANCE.md). This page describes the single
scripts. They are not in the package on crates.io.

| Script | What it does |
|---|---|
| [`fetch-fixtures.sh`](#fetch-fixturessh) | Downloads the data |
| [Command baseline](#command-baseline) | Check file bytes, schema hashes and query results across builds |
| [ClickBench](#clickbench) | Memory, sizes and SQL queries on web analytics |
| [`vortex_comparison.py`](#vortex_comparisonpy) | Compares with Vortex, Parquet and Avro on 5G measurements |
| [`drive_tests.py`](#drive_testspy) | Compares with Parquet and Vortex on eight other 4G/5G tables |
| [`donext_benchmark.sh`](#donext_benchmarksh) | Compares with `csv.zst` and Avro on one CSV file |
| [`donext_benchmark_all.sh`](#donext_benchmark_allsh) | The same for all files of DoNext |
| [`donext_format_comparison.py`](#donext_format_comparisonpy) | Compares with Parquet and ORC on all files of DoNext |
| [`column_sizes.py`](#column_sizespy) | Compares every column of a table with Parquet |
| [`without-pcodec.patch`](#without-pcodecpatch) | Replaces pcodec, to measure what it contributes |
| [`csv_to_avro.py`](#csv_to_avropy) | Writes a CSV file as Avro, for `donext_benchmark.sh` |

The script [build-cli.sh](build-cli.sh) needs Git and Python 3.11 or later. It fetches a
fixed revision of the CLI and the provider that the CLI uses. In temporary copies it
points both at this checkout of the library, including the test dependencies. This lets
benchmarks measure local changes even when the library version changes.

Run `bash scripts/build-cli.sh --check-downstream` to test the provider, both CLI builds
and the SQL example from the provider README. The example runs from a new project with
its own lock file. The downstream workflow runs these checks on library changes and
weekly. The CLI's own CI checks the original Git dependencies without replacements.

Most scripts need the program and some Python packages. `requirements.txt` names the versions
that were measured:

```bash
bash scripts/build-cli.sh
pip install -r scripts/requirements.txt
```

## `fetch-fixtures.sh`

```bash
scripts/fetch-fixtures.sh                              # ClickBench, 175 MB → hits_1.parquet
scripts/fetch-fixtures.sh --donext <dir>               # all of DoNext, 388 MB → <dir>, 4.8 GB
scripts/fetch-fixtures.sh --donext <dir> H-Bahn/cell_data.csv      # single tables
scripts/fetch-fixtures.sh --drive-tests <dir>          # eight other 4G/5G tables, 47 MB → <dir>
```

With `hits_1.parquet`, `PROTIUM_PARQUET_PATH=hits_1.parquet cargo test --release --all-features`
runs some of the tests on real data. If the program is already built, the script converts the file
to `hits_1.protium` for the Arrow examples.

## Command baseline

The [CLI repository](https://github.com/protium-data/protium-cli#readme) owns both
measurement scripts. These commands fetch the same revision as the build and run
the scripts on the program and data in this checkout.

Run from the root of the repository on Linux or macOS with Python 3.12 or later. Use the
same machine, compiler, [build flags](../docs/BENCHMARKS.md#3-set-up) and number of threads
for both runs. Record the commit and settings with each report.

```bash
bash scripts/build-cli.sh
bash scripts/build-cli.sh --baseline > target/before.json
# After the change, build again with the same options.
bash scripts/build-cli.sh
bash scripts/build-cli.sh --baseline --compare target/before.json > target/after.json
```

The script imports the [DTU and UCC tables](../data/README.md) from Parquet, CSV and JSON.
It exports all three formats and checks the Speed column through Avro.
It also converts one integer column to double precision and counts rows with a filter in SQL.
It checks each output file with `verify`. A change in the input or output bytes, catalog schema
hash or query result stops the comparison. A matching result only shows that the two builds
agree. The tests in [measurements.rs](https://github.com/protium-data/protium-cli/blob/main/tests/measurements.rs) check values against the input.

Each command runs once to warm up, then five times. The report gives medians for elapsed time,
CPU time and peak resident memory, including startup. Change the sample count with `--runs`
or choose another executable with `--program`. A rise over 5% in CPU time or peak memory, or
over 1% in encoded size, prints a warning. Repeat the run before drawing conclusions.

When the library version changes, use `--allow-version-change` with `--compare`.
The writer version in the footer changes the file bytes. The script still checks
the values, types, schema hashes and query results.

To time schema validation and splitting and rebuilding columns without reading a file each
time, run `cargo bench --features schema-parquet --bench schema`. This uses the first 1,024
rows of the same tables. Criterion keeps the measurements in `target/`.

## ClickBench

Measures how much memory `convert` needs, how large the files are, and how long SQL queries take.
Needs no Python packages:

```bash
bash scripts/build-cli.sh --clickbench hits_1.parquet
```

## `vortex_comparison.py`

Compares Protium with Vortex, Parquet and Avro. All formats get the same table. Where sizes are
measured, every Protium, Parquet and Vortex file is read back and compared with its input. The first
argument says what to measure:

| Part | What it measures |
|---|---|
| `flat` | Sizes of the files of DoNext as plain tables, against Vortex and Parquet |
| `nested` | Sizes of measurement reports: rows of the serving cell, each with a list of neighbour cells |
| `small` | Sizes of many small files, with the schema inside and outside of the files |
| `write` | Times for writing, against Vortex, with 1 and 8 threads |
| `read` | Times for reading, against Vortex and Parquet: whole tables with 1 and 8 threads, and single rows |
| `parquet` | Sizes against Parquet with the same compressor: zstd and lz4 with default encodings, and zstd with chosen encodings on both sides |
| `parquet-speed` | Times for reading and writing, against Parquet with zstd and lz4, with default encodings and one thread |

```bash
(cd python && maturin develop --release)       # pyprotium from this repository
python3 scripts/vortex_comparison.py nested <DoNext directory>
```

## `drive_tests.py`

Compares Protium with Parquet and Vortex on eight tables from four sources. Without an
argument it takes the two in [`data/`](../data/README.md) and needs no download. It needs
`pyprotium` too.

```bash
python3 scripts/drive_tests.py                          # two tables, from data/
python3 scripts/drive_tests.py <dir>                    # all eight
python3 scripts/drive_tests.py <dir> "Salzburg 4G"      # only this one
```

## `donext_benchmark.sh`

Compares the sizes of one CSV file as `csv.zst`, Protium and Avro. With `--fetch` it downloads the
file `H-Bahn/cell_data.csv` of DoNext (100 MB) into `target/donext/full/` and measures its first
100,000 rows:

```bash
scripts/donext_benchmark.sh --fetch
scripts/donext_benchmark.sh --fetch 20000             # fewer rows
scripts/donext_benchmark.sh my.csv 100000 ','         # your own file: rows, separator
```

Without the number of rows it takes the whole file. The separator is `;` by default. The rows for
Avro need the Python package `fastavro` and are left out without it. The result for 100,000 rows of
`H-Bahn/cell_data.csv`:

```text
format                          bytes     vs raw   vs csv.zst
raw csv                      19697621      1.00x            -
csv.zst (-3)                  4175073      4.72x        1.00x
avro (deflate)                6105184      3.23x        0.68x
avro (null)+zstd              5065593      3.89x        0.82x
protium default                1661044     11.86x        2.51x
protium optimized              1600679     12.31x        2.61x

protium-optimized vs csv.zst:       +62%
protium-optimized vs avro+zstd:     +68%
round-trip verify (opt.protium):        OK
```

"Avro + zstd" is how 5G measurement reports are often stored: Avro without compression, and then
zstd over the whole file.

## `donext_benchmark_all.sh`

Runs `donext_benchmark.sh` for all 11 tables of DoNext and prints one table, which is also written
to `target/donext-benchmark-all.md`:

```bash
scripts/donext_benchmark_all.sh <DoNext directory> 100000
scripts/donext_benchmark_all.sh --fetch-all 100000       # downloads DoNext before, 388 MB
```

The number of rows per file is 100,000 if it is left out.

## `donext_format_comparison.py`

Writes the first rows of every table of DoNext as Protium, Parquet, ORC and `csv.zst`, with one
stripe or row group in every file, and prints the sizes:

```bash
python3 scripts/donext_format_comparison.py <DoNext directory> 100000
```

Protium and Parquet use zstd level 3. pyarrow cannot set the level for ORC, so ORC has the default
of its library.

## `column_sizes.py`

Prints the bytes of every column of a CSV file, as Parquet and as Protium, for the first 100,000
rows. The table under [Column by column](../docs/PERFORMANCE.md#column-by-column) comes from it:

```bash
python3 scripts/column_sizes.py <DoNext directory>/H-Bahn/cell_data.csv
```

## `without-pcodec.patch`

Replaces pcodec by deltas, split bytes and zstd, for measuring only. The
[benchmark guide](../docs/BENCHMARKS.md#8-without-pcodec) says how to use it.

## `csv_to_avro.py`

Writes a CSV file as Avro, once with deflate and once without compression, with the types of a
Protium schema:

```bash
protium infer-schema data.csv --out data.schema.json
python3 scripts/csv_to_avro.py data.csv data.schema.json <output prefix> ','
```

## Release scripts

The [CLI repository](https://github.com/protium-data/protium-cli) builds and checks the release archives.
