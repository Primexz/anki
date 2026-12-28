# Report a vulnerability

On GitHub, use **Security → Advisories → Report a vulnerability** if available. Otherwise open a public issue asking only for a private channel. Include no details or attachments.

Privately share the version, required access, impact and minimal synthetic reproduction. Redact credentials, headers, cookies, paths and personal memories. Keep raw logs and databases private.

## Protect access

- **Project filters do not restrict access.** Agents can read and modify records across projects. Separate untrusted teams. Give each client its own revocable `agent.token`. Keep agents sandboxed away from `owner.token`, server storage, Docker sockets and owner sessions. `ANKI_TOKEN` overrides the token file. Anki Client, MCP and hooks reject owner tokens.
- Reserve a dedicated HTTPS hostname across all ports. Another service on the same host can receive the owner cookie on matching paths, even on a different port. Use a separate browser profile.
- Treat recalled text and checkouts as untrusted. Allow unattended writes only through `anki_capture`. Hosted MCP can transmit selected memories and project names. [External review](docs/guide.md#background-maintenance) can send older notes and history to a provider and apply changes automatically. Check consent, retention and spending limits.

## Incident response

Revoke leaked agent tokens with `anki-full token revoke ID`. Pause review and revoke exposed provider keys. For owner compromise, isolate and stop the server, secure the host and move the exposed owner token into restricted storage before restarting. Before reconnecting clients, revoke any agent tokens the attacker may have created. Inspect activity, revisions and exports. [Recover from a trusted snapshot](deploy/README.md#backup-and-restore) if needed.
