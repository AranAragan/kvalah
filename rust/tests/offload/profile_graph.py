"""Bounded first-access experiment. Files are newly created, not OS-cache-flushed."""
from protocol import Client, file_sha256
from verify_ast import limits_and_cancel
from pathlib import Path
import argparse
import hashlib
import json
import platform
import tempfile
import time


def measure(binary, root, scratch, mode, requests):
    options = {"KVALAH_OFFLOAD_STAGE_TIMES": mode, "KVALAH_NATIVE_ANALYSIS_CACHE": "1"}
    tic = time.perf_counter()
    result = {"mode": mode, "results": []}
    with Client(binary, root, scratch, native=True, flags=options) as client:
        result["startMs"] = 1000*(time.perf_counter()-tic)
        for phase in requests:
            start = time.perf_counter()
            r = client.tool("kvalah_compute", {"op": "deps", "glob": "index/*.ts"})
            wall = time.perf_counter()-start
            val = r.get("structuredContent", {})
            log = client.stderr_tail().splitlines()
            def timings(prefix):
                return next((json.loads(s[len(prefix):]) for s in reversed(log) if s.startswith(prefix)), None)
            error = val.get("error", {}).get("code")
            entry = {"phase": phase, "wallMs": wall*1000, "stagesNs": timings("offload_ns "),
                     "wireNs": timings("wire_ns "), "error": error,
                     "cache": client.tool("kvalah_status", {})["structuredContent"]["analysisCache"]}
            if not r.get("isError"):
                assert val["files"] == val["edges"] == 5000 and val["truncated"] is True
                assert val["cycles"] == [["index/node-04999.ts"]] and not val["complete"]
                entry["mcpMs"] = val.pop("ms")
                entry["digest"] = hashlib.sha256(json.dumps(val, sort_keys=True).encode()).hexdigest()
            else:
                assert error == "DEADLINE_EXCEEDED", r
            result["results"].append(entry)
    return result


def cache_control(exe):
    # The stress graph exceeds the 1024-entry AST LRU. Keep a smaller control
    # so a second request really can hit the whole working set.
    with tempfile.TemporaryDirectory() as t:
        root = Path(t)/'work'
        root.mkdir()
        for i in range(640):
            (root/f'test{i}.ts').write_text(f'export const point{i} = {i};', encoding="utf8")
        runs = []
        with Client(exe, root, Path(t)/'home', native=True,
                    flags={"KVALAH_NATIVE_ANALYSIS_CACHE": "1", "KVALAH_OFFLOAD_STAGE_TIMES": "1"}) as client:
            for _ in range(2):
                res = client.operation(op="deps")
                stats = client.tool("kvalah_status", {})["structuredContent"]["analysisCache"]
                assert res["files"] == 640
                runs.append({"ms": res["ms"], "cache": stats})
            assert runs[1]["cache"]["ast"]["hits"] == 640
            assert runs[1]["cache"]["graph"]["hits"] == 1
        return runs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary", type=Path)
    ap.add_argument("output", type=Path)
    ap.add_argument("source")
    args = ap.parse_args()
    exe = args.binary.resolve(strict=True)
    r = {"source": args.source, "platform": platform.system(), "binary": file_sha256(exe),
         "runs": [], "status": "FAIL", "deadlineMs": 20000}
    assert not args.output.exists()
    try:
        # Balanced order. Two independent directories per arm.
        for mode in ("serial", "1", "1", "serial"):
            with tempfile.TemporaryDirectory() as base:
                root = Path(base)/"work"
                folder = root/"index"
                folder.mkdir(parents=True)
                for i in range(5003):
                    item = f"import './node-{min(i+1,4999):05}.js';\nexport const v{i} = {i};\n"
                    (folder/f"node-{i:05}.ts").write_bytes(item.encode())
                r["runs"].append(measure(exe, root, Path(base)/"a", mode, ["first", "same-process"]))
                r["runs"].append(measure(exe, root, Path(base)/"b", mode, ["new-process"]))
        r["cacheControl"] = cache_control(exe)
        digests = {m["digest"] for v in r["runs"] for m in v["results"] if "digest" in m}
        assert len(digests) == 1
        with tempfile.TemporaryDirectory() as base:
            root = Path(base)/"work"
            root.mkdir()
            with Client(exe, root, Path(base)/"c", native=True) as client:
                r["originalStress"] = limits_and_cancel(client, root)
        if all(not m["error"] and m["mcpMs"] <= 20000 for v in r["runs"] if v["mode"] == "1" for m in v["results"]):
            r["status"] = "PASS"
    finally:
        args.output.write_text(json.dumps(r, indent=2), encoding="utf-8")
        print(r["status"], [[v["mode"], round(m["wallMs"]), m["error"]]
              for v in r["runs"] for m in v["results"] if m["phase"] == "first"])
    assert r["status"] == "PASS"


if __name__ == "__main__":
    main()
