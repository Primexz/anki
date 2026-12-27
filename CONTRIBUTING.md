# Contributing to Anki

Report bugs with a small synthetic example. For suspected vulnerabilities, follow [Security](SECURITY.md).

## Build from source

Use Rust 1.101.0, Node.js 26 and npm. Install native tools for your platform.

- **macOS (Apple Silicon)** — Run `xcode-select --install`, then `brew install cmake pkg-config`.
- **Debian or Ubuntu** — Run `sudo apt install build-essential clang cmake libssl-dev pkg-config`.

Install Just with `brew install just` or `cargo install just --locked`. From the repository root, run `just build` for `target/release/anki` or `just install` for `~/.local/bin/anki`. Both build the web UI first and embed it in the executable.

Local embedding support is enabled at compile time. The build may download ONNX Runtime. For offline Rust builds, cache dependencies and set `ORT_LIB_PATH` to a compatible library directory. Model installation is separate.

Run `just site` to preview the [Astro homepage](http://127.0.0.1:4321/anki/). Changes to `site/` on `master` publish to GitHub Pages.

## Prepare a release

Run `just bump 1.0.2` with the desired version and Python 3.11+. It updates the Rust workspace, web package, lockfiles and Docker examples. OpenAPI inherits the workspace version. Review the diff before committing and tagging. The command creates no commits or tags.

## Run tests

Use Git and Python 3.10+. Run these checks from the repository root.

```sh
python3 -B tests/test_docs.py
cargo test --locked --workspace
cargo build --locked --bin anki
ANKI_BIN="$PWD/target/debug/anki" python3 -B -m unittest discover -s tests -v
```

Append `-k merge` to the last command to filter tests. To test an installed executable, set `ANKI_BIN` to its absolute path. Add `--tracked-only` to the documentation check to catch links to untracked files.

Use disposable homes and synthetic data. Keep credentials and personal databases out of fixtures and screenshots. See [benchmarks](benchmarks/README.md) for performance checks.

## Submit a change

Use branches such as `fix/graph-labels` or `feat/search-filters`. Write [Conventional Commits](https://www.conventionalcommits.org/) in English with a detailed body explaining why and what changed.

Structure pull requests under **Problem**, **Cause** and **Fix**, in that order. Include test results and remaining gaps under **Fix**.
