"""Owner project management over HTTP, using a fresh disposable server per test."""

from contextlib import closing
import sqlite3
import unittest

from anki_lab import Instance
from test_acceptance import draft, ids


def confirmation(preview):
    return {"confirm_name": preview["name"], "preview_token": preview["preview_token"]}


class ProjectManagement(unittest.TestCase):
    def setUp(self):
        instance = Instance()
        self.lab = instance.__enter__()
        self.addCleanup(instance.close)
        self.api = self.lab.request
        self.project = self.api("POST", "/projects", {"name": "Orion"})
        self.pid = self.project["id"]
        self.path = "/projects/" + self.pid

    def projects(self):
        return self.api("GET", "/projects")["projects"]

    def memory(self, label, project):
        return self.api("POST", "/memories", draft(
            "Zenith " + label, project_id=project, references=[{"path": "src/lib.rs"}],
        ))["id"]

    def preview(self, name="Orion", *, active=0, archived=0, superseded=0, **auth):
        result = self.api("GET", self.path + "/deletion-preview", **auth)
        self.assertEqual((result["id"], result["name"]), (self.pid, name))
        self.assertEqual(result["counts"], {
            "active": active, "archived": archived, "superseded": superseded,
            "total": active + archived + superseded,
        })
        self.assertIsInstance(result["preview_token"], str)
        self.assertTrue(result["preview_token"])
        return result

    def delete(self, preview, **auth):
        result = self.api("DELETE", self.path, confirmation(preview), **auth)
        self.assertEqual(result, {"id": self.pid, "deleted": True, "counts": preview["counts"]})
        self.assertNotIn(self.pid, ids(self.projects()))

    def reject(self, status, method, path, body=None, *, code=None, **options):
        failure = self.api(method, path, body, expected=status, **options)
        codes = {400: "invalid_request", 401: "unauthorized", 403: "forbidden",
                 404: "not_found", 409: "conflict"}
        self.assertEqual(failure["error"]["code"], code or codes[status])

    def stale(self, preview, *, path=None):
        self.reject(409, "DELETE", path or self.path, confirmation(preview), code="stale_preview")

    def test_owner_only_and_session_origin(self):
        agent = self.api("POST", "/admin/credentials", {"name": "qa-agent"})["token"]
        rename = {"expected_name": "Orion", "name": "Atlas"}
        delete = confirmation(self.preview())
        for method, suffix, body in (("GET", "/deletion-preview", None),
                                     ("PATCH", "", rename), ("DELETE", "", delete)):
            for credential, status in ((None, 401), ("invalid", 401), (agent, 403)):
                with self.subTest(method=method, status=status):
                    self.reject(status, method, self.path + suffix, body, token=credential)
        self.assertEqual(self.projects(), [self.project])

        self.api("POST", "/session", {"token": self.lab.owner}, token=None,
                 headers={"Origin": self.lab.url})
        cookie = self.lab.headers["Set-Cookie"].split(";")[0]
        for method, body in (("PATCH", rename), ("DELETE", delete)):
            self.reject(403, method, self.path, body, token=None,
                        headers={"Cookie": cookie, "Origin": "https://example.invalid"})
        session = {"token": None, "headers": {"Cookie": cookie, "Origin": self.lab.url}}
        self.api("PATCH", self.path, rename, **session)
        self.delete(self.preview("Atlas", **session), **session)

    def test_rename_validation_collision_case_only_and_stale_name(self):
        other = self.api("POST", "/projects", {"name": "Atlas"})
        local = self.memory("local", self.pid)
        path = "/memories/" + local
        before = self.api("GET", path)
        for name in ("", "  ", "x" * 129, "invalid\nname"):
            with self.subTest(name=name):
                self.reject(400, "PATCH", self.path, {"name": name, "expected_name": "Orion"})
        self.reject(400, "PATCH", self.path, {"name": "New"})
        self.reject(409, "PATCH", self.path, {"name": "  aTLas ", "expected_name": "Orion"})
        self.assertCountEqual(self.projects(), [self.project, other])

        def rename(old, new):
            result = self.api("PATCH", self.path, {"name": new, "expected_name": old})
            self.assertEqual(result, {"id": self.pid, "name": new.strip()})
            self.assertCountEqual(self.projects(), [result, other])

        rename("Orion", "  ORION  ")
        self.reject(409, "PATCH", self.path, {"name": "Stale", "expected_name": "Orion"})
        rename("ORION", "  Orion Tools ")
        self.assertEqual(self.api("GET", path), before)
        self.assertEqual(self.api("GET", path + "/revisions")["revisions"], [before])
        hits = self.api("POST", "/search", {"query": "Zenith", "project": self.pid})
        self.assertEqual(ids(hits["results"]), {local})
        self.assertEqual(ids(self.api("GET", "/graph?project=" + self.pid)["nodes"]), {local})

    def test_exact_confirmation_and_empty_deletion(self):
        preview = self.preview()
        body = confirmation(preview)
        for field in body:
            self.reject(400, "DELETE", self.path, {k: v for k, v in body.items() if k != field})
        self.reject(400, "DELETE", self.path, {**body, "preview_token": " "})
        for name in ("", "orion", " Orion", "Orion ", "Other"):
            with self.subTest(name=name):
                self.reject(400, "DELETE", self.path, {**body, "confirm_name": name})
        self.assertEqual(self.projects(), [self.project])
        self.delete(preview)
        self.reject(404, "GET", self.path + "/deletion-preview")
        self.reject(404, "DELETE", self.path, body)
        self.reject(404, "PATCH", self.path, {"name": "Gone", "expected_name": "Orion"})

        # A newly created project with the same name and counts has a different identity.
        replacement = self.api("POST", "/projects", {"name": "Orion"})
        self.stale(preview, path="/projects/" + replacement["id"])
        self.assertEqual(self.projects(), [replacement])

    def test_preview_tracks_name_and_membership(self):
        preview = self.preview()
        self.api("PATCH", self.path, {"name": "ORION", "expected_name": "Orion"})
        self.stale({**preview, "name": "ORION"})
        empty = self.preview("ORION")
        first = self.memory("original", self.pid)
        self.stale(empty)
        one = self.preview("ORION", active=1)
        self.api("DELETE", "/memories/" + first, revision=1)
        replacement = self.memory("replacement", self.pid)
        self.stale(one)
        self.assertEqual(self.api("GET", "/memories/" + replacement)["revision"], 1)
        self.delete(self.preview("ORION", active=1))

    def test_same_counts_reject_revision_and_graph_changes(self):
        local = self.memory("local", self.pid)
        shared = self.memory("shared", None)
        before = self.preview(active=1)
        updated = self.api("PATCH", "/memories/" + local, {"content": "Edited"}, revision=1)
        self.stale(before)
        edited = self.preview(active=1)
        edge = {"source": shared, "target": local, "relation": "references"}
        self.api("POST", "/relations", edge)
        self.stale(edited)
        self.assertIn(edge, self.api("GET", "/graph/overview")["edges"])
        self.api("DELETE", "/relations", edge)
        # Restoring identical edges must not revive the earlier graph version.
        self.stale(edited)
        self.assertEqual(self.api("GET", "/memories/" + local), updated)
        current = self.preview(active=1)
        self.api("PATCH", "/memories/" + shared, {"title": "Unrelated"}, revision=1)
        self.delete(current)
        self.assertEqual(self.api("GET", "/memories/" + shared)["title"], "Unrelated")

    def test_named_shared_project_all_statuses_and_cross_scope_cleanup(self):
        self.api("PATCH", self.path, {"name": "Shared", "expected_name": "Orion"})
        other = self.api("POST", "/projects", {"name": "Atlas"})
        shared = self.memory("shared", None)
        remote = self.memory("remote", other["id"])
        survivors = {m: self.api("GET", "/memories/" + m) for m in (shared, remote)}
        current = self.memory("current", self.pid)
        old = self.memory("outdated", self.pid)
        archived = self.memory("archived", self.pid)
        self.api("POST", "/memories/" + archived + "/archive", {}, revision=1)
        supersedes = {"source": current, "target": old, "relation": "supersedes"}
        self.api("POST", "/relations", {**supersedes, "source_revision": 1, "target_revision": 1})
        kept = {"source": remote, "target": shared, "relation": "references"}
        incoming = {**kept, "target": current}
        outgoing = {**kept, "source": current}
        for edge in (kept, incoming, outgoing):
            self.api("POST", "/relations", edge)

        def search():
            return ids(self.api("POST", "/search", {"query": "Zenith", "all_projects": True})["results"])

        self.assertEqual(search(), {shared, remote, current})
        self.assertCountEqual(self.api("GET", "/graph/overview")["edges"],
                              [kept, incoming, outgoing, supersedes])
        self.delete(self.preview("Shared", active=1, archived=1, superseded=1))
        self.assertEqual(self.projects(), [other])
        for removed in (current, old, archived):
            self.reject(404, "GET", "/memories/" + removed)
            self.reject(404, "GET", "/memories/" + removed + "/revisions")
        for mid, original in survivors.items():
            self.assertEqual(self.api("GET", "/memories/" + mid), original)
            history = self.api("GET", "/memories/" + mid + "/revisions")
            self.assertEqual(history["revisions"], [original])
        self.assertEqual(search(), set(survivors))
        self.assertEqual(ids(self.api("GET", "/memories?status=all&all_projects=true")["memories"]),
                         set(survivors))
        for route in ("/graph/overview", "/graph?all_projects=true"):
            graph = self.api("GET", route)
            self.assertEqual(ids(graph["nodes"]), set(survivors))
            self.assertEqual(graph["edges"], [kept])
        with closing(sqlite3.connect(self.lab.home / "data/anki.db")) as db:
            self.assertEqual(db.execute("PRAGMA foreign_key_check").fetchall(), [])
            for table in ("memory_revisions", "memory_tags", "memory_references", "search_sections"):
                rows = db.execute(f"SELECT DISTINCT memory_id FROM {table}")
                self.assertEqual({row[0] for row in rows}, set(survivors), table)

    def test_restoring_a_moved_memory_requires_explicit_current_scope(self):
        other = self.api("POST", "/projects", {"name": "Atlas"})
        moved = []
        for label, destination in (("shared", None), ("other", other["id"])):
            path = "/memories/" + self.memory(label, self.pid)
            original = self.api("GET", path)
            current = self.api("PATCH", path, {"project_id": destination, "content": "Moved"},
                               revision=original["revision"])
            moved.append((path, original, current))
        self.delete(self.preview())
        for path, original, current in moved:
            with self.subTest(destination=current["project_id"]):
                body = {"revision": original["revision"]}
                self.reject(409, "POST", path + "/restore", body, revision=current["revision"],
                            code="restore_project_missing")
                self.assertEqual(self.api("GET", path), current)
                restored = self.api("POST", path + "/restore", {**body, "keep_current_project": True},
                                    revision=current["revision"])
                self.assertEqual(restored["revision"], current["revision"] + 1)
                self.assertEqual(restored["content"], original["content"])
                self.assertEqual(restored["project_id"], current["project_id"])
                self.assertEqual(self.projects(), [other])

    def merge(self, project):
        # Create the target first so a naive iteration can hit its protected redirect.
        target = self.memory("target", project)
        source = self.memory("source", project)
        merge = {"source": source, "target": target, "source_revision": 1, "target_revision": 1,
                 "content": "Merged Zenith policy"}
        preview = self.api("POST", "/maintenance/merge", {**merge, "preview": True})
        result = self.api("POST", "/maintenance/merge", {
            **merge, "preview": False, "preview_token": preview["preview_token"],
        })
        self.assertEqual(self.api("GET", "/memories/" + source)["id"], target)
        return source, target, result["target_revision"]

    def test_incoming_shared_redirect_blocks_entire_delete(self):
        local = self.memory("local", self.pid)
        source, target, revision = self.merge(None)
        moved = self.api("PATCH", "/memories/" + target, {"project_id": self.pid}, revision=revision)
        before = self.preview(active=2)
        self.reject(409, "DELETE", self.path, confirmation(before))
        self.assertEqual(self.projects(), [self.project])
        self.assertEqual(self.preview(active=2), before)
        self.assertEqual(self.api("GET", "/memories/" + local)["project_id"], self.pid)
        self.assertEqual(self.api("GET", "/memories/" + target), moved)
        self.assertEqual(self.api("GET", "/memories/" + source), {**moved, "redirected_from": source})

    def test_outgoing_redirect_never_deletes_the_shared_target(self):
        source, target, revision = self.merge(self.pid)
        path = "/memories/" + target
        shared = self.api("PATCH", path, {"project_id": None}, revision=revision)
        history = self.api("GET", path + "/revisions")
        self.delete(self.preview(superseded=1))
        self.reject(404, "GET", "/memories/" + source)
        self.assertEqual(self.api("GET", path), shared)
        self.assertEqual(self.api("GET", path + "/revisions"), history)
        self.assertEqual(ids(self.api("POST", "/search", {"query": "Zenith"})["results"]), {target})

    def test_delete_merged_project_includes_redirect_source_and_target(self):
        source, target, _ = self.merge(self.pid)
        self.delete(self.preview(active=1, superseded=1))
        for mid in (source, target):
            self.reject(404, "GET", "/memories/" + mid)
