# Command line guide

The [Protium CLI](https://github.com/protium-data/protium-cli) converts files, runs SQL and checks the contents of
`.protium` files. Its [command line guide](https://github.com/protium-data/protium-cli/blob/main/docs/CLI.md) has the options and examples.

## Install

With Rust 1.95 or later, run

```bash
cargo install --locked --git https://github.com/protium-data/protium-cli.git protium-cli
```

The program is called `protium`. To build without SQL, add `--no-default-features`.
That build needs Rust 1.88 or later.
