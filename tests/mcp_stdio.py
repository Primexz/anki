"""Small synchronous MCP client with bounded waits for JSON-RPC over stdio."""

import json
import queue
import subprocess
import threading
import time


class Mcp:
    def __init__(self, lab, *, cwd=None, extra=None):
        self.process = subprocess.Popen(
            [lab.binary, "mcp"], env={**lab.env, **(extra or {})},
            cwd=cwd or lab.work, text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        self.messages = queue.Queue()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()
        self.seq = 0

    def _read(self):
        for line in self.process.stdout:
            self.messages.put(line)
        self.messages.put(None)

    def close(self):
        try:
            self.process.stdin.close()
            try:
                self.process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        finally:
            self.reader.join(timeout=2)
            self.process.stdout.close()

    def initialize(self):
        info = self.request("initialize", {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "anki-blackbox", "version": "1.0.0"},
        })
        self.request("notifications/initialized", {}, notify=True)
        return info

    def request(self, method, params, notify=False):
        msg = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            self.seq += 1
            msg["id"] = self.seq
        self.process.stdin.write(json.dumps(msg) + "\n")
        self.process.stdin.flush()
        if notify:
            return
        deadline = time.monotonic() + 10
        while True:
            try:
                line = self.messages.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise TimeoutError(f"MCP timeout in {method}") from None
            if line is None:
                raise AssertionError(f"MCP exited during {method}")
            result = json.loads(line)
            if result["jsonrpc"] != "2.0":
                raise AssertionError("Invalid JSON-RPC version")
            if "id" not in result and "method" in result:
                continue
            if result.get("id") != self.seq or "error" in result:
                raise AssertionError(f"Bad MCP reply to {method}: {result}")
            return result["result"]

    def call(self, name, arguments, error=False):
        result = self.request("tools/call", {"name": name, "arguments": arguments})
        if bool(result.get("isError")) != error:
            raise AssertionError(f"Unexpected {name} result: {result}")
        text = result["content"][0]["text"]
        return text if error else json.loads(text)
