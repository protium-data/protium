# Protium coding style

Write code that lets a reader tell which values a column holds, which rows a function uses and
what happens if the input is wrong. Apply this guide to code you touch. Keep unrelated cleanup
in a separate change.

For Rust, follow the [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html).
Its library API rules apply to the Protium library. For the CLI they are recommendations.
Skip rules specific to other projects such as Chromium.

The rules here and in [CONTRIBUTING.md](CONTRIBUTING.md#rules-for-the-code) take precedence.
In particular, keep `unsafe` out of `src/`. Outside tests, `src/` also forbids `unwrap`,
`expect` and `panic!`. [FORMAT.md](docs/FORMAT.md) defines the bytes on disk.

## Formatting and names

- Let `rustfmt` format Rust. Use the settings in [rustfmt.toml](rustfmt.toml). Run `cargo fmt`
  in the crate you changed. The Python and DuckDB bindings have their own manifests.
- Use `snake_case` for functions, modules and variables, `UpperCamelCase` for types and traits,
  and `SCREAMING_SNAKE_CASE` for constants. Keep names used in files exactly as specified.
- Use the same words as the format. A stripe contains rows. A logical column can have several
  physical leaves. A page holds part of a column. Use `row_count`, `leaf_index` or `page_bytes`
  when several counts or positions are in scope.
- Make units and points of reference clear. For example, `first_row_in_stripe` distinguishes a
  position in a stripe from one in the file. Use `elapsed_micros` if the type carries no unit.
  Short names such as `i` are fine in a short loop with one index.
- In Python, use four spaces and `snake_case` for functions and variables. Keep the names of
  public arguments consistent across the binding, its docstrings and the examples.

## The core data model

Keep input parsing in `crate::schema`. The model in `crate::core::schema` must work without
Arrow, SQL, the CLI or the bindings.

| Type or operation | Responsibility |
|---|---|
| `Schema` | Describe the ordered columns and check their names and groups. |
| `ColumnSpec` and `FieldSpec` | Record names, logical types and encodings. |
| `LogicalType` | Define what values mean, including decimal scale, time unit and time zone. |
| `LogicalColumn` | Hold values and check them against the type, including offsets, nulls and child lengths. |
| Physical layout | Define the order of leaves and use it to split and rebuild a column. |
| Pipeline construction | Resolve the declared encodings into coders for each leaf. |
| Optimization | Measure candidate encodings and choose among them. |

Group code that must change together. For example, keep both directions of a physical layout
in the same module. Keep slicing and pipeline construction in separate modules. Methods on the
same type can live in separate `impl` blocks. Use the parent module for declarations and
re-exports.

## Functions and modules

- Keep file layout, decoding and the meaning of statistics in the library. Keep query planning
  and DataFusion types in the SQL integration. The CLI handles arguments, paths and messages.
- Group imports from the standard library, dependencies and this crate in that order. Keep
  imports of optional dependencies behind the same feature as the code that uses them.
- Start with a private function. Use `pub(super)` or `pub(crate)` when another module needs it.
  For a public API, describe the operation a caller needs and keep the representation private.
- Extract a helper when you can give it a clear job, such as checking offsets or converting a
  time unit. Prefer a `match` that lists the cases if a new type will need its own handling.
- Borrow slices for read-only access. Take ownership when the function can reuse the buffer.
  Explain a large copy in a frequently used path and [measure it](docs/BENCHMARKS.md).

## Errors and conversions

Separate input parsing, type selection and value conversion. For example, let the CSV reader
parse a timestamp and the CLI choose a wider type. Put the check for an exact conversion in
the library. Before adding a conversion, look for the same rule in other callers. Reuse it or
move it into a shared library function. Keep format-specific checks in the adapter.

Pass both logical types when the meaning of a value can change. For example, the integer
`123` means `1.23` at scale 2 and `12.3` at scale 1. A buffer of integers cannot tell you
its scale. Use `reshape_to_schema_type` only for changes that preserve the values, such as
dictionary encoding.

- Follow the [error and safety rules](CONTRIBUTING.md#rules-for-the-code). Use `?` to pass an
  error up. Add the column or field where its name is known, and the file where it is opened.
  Include the row and the expected type when they help someone find a bad value.
- For a conversion between numeric types, use the values directly. For example, use
  `f64::from(value)` to widen an `f32`. Its shortest printed text can give a different `f64`.
  Use `try_from` for integers that may be out of range and checked arithmetic for sizes.
- Before pairing fields with `zip`, check the lengths and how names correspond. If the operation
  selects a subset, make that choice explicit. A shorter iterator silently drops the rest.
- Keep nulls distinct from zero and empty values. If an adapter cannot preserve a value, return
  an error unless the documented operation explicitly allows that loss.
- Keep calls to foreign code in the bindings. Write a `// SAFETY:` comment before each `unsafe`
  block explaining why the data has the required layout and how long it remains valid.

## Comments and examples

Write in simple English. Use `//!` for a module's purpose and `///` for a public item. Document
units, whether a range includes its end, and when a fallible operation returns an error. Give a
small example when the order of calls matters.

Use ordinary comments to explain a constraint or a surprising choice. For example, a reader
must sometimes ignore the maximum stored in the statistics.

```rust
// A shortened string can sort before the real maximum. It gives no upper bound.
```

Keep change history in Git. For a workaround, describe the case that needs it and link to a
test or upstream issue that tells us when we can remove it.

## What to check in review

- Which module owns the new rule? Would a change to an input format now require a change to
  the core model? Could the next caller reuse the rule without depending on the CLI or SQL?
- If two callers promise the same conversion, test the same boundary cases through both.
  For example, an exact conversion to milliseconds accepts 1,000 microseconds and rejects 1,001.
- Does the change add a full scan, a copy of a column or a round trip through text? Check why
  it is needed and [measure the cost](docs/BENCHMARKS.md) on real data.
- Does a [regression test](CONTRIBUTING.md#tests) fail without the fix? Name it after the
  behavior, for example `widening_f32_preserves_the_value`.
- For a conversion, compare the result with the original input, including nulls and type
  information. A checksum can still pass if a value changed before it was written.
- For a change that skips rows, compare the result with a full scan. Include a match on a page
  or stripe boundary and a case where statistics are missing.
- For a [file format change](CONTRIBUTING.md#change-the-file-format), check the description
  against the independent reader. Keep the archived files unchanged.
