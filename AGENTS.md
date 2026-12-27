# Instructions for coding agents

Read [CONTRIBUTING.md](CONTRIBUTING.md) first. It has the setup, the folders, the checks and the
rules for the code. This file only adds what is easy to get wrong.

## Common mistakes

- **File format:** change `docs/FORMAT.md` first, then the code. Change
  `python/tests/format_reader.py` from the description, never from the Rust code. Otherwise both
  readers can have the same error.
- **Old files:** never write the files in `tests/fixtures/archive/` again to make a test pass.
- **Compatibility:** do not add fallbacks, aliases or old names for something that was never
  released. For files, [FORMAT.md](docs/FORMAT.md#how-the-format-can-grow) says how the format can
  change.
- **Hashes:** the output of `src/core/canonicalize.rs` must not change, because catalogs find
  schemas by its hash.
- **Two modules named `schema`:** `crate::core::schema` has the type `Schema`. `crate::schema` reads
  CSV, JSON, Avro, Parquet and ASN.1.
- **Writer:** `ProtiumWriter` needs only `Write`. Never go back in a file.
- **Shared bytes:** equal parts of a file are stored once, so several columns and stripes can point
  to the same place.
- **Skipping:** `PruningStatistics::contained` returns null for "might contain". `true` means
  "contains nothing else", and loses rows if that is wrong.
- **SQL corrections:** The [DataFusion provider](https://github.com/protium-data/protium-datafusion)
  tests the errors that its corrections avoid. Remove a correction once DataFusion itself
  gives the right answer.

## Review guidelines

Use the [review checklist](STYLE.md#what-to-check-in-review). Flag new dependencies of the
[core data model](STYLE.md#the-core-data-model) on input formats, the CLI, SQL or bindings.
If a caller repeats a conversion, point to the existing rule. If the results differ, give an
input that shows it.

## Testing

- Run the tests of your topic while you work, and all checks in CONTRIBUTING.md before you finish.
- A new test must fail without your change.
- Never weaken a test or a lint to make it pass. Say which checks you could not run.

## Comments and documents

- Comments say why the code is as it is, not what has changed.
- Documents use simple English. Do not mention files that are not in git, or what was said in a
  chat.

## Pull requests

- The text has a few sentences on what changes and why, without headings, tables or lists of tests.
- Do not open a pull request or an issue, or write a comment, before the person you work for has
  read it.
