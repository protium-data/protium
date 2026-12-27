#!/usr/bin/env bash
# Build the command line program against this checkout of the library.
# Use a temporary checkout because replacing a Git dependency changes its lock file.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
revision=21331a5b36cefd1711d2c43907592cbca6ce74f6

git init --quiet "$work"
git -C "$work" fetch --quiet --depth 1 https://github.com/protium-data/protium-cli.git "$revision"
git -C "$work" checkout --quiet --detach FETCH_HEAD

# Both the CLI and the DataFusion provider must see the same library types.
options=(
    --manifest-path "$work/Cargo.toml"
    --target-dir "$root/target"
    --config "patch.'https://github.com/protium-data/protium.git'.protium.path='$root'"
)
if [[ ${1:-} == --check-readme ]]; then
    # The CLI owns the runner for console examples. Run it on the library README too.
    cp "$root/README.md" "$work/README.md"
    cargo test "${options[@]}" --test documents -- the_examples_of_the_readme_print_what_it_shows --exact
else
    cargo build "${options[@]}" --release "$@"
fi
