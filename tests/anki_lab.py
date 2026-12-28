"""Private, ephemeral Anki instance shared by blackbox tests and benchmarks."""

import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
OWNER = object()


def binary():
    path = Path(os.environ.get("ANKI_BIN", ROOT / "target/debug/anki-full")).resolve()
    if not path.is_file() or not os.access(path, os.X_OK):
        raise FileNotFoundError(f"Build anki-full first or set ANKI_BIN (missing {path})")
    return path


def unused_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Instance:
    def __init__(self, *, automation=None):
        self.automation = automation
        self.binary = binary()
        self.temp = tempfile.TemporaryDirectory(prefix="anki-qa-")
        self.root = Path(self.temp.name).resolve()
        self.home = self.root / ".anki"
        self.work = self.root / "repo"
        self.work.mkdir()
        self.port = unused_port()
        self.bind = f"127.0.0.1:{self.port}"
        self.url = "http://" + self.bind
        self.process = None
        self.conn = None
        self.log = self.root / "server.log"
        # Deliberately do not inherit credentials, proxy settings or config.
        self.env = {
            "PATH": os.defpath,
            "HOME": str(self.root),
            "CODEX_HOME": str(self.root / ".codex"),
            "CLAUDE_CONFIG_DIR": str(self.root / ".claude"),
            "RUST_LOG": "warn",
            "TMPDIR": str(self.root),
            "XDG_CONFIG_HOME": str(self.root / ".config"),
            "XDG_CACHE_HOME": str(self.root / ".cache"),
            "XDG_DATA_HOME": str(self.root / ".local/share"),
            "ANKI_HOME": str(self.home),
            "ANKI_URL": self.url,
            "NO_COLOR": "1",
        }

    def __enter__(self):
        try:
            self.cli("init")
            self.owner = (self.home / "owner.token").read_text().strip()
            if not self.owner:
                raise AssertionError("init created an empty credential")
            (self.home / "config.toml").write_text(
                f'[server]\nbind = "{self.bind}"\n[client]\nurl = "{self.url}"\n'
                '[backup]\nenabled = false\n'
                '[hooks]\ntimeout_ms = 3000\nsession_budget = 800\nprompt_budget = 600\n'
            )
            if self.automation is not None:
                with (self.home / "config.toml").open("a") as config:
                    config.write(f'[automation]\nmode = "{self.automation}"\n')
            self.start()
            return self
        except BaseException:
            self.close()
            raise

    def close(self):
        try:
            self.stop()
        finally:
            self.temp.cleanup()

    def __exit__(self, *exc):
        self.close()

    def cli(self, *args, stdin="", extra=None, cwd=None, success=True):
        result = subprocess.run(
            [self.binary, *args], input=stdin, capture_output=True, text=True,
            env={**self.env, **(extra or {})}, cwd=cwd or self.work, timeout=30,
        )
        if (result.returncode == 0) != success:
            raise AssertionError(
                f"anki {args[0]} exited {result.returncode}: {result.stderr[:800]}"
            )
        return result

    def start(self, timeout=15):
        if self.process is not None:
            raise RuntimeError("Server already running")
        with self.log.open("ab") as log:
            self.process = subprocess.Popen(
                [self.binary, "serve", "--bind", self.bind],
                env=self.env, cwd=self.work, stdin=subprocess.DEVNULL,
                stdout=log, stderr=log,
            )
        deadline = time.monotonic() + timeout
        while self.process.poll() is None and time.monotonic() < deadline:
            try:
                self.request("GET", "/projects", timeout=1)
                return
            except (OSError, http.client.HTTPException):
                time.sleep(0.005)
        raise RuntimeError(f"Server failed to start: {self.log.read_text()[-1200:]}")

    def stop(self):
        if self.conn is not None:
            self.conn.close()
            self.conn = None
        if self.process is not None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
            self.process = None

    def request(self, method, path, body=None, *, token=OWNER, headers=None,
                revision=None, key=None, expected=range(200, 300), timeout=30):
        fields = {"Accept": "application/json"}
        if token is OWNER:
            token = self.owner
        if token is not None:
            fields["Authorization"] = "Bearer " + token
        if revision is not None:
            fields["If-Match"] = f'"{revision}"'
        if method == "POST" and path in ("/memories", "/maintenance/merge"):
            fields["Idempotency-Key"] = key or str(uuid.uuid4())
        if body is not None:
            fields["Content-Type"] = "application/json"
        fields.update(headers or {})
        if self.conn is None or self.conn.timeout != timeout:
            if self.conn is not None:
                self.conn.close()
            self.conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout)
        try:
            self.conn.request(method, "/api/1.0" + path,
                              None if body is None else json.dumps(body), fields)
            response = self.conn.getresponse()
            self.headers = response.headers
            data = response.read()
            # Auth and routing can reject a request before reading its body.
            # Discard the socket before the next request, without replaying writes.
            if body is not None and response.status >= 400:
                self.conn.close()
                self.conn = None
        except BaseException:
            self.conn.close()
            self.conn = None
            raise
        if isinstance(expected, int):
            expected = (expected,)
        if response.status not in expected:
            detail = data[:400] if response.status >= 400 else b"unexpected success"
            raise AssertionError(
                f"{method} {path}: expected {expected}, got {response.status} {detail!r}"
            )
        value = json.loads(data) if data else None
        if response.status >= 400:
            error = value["error"]
            if not all(isinstance(error[k], str) and error[k] for k in ("code", "message")):
                raise AssertionError(f"Malformed error for {path}")
        return value
