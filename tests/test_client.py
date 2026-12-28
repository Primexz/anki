"""Client-only installation against an isolated full server, with no Anki env overrides."""

import json
import os
from pathlib import Path
import re
import stat
import subprocess
from types import SimpleNamespace
import unittest

from anki_lab import Instance, unused_port
from mcp_stdio import Mcp


class ClientTests(unittest.TestCase):
    def setUp(self):
        self.server = Instance().__enter__()
        self.addCleanup(self.server.close)
        self.home = self.server.root / ".anki-client"
        self.client = SimpleNamespace(
            binary=Path(os.environ.get("ANKI_CLIENT_BIN", self.server.binary.with_name("anki-client"))).resolve(),
            env={k: v for k, v in self.server.env.items() if not k.startswith("ANKI_")},
            work=self.server.work,
        )
        self.token = json.loads(self.server.cli("token", "create", "workstation").stdout)["token"]

    def cli(self, *args, stdin="", success=True):
        result = subprocess.run(
            [self.client.binary, *args], input=stdin, capture_output=True, text=True,
            env=self.client.env, cwd=self.client.work, timeout=15,
        )
        if stdin and stdin in result.stdout + result.stderr:
            self.fail("client printed a credential")
        self.assertEqual(result.returncode == 0, success, result.stderr)
        if success:
            return json.loads(result.stdout)
        return result.stderr

    def test_agent_workflow(self):
        self.assertIn("agent.token", self.cli("project", "list", success=False))
        self.cli("connect", self.server.url, "--token-stdin", stdin=self.token)
        self.assertEqual(stat.S_IMODE(self.home.stat().st_mode), 0o700)
        for file in ("config.toml", "agent.token"):
            self.assertEqual(stat.S_IMODE((self.home / file).stat().st_mode), 0o600)
        self.assertFalse((self.home / "owner.token").exists())
        self.assertFalse((self.home / "data").exists())
        self.assertEqual(self.cli("project", "list"), {"projects": []})
        self.assertTrue(self.cli("doctor")["server"]["actor"].startswith("agent:"))
        self.cli("project", "init", "Sample")
        self.cli("remember", "Walnut storage is durable.")
        self.assertTrue(self.cli("search", "Walnut")["results"])
        self.cli("hooks", "install", "codex")
        self.assertTrue(self.cli("hooks", "doctor")["agent_connected"])
        mcp = Mcp(self.client)
        self.addCleanup(mcp.close)
        mcp.initialize()
        self.assertTrue(mcp.call("anki_search", {"query": "Walnut"})["results"])
        prompt = json.dumps({"hook_event_name": "UserPromptSubmit", "cwd": str(self.server.work),
                             "session_id": "sample", "turn_id": "one", "prompt": "Review storage"})
        output = self.cli("hooks", "run", "codex", "--capture", stdin=prompt)
        context = output["hookSpecificOutput"]["additionalContext"]
        review = re.search(r"review_id=([0-9a-f-]{36})", context)
        self.assertIsNotNone(review)
        receipt = mcp.call("anki_capture", {"review_id": review[1], "memories": [
            {"kind": "decision", "title": "Storage", "content": "Store data in SQLite."}
        ]})
        self.assertEqual(receipt["saved"], 1)
        self.assertEqual(self.server.owner, (self.server.home / "owner.token").read_text().strip())
        self.assertFalse((self.server.home / "agent.token").exists())

    def test_reconnect(self):
        self.home.mkdir(mode=0o700)
        config = self.home / "config.toml"
        config.write_text(f'[client]\nurl = "{self.server.url}"\n[hooks]\nprompt_budget = 432\n')
        key = self.home / "agent.token"
        key.write_text(self.token)
        key.chmod(0o600)
        self.assertEqual(self.cli("doctor")["budgets"]["hooks"]["prompt_budget"], 432)
        before = config.read_bytes(), key.read_bytes()
        for url, token in (
            (self.server.url, self.server.owner),
            (self.server.url, "anki_agent_bad"),
            ("http://example.org", self.token),
            (self.server.url + "/api/1.0", self.token),
            (f"http://127.0.0.1:{unused_port()}", self.token),
        ):
            self.cli("connect", url, "--token-stdin", stdin=token, success=False)
            self.assertTrue(before == (config.read_bytes(), key.read_bytes()))
        replacement = json.loads(self.server.cli("token", "create", "second").stdout)
        self.cli("connect", self.server.url, "--token-stdin", stdin=replacement["token"])
        self.assertEqual(self.cli("doctor")["budgets"]["hooks"]["prompt_budget"], 432)
        self.assertEqual(self.cli("status")["actor"], "agent:" + replacement["id"])

    def test_no_owner_commands_or_fallback(self):
        self.home.mkdir(mode=0o700)
        (self.home / "config.toml").write_text(f'[client]\nurl = "{self.server.url}"\n')
        owner = self.home / "owner.token"
        owner.write_text(self.server.owner)
        owner.chmod(0o600)
        self.assertIn("agent.token", self.cli("status", success=False))
        self.assertIn("owner token", self.cli("connect", self.server.url, "--token-stdin",
                                              stdin=self.token, success=False))
        self.client.env["ANKI_TOKEN"] = self.server.owner
        self.assertIn("agent token", self.cli("status", success=False))
        self.client.env["ANKI_TOKEN"] = self.token
        self.assertTrue(self.cli("status")["actor"].startswith("agent:"))
        for command in ("init", "serve", "backup", "token", "maintenance", "embeddings",
                        "import", "export", "reindex"):
            self.assertIn("unrecognized subcommand", self.cli(command, "--help", success=False))
