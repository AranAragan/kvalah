#!/usr/bin/env python3
"""Exercise the native provider fence against a real, test-owned Windows listener."""

import contextlib
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request


MODEL = "rc24-stop-fixture:latest"


def fixture(directory):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def reply(self, body):
            wire = json.dumps(body).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(wire)))
            self.end_headers()
            self.wfile.write(wire)

        def do_GET(self):
            if self.path == "/api/tags":
                self.reply({"models": [{"name": MODEL}]})
            elif self.path == "/api/ps":
                ready = (directory / "disconnect").exists() and (directory / "idle-authorized").exists()
                if ready:
                    (directory / "idle-probed").touch()
                self.reply({"models": [] if ready else [{"name": MODEL, "size": 1}]})
            else:
                self.send_error(404)

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/api/show":
                self.reply({"capabilities": ["completion"]})
                return
            if self.path != "/api/chat" or body.get("model") != MODEL:
                self.send_error(404)
                return

            first = not (directory / "first-request").exists()
            (directory / ("first-request" if first else "next-request")).touch()
            self.send_response(200)
            self.send_header("Content-Type", "application/x-ndjson")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            row = (json.dumps({"message": {"role": "assistant", "content": "first delta" if first else "next reply"},
                               "done": False}) + "\n").encode()
            self.write_chunk(row)
            if first:
                until = time.monotonic() + 16
                while time.monotonic() < until:
                    if select.select([self.connection], [], [], 0.05)[0]:
                        try:
                            if self.connection.recv(1, socket.MSG_PEEK):
                                break
                        except ConnectionError:
                            pass
                        (directory / "disconnect").touch()
                        self.close_connection = True
                        return
                raise TimeoutError("The first Native request did not close")
            self.write_chunk(b'{"done":true,"done_reason":"stop","eval_count":2}\n')
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()

        def write_chunk(self, data):
            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
            self.wfile.flush()

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        print(server.server_port, flush=True)
        server.serve_forever()


def ready_line(process):
    result = queue.Queue(maxsize=1)
    threading.Thread(target=lambda: result.put(process.stdout.readline()), daemon=True).start()
    return result.get(timeout=12)


def wait_for(check, description, seconds=8):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.055)
    raise AssertionError(description)


def read_fence(path):
    try:
        return json.loads(path.read_bytes())
    except FileNotFoundError:
        return {}


@contextlib.contextmanager
def owned_process(command, env):
    with subprocess.Popen(command, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, creationflags=subprocess.CREATE_NO_WINDOW) as child:
        try:
            yield child
        finally:
            child.stdin.close()
            if child.poll() is None:
                if "--fixture" in command:
                    child.terminate()
                try:
                    child.wait(10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(5)


def run(helper, assets):
    assert sys.platform == "win32", "Windows kernel listener identity is required for this regression"
    with tempfile.TemporaryDirectory(prefix="kvalah-stop-owner-") as work:
        root = Path(work)
        python = Path(sys._base_executable)
        executable = root / "ollama.exe"
        shutil.copy2(python, executable)
        for dependency in python.parent.glob("*.dll"):
            shutil.copy2(dependency, root)
        fixture_env = dict(os.environ, PYTHONHOME=sys.base_prefix)
        with owned_process([str(executable), "-B", str(Path(__file__).resolve()), "--fixture", work],
                           fixture_env) as provider:
            port = int(ready_line(provider))
            profile = root / "profile"
            env = dict(os.environ, KVALAH_DESKTOP_PUBLIC=str(assets))
            with owned_process([str(helper), "--local-workspace", str(profile)], env) as native:
                ready = json.loads(ready_line(native))
                origin = ready["origin"]
                assert ready["backend"] == "rust" and re.fullmatch(r"http://127\.0\.0\.1:\d+", origin)
                headers = {"X-Local-Token": ready["token"], "Origin": origin,
                           "Content-Type": "application/json"}
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

                def request(route, body=None):
                    return opener.open(urllib.request.Request(
                        origin + route, headers=headers,
                        data=None if body is None else json.dumps(body).encode(),
                    ), timeout=20)

                def api(route, body=None):
                    with request(route, body) as response:
                        return json.load(response)

                session = api("/api/workspace/session")
                assert session["mode"] == "local_chat"
                settings = api("/api/state")["settings"]
                api("/api/settings", {**settings, "provider": "ollama", "model": MODEL,
                                      "ollamaUrl": f"http://127.0.0.1:{port}"})
                wait_for(lambda: api("/api/chats/catalog")["history"]["state"] == "ready",
                         "the Native history catalogue is not ready")
                chat = api("/api/chats", {})["id"]
                fence_path = profile / "rust-storage" / "resource-ownership.json"

                def payload(request_id):
                    stored = api(f"/api/chats/get?id={chat}")
                    return {"epoch": session["epoch"], "requestId": request_id, "chatId": chat,
                            "expectedRevision": stored["_history"]["revision"], "text": request_id,
                            "model": MODEL, "agent": False, "attachments": []}

                with request("/api/chat", payload("active-stream")) as response:
                    for line in response:
                        event = json.loads(line)
                        if event["type"] == "delta":
                            observed = read_fence(fence_path)
                            dispatch = observed["provider_dispatch"]
                            assert dispatch["stage"] == "observed", dispatch
                            owner = dispatch["request"]["instance"]
                            assert owner["pid"] == provider.pid and owner["created"] > 0
                            api("/api/cancel", {"requestId": "active-stream"})
                            break
                    else:
                        raise AssertionError("no partial delta before Stop")
                    cancelled = [json.loads(line) for line in response]
                assert any(item.get("code") == "MODEL_CANCELLED" for item in cancelled), cancelled
                wait_for(lambda: (root / "disconnect").exists(), "provider did not observe the closed stream")
                fenced = read_fence(fence_path)
                assert fenced["owner"] == "inference"
                assert fenced["provider_dispatch"]["stage"] == "cancellation_pending"
                try:
                    with request("/api/chat", payload("blocked-while-busy")) as response:
                        refused = [json.loads(line) for line in response]
                    code = next(item.get("code") for item in refused if item.get("code"))
                except urllib.error.HTTPError as error:
                    assert error.code == 409
                    code = json.load(error)["code"]
                assert code == "RESOURCE_QUIESCENCE_UNCONFIRMED"
                assert not (root / "next-request").exists()
                assert read_fence(fence_path) == fenced
                (root / "idle-authorized").touch()
                with request("/api/chat", payload("confirmed-then-next")) as response:
                    next_events = [json.loads(line) for line in response]
                assert next_events[-1]["type"] == "done", next_events
                released = wait_for(lambda: (value if (value := read_fence(fence_path)).get("owner") is None
                                               and value.get("generation", 0) > fenced["generation"] else None),
                                    "confirmed execution did not release ownership")
                assert (root / "idle-probed").exists() and (root / "next-request").exists()
                assert provider.poll() is None
                result = {"status": "PASS", "artifact_sha256": sha256(helper.read_bytes()).hexdigest(),
                          "provider_pid": provider.pid, "os_verified_generation": owner["created"],
                          "same_provider_pid": True, "cancelled_socket": True, "refusal": code,
                          "first_fence": fenced["generation"], "released_fence": released["generation"],
                          "next_completed": True}
            assert native.returncode == 0
            return result


if __name__ == "__main__":
    if sys.argv[1] == "--fixture":
        fixture(Path(sys.argv[2]))
    else:
        print(json.dumps(run(*(Path(value).resolve(strict=True) for value in sys.argv[1:])), indent=2))
