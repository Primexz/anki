# Contributing to Anki

Report bugs with a small synthetic example. For suspected vulnerabilities, follow [Security](SECURITY.md).

## Build from source

Use Rust 1.101.0. Anki Full also needs Node.js 26 and npm. Install native tools for your platform.

- **macOS (Apple Silicon)** — Run `xcode-select --install`, then `brew install cmake pkg-config`.
- **Debian or Ubuntu** — Run `sudo apt install build-essential clang cmake libssl-dev pkg-config`.

Install Just with `brew install just` or `cargo install just --locked`. Run `just build-client` for the standalone client or `just build-full` to embed the web UI in the server. Use `just build` for both executables in `target/release/` or `just install` to install both into `~/.local/bin/`.

Local embedding support is enabled at compile time. The build may download ONNX Runtime. For offline Rust builds, cache dependencies and set `ORT_LIB_PATH` to a compatible library directory. Model installation is separate.

Run `just site` to preview the [Astro homepage](http://127.0.0.1:4321/anki/). Changes to `site/` on `master` publish to GitHub Pages.

## Prepare a release

Run `just bump 1.1.1` with the desired version and Python 3.11+. It updates the Rust workspace, web package, lockfiles and Docker examples. OpenAPI inherits the workspace version. Review the diff before committing and tagging. The command creates no commits or tags.

After publication, `Primexz/anki` dispatches `anki.yml` on `master` in `Primexz/homebrew-tap` and returns without waiting for the sync. Set the `HOMEBREW_TAP_TOKEN` Actions secret in `Primexz/anki` to a fine-grained personal access token restricted to `Primexz/homebrew-tap` with **Actions** read and write access. If the token is missing or dispatch fails, the release stays green with a warning. The tap also syncs twice daily.

## Run tests

Use Git and Python 3.10+. Run these checks from the repository root.

```sh
python3 -B tests/test_docs.py
cargo test --locked --workspace
cargo build --locked -p anki-full -p anki-client
ANKI_BIN="$PWD/target/debug/anki-full" python3 -B -m unittest discover -s tests -v
```

Append `-k merge` to the last command to filter tests. To test an installed executable, set `ANKI_BIN` and `ANKI_CLIENT_BIN` to the full and client executable paths. Add `--tracked-only` to the documentation check to catch links to untracked files.

Use disposable homes and synthetic data. Keep credentials and personal databases out of fixtures and screenshots. See [benchmarks](benchmarks/README.md) for performance checks.

## Submit a change

Use branches such as `fix/graph-labels` or `feat/search-filters`. Write [Conventional Commits](https://www.conventionalcommits.org/) in English with a detailed body explaining why and what changed.

Structure pull requests under **Problem**, **Cause** and **Fix**, in that order. Include test results and remaining gaps under **Fix**.
