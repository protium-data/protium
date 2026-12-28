# Versions and releases

The [library](https://github.com/protium-data/protium), the
[DataFusion provider](https://github.com/protium-data/protium-datafusion), the
[CLI](https://github.com/protium-data/protium-cli) and the [Python package](python/README.md)
share a major and minor version when they target the same library series. The first Python
release targets Protium 0.2 and starts at `pyprotium 0.2.0`.

Release only the packages that changed. Each has its own patch number. For example, a pandas
fix can ship as `pyprotium 0.2.1` while the library stays at `0.2.0`. Move a package to the
next series after testing it against that library. Plan breaking Python API changes for the
next minor series before 1.0. Use the [Python release process](python/PACKAGING.md) and a
separate `pyprotium-v*` tag in this repository.

## Compatibility

Before 1.0, use a minor release for a breaking change to a public API, a feature, a command
or the minimum Rust version. Use a patch for compatible fixes. Document changes that affect
callers and give a migration example for each breaking change.

The library and the CLI without SQL support Rust 1.88. The provider and the CLI with SQL
need Rust 1.95. See the [provider](https://github.com/protium-data/protium-datafusion)
for the supported Arrow and DataFusion versions.

[FORMAT.md](docs/FORMAT.md#compatibility) governs files. The format version in the header
and the library version in the footer have different meanings. A new package version changes
the writer string, so even identical data may have a different file checksum. Check these
properties separately.

- With the same writer version, input and options, require identical output across runs
  and thread counts.
- Across versions, read the archived samples with both readers. Compare decoded values,
  nulls, types, schema hashes and query results. Investigate any other change to the bytes.
  Keep the archived samples intact.

## Moving from 0.1 to 0.2

The file format is still version 1. Keep the existing files, schemas and catalogs.
The Rust packages change together in 0.2.0. DuckDB has its own release process.

- **Rust library.** Keep `protium` and remove its `cli` and `datafusion` features.
  Keep any format features you use, such as `schema-parquet`. If you use Arrow
  directly, enable `arrow` and update your own Arrow dependency from 55 to 60.
- **SQL.** Move from DataFusion 47 to 56 and replace
  `use protium::sql::ProtiumTableProvider;` with
  `use protium_datafusion::ProtiumTableProvider;`. The
  [provider example](https://github.com/protium-data/protium-datafusion#run-a-query)
  shows how to register a file and run a query.
- **Command line.** Install the [CLI](https://github.com/protium-data/protium-cli)
  separately. The executable is still called `protium`. SQL is on by default.
  See [Upgrading the CLI](#upgrading-the-cli) if you used the old package.

A Rust application using the library and SQL can use these dependencies.

```toml
[dependencies]
protium = { version = "0.2", features = ["arrow"] }
protium-datafusion = "0.2"
datafusion = "56"
```

Arrow can reject a union with too many variants. Both conversion functions now return
a `Result`. In a function that returns `protium::Result`, propagate the error with `?`.

```rust
use protium::{LogicalType, Schema};
use protium::arrow::{schema_to_arrow, schema::logical_type_to_arrow};

fn check_arrow(schema: &Schema, column: &LogicalType) -> protium::Result<()> {
    let _schema = schema_to_arrow(schema)?;
    let _type = logical_type_to_arrow(column)?;
    Ok(())
}
```

### Upgrading the CLI

Both packages install a program named `protium`. Run `cargo install --list` to see
which package owns it. If `protium v0.1.0` owns the program, run `cargo uninstall protium`
first. This removes the old executable and leaves your data files alone. If a different
package owns the program, check its origin before replacing it.

Install the new package and check the version.

```bash
cargo install --locked protium-cli
protium --version
```

The default build includes SQL and needs Rust 1.95. With Rust 1.88 or later you can
install without SQL by running `cargo install --locked --no-default-features protium-cli`.

## Updating dependencies

The CLI and provider exchange Rust values. They must resolve to one copy of `protium`,
including its source. Two Git revisions can have the same version and different Rust types.

1. Merge the library change first. During development, pin its full commit ID in the
   provider. Update the Git example in the provider's contributor guide, its lock
   file and compatibility notes together.
2. After the provider change lands, point the CLI at that provider commit and use the
   same library revision as the provider for normal and test dependencies. Check both
   CLI builds. Commit each lock file with its manifest.
3. When updating the CLI used by the library tests, set the revision in
   [build-cli.sh](scripts/build-cli.sh) to a commit on the CLI's main branch.
   Run the README examples and the DuckDB smoke test with the local library.

Use commits reachable from the default branches. A squash merge creates a different ID
from the one on a review branch.

## Release rehearsal

Run the contributor checks in each repository. Check versions, changelogs, licenses and
public examples. Run `cargo publish --dry-run --locked` from each package in dependency
order. A rehearsal does not upload a package. A local Git build alone cannot check the
registry package that consumers will get.

For a registry release, use published version requirements for the library and provider.
If a required version is still unpublished, test with local copies first and repeat the
registry dry run once the dependency is available. Do not lower a version requirement to
make the dry run pass. Check a fresh consumer without a pre-existing lock file.

Run the CLI's [Release workflow](https://github.com/protium-data/protium-cli/actions/workflows/release.yml)
manually to build and check archives without a tag. Follow the
[Python packaging guide](python/PACKAGING.md) for wheels.

## Publishing

Publish the library first, then the provider, then the CLI. Before each upload, check
that the previous package resolves from the registry. Install the CLI with its lock file,
try the public examples and verify the archive checksums. Follow the
[CLI release guide](https://github.com/protium-data/protium-cli/blob/main/CONTRIBUTING.md#make-a-release)
for tags and draft releases. Publish Python wheels separately with the matching
`pyprotium-v*` tag.
