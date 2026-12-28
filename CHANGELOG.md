# Changelog

All notable changes to this project are documented here. The format is based
on [Keep a Changelog](https://keepachangelog.com/); the project follows
[Semantic Versioning](https://semver.org/) with the usual pre-1.0 caveat —
**0.x minor releases may include breaking changes of the API and of the file format.** Files
of stable releases, from 1.0 on, will stay readable for the long term.

## pyprotium 0.2.0 - 2026-12-28

- Inspect the file and its column statistics with `read_metadata` and check its contents with
  `verify`. Both work without PyArrow.
- Read the decoded Arrow schema with `read_schema`. Use `iter_batches` to process selected
  columns and rows one record batch at a time.
- Filter rows with `read_table` and `iter_batches`. Both can skip stripes and pages
  and filter on columns outside the result.

## [0.2.0] - 2026-12-28

See the [migration guide](RELEASES.md#moving-from-01-to-02) for the new packages,
the Arrow conversions and the command line.

The CLI and SQL provider now have their own repositories. Install
[protium-cli](https://github.com/protium-data/protium-cli) to get the `protium` program. For SQL, replace
`protium::sql` with [protium_datafusion](https://github.com/protium-data/protium-datafusion) and remove the `datafusion`
and `cli` features from the `protium` dependency.

### Changed
- Reading takes 5 to 15 % less CPU time with default encodings (nine tables). Bits are unpacked
  faster, and the pages of a column are decoded into one buffer. The files stay the same.
- On Linux, the first read of a table in Python takes 19 to 42 % less CPU time (four tables).
  Numbers are decoded straight into the arrays, whose memory comes in large blocks with pages
  of 2 MB. The process needs no more memory than before, and gives nearly all of it back.
- Reading a single row takes up to 30 % less time. Numbers are decoded only up to the last row
  that is needed, not to the end of the page.
- What a file says about its columns and stripes is decoded in about half the time, and only once
  if several threads read the file.
- Exports to JSON take 45 to 60 % less CPU time, and JSON input 15 to 45 % (three tables). JSON
  input also needs only half as much memory, and an array of objects a quarter.
- `infer-schema`, `optimize-schema` and `convert` find the types of CSV and NDJSON files while
  they read them, instead of loading the whole file first. For a CSV file of 455 MB,
  `infer-schema` needs 12 instead of 879 MB of memory and a quarter less time. A JSON array is
  still loaded as a whole. In Rust, use `CsvInferrer::add_reader` and `JsonInferrer::add_reader`.
- The CLI is smaller: 71 instead of 114 MB with SQL, and 8 MB without.
- The library uses Arrow 60 and the SQL provider uses DataFusion 56. A program that uses these
  crates too needs the same main versions. SQL has `FILTER (WHERE …)` and `QUALIFY` now, UUIDs
  can be written as `X'…'`, and conditions such as `cell > 9.5` can skip stripes too. `0.0` and
  `-0.0` are equal, as in other databases. The guide lists some queries that
  [have wrong results](https://github.com/protium-data/protium-cli/blob/main/docs/CLI.md#queries-with-wrong-results) in this version. SQL needs Rust 1.95
  to compile, everything else still 1.88.
- Both `protium::arrow::schema_to_arrow` and `protium::arrow::schema::logical_type_to_arrow`
  return a `Result` because a union can have more variants than Arrow allows.
- Files with few rows are smaller: by half with 100 or 200 rows, and by 5 % with 1,000 rows (medians
  of 11 5G tables). The different values of a column are stored for filters only if there are 16
  rows for each. Files with many rows stay the same.
- SQL: a query with `LIMIT` and without a filter reads only the first stripes with enough rows. For
  five rows of a table with 105 columns it needs a quarter of the CPU time, on a server with 96
  threads.
- SQL: `ORDER BY` with `LIMIT` reads the stripes with the best values first, and then only what can
  still be in the result. `min` and `max` with a condition do the same. Programs need
  `protium_datafusion::session_context` for it.
- SQL: on computers with more than 16 CPUs, queries that read few rows do not use all of them. On
  a server with 96 threads, they take a sixth to a quarter less time and a third to two thirds less
  CPU time (21 queries over tables with 10,000 to 16 million rows). Programs need
  `protium_datafusion::session_context` for it.
- The repository is at <https://github.com/protium-data/protium>. The old address leads there.
- The supported systems are Linux and macOS, on x86-64 and ARM. Windows is not supported.
- The README is short. The [CLI guide](https://github.com/protium-data/protium-cli/blob/main/docs/CLI.md)
  describes the program and the [library guide](docs/LIBRARY.md) covers Rust.
  The help of the program is easier to read.

### Added
- `ColumnData::cast_exact` checks numeric conversions and `TimeUnit::convert_exact` checks time
  units. CSV and JSON readers can use `schema::text::parse_column` for flat columns.
- Readers can select disjoint row ranges in a stripe and check a list of values against
  the equality filters of a column across all stripes.
- Releases have the program for Linux and macOS, on x86-64 and ARM, so nobody needs Rust to use it.
  [`docs/CLI.md`](https://github.com/protium-data/protium-cli/blob/main/docs/CLI.md#install) says how to install it.
- Python wheels for x86-64 contain a second library for CPUs with AVX2, which can read about 20 %
  faster, depending on the data. `import pyprotium` chooses the right one.
- The guides say how to compile the CLI and your own programs for CPUs with AVX2.
- `BlockCoder::decode_joined`, `decode_into` and `decode_start`, which a coder can implement to
  save copies, or to stop early.
- `Pipeline::specs` returns the names and parameters of the coders. Coders of your own that have
  parameters should implement `Coder::spec` for it.
- `protium::schema::write_avro` writes Avro to any writer, not only to a path.
- `ProtiumReader::compute_stripe_column_stats` for files that were written without statistics,
  and `MinMaxValue::total_cmp`.
- `ProtiumReader::verify_column`, which reads everything that a file has about a column.
- `LogicalColumn::validate`, which tells whether a file can have the column.
- `LogicalColumn::empty` and `ColumnData::empty`: columns of any type without rows.
- `Catalog::open_existing`, which does not create the directory.
- `protium_datafusion::session_context`, the session of `protium sql`, which avoids errors of DataFusion
  56. It also runs queries that DataFusion alone refuses: with `IN (SELECT count(*) …)`, with
  several tables in a subquery that uses columns from outside, and all those for which one of its
  optimizations fails. `protium_datafusion::create_logical_plan` plans the text of a query for it.
- [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md), a guide to reproduce all measurements.
- [`data/`](data/README.md): two tables of real 4G measurements (CC BY 4.0) for tests and
  benchmarks. They are in the repository, not in the package.

### Fixed
- `convert --schema` accepts the smallest signed 64-bit integer as a double. It rejects
  integers that would change value even when the float prints with the same digits.
- Arrow imports check time zones and the order and names of struct fields and union variants.
- JSON input keeps the text of numbers too small for a float instead of storing zero.
- The CLI keeps the exact values of typed floats and rejects changes of time zone
  when converting Avro and Parquet with a schema.
- Python rejects masked NumPy arrays instead of storing the values hidden by the mask.
- Python checks nested types and time zones before writing a table with a saved schema.
- The Arrow reader rejects a decimal scale that would change the value.
- Reshaping a column rejects mismatched struct fields and union variants instead of dropping them.
- Equality filters no longer rule out NaN or infinity in a column that contains them.
- SQL: columns that are not unique are not taken for unique any more. After a join, a second
  `GROUP BY` lost groups, and `count(*) OVER (ORDER BY …)` was too small. `ORDER BY n, k` did not
  sort by `k` in some queries whose rows were in the order of `n` before.
- SQL: after `a FULL JOIN b USING (k)` and `RIGHT JOIN`, `k` was null in the rows that only `b` has.
  It has the value of `b` there, also in `WHERE`, where it was an error. If a subquery without a name
  selects both `a.k` and `b.k` after a `LEFT`, `RIGHT` or `FULL JOIN`, `k` is ambiguous outside of it.
  `-k` is ambiguous after `NATURAL JOIN`, but not after `USING (k)`.
- SQL: `ORDER BY 2` and `ORDER BY` with a selected expression work with `GROUP BY`. Some of these
  queries were errors, and others were not sorted.
- SQL: clauses that had no effect, such as `PREWHERE` and `CONNECT BY`, are errors.
- SQL: `INTERSECT ALL` and `EXCEPT ALL` did not count equal rows, and `TABLESAMPLE` read all rows.
- SQL: `ORDER BY m` did not sort if `m` is a `max`, `min` or `count` of the last rows, such as
  `max(x) OVER (ORDER BY ts ROWS 3 PRECEDING)`, and put nulls first if it is one of all rows so far.
  `ORDER BY a.x, b.y` did not sort by `b.y` in some joins of two sorted subqueries. With `LIMIT`, the
  result had the wrong rows, and `count(*) OVER ()` could count only these rows.
- SQL: `price = 1234567.89` finds this price in a column of decimals, and `coalesce(price, 0.07)`
  has no wrong digits. Next to decimals and texts, a number with more digits than a 64-bit float
  has is an error. It has to be in quotes.
- SQL: `stop - start <= INTERVAL '3 days'` does not find longer times any more.
- SQL: `RANGE BETWEEN 7 PRECEDING AND CURRENT ROW` over dates means 7 days. It was 7 months. Over
  times such a number is an error, because it has no unit.
- SQL: `(x, y) IN (SELECT a.k, b.k …)` compares both columns. It found no rows.
- Python: `write_table` with a `schema` whose units of time or decimal scales differ from those
  of the table wrote wrong values: 5 seconds became 5 milliseconds. They are converted now,
  and it is an error if that would change a value.
- Python: with pyarrow 14 and 15, `write_table` failed with an `AttributeError`. The package
  needs pyarrow 16 or later, and says so if it finds an older one.
- Exports to Avro wrote unsigned 64-bit numbers above 9223372036854775807 as negative ones.
  Avro has no type for them, so they are an error now, with the column and the row.
- Exports to CSV wrote such numbers inside of lists, maps and unions as negative ones too.
- `convert --csv-strict` did not notice lists, maps and unions that can be null or that are
  inside of a dictionary.
- Exports to CSV could write two columns with the same name: a column `pos.lat` next to the
  field `lat` of a struct `pos`. This is an error now, and so is reading such files with
  `convert --schema`, which took only the last of the columns.
- Avro files with a `duration` can be converted. It becomes its 12 bytes, because Protium has no
  type for months, days and milliseconds in one value.
- Avro decimals with more than 128 bits are an error if their type has 38 digits or fewer. The
  first digits were lost without a message.
- `--delimiter` accepted a quote, with which texts were read and written wrongly.
- ASN.1: records with a `CHOICE` that has alternatives after `...` could not be exported to
  Parquet, because these alternatives were nullable in the schema. They never are now, so
  such schemas are different from before.
- Avro fields with null and several other types can be exported, and imported whatever the
  types and wherever null is among them. With `["null","int","long"]`, for example, long values
  were imported as wrong `int` values.
- Avro files can use a type with a namespace in several places. This failed with "unknown Avro
  named type".
- Data with several structs of the same name in different places, such as `a.pos` and `b.pos`,
  can be exported to Avro.
- An export to Avro stops before it writes anything if Avro cannot have a column, such as
  `LTE band` because of its name. The message names the column and the reason, and says which
  format to use instead.
- Times keep their type in Avro. `timestamp-*` fields are imported as times in UTC, as from
  Parquet, and `local-timestamp-*` fields as times without a time zone, nanoseconds included.
  Exports tell the two apart as well, write seconds as milliseconds, and dates in milliseconds
  as dates; before, these were plain numbers. Files with `timestamp-*` fields get a new schema
  hash, because the time zone is a part of the schema.
- Converting an Avro file with maps twice gives the same bytes. The entries of a map were in
  another order in every run.
- Files with more than 40 structs inside of each other could be written but not opened: "json
  error: recursion limit exceeded". The limit is 64 levels of types, as documented.
- JSON: columns and fields have the order of the file, and exported objects that of the
  columns. The program sorted them by the alphabet, in both directions and also in the nested
  cells of CSV files.
- JSON objects that have a name twice are an error, with the line and the character. The last
  value was kept, and the others were lost without a message.
- The message for JSON objects that are written over several lines says what to do with them. It
  was "EOF while parsing an object".
- JSON values that are nested more than 16 levels deep can be converted, up to the 64 levels
  that types can have. Beyond it, the message names the column and the limit. Parquet files
  with 64 levels can be read too, not only written.
- JSON files that begin with a byte order mark can be converted, like CSV files.
- JSON objects that are always `{}`, and Avro records without fields, become maps of texts,
  which stay `{}` in all formats. They were an error, or the rows were lost.
- JSON fields with negative integers and others above 9223372036854775807 become texts, as in
  CSV files. They could not be converted.
- Maps with a key twice, as Parquet files can have: exports to JSON and CSV wrote only the last
  of the values. They write all of them, and an export to Avro, which cannot, is an error.
- `protium slice` emptied its output before it read the input. If both were the same file, the
  data was lost, and a wrong column name left an empty file. The output is replaced only when
  the new one is complete, as `convert` does it, so its folder must allow new files. The
  message at the end goes to stderr, so `-o /dev/stdout` gives a file that can be read.
- `protium convert` replaced a write-protected output, which is an error now. If the output
  was a symbolic link to a file that does not exist yet, the link was replaced. Now `convert`
  and `slice` create that file.
- `-o /dev/stdout` adds to what the shell has opened, as other programs do. If that was a file,
  `protium convert` replaced it: `>> all.csv` lost what the file had, and of a loop over several
  files, only the first one was kept.
- `protium slice` and `ProtiumReader::project_to` did not say which column of a damaged file
  they could not copy. The error names the column and the stripe now, like errors of reading.
  Errors about the Bloom filter of a column do so too.
- `protium slice` and `ProtiumReader::project_to` never came to an end with a file that somebody
  had made so on purpose: it claimed absurdly many pages for a struct without fields.
- A nullable column with too few or too many values is an error in every case. If all its rows
  were equal, `write_column` wrote it: three rows with the one value 7 came back as 7, 7, 7.
  Values that are too many were also dropped from columns in a column group.
- A struct whose fields have different numbers of rows is an error that names the field. If a
  field had more rows than the first one, the rest of its values were lost. In a JSON file with
  only objects like `{"a": {"b": {}, "c": 1}}`, all rows were lost for this reason, and also
  when `convert` wrote such rows to an Avro file.
- A schema cannot have decimals with impossible digits: the precision must be 1 to 38, or 1 to
  76 for `Decimal256`, and the scale at most the precision. Such a column could be written, but
  not be read as a table of Arrow. Files that have one can still be opened. Decimals like this
  in Avro files are imported as bytes, as the specification of Avro demands.
- A union with more than 128 variants, which Arrow does not allow, ended the program with a
  panic when the file was read in Python, with SQL or as record batches. It is an error that
  names the column.
- Unions of Arrow can have variants with other numbers than 0, 1, 2 and so on. With the numbers
  1 and 0, each variant got the name of the other one. With numbers such as 5 and 7,
  `write_table` ended with a panic, and also with rows for which there is no variant or no
  value. Such rows are an error.
- `compress_with` failed for pipelines with `bitpack_fixed`, because it lost the parameters of
  coders. The header of its output has them now, also a level of `zstd` or `pcodec` that is
  not the default one.
- CSV rows with more fields than the first line lost the additional ones without a message,
  for example the last part of a text with a comma that has no quotes. That is an error now,
  which names the row. Only empty fields are ignored, because some programs end every row
  with a delimiter.
- A blank line in a CSV file made all columns nullable, although it is not read as a row.
- `convert --schema` changed dates and times that do not exist: 2024-02-31 became 2024-03-02,
  the leap second 23:59:60 became midnight, and 25:00:00 was a time of day. In CSV and JSON
  files, dates such as 20240501 were read as so many days after 1970. All of these do not fit
  their column now, which gives a warning, or an error with `--strict-schema`. Whole numbers in
  Parquet and Avro files can still be dates, in the years 0 to 9999.
- `convert --schema` stored numbers with more digits than their decimal type has, such as
  1234567.25 with 5 digits. These do not fit now: the column gets a decimal type with more
  digits and a warning, or it is an error with `--strict-schema`. The same is true for texts
  such as `007` and `+5`, which decimals changed to 7 and 5. Columns of integers never did.
- Avro and Parquet files can have decimals with more digits than they declare. `convert` gives
  such a column a decimal type with more digits, also without `--schema`, and a warning.
- `convert --schema` rounded whole numbers in the decimal columns of Parquet and Avro files if
  the schema has a float for them: 9007199254740993 became 9007199254740992. These do not fit
  now, like those in columns of integers.
- Columns of bytes in CSV files did not come back from an export: `convert --schema` stored
  the hexadecimal digits instead of the bytes they stand for. It reads them now, as in JSON
  files, where other characters could stop the program with a crash.
- `convert --schema` treated BER records differently from other inputs: components that the
  schema does not have were dropped without a warning, or without an error with
  `--strict-schema`, and times were wrong if the schema had them in milliseconds. Now the
  values are converted to the types of the schema, and an error says which one does not fit.
- Numbers in CSV files that are too large or too small for a 64-bit float, such as `1e400` and
  `1e-400`, became infinite or 0. Their columns are text now, and a schema with floats gives a
  warning, or an error with `--strict-schema`.
- Large whole numbers in the CSV export of a column of floats, such as 100000000000000000000,
  did not fit the schema of that column. They do now, if a float has all of their digits.
- JSON integers that are too large for 64 bits, such as the 20 digits of a SIM card number,
  were rounded: 89860012345678901234 became 89860012345678900000. They are read as text now,
  with all of their digits, so they also fit a decimal column.
- JSON numbers with more digits than a 64-bit float has were rounded in decimal columns, too:
  12345678901234567.25 became 12345678901234568.00. They keep all of their digits there now.
- `convert --schema` only said "another type" about decimals, structs and lists in Parquet and
  Avro files that do not fit. The message has the value now.
- `convert --schema` took the last of several CSV columns with the same name, and dropped the
  others without a warning. This is an error now, as it is without a schema.
- Input from a pipe, such as `/dev/stdin` or `<(command)`, could give a file without rows, or
  without the first ones, and no error. CSV and JSON can be read from a pipe with `--schema`,
  and BER without `--optimize`. Whatever has to read its input twice stops with an error that
  says so, instead of waiting forever for a named pipe.
- `protium stats x.protium | head` ended with the message of a crash, like all commands if
  their output was not read to the end. They end quietly now. If nobody read the notes on
  standard error either (`2>&1 | head`), a conversion could end without its file.
- `protium stats` crashed when it shortened a long text in the middle of a character, such as
  `é` or `数`.
- `protium stats` rounded integers above 2^53, among them most timestamps in nanoseconds. For
  `Bool` columns it showed only the values of the first stripe.
- `rows_non_null` in `protium stats --json` was the number of all rows with `--no-values`, and
  wrong for nested columns with nulls inside of their values.
- `protium stats` showed the smallest and largest value of the first field of a struct as those
  of the whole column, and the same for lists, maps and unions. It shows none for them now.
- Line breaks and `|` in texts and column names broke the table of `protium stats`, and escape
  sequences in them reached the terminal. They are shown as `\n`, `\|` and `\u{1b}`.
- `protium verify` did not read the smallest and largest values and the null counts of the
  columns, and said OK if they were damaged. Queries use them to skip rows.
- `protium sql` uses the name of a file as the table name as it is. `Events.protium` was only
  found as `events`, and `cdr.sGWRecord.protium`, as `convert --split` writes it, not at all.
  The names in `name=path` are used as they are too, and can have quotes as in a query. Two
  files with the same table name are an error that names both.
- `protium sql` opens files whose path has a `=`, such as `date=2026-01-01/part.protium`.
- `protium sql` printed the text of an error up to three times in one line, and so did other
  commands for some errors.
- `protium sql` did not say which of several files is damaged, and `protium stats` did not name
  the file if the metadata was damaged in some places. The errors name it now.
- `protium compare --codecs` took any name, and showed a size for it if all columns were
  numbers. Now only `zstd`, `lz4` and `snappy` are possible, and `Optimizer::with_terminal`
  leads to an error for unknown names.
- `protium optimize-schema --zstd-level` took any number, such as 1000. It must be 1 to 22.
- `protium catalog verify` said OK for schemas that no reader can use: files that cannot be
  read, files without a schema such as `{}`, and names in capital letters. It names all bad
  files now, not only the first one.
- Conversions that ran at the same time with the same new `--catalog` could fail with "No such
  file or directory".
- If a schema in the catalog was damaged, `protium convert --catalog` wrote files that nobody
  could read. It replaces the damaged schema now.
- Commands that only read created the directory of `--catalog` if it did not exist, and
  `protium catalog verify` with a typing error in the name said OK. They fail now, and so does
  `read_protium` in DuckDB.
- For files that were written with `--catalog`, commands without this option spoke of a "schema
  resolver". They say that the schema is in a catalog, and `protium sql` says how to query
  such a file.
- If `protium convert --catalog` failed, its schema stayed in the catalog without a file. If the
  data did not fit `--schema`, the catalog got two schemas for one file. The schema is added
  when the file is complete now.
- Python: when `write_table` or `write_protium` failed, for example because the disk was full,
  the file that was there before was lost. Now it is replaced only when the new one is
  complete, so other programs never read half a file either. The directory must allow new
  files for that, and programs that have the old file open keep it. An empty file is written
  to directly, such as the one of `tempfile.NamedTemporaryFile`.
- Python: `read_protium` returned the columns in a random order. It is the order of the file.
- Python: a path had to be a `str`. `pathlib.Path` and other `os.PathLike` objects work too.
- Python and DuckDB: for a file that has its schema in a catalog, the error asked for a "schema
  resolver". It says what to do: Python cannot read such a file, and DuckDB needs `catalog :=`.
- Python, and `schema_from_arrow` in Rust: the error for a type that cannot be stored did not name
  the column. The usual case is a column without any value, such as a pandas column with only
  `None`.
- Python: the text of the license was missing in the wheels.
- DuckDB: with DuckDB 1.4 and older, columns of times in nanoseconds were left out, and all
  columns after them showed the values of the column before. Now it is an error, which asks for
  DuckDB 2.0 or later.
- DuckDB: a column with a zero byte in its name ended the whole process. Now it is an error.
- `ProtiumReader::new` could not open what `ProtiumWriter::finish` gives back, such as a `File` or
  a `Cursor`, because its position was at the end. The reader goes to the start now.
- `Optimizer` failed for a dictionary of lists or structs if the values inside of them repeat.
- The program could not write files whose name is about as long as the system allows.
- `protium stats` and exports to JSON showed 32-bit floats with the digits of 64-bit ones:
  0.10000000149011612 for 0.1.
- Exports to CSV and JSON wrote a `Z` at the end of every `Datetime`, which means UTC. Only
  those with a time zone have it now. The others are the time on a local clock.
- NaN and infinity become `null` in JSON, which does not have them. `protium convert` says in
  which columns this happens.
- The errors for an empty file, a file that is cut off and a pipe say so. For damaged data they
  no longer call the name of a column or of a part of the file a coder.
- After `ProtiumWriter::write_column` had refused a column, all other columns needed as many
  rows as that one. A refused column changes nothing now, so it can be written again.
- `ProtiumWriter::finish` failed if no column was ever written, for example because there was no
  data. It writes a file without rows now.
- `ProtiumWriter::write_column` refuses decimals with more digits than the precision of their
  column. SQL and other programs show such values without some of their digits, or not at all.
- `protium::arrow::to_arrow_array` and the functions that write CSV, JSON, Avro and Parquet refuse
  all columns that do not have the type that is given, or whose parts do not fit together. Some
  were written with other values, for example a nullable column with more values than rows.
- The smallest and largest value of a dictionary column, and its set of distinct values, also had
  entries of the dictionary that no row uses, for example after slicing an Arrow array. So
  `PhysicalColumnStats::exact_min` could be wrong, and queries skipped less than they can.
- SQL: filters with an escaped wildcard, such as `name LIKE '100\%'` or `starts_with(name, '100%')`,
  left out rows, because stripes were skipped that have matching ones.
- Python and SQL: nulls of a dictionary of UUIDs inside of a list, struct or map, or of two
  `Nullable` types, had the value of its first entry. Such columns come from Arrow. Nulls of a
  dictionary of unions are an error now, because Arrow has none for unions.
- Arrow arrays with a dictionary of dictionaries could not be written if they have nulls.
- Python: dictionaries inside of a union were not decoded, so the type of such a column depended on
  what the optimizer had chosen. They are decoded now, as everywhere else.
- Errors about a value in an Avro file name its row, counted from 1 and over the whole file, as for
  CSV and JSON. They counted from 0, and in every stripe or list again.
- SQL: rows of an outer join that have no partner had the UUID of another row instead of null.
- SQL: `x NOT IN (…)` returned rows although one of the values is null. `DISTINCT` and `INTERSECT`
  with several columns, and `sum(DISTINCT …)` per group, did not take NaN for the same value as NaN.

## [0.1.0] - 2026-12-25

The first release.

### Compression
- Typed pipelines of coders: `delta`, `delta_of_delta`, `leb128`, `rle`, `deltamin`,
  `bitpack_fixed`, `bitpack_auto`, `gorilla`, `elias_fano`, `zstd`, `lz4`, `snappy`,
  `pcodec`, `decimal_float` for floats that come from decimal text, `datetime_text` for
  dates and times that are text, and `uuid`.
- `protium::compress` and `protium::decompress` for single arrays, without a schema.
- An optimizer that chooses the encoding of every column by measuring candidates on a
  sample, for one file or for several files of the same kind.
- Columns that repeat together, such as the operator, frequency and ID of a cell, can be
  stored as a table of their distinct rows and a number per row.

### Types
- Integers, `f16`, `f32`, `f64`, `Bool`, `Utf8`, `Binary`, `Decimal128`, `Decimal256`,
  `Date`, `Datetime`, `Time`, `Duration` and `Uuid`.
- `Struct`, `List`, `Map`, `Nullable`, `Union` and `Dictionary`, nested in any way.

### Files
- `.protium` files with the schema inside, or with a reference to a shared catalog of
  schemas.
- Stripes of 131,072 rows unless asked for others, so that large inputs need little memory,
  with minimum, maximum, null count and small sets of distinct values, so that
  queries can skip them. Bloom filters for the columns that ask for them.
- Checksums over the schema, the footer and every page.
- Files say which version wrote them.
- Files are written from start to end, so they can go into a pipe or an upload.
- A description of every byte in `docs/FORMAT.md`, and of how later versions may add to it.
- Files of later versions can be read as far as this one understands them: a column with an
  unknown type or coder does not hide the others.
- Reading and copying single columns without touching the others, and reading any range of
  rows without decoding whole stripes.

### Import, export and queries
- CSV, JSON, Avro and Parquet in both directions, nested data included.
- Records in BER and DER, such as the charging records in 3GPP TS 32.298, with the ASN.1
  modules that describe them. Files can have the headers of TS 32.297.
- A schema can be used for many files. Values that do not fit it widen the type of the
  column with a warning, or are an error with `--strict-schema`. For CSV files it also
  keeps the texts that mean null.
- An Arrow bridge that hands over numbers and texts without copying them, and SQL through a
  DataFusion `TableProvider`. Record batches can be read on several threads. SQL queries
  read the columns of their filters first, and the others only where rows match.
- The `protium` command: `convert`, `infer-schema`, `optimize-schema`, `compare`, `slice`,
  `verify`, `stats`, `catalog` and `sql`.
- In the repository, but not in this crate: Python bindings and a DuckDB extension.
