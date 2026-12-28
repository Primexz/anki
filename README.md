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

| Choose | What you get |
| --- | --- |
| [Anki Client](#anki-client) | Connect to an existing server from the CLI, MCP and hooks. No local service. |
| [Anki Full](#anki-full) | Host your own server with the web UI, backups, local embeddings and all client tools. |

### Anki Client

On the server, run `anki-full token create workstation` as the owner. For Docker, use `docker exec anki anki-full token create workstation`. Copy only the agent token.

On your workstation, replace the example URL and paste the token at the hidden prompt.

```sh
brew install primexz/tap/anki-client
anki-client connect https://memory.example.org
anki-client project list
```

[Linux packages](deploy/README.md#debian-and-ubuntu) · [Manual configuration](deploy/README.md#agent-clients) · [Connect an agent](#connect-an-agent)

### Anki Full

Install with Homebrew on Apple Silicon or Linux (x86-64 and ARM64). Run both commands once without `sudo` to start the service now and at login.

```sh
brew install primexz/tap/anki-full
brew services start primexz/tap/anki-full
```

Open [127.0.0.1:7391](http://127.0.0.1:7391/) and sign in with `~/.anki/owner.token`. Keep that token private.

<details>
<summary>Docker</summary>

```sh
docker run -d --name anki \
  --restart unless-stopped \
  -p 127.0.0.1:7391:7391 \
  -v anki-data:/var/lib/anki \
  ghcr.io/primexz/anki:v1.1.0
```

Read the owner token privately with `docker exec anki cat /var/lib/anki/owner.token`. See [Compose and HTTPS](deploy/README.md#docker-compose).

</details>

<details>
<summary>Debian and Ubuntu</summary>

Choose `primexz-anki-full` for the systemd service or `primexz-anki-client` for a workstation. [Verify and install the package](deploy/README.md#debian-and-ubuntu).

</details>

<details>
<summary>Cargo</summary>

Choose one of these commands.

```sh
cargo install --locked --git https://github.com/Primexz/anki.git anki-client
cargo install --locked --git https://github.com/Primexz/anki.git anki-full
```

For the client, run `anki-client connect` with your server URL. For the full server, run `anki-full init && anki-full serve`. The Cargo build omits the web UI. For embedded assets, [build from source](CONTRIBUTING.md#build-from-source) or use a [signed release](deploy/README.md#verify-a-release).

</details>

[![Anki memory graph and inspector](docs/images/graph.png)](docs/images/graph.png)

## Connect an agent

Use the commands below for **Anki Client**. With **Anki Full** on the same machine, first run `anki-full token create coding-agent --save` once and use `anki-full` in place of `anki-client` below.

Run `anki-client project init` in a new project or [link an existing project](docs/guide.md#agents). Then choose your agent.

**Codex**

```sh
codex mcp add anki -- "$(command -v anki-client)" mcp
anki-client hooks install codex
```

**Claude Code**

```sh
claude mcp add --transport stdio --scope user anki -- "$(command -v anki-client)" mcp
anki-client hooks install claude
```

Restart the agent, review the commands in `/hooks`, check `/mcp` and run `anki-client hooks doctor`.

## Local embeddings

Anki searches keywords and exact code identifiers out of the box. Embeddings add matches by meaning, so `login failures` can find a note about expired sessions.

These commands download `BAAI/bge-small-en-v1.5` from Hugging Face (about 134 MB) and start indexing notes in the background. The model runs on your Anki server without an API key.

```sh
anki-full embeddings install && anki-full embeddings enable
anki-full embeddings status
```

With embeddings enabled, MCP combines keyword and semantic results by default. If keyword recall misses, prompt hooks can retry the filtered query for one semantic match. In the CLI, use `anki-client search "login failures" --semantic`.

## Background maintenance

Anki checks for missing or outdated search entries and repairs them locally. This runs automatically without an LLM.

**Model review is off by default.** If enabled, Anki can send full notes, revision history and shared preferences to an OpenAI-compatible provider. Anki validates the model’s suggestions before automatically linking, merging, editing or archiving notes.

[Configure model review](docs/guide.md#background-maintenance) or check its status with `anki-full maintenance status`.

[User guide](docs/guide.md) · [Deployment](deploy/README.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [MIT License](LICENSE)
