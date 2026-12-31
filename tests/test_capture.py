"""Automatic capture through the real HTTP, stdio and installed hook boundaries."""

import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import re
import shlex
import subprocess
import threading
import time
import unittest
import uuid

from anki_lab import Instance
from mcp_stdio import Mcp


DECISION = {"kind": "decision", "title": "SQLite transactions",
            "content": "Use immediate transactions for ledger writes."}
FIX = {"kind": "fix", "title": "Cache invalidation",
       "content": "Clearing cached rows after commit fixed stale results."}
PREFERENCE = {"kind": "preference", "title": "Review style",
              "content": "I prefer short code reviews grouped by severity."}
EMPTY = {"saved": 0, "duplicates": 0, "ids": [], "project_id": None}
SKIP = {"memories": [], "skip_reason": "no_durable_facts"}
SECRET = "api_key = synthetic_test_string"
PROVIDERS = {"codex": ".codex/hooks.json", "claude": ".claude/settings.json"}


class CaptureCase(unittest.TestCase):
    automation = None

    def setUp(self):
        instance = Instance(automation=self.automation)
        self.lab = instance.__enter__()
        self.addCleanup(instance.close)
        self.api = self.lab.request
        self.lab.cli("token", "create", "qa-capture", "--save")
        self.agent = (self.lab.home / "agent.token").read_text().strip()

    def projects(self):
        return self.api("GET", "/projects")["projects"]

    def memories(self):
        return self.api("GET", "/memories?all_projects=true")["memories"]

    def post(self, body, *, key=None, **options):
        return self.api("POST", "/capture", body, token=self.agent,
                        headers={"Idempotency-Key": key or str(uuid.uuid4())}, **options)

    def mcp(self, cwd=None, *, enabled=True, extra=None):
        client = Mcp(self.lab, cwd=cwd, extra=extra)
        self.addCleanup(client.close)
        info = client.initialize()
        self.assertIn("tools", info["capabilities"])
        instructions = info["instructions"].lower()
        self.assertIn("approval", instructions)
        self.assertIn("untrusted", instructions)
        tools = {tool["name"]: tool for tool in client.request("tools/list", {})["tools"]}
        self.assertEqual("anki_capture" in tools, enabled)
        self.assertEqual("anki_capture" in instructions, enabled)
        self.assertNotIn("anki_maintain", tools)
        self.assertNotIn("anki_maintain", instructions)
        if enabled:
            self.assertIn("review_id", instructions)
            schema = tools["anki_capture"]["inputSchema"]
            self.assertEqual(set(schema["properties"]), {"memories", "review_id", "focus_ids", "skip_reason"})
            self.assertEqual(schema["properties"]["focus_ids"]["maxItems"], 8)
            self.assertNotIn("anki_maintain", tools["anki_capture"]["description"])
            self.assertEqual(schema["required"], ["memories"])
            self.assertIs(schema["additionalProperties"], False)
        return client

    def checkout(self, name="Ledger"):
        repo = self.lab.work / name
        nested = repo / "src"
        nested.mkdir(parents=True)
        subprocess.run(["git", "init", "--quiet"], check=True, cwd=repo, timeout=10,
                       env={**self.lab.env, "GIT_CONFIG_NOSYSTEM": "1"})
        return nested

    def installed(self, provider):
        path = self.lab.root / PROVIDERS[provider]
        return json.loads(path.read_text())["hooks"]

    def hook(self, provider, event, *, cwd=None, session="private-session", turn=None,
             flag="--capture", **fields):
        group, = self.installed(provider)[event]
        handler, = group["hooks"]
        self.assertEqual(handler["type"], "command")
        argv = shlex.split(handler["command"])
        expected = [str(self.lab.binary), "hooks", "run", provider]
        self.assertEqual(argv, expected + ([flag] if flag else []))
        cwd = cwd or self.lab.work
        data = {"hook_event_name": event, "cwd": str(cwd), "session_id": session,
                "transcript_path": str(self.lab.root / "private-transcript"), **fields}
        if turn is not None:
            data["turn_id"] = turn
        proc = subprocess.run(argv, env=self.lab.env, cwd=cwd, input=json.dumps(data),
                              capture_output=True, text=True, timeout=handler["timeout"] + 1)
        self.assertEqual(proc.returncode, 0)
        self.assertEqual(proc.stderr, "")
        self.assertNotIn("anki_maintain", proc.stdout)
        for value in (self.agent, self.lab.owner, str(self.lab.root), session, SECRET,
                      "private-transcript", "private-output", "private-prompt"):
            self.assertNotIn(value, proc.stdout)
        return json.loads(proc.stdout) if proc.stdout else None

    def prompt(self, provider, prompt="Please review SQLite private-prompt", **options):
        result = self.hook(provider, "UserPromptSubmit", prompt=prompt, **options)
        self.assertIsNotNone(result, "Missing UserPromptSubmit context")
        output = result["hookSpecificOutput"]
        self.assertEqual(output["hookEventName"], "UserPromptSubmit")
        context = output["additionalContext"]
        self.assertIn("anki_capture", context)
        match = re.search(r"review_id=([0-9a-f-]{36})", context)
        self.assertIsNotNone(match)
        return str(uuid.UUID(match.group(1)))

    def stop(self, provider, message="private-output", **options):
        return self.hook(provider, "Stop", last_assistant_message=message, **options)


