"""Owner project CLI against an isolated server and scripted race responses."""

from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import select
import subprocess
import threading
import unittest

from anki_lab import Instance


PROJECTS = "/api/1.0/projects"
ID = "prj_target"
PATH = f"{PROJECTS}/{ID}"
PROJECT = {"id": ID, "name": "Shared"}
COUNTS = {"active": 2, "archived": 3, "superseded": 4, "total": 9}
PREVIEW = {**PROJECT, "counts": COUNTS, "preview_token": "reviewed"}
DELETED = {"id": ID, "counts": COUNTS, "deleted": True}
OWNER = "anki_owner_test"
AGENT = "anki_agent_test"
QUOTED = '-Team "A"'


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self):
        data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.calls.append((self.command, self.path, json.loads(data) if data else None,
                                  self.headers.get("Authorization")))
        status, response = self.server.replies.pop(0) if self.server.replies else (500, {})
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(response).encode())

    do_GET = do_PATCH = do_DELETE = respond


class ProjectCliTests(unittest.TestCase):
    def setUp(self):
        # Use the lab's disposable home without starting a real Anki server.
        self.lab = Instance()
        self.addCleanup(self.lab.close)
        self.lab.home.mkdir(mode=0o700)
        for file, value in [("owner.token", OWNER), ("agent.token", AGENT)]:
            path = self.lab.home / file
            path.write_text(value)
            path.chmod(0o600)
        self.binding = self.lab.work / ".anki.toml"
        self.binding.write_text('[project]\nid="prj_other"\n')

        self.server = HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(self.server.server_close)
        self.server.calls = []
        self.server.replies = []
        self.lab.env["ANKI_URL"] = f"http://127.0.0.1:{self.server.server_port}"
        thread = threading.Thread(target=self.server.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.server.shutdown)

    def cli(self, *args, error=None, token=None):
        result = self.lab.cli("project", *args, "--json", success=error is None,
                              extra={"ANKI_TOKEN": token} if token else {})
        if error is None:
            self.assertEqual(result.stderr, "")
            return json.loads(result.stdout)
        self.assertEqual(result.stdout, "")
        failure = json.loads(result.stderr)["error"]
        self.assertEqual(failure["code"], error, failure)
        return failure["message"]

    def test_rename_checks_current_name_by_id_and_refetches_only_on_explicit_retry(self):
        other = {"id": "prj_other", "name": ID}
        renamed = {"id": ID, "name": "SHARED"}
        self.server.replies = [
            (200, {"projects": [other, PROJECT]}),
            (409, {"error": {"code": "conflict", "message": "Name changed"}}),
            (200, {"projects": [other, {"id": ID, "name": "Updated"}]}),
            (200, renamed),
        ]
        args = ("rename", ID, " SHARED ")
        self.assertEqual(self.cli(*args, error="conflict"), "Name changed")
        self.assertEqual(len(self.server.calls), 2)
        self.assertEqual(self.cli(*args), renamed)
        expected = []
        for name in ("Shared", "Updated"):
            expected.extend([
                ("GET", PROJECTS, None, f"Bearer {OWNER}"),
                ("PATCH", PATH, {"name": "SHARED", "expected_name": name}, f"Bearer {OWNER}"),
            ])
        self.assertEqual(self.server.calls, expected)
        self.assertEqual(self.binding.read_text(), '[project]\nid="prj_other"\n')

    def test_no_name_lookup_or_implicit_binding(self):
        self.server.replies = [(200, {"projects": [PROJECT]})]
        self.cli("rename", "Shared", "Other", error="not_found")
        self.cli("rename", ID, error="usage")
        self.cli("delete", "--preview", error="usage")
        self.cli("delete", "../other", "--preview", error="cli_error")
        self.assertEqual(self.server.calls, [("GET", PROJECTS, None, f"Bearer {OWNER}")])

    def test_preview_and_noninteractive_retry_preserve_confirmation(self):
        self.server.replies = [
            (200, PREVIEW),
            (409, {"error": {"code": "stale_preview", "message": "Stale preview"}}),
            (200, {**PREVIEW, "preview_token": "fresh"}),
            (200, DELETED),
        ]
        args = ("delete", ID)
        self.assertEqual(self.cli(*args, "--preview"), PREVIEW)
        self.assertEqual(self.cli(*args, "--confirm-name", "Shared", "--preview-token", "reviewed",
                                  error="stale_preview"), "Stale preview")
        self.assertEqual(len(self.server.calls), 2)
        fresh = self.cli(*args, "--preview")
        self.assertEqual(self.cli(*args, "--confirm-name", fresh["name"],
                                  "--preview-token", fresh["preview_token"]), DELETED)
        expected = []
        for token in ("reviewed", "fresh"):
            expected.extend([
                ("GET", PATH + "/deletion-preview", None, f"Bearer {OWNER}"),
                ("DELETE", PATH, {"confirm_name": "Shared", "preview_token": token}, f"Bearer {OWNER}"),
            ])
        self.assertEqual(self.server.calls, expected)
        self.assertTrue(self.binding.exists())

    def test_leading_hyphen_and_quotes(self):
        renamed = {"id": ID, "name": QUOTED}
        self.server.replies = [(200, {"projects": [PROJECT]}), (200, renamed), (200, DELETED)]
        result = self.lab.cli("--json", "project", "rename", ID, "--", QUOTED)
        self.assertEqual(json.loads(result.stdout), renamed)
        self.assertEqual(self.cli("delete", ID, f"--confirm-name={QUOTED}",
                                  "--preview-token", "reviewed"), DELETED)
        self.assertEqual(self.server.calls[1][2], {"name": QUOTED, "expected_name": "Shared"})
        self.assertEqual(self.server.calls[2][2], {"confirm_name": QUOTED, "preview_token": "reviewed"})

    def test_unsafe_or_incomplete_deletion_is_rejected(self):
        for flags in [
            ("--confirm-name", "Shared"), ("--preview-token", "token"),
            ("--preview", "--confirm-name", "Shared", "--preview-token", "token"),
            ("--confirm-name", "", "--preview-token", "token"),
        ]:
            self.cli("delete", ID, *flags, error="usage")
        self.assertIn("--preview", self.cli("delete", ID, error="cli_error"))
        result = self.lab.cli("project", "delete", ID, stdin="Shared\n", success=False)
        self.assertIn("--confirm-name", result.stderr)
        self.assertEqual(self.server.calls, [])

    def test_owner_only_and_client_surface(self):
        client = Path(os.environ.get("ANKI_CLIENT_BIN", self.lab.binary.with_name("anki-client"))).resolve()
        for args in [("rename", ID, "Next"), ("delete", ID, "--preview"),
                     ("delete", ID, "--confirm-name", "Shared", "--preview-token", "token")]:
            self.assertIn("owner", self.cli(*args, token=AGENT, error="cli_error"))
            result = subprocess.run([client, "--json", "project", *args], env=self.lab.env,
                                    cwd=self.lab.work, capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(json.loads(result.stderr)["error"]["code"], "usage")
        self.server.replies = [(200, {"projects": [PROJECT]})]
        self.assertEqual(self.cli("list", token=AGENT), {"projects": [PROJECT]})
        (self.lab.home / "owner.token").unlink()
        self.assertIn("owner.token", self.cli("delete", ID, "--preview", error="cli_error"))
        self.assertEqual(self.server.calls, [("GET", PROJECTS, None, f"Bearer {AGENT}")])

    def test_preview_must_match_requested_id(self):
        self.server.replies = [(200, {**PREVIEW, "id": "prj_other"})]
        self.assertIn("project ID", self.cli("delete", ID, "--preview", error="cli_error"))
        self.assertEqual(len(self.server.calls), 1)

    @unittest.skipUnless(hasattr(os, "openpty"), "requires a terminal")
    def test_interactive_confirmation_is_exact(self):
        for typed in (QUOTED.lower(), QUOTED + " ", QUOTED):
            self.server.replies = [(200, {**PREVIEW, "name": QUOTED}), (200, DELETED)]
            self.server.calls.clear()
            master, slave = os.openpty()
            try:
                os.write(master, (typed + "\n").encode())
                result = subprocess.run([self.lab.binary, "project", "delete", ID],
                                        cwd=self.lab.work, env=self.lab.env, timeout=10,
                                        stdin=slave, stderr=slave, stdout=subprocess.PIPE)
                chunks = []
                while select.select([master], [], [], 0)[0]:
                    chunks.append(os.read(master, 4096))
                prompt = b"".join(chunks).decode()
            finally:
                os.close(master)
                os.close(slave)
            for text in (f"Project name: {QUOTED}", ID, "9 memories", "2 active", "3 archived", "4 superseded",
                         "irreversible", "exact project name"):
                self.assertIn(text, prompt)
            self.assertNotIn(PREVIEW["preview_token"], prompt)
            self.assertEqual(self.server.calls[0], ("GET", PATH + "/deletion-preview", None, f"Bearer {OWNER}"))
            if typed != QUOTED:
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(len(self.server.calls), 1)
            else:
                self.assertEqual(result.returncode, 0)
                self.assertEqual(json.loads(result.stdout), DELETED)
                self.assertEqual(self.server.calls[1:], [
                    ("DELETE", PATH, {"confirm_name": QUOTED, "preview_token": "reviewed"}, f"Bearer {OWNER}"),
                ])


class ProjectAcceptanceTests(unittest.TestCase):
    def test_owner_round_trip(self):
        with Instance() as lab:
            def cli(*args, error=None):
                result = lab.cli("--json", *args, success=error is None)
                if error is not None:
                    self.assertEqual(result.stdout, "")
                    self.assertEqual(json.loads(result.stderr)["error"]["code"], error)
                    return
                self.assertEqual(result.stderr, "")
                return json.loads(result.stdout)

            project = cli("project", "init", "Shared")["id"]
            binding = lab.work / ".anki.toml"
            original = binding.read_bytes()
            shared = cli("remember", "--shared", "Survives project deletion.")["id"]
            lab.request("POST", "/projects", {"name": "Taken"})
            rename = ("project", "rename", project)
            cli(*rename, "taken", error="conflict")
            self.assertEqual(cli(*rename, " SHARED ")["name"], "SHARED")
            self.assertEqual(cli(*rename, "--", QUOTED), {"id": project, "name": QUOTED})
            memory = cli("remember", "Remove this project memory.")
            self.assertEqual(memory["project_id"], project)
            delete = ("project", "delete", project)
            preview = cli(*delete, "--preview")
            self.assertEqual(preview["counts"], {"active": 1, "archived": 0, "superseded": 0, "total": 1})
            cli(*delete, f"--confirm-name={QUOTED} ", "--preview-token", preview["preview_token"],
                error="invalid_request")
            cli("edit", memory["id"], "--title", "Changed since preview")
            confirm = (*delete, f"--confirm-name={QUOTED}", "--preview-token")
            cli(*confirm, preview["preview_token"], error="stale_preview")
            fresh = cli(*delete, "--preview")
            self.assertEqual(fresh["counts"], preview["counts"])
            self.assertNotEqual(fresh["preview_token"], preview["preview_token"])
            self.assertEqual(cli(*confirm, fresh["preview_token"]),
                             {"id": project, "deleted": True, "counts": fresh["counts"]})
            cli(*delete, "--preview", error="not_found")
            cli("get", memory["id"], error="not_found")
            self.assertEqual(cli("get", shared)["id"], shared)
            self.assertEqual(binding.read_bytes(), original)
            cli("doctor", error="cli_error")


if __name__ == "__main__":
    unittest.main()
