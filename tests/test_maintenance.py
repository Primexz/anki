"""Owner controls and background review through a real server and loopback model."""

from contextlib import closing
from datetime import datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import sqlite3
import threading
import time
import uuid

from test_capture import ObservedCaptureCase, DECISION, SECRET


ADMIN = "/admin/maintenance"
KEY = "synthetic-loopback-key"
ENV_KEY = "synthetic-ignored-env-key"
MODEL = "fixture-review"
RATIONALE = "Private provider rationale"
SKIP = {"action": "skip", "reason": "Insufficient evidence"}


def completion(*actions):
    return {
        "choices": [{"message": {"role": "assistant", "content": json.dumps({"actions": actions})},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 127, "completion_tokens": 19, "total_tokens": 146},
    }


class Provider:
    """Serve deterministic replies. A gate permits edits during an in-flight call."""

    def __init__(self):
        self.calls = []
        self.arrived = threading.Event()
        self.release = threading.Event()
        self.release.set()
        self.status = 200
        self.reply = completion(SKIP)
        provider = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                raw = self.rfile.read(int(self.headers["Content-Length"]))
                authorized = self.headers.get("Authorization") == "Bearer " + KEY
                provider.calls.append((self.path, authorized, json.loads(raw)))
                provider.arrived.set()
                if not provider.release.wait(10):
                    self.send_error(504)
                    return
                data = json.dumps(provider.reply).encode()
                self.send_response(provider.status)
                if provider.status == 429:
                    self.send_header("Retry-After", "120")
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}/v1"
        self.worker = threading.Thread(target=self.server.serve_forever, args=(0.02,), daemon=True)
        self.worker.start()

    def close(self):
        self.release.set()
        self.server.shutdown()
        self.server.server_close()
        self.worker.join(timeout=2)


class MaintenanceCase(ObservedCaptureCase):
    def configure(self, *, enabled=True, key=KEY, daily=100, window=128000, output=8192):
        provider = Provider()
        self.addCleanup(provider.close)
        self.lab.stop()
        credential = "" if key is None else f"api_key = {json.dumps(key)}"
        with (self.lab.home / "config.toml").open("a") as config:
            config.write(f"""
[maintenance]
enabled = {str(enabled).lower()}
[maintenance.llm]
base_url = "{provider.url}"
model = "{MODEL}"
{credential}
context_window = {window}
max_output_tokens = {output}
[maintenance.limits]
daily_requests = {daily}
concurrency = 1
request_timeout_seconds = 15
""")
        self.lab.start()
        self.provider = provider
        return provider

    def seed(self, project, title="Ledger rule", **changes):
        return self.api("POST", "/memories", {
            "title": title, "kind": "fact", "project_id": project,
            "content": f"Use {title} for daily payments.", **changes,
        })

    def project(self, name="Ledger"):
        return self.api("POST", "/projects", {"name": name})["id"]

    def read(self, record):
        return self.api("GET", "/memories/" + record["id"])

    def activity(self):
        events = self.api("GET", "/activity?all_projects=true")["events"]
        return [event for event in events if event["actor"] == "maintenance"]

    def assert_keys_private(self, text):
        for value in (KEY, ENV_KEY):
            self.assertNotIn(value, text)

    def cli(self, action):
        result = self.lab.cli("--json", "maintenance", action)
        self.assert_keys_private(result.stdout + result.stderr)
        return json.loads(result.stdout)

    def status(self):
        status = self.api("GET", ADMIN, timeout=3)
        self.assertIn(status["state"], {"disabled", "idle", "running", "paused",
                                        "unavailable", "rate_limited"})
        for name in ("enabled", "paused"):
            self.assertIs(type(status[name]), bool)
        for name in ("context_window", "pending", "links_created", "updated", "merged",
                     "archived", "requests_today", "daily_requests", "input_tokens",
                     "output_tokens", "average_context_tokens", "peak_context_tokens"):
            self.assertIsInstance(status[name], (int, float))
            self.assertGreaterEqual(status[name], 0)
        for name in ("model", "provider_host", "last_error"):
            self.assertTrue(status[name] is None or isinstance(status[name], str))
        if status["last_error"] == "proposal_rejected":
            self.assertIn(status.get("last_error_detail"), {
                None, "outside_review", "conflicting_actions", "protected_change",
                "unsafe_content", "invalid_change", "change_conflict",
            })
        elif status["last_error"] != "invalid_provider_response":
            self.assertIsNone(status.get("last_error_detail"))
        for name in ("oldest_pending_at", "next_run_at", "last_success_at"):
            if status[name] is not None:
                stamp = datetime.fromisoformat(status[name].replace("Z", "+00:00"))
                self.assertEqual(stamp.utcoffset(), timedelta(0))
        self.assert_keys_private(json.dumps(status))
        return status

    def expire_provider_cooldown(self, memory_id=None):
        # Advance only the fixture's deadlines, preserving its error and usage.
        with closing(sqlite3.connect(self.lab.home / "data/anki.db")) as db, db:
            changed = db.execute("UPDATE maintenance_provider SET retry_at=0 WHERE retry_at>0")
            self.assertEqual(changed.rowcount, 1)
            if memory_id is not None:
                changed = db.execute(
                    "UPDATE background_jobs SET due_at=0 WHERE memory_id=? AND due_at>0",
                    (memory_id,),
                )
                self.assertEqual(changed.rowcount, 1)

    def wait_for(self, predicate):
        deadline = time.monotonic() + 8
        while True:
            status = self.status()
            if predicate(status):
                return status
            if time.monotonic() >= deadline:
                self.fail(f"Maintenance did not settle, calls={len(self.provider.calls)}, {status}")
            time.sleep(0.025)

    def review(self, index=0, output=8192):
        self.assertTrue(self.provider.arrived.wait(6), "Expected a model request")
        path, authorized, body = self.provider.calls[index]
        self.assertEqual(path, "/v1/chat/completions")
        self.assertTrue(authorized)
        self.assertEqual(body["model"], MODEL)
        self.assertEqual(body["max_tokens"], output)
        system, user = body["messages"]
        self.assertEqual(system["role"], "system")
        self.assertIn("untrusted", system["content"].lower())
        self.assertEqual(user["role"], "user")
        for value in (KEY, ENV_KEY, self.agent, self.lab.owner, str(self.lab.root), "created_by",
                      "updated_by", "private-prompt", "private-session", "private-transcript"):
            self.assertNotIn(value, json.dumps(body))
        return json.loads(user["content"])


