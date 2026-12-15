"""Exercise native local Desktop and MCP in a disposable, Node-free PATH."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(desktop, mcp):
    with tempfile.TemporaryDirectory() as scratch:
        root = Path(scratch).resolve()
        work = root / "workspace"
        host = root / "authority"
        empty = root / "bin"
        profile = root / "profile"
        for path in [work, host, empty, profile]:
            path.mkdir(mode=0o700)
        (host / ".kvalah-authority-lab").write_bytes(b"kvalah-host-lab/1")
        (profile / ".kvalah-desktop-lab").write_bytes(b"kvalah-desktop-lab/1")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("KVALAH_", "NODE_", "ELECTRON_"))}
        env.update(PATH=str(empty), KVALAH_LAB_AUTHORITY_DIR=str(host),
                   KVALAH_DESKTOP_PARENT_PIPE="1",
                   KVALAH_DESKTOP_PUBLIC=str(Path(__file__).resolve().parents[2] / "public"))
        for app in ["node", "npm", "npx", "electron"]:
            assert not shutil.which(app, path=env["PATH"])
        out = dict(desktop=digest(desktop), mcp=digest(mcp), path_entries=0, routes=[])
        args = dict(cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        for iteration in range(2):
            p = subprocess.Popen([desktop, profile, "--http"], **args)
            try:
                ready = json.loads(p.stdout.readline())
                addr = urlsplit(ready["origin"])
                assert ready["backend"] == "rust" and addr.hostname == "127.0.0.1"
                c = http.client.HTTPConnection(addr.hostname, addr.port, timeout=10)

                def api(route, body=None):
                    headers = {"Origin":ready["origin"], "X-Local-Token":ready["token"],
                               "Content-Type":"application/json"}
                    c.request("POST" if body is not None else "GET", "/api/" + route,
                              None if body is None else json.dumps(body), headers)
                    r = c.getresponse()
                    out["routes"].append([iteration, route, r.status])
                    assert r.status == 200 and r.getheader("x-kvalah-backend") == "rust", (route, r.status)
                    return json.loads(r.read())

                assert api("workspace/session")["mode"] == "native_preview"
                state = api("state")
                assert isinstance(state["settings"], dict) and not state["active"]
                if not iteration:
                    chat = api("chats", {})["id"]
                    assert chat
                else:
                    assert any(row["id"] == chat for row in state["chats"])
                api("chats/catalog")
                api("devices")
                api("compute/v2/state")
                assert api("cancel", {"requestId":"absent"})["ok"]
                c.close()
                p.stdin.close()
                assert p.wait(timeout=15) == 0
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
        p = subprocess.Popen([mcp, "--workspace", work], **args)
        try:
            initialize = dict(protocolVersion="2025-06-18", capabilities={},
                              clientInfo=dict(name="native-test", version="1"))
            packets = [dict(id=1, method="initialize", params=initialize),
                       dict(method="notifications/initialized"), dict(id=2, method="tools/list")]
            stdout, _ = p.communicate("".join(json.dumps(dict(jsonrpc="2.0", **msg))+"\n"
                                               for msg in packets), timeout=10)
            replies = {v["id"]:v for v in map(json.loads, stdout.splitlines())}
            assert p.returncode == 0 and replies[1]["result"]["serverInfo"]
            out["tools"] = len(replies[2]["result"]["tools"])
            assert out["tools"] > 0
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()
        return out


if __name__ == "__main__":
    print(json.dumps(run(*[Path(x).resolve() for x in sys.argv[1:]])))
