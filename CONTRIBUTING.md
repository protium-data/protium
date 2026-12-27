# Contributing

Problems, questions and ideas are welcome as
[issues](https://github.com/protium-data/protium/issues). For a wrong result or a file that cannot
be read, add the command or the code, the message, and if you can a small file that shows it.
Please open an issue before a larger change, so that we can agree on it before you spend your time.
[SECURITY.md](SECURITY.md) says how to report a vulnerability.

## Set up

You need Rust 1.95 or later, on Linux or macOS. Without SQL, 1.88 is enough.

```bash
git clone https://github.com/protium-data/protium && cd protium
cargo build --features cli,datafusion       # the program is target/debug/protium
```

| Folder | What is in it |
|---|---|
| `src/core/` | The file format, schemas, pipelines and statistics |
| `src/coders/` | The coders, one file for each |
| `src/schema/` | CSV, JSON, Parquet, Avro and ASN.1 |
| `src/optimizer/` | Chooses encodings by measuring |
| `src/arrow/`, `src/sql/` | Arrow, and SQL with DataFusion |
| `src/codec/`, `src/catalog/` | `compress` and `decompress`; schemas outside of the files |
| `src/main.rs`, `src/cli/` | The program `protium`. The library does not contain it |
| `tests/`, `benches/`, `examples/` | Tests, benchmarks, examples |
| `python/`, `duckdb/` | The Python package and the DuckDB extension, each a crate of its own |
| `data/` | Two small tables of real measurements for tests |
| `scripts/` | Downloads, comparisons with other formats, and releases |
| `docs/` | The documents |
| `fuzz/` | [Programs that try random inputs](#fuzzing) |
| `website/` | The [web page](https://protium-data.github.io/protium/): the first page, and `docs/` as a book. `python3 website/build.py` builds it |

## Check a change

These must pass. GitHub runs them on Linux and macOS for every pull request that changes more than
documents. There, warnings are errors, and every feature must also compile without the others:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --no-default-features
```

Most of the time goes into DataFusion. While you do not work on SQL, leave it out, together with the
tests that need it:

```bash
cargo test --features cli,arrow
```

With debug information, the test programs need more than 16 GB in `target/`. If you set
`CARGO_PROFILE_DEV_DEBUG=0`, as GitHub does, about 6 GB are enough.

The tests of one topic, or some of them:

```bash
cargo test --all-features --test types
cargo test --all-features --test types lists::
```

After a change of the library, also check the Python package and the DuckDB extension.
[python/README.md](python/README.md) and [duckdb/README.md](duckdb/README.md) say what they need:

```bash
pip install pytest blake3 crc32c lz4 "pcodec>=1.1" python-snappy zstandard
(cd python && maturin develop && pytest tests)
bash duckdb/smoke.sh
```

### Dependencies

`Cargo.lock` says which version of every dependency the tests and `cargo install` use. A change of
`Cargo.toml` can change it, so commit both. `cargo update` takes the latest versions. A run on GitHub
tries them every week.

### Tests

- Every fix and every new feature gets a test that fails without it.
- Test with no rows, with one row, with nulls, with equal values, and with the smallest and the
  largest values of a type.
- Every file in `tests/`, such as `tests/optimizer.rs`, and every folder with a `main.rs`, such as
  `tests/types/`, is one program for one topic. `main.rs` names the files of its folder, so a new
  file needs a line there. `tests/common/` has code for several programs, and `tests/fixtures/` has
  data.
- `tests/coders/roundtrip.rs` and `tests/file_format/roundtrip.rs` are good examples to start from.
- `tests/sql/pruning_equivalence.rs` runs queries with and without statistics. Extend it if a new
  type or condition can skip data.
- `PROTIUM_PARQUET_PATH=hits_1.parquet cargo test --release --all-features` runs some of the tests
  on real data. `scripts/fetch-fixtures.sh` downloads the file.

### Fuzzing

The programs in `fuzz/` try random inputs, millions of them, and stop at the first one that makes
the library panic, that needs too much time or memory, or whose values are not the same after
writing and reading:

| Target | What it tries |
|---|---|
| `columns` | Columns of any types and with any values, in several stripes: reading all or some rows, projections, Arrow, statistics and filters |
| `file` | Any schema, metadata and data in a file |
| `coders` | Coders after each other, and damaged bytes |
| `optimize` | Encodings that the optimizer has chosen, for other data |
| `exports` | Writing JSON, CSV, Avro and Parquet, and reading it again |
| `texts` | Any text as CSV, JSON or an Avro schema |
| `asn1` | ASN.1 modules, and records in BER |

They need a nightly Rust and [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz). GitHub runs
all of them twice a week.

```bash
cargo install cargo-fuzz
cargo +nightly run --manifest-path fuzz/Cargo.toml --example seeds   # inputs to start with
cargo +nightly fuzz run -s none columns -- -max_total_time=60 -rss_limit_mb=2048
```

An input that fails is kept in `fuzz/artifacts/`. `cargo +nightly fuzz tmin -s none columns <file>`
looks for a shorter one that fails too, and `cargo +nightly fuzz run -s none columns <file>` runs
it alone. The fix gets an ordinary test in `tests/`, which is easier to read.

`tests/sql/random_queries.rs` and the last test in `tests/sql/dynamic_filters.rs` compare random SQL
queries of a file with those of a table in memory. They take a few seconds of every test run, and ten
minutes each twice a week. If one fails, it prints a number, which `arbtest(…).seed(…)` tries again.
`ARBTEST_BUDGET_MS=60000` lets it run for a minute.

### Documents

The examples in the documents are tested too:

```bash
cargo test --all-features --doc               # the Rust programs in the README and the library guide
cargo test --all-features --test documents    # commands, options and links
```

The second one runs the `console` blocks of the README and the command line guide, and compares what
the commands print. In such a block, `$ ` starts a command, `> ` continues it, and the other lines
are its output. Blocks with `bash`, `python` and `sql` are not tested, so try them yourself. Only
those with `python` in `python/README.md` are: the tests of the Python package run them.

For pull requests that change only documents, GitHub runs only these two. A change in `docs/` also
builds the web page, and a change of `python/README.md` runs all tests.

Please write simple English and short sentences. Numbers need the data, the settings and the
command that they come from; [the benchmark guide](docs/BENCHMARKS.md) has the rules.

## Rules for the code

We follow the Google Rust Style Guide. See [STYLE.md](STYLE.md) for the rules that take
precedence here, [the core data model](STYLE.md#the-core-data-model) and
[what to check in review](STYLE.md#what-to-check-in-review). The following rules apply to
every change.

- **No `unwrap`, `expect` or `panic!` in `src/`**, apart from tests. Return a `ProtiumError` that
  names the column. There is also no `unsafe` code in `src/`.
- **Never return wrong values.** Damaged files, and data that does not fit a type, are errors.
  Something that would change a value silently is worse than an error.
- **Skipping data must not lose rows.** Use `lower_bound()` and `upper_bound()` of the statistics to
  skip. `min` and `max` leave out NaN and infinity, and cut long texts.
- **Equal input makes equal files**, also with another number of threads.
- **No lasting threads.** `src/core/parallel.rs` starts them for every call. A pool would hang in
  the processes that Python makes with `fork`.
- **An encoding that the optimizer can choose must accept every value of its type.** It is chosen on
  a sample, and used for other data.
- **Metadata stays small**, because it is read before the data. Only the places and the checksums of
  the pages may grow with the rows of a stripe.

## Change the file format

[docs/FORMAT.md](docs/FORMAT.md) describes every byte, and says
[how the format can grow](docs/FORMAT.md#how-the-format-can-grow). Names of coders, types and keys
are in every file, so they never get another meaning. A change needs:

1. the new description in `docs/FORMAT.md`;
2. the same change in `python/tests/format_reader.py`, a second reader that was written from this
   description alone;
3. a file with it in `tests/fixtures/archive/`: add it to `samples()` in `tests/common/samples.rs`,
   then `cargo test --test file_format -- --ignored` writes the file. Those that are there stay as
   they are;
4. a line in the changelog. If older files cannot be read any more, the version in the header goes
   up, and the line says so.

## Add a coder

The [library guide](docs/LIBRARY.md#your-own-coder) shows how to write one, for example for your own
program. A coder that becomes part of Protium also needs:

1. a name that is not used yet, registered in `src/core/registry.rs`. A coder with other parameters
   that a reader needs is another coder, with another name;
2. its bytes in `docs/FORMAT.md`, as above;
3. tests with random values in `tests/coders/properties.rs`, and with damaged bytes in
   `tests/damaged_data.rs`;
4. measurements on real tables that show what it is better for, and how fast it is.

The default encodings and the optimizer use a new coder from the next minor version on, so that
readers can be updated first.

## Measure

Changes of the size of files or of the speed need numbers from before and after, on real tables.
[docs/BENCHMARKS.md](docs/BENCHMARKS.md) has the data and the commands for comparisons with other
formats.

For single coders and pipelines, there are benchmarks with [criterion](https://docs.rs/criterion) on
generated columns:

```bash
cargo bench --all-features                    # all, also those in the table below
cargo bench --bench pipelines -- timestamps   # one group
cargo bench --bench coders --bench pipelines --bench slice -- --quick   # a few seconds
```

These print tables, and also write them into `target/`:

| Benchmark | What it compares |
|---|---|
| `compression_report` | Coders with gzip, lz4, zstd and pcodec on 12 generated columns: size, and speed in both directions |
| `format_comparison_report` | The size of files with Parquet, Avro, CSV and JSON |
| `avro_5g_mr_report` | Nested measurement reports with Avro |
| `sqlite_comparison_report` | Queries with SQLite |
| `starrocks_report` | Coders with those of StarRocks |

```bash
cargo bench --all-features --bench compression_report
```

## Make a release

[release.yml](.github/workflows/release.yml) builds the program for Linux and macOS, each on x86-64
and ARM, and tests it there:

1. Start the workflow by hand on GitHub. This is a trial, in which only the page of the run gets the
   archives. A pull request that changes the workflow or its scripts does the same.
2. Set the version in `Cargo.toml`, `Cargo.lock` and the changelog. For the first release with
   archives, also show the hidden texts about them in `README.md` and `docs/CLI.md`.
3. Push the tag, which starts the workflow again:

   ```bash
   git tag v0.2.0
   git push origin v0.2.0
   ```

4. Now the page of the [releases](https://github.com/protium-data/protium/releases) has a draft
   with all archives, which only those see who can write to the repository. Read it, and publish it.
   If the workflow ran more than once for a tag, delete the older drafts.
5. `cargo publish` brings the library to crates.io. This is the last step, because `cargo binstall`
   looks there for the newest version, and then for its archives.

[python/PACKAGING.md](python/PACKAGING.md) says how the Python package gets to PyPI.

## Pull requests

- One topic per pull request, with a short text that says what it changes and why.
- The title is like `fix: keep empty stripes`. The first word is `feat`, `fix`, `perf`, `refactor`,
  `test`, `docs`, `build`, `ci` or `chore`. All commits of a pull request become one on `main`,
  which has the title as its message.
- You can use AI tools. Read and test what they write before you open the pull request: you should
  be able to explain every change. [AGENTS.md](AGENTS.md) has the instructions for them.
- Changes that users notice get a line in [CHANGELOG.md](CHANGELOG.md).
- Names of branches are like `fix/empty-stripes` or `docs/python-examples`.

What you contribute is published under the [MIT license](LICENSE) of the project.
