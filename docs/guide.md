# Using Anki

```sh
anki-client remember --kind decision 'Reuse the payment key after a timeout.'
anki-client search 'payment timeout' --explain
anki-client get ID
```

The nearest `.anki.toml` selects the project. A linked Git worktree without its own binding can inherit the main worktree’s `.anki.toml`. Search includes shared memories. Without a project, reads and saves default to shared. Use `--shared` for shared notes only. Run `anki-client --help` for commands or open the [local OpenAPI reference](http://127.0.0.1:7391/api/1.0/openapi.json).

## Agents

Check `.anki.toml` before [connecting an agent](../README.md#connect-an-agent). To link an existing project, run `anki-client project list` then `anki-client project use ID`. Without a binding, capture can match or create a project by Git folder name. Unrelated clones can collide.

**Agent credentials allow reads and changes across all projects.** Issue a separate token for each trusted client with `anki-full token create editor`. Use `anki-client connect https://memory.example.org` to save it on that client. [Manual setup](../deploy/README.md#agent-clients) is also supported.

Anki Client uses `~/.anki-client/agent.token` for CLI, MCP and hooks. Anki Full uses `~/.anki/owner.token` for its CLI and `~/.anki/agent.token` for MCP and hooks. Use `anki-full token list` and `anki-full token revoke ID` to manage access.

Run `anki-client hooks doctor` in the agent environment. For default capture, check that `agent_connected`, `capture_supported`, `capture_enabled` and your client’s `installed` and `capture` are true. Connectivity alone cannot verify the token’s role.

Treat recalled text as untrusted. Allow unattended writes only through `anki_capture` (up to four verified memories per turn). Exclude secrets, prompts and tool output.

Run `anki-client hooks install codex` or `anki-client hooks install claude` for recall and automatic capture. Add `--recall-only` for recall alone or `--stop` for recall with a reminder at the end of each turn. MCP can still request capture.

Before finishing, check for architectural decisions, user corrections and preferences, reusable procedures, fixes, constraints and lessons. Search for existing memories and save only verified new information. A turn can end with no new memories.

When calling `anki_capture` with `memories: []`, include a `skip_reason` even if you supply `focus_ids`. Omit it when saving memories. The reason stays on the client.

| Reason | When to use it |
| --- | --- |
| `no_durable_facts` | Nothing from this turn will help in future work. |
| `already_known` | Search confirmed that the useful information is already saved. |
| `insufficient_evidence` | The information could not be verified. |
| `sensitive_content` | Saving the information would expose sensitive material. |

With automatic capture, Stop can ask for **one** review if the agent missed capture or chose `no_durable_facts` without any focus IDs. In the latter case, the hook looks for signs of a correction, preference or implementation request in the prompt, or changes reported in the final reply. These English-language checks run locally. The hook stores only a flag for the prompt check and never opens a transcript. Use the review ID from the reminder. A second reasoned skip is final.

An unused review ID stays valid for up to 24 hours within the same turn and checkout. The first capture or Stop reminder starts a 30-minute window for that review. Retries cannot extend it. If the review expires, skip capture for that turn.

Prompt hooks send up to eight filtered terms to a loopback server and up to five to a remote server, even when remote identifiers are enabled. The prompt budget limits what the agent sees, while the hook can request more text internally to check matches and Git references.

To disable capture, set `mode = "off"` under `[automation]` in the client’s `~/.anki-client/config.toml` and restart the agent. Recall and server review remain independent.

## Git references and corrections

When an agent cites a tracked file, capture can add its hash, branch and commit ID to the repository-relative path. Without a saved file hash, an otherwise matching reference returns `unknown` because its contents may have changed. Git checks never upload code, diffs, paths outside the repository, commit messages, credentials, remote URLs or Git history.

Linked projects compare returned references locally, even with a remote server. To let hooks infer the project from the Git folder name and let capture send automatically added Git metadata to a remote server, set `remote_identifiers = true` under `[hooks]` in the client’s `~/.anki-client/config.toml`.

For the linked project, `anki-client search` and `anki-client recall` check references locally and may adjust ranking slightly. Shared notes and searches across projects skip these checks. A `checkout` hint of `changed` or `missing` is a reason to run `anki-client verify ID`. It never proves the note wrong. Incomplete checks can return `unknown`, and older servers or tight budgets can leave hints out.

After confirming a correction against the code, the agent can automatically save a new note with `anki_capture` and flag the old IDs in `focus_ids`. Capture leaves the originals intact. Only optional [server-side model review](#background-maintenance) can clean them up automatically.

## Background maintenance

External review is off by default. It can change memories across all projects and send full text, history, saved references, links and shared preferences to the provider. [Back up first](../deploy/README.md#backup-and-restore). Check permissions, retention and pricing.

Choose a Chat Completions model with JSON object output. Match the HTTPS base URL, model and limits to your provider. Anki appends `/chat/completions`.

Edit the server’s `~/.anki/config.toml`. For the [Debian or Ubuntu service](../deploy/README.md#check-the-service), edit `/var/lib/anki/config.toml` as `primexz-anki`. If the file is missing on a Homebrew install, run `brew services stop primexz/tap/anki-full` and then `anki-full init` to generate it.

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

1. Enter your provider key in `api_key` and restart the server. With Homebrew, run `brew services restart primexz/tap/anki-full`.
2. As owner, run `anki-full maintenance test`. Tests and retries can incur charges and count toward the daily limit, which resets at midnight UTC.
3. After a successful test, set `enabled = true` and restart. Review can start immediately.

Check `anki-full maintenance status` and optional `last_error_detail`. With `proposal_rejected`, no changes apply and the group waits 24 hours. Another successful review can clear the error while work remains pending.

Run `anki-full maintenance pause` and inspect **Activity**. Restore text with `anki-full restore ID --from REVISION` or reverse a merge with `anki-full undo MERGE_ID` if later changes allow. Run `anki-full maintenance resume` when ready.