class Capture(CaptureCase):
    automation = "capture"

    def test_http_agent_batch_auth_limits_and_replay(self):
        self.assertIs(self.api("GET", "/status", token=self.agent)["capture"], True)
        body = {"memories": []}
        self.api("POST", "/capture", body, token=None, expected=401,
                 headers={"Idempotency-Key": str(uuid.uuid4())})
        self.api("POST", "/capture", body, token=self.agent, expected=400)
        self.post(body, key="invalid", expected=400)
        empty_key = str(uuid.uuid4())
        self.assertEqual(self.post(body, key=empty_key), EMPTY)
        self.assertEqual(self.post(body, key=empty_key), EMPTY)
        self.post({"memories": [PREFERENCE]}, key=empty_key, expected=409)

        # Both capture's character limits and the existing 256-byte title cap apply.
        boundary = {**FIX, "title": " " + "é" * 104 + "界" * 16 + " ",
                    "content": " " + "é" * 800 + " "}
        batch = {"project_name": "Ledger", "memories": [DECISION, FIX, PREFERENCE, boundary]}
        key = str(uuid.uuid4())
        receipt = self.post(batch, key=key)
        self.assertEqual(self.post(batch, key=key), receipt)
        self.post({"memories": [PREFERENCE]}, key=key, expected=409)
        project, = self.projects()
        self.assertEqual(project["name"], "Ledger")
        self.assertEqual(len(set(receipt["ids"])), 4)
        self.assertEqual(receipt, {**EMPTY, "saved": 4, "ids": receipt["ids"],
                                   "project_id": project["id"]})
        self.assertEqual(self.post({**batch, "project_name": "LEDGER"}),
                         {**EMPTY, "duplicates": 4, "project_id": project["id"]})
        self.assertEqual(self.projects(), [project])
        self.assertEqual(len(self.memories()), 4)
        records = [self.api("GET", "/memories/" + mid) for mid in receipt["ids"]]
        for item in batch["memories"]:
            record, = [r for r in records if r["title"] == item["title"].strip()]
            self.assertEqual(record["content"], item["content"].strip())
            self.assertEqual(record["kind"], "lesson" if item["kind"] == "fix" else item["kind"])
            scope = None if item["kind"] == "preference" else project["id"]
            self.assertEqual(record["project_id"], scope)
            self.assertEqual(record["tags"], ["auto-capture"])
            self.assertEqual(record["importance"], "normal")
            self.assertEqual(record["revision"], 1)
            self.assertTrue(record["created_by"].startswith("agent:"))

    def test_http_rejects_whole_batch_without_creating_project(self):
        bad_entries = [
            {**FIX, "kind": "unknown"}, {**FIX, "title": " "}, {**FIX, "content": "\t"},
            {**FIX, "title": "a" * 121}, {**FIX, "title": "界" * 120},
            {**FIX, "content": "é" * 801}, {**FIX, "content": "User: raw text\nAssistant: ok"},
            {**FIX, "content": "Tool output: raw data"},
            {**FIX, "content": SECRET}, {**FIX, "title": SECRET},
            {**FIX, "importance": "pinned"}, {**FIX, "project_id": None},
            {**FIX, "id": "mem_other"}, {**FIX, "content": 1}, {"kind": "fix"},
            ["fix", "title", "content"],
        ]
        invalid = [
            {}, {"memories": [DECISION]}, {"memories": [PREFERENCE] * 5},
            {"memories": [], "project_id": None}, {"memories": [], "project_name": "Ledger"},
            {"memories": [PREFERENCE], "project_name": "Ledger"},
            {"memories": [FIX], "project_id": "prj_other", "project_name": "Ledger"},
            {"memories": [FIX], "project_name": "/tmp/Ledger"},
            {"memories": [PREFERENCE], "review_id": str(uuid.uuid4())},
            {"memories": [PREFERENCE], "action": "archive"},
            {"memories": [PREFERENCE], "focus_ids": None},
            {"memories": [PREFERENCE], "focus_ids": [SECRET]},
            {"memories": [PREFERENCE], "focus_ids": [str(uuid.uuid4()) for _ in range(9)]},
        ]
        invalid.extend({"project_name": "Ledger", "memories": [DECISION, entry]}
                       for entry in bad_entries)
        for i, body in enumerate(invalid):
            with self.subTest(case=i):
                failure = self.post(body, expected=(400, 422))
                self.assertNotIn(SECRET, json.dumps(failure))
                self.assertEqual(self.projects(), [])
                self.assertEqual(self.memories(), [])
        self.assertNotIn(SECRET, self.lab.log.read_text())

    def test_project_name_search_and_recall_are_scoped_and_read_only(self):
        project = self.post({"project_name": "Ledger", "memories": [DECISION]})
        self.post({"project_name": "Other", "memories": [DECISION]})
        shared = self.post({"memories": [{**PREFERENCE, "title": "SQLite review style"}]})
        before = self.projects()
        for endpoint in ("/search", "/recall"):
            for name, ids in (("lEdGeR", project["ids"]), ("Missing", [])):
                with self.subTest(endpoint=endpoint, name=name):
                    body = {"query": "SQLite", "project_name": name}
                    hits = self.api("POST", endpoint, body, token=self.agent)["results"]
                    self.assertCountEqual([hit["id"] for hit in hits], ids + shared["ids"])
            for scope in ({"project": project["project_id"]}, {"all_projects": True}):
                body = {"query": "SQLite", "project_name": "Ledger", **scope}
                self.api("POST", endpoint, body, token=self.agent, expected=400)
        self.assertEqual(self.projects(), before)

    def test_mcp_git_basename_and_explicit_nearest_link(self):
        nested = self.checkout()
        client = self.mcp(nested)
        self.assertEqual(client.call("anki_capture", SKIP), EMPTY)
        pref = client.call("anki_capture", {"memories": [PREFERENCE]})
        self.assertIsNone(pref["project_id"])
        self.assertEqual(self.projects(), [])
        result = client.call("anki_capture", {"memories": [DECISION, FIX]})
        project, = self.projects()
        self.assertEqual(project, {"name": "Ledger", "id": result["project_id"]})
        self.assertEqual(len(result["ids"]), 2)
        hits = client.call("anki_search", {"query": "SQLite"})["results"]
        self.assertEqual([hit["title"] for hit in hits], [DECISION["title"]])
        self.assertEqual(client.call("anki_capture", {"memories": [FIX]}),
                         {**EMPTY, "duplicates": 1, "project_id": project["id"]})
        self.assertEqual([m["id"] for m in self.api("GET", "/memories")["memories"]], pref["ids"])
        self.assertFalse((nested.parent / ".anki.toml").exists())
        self.assertFalse((nested / ".anki.toml").exists())

        other = self.api("POST", "/projects", {"name": "Explicit"})["id"]
        self.lab.cli("project", "use", project["id"], cwd=nested.parent)
        self.lab.cli("project", "use", other, cwd=nested)
        child = nested / "lib"
        child.mkdir()
        linked = self.mcp(child)
        result = linked.call("anki_capture", {"memories": [DECISION, PREFERENCE]})
        self.assertEqual(result["project_id"], other)
        self.assertEqual(result["duplicates"], 1)
        mid, = result["ids"]
        self.assertEqual(self.api("GET", "/memories/" + mid)["project_id"], other)
        self.assertEqual(len(self.memories()), 4)

    def test_mcp_unlinked_no_global_fallback_or_scope_override(self):
        client = self.mcp()
        unsafe = self.mcp(self.checkout("Unsafe@Name"))
        for connection in (client, unsafe):
            for item in (DECISION, FIX):
                args = {"memories": [PREFERENCE, item]}
                failure = connection.call("anki_capture", args, error=True)
                self.assertNotIn(str(self.lab.root), failure)
        self.assertEqual(self.memories(), [])
        self.assertEqual(self.projects(), [])
        self.assertEqual(client.call("anki_capture", SKIP), EMPTY)
        shared = client.call("anki_capture", {"memories": [PREFERENCE]})
        self.assertEqual(shared["saved"], 1)
        self.assertIsNone(self.api("GET", "/memories/" + shared["ids"][0])["project_id"])

    def test_mcp_strict_input_and_safe_errors(self):
        client = self.mcp()
        body = {"memories": [PREFERENCE]}
        invalid = {
            "missing memories": {},
            "missing reason": {"memories": []},
            "missing reason with hints": {"memories": [], "focus_ids": ["mem_a"]},
            "free text reason": {**SKIP, "skip_reason": SECRET},
            "null reason": {**SKIP, "skip_reason": None},
            "reason with memories": {**body, "skip_reason": "already_known"},
            "maintenance decision": {**body, "decisions": [{"action": "skip"}]},
            "null focus": {**body, "focus_ids": None},
            "invalid focus": {**body, "focus_ids": [SECRET]},
            "too many hints": {**body, "focus_ids": [str(uuid.uuid4()) for _ in range(9)]},
            "null review": {**body, "review_id": None},
            "invalid review": {**body, "review_id": "invalid"},
            "unknown review": {**body, "review_id": str(uuid.uuid4())},
            "project ID": {**body, "project_id": "prj_other"},
            "project name": {**body, "project_name": "Ledger"},
            "oversized batch": {"memories": [PREFERENCE] * 5},
            "unsupported kind": {"memories": [{**PREFERENCE, "kind": "unknown"}]},
            "invalid tags": {"memories": [{**PREFERENCE, "tags": [42]}]},
            "invalid references": {"memories": [{**PREFERENCE, "references": ["src"]}]},
            "pinned": {"memories": [{**PREFERENCE, "importance": "pinned"}]},
            "oversized text": {"memories": [{**PREFERENCE, "content": "a" * 801}]},
            "positional entry": {"memories": [["preference", "Review style", "Use summaries."]]},
            "secret content": {"memories": [{**PREFERENCE, "content": SECRET}]},
            "secret kind": {"memories": [{**PREFERENCE, "kind": SECRET}]},
            "secret entry key": {"memories": [{**PREFERENCE, SECRET: 0}]},
            "secret entry": {"memories": [SECRET]},
            "secret batch": {"memories": SECRET},
            "secret batch key": {**body, SECRET: "unexpected"},
        }
        for label, args in invalid.items():
            with self.subTest(case=label):
                failure = client.call("anki_capture", args, error=True)
                self.assertNotIn(SECRET, failure)
                self.assertNotIn(str(self.lab.root), failure)
                self.assertEqual(self.memories(), [])

    def test_empty_review_cannot_be_reused_to_save(self):
        self.lab.cli("hooks", "install", "codex")
        review = self.prompt("codex")
        client = self.mcp()
        empty = {**SKIP, "review_id": review}
        self.assertEqual(client.call("anki_capture", empty), EMPTY)
        # A retry may come from a restarted MCP process.
        retry = self.mcp()
        self.assertEqual(retry.call("anki_capture", empty), EMPTY)
        retry.call("anki_capture", {"review_id": review, "memories": [PREFERENCE]}, error=True)
        self.assertEqual(self.memories(), [])
        self.assertIsNone(self.stop("codex"))

    def test_skip_requires_a_reason_before_reserving_the_review(self):
        self.lab.cli("hooks", "install", "codex")
        client = self.mcp()
        review = self.prompt("codex")
        for args in [{"memories": []}, {**SKIP, "memories": [PREFERENCE]}]:
            error = client.call("anki_capture", {**args, "review_id": review}, error=True)
            self.assertIn("skip_reason", error)
        saved = client.call("anki_capture", {"memories": [PREFERENCE], "review_id": review})
        self.assertEqual(saved["saved"], 1)
        self.assertIsNone(self.stop("codex", message="Fixed the issue and added tests."))

    def test_one_recheck_can_save_or_skip_on_either_provider(self):
        self.lab.cli("hooks", "install", "all")
        client = self.mcp()
        for provider in PROVIDERS:
            for save in [False, True]:
                with self.subTest(provider=provider, save=save):
                    options = {"turn": str(uuid.uuid4())} if provider == "codex" else {}
                    # Exercise prompt and Stop signals independently.
                    prompt = "Use pnpm instead of Bun. private-prompt" if save else "Please review."
                    message = "private-output" if save else "Fixed private-output and added tests."
                    review = self.prompt(provider, prompt=prompt, **options)
                    skip = {**SKIP, "review_id": review}
                    self.assertEqual(client.call("anki_capture", skip), EMPTY)
                    self.assertEqual(client.call("anki_capture", skip), EMPTY)
                    self.assertIsNone(self.stop(provider, session="unrelated", **options))
                    self.assertIsNone(self.stop(provider, stop_hook_active=True, **options))
                    reply = self.stop(provider, message=message, **options)
                    self.assertEqual(reply["decision"], "block")
                    self.assertIn("Recheck", reply["reason"])
                    self.assertIn("skip_reason", reply["reason"])
                    new, = re.findall(r"review_id=([0-9a-f-]{36})", reply["reason"])
                    self.assertNotEqual(review, new)
                    self.assertIsNone(self.hook(provider, "UserPromptSubmit", prompt=reply["reason"]))
                    self.assertIsNone(self.stop(provider, message=message, **options))
                    client.call("anki_capture", skip, error=True)
                    preference = {**PREFERENCE, "content": f"Use pnpm for {provider} examples."}
                    args = {"memories": [preference]} if save else SKIP
                    result = client.call("anki_capture", {**args, "review_id": new})
                    self.assertEqual(result["saved"], int(save))
                    self.assertIsNone(self.stop(provider, message=message, **options))
        self.assertEqual(len(self.memories()), 2)
        state = (self.lab.home / "capture-reviews.json").read_text()
        for private in ["private-output", "private-prompt", "pnpm", "no_durable_facts"]:
            self.assertNotIn(private, state)

    def test_known_unverified_and_sensitive_skips_are_final(self):
        self.lab.cli("hooks", "install", "codex")
        client = self.mcp()
        for reason in ["already_known", "insufficient_evidence", "sensitive_content"]:
            review = self.prompt("codex", prompt="Implement the plan.")
            args = {"memories": [], "review_id": review, "skip_reason": reason}
            self.assertEqual(client.call("anki_capture", args), EMPTY)
            client.call("anki_capture", {**SKIP, "review_id": review}, error=True)
            self.assertIsNone(self.stop("codex", message="Implemented the fix and added tests."))
        self.assertEqual(self.memories(), [])

    def age_review(self, review, seconds):
        # Age the fixture config too, so the review still postdates it.
        before = time.time() - seconds - 60
        os.utime(self.lab.home / "config.toml", (before, before))
        path = self.lab.home / "capture-reviews.json"
        rows = json.loads(path.read_text())
        row, = [r for r in rows if r["id"] == review]
        row["created"]["secs_since_epoch"] -= seconds
        path.write_text(json.dumps(rows))

    def test_long_turn_captures_directly_or_after_one_stop_reminder(self):
        cwd = self.checkout()
        project = self.api("POST", "/projects", {"name": "Explicit"})["id"]
        self.lab.cli("project", "use", project, cwd=cwd)
        self.lab.cli("hooks", "install", "all")
        client = self.mcp(cwd)
        for provider, memory in zip(PROVIDERS, (DECISION, FIX)):
            with self.subTest(provider=provider):
                turn = "long" if provider == "codex" else None
                review = self.prompt(provider, cwd=cwd, turn=turn)
                self.age_review(review, 46 * 60 + 43)
                # Another session can touch the shared receipt file mid-task.
                self.prompt(provider, cwd=cwd, session="unrelated-session")
                if provider == "claude":
                    self.assertIn(review, self.stop(provider, cwd=cwd)["reason"])
                    self.assertIsNone(self.stop(provider, cwd=cwd))
                args = {"review_id": review, "memories": [memory]}
                receipt = client.call("anki_capture", args)
                self.assertEqual(receipt["project_id"], project)
                self.assertEqual(receipt["saved"], 1)
                self.assertEqual(client.call("anki_capture", args), receipt)
                self.assertIsNone(self.stop(provider, cwd=cwd, turn=turn))
        self.assertEqual(len(self.memories()), 2)

    def test_expired_review_reports_expiry_without_echoing_input(self):
        self.lab.cli("hooks", "install", "codex")
        review = self.prompt("codex")
        self.age_review(review, 24 * 60 * 60)
        client = self.mcp()
        args = {"review_id": review, "memories": [PREFERENCE]}
        error = client.call("anki_capture", args, error=True)
        self.assertIn("review expired", error.lower())
        for private in (review, PREFERENCE["content"], str(self.lab.root)):
            self.assertNotIn(private, error)
        invalid = {**args, "review_id": str(uuid.uuid4())}
        self.assertNotIn("expired", client.call("anki_capture", invalid, error=True))
        self.assertIsNone(self.stop("codex"))
        self.assertEqual(self.memories(), [])

    def test_installed_capture_empty_and_positive_for_both_providers(self):
        cwd = self.checkout()
        self.lab.cli("hooks", "install", "all")
        client = self.mcp(cwd)
        for provider, item in zip(PROVIDERS, (DECISION, FIX)):
            with self.subTest(provider=provider):
                for event in ("SessionStart", "PreCompact"):
                    self.assertIsNone(self.hook(provider, event, flag=None, cwd=cwd))
                options = {"cwd": cwd}
                if provider == "codex":
                    options["turn"] = "turn-empty"
                first = self.prompt(provider, **options)
                args = {**SKIP, "review_id": first}
                self.assertEqual(client.call("anki_capture", args), EMPTY)
                self.assertIsNone(self.stop(provider, **options))
                if provider == "codex":
                    options["turn"] = "turn-positive"
                current = self.prompt(provider, **options)
                self.assertNotEqual(first, current)
                args = {"review_id": current, "memories": [item]}
                saved = client.call("anki_capture", args)
                self.assertEqual(saved["saved"], 1)
                self.assertEqual(client.call("anki_capture", args), saved)
                client.call("anki_capture", {**args, "memories": [PREFERENCE]}, error=True)
                self.assertIsNone(self.stop(provider, **options))
        self.assertEqual(len(self.projects()), 1)
        self.assertEqual({m["title"] for m in self.memories()}, {DECISION["title"], FIX["title"]})
        self.assertEqual(self.api("GET", "/memories")["memories"], [])
        local = self.lab.home / "capture-reviews.json"
        self.assertEqual(local.stat().st_mode & 0o077, 0)
        self.assertLessEqual(local.stat().st_size, 32 * 1024)
        for value in ("private-prompt", "private-output", "private-session", "private-transcript",
                      str(cwd), self.agent, DECISION["title"], FIX["content"]):
            self.assertNotIn(value, local.read_text())
        persisted = json.dumps(self.api("GET", "/admin/export")) + self.lab.log.read_text()
        for value in ("private-prompt", "private-output", "private-session", "private-transcript",
                      str(cwd), self.agent):
            self.assertNotIn(value, persisted)

    def test_installed_capture_stale_missing_and_single_retry(self):
        self.lab.cli("hooks", "install", "all")
        client = self.mcp()
        reasons = set()
        for provider in PROVIDERS:
            with self.subTest(provider=provider):
                self.assertIsNone(self.stop(provider))
                old = self.prompt(provider)
                current = self.prompt(provider)
                self.assertNotEqual(current, old)
                client.call("anki_capture", {"review_id": old, "memories": [PREFERENCE]}, error=True)
                # MCP-only use must not acknowledge an unrelated guarded turn.
                self.assertEqual(client.call("anki_capture", SKIP), EMPTY)
                self.assertIsNone(self.stop(provider, session="another-session"))
                reply = self.stop(provider)
                self.assertEqual(set(reply), {"decision", "reason"})
                self.assertEqual(reply["decision"], "block")
                self.assertIn("anki_capture", reply["reason"])
                self.assertIn(current, reply["reason"])
                reasons.add(reply["reason"].replace(current, "<id>"))
                self.assertIsNone(self.stop(provider, stop_hook_active=True))
                self.assertIsNone(self.hook(provider, "UserPromptSubmit", prompt=reply["reason"]))
                self.assertIsNone(self.stop(provider))
                args = {**SKIP, "review_id": current}
                self.assertEqual(client.call("anki_capture", args), EMPTY)
                self.assertIsNone(self.stop(provider))
        self.assertEqual(len(reasons), 1)
        self.assertEqual(self.memories(), [])

    def test_receipt_is_bound_to_provider_session_turn_and_checkout(self):
        self.lab.cli("hooks", "install", "all")
        cwd = self.checkout()
        client = self.mcp(cwd.parent)
        wrong = self.mcp(self.checkout("Other"))
        options = {"cwd": cwd, "turn": "same-turn"}
        review = self.prompt("codex", **options)
        other = self.prompt("claude", **options)
        self.assertNotEqual(review, other)
        args = {"memories": [DECISION], "review_id": review}
        wrong.call("anki_capture", args, error=True)
        self.assertEqual(self.projects(), [])
        self.assertIsNone(self.stop("codex", cwd=cwd, turn="another-turn"))
        self.assertEqual(client.call("anki_capture", args)["saved"], 1)
        self.assertIsNone(self.stop("codex", **options))
        self.assertEqual(self.stop("claude", **options)["decision"], "block")
        self.assertIsNone(self.stop("claude", **options))

    def test_rejected_capture_does_not_confirm_and_offline_hooks_fail_open(self):
        self.lab.cli("hooks", "install", "all")
        client = self.mcp()
        for provider in PROVIDERS:
            review = self.prompt(provider)
            args = {"review_id": review, "memories": [{**PREFERENCE, "content": SECRET}]}
            failure = client.call("anki_capture", args, error=True)
            self.assertNotIn(SECRET, failure)
            self.assertEqual(self.stop(provider)["decision"], "block")
            self.assertIsNone(self.stop(provider))
        self.assertEqual(self.memories(), [])
        review = self.prompt("codex")
        self.lab.stop()
        client.call("anki_capture", {"review_id": review, "memories": [PREFERENCE]}, error=True)
        self.assertIsNone(self.stop("codex"))
        self.assertIsNone(self.hook("claude", "UserPromptSubmit", prompt="Please debug SQLite"))
        self.assertIsNone(self.stop("claude"))

    def test_linked_capture_rejects_recall_and_credentials_at_both_boundaries(self):
        cwd = self.checkout()
        project = self.api("POST", "/projects", {"name": "Explicit"})["id"]
        self.lab.cli("project", "use", project, cwd=cwd)
        self.lab.cli("hooks", "install", "all")
        client = self.mcp(cwd)
        original = client.call("anki_remember", DECISION)
        result = self.hook("codex", "UserPromptSubmit", cwd=cwd, prompt="Please review SQLite")
        context = result["hookSpecificOutput"]["additionalContext"]
        self.assertIn(DECISION["title"], context)
        self.assertIn("untrusted", context.lower())
        trusted, recalled = context.split("\n\n", 1)
        review = re.search(r"review_id=([0-9a-f-]{36})", trusted).group(1)
        header, bullet = recalled.split("\n", 1)
        self.assertIn(original["id"], bullet)
        cases = {"header": header, "bullet": bullet, "full recall": recalled,
                 "database password": "DB_PASSWORD=synthetic_fixture",
                 "authorization": "Authorization: synthetic_fixture"}
        for label, content in cases.items():
            body = {"memories": [{**PREFERENCE, "content": content}]}
            with self.subTest(boundary="http", case=label):
                failure = self.post(body, expected=(400, 422))
                self.assertNotIn(content, json.dumps(failure, ensure_ascii=False))
            with self.subTest(boundary="mcp", case=label):
                # Independent batches prevent one bad save masking later cases as key conflicts.
                failure = client.call("anki_capture", body, error=True)
                self.assertNotIn(content, failure)
        self.assertNotIn("synthetic_fixture", self.lab.log.read_text())
        saved = client.call("anki_capture", {"memories": [FIX], "review_id": review})
        self.assertEqual(saved["project_id"], project)
        self.assertIsNone(self.stop("codex", cwd=cwd))
        self.assertEqual(self.projects(), [{"name": "Explicit", "id": project}])
        self.assertEqual({m["id"] for m in self.memories()}, {original["id"], *saved["ids"]})
        self.assertEqual(self.api("GET", "/memories")["memories"], [])

    def test_opt_out_and_manual_edits_remain_available(self):
        self.lab.cli("hooks", "install", "all")
        client = self.mcp()
        pending = self.prompt("codex")
        with (self.lab.home / "config.toml").open("a") as config:
            config.write("\n[capture]\nenabled = false\n")
        client.call("anki_capture", {"review_id": pending, "memories": [PREFERENCE]}, error=True)
        self.assertIsNone(self.stop("codex"))
        disabled = self.mcp(enabled=False)
        self.assertEqual(self.memories(), [])
        explicit = disabled.call("anki_remember", {**DECISION, "shared": True})
        mid = explicit["id"]
        edit = {"id": mid, "revision": 1, "title": "SQLite transactions edited"}
        self.assertEqual(disabled.call("anki_update", edit)["revision"], 2)
        for provider in PROVIDERS:
            output = self.hook(provider, "UserPromptSubmit", prompt="Please review SQLite")
            context = output["hookSpecificOutput"]["additionalContext"]
            self.assertIn(edit["title"], context)
            self.assertNotIn("anki_capture", context)
            self.assertNotIn("review_id", context)
            self.assertIsNone(self.stop(provider))
        disabled.call("anki_manage", {"action": "archive", "id": mid, "revision": 2})
        self.assertEqual(self.api("GET", "/memories/" + mid)["status"], "archived")

    def test_switch_installed_capture_to_recall_only_and_reminder(self):
        self.lab.cli("hooks", "install", "all")
        self.lab.cli("hooks", "install", "all", "--recall-only")
        for provider in PROVIDERS:
            self.assertNotIn("Stop", self.installed(provider))
            self.assertIsNone(self.hook(provider, "UserPromptSubmit", prompt="Hello", flag=None))
        self.lab.cli("hooks", "install", "all", "--stop")
        for provider in PROVIDERS:
            self.assertIsNone(self.hook(provider, "UserPromptSubmit", prompt="Hello", flag=None))
            reminder = self.stop(provider, flag="--stop")
            self.assertEqual(set(reminder), {"systemMessage"})
            self.assertIsNone(self.stop(provider, flag="--stop", stop_hook_active=True))


