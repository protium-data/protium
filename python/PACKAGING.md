# Wheels and PyPI

`pyprotium` is built with [maturin](https://www.maturin.rs/) and [PyO3](https://pyo3.rs/). One wheel
per platform works with every CPython from 3.9 on (`abi3`).

## Wheels

[pyprotium-wheels.yml](../.github/workflows/pyprotium-wheels.yml) builds wheels for Linux and macOS,
each on x86-64 and ARM, and a source package. Push a `pyprotium-v*` tag to build for all four platforms.
A manual run builds for both Linux platforms and Apple Silicon and does not publish.
The settings are in `pyproject.toml`, under `[tool.cibuildwheel]`. The
tests in `python/tests` run with every wheel. The regular CI workflow also tests a Linux
x86-64 build on pull requests that touch Python code.

| Platform | Oldest version |
|---|---|
| Linux | glibc 2.28 (2018), or musl 1.2 |
| macOS | 10.12 on x86-64, 11 on ARM |

Wheels for x86-64 contain two libraries: one for every CPU, and `_pyprotium_avx2` for CPUs with
AVX2, which reads about 20 % faster, more or less depending on the data. `import pyprotium` chooses.
`build_avx2.py` compiles the second one into the package before the wheel is built:

```bash
python build_avx2.py --release && maturin build --release
```

The wheel is then in `target/wheels/`. Repeat both steps after changing the Rust code.
`maturin develop` alone leaves the AVX2 library from the previous build in place.

## Publish on PyPI

Follow the [release policy](../RELEASES.md). Run the wheels workflow manually and check
the packages before pushing a release tag.

1. For the first release, add a [pending trusted publisher](https://docs.pypi.org/trusted-publishers/creating-a-project-through-oidc/)
   on PyPI for `pyprotium`. Use the owner `protium-data`, repository `protium`,
   workflow `pyprotium-wheels.yml` and environment `pypi`.
2. Check the version in `python/pyproject.toml`, `python/Cargo.toml` and `python/Cargo.lock`.
   Describe the changes in the changelog.
3. Push the matching tag to start the release workflow.

   ```bash
   git tag pyprotium-v0.2.0
   git push origin pyprotium-v0.2.0
   ```

A version on PyPI cannot be replaced. To try the steps first, add
`repository-url: https://test.pypi.org/legacy/` to the step `Publish`, and a trusted publisher on
[TestPyPI](https://test.pypi.org/).
