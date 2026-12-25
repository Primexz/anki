# Changelog

## 1.0.0 — Unreleased

- Search project and shared memories from the CLI, web UI or MCP. Local embeddings are optional.
- Codex and Claude Code hooks recall notes and check automatic capture.
- Server-side model review is off by default. Rejected proposals apply no changes and defer the affected group for 24 hours.

**Upgrading?** Back up first. Update the server and clients, refresh hooks and restart agents. Remove retired `anki_maintain` permissions. Legacy `full` now means capture only. Reissue agent credentials after restoring a backup.
