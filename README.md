<p align="center"><img src="web/public/anki.svg" width="84" height="84" alt=""></p>
<h1 align="center">Anki</h1>
<p align="center">Persistent, searchable memory for coding agents across sessions.</p>
<p align="center">
  <a href="CONTRIBUTING.md#build-from-source"><img src="https://img.shields.io/badge/Rust_1.95%2B-182532?logo=rust&amp;logoColor=FFB28D" alt="Rust 1.95+"></a>
  <a href="#how-it-works"><img src="https://img.shields.io/badge/SQLite-182532?logo=sqlite&amp;logoColor=58B9EF" alt="SQLite"></a>
  <a href="#connect-an-agent"><img src="https://img.shields.io/badge/MCP-182532?logo=modelcontextprotocol&amp;logoColor=70EAC7" alt="MCP"></a>
  <a href="deploy/README.md#docker"><img src="https://img.shields.io/badge/Docker-182532?logo=docker&amp;logoColor=58B9EF" alt="Docker"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/MIT-182532?logo=opensourceinitiative&amp;logoColor=70EAC7" alt="MIT License"></a>
</p>

Anki is a self-hosted memory server for Codex, Claude Code and other MCP clients. Agents share project decisions and verified fixes across sessions. For each task, Anki returns the most relevant excerpts within a configurable token budget.

## How it works

Anki stores memories in SQLite on your machine or a private server.

- **Capture** — Agents use MCP to save decisions and verified fixes for each project. Personal preferences carry across projects.
- **Recall** — Hooks surface short, ranked snippets from your project and shared notes. Agents can fetch a full note or a single section on demand.
- **Review** — Explore linked notes in the web UI or [search from the CLI](docs/guide.md). Edit or archive outdated advice.

## Install

Choose one method to install and start Anki.

**Homebrew** (Apple Silicon Macs and Linux on x86_64 or ARM64)

```sh
brew install primexz/tap/anki
brew services start primexz/tap/anki
```

Run both commands once without `sudo`. Homebrew starts Anki in the background immediately and at each login.

**Cargo**

```sh
cargo install --locked --git https://github.com/Primexz/anki.git anki
anki init && anki serve
```

Keep this terminal open and use another for the next steps. On later starts, run `anki serve`.

A clean Cargo Git install omits the web UI. For the UI, [build from source](CONTRIBUTING.md#build-from-source) or [verify a signed release](deploy/README.md#verify-a-release).

## Check the server

Run `anki doctor` and check for `"ok": true`.

With the UI installed, open [127.0.0.1:7391](http://127.0.0.1:7391/), paste the contents of `~/.anki/owner.token` into **Owner token** and click **Sign in**. Never share this token with an agent.

[![Anki memory graph and inspector](docs/images/graph.png)](docs/images/graph.png)

## Connect an agent

As owner, run `anki token create coding-agent --save` for a trusted local agent if `~/.anki/agent.token` is missing. Run `anki project init` at a new project’s root. See [remote setup and project binding](docs/guide.md#agents).

Choose your client. The default hooks enable recall and automatic capture.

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

Anki searches keywords and exact code identifiers out of the box. Embeddings add matches by meaning, so `login failures` can find a note about expired sessions.

These commands download `BAAI/bge-small-en-v1.5` from Hugging Face (about 134 MB) and start indexing notes in the background. The model runs on your Anki server without an API key.

```sh
anki embeddings install && anki embeddings enable
anki embeddings status
```

With embeddings enabled, MCP combines keyword and semantic results by default. If keyword recall misses, prompt hooks can retry the filtered query for one semantic match. In the CLI, use `anki search "login failures" --semantic`.

## Background maintenance

Anki checks for missing or outdated search entries and repairs them locally. This runs automatically without an LLM.

**Model review is off by default.** If enabled, Anki can send full notes, revision history and shared preferences to an OpenAI-compatible provider. Anki validates the model’s suggestions before automatically linking, merging, editing or archiving notes.

[Configure model review](docs/guide.md#background-maintenance) or check its status with `anki maintenance status`.

[User guide](docs/guide.md) · [Deployment](deploy/README.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [MIT License](LICENSE)
