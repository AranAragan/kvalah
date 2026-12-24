"""Native MCP against a counting loopback Desktop stub. No inference is simulated as physical."""
from protocol import Client, file_sha256
import http.server
import json
import sys
import tempfile
import threading
from pathlib import Path

if len(sys.argv) not in (4, 5) or (len(sys.argv) == 5 and sys.argv[4] != "--capture-only"):
    raise SystemExit("expected binary, output, source SHA and optional --capture-only")
capture_only = len(sys.argv) == 5
binary = Path(sys.argv[1]).resolve()
events = []


class Endpoint(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        obj = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        task = obj["task"]
        events.append({"kind": task.get("kind"), "mode": task.get("grounding", "draft")})
        status = {"busy": 429, "offline": 503}.get(task["instruction"], 200)
        self.send_response(status)
        self.send_header("Content-Type", "application/x-ndjson")
        self.end_headers()
        # Only check forwarding here. Actual extraction is exercised in delegation-sdk.
        level = 2
        if task.get("grounding") == "extract":
            level = 3 if "ambiguous.txt" in task["paths"] else 1
        self.wfile.write(json.dumps({"type": "result", "result": {
            "level": level, "localTokens": {"calls": int(level == 2)}, "checks": {"outputAssessment": "unverified"}
        }}).encode())


out = {"source": sys.argv[3], "exe": file_sha256(binary), "kind": "MCP to counting HTTP stub", "results": {}}
expected = {}
with tempfile.TemporaryDirectory() as t, http.server.HTTPServer(("127.0.0.1", 0), Endpoint) as httpd:
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    w = Path(t) / "work"
    w.mkdir()
    for file, data in [("logs.txt", "File change detected.\n"*410), ("short.txt", "note"),
                       ("one.txt", "Device LX-33 status: valid.\n"),
                       ("ambiguous.txt", "Unit MT-44 status: pending.\nUnit MT-44 status: broken.\n"),
                       ("bad.txt", "-----BEGIN " + "PRIVATE KEY-----\n" + "text"*2048),
                       ("large.txt", "a"*524289)]:
        (w / file).write_text(data, encoding="utf-8")
    flags = {"KVALAH_NATIVE_OFFLOAD": "1", "KVALAH_OFFLOAD_ENDPOINT": "http://127.0.0.1:"+str(httpd.server_port),
             "KVALAH_OFFLOAD_TOKEN": "f"*48}
    with Client(binary, w, Path(t) / "scratch", flags=flags, native=True) as c:
        def check(name, level, calls, **args):
            before = len(events)
            answer = c.tool("kvalah_auto", {"goal": "Summarize failure causes", **args})
            data = answer.get("structuredContent", {})
            route = data.get("route", {})
            actual = ("error" if answer.get("isError") else data.get("level"), len(events)-before)
            local_tokens = data.get("localTokens", {})
            if not capture_only and actual == (level, calls) and level in (1, 3):
                assert local_tokens.get("calls", 0) == 0
            out["results"][name] = {"level": actual[0], "bridgeCalls": actual[1], "expected": (level, calls),
                                    "reason": route.get("reason"), "outcome": route.get("outcome"),
                                    "bytes": route.get("unreadBytes"), "ok": actual == (level, calls)}
            if capture_only:
                out["results"][name]["localTokensObserved"] = {"reported": "calls" in local_tokens, "calls": local_tokens.get("calls")}
        check("paths-only", 2, 1, paths=["logs.txt"])
        check("mixed", 2, 1, context="first", paths=["logs.txt"])
        check("already", 3, 0, alreadyRead=["./logs.txt"], paths=["logs.txt"])
        check("part", 2, 1, paths=["logs.txt", "short.txt"], alreadyRead=["short.txt"])
        check("part-too-short", 3, 0, paths=["logs.txt", "short.txt"], alreadyRead=["logs.txt"])
        check("known-context", 3, 0, paths=["logs.txt"], context="known", contextAlreadyLoaded=True)
        check("no-input", 3, 0)
        check("denied", "error", 0, paths=[".env"])
        check("sensitive", "error", 0, paths=["bad.txt"])
        check("limit", "error", 0, paths=["large.txt"])
        check("missing", "error", 0, paths=["nonexistent.txt"])
        check("offline", 3, 1, goal="offline", paths=["logs.txt"])
        check("busy", 3, 1, goal="busy", paths=["logs.txt"])
        check("prefer", 1, 0, goal="sha256", paths=["logs.txt"], prefer="local")
        check("exact", 1, 1, goal="What is the status of LX-33?", paths=["one.txt"])
        check("conflict", 3, 1, goal="What is the status of MT-44?", paths=["ambiguous.txt"])
        check("scope", "error", 0, paths=["../not-allowed"])
        check("inline", 2, 1, context="sample\n"*920)
        check("loaded-inline", 3, 0, context="sample\n"*920, contextAlreadyLoaded=True)
        check("explicit-draft", 2, 1, goal="What is the status of LX-33?", paths=["one.txt"], grounding="draft", prefer="local")
    httpd.shutdown()
out["failures"] = [k for k,v in out["results"].items() if not v["ok"]]
with open(sys.argv[2], "x", encoding="utf8") as f:
    json.dump(out, f, indent=2)
print("Counting stub", len(events), "requests, failures", out["failures"])
sys.exit(int(not capture_only and bool(out["failures"])))
