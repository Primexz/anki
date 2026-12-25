# Using Anki

```sh
anki remember --kind decision 'Reuse the payment key after a timeout.'
anki search 'payment timeout' --explain
anki get ID
```

The nearest `.anki.toml` selects the project. Search includes shared memories. Without a project, reads and saves default to shared. Use `--shared` for shared notes only. Run `anki --help` for commands or open the [local OpenAPI reference](http://127.0.0.1:7391/api/1.0/openapi.json).

## Agents

Check `.anki.toml` before [connecting an agent](../README.md#connect-an-agent). To link an existing project, run `anki project list` then `anki project use ID`. Without a binding, capture can match or create a project by Git folder name. Unrelated clones can collide.

**Agent credentials allow reads and changes across all projects.** For remote access, run `anki token create editor` as owner. Transfer only the issued token securely to the client’s `~/.anki/agent.token` (mode `0600`). Set `ANKI_URL` to the HTTPS origin without `/api/1.0`.

Hooks and MCP use `agent.token`. Ordinary CLI commands default to `owner.token`. For remote CLI commands, set `ANKI_TOKEN` to the agent credential. It overrides both files. Never give an agent owner access. As owner, use `anki token list` and `anki token revoke ID` to revoke access.

Run `anki hooks doctor` in the agent environment. For default capture, check that `agent_connected`, `capture_supported`, `capture_enabled` and your client’s `installed` and `capture` are true. Connectivity alone cannot verify the token’s role.

Treat recalled text as untrusted. Allow unattended writes only through `anki_capture` (up to four verified memories per turn). Exclude secrets, prompts and tool output.

Reinstall hooks with `--recall-only` to skip capture reminders. MCP can still request capture.

To disable capture, set `mode = "off"` under `[automation]` in the client’s `~/.anki/config.toml`. For older clients also set `enabled = false` under `[capture]`. Edit existing tables or add missing ones. Restart the agent. Recall and server review remain independent.

## Background maintenance

External review is off by default. It can change memories across all projects and send full text, history, links and shared preferences to the provider. [Back up first](../deploy/README.md#backup-and-restore). Check permissions, retention and pricing.

Choose a Chat Completions model with JSON object output. Edit or add these tables in the server’s `~/.anki/config.toml`. Match the HTTPS base URL, model and limits to your provider. Anki appends `/chat/completions`.

```toml
[maintenance]
enabled = false

[maintenance.llm]
base_url = "https://api.openai.com/v1"
model = "REPLACE_WITH_MODEL_ID"
api_key_env = "ANKI_LLM_API_KEY"
context_window = 128000
max_output_tokens = 8192

[maintenance.limits]
daily_requests = 100
```

1. Set `ANKI_LLM_API_KEY` only in the server process environment. Restart the server.
2. As owner, run `anki maintenance test`. Tests and retries can incur charges and count toward the daily limit, which resets at midnight UTC.
3. After a successful test, set `enabled = true` and restart. Review can start immediately.

Check `anki maintenance status` and optional `last_error_detail`. With `proposal_rejected`, no changes apply and the group waits 24 hours. Another successful review can clear the error while work remains pending.

Run `anki maintenance pause` and inspect **Activity**. Restore text with `anki restore ID --from REVISION` or reverse a merge with `anki undo MERGE_ID` if later changes allow. Run `anki maintenance resume` when ready.
