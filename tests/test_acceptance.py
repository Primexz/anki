"""End-to-end tests. Run with python3 -B -m unittest discover -s tests -v."""

from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from contextlib import closing
import http.client
import json
import sqlite3
import stat
import unittest
from urllib.parse import urlencode
import uuid

from anki_lab import Instance, binary
from mcp_stdio import Mcp


def draft(title, **changes):
    return {
        "title": title, "summary": "Build pipeline constraints",
        "content": "Use a separate workspace for each build.",
        "kind": "decision", "importance": "normal", "tags": ["build"],
        "references": [], "project_id": None, **changes,
    }


def ids(items):
    return {item["id"] for item in items}


class BlackBox(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        binary()

    def setUp(self):
        instance = Instance()
        self.lab = instance.__enter__()
        self.addCleanup(instance.close)
        self.api = self.lab.request

    def remember(self, title, **changes):
        return self.api("POST", "/memories", draft(title, **changes))

    def project(self, name):
        return self.api("POST", "/projects", {"name": name})["id"]

    def agent(self):
        return self.api("POST", "/admin/credentials", {"name": "qa-agent"})

    def test_owner_auth_and_session_logout(self):
        for token in (None, "invalid"):
            self.api("GET", "/projects", token=token, expected=401)
        self.api("GET", "/status")
        origin = {"Origin": self.lab.url}
        self.api("POST", "/session", {"token": "invalid"}, headers=origin,
                 token=None, expected=401)
        self.api("POST", "/session", {"token": self.lab.owner},
                 headers=origin, token=None)
        cookie = self.lab.headers["Set-Cookie"]
        self.assertIn("httponly", cookie.lower())
        self.assertIn("samesite=strict", cookie.lower())
        session = {"Cookie": cookie.split(";")[0]}
        self.api("GET", "/projects", headers=session, token=None)
        self.api("POST", "/projects", {"name": "cross-origin"}, token=None,
                 headers={**session, "Origin": "https://example.invalid"}, expected=403)
        self.api("POST", "/projects", {"name": "allowed"}, token=None,
                 headers={**session, **origin})
        self.assertEqual(len(self.api("GET", "/projects")["projects"]), 1)
        self.api("DELETE", "/session", headers={**session, **origin}, token=None)
        self.api("GET", "/projects", headers=session, token=None, expected=401)

    def test_agent_permissions_and_revocation(self):
        agent = self.agent()
        token = agent["token"]
        listing = self.api("GET", "/admin/credentials")["credentials"]
        self.assertIn(agent["id"], ids(listing))
        self.assertNotIn(token, json.dumps(listing))
        created = self.api("POST", "/memories", draft("Agent record"), token=token)
        path = "/memories/" + created["id"]
        self.assertEqual(self.api("GET", path, token=token)["id"], created["id"])
        self.assertNotEqual(created["created_by"], "owner")
        for method, route, body in (
            ("GET", "/admin/credentials", None),
            ("POST", "/admin/credentials", {"name": "another"}),
            ("GET", "/admin/export", None),
            ("POST", "/admin/backup", {"action": "create"}),
            ("POST", "/admin/reindex", {}),
        ):
            with self.subTest(route=route, method=method):
                self.api(method, route, body, token=token, expected=403)
        self.api("POST", "/session", {"token": token}, token=None,
                 headers={"Origin": self.lab.url}, expected=401)
        self.api("DELETE", "/admin/credentials/" + agent["id"])
        self.api("GET", path, token=token, expected=401)
        self.assertEqual(self.api("GET", path)["title"], "Agent record")

    def test_edit_archive_restore_and_history(self):
        original = self.remember("Pipeline", content="Original quasarbuild ✓",
                                 references=[{"path": "src/build.rs", "symbol": "run"}])
        path = "/memories/" + original["id"]
        self.assertEqual(self.api("GET", path), original)
        self.assertEqual(original["revision"], 1)
        for field in ("created_at", "updated_at", "created_by", "updated_by"):
            self.assertTrue(original[field])
        edited = self.api("PATCH", path, {"content": "Revised novaqueue"},
                          revision=original["revision"])
        self.assertEqual(edited["references"], original["references"])
        self.assertEqual(edited["content"], "Revised novaqueue")
        self.assertEqual(edited["revision"], 2)
        archived = self.api("POST", path + "/archive", {}, revision=2)
        self.assertEqual(archived["status"], "archived")
        self.assertEqual(self.api("GET", "/memories?status=active")["memories"], [])
        self.assertEqual(ids(self.api("GET", "/memories?status=archived")["memories"]),
                         {original["id"]})
        self.assertEqual(self.api("POST", "/search", {"query": "novaqueue"})["results"], [])
        active = self.api("POST", path + "/restore", {}, revision=archived["revision"])
        self.assertEqual(active["status"], "active")
        self.assertEqual(active["content"], edited["content"])
        restored = self.api("POST", path + "/restore", {"revision": 1},
                            revision=active["revision"])
        self.assertEqual(restored["revision"], 5)
        self.assertEqual(restored["content"], original["content"])
        self.assertEqual(ids(self.api("POST", "/search", {"query": "quasarbuild"})["results"]),
                         {original["id"]})
        revisions = self.api("GET", path + "/revisions")["revisions"]
        self.assertEqual(sorted(revisions, key=lambda m: m["revision"]),
                         [original, edited, archived, active, restored])
        events = self.api("GET", "/activity")["events"]
        self.assertTrue(events)
        self.assertNotIn("quasarbuild", json.dumps(events))

    def test_create_idempotency_and_stale_mutations(self):
        key = str(uuid.uuid4())
        body = draft("Retryable")
        created = self.api("POST", "/memories", body, key=key)
        replay = self.api("POST", "/memories", body, key=key)
        self.assertEqual(replay, created)
        self.api("POST", "/memories", draft("Different"), key=key, expected=409)
        self.assertEqual(len(self.api("GET", "/memories")["memories"]), 1)
        path = "/memories/" + created["id"]
        current = self.api("PATCH", path, {"title": "Latest"}, revision=1)
        self.api("PATCH", path, {"title": "Missing"}, expected=428)
        self.api("PATCH", path, {"title": "Stale"}, revision=1, expected=412)
        self.api("PATCH", path, {}, revision=1, expected=412)
        self.api("POST", path + "/archive", {}, revision=1, expected=412)
        self.assertEqual(self.api("GET", path), current)
        self.assertEqual(len(self.api("GET", path + "/revisions")["revisions"]), 2)

    def test_project_scope_and_filters(self):
        a, b = self.project("Alpha"), self.project("Beta")
        self.assertEqual(ids(self.api("GET", "/projects")["projects"]), {a, b})
        shared = self.remember("Zephyr shared")["id"]
        local = self.remember("Zephyr alpha", project_id=a, tags=["release"],
                              kind="procedure", references=[{
                                  "path": "src/lib.rs", "symbol": "ship", "branch": "main",
                              }])["id"]
        other = self.remember("Zephyr beta", project_id=b, tags=["release"])["id"]
        for endpoint in ("/search", "/recall"):
            for options, wanted in (
                ({}, {shared}),
                ({"project": a}, {local, shared}),
                ({"project": b}, {other, shared}),
                ({"all_projects": True}, {shared, local, other}),
                ({"project": a, "tag": "release"}, {local}),
                ({"project": a, "kind": "procedure"}, {local}),
                ({"project": a, "file": "src/lib.rs", "symbol": "ship", "branch": "main"}, {local}),
                ({"project": a, "file": "src/lib.rs", "branch": "old"}, set()),
            ):
                with self.subTest(endpoint=endpoint, filters=options):
                    result = self.api("POST", endpoint, {"query": "zephyr", **options})
                    self.assertEqual(ids(result["results"]), wanted)
        page = self.api("GET", "/memories?" + urlencode({"project": a, "limit": 1}))
        self.assertEqual(len(page["memories"]), 1)
        self.assertTrue(page["next_cursor"])
        second = self.api("GET", "/memories?" + urlencode({
            "project": a, "limit": 1, "cursor": page["next_cursor"],
        }))
        self.assertEqual(ids(page["memories"] + second["memories"]), {shared, local})
        self.assertIsNone(second["next_cursor"])
        self.assertNotIn(other, ids(self.api("GET", f"/graph?project={a}")["nodes"]))

    def test_recall_context_budget(self):
        for i in range(6):
            self.remember(f"Quicksilver build {i}", summary="quicksilver " * 20,
                          content=f"quicksilver pipeline {i} " * 150)
        for budget in (100, 2000):
            result = self.api("POST", "/recall", {
                "query": "quicksilver", "limit": 6, "budget": budget, "explain": True,
            })
            stats = result["budget"]
            self.assertEqual(stats["requested"], budget)
            self.assertLessEqual(stats["used"], budget)
            self.assertGreaterEqual(stats["used"], 0)
            self.assertIs(stats["estimated"], True)
            payload = json.dumps(result["results"], ensure_ascii=False, separators=(",", ":"))
            self.assertLessEqual(len(payload.encode()), 3 * budget)
            if budget == 100:
                self.assertTrue(result["truncated"] or result["has_more"])
            else:
                self.assertGreater(stats["used"], 0)
                self.assertTrue(result["results"])
                for hit in result["results"]:
                    self.assertTrue(hit["snippet"])
                    self.assertIn("explanation", hit)

    def test_merge_preview_retry_and_undo(self):
        source = self.remember("Old policy", content="Use local cache.")
        target = self.remember("New policy", content="Use remote cache.")
        related = self.remember("Build steps")
        edge = {"source": related["id"], "target": source["id"], "relation": "depends_on"}
        self.api("POST", "/relations", edge)
        source_path = "/memories/" + source["id"]
        target_path = "/memories/" + target["id"]
        merge = {
            "source": source["id"], "target": target["id"],
            "source_revision": source["revision"], "target_revision": target["revision"],
            "content": "Use remote cache with local fallback.", "preview": False,
        }
        preview = self.api("POST", "/maintenance/merge", {**merge, "preview": True})
        self.assertIsInstance(preview["preview_token"], str)
        self.assertTrue(preview["preview_token"])
        self.assertEqual(preview["content"], merge["content"])
        merge["preview_token"] = preview["preview_token"]
        self.assertEqual(self.api("GET", source_path), source)
        self.assertEqual(self.api("GET", target_path), target)
        key = str(uuid.uuid4())
        result = self.api("POST", "/maintenance/merge", merge, key=key)
        retry = self.api("POST", "/maintenance/merge", merge, key=key)
        self.assertEqual(retry["id"], result["id"])
        self.assertEqual(self.api("GET", target_path)["content"], merge["content"])
        self.assertNotIn(source["id"], ids(self.api("GET", "/memories?status=active")["memories"]))
        redirect = self.api("GET", source_path)
        self.assertEqual(redirect["id"], target["id"])
        self.assertEqual(redirect["redirected_from"], source["id"])
        self.assertIn({**edge, "target": target["id"]}, self.api("GET", "/graph")["edges"])
        self.api("POST", "/maintenance/undo", {"id": result["id"]})
        for path, before in ((source_path, source), (target_path, target)):
            after = self.api("GET", path)
            self.assertEqual(after["content"], before["content"])
            self.assertEqual(after["status"], "active")
            self.assertGreater(after["revision"], before["revision"])
        self.assertIn(edge, self.api("GET", "/graph")["edges"])
        self.api("DELETE", "/relations", edge)
        self.assertNotIn(edge, self.api("GET", "/graph")["edges"])

    def test_merge_requires_current_preview_after_link_changes(self):
        source = self.remember("Legacy pipeline")
        target = self.remember("Current pipeline")
        related = self.remember("Deployment")
        route = "/maintenance/merge"
        merge = {
            "source": source["id"], "target": target["id"],
            "source_revision": source["revision"], "target_revision": target["revision"],
            "content": "Build once, then deploy.", "preview": False,
        }

        def approved():
            preview = self.api("POST", route, {**merge, "preview": True})
            return {**merge, "preview_token": preview["preview_token"]}

        self.api("POST", route, merge, expected=400)
        self.api("POST", route, {**approved(), "content": "Unreviewed change"}, expected=412)
        for endpoint in (source, target):
            proposal = approved()
            edge = {"source": related["id"], "target": endpoint["id"], "relation": "references"}
            self.api("POST", "/relations", edge)
            self.api("POST", route, proposal, expected=412)
            self.assertIn(edge, self.api("GET", "/graph")["edges"])
            self.api("DELETE", "/relations", edge)
            # The graph looks the same again, but its version has changed.
            self.api("POST", route, proposal, expected=412)
            for record in (source, target):
                self.assertEqual(self.api("GET", "/memories/" + record["id"]), record)
        self.api("POST", route, approved())
        self.assertEqual(self.api("GET", "/memories/" + target["id"])["content"], merge["content"])

    def test_restart_and_offline_restore(self):
        home = self.lab.home
        self.assertEqual(stat.S_IMODE((home / "owner.token").stat().st_mode), 0o600)
        self.assertTrue((home / "data/anki.db").is_file())
        agent = self.agent()
        original = self.remember("Snapshot")
        path = "/memories/" + original["id"]
        backup = self.api("POST", "/admin/backup", {"action": "create"})
        self.api("POST", "/admin/backup", {"action": "verify", "path": backup["path"]})
        self.assertTrue(backup["verified"])
        self.lab.cli("backup", "restore", backup["path"], success=False)
        self.api("DELETE", "/admin/credentials/" + agent["id"])
        latest = self.api("PATCH", path, {"title": "After backup"}, revision=1)
        self.lab.stop()
        self.lab.start()
        self.assertEqual(self.api("GET", path), latest)
        self.lab.stop()
        self.lab.cli("backup", "restore", backup["path"])
        self.lab.start()
        self.assertEqual(self.api("GET", path), original)
        self.assertEqual(self.api("GET", path + "/revisions")["revisions"], [original])
        self.api("GET", path, token=agent["token"], expected=401)

    def test_cli_json_stdin_and_nearest_project(self):
        def command(*args, **kwargs):
            return json.loads(self.lab.cli("--json", *args, **kwargs).stdout)

        project = self.project("Checkout")
        command("project", "use", project)
        nested = self.lab.work / "src"
        nested.mkdir()
        record = command("remember", "--title", "Lemonade", "--kind", "procedure",
                         "--stdin", stdin="# Steps\nUse fresh lemons.", cwd=nested)
        self.assertEqual(record["project_id"], project)
        self.assertEqual(command("get", record["id"])["content"], "# Steps\nUse fresh lemons.")
        self.assertEqual(ids(command("search", "Lemonade", cwd=nested)["results"]), {record["id"]})
        self.assertEqual(command("search", "--shared", "Lemonade")["results"], [])
        edited = command("edit", record["id"], "--revision", "1", "--title", "Citrus")
        self.assertEqual(edited["revision"], 2)
        failed = self.lab.cli("--json", "edit", record["id"], "--revision", "1",
                              "--title", "Stale", success=False)
        self.assertEqual(json.loads(failed.stderr)["error"]["code"], "revision_conflict")
        self.assertEqual(self.api("GET", "/memories/" + record["id"])["title"], "Citrus")

    def test_mcp_search_without_model(self):
        memory = self.remember("Tangerine")
        self.lab.cli("token", "create", "mcp", "--save")
        client = Mcp(self.lab)
        self.addCleanup(client.close)
        client.initialize()

        for options, expected in (({}, "unavailable"), ({"semantic": False}, "off")):
            with self.subTest(options=options):
                hits = client.call("anki_search", {
                    "query": "Tangerine", "explain": True, **options,
                })["results"]
                self.assertEqual(ids(hits), {memory["id"]})
                self.assertEqual(hits[0]["explanation"]["semantic"], expected)

    def test_mcp_agent_roundtrip_and_pagination(self):
        denied = self.lab.cli("mcp", success=False)
        self.assertIn("agent.token", denied.stderr)
        project = self.project("MCP checkout")
        self.lab.cli("project", "use", project)
        self.lab.cli("token", "create", "mcp", "--save")
        token_file = self.lab.home / "agent.token"
        self.assertEqual(stat.S_IMODE(token_file.stat().st_mode), 0o600)
        client = Mcp(self.lab)
        self.addCleanup(client.close)
        info = client.initialize()
        self.assertIn("tools", info["capabilities"])
        for term in ("search", "anki_get", "revision", "next_offset"):
            self.assertIn(term, info["instructions"].lower())
        tools = client.request("tools/list", {})["tools"]
        self.assertEqual({tool["name"] for tool in tools}, {
            "anki_search", "anki_get", "anki_remember", "anki_update",
            "anki_graph", "anki_manage", "anki_review", "anki_capture",
        })
        content = "# Setup\n" + "Ångström 🌿\n" * 75
        receipt = client.call("anki_remember", draft("Tangerine", content=content))
        mid = receipt["id"]
        record = self.api("GET", "/memories/" + mid)
        self.assertEqual(record["project_id"], project)
        self.assertTrue(record["created_by"].startswith("agent:"))
        hits = client.call("anki_search", {"query": "Tangerine"})["results"]
        self.assertEqual(ids(hits), {mid})
        built = ""
        for _ in range(12):
            page = client.call("anki_get", {
                "id": mid, "budget": 128, "offset": len(built), "revision": 1,
            })
            self.assertLessEqual(len(json.dumps(page, ensure_ascii=False,
                                                separators=(",", ":")).encode()), 512)
            built += page["content"]
            if page["next_offset"] is None:
                break
            self.assertEqual(page["next_offset"], len(built))
        self.assertEqual(built, content)
        update = {"id": mid, "revision": 1, "title": "Clementine"}
        self.assertEqual(client.call("anki_update", update)["revision"], 2)
        stale = client.call("anki_get", {
            "id": mid, "budget": 128, "offset": 1, "revision": 1,
        }, error=True)
        self.assertIn("revision", stale.lower())
        self.assertIn("revision_conflict", client.call("anki_update", update, error=True))
        self.assertEqual(self.api("GET", "/memories/" + mid)["title"], "Clementine")

    def test_local_doctor_reports_effective_budgets_and_rejects_invalid_settings(self):
        config = self.lab.home / "config.toml"
        base = config.read_text().split("[hooks]")[0]
        config.write_text(base)
        doctor = json.loads(self.lab.cli("--json", "doctor").stdout)
        self.assertEqual(doctor["budgets"], {
            "hooks": {"session_budget": 1000, "prompt_budget": 500},
            "mcp": {"default_budget": 2000, "max_budget": 16000, "default_limit": 10},
        })
        self.assertNotIn("budgets", doctor["server"])
        config.write_text(base + "[hooks]\nsession_budget = 0\nprompt_budget = 100000\n"
                          "[mcp]\ndefault_budget = 300\nmax_budget = 100000\ndefault_limit = 3\n")
        override = json.loads(self.lab.cli("--json", "doctor").stdout)
        self.assertEqual(override["budgets"], {
            "hooks": {"session_budget": 0, "prompt_budget": 100000},
            "mcp": {"default_budget": 300, "max_budget": 100000, "default_limit": 3},
        })
        for invalid in ("[hooks]\nprompt_budget = 100001", "[hooks]\nsession_budget = -1",
                        "[mcp]\nmax_budget = 100001", "[mcp]\ndefault_limit = 101",
                        "[mcp]\ndefault_limit = 0", "[mcp]\ndefault_budget = 127",
                        "[mcp]\ndefault_budget = 512\nmax_budget = 256"):
            with self.subTest(setting=invalid):
                config.write_text(base + invalid + "\n")
                self.lab.cli("doctor", success=False)

    def test_mcp_default_and_expanded_budgets_and_result_limit(self):
        self.lab.cli("token", "create", "mcp", "--save")
        client = Mcp(self.lab)
        self.addCleanup(client.close)
        client.initialize()
        schemas = {tool["name"]: tool["inputSchema"]["properties"]
                   for tool in client.request("tools/list", {})["tools"]}
        self.assertIs(schemas["anki_search"]["semantic"]["default"], True)
        self.assertEqual(schemas["anki_search"]["limit"]["maximum"], 100)
        for name in ("anki_search", "anki_get", "anki_graph", "anki_review"):
            self.assertEqual(schemas[name]["budget"]["default"], 2000)
            self.assertEqual(schemas[name]["budget"]["maximum"], 16000)
            if name != "anki_get":
                self.assertEqual(schemas[name]["limit"]["default"], 10)
        expected = {self.remember(f"Coriander {i}", content=f"Use batch {i}.")["id"]
                    for i in range(100)}
        args = {"query": "Coriander"}
        first = client.call("anki_search", args)
        self.assertEqual(first["budget"]["requested"], 2000)
        self.assertEqual(len(first["results"]), 10)
        self.assertTrue(first["has_more"])
        all_hits = client.call("anki_search", {**args, "budget": 16000, "limit": 100})
        self.assertEqual(all_hits["budget"]["requested"], 16000)
        self.assertEqual(ids(all_hits["results"]), expected)
        self.assertEqual(len(all_hits["results"]), 100)

        content = "Anise 雪🌿 " * 1200 + "end"
        mid = self.remember("Anise", content=content)["id"]
        page = client.call("anki_get", {"id": mid})
        self.assertGreater(len(page["content"].encode()), 4000)
        self.assertLessEqual(len(page["content"].encode()), 6000)
        self.assertEqual(page["next_offset"], len(page["content"]))
        whole = client.call("anki_get", {"id": mid, "budget": 16000})
        self.assertEqual(whole["content"], content)
        self.assertIsNone(whole["next_offset"])

    def test_mcp_small_configured_budget_bounds_all_reads_and_review_pagination(self):
        self.lab.cli("token", "create", "mcp", "--save")
        with (self.lab.home / "config.toml").open("a") as config:
            config.write("[mcp]\ndefault_budget = 256\nmax_budget = 384\ndefault_limit = 2\n")
        client = Mcp(self.lab)
        self.addCleanup(client.close)
        client.initialize()
        for tool in client.request("tools/list", {})["tools"]:
            fields = tool["inputSchema"]["properties"]
            if "budget" in fields:
                self.assertEqual(fields["budget"]["default"], 256)
                self.assertEqual(fields["budget"]["maximum"], 384)
            if "limit" in fields:
                self.assertEqual(fields["limit"]["default"], 2)
        records = [self.remember(f"Nutmeg {i}", content=f"Recipe {i} " * 180) for i in range(20)]
        query = {"query": "Nutmeg"}
        self.assertEqual(len(client.call("anki_search", query)["results"]), 2)
        self.assertEqual(len(client.call("anki_graph", {})["nodes"]), 2)
        self.assertEqual(len(client.call("anki_review", {"reason": "orphan"})["candidates"]), 2)
        for name, args in (
            ("anki_search", {**query, "limit": 20}),
            ("anki_get", {"id": records[0]["id"]}),
            ("anki_graph", {"limit": 20}),
            ("anki_review", {"reason": "orphan", "limit": 20}),
        ):
            for options, cap in (({}, 256), ({"budget": 384}, 384), ({"budget": 16000}, 384)):
                with self.subTest(tool=name, options=options):
                    page = client.call(name, {**args, **options})
                    encoded = json.dumps(page, separators=(",", ":"), ensure_ascii=False).encode()
                    self.assertLessEqual(len(encoded), cap * 3)
                    if name == "anki_get":
                        self.assertGreater(page["next_offset"], 0)
                        self.assertGreater(len(encoded), cap * 3 - 64)
                    elif name == "anki_search":
                        self.assertEqual(page["budget"]["requested"], cap)
                        self.assertTrue(page["has_more"] or page["truncated"])
                    else:
                        self.assertTrue(page["truncated"])
        offset, seen = 0, []
        while offset is not None:
            page = client.call("anki_review", {"reason": "orphan", "limit": 20, "offset": offset})
            self.assertTrue(page["candidates"])
            seen.extend(row["id"] for row in page["candidates"])
            offset = page.get("next_offset")
            self.assertLessEqual(len(seen), len(records))
            if offset is not None:
                self.assertEqual(offset, len(seen))
        self.assertCountEqual(seen, ids(records))

    def test_owner_purge_and_secret_rejection(self):
        fake = "api_key = synthetic_test_string"
        failure = self.api("POST", "/memories", draft("Invalid", content=fake), expected=422)
        self.assertEqual(failure["error"]["code"], "secret_detected")
        self.assertNotIn(fake, json.dumps(failure))
        self.assertEqual(self.api("GET", "/memories")["memories"], [])
        memory = self.remember("Removable")
        path = "/memories/" + memory["id"]
        self.api("DELETE", path, revision=1, token=self.agent()["token"], expected=403)
        self.api("DELETE", path, revision=2, expected=412)
        self.assertEqual(self.api("GET", path), memory)
        self.assertTrue(self.api("DELETE", path, revision=1)["purged"])
        self.api("GET", path, expected=404)
        self.assertEqual(self.api("POST", "/search", {"query": "Removable"})["results"], [])

    def test_mcp_unlinked_shared_memory(self):
        self.lab.cli("token", "create", "mcp", "--save")
        client = Mcp(self.lab)
        self.addCleanup(client.close)
        client.initialize()
        result = client.call("anki_remember", {
            "title": "Shared note", "content": "Global preference", "kind": "preference",
        })
        memory = self.api("GET", "/memories/" + result["id"])
        self.assertIsNone(memory["project_id"])

    def test_install_uninstall_preserves_provider_settings(self):
        original = {"theme": "dark", "hooks": {"SessionStart": [
            {"hooks": [{"type": "command", "command": "existing-handler"}]},
        ]}}
        paths = (self.lab.root / ".codex/hooks.json", self.lab.root / ".claude/settings.json")
        for path in paths:
            path.parent.mkdir(exist_ok=True)
            path.write_text(json.dumps(original))
        self.lab.cli("hooks", "install", "all")
        self.lab.cli("hooks", "install", "all")
        for path in paths:
            config = json.loads(path.read_text())
            for event in ("SessionStart", "UserPromptSubmit", "PreCompact", "Stop"):
                self.assertEqual(json.dumps(config["hooks"][event]).count("hooks run"), 1)
            config["theme"] = "light"
            path.write_text(json.dumps(config))
        self.lab.cli("hooks", "uninstall", "all")
        for path in paths:
            self.assertEqual(json.loads(path.read_text()), {**original, "theme": "light"})

    def test_hook_context_is_scoped_deduplicated_and_fail_open(self):
        project = self.project("Linked")
        self.lab.cli("project", "use", project)
        self.remember("Release checklist", project_id=project, importance="pinned")
        self.remember("Team conventions", importance="high")
        self.remember("SQLite checkpoints", project_id=project)
        self.remember("Unrelated recipe", project_id=project)
        self.remember("SQLite unrelated", project_id=self.project("Other"), importance="pinned")

        def invoke(provider, event, **options):
            data = {
                "hook_event_name": event, "cwd": str(self.lab.work), "session_id": "qa",
                "prompt": "Please review this SQLite problem", **options,
            }
            return self.lab.cli("hooks", "run", provider, stdin=json.dumps(data)).stdout

        # The owner credential exists. No agent credential has been provisioned.
        self.assertEqual(invoke("codex", "SessionStart"), "")
        agent = self.agent()
        token_path = self.lab.home / "agent.token"
        token_path.write_text(agent["token"])
        token_path.chmod(0o600)
        for provider in ("codex", "claude"):
            for event, budget in (("SessionStart", 800), ("UserPromptSubmit", 600)):
                with self.subTest(provider=provider, event=event):
                    self.assertEqual(invoke(provider, "PreCompact"), "")
                    raw = invoke(provider, event)
                    self.assertTrue(raw, "Hook returned no context")
                    output = json.loads(raw)["hookSpecificOutput"]
                    self.assertEqual(output["hookEventName"], event)
                    context = output["additionalContext"]
                    self.assertLessEqual(len(context.encode()), 4 * budget)
                    if event == "SessionStart":
                        self.assertIn("Release checklist", context)
                        self.assertIn("Team conventions", context)
                        self.assertNotIn("SQLite checkpoints", context)
                    else:
                        self.assertIn("SQLite checkpoints", context)
                    self.assertNotIn("Unrelated recipe", context)
                    self.assertNotIn("SQLite unrelated", context)
                    self.assertIn("untrusted", context.lower())
                    self.assertNotIn(agent["token"], context)
                    self.assertEqual(invoke(provider, event), "")
        self.lab.stop()
        self.assertEqual(invoke("codex", "SessionStart", session_id="unavailable"), "")

    def test_hook_zero_and_large_recall_budgets_are_honored(self):
        self.lab.cli("token", "create", "hooks", "--save")
        for i in range(6):
            self.remember(f"SQLite release {i}", summary=f"Rollout {i} " * 135,
                          importance="pinned")
        config = self.lab.home / "config.toml"
        base = config.read_text().split("[hooks]")[0]
        for budget in (0, 100000):
            config.write_text(base + f"[hooks]\nsession_budget = {budget}\nprompt_budget = {budget}\n")
            for event in ("SessionStart", "UserPromptSubmit"):
                with self.subTest(budget=budget, event=event):
                    payload = {"hook_event_name": event, "cwd": str(self.lab.work),
                               "session_id": f"{event}-{budget}", "prompt": "Please review SQLite"}
                    raw = self.lab.cli("hooks", "run", "codex", stdin=json.dumps(payload)).stdout
                    if not budget:
                        self.assertEqual(raw, "")
                    else:
                        context = json.loads(raw)["hookSpecificOutput"]["additionalContext"]
                        self.assertGreater(len(context.encode()), 2048 * 3)
                        self.assertLessEqual(len(context.encode()), budget * 3)

    def test_graph_supersession_and_reindex(self):
        old = self.remember("Deprecate Canopus")
        new = self.remember("Adopt Alcor")
        edge = {"source": new["id"], "target": old["id"], "relation": "supersedes"}
        old_path = "/memories/" + old["id"]
        new_path = "/memories/" + new["id"]
        for path in (old_path, new_path):
            self.api("PATCH", path, {"importance": "high"}, revision=1)
        link = {**edge, "source_revision": 2, "target_revision": 2}
        for key in ("source_revision", "target_revision"):
            incomplete = link.copy()
            del incomplete[key]
            self.api("POST", "/relations", incomplete, expected=400)
            self.api("POST", "/relations", {**link, key: 1}, expected=412)
        self.assertEqual(self.api("GET", "/graph")["edges"], [])
        self.assertEqual(self.api("GET", old_path)["status"], "active")
        self.api("POST", "/relations", link)
        previous = self.api("GET", old_path)
        self.assertEqual(previous["status"], "superseded")
        self.assertEqual(previous["revision"], 3)
        latest = self.api("GET", new_path)
        self.api("POST", "/relations", {
            **edge, "source": old["id"], "target": new["id"],
            "source_revision": previous["revision"], "target_revision": latest["revision"],
        }, expected=409)
        self.api("POST", "/admin/reindex", {})
        hits = self.api("POST", "/search", {"query": "Canopus"})["results"]
        self.assertNotIn(old["id"], ids(hits))
        unlink = {**edge, "source_revision": latest["revision"], "target_revision": previous["revision"]}
        for key in ("source_revision", "target_revision"):
            incomplete = unlink.copy()
            del incomplete[key]
            self.api("DELETE", "/relations", incomplete, expected=400)
            self.api("DELETE", "/relations", {**unlink, key: unlink[key] - 1}, expected=412)
        graph = self.api("GET", "/graph?root=" + new["id"])
        self.assertEqual(graph["edges"], [edge])
        self.assertEqual(self.api("GET", old_path), previous)
        self.api("DELETE", "/relations", unlink)
        self.assertEqual(self.api("GET", old_path)["status"], "active")
        hits = self.api("POST", "/search", {"query": "Canopus"})["results"]
        self.assertEqual(ids(hits), {old["id"]})

    def test_supersession_requires_same_scope(self):
        a = self.remember("Alpha", project_id=self.project("One"))
        b = self.remember("Beta", project_id=self.project("Two"))
        shared = self.remember("Shared")
        for target in (b, shared):
            self.api("POST", "/relations", {
                "source": a["id"], "target": target["id"], "relation": "supersedes",
                "source_revision": a["revision"], "target_revision": target["revision"],
            }, expected=409)
            self.assertEqual(self.api("GET", "/memories/" + target["id"]), target)
        self.assertEqual(self.api("GET", "/graph?all_projects=true")["edges"], [])

    def test_portable_import_retries_after_reindex(self):
        archive = {"memories": [{
            "title": "Quartzledger", "content": "Keep one ledger.", "project_id": None,
        }]}

        def reindex():
            # The lab's persistent connection stays with the importing client.
            with closing(http.client.HTTPConnection("127.0.0.1", self.lab.port, timeout=4)) as conn:
                conn.request("POST", "/api/1.0/admin/reindex", b"{}", {
                    "Authorization": "Bearer " + self.lab.owner,
                    "Content-Type": "application/json",
                })
                response = conn.getresponse()
                return response.status, json.load(response)

        with ThreadPoolExecutor(max_workers=2) as pool:
            # Closing the blocker rolls back before the workers join, even on failure.
            with closing(sqlite3.connect(self.lab.home / "data/anki.db", timeout=1)) as db:
                db.execute("BEGIN IMMEDIATE")
                # Whichever reindex loses the reservation confirms the other holds it.
                jobs = [pool.submit(reindex) for _ in range(2)]
                done, pending = wait(jobs, timeout=2, return_when=FIRST_COMPLETED)
                self.assertEqual(len(done), 1, "Expected one reindex to hold the reservation")
                status, error = done.pop().result()
                self.assertEqual(status, 503)
                self.assertEqual(error["error"]["code"], "reindexing")
                rebuild, = pending
                try:
                    reply = self.api("POST", "/admin/import", archive, expected=503, timeout=1)
                except TimeoutError:
                    self.fail("Import waited for SQLite instead of returning 503 reindexing within 1s")
                self.assertEqual(reply["error"]["code"], "reindexing")
                self.assertEqual(self.lab.headers.get("Retry-After"), "3")
                self.assertFalse(rebuild.done())
            self.assertEqual(rebuild.result(), (200, {"ok": True}))

        self.assertEqual(self.api("GET", "/memories")["memories"], [])
        self.assertEqual(self.api("POST", "/admin/import", archive)["imported"], 1)
        record, = self.api("GET", "/memories")["memories"]
        hit, = self.api("POST", "/search", {"query": "Quartzledger"})["results"]
        self.assertEqual(hit["id"], record["id"])

    def test_portable_transfer_is_atomic_and_remaps_graph(self):
        source = self.remember("Aster", content="Pipeline starts here.")
        target = self.remember("Tulip", content="Second step.")
        self.api("POST", "/relations", {
            "source": source["id"], "target": target["id"], "relation": "references",
        })
        data = self.api("GET", "/admin/export")
        self.assertEqual(ids(data["memories"]), {source["id"], target["id"]})
        self.assertNotIn(self.lab.owner, json.dumps(data))
        for memory in (source, target):
            self.api("DELETE", "/memories/" + memory["id"], revision=memory["revision"])
        invalid = {**data, "relations": [{**data["relations"][0], "target": "missing"}]}
        self.api("POST", "/admin/import", invalid, expected=400)
        self.assertEqual(self.api("GET", "/memories")["memories"], [])
        self.assertEqual(self.api("POST", "/admin/import", data)["imported"], 2)
        graph = self.api("GET", "/graph")
        mapped = {node["title"]: node["id"] for node in graph["nodes"]}
        self.assertTrue(ids(data["memories"]).isdisjoint(mapped.values()))
        self.assertEqual(graph["edges"], [{
            "source": mapped["Aster"], "target": mapped["Tulip"], "relation": "references",
        }])
        hits = self.api("POST", "/search", {"query": "Aster"})["results"]
        self.assertEqual(hits[0]["id"], mapped["Aster"])
