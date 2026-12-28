# Versions and releases

The [library](https://github.com/protium-data/protium), the
[DataFusion provider](https://github.com/protium-data/protium-datafusion) and the
[CLI](https://github.com/protium-data/protium-cli) each have a version and a changelog.
The first release after the split targets 0.2.0 for all three. Later, release only the
packages that changed. A CLI fix can ship without a new library.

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

## Updating dependencies

The CLI and provider exchange Rust values. They must resolve to one copy of `protium`,
including its source. Two Git revisions can have the same version and different Rust types.

1. Merge the library change first. During development, pin its full commit ID in the
   provider. Update the example, lock file and compatibility notes together.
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
for tags and draft releases. Python wheels have their own version and release process.
