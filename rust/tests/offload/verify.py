"""Differential and isolation checks for the four native Offload operations."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time

from protocol import Client, file_sha256, fixture_environment, result_without_elapsed

OPERATIONS = ["search", "outline", "symbols", "references", "deps", "hash", "stats", "todo"]
OUTSIDE = "fixture-content-from-outside-workspace-637194"
SEALED = "lab-fixture-value-with-punctuation-793!"
DENIED = "fixture-content-for-custom-policy-8271"


def make_fixture(root):
    for name, data in {
        "src/Альфа.rs": "// 🧪 Привет и cёла\r\n// TODO one\r\nlet code = \"AB20\";\n",
        "src/second.mjs": "// FIXME second\nconsole.log('привет');\n",
        "notes.txt": "caption\nпРИВЕТ\nГотово\n",
        "plain": "β\n",
        "skipped.bin": b"start\0end",
        ".ENV.Local": OUTSIDE,
        ".git/ignored.txt": OUTSIDE,
        "node_modules/ignored.rs": OUTSIDE,
    }.items():
        dest = root / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data.encode("utf-8") if isinstance(data, str) else data)


def same(left, right):
    return json.dumps(result_without_elapsed(left), sort_keys=True) == json.dumps(
        result_without_elapsed(right), sort_keys=True
    )


def operation_cases():
    cases = [
        {"op": "search", "pattern": "Привет", "contextLines": 1},
        {"op": "search", "pattern": r"[A-Z]{2}[0-9]{2}", "regex": True, "caseSensitive": True},
        {"op": "search", "pattern": "привет", "maxResults": 1, "glob": "**/*.{rs,mjs,txt}"},
        {"op": "search", "pattern": "one", "glob": "Альфа.rs"},
        {"op": "search", "pattern": "definitely absent"},
        {"op": "hash", "paths": ["./src/Альфа.rs", "notes.txt", "skipped.bin"]},
        {"op": "hash", "glob": "./**/*.{rs,mjs}"},
        {"op": "hash", "paths": []},
        {"op": "stats"},
        {"op": "stats", "glob": "**/*.{rs,mjs}"},
        {"op": "todo"},
        {"op": "todo", "glob": "./src/*.mjs"},
    ]
    if os.name == "nt":
        cases.append({"op": "hash", "paths": ["src\\Альфа.rs"]})
    return cases


def parity(native, node):
    status = native.tool("kvalah_status", {})["structuredContent"]
    assert status["backend"] == "rust" and status["readOnly"] is True, status
    assert status["deterministic"] == {"enabled": True, "ops": OPERATIONS}
    assert status["protocolVersion"] == "2025-11-25" and status["analyzers"]["references"] == "textual"
    assert status["analyzers"]["typeResolved"] is False
    assert status["capabilities"]["localModel"] is False and status["capabilities"]["shell"] is False
    tools = native.request("tools/list")["result"]["tools"]
    assert {tool["name"] for tool in tools} == {"kvalah_status", "kvalah_compute"}
    compute = next(tool for tool in tools if tool["name"] == "kvalah_compute")
    assert compute["inputSchema"]["properties"]["op"]["enum"] == OPERATIONS
    assert compute["annotations"]["readOnlyHint"] is True
    if node:
        old = node.tool("kvalah_status", {})["structuredContent"]
        assert old["deterministic"]["enabled"] is True
        assert set(OPERATIONS) == set(old["deterministic"]["ops"])

    passed = 0
    for request in operation_cases():
        result = native.operation(**request)
        if node:
            oracle = node.operation(**request)
            assert same(result, oracle), (request, result, oracle)
            passed += 1
        if request.get("contextLines"):
            first = next(row for row in result["matches"] if row["path"] == "src/Альфа.rs")
            assert first["col"] == 7 and first["line"] == 1 and first["before"] == [], first
            assert first["after"] == ["// TODO one\r"], first

    for invalid in [
        {"op": "search", "pattern": ""},
        {"op": "search", "pattern": "a", "maxResults": 5001},
        {"op": "search", "pattern": "a", "regex": None},
        {"op": "search", "pattern": "a", "unchecked": True},
        {"op": "search", "pattern": "(", "regex": True},
        {"op": "search", "pattern": "(x+)+", "regex": True},
    ]:
        new = native.tool("kvalah_compute", invalid)
        assert new["isError"] and new["structuredContent"]["error"]["code"], new
        if node:
            old = node.request("tools/call", {"name": "kvalah_compute", "arguments": invalid})
            assert "error" in old or old["result"]["isError"], old

    unsupported = native.tool("kvalah_compute", {"op": "unsupported"})
    assert unsupported["isError"], unsupported
    lookahead = {"op": "search", "pattern": "(?=Привет)", "regex": True}
    assert native.tool("kvalah_compute", lookahead)["structuredContent"]["error"]["code"] == "INVALID_PATTERN"
    if node:
        assert node.operation(**lookahead)["totalMatches"] > 0
    return passed


def security_and_limits(binary, native, legacy, root, outside):
    outside.mkdir()
    (outside / "outside.txt").write_text(OUTSIDE, encoding="utf-8")
    (root / "local.txt").write_text(f'api_key = "{SEALED}"\n', encoding="utf-8")
    (root / "fixture.txt").write_text(DENIED, encoding="utf-8")
    (root / "bad-utf.txt").write_bytes(b"\xffbroken")
    os.link(outside / "outside.txt", root / "hard-link.txt")
    link = root / "directory-link"
    if os.name == "nt":
        powershell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
        command = "$ErrorActionPreference='Stop'\nNew-Item -ItemType Junction -Path $env:KVALAH_TEST_LINK -Target $env:KVALAH_TEST_TARGET | Out-Null"
        env = dict(os.environ, KVALAH_TEST_LINK=str(link), KVALAH_TEST_TARGET=str(outside))
        subprocess.run([str(powershell), "-NoProfile", "-NonInteractive", "-Command", command],
                       check=True, env=env, capture_output=True, timeout=15)
    else:
        link.symlink_to(outside, target_is_directory=True)
        (root / "file-link.txt").symlink_to(outside / "outside.txt")

    (root / "huge.txt").touch()
    with (root / "huge.txt").open("r+b") as file:
        file.truncate(50_000_001)
    try:
        alias_env = fixture_environment(outside.parent / "root-alias", native=True)
        for root_arg in (str(link), str(link) + os.sep):
            outcome = subprocess.run([str(binary), "--workspace", root_arg],
                                     env=alias_env, input=b"", capture_output=True, timeout=5)
            assert outcome.returncode == 1 and b"INVALID_WORKSPACE" in outcome.stderr, outcome
            assert not outcome.stdout and OUTSIDE.encode() not in outcome.stderr, outcome

        paths = ["../outside/outside.txt", str(outside / "outside.txt"), ".ENV.Local",
                 "directory-link/outside.txt", "hard-link.txt", "local.txt", "fixture.txt",
                 "bad-utf.txt", "huge.txt", "missing.txt"]
        expected = ["INVALID_PATH", "INVALID_PATH", "PATH_DENIED", "LINK_DENIED",
                    "LINK_DENIED", "sensitive", "sensitive", "binary", "too-large", "NOT_FOUND"]
        if os.name == "nt":
            paths += ["notes.txt:alternate", "NUL", "notes~1.txt", r"\\.\NUL"]
            expected += ["INVALID_PATH"] * 4
        else:
            paths.append("file-link.txt")
            expected.append("LINK_DENIED")
        response = native.operation(op="hash", paths=paths)
        assert [file["error"] for file in response["files"]] == expected, response
        assert not any(value in json.dumps(response) for value in (OUTSIDE, SEALED, DENIED)), response

        view = native.operation(op="search", pattern="fixture", maxResults=5)
        assert view["matches"] == [] and view["skipped"]["tooLarge"] == 1, view
        assert view["skipped"]["binary"] == 2 and view["skipped"]["errors"] >= 3, view
        assert not any("directory-link/" in f["path"] for f in view["skipped"]["sample"])
        oracle_denials = "NOT_RUN"
        if legacy:
            oracle_paths = paths[:5] + ["huge.txt","missing.txt"]
            compared = legacy.operation(op="hash",paths=oracle_paths)
            assert all("error" in file for file in compared["files"]), compared
            assert OUTSIDE not in json.dumps(compared)
            oracle_denials = len(oracle_paths)
            rendered = legacy.operation(op="search",pattern="lab-fixture-value")
            assert rendered["totalMatches"] > 0 and SEALED not in json.dumps(rendered), rendered
        return {"path_denials":len(expected), "link_kind":"junction" if os.name == "nt" else "symlink",
                "hardlink":True, "oversize_bytes":50_000_001, "outside_unchanged":True,
                "root_alias_denials":2,
                "node_common_path_denials":oracle_denials}
    finally:
        if os.name == "nt":
            os.rmdir(link)  # remove the junction itself, not its target
        else:
            link.unlink()
        assert (outside / "outside.txt").read_text(encoding="utf-8") == OUTSIDE


def bad_input(native, node):
    native.raw(b'{"malformed"')
    assert native.receive(None)["error"]["code"] == -32700
    native.raw(b'{"jsonrpc":"2.0","id":1,"method":false}')
    assert native.receive(None)["error"]["code"] == -32600
    native.raw(b"\xff")
    assert native.receive(None)["error"]["code"] == -32700
    native.raw(b"x" * (256 * 1024 + 1))
    assert native.receive(None)["error"]["code"] == -32700
    assert native.request("ping")["result"] == {}
    node_error = "NOT_RUN"
    if node:
        node.raw(b'{"malformed"')
        assert node.request("ping")["result"] == {}
        try:
            node_error = str(node.receive(None, timeout=0.15)["error"]["code"])
        except TimeoutError:
            node_error = "no JSON-RPC response"
    return node_error


def make_large(root):
    large = root / "many"
    large.mkdir()
    data = ("// TODO a harmless line of fixture text\n" * 48).encode("utf-8")
    for i in range(6000):
        (large / f"item-{i:05}.rs").write_bytes(data)


def cancellation(client, *, strict):
    work = {"name": "kvalah_compute", "arguments":{"op":"search","pattern":"TODO","glob":"many/**","maxResults":10}}
    active = client.send("tools/call", work)
    assert client.request("ping")["result"] == {}
    time.sleep(0.02)
    client.notify("notifications/cancelled", {"requestId":active,"reason":"fixture cancellation"})
    start = time.perf_counter()
    after = client.operation(op="hash", paths=["notes.txt"])
    assert len(after["files"]) == 1 and "sha256" in after["files"][0], after
    follow_ms = round((time.perf_counter() - start) * 1000, 2)
    try:
        reply = client.receive(active, timeout=0.25)
    except TimeoutError:
        reply = None
    if strict:
        assert reply is None, reply
    elif reply is not None:
        assert "error" in reply or reply["result"].get("isError"), reply
    return {"reply":"suppressed" if reply is None else "cancel error", "next_request_ms":follow_ms}


def concurrent_and_resources(native):
    small = {"name":"kvalah_compute","arguments":{"op":"search","pattern":"one","glob":"src/Альфа.rs"}}
    jobs = [native.send("tools/call", small) for _ in range(6)]
    for job in jobs:
        value = native.receive(job)["result"]["structuredContent"]
        assert value["totalMatches"] == 1, value
    for _ in range(4):
        native.operation(op="hash", paths=["notes.txt", "src/Альфа.rs"])
    before = native.resources()
    for i in range(96):
        if i % 2 == 0:
            native.operation(op="hash", paths=["notes.txt", "./src/Альфа.rs"])
        else:
            native.operation(op="stats", glob="src/**")
    after = native.resources()
    assert before["child_count"] == after["child_count"] == 0, (before,after)
    assert after["thread_count"] == before["thread_count"], (before,after)
    assert after["open_handles"] <= before["open_handles"] + 2, (before,after)
    assert after["rss_bytes"] - before["rss_bytes"] <= 16 * 1024 * 1024, (before,after)
    return {"simultaneous_requests":len(jobs),"steady_calls":96,"before":before,"after":after}


def test_backpressure_and_queued_cancellation(native):
    slow = {"name":"kvalah_compute","arguments":{"op":"stats","glob":"many/**"}}
    fast = {"name":"kvalah_compute","arguments":{"op":"hash","paths":["notes.txt"]}}
    # Submit the burst together. If the sending process is descheduled after
    # a flush, the service can legally complete before a later cancel arrives.
    # Rust tests cover both dequeue orders with a deterministic barrier.
    active, *queued = native.send_burst("tools/call", [slow] + [fast]*13, (0, 1))
    accepted = 0
    busy = 0
    for target in queued[1:]:
        reply = native.receive(target)["result"]
        if reply.get("isError"):
            assert reply["structuredContent"]["error"]["code"] == "BUSY", reply
            busy += 1
        else:
            assert len(reply["structuredContent"]["files"]) == 1, reply
            accepted += 1
    assert busy > 0 and accepted > 0, (busy,accepted)
    for target in (active,queued[0]):
        try:
            unwanted = native.receive(target,timeout=0.15)
        except TimeoutError:
            continue
        raise AssertionError(f"Cancelled request produced a response: {unwanted}")
    return {"accepted":accepted,"busy":busy,"queued_cancellation":"suppressed"}


def test_deadline(binary, root, scratch):
    with Client(binary,root,scratch,native=True,flags={"KVALAH_DET_TIMEOUT_MS":"100"}) as native:
        reply = native.tool("kvalah_compute",{"op":"stats","glob":"many/**"})
        if reply.get("isError"):
            assert reply["structuredContent"]["error"]["code"] == "DEADLINE_EXCEEDED", reply
            outcome = "deadline error"
        else:
            outcome = "completed within deadline"
        assert native.request("ping")["result"] == {}
        return outcome


def payload_modes(binary, node, root, scratch):
    for mode in ("text", "structured", "both"):
        flags = {"KVALAH_MCP_PAYLOAD":mode,"KVALAH_MCP_MAX_CHARS":"2000"}
        with ExitStack() as stack:
            native = stack.enter_context(Client(binary,root,scratch/f"native-{mode}",native=True,flags=flags))
            legacy = stack.enter_context(Client(node,root,scratch/f"node-{mode}",native=False,flags=flags)) if node else None
            for client in filter(None, (native, legacy)):
                r = client.tool("kvalah_compute", {"op":"search","pattern":"TODO","glob":"many/**","maxResults":200})
                text = r["content"][0]["text"]
                if mode == "text":
                    assert "structuredContent" not in r, r
                    body = json.loads(text)
                elif mode == "structured":
                    assert text.startswith("structuredContent: ") and "(truncated)" in text, r
                    body = r["structuredContent"]
                else:
                    body = r["structuredContent"]
                    assert json.loads(text) == body
                assert body["truncated"] and body["payloadTruncated"]["maxChars"] == 2000, body
                assert len(json.dumps(body,ensure_ascii=False,separators=(",",":")).encode("utf-16-le")) <= 4000


def broken_stdout(binary, root, scratch):
    env = fixture_environment(scratch, native=True)
    with tempfile.TemporaryFile() as stderr, subprocess.Popen(
        [str(binary),"--workspace",str(root)], env=env, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=stderr,
    ) as process:
        process.stdout.close()
        init = {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25",
                "clientInfo":{"name":"pipe","version":"1"},"capabilities":{}}}
        try:
            process.stdin.write(json.dumps(init).encode("ascii") + b"\n")
            process.stdin.flush()
            assert process.wait(timeout=6) == 0
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=4)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda path: Path(path).resolve(strict=True), required=True)
    parser.add_argument("--node", default=shutil.which("node"))
    parser.add_argument("--native-only", action="store_true")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--source-sha")
    args = parser.parse_args()
    node = None if args.native_only else args.node
    assert args.native_only or node, "Node is required for differential verification"
    result = {"platform":platform.system(), "machine":platform.machine(),
              "binary_sha256":file_sha256(args.binary), "source_sha":args.source_sha,
              "native_path_without_node":True}
    with tempfile.TemporaryDirectory(prefix="kvalah offload qa ") as temporary:
        base = Path(temporary)
        root = base / "workspace"
        make_fixture(root)
        flags = {"KVALAH_SECRET_DENY":json.dumps([DENIED])}
        with ExitStack() as stack:
            native = stack.enter_context(Client(args.binary,root,base/"native",native=True,flags=flags))
            oracle = stack.enter_context(Client(node,root,base/"oracle",native=False,flags=flags)) if node else None
            result["equal_operation_cases"] = parity(native, oracle)
            result["node_malformed_json"] = bad_input(native, oracle)
            result["native_concurrency_and_resources"] = concurrent_and_resources(native)
            result["workspace_protection"] = security_and_limits(args.binary,native,oracle,root,base/"outside")
            make_large(root)
            corpus = native.operation(op="stats",glob="many/**")
            assert corpus["files"] == 6000 and corpus["byExtension"][".rs"]["files"] == 6000 and not corpus["truncated"], corpus
            result["large_catalog_files"] = corpus["files"]
            result["native_cancellation"] = cancellation(native,strict=True)
            result["native_backpressure"] = test_backpressure_and_queued_cancellation(native)
            result["node_cancellation"] = cancellation(oracle,strict=False) if oracle else "NOT_RUN"
            native.send("tools/call",{"name":"kvalah_compute","arguments":{"op":"stats","glob":"many/**"}})
            before_close = time.perf_counter()
        result["eof_with_pending_ms"] = round((time.perf_counter() - before_close) * 1000, 2)
        result["native_wall_deadline"] = test_deadline(args.binary,root,base/"deadline")
        payload_modes(args.binary,node,root,base/"payloads")
        broken_stdout(args.binary,root,base/"broken")
        result["broken_stdout"] = "PASS"
    result["status"] = "PASS"
    raw = json.dumps(result,indent=2,ensure_ascii=False)
    if args.output:
        args.output.write_text(raw + "\n",encoding="utf-8")
    print(raw)


if __name__ == "__main__":
    main()
