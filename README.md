<p align="center"><img src="web/public/anki.svg" width="84" height="84" alt=""></p>
<h1 align="center">Anki</h1>
<p align="center">Persistent, searchable memory for coding agents across sessions.</p>

## Install

**Homebrew** (if available)

```sh
brew install primexz/tap/anki
```

**Cargo**

```sh
cargo install --locked --git https://github.com/Primexz/anki.git anki
```

A clean Cargo Git install omits the web UI. For the UI, [build from source](CONTRIBUTING.md#build-from-source) or [verify a signed release](deploy/README.md#verify-a-release) if available.

## Start the server

```sh
anki init && anki serve
```

Use `anki serve` on later starts. In another terminal, check that `anki doctor` reports `"ok": true`.

With the UI installed, open [127.0.0.1:7391](http://127.0.0.1:7391/), paste the contents of `~/.anki/owner.token` into **Owner token** and click **Sign in**. Never share this token with an agent.

[![Anki memory graph and inspector](docs/images/graph.png)](docs/images/graph.png)

## Connect an agent

As owner, run `anki token create coding-agent --save` for a trusted local agent if `~/.anki/agent.token` is missing. Run `anki project init` at a new project’s root. See [remote setup and project binding](docs/guide.md#agents).

Choose one client. Hooks recall relevant notes. Automatic capture is on by default.

**Codex**

```sh
codex mcp add anki -- "$(command -v anki)" mcp
anki hooks install codex
```

**Claude Code**

```sh
claude mcp add --transport stdio --scope user anki -- "$(command -v anki)" mcp
anki hooks install claude
```

Restart the agent. Check `/mcp`, review commands in `/hooks` before trusting them and run `anki hooks doctor`.

## Local embeddings

For local semantic search, download BGE from Hugging Face (about 134 MB).

```sh
anki embeddings install && anki embeddings enable
anki embeddings status
```

[Background maintenance](docs/guide.md#background-maintenance) · [Deployment](deploy/README.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [MIT License](LICENSE)
