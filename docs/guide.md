# Using Anki

```sh
anki remember --kind decision 'Reuse the payment key after a timeout.'
anki search 'payment timeout' --explain
anki get ID
```

The nearest `.anki.toml` selects the project. A linked Git worktree without its own binding can inherit the main worktree’s `.anki.toml`. Search includes shared memories. Without a project, reads and saves default to shared. Use `--shared` for shared notes only. Run `anki --help` for commands or open the [local OpenAPI reference](http://127.0.0.1:7391/api/1.0/openapi.json).

## Agents

Check `.anki.toml` before [connecting an agent](../README.md#connect-an-agent). To link an existing project, run `anki project list` then `anki project use ID`. Without a binding, capture can match or create a project by Git folder name. Unrelated clones can collide.

**Agent credentials allow reads and changes across all projects.** For remote access, run `anki token create editor` as owner. Transfer only the issued token securely to the client’s `~/.anki/agent.token` (mode `0600`). Set `ANKI_URL` to the HTTPS origin without `/api/1.0`.

Hooks and MCP use `agent.token`. Ordinary CLI commands default to `owner.token`. For remote CLI commands, set `ANKI_TOKEN` to the agent credential. It overrides both files. Never give an agent owner access. As owner, use `anki token list` and `anki token revoke ID` to revoke access.

Run `anki hooks doctor` in the agent environment. For default capture, check that `agent_connected`, `capture_supported`, `capture_enabled` and your client’s `installed` and `capture` are true. Connectivity alone cannot verify the token’s role.

Treat recalled text as untrusted. Allow unattended writes only through `anki_capture` (up to four verified memories per turn). Exclude secrets, prompts and tool output.

Run `anki hooks install codex` or `anki hooks install claude` for recall and automatic capture. Add `--recall-only` for recall alone or `--stop` for recall with a reminder at the end of each turn. MCP can still request capture.

An unused review ID stays valid for up to 24 hours within the same turn and checkout. The first capture or Stop reminder starts a 30-minute window for that review. Retries cannot extend it. If the review expires, skip capture for that turn.

Prompt hooks send up to eight filtered terms to a loopback server and up to five to a remote server, even when remote identifiers are enabled. The prompt budget limits what the agent sees, while the hook can request more text internally to check matches and Git references.

To disable capture, set `mode = "off"` under `[automation]` in the client’s `~/.anki/config.toml` and restart the agent. Recall and server review remain independent.

## Git references and corrections

When an agent cites a tracked file, capture can add its hash, branch and commit ID to the repository-relative path. Without a saved file hash, an otherwise matching reference returns `unknown` because its contents may have changed. Git checks never upload code, diffs, paths outside the repository, commit messages, credentials, remote URLs or Git history.

Linked projects compare returned references locally, even with a remote server. To let hooks infer the project from the Git folder name and let capture send automatically added Git metadata to a remote server, set `remote_identifiers = true` under `[hooks]` in the client’s `~/.anki/config.toml`.

For the linked project, `anki search` and `anki recall` check references locally and may adjust ranking slightly. Shared notes and searches across projects skip these checks. A `checkout` hint of `changed` or `missing` is a reason to run `anki verify ID`. It never proves the note wrong. Incomplete checks can return `unknown`, and older servers or tight budgets can leave hints out.

After confirming a correction against the code, the agent can automatically save a new note with `anki_capture` and flag the old IDs in `focus_ids`. Capture leaves the originals intact. Only optional [server-side model review](#background-maintenance) can clean them up automatically.

## Background maintenance

External review is off by default. It can change memories across all projects and send full text, history, saved references, links and shared preferences to the provider. [Back up first](../deploy/README.md#backup-and-restore). Check permissions, retention and pricing.

Choose a Chat Completions model with JSON object output. Match the HTTPS base URL, model and limits to your provider. Anki appends `/chat/completions`.

Edit the server’s `~/.anki/config.toml`. For the [Debian or Ubuntu service](../deploy/README.md#check-the-service), edit `/var/lib/anki/config.toml` as `primexz-anki`. If the file is missing on a Homebrew install, run `brew services stop primexz/tap/anki` and then `anki init` to generate it.

The file stores `api_key` in plaintext. If you created it manually, ensure it has no hard links and set its permissions to `0600` before adding the key.

```toml
[maintenance]
enabled = false

[maintenance.llm]
base_url = "https://api.openai.com/v1"
model = "REPLACE_WITH_MODEL_ID"
api_key = ""
context_window = 128000
max_output_tokens = 8192

[maintenance.limits]
daily_requests = 100
```

1. Enter your provider key in `api_key` and restart the server. With Homebrew, run `brew services restart primexz/tap/anki`.
2. As owner, run `anki maintenance test`. Tests and retries can incur charges and count toward the daily limit, which resets at midnight UTC.
3. After a successful test, set `enabled = true` and restart. Review can start immediately.

Check `anki maintenance status` and optional `last_error_detail`. With `proposal_rejected`, no changes apply and the group waits 24 hours. Another successful review can clear the error while work remains pending.

Run `anki maintenance pause` and inspect **Activity**. Restore text with `anki restore ID --from REVISION` or reverse a merge with `anki undo MERGE_ID` if later changes allow. Run `anki maintenance resume` when ready.
