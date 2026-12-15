"""Cross-platform stdio client for the Offload workspace fixtures."""
import hashlib
import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import tempfile
import threading
import time

import psutil


ORACLE = Path(__file__).with_name("oracle.mjs")
PROTOCOL = "2025-11-25"
REPLY_LIMIT = 8 * 1024 * 1024


def file_sha256(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def fixture_environment(scratch, *, native, flags=None):
    """Keep real Kvalah and user credential settings out of both processes."""
    scratch.mkdir(parents=True, exist_ok=True)
    env = {
        name: value
        for name in ("SystemRoot", "WINDIR", "SystemDrive", "ComSpec", "PATHEXT")
        if (value := os.environ.get(name))
    }
    env.update({
        "PATH": "" if native else os.environ.get("PATH", ""),
        "LANG": "C.UTF-8",
        "HOME": str(scratch),
        "USERPROFILE": str(scratch),
        "APPDATA": str(scratch),
        "LOCALAPPDATA": str(scratch),
        "XDG_CACHE_HOME": str(scratch),
        "TEMP": str(scratch),
        "TMP": str(scratch),
        "TMPDIR": str(scratch),
    })
    env.update(flags or {})
    if native and shutil.which("node", path=env["PATH"]) is not None:
        raise AssertionError("Node unexpectedly resolves in the native server's PATH")
    return env


class Client:
    def __init__(self, command, workspace, scratch, *, native, flags=None):
        self.native = native
        self._env = fixture_environment(scratch, native=native, flags=flags)
        self._command = (
            [str(command), "--workspace", str(workspace)] if native else
            [str(command), str(ORACLE), str(workspace), str(scratch)]
        )
        self._stderr = None
        self._process = None
        self._reader = None
        self._messages = queue.Queue()
        self._stash = {}
        self._next = 0

    def __enter__(self):
        self._stderr = tempfile.TemporaryFile()
        try:
            self._process = subprocess.Popen(
                self._command, cwd=self._env["TMP"], env=self._env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self._stderr,
            )
            self.proc = psutil.Process(self._process.pid)
            self._reader = threading.Thread(target=self._read, daemon=True)
            self._reader.start()
            self.initialized = self.request("initialize", {
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "kvalah-test-fixture", "version": "1"},
            })["result"]
            assert self.initialized["protocolVersion"] == PROTOCOL, self.initialized
            self.notify("notifications/initialized")
            return self
        except BaseException:
            self._close(check=False)
            raise

    def __exit__(self, exc_type, exc, tb):
        self._close(check=exc_type is None)

    def _read(self):
        try:
            while line := self._process.stdout.readline(REPLY_LIMIT + 1):
                if len(line) > REPLY_LIMIT:
                    raise AssertionError("Oversized MCP response")
                self._messages.put(json.loads(line))
        except Exception as exc:
            self._messages.put(exc)
        finally:
            self._messages.put(None)

    def _close(self, *, check):
        try:
            if self._process is not None:
                try:
                    self._process.stdin.close()
                except BrokenPipeError:
                    pass
                try:
                    outcome = self._process.wait(timeout=6)
                except subprocess.TimeoutExpired:
                    self._process.kill()
                    self._process.wait(timeout=4)
                    if check:
                        raise AssertionError("MCP did not terminate on stdio EOF")
                else:
                    if check and outcome != 0:
                        raise AssertionError(f"MCP exited {outcome}: {self.stderr_tail()}")
        finally:
            if self._reader is not None:
                self._reader.join(timeout=2)
            if self._process is not None:
                self._process.stdout.close()
            if self._stderr is not None:
                self._stderr.close()

    def stderr_tail(self):
        self._stderr.seek(0, os.SEEK_END)
        self._stderr.seek(max(0, self._stderr.tell() - 1600))
        return self._stderr.read().decode("utf-8", errors="replace")

    def raw(self, line):
        self._process.stdin.write(line + b"\n")
        self._process.stdin.flush()

    def send_burst(self, method, calls, cancel):
        """One pipe write avoids yielding the producer between each RPC."""
        ids = []
        frames = []
        for args in calls:
            self._next += 1
            ids.append(self._next)
            frames.append({"jsonrpc":"2.0","method":method,"params":args,"id":self._next})
        for i in cancel:
            frames.append({"jsonrpc":"2.0","method":"notifications/cancelled",
                           "params":{"requestId":ids[i]}})
        payload = b"\n".join(json.dumps(f, separators=(",",":")).encode() for f in frames)
        assert len(payload) < 4096
        self.raw(payload)
        return ids

    def send(self, method, params=None):
        self._next += 1
        message = {"jsonrpc": "2.0", "id": self._next, "method": method}
        if params is not None:
            message["params"] = params
        self.raw(json.dumps(message, ensure_ascii=False).encode("utf-8"))
        return self._next

    def notify(self, method, params=None):
        message = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            message["params"] = params
        self.raw(json.dumps(message, ensure_ascii=False).encode("utf-8"))

    def receive(self, identifier, *, timeout=30):
        if identifier in self._stash:
            return self._stash.pop(identifier)
        deadline = time.monotonic() + timeout
        while remaining := max(0.0, deadline - time.monotonic()):
            try:
                reply = self._messages.get(timeout=remaining)
            except queue.Empty:
                break
            if reply is None:
                raise AssertionError(f"MCP exited before replying: {self.stderr_tail()}")
            if isinstance(reply, Exception):
                raise AssertionError("Invalid MCP stdout message") from reply
            if reply.get("id") == identifier and "id" in reply:
                return reply
            if "id" in reply:
                self._stash[reply["id"]] = reply
        raise TimeoutError(f"MCP response {identifier} did not arrive")

    def request(self, method, params=None):
        return self.receive(self.send(method, params))

    def tool(self, name, arguments):
        reply = self.request("tools/call", {"name": name, "arguments": arguments})
        assert "result" in reply, reply
        return reply["result"]

    def operation(self, **arguments):
        result = self.tool("kvalah_compute", arguments)
        assert not result.get("isError"), result
        assert result["content"][0]["type"] == "text", result
        structured = result["structuredContent"]
        assert json.loads(result["content"][0]["text"]) == structured, result
        assert isinstance(structured["ms"], int) and structured["ms"] >= 0, result
        return structured

    def resources(self):
        handles = self.proc.num_handles() if os.name == "nt" else self.proc.num_fds()
        return {
            "rss_bytes": self.proc.memory_info().rss,
            "open_handles": handles,
            "thread_count": self.proc.num_threads(),
            "child_count": len(self.proc.children(recursive=True)),
        }


def result_without_elapsed(value):
    """The only data field omitted from equality is the measured clock reading."""
    return {key: data for key, data in value.items() if key != "ms"}
