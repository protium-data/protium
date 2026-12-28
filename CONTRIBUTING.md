# Contributing

Problems, questions and ideas are welcome as
[issues](https://github.com/protium-data/protium/issues). For a wrong result or a file that cannot
be read, add the command or the code, the message, and if you can a small file that shows it.
Please open an issue before a larger change, so that we can agree on it before you spend your time.
[SECURITY.md](SECURITY.md) says how to report a vulnerability.

## Set up

You need Rust 1.88 or later on Linux or macOS. The [CLI](https://github.com/protium-data/protium-cli) and
the [DataFusion provider](https://github.com/protium-data/protium-datafusion) have their own repositories.

```bash
git clone https://github.com/protium-data/protium && cd protium
cargo build --all-features
```

| Folder | What is in it |
|---|---|
| `src/core/` | The file format, schemas, pipelines and statistics |
| `src/coders/` | The coders, one file for each |
| `src/schema/` | CSV, JSON, Parquet, Avro and ASN.1 |
| `src/optimizer/` | Chooses encodings by measuring |
| `src/arrow/` | Conversion to and from Arrow |
| `src/codec/`, `src/catalog/` | `compress` and `decompress`; schemas outside of the files |
| `tests/`, `benches/`, `examples/` | Tests, benchmarks, examples |
| `python/`, `duckdb/` | The Python package and the DuckDB extension, each a crate of its own |
| `data/` | Two small tables of real measurements for tests |
| `scripts/` | Downloads, comparisons with other formats, and a build of the CLI with the local library |
| `docs/` | The documents |
| `fuzz/` | [Programs that try random inputs](#fuzzing) |
| `website/` | The [web page](https://protium-data.github.io/protium/): the first page, and `docs/` as a book. `python3 website/build.py` builds it |

## Check a change

These checks must pass. Pull requests that change code and pushes to main run on Linux.
Start CI manually to test on both Linux and Apple Silicon. Warnings are errors, and every
feature must also compile without the others.

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --no-default-features
```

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

### Test local changes in another project

To try this library in a Rust application, use `protium = { path = "<checkout>" }`
in the application's `Cargo.toml`. Replace `<checkout>` with the directory containing
the library's `Cargo.toml`. A relative path starts in the directory that contains
the application's `Cargo.toml`.

Run `bash scripts/build-cli.sh --check-downstream` from the library repository to test
the provider and CLI with your changes. The script uses Git and Python 3.11 or later
to fetch both projects into a temporary directory and build them with this checkout.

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

### Documents

The examples in the documents are tested too:

```bash
cargo test --all-features --doc               # the Rust programs in the README and the library guide
cargo test --all-features --test documents    # links, paths and test files
bash scripts/build-cli.sh --check-readme      # commands in the README
```

The [CLI tests](https://github.com/protium-data/protium-cli/tree/main/tests) check the command line examples and options.
The Python tests run the examples in [python/README.md](python/README.md).

For pull requests that change only documents, GitHub runs these checks. A change in `docs/` also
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
| `starrocks_report` | Coders with those of StarRocks |

```bash
cargo bench --all-features --bench compression_report
```

## Make a release

See the [version and release policy](RELEASES.md) for the order of the three packages.

Check the version in `Cargo.toml`, `Cargo.lock` and the changelog. Update the release examples
in `README.md` and `docs/LIBRARY.md` for the version you are about to publish.
Run `cargo publish --dry-run` before publishing the library.
The [CLI release guide](https://github.com/protium-data/protium-cli/blob/main/CONTRIBUTING.md#make-a-release)
describes the program archives.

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