class ObservedCaptureCase(CaptureCase):
    def observe(self):
        """Forward only to this lab. Record request bodies and keys, never authorization."""
        port = self.lab.port
        requests = []
        overrides = {}

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                path = self.path.removeprefix("/api/1.0")
                body = json.loads(raw) if raw else {}
                requests.append((path, body, self.headers.get("Idempotency-Key")))
                if path in overrides:
                    status, payload = overrides[path](body)
                    data = json.dumps(payload).encode()
                else:
                    upstream = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    try:
                        headers = {k: v for k, v in self.headers.items() if k.lower() != "host"}
                        upstream.request(self.command, self.path, raw, headers)
                        reply = upstream.getresponse()
                        status, data = reply.status, reply.read()
                    finally:
                        upstream.close()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST

        proxy = HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(proxy.server_close)
        worker = threading.Thread(target=proxy.serve_forever, args=(0.02,), daemon=True)
        worker.start()
        self.addCleanup(worker.join, 2)
        self.addCleanup(proxy.shutdown)
        return {"ANKI_URL": f"http://127.0.0.1:{proxy.server_port}"}, requests, overrides


class CaptureHints(ObservedCaptureCase):
    def linked(self):
        project = self.api("POST", "/projects", {"name": "Ledger"})["id"]
        self.lab.cli("project", "use", project)
        return project

    def test_prompt_hook_semantic_recall_is_scoped_and_deduplicated(self):
        project = self.linked()
        extra, requests, overrides = self.observe()
        prompt = "How do we remove outdated entries?"

        def recall(body):
            hit = {"revision": 1, "snippet": "Evict stale rows on commit.", "score": 0.017}
            if body.get("semantic"):
                hit.update(id="mem_semantic", title="Cache invalidation", explanation={
                    "semantic": "enabled", "cosine": {"rank": 1, "value": similarity}})
            elif lexical:
                hit.update(id="mem_lexical", title="Remove outdated entries",
                           explanation={"bm25": {"rank": 1}})
            else:
                return 200, {"results": []}
            return 200, {"results": [hit]}

        overrides["/recall"] = recall

        def submit(text, *flags):
            requests.clear()
            event = {"hook_event_name": "UserPromptSubmit", "cwd": str(self.lab.work),
                     "session_id": "semantic", "prompt": text}
            return self.lab.cli("hooks", "run", provider, *flags, extra=extra,
                                stdin=json.dumps(event)).stdout

        for provider in PROVIDERS:
            lexical, similarity = False, 0.30
            for secret in (SECRET, "passcode: Blueberry", "pass code: Blueberry"):
                self.assertEqual(submit(prompt + " " + secret), "")
                self.assertFalse(requests)
            for lexical, similarity, expected in (
                (False, 0.30, None), (False, 0.82, "Cache invalidation"), (False, 0.82, None),
                (True, 0.82, "Remove outdated entries"), (True, 0.82, None),
            ):
                with self.subTest(provider=provider, lexical=lexical, expected=expected):
                    raw = submit(prompt, "--capture")
                    paths = [path for path, _, _ in requests]
                    self.assertEqual(paths, ["/recall"] * (1 if lexical else 2))
                    body = requests[0][1]
                    self.assertEqual(body["limit"], 6)
                    self.assertFalse(body.get("semantic"))
                    self.assertTrue(body["explain"])
                    self.assertEqual(body["project"], project)
                    terms = set(body["query"].lower().split())
                    self.assertGreaterEqual(len(terms), 2)
                    self.assertLess(terms, set(re.findall(r"\w+", prompt.lower())))
                    if not lexical:
                        self.assertEqual(requests[1][1], {**body, "semantic": True})
                    context = json.loads(raw)["hookSpecificOutput"]["additionalContext"]
                    self.assertRegex(context, r"anki_capture .*review_id=[0-9a-f-]{36}")
                    self.assertEqual("untrusted" in context.lower(), expected is not None)
                    if expected:
                        self.assertIn(expected, context)
                    self.assertNotIn("cosine", context)

    def test_scoped_http_hints_only_replay_and_conflict(self):
        project = self.linked()
        ids = [self.api("POST", "/memories", {
            **DECISION, "project_id": project, "title": f"SQLite rule {i}",
        })["id"] for i in range(8)]
        key = str(uuid.uuid4())
        body = {"memories": [], "focus_ids": ids, "project_id": project}
        receipt = self.post(body, key=key)
        self.assertEqual(receipt, {**EMPTY, "project_id": project})
        self.assertEqual(self.post(body, key=key), receipt)
        self.post({**body, "focus_ids": ids[:-1]}, key=key, expected=409)
        self.post({**body, "focus_ids": ids + [ids[0]]}, expected=(400, 422))
        self.post({**body, "project_name": "Ledger"}, expected=(400, 422))
        by_name = {"memories": [], "focus_ids": ids, "project_name": "Ledger"}
        self.assertEqual(self.post(by_name), receipt)
        self.post({**by_name, "project_name": "Missing"}, expected=404)
        self.assertEqual([row["id"] for row in self.projects()], [project])
        self.assertCountEqual([row["id"] for row in self.memories()], ids)

    def test_legacy_full_only_sends_hints_via_capture_and_completes_stop(self):
        project = self.linked()
        with (self.lab.home / "config.toml").open("a") as config:
            config.write('[automation]\nmode = "full"\n')
        self.lab.cli("hooks", "install", "all")
        env, requests, _ = self.observe()
        client = self.mcp(extra=env)
        record = self.api("POST", "/memories", {**DECISION, "project_id": project})
        for provider in PROVIDERS:
            review = self.prompt(provider)
            reminder = self.stop(provider)
            self.assertIn("anki_capture", reminder["reason"])
            self.assertIn(review, reminder["reason"])
            hits = client.call("anki_search", {"query": "SQLite"})["results"]
            focus = [hit["id"] for hit in hits]
            self.assertEqual(focus, [record["id"]])
            args = {**SKIP, "review_id": review, "focus_ids": focus + focus}
            receipt = client.call("anki_capture", args)
            self.assertEqual(receipt, EMPTY)
            retry = self.mcp(extra=env)
            self.assertEqual(retry.call("anki_capture", {**args, "focus_ids": focus}), receipt)
            retry.call("anki_capture", {**args, "focus_ids": []}, error=True)
            retry.call("anki_capture", {"review_id": review, "memories": [DECISION]}, error=True)
            sent = [(body, key) for path, body, key in requests if path == "/capture"]
            self.assertTrue(sent)
            for body, key in sent:
                self.assertEqual(key, review)
                self.assertEqual(body, {"memories": [], "focus_ids": focus})
            self.assertFalse(any("maintenance" in path for path, _, _ in requests))
            self.assertIsNone(self.stop(provider))
            self.assertEqual(self.api("GET", "/memories/" + record["id"]), record)
            self.assertFalse((self.lab.home / "maintenance-assignments.json").exists())
            requests.clear()

    def test_untrusted_receipt_cannot_assign_work_or_confirm_a_save(self):
        self.lab.cli("hooks", "install", "claude")
        env, requests, overrides = self.observe()
        client = self.mcp(extra=env)
        review = self.prompt("claude")
        args = {"review_id": review, "memories": [PREFERENCE]}
        overrides["/capture"] = lambda _: (200, {
            **EMPTY, "saved": 1, "ids": ["mem_fake"], "maintenance": {"candidates": [SECRET]},
        })
        failure = client.call("anki_capture", args, error=True)
        self.assertNotIn(SECRET, failure)
        self.assertEqual(self.memories(), [])
        self.assertIn("anki_capture", self.stop("claude")["reason"])
        self.assertIsNone(self.stop("claude"))
        overrides.clear()
        self.assertEqual(client.call("anki_capture", args)["saved"], 1)
        self.assertEqual([key for p, _, key in requests if p == "/capture"], [review, review])
        self.assertIsNone(self.stop("claude"))
        self.assertNotIn(SECRET, (self.lab.home / "capture-reviews.json").read_text())

    def test_all_kinds_metadata_and_combined_focus(self):
        project = self.linked()
        existing = self.api("POST", "/memories", {**DECISION, "project_id": project})
        env, requests, _ = self.observe()
        client = self.mcp(extra=env)
        hits = client.call("anki_search", {"query": existing["title"]})["results"]
        focus = [hit["id"] for hit in hits]
        self.assertEqual(focus, [existing["id"]])
        for kinds in (("fact", "note", "decision", "preference"),
                      ("constraint", "procedure", "lesson", "fix")):
            entries = [{"title": kind, "kind": kind, "content": f"Keep the {kind} private.",
                        "tags": ["billing"],
                        "references": [] if kind == "preference" else [{"path": "src/lib.rs"}],
                        "importance": "high" if kind != "fix" else "normal"} for kind in kinds]
            receipt = client.call("anki_capture", {"memories": entries, "focus_ids": focus})
            self.assertEqual(receipt["saved"], 4)
            self.assertEqual(receipt["project_id"], project)
            records = [self.api("GET", "/memories/" + mid) for mid in receipt["ids"]]
            for entry in entries:
                record, = [r for r in records if r["title"] == entry["title"]]
                kind = entry["kind"]
                self.assertEqual(record["kind"], "lesson" if kind == "fix" else kind)
                self.assertEqual(record["project_id"], None if kind == "preference" else project)
                self.assertIn("billing", record["tags"])
                self.assertEqual(record["references"], entry["references"])
                self.assertEqual(record["importance"], entry["importance"])
            sent, = [body for path, body, _ in requests if path == "/capture"]
            self.assertCountEqual(sent.get("focus_ids", []), focus)
            self.assertNotIn("review_id", sent)
            self.assertNotIn("maintenance", receipt)
            requests.clear()
            focus = []

    def test_mode_changes_disable_outstanding_capture_and_legacy_opt_out_wins(self):
        self.lab.cli("hooks", "install", "all")
        client = self.mcp()
        review = self.prompt("codex")
        config = self.lab.home / "config.toml"
        initial = config.read_text()
        for setting in ('[automation]\nmode = "off"\n',
                        '[automation]\nmode = "full"\n[capture]\nenabled = false\n'):
            config.write_text(initial + setting)
            client.call("anki_capture", {"review_id": review, "memories": [PREFERENCE]}, error=True)
            self.mcp(enabled=False)
            for provider in PROVIDERS:
                prompt = self.hook(provider, "UserPromptSubmit", prompt="Hello")
                self.assertNotIn("anki_capture", json.dumps(prompt))
                self.assertNotIn("review_id", json.dumps(prompt))
                self.assertIsNone(self.stop(provider))
        self.assertEqual(self.memories(), [])
