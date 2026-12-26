"""Checkout evidence stays local to the agent until an explicit, verified capture."""

import hashlib
import json
import re
import subprocess

from test_capture import DECISION, PREFERENCE
from test_maintenance import ADMIN, MaintenanceCase, completion


WRITE = {"path": "src/writer.rs", "symbol": "write_ledger"}
RULE = {**DECISION, "references": [WRITE], "importance": "high"}
BRANCH = "feat/ledger"
PRIVATE = ("private-source", "private-edit", "private-origin", "private-history",
           "private-author", "private-credential", "diff --git")


def size(value):
    return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode())


class GitFreshness(MaintenanceCase):
    def setUp(self):
        super().setUp()
        self.lab.env["GIT_CONFIG_NOSYSTEM"] = "1"
        self.src = self.checkout()
        self.writer = self.src / "writer.rs"
        self.writer.write_text("fn write_ledger() { immediate(); } // private-source\n")
        (self.src / "reader.rs").write_text("fn read_ledger() {}\n")
        self.git("symbolic-ref", "HEAD", "refs/heads/" + BRANCH)
        self.git("remote", "add", "origin", "file:///private-origin")
        self.git("add", "src")
        self.commit("Define the initial reader and writer for the disposable ledger.")
        self.head = self.git("rev-parse", "HEAD")
        env, self.requests, self.overrides = self.observe()
        self.lab.env.update(env)

    def git(self, *args):
        return subprocess.run(
            ["git", "-c", "user.name=private-author", "-c", "user.email=qa@example.invalid",
             "-c", "core.hooksPath=/dev/null", *args],
            cwd=self.src.parent, env=self.lab.env, check=True, timeout=10,
            capture_output=True, text=True,
        ).stdout.strip()

    def commit(self, body):
        self.git("commit", "-qm", "test: exercise private-history", "-m", body)

    def assert_private(self, *values):
        # Do not echo a leaking payload, even in a failing assertion.
        text = json.dumps(values)
        for marker in (*PRIVATE, str(self.lab.root), self.agent, self.lab.owner):
            self.assertFalse(marker in text, "Private fixture data escaped the checkout")

    def search(self, **args):
        page = self.client.call("anki_search", {"query": "SQLite", **args})
        self.assert_private(page)
        self.assertLessEqual(size(page), 3 * args.get("budget", 2000))
        for hit in page["results"]:
            self.assertNotIn("references", hit)
        return {hit["id"]: hit for hit in page["results"]}

    def test_edit_prompts_verification_then_scoped_correction(self):
        provider = self.configure(daily=1)
        self.lab.cli("hooks", "install", "codex")
        self.client = self.mcp(self.src)
        foreign = self.seed(self.project("Other"), "SQLite foreign", references=[WRITE])
        receipt = self.client.call("anki_capture", {"memories": [
            RULE, {**PREFERENCE, "title": "SQLite review style"},
        ]})
        original, shared = [self.api("GET", "/memories/" + mid) for mid in receipt["ids"]]
        mid = original["id"]
        ref, = original["references"]
        self.assert_private(self.requests, original, shared)
        digest = hashlib.sha256(self.writer.read_bytes()).hexdigest()
        self.assertEqual(ref, {**WRITE, "branch": BRANCH, "commit": self.head, "hash": digest})
        self.assertIsNone(shared["project_id"])
        self.assertEqual(shared["references"], [])
        self.requests.clear()
        before = self.status()["pending"]
        hits = self.search()
        self.assertEqual(set(hits), {mid, shared["id"]})
        self.assertEqual(hits[mid]["checkout"], "matches")
        self.assertNotIn("checkout", hits[shared["id"]])
        startup = self.hook("codex", "SessionStart", cwd=self.src, flag=None)
        initial = startup["hookSpecificOutput"]["additionalContext"]
        self.assertIn(mid, initial)
        self.assertIn("checkout=matches", initial)
        self.assertLessEqual(len(initial.encode()), 800 * 3)

        # A new warning must survive same-session deduplication at the same revision.
        self.writer.write_text("fn write_ledger() { deferred(); } // private-edit\n")
        hit = self.search()[mid]
        self.assertEqual(hit["checkout"], "changed")
        prompt = self.hook("codex", "UserPromptSubmit", cwd=self.src,
                           prompt="Please review SQLite private-prompt")
        context = prompt["hookSpecificOutput"]["additionalContext"]
        self.assertLessEqual(len(context.encode()), 600 * 3)
        self.assertIn(mid, context)
        self.assertIn("checkout=changed", context)
        self.assertRegex(context.lower(), r"verif|recheck|revalidat")
        self.assertIn("focus_ids", context)
        review_id, = re.findall(r"review_id=([0-9a-f-]{36})", context)
        self.assert_private(self.requests, initial, context)
        for field in (BRANCH, self.head, ref["hash"], WRITE["path"], WRITE["symbol"]):
            self.assertFalse(field in json.dumps([self.requests, initial, context, hits, hit]))
        reads = [(path, body) for path, body, _ in self.requests if path != "/status"]
        self.assertEqual([path for path, _ in reads], ["/search", "/recall"] * 2)
        for _, body in reads:
            self.assertIs(body["include_references"], True)
            self.assertLessEqual(set(body), {"query", "limit", "budget", "explain", "semantic",
                                             "project_name", "include_references", "startup"})
        self.assertEqual(self.read(original), original)
        self.assertEqual(self.status()["pending"], before)
        self.assertFalse(provider.calls)

        # Simulate the agent confirming the new rule. A separate maintenance
        # decision can now supersede the original while preserving its history.
        correction = {**RULE, "content": "Use deferred transactions for ledger writes."}
        args = {"review_id": review_id, "memories": [correction], "focus_ids": [hit["id"]]}
        saved = self.client.call("anki_capture", args)
        added, = saved["ids"]
        self.assertIsNone(self.stop("codex", cwd=self.src))
        sent, = [body for path, body, _ in self.requests if path == "/capture"]
        self.assertEqual(sent["focus_ids"], [mid])
        self.assertEqual(self.read(original), original)
        provider.reply = completion({"action": "link", "relation": "supersedes",
                                     "source": added, "target": mid,
                                     "reason": "The newly verified rule replaces the old one."})
        self.api("POST", ADMIN + "/run", {})
        review = self.review()
        evidence = {row["id"]: row for row in review["memories"]}
        self.assertEqual(set(evidence), {mid, added})
        self.assertEqual(evidence[added]["content"], correction["content"])
        new_digest = hashlib.sha256(self.writer.read_bytes()).hexdigest()
        self.assertEqual(evidence[added]["references"], [{**ref, "hash": new_digest}])
        done = self.wait_for(lambda s: s["links_created"] or s["last_error"])
        self.assertIsNone(done["last_error"], done["last_error_detail"])
        previous = self.read(original)
        self.assertEqual(previous["status"], "superseded")
        self.assertEqual(previous["content"], original["content"])
        self.assertEqual(previous["references"], original["references"])
        history = self.api("GET", f"/memories/{mid}/revisions")["revisions"]
        self.assertCountEqual(history, [original, previous])
        current = self.search()
        self.assertEqual(set(current), {added, shared["id"]})
        self.assertEqual(current[added]["checkout"], "matches")
        self.writer.write_text("fn write_ledger() { exclusive(); } // private-edit\n")
        # A retry after a restart must use the evidence bound to that review.
        self.assertEqual(self.mcp(self.src).call("anki_capture", args), saved)
        captures = [body for path, body, _ in self.requests if path == "/capture"]
        self.assertEqual(captures, [sent, sent])
        self.assertEqual(self.search()[added]["checkout"], "changed")
        again = self.hook("codex", "UserPromptSubmit", cwd=self.src, turn="next",
                          prompt="Please review SQLite private-prompt")
        warning = again["hookSpecificOutput"]["additionalContext"]
        self.assertIn(added, warning)
        self.assertNotIn(mid, warning)
        self.assertIn("checkout=changed", warning)
        self.assertIn("focus_ids", warning)
        self.assertLessEqual(len(warning.encode()), 600 * 3)
        self.assertEqual(self.read(original), previous)

        # The owner can reverse the link without losing the previous rule.
        successor = self.api("GET", f"/memories/{added}")
        self.api("DELETE", "/relations", {
            "source": added, "target": mid, "relation": "supersedes",
            "source_revision": successor["revision"], "target_revision": previous["revision"],
        })
        self.assertEqual(self.read(original)["status"], "active")
        self.assertIn(mid, self.search())
        self.assertEqual(self.read(shared), shared)
        self.assertEqual(self.read(foreign), foreign)
        self.assert_private(warning, self.requests, provider.calls, self.lab.log.read_text())

    def test_inflight_review_cannot_consume_a_later_correction(self):
        provider = self.configure()
        self.client = self.mcp(self.src)
        old, = self.client.call("anki_capture", {"memories": [RULE]})["ids"]
        provider.release.clear()
        self.api("POST", ADMIN + "/run", {})
        self.assertEqual(self.review()["anchor"], old)
        self.writer.write_text("fn write_ledger() { deferred(); } // private-edit\n")
        correction = {**RULE, "content": "Use deferred transactions for ledger writes."}
        new, = self.client.call("anki_capture", {
            "memories": [correction], "focus_ids": [old],
        })["ids"]

        # The first review saw only the old rule. Its skip must leave both
        # tickets available for a second review with the verified evidence.
        provider.arrived.clear()
        provider.release.set()
        done = self.wait_for(lambda s: s["last_success_at"] and s["state"] != "running")
        self.assertEqual(done["pending"], 2)
        self.api("POST", ADMIN + "/run", {})
        self.assertCountEqual([row["id"] for row in self.review(1)["memories"]], [old, new])
        self.wait_for(lambda s: s["pending"] == 0)
        self.assertEqual(self.activity(), [])
        self.assert_private(self.requests, provider.calls)

    def test_references_require_opt_in_and_matching_scope(self):
        project = self.project()
        local = self.seed(project, "SQLite writer", references=[WRITE])
        shared = self.seed(None, "SQLite shared", references=[WRITE])
        other = self.seed(self.project("Other"), "SQLite foreign", references=[WRITE])
        for path in ("/search", "/recall"):
            for scope, expected in (({"project": project}, [local, shared]),
                                    ({"project_name": "Ledger"}, [local, shared]),
                                    ({"all_projects": True}, [local, shared, other]),
                                    ({}, [shared])):
                for flag in ({}, {"include_references": False}, {"include_references": True}):
                    with self.subTest(path=path, scope=scope, flag=flag):
                        body = {"query": "SQLite", **scope, **flag}
                        hits = self.api("POST", path, body, token=self.agent)["results"]
                        self.assertCountEqual([h["id"] for h in hits], [m["id"] for m in expected])
                        for hit in hits:
                            if (flag.get("include_references") and not scope.get("all_projects")
                                    and hit["id"] == local["id"]):
                                self.assertEqual(hit["references"], [WRITE])
                            else:
                                self.assertNotIn("references", hit)

            body = {"query": "SQLite", "project": project, "include_references": True,
                    "budget": 64, "limit": 1}
            page = self.api("POST", path, body, token=self.agent)
            self.assertTrue(page["results"])
            self.assertLessEqual(size(page["results"]), 3 * body["budget"])
            self.assertLessEqual(page["budget"]["used"], body["budget"])

    def test_unrelated_commit_and_file_drift_in_one_live_session(self):
        self.client = self.mcp(self.src)
        reader = {**DECISION, "title": "SQLite reads", "content": "Read from the ledger snapshot.",
                  "references": [{"path": "src/reader.rs"}]}
        writer, stable = self.client.call("anki_capture", {"memories": [RULE, reader]})["ids"]
        (self.src / "docs.txt").write_text("Local notes\n")
        self.git("add", "src/docs.txt")
        self.commit("Add unrelated documentation to ensure existing code references remain valid.")
        self.assertNotEqual(self.git("rev-parse", "HEAD"), self.head)
        self.assertEqual(self.search()[writer]["checkout"], "matches")
        self.writer.write_text("fn replace_writer() {}\n")
        hits = self.search()
        self.assertEqual(hits[writer]["checkout"], "symbol_missing")
        self.assertEqual(hits[stable]["checkout"], "matches")
        self.assertEqual(next(iter(hits)), stable)
        self.writer.unlink()
        self.assertEqual(self.search()[writer]["checkout"], "missing")
        self.assertTrue(self.search(budget=128))
        self.assert_private(self.requests)

    def test_tracking_after_capture_cannot_prove_unchanged_contents(self):
        self.client = self.mcp(self.src)
        pending = self.src / "pending.rs"
        pending.write_text("fn flush() { immediate(); }\n")
        path = {"path": "src/pending.rs"}
        symbol = {**path, "symbol": "flush"}
        single, mixed = self.client.call("anki_capture", {"memories": [
            {**RULE, "references": [path]},
            {**RULE, "title": "SQLite flush", "content": "Flush pending writes immediately.",
             "references": [WRITE, symbol]},
        ]})["ids"]
        refs = self.api("GET", "/memories/" + mixed)["references"]
        self.assertIn("hash", refs[0])
        self.assertEqual(refs[1], symbol)
        self.git("add", "src/pending.rs")
        pending.write_text("fn flush() { deferred(); }\n")
        hits = self.search()
        for mid in (single, mixed):
            self.assertEqual(hits[mid]["checkout"], "unknown")
        report = json.loads(self.lab.cli("--json", "verify", mixed, cwd=self.src).stdout)
        self.assertEqual((report["stale"], report["incomplete"]), (0, 1))
        checked, partial = report["references"]
        self.assertEqual(checked["checkout"], "matches")
        self.assertEqual(partial["checkout"], "unknown")
        self.assertIn("no saved file hash", partial["issues"][0])
        pending.write_text("fn drain() {}\n")
        self.assertEqual(self.search()[mixed]["checkout"], "symbol_missing")
        pending.unlink()
        self.assertEqual(self.search()[single]["checkout"], "missing")

    def test_branch_commit_and_rename_hints(self):
        project = self.project()
        self.lab.cli("project", "use", project, cwd=self.src.parent)
        self.client = self.mcp(self.src)
        mid, = self.client.call("anki_capture", {"memories": [RULE]})["ids"]
        self.git("switch", "-qc", "fix/rename")
        self.assertEqual(self.search()[mid]["checkout"], "other_branch")
        self.git("mv", "src/writer.rs", "src/storage.rs")
        self.commit("Rename the writer without changing its contents to exercise move detection.")
        renamed = self.git("rev-parse", "HEAD")
        moved = self.seed(project, "SQLite move", references=[{**WRITE, "commit": self.head}])
        self.assertEqual(self.search()[moved["id"]]["checkout"], "moved")
        self.git("switch", "-q", BRANCH)
        future = self.seed(project, "SQLite future", references=[{**WRITE, "commit": renamed}])
        self.assertEqual(self.search()[future["id"]]["checkout"], "divergent")
        self.assertNotIn("checkout", self.search(all_projects=True)[mid])
        self.assert_private(self.requests)

    def test_legacy_search_retries_without_opt_in_and_discards_unsolicited_evidence(self):
        self.client = self.mcp(self.src)
        project = self.project()
        row = self.seed(project, "SQLite legacy")
        page = self.api("POST", "/search", {"query": "SQLite", "project": project})
        page["results"][0].update(references=[WRITE], checkout="matches")

        def legacy(body):
            if "include_references" in body:
                return 400, {"error": {"code": "invalid_request", "message": "Unexpected field"}}
            return 200, page

        self.overrides["/search"] = legacy
        hit = self.search()[row["id"]]
        self.assertNotIn("checkout", hit)
        first, retry = [body for path, body, _ in self.requests if path == "/search"]
        self.assertEqual(retry["budget"], 2000)
        self.assertEqual(first, {**retry, "budget": 4000, "include_references": True})
        self.assertEqual(retry["project_name"], "Ledger")
        self.assertNotIn("checkout", self.search(all_projects=True)[row["id"]])

    def test_unsafe_references_never_resolve_outside_checkout(self):
        self.client = self.mcp(self.src)
        outside = self.lab.work / "private.txt"
        outside.write_text("private-credential\n")
        (self.src / "link").symlink_to(outside)
        for path in (str(outside), "../private.txt"):
            error = self.client.call("anki_capture", {"memories": [
                {**RULE, "references": [{"path": path}]},
            ]}, error=True)
            self.assert_private(error)
        self.assertFalse(any(path == "/capture" for path, _, _ in self.requests))
        # Even a previously tracked path can be replaced by an escaping link.
        self.writer.unlink()
        self.writer.symlink_to(outside)
        for path in ("src/link", WRITE["path"], ".git/config"):
            note = {**RULE, "content": "Check SQLite metadata for " + path,
                    "references": [{"path": path}]}
            mid, = self.client.call("anki_capture", {"memories": [note]})["ids"]
            self.assertEqual(self.api("GET", "/memories/" + mid)["references"], note["references"])
            self.assertEqual(self.search()[mid]["checkout"], "unknown")
        self.assert_private(self.requests, self.lab.log.read_text())