class Maintenance(MaintenanceCase):
    def test_owner_only_controls_capabilities_and_retired_routes(self):
        status = self.status()
        self.assertEqual(status["state"], "disabled")
        self.assertIs(status["enabled"], False)
        self.assertEqual(status["daily_requests"], 100)
        self.assertEqual(status["context_window"], 128000)
        self.assertEqual(status["requests_today"], 0)
        self.assertIsNone(status["provider_host"])
        self.assertIsNone(status["model"])
        self.api("GET", ADMIN + "/status", expected=404)
        for token in (self.agent, self.lab.owner):
            for result in (self.api("GET", "/status", token=token),
                           self.api("POST", "/recall", {"query": "Ledger"}, token=token)):
                self.assertIs(result["maintenance"], False)
                self.assertIs(result["background_maintenance"], True)
                self.assertIs(result["capture"], True)
            for path in ("/maintenance/claim", "/maintenance/resolve"):
                self.api("POST", path, {"review_id": str(uuid.uuid4())}, token=token, expected=404)
        self.api("GET", ADMIN, token=None, expected=401)
        self.api("GET", ADMIN, token=self.agent, expected=403)
        for action in ("test", "pause", "resume", "run", "reorganize"):
            path = ADMIN + "/" + action
            self.api("POST", path, {}, token=self.agent, expected=403)
            self.api("POST", path, {"model": "override"}, expected=400)
        self.assertEqual(self.cli("status")["state"], "disabled")
        self.assertEqual(self.api("GET", "/maintenance/review", token=self.agent)["candidates"], [])

    def test_disabled_provider_never_receives_captures(self):
        provider = self.configure(enabled=False)
        self.post({"memories": [DECISION], "project_name": "Ledger"})
        for action in ("run", "reorganize"):
            self.api("POST", ADMIN + "/" + action, {}, expected=503)
        self.assertEqual(self.status()["state"], "disabled")
        self.assertEqual(self.status()["requests_today"], 0)
        self.assertEqual(provider.calls, [])
        self.assertEqual(len(self.memories()), 1)

    def test_missing_key_leaves_capture_available_and_diagnostics_private(self):
        path = self.lab.home / "config.toml"
        base = path.read_text()
        cases = [("missing", None), ("env-only", None), ("empty", ""),
                 ("whitespace", KEY + " "), ("control", KEY + "\n"), ("oversize", KEY + "x" * 8192)]
        for case, key in cases:
            with self.subTest(case=case):
                self.lab.stop()
                path.write_text(base)
                if case == "missing":
                    self.lab.env.pop("ANKI_LLM_API_KEY", None)
                else:
                    self.lab.env["ANKI_LLM_API_KEY"] = ENV_KEY
                provider = self.configure(key=key)
                self.assertEqual(self.status()["state"], "unavailable")
                result = self.post({"memories": [DECISION], "project_name": "Ledger " + case})
                self.assertEqual(result["saved"], 1)
                error = self.lab.cli("--json", "maintenance", "test", success=False)
                self.assertTrue(json.loads(error.stderr)["error"]["code"])
                self.assertNotIn(DECISION["content"], error.stderr)
                denied = self.api("POST", ADMIN + "/run", {}, expected=503)
                public = self.api("GET", "/status", token=self.agent)
                self.assert_keys_private(json.dumps([denied, public, self.cli("status")])
                                         + error.stdout + error.stderr + self.lab.log.read_text())
                self.assertEqual(self.status()["requests_today"], 0)
                self.assertEqual(provider.calls, [])

    def test_legacy_api_key_env_is_rejected(self):
        self.lab.stop()
        self.lab.env["ANKI_LLM_API_KEY"] = ENV_KEY
        with (self.lab.home / "config.toml").open("a") as config:
            config.write('[maintenance.llm]\napi_key_env = "ANKI_LLM_API_KEY"\n')
        with self.assertRaises(RuntimeError):
            self.lab.start(timeout=3)
        self.assertIsNotNone(self.lab.process.poll(), "Expected startup rejection, not a timeout")
        log = self.lab.log.read_text()
        self.assertIn("config.toml", log)
        self.assert_keys_private(log)

    def test_cli_probe_is_synthetic_and_pause_survives_restart(self):
        provider = self.configure()
        record = self.seed(self.project())
        self.cli("test")
        self.assertEqual(len(provider.calls), 1)
        self.assertIs(self.review()["synthetic"], True)
        for value in (record["id"], record["title"], record["content"]):
            self.assertNotIn(value, json.dumps(provider.calls))
        self.cli("pause")
        self.lab.stop()
        # A conflicting legacy variable must not override the configured bearer token.
        self.lab.env["ANKI_LLM_API_KEY"] = ENV_KEY
        self.lab.start()
        paused = self.status()
        self.assertTrue(paused["paused"])
        self.assertEqual(paused["state"], "paused")
        error = self.api("POST", ADMIN + "/run", {}, expected=409)
        self.assert_keys_private(json.dumps(error))
        self.assertEqual(paused["model"], MODEL)
        self.assertEqual(paused["provider_host"], "127.0.0.1")
        self.assertEqual(len(provider.calls), 1)
        self.cli("resume")
        self.assertFalse(self.status()["paused"])
        self.cli("run")
        done = self.wait_for(lambda s: s["pending"] == 0 and s["last_success_at"]
                            and s["state"] != "running")
        self.assertIsNone(done["last_error"])
        self.assertEqual(self.read(record), record)
        self.assertEqual(len(provider.calls), 2)
        self.assertEqual(self.review(1)["anchor"], record["id"])
        public = self.api("GET", "/status", token=self.agent)
        self.assert_keys_private(json.dumps([public, self.cli("status")]) + self.lab.log.read_text())

    def test_historic_cluster_review_includes_complete_scoped_evidence_and_safe_history(self):
        project = self.project()
        older = self.seed(project, "Ledger validation", content="Original ledger validation.")
        current = self.api("PATCH", "/memories/" + older["id"],
                           {"content": "Current ledger validation."}, revision=1)
        neighbor = self.seed(project, "Ledger notes", content="# Ledger\n" + "雪" * 1300)
        edge = {"source": current["id"], "target": neighbor["id"], "relation": "references"}
        self.api("POST", "/relations", edge)
        hidden = [
            self.seed(project, "Ledger private", importance="pinned"),
            self.seed(None, "Ledger global fact"),
            self.seed(project, "Ledger transcript", content="User: withheld\nAssistant: withheld"),
        ]
        other = self.seed(self.project("Other"), "Ledger foreign")
        provider = self.configure()
        self.cli("reorganize")
        done = self.wait_for(lambda s: s["requests_today"] >= 2 and s["state"] != "running"
                            and s["last_success_at"])
        self.assertIsNone(done["last_error"])
        groups = []
        for i in range(len(provider.calls)):
            review = self.review(i)
            members = review["memories"]
            ids = {row["id"] for row in members}
            self.assertIn(review["anchor"], ids)
            self.assertEqual(len(ids), len(members))
            if other["id"] in ids:
                self.assertEqual(ids, {other["id"]})
                self.assertNotIn(current["id"], json.dumps(review))
                continue
            self.assertNotIn(other["id"], json.dumps(review))
            self.assertEqual(ids, {current["id"], neighbor["id"]})
            self.assertIn(edge, review["relations"])
            for record in (current, neighbor):
                item, = [row for row in members if row["id"] == record["id"]]
                self.assertGreater(item["graph_version"], 0)
                for key in ("kind", "title", "content", "revision"):
                    self.assertEqual(item[key], record[key])
            self.assertIn(older["content"], [row["content"] for row in review["revisions"]])
            groups.append(ids)
        self.assertTrue(groups)
        for record in hidden:
            self.assertNotIn(record["id"], json.dumps(provider.calls))
            self.assertNotIn(record["title"], json.dumps(provider.calls))
        self.assertEqual(self.activity(), [])

    def test_capture_hints_drive_update_and_link_with_sanitized_activity(self):
        provider = self.configure()
        project = self.project()
        self.lab.cli("project", "use", project)
        self.lab.cli("hooks", "install", "codex")
        original = self.seed(project, "Ledger validation", summary="Prior summary")
        client = self.mcp()
        review_id = self.prompt("codex")
        hits = client.call("anki_search", {"query": "Ledger"})["results"]
        focus = [hit["id"] for hit in hits]
        self.assertEqual(focus, [original["id"]])
        args = {"review_id": review_id, "memories": [DECISION], "focus_ids": focus}
        receipt = client.call("anki_capture", args)
        self.assertNotIn("maintenance", receipt)
        self.assertIsNone(self.stop("codex"))
        added, = receipt["ids"]
        self.assertEqual(self.read(original), original)
        edge = {"source": original["id"], "target": added, "relation": "depends_on"}
        revised = "Validate ledger entries inside an immediate transaction."
        provider.reply = completion(
            {"action": "update", "source": original["id"], "content": revised, "reason": RATIONALE},
            {"action": "link", **edge, "reason": RATIONALE},
        )
        self.api("POST", ADMIN + "/run", {})
        review = self.review()
        self.assertCountEqual([row["id"] for row in review["memories"]], [original["id"], added])
        done = self.wait_for(lambda s: s["pending"] == 0 and s["last_success_at"]
                            and s["state"] != "running")
        self.assertEqual(done["updated"], 1)
        self.assertEqual(done["links_created"], 1)
        self.assertEqual(done["requests_today"], 1)
        self.assertEqual(done["input_tokens"], 127)
        self.assertEqual(done["output_tokens"], 19)
        self.assertGreater(done["average_context_tokens"], 0)
        self.assertEqual(done["peak_context_tokens"], done["average_context_tokens"])
        current = self.read(original)
        self.assertEqual(current["revision"], 2)
        self.assertEqual(current["content"], revised)
        self.assertFalse(current["summary"])
        self.assertIn(edge, self.api("GET", "/graph?project=" + project)["edges"])
        activity = self.activity()
        self.assertCountEqual([e["operation"] for e in activity], ["memories.update", "relations.create"])
        for event in activity:
            self.assertIs(event["details"]["automatic"], True)
            self.assertTrue(event["details"]["reason"])
        self.assertNotIn(RATIONALE, json.dumps(activity) + self.lab.log.read_text())
        self.assertEqual(self.mcp().call("anki_capture", args), receipt)
        self.assertEqual(self.status()["pending"], 0)
        self.assertEqual(len(provider.calls), 1)
        self.assertEqual(self.read(original), current)

    def test_archive_is_reversible_and_cannot_be_undone_by_duplicate_capture(self):
        provider = self.configure()
        body = {"memories": [DECISION], "project_name": "Ledger"}
        added = self.post(body)
        mid, = added["ids"]
        provider.reply = completion({"action": "archive", "source": mid, "reason": RATIONALE})
        self.cli("run")
        self.assertEqual(self.review()["anchor"], mid)
        self.wait_for(lambda s: s["archived"] == 1 and s["state"] != "running")
        retry = self.post(body)
        self.assertEqual(retry["duplicates"], 1)
        self.assertEqual(retry["ids"], [])
        path = "/memories/" + mid
        archived = self.api("GET", path)
        self.assertEqual(archived["status"], "archived")
        self.assertEqual(archived["revision"], 2)
        restored = self.api("POST", path + "/restore", {}, revision=2)
        self.assertEqual(restored["status"], "active")
        self.assertEqual(restored["content"], DECISION["content"])

    def test_automatic_merge_redirect_and_manual_undo(self):
        provider = self.configure()
        project = self.project()
        source, target = [self.seed(project, name, content="Use weekly settlement.")
                          for name in ("Ledger old", "Ledger current")]
        ids = [source["id"], target["id"]]
        self.post({"memories": [], "project_id": project, "focus_ids": ids})
        provider.reply = completion({"action": "merge", "source": ids[0],
                                     "target": ids[1], "reason": RATIONALE})
        self.cli("run")
        self.assertCountEqual([item["id"] for item in self.review()["memories"]], ids)
        self.wait_for(lambda s: s["merged"] == 1)
        redirect = self.read(source)
        self.assertEqual(redirect["redirected_from"], ids[0])
        self.assertEqual(redirect["id"], ids[1])
        merge, = [e for e in self.activity() if e["operation"] == "maintenance.merge"]
        self.assertIs(merge["details"]["automatic"], True)
        self.api("POST", "/maintenance/undo", {"id": merge["resource_id"]})
        for before in (source, target):
            restored = self.read(before)
            self.assertEqual(restored["id"], before["id"])
            self.assertEqual(restored["content"], before["content"])
            self.assertEqual(restored["status"], "active")

    def check_existing_link(self, *, manual):
        provider = self.configure()
        project = self.project()
        source, target = [self.seed(project, "Ledger " + x) for x in ("full", "partial")]
        edge = {"source": source["id"], "target": target["id"], "relation": "depends_on"}
        provider.reply = completion({"action": "link", **edge, "reason": RATIONALE})
        utc_day = time.gmtime()[:3]
        if manual:
            self.api("POST", "/relations", edge)
        else:
            self.cli("run")
            self.assertNotIn(edge, self.review()["relations"])
            created = self.wait_for(lambda s: s["state"] != "running" and not s["pending"])
            self.assertEqual(len(provider.calls), 1)
            self.assertEqual(created["links_created"], 1)
            self.assertEqual(created["pending"], 0)
            provider.arrived.clear()

        before = self.activity()
        self.assertEqual(len(before), 0 if manual else 1)
        count = len(provider.calls)
        self.cli("run" if manual else "reorganize")
        self.assertIn(edge, self.review(count)["relations"])
        done = self.wait_for(lambda s: len(provider.calls) > count and s["state"] != "running"
                            and (not s["pending"] or s["last_error"]))
        self.assertIsNone(done["last_error"])
        self.assertIsNotNone(done["last_success_at"])
        self.assertEqual(done["pending"], 0)
        self.assertEqual(done["links_created"], 0 if manual else 1)
        self.assertEqual((done["updated"], done["merged"], done["archived"]), (0, 0, 0))
        self.assertEqual(len(provider.calls), count + 1)
        if time.gmtime()[:3] == utc_day:
            self.assertEqual(done["requests_today"], count + 1)
        self.assertEqual(self.activity(), before)
        self.assertEqual(self.read(source), source)
        self.assertEqual(self.read(target), target)
        self.assertEqual(self.api("GET", "/graph?project=" + project)["edges"], [edge])
        # A delete/reinsert would leave the same edge but bump both graph versions.
        with closing(sqlite3.connect(self.lab.home / "data/anki.db")) as db:
            self.assertEqual(db.execute("SELECT graph_version FROM memories").fetchall(),
                             [(1,), (1,)])

    def test_existing_manual_link_is_noop(self):
        self.check_existing_link(manual=True)

    def test_existing_automatic_link_is_noop(self):
        self.check_existing_link(manual=False)

    def test_manual_relation_protected_and_rejected_batch_is_atomic(self):
        provider = self.configure()
        project = self.project()
        source, target = [self.seed(project, "Ledger " + x) for x in ("full", "partial")]
        edge = {"source": source["id"], "target": target["id"], "relation": "contradicts"}
        self.api("POST", "/relations", edge)
        provider.reply = completion(
            {"action": "update", "source": source["id"], "content": "Changed", "reason": RATIONALE},
            {"action": "unlink", **edge, "reason": RATIONALE},
        )
        started = int(time.time())
        self.cli("run")
        self.assertIn(edge, self.review()["relations"])
        failed = self.wait_for(lambda s: s["last_error"] and s["state"] != "running")
        self.assertEqual(failed["last_error"], "proposal_rejected")
        if time.gmtime()[:3] == time.gmtime(started)[:3]:
            self.assertEqual(failed["requests_today"], 1)
        self.assertEqual(len(provider.calls), 1)
        self.assertEqual(failed["updated"], 0)
        self.assertEqual(failed["pending"], 2)
        due = datetime.fromisoformat(failed["next_run_at"].replace("Z", "+00:00")).timestamp()
        self.assertGreaterEqual(due, started + 86400)
        self.assertLessEqual(due, time.time() + 86400)
        self.assertIsNone(failed["last_success_at"])
        self.assertNotIn(RATIONALE, json.dumps(failed) + self.lab.log.read_text())
        self.assertEqual(self.read(source), source)
        self.assertEqual(self.read(target), target)
        self.assertIn(edge, self.api("GET", "/graph?project=" + project)["edges"])
        self.assertEqual(self.activity(), [])
        denied = self.api("GET", ADMIN, token=self.agent, expected=403)
        public = self.api("GET", "/status", token=self.agent)
        for value in ("last_error_detail", "protected_change", RATIONALE):
            self.assertNotIn(value, json.dumps([denied, public]))
        with self.subTest(diagnostic="owner"):
            self.assertEqual(failed.get("last_error_detail"), "protected_change")

        # Advance only the rejected cluster's deadlines and let startup retry it.
        self.lab.stop()
        with closing(sqlite3.connect(self.lab.home / "data/anki.db")) as db, db:
            changed = db.execute("UPDATE background_jobs SET due_at=0 WHERE due_at=?", (due,))
            self.assertEqual(changed.rowcount, 2)
        provider.reply = completion(SKIP)
        provider.arrived.clear()
        self.lab.start()
        self.assertIn(edge, self.review(1)["relations"])
        done = self.wait_for(lambda s: len(provider.calls) >= 2 and s["state"] != "running"
                            and not s["pending"])
        if time.gmtime()[:3] == time.gmtime(started)[:3]:
            self.assertEqual(done["requests_today"], 2)
        self.assertIsNone(done["last_error"])
        self.assertIsNone(done.get("last_error_detail"))
        self.assertIsNotNone(done["last_success_at"])
        self.assertEqual(done["pending"], 0)
        self.assertEqual(len(provider.calls), 2)
        self.assertEqual(self.activity(), [])

    def check_stale(self, graph):
        # Isolate the stale attempt. A later review of the new version
        # would legitimately be allowed to archive the same memory.
        provider = self.configure(daily=1)
        project = self.project()
        record = self.seed(project)
        mid = record["id"]
        provider.release.clear()
        provider.reply = completion({"action": "archive", "source": mid, "reason": RATIONALE})
        self.api("POST", ADMIN + "/run", {}, timeout=3)
        self.assertEqual(self.review()["anchor"], mid)
        self.assertEqual(self.status()["state"], "running")
        self.api("POST", ADMIN + "/test", {}, timeout=3, expected=409)
        self.assertEqual(len(provider.calls), 1)
        # A writer must not wait on a model round trip. Even a reverted
        # edge changes graph_version without changing the memory revision.
        if graph:
            other = self.seed(project, "Neighbor")
            edge = {"source": mid, "target": other["id"], "relation": "references"}
            self.api("POST", "/relations", edge, timeout=3)
            self.api("DELETE", "/relations", edge, timeout=3)
        else:
            record = self.api("PATCH", "/memories/" + mid, {"content": "Newer."},
                              revision=1, timeout=3)
        provider.release.set()
        done = self.wait_for(lambda s: s["state"] != "running" and s["requests_today"] > 0)
        self.assertEqual(len(provider.calls), 1)
        self.assertEqual(done["archived"], 0)
        self.assertEqual(self.read(record), record)
        self.assertEqual(self.activity(), [])

    def test_concurrent_manual_edit_invalidates_review(self):
        self.check_stale(graph=False)

    def test_concurrent_graph_change_invalidates_review_even_after_reversal(self):
        self.check_stale(graph=True)

    def test_malformed_provider_content_cannot_archive_or_leak_into_errors(self):
        provider = self.configure()
        record = self.seed(self.project())
        action = {"action": "archive", "source": record["id"], "reason": RATIONALE}
        # A permissive parser would silently keep the last actions array.
        raw = '{"actions":[],"actions":[' + json.dumps(action) + ']}'
        provider.reply = completion(SKIP)
        provider.reply["choices"][0]["message"]["content"] = raw
        self.cli("run")
        self.assertEqual(self.review()["anchor"], record["id"])
        failed = self.wait_for(lambda s: s["last_error"] and s["state"] != "running")
        self.assertEqual(failed["pending"], 1)
        self.assertIsNone(failed["last_success_at"])
        self.assertNotIn(RATIONALE, json.dumps(failed) + self.lab.log.read_text())
        self.assertEqual(self.read(record), record)
        self.assertEqual(self.activity(), [])
        self.assertEqual(failed["last_error"], "invalid_provider_response")
        self.assertEqual(failed.get("last_error_detail"), "invalid_actions")

    def test_invalid_probe_details_are_local_and_owner_only(self):
        provider = self.configure()
        extra_field = json.dumps({"actions": [{**SKIP, "extra": RATIONALE}]})
        credential = json.dumps({"actions": [{**SKIP, "reason": KEY}]})
        cases = [
            ("empty_content", {"content": ""}, "stop"),
            ("empty_content", {"content": " \n\t "}, "stop"),
            ("refused", {"content": None, "refusal": RATIONALE}, "stop"),
            ("refused", {"content": ""}, "content_filter"),
            ("invalid_envelope", {"role": RATIONALE}, "stop"),
            ("invalid_json", {"content": RATIONALE}, "stop"),
            ("invalid_actions", {"content": extra_field}, "stop"),
            ("invalid_actions", {"content": credential}, "stop"),
            ("response_too_large", {"content": RATIONALE + "x" * 300_000}, "stop"),
        ]
        for count, (detail, fields, finish) in enumerate(cases, 1):
            with self.subTest(detail=detail, attempt=count):
                if count > 1:
                    self.expire_provider_cooldown()
                provider.reply = completion(SKIP)
                choice = provider.reply["choices"][0]
                choice["finish_reason"] = finish
                choice["message"].update(fields, reasoning_content=RATIONALE)
                error = self.api("POST", ADMIN + "/test", {}, expected=503)
                failed = self.status()
                self.assertEqual(len(provider.calls), count)
                self.assertEqual(failed["requests_today"], count)
                self.assertEqual(failed["last_error"], "invalid_provider_response")
                public = self.api("GET", "/status", token=self.agent)
                self.assertNotIn("last_error_detail", json.dumps([public, error]))
                exposed = json.dumps([failed, public, error]) + self.lab.log.read_text()
                for value in (KEY, RATIONALE):
                    self.assertNotIn(value, exposed)
                self.assertEqual(failed.get("last_error_detail"), detail)

        # A different provider failure must replace the previous diagnostic.
        self.expire_provider_cooldown()
        provider.status = 429
        provider.reply = {"error": {"message": RATIONALE}}
        self.api("POST", ADMIN + "/test", {}, expected=429)
        limited = self.status()
        self.assertEqual(limited["last_error"], "provider_rate_limited")
        self.assertEqual(limited["requests_today"], len(cases) + 1)
        self.assertEqual(len(provider.calls), len(cases) + 1)

    def test_truncated_review_keeps_last_failure_during_automatic_retry(self):
        provider = self.configure(daily=2)
        record = self.seed(self.project())
        # Even a complete, actionable payload must be rejected on a length finish.
        action = {"action": "archive", "source": record["id"], "reason": RATIONALE}
        provider.reply = completion(action)
        provider.reply["choices"][0]["finish_reason"] = "length"
        self.api("POST", ADMIN + "/run", {})
        self.assertEqual(self.review()["anchor"], record["id"])
        failed = self.wait_for(lambda s: s["last_error"] and s["state"] != "running")
        self.assertEqual(failed["pending"], 1)
        self.assertIsNone(failed["last_success_at"])
        self.assertEqual(failed["requests_today"], 1)
        self.assertEqual((failed["input_tokens"], failed["output_tokens"]), (127, 19))
        self.assertEqual(self.read(record), record)
        self.api("POST", ADMIN + "/run", {}, expected=503)
        self.assertEqual(len(provider.calls), 1)

        # Startup polls due work immediately, without an owner run or a real backoff.
        self.lab.stop()
        self.expire_provider_cooldown(record["id"])
        provider.reply = completion(SKIP)
        provider.reply["choices"][0]["message"]["reasoning_content"] = RATIONALE
        provider.arrived.clear()
        provider.release.clear()
        try:
            self.lab.start()
            self.assertEqual(self.review(1)["anchor"], record["id"])
            running = self.status()
            self.assertEqual(running["state"], "running")
            self.assertEqual(running["requests_today"], 2)
            self.assertIsNone(running["last_success_at"])
        finally:
            provider.release.set()
        done = self.wait_for(lambda s: s["last_success_at"] and s["state"] != "running")
        self.assertIsNone(done["last_error"])
        self.assertEqual(done["pending"], 0)
        self.assertEqual((done["input_tokens"], done["output_tokens"]), (254, 38))
        self.assertEqual(done["requests_today"], 2)
        self.api("POST", ADMIN + "/run", {}, expected=429)
        self.assertEqual(len(provider.calls), 2)
        self.assertEqual(self.read(record), record)
        self.assertEqual(self.activity(), [])
        self.assertNotIn(RATIONALE, json.dumps([failed, running, done]) + self.lab.log.read_text())
        for status in (failed, running):
            self.assertEqual(status["last_error"], "invalid_provider_response")
            self.assertEqual(status.get("last_error_detail"), "truncated")

    def test_provider_throttling_is_redacted_and_does_not_consume_work(self):
        provider = self.configure()
        record = self.seed(self.project())
        provider.status = 429
        provider.reply = {"error": {"message": f"{SECRET} {KEY} {record['content']}"}}
        self.cli("run")
        self.assertEqual(self.review()["anchor"], record["id"])
        limited = self.wait_for(lambda s: s["state"] == "rate_limited")
        self.assertEqual(limited["pending"], 1)
        self.assertTrue(limited["last_error"])
        self.assertEqual(limited["requests_today"], 1)
        self.assertEqual(len(provider.calls), 1)
        self.assertEqual(self.read(record), record)
        for value in (KEY, SECRET, record["content"]):
            self.assertNotIn(value, json.dumps(limited) + self.lab.log.read_text())

    def test_daily_cap_survives_restart_and_leaves_another_scope_pending(self):
        provider = self.configure(daily=1)
        for name in ("One", "Two"):
            self.seed(self.project(name))
        self.cli("run")
        self.review()
        limited = self.wait_for(lambda s: s["state"] == "rate_limited" and s["last_success_at"])
        self.assertEqual(limited["pending"], 1)
        self.assertEqual(limited["daily_requests"], 1)
        self.lab.stop()
        self.lab.start()
        self.assertEqual(self.status()["requests_today"], 1)
        self.assertEqual(self.status()["state"], "rate_limited")
        for action in ("run", "reorganize", "test"):
            self.api("POST", ADMIN + "/" + action, {}, expected=429)
        self.assertEqual(len(provider.calls), 1)

    def test_oversized_memory_is_withheld_in_full_without_starving_small_one(self):
        provider = self.configure(window=4096, output=512)
        project = self.project()
        oversized = self.seed(project, "Ledger large", content="withheld " + "雪" * 8000)
        small = self.seed(project, "Ledger small")
        self.cli("run")
        review = self.review(output=512)
        self.assertEqual(review["anchor"], small["id"])
        self.assertEqual([m["content"] for m in review["memories"]], [small["content"]])
        self.wait_for(lambda s: s["last_success_at"] and s["state"] != "running")
        self.assertNotIn(oversized["id"], json.dumps(provider.calls))
        self.assertNotIn("withheld", json.dumps(provider.calls))
        self.assertEqual(self.read(oversized), oversized)
