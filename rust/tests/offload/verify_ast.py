"""Check the frozen Node contract, native syntax additions and workspace isolation."""
import argparse
from copy import deepcopy
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time

from protocol import Client, file_sha256, result_without_elapsed

FIXTURE = Path(__file__).with_name("fixtures") / "node-ast-oracle.json"
NESTED = {("src/a.ts", 5, "child"), ("src/a.ts", 5, "inner"), ("src/b.ts", 5, "b")}
LEGACY = {"search", "hash", "stats", "todo"}
OUTSIDE = "external-sentinel-for-ast-fixture-90412"
WINDOWS = os.name == "nt"


def write(root, name, content):
    target = root / name
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(content if isinstance(content, bytes) else content.encode("utf-8"))
    return target


def assert_contract(expected, native, path="value"):
    if isinstance(expected, dict):
        for key, value in expected.items():
            assert key in native, (path, key, native)
            assert_contract(value, native[key], f"{path}.{key}")
    elif isinstance(expected, list):
        assert len(expected) == len(native), (path, expected, native)
        for i, (left, right) in enumerate(zip(expected, native)):
            assert_contract(left, right, f"{path}[{i}]")
    else:
        assert expected == native, (path, expected, native)


def utf16_length(text):
    return len(text.encode("utf-16-le")) // 2


def check_range(source, start, end):
    assert 0 <= start["utf16"] <= end["utf16"] <= utf16_length(source)
    raw = source.encode("utf-16-le")
    for point in (start, end):
        prefix = raw[:point["utf16"] * 2].decode("utf-16-le")
        assert point["line"] == prefix.count("\n") + 1, point
        assert point["col"] == utf16_length(prefix.rsplit("\n", 1)[-1]) + 1, point


def check_positions(result, fixture):
    for symbol in result.get("symbols", []):
        source = fixture[symbol["path"] if "path" in symbol else result["path"]]
        start, end = symbol["range"]["start"], symbol["range"]["end"]
        check_range(source, start, end)
        assert symbol["line"] == start["line"] and symbol["col"] == start["col"], symbol
        if "endLine" in symbol:
            assert symbol["endLine"] == end["line"], symbol
    if "diagnostics" in result:
        for problem in result["diagnostics"]:
            source = fixture[result["path"]]
            check_range(source, problem["range"]["start"], problem["range"]["end"])


def parity_case(request, previous, native, fixture):
    op, path = request["op"], request.get("path")
    if op in LEGACY:
        assert native == previous, (request, native, previous)
        return "exact"
    expected = deepcopy(previous)
    actual = deepcopy(native)
    check_positions(actual, fixture)
    differences = []
    if op == "outline":
        nested = {(row["line"], row["name"]) for row in actual["symbols"]
                  if (path, row["line"], row["name"]) in NESTED}
        required = {(line, name) for filename, line, name in NESTED if filename == path}
        assert nested == required, (path, nested, required)
        if nested:
            actual["symbols"] = [row for row in actual["symbols"] if (row["line"], row["name"]) not in nested]
            differences.append("nestedDefinitions")
        if path == "invalid/brk.ts":
            assert actual["precision"] == "syntactic" and not actual["complete"]
            assert actual["parseErrors"] >= 1 and actual["diagnostics"][0]["code"] in ("SYNTAX_ERROR", "MISSING_TOKEN")
            expected.pop("parseError")
            expected.pop("approximate")
            expected["language"] = "typescript"
            expected["imports"] = [{"source":"./gone.js","line":2,"kind":"import","names":[]}]
            differences.append("typescriptRecovery")
        elif path in ("other/example.py", "notes.txt"):
            assert actual["precision"] == "approximate" and not actual["complete"]
        else:
            assert actual["precision"] == "syntactic" and actual["complete"]
        differences.append("utf16RangesAndDiagnostics")
    elif op == "symbols":
        nested = {(row["path"], row["line"], row["name"]) for row in actual["symbols"]} & NESTED
        if not request.get("name"):
            assert nested == (set() if request.get("maxResults") == 2 else NESTED), (request, nested)
            actual["symbols"] = [row for row in actual["symbols"] if (row["path"], row["line"], row["name"]) not in nested]
            expected["total"] += len(NESTED)
            differences.append("nestedDefinitions")
        else:
            assert not nested
        if request.get("maxResults") == 2:
            expected["precision"] = "approximate"
            assert actual["truncated"] and not actual["complete"] and actual["approximateFiles"] == 1
            differences.append("mixedPrecision")
        differences.append("utf16RangesAndCoverage")
    elif op == "references":
        assert actual["precision"] == "textual" and actual["complete"] and not actual["lineTruncated"]
        differences.append("coverage")
    elif op == "deps":
        if request.get("glob") != "src/*.{ts,tsx}":
            if "unresolved" in expected:
                expected["unresolved"] = [{"from":"invalid/brk.ts","source":"./gone.js","line":2}]
            expected["incomplete"]["unresolved"] = 1
            differences.append("recoveredUnresolvedImport")
            if request.get("glob") is None:
                expected["incomplete"]["dynamicImports"] = 2
                if isinstance(expected["externals"], dict):
                    expected["externals"].pop("@/helpers")
                differences.append("literalDynamicAndAliasClassification")
        else:
            assert actual["complete"] and actual["filesParsed"] == 3
        differences.append("coverage")
    assert_contract(expected, actual, op)
    return differences


def reject(client, code=None, **arguments):
    result = client.tool("kvalah_compute", arguments)
    assert result["isError"], (arguments, result)
    if code:
        assert result["structuredContent"]["error"]["code"] == code, (arguments, result)
    rendered = json.dumps(result)
    assert OUTSIDE not in rendered
    return True


def junction_or_symlink(path, target):
    if not WINDOWS:
        path.symlink_to(target, target_is_directory=True)
        return
    shell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    env = dict(os.environ, KVALAH_QA_AST_LINK=str(path), KVALAH_QA_AST_TARGET=str(target))
    command = "$ErrorActionPreference='Stop'\nNew-Item -ItemType Junction -Path $env:KVALAH_QA_AST_LINK -Target $env:KVALAH_QA_AST_TARGET | Out-Null"
    subprocess.run([str(shell), "-NoProfile", "-NonInteractive", "-Command", command],
                   env=env, capture_output=True, check=True, timeout=15)


def safety(client, root, sandbox):
    outside = sandbox / "outside"
    foreign = write(outside, "flag.ts", f"export const {OUTSIDE.replace('-', '_')} = 1;\n")
    original = foreign.read_bytes()
    inside = write(root, "replaced/flag.ts", "export const inside = 'fixture';\n")
    assert client.operation(op="outline", path="replaced/flag.ts")["symbols"][0]["name"] == "inside"
    inside.parent.rename(root / "moved-inside")
    reparse = root / "replaced"
    junction_or_symlink(reparse, outside)
    os.link(foreign, root / "hard.ts")
    try:
        reject(client, "LINK_DENIED", op="outline", path="replaced/flag.ts")
        reject(client, "LINK_DENIED", op="outline", path="hard.ts")
        reject(client, "INVALID_PATH", op="outline", path="../outside/flag.ts")
        reject(client, "INVALID_PATH", op="outline", path=str(foreign))
        for op, args in [("symbols", {}), ("references", {"name":"flag"}), ("deps", {"full":True})]:
            value = client.operation(op=op, glob="replaced/**", **args)
            assert "replaced/" not in json.dumps(value), value
    finally:
        if WINDOWS:
            os.rmdir(reparse)
        else:
            reparse.unlink()
    assert foreign.read_bytes() == original

    write(root, ".env.qa.js", "export const hidden = 'fixture';\n")
    contents = "s" + "k-proj-" + "QaZ" * 12
    write(root, "cases/escaped.ts", 'import "\\u0073' + contents[1:] + '";\n')
    encoded = client.operation(op="outline", path="cases/escaped.ts")
    assert not encoded["complete"] and encoded["withheld"] == 1 and not encoded["imports"]
    assert contents not in json.dumps(encoded)
    write(root, "cases/plain.ts", f'export const api_key = "{contents}";\n')
    write(root, "cases/bad.ts", b"const bad = '\xff';")
    (root / "cases" / "large.ts").touch()
    with (root / "cases" / "large.ts").open("r+b") as file:
        file.truncate(1_000_001)
    reject(client, "FILE_TOO_LARGE", op="outline", path="cases/large.ts")
    reject(client, "NON_TEXT_FILE", op="outline", path="cases/bad.ts")
    reject(client, "PATH_DENIED", op="outline", path=".env.qa.js")
    reject(client, "SENSITIVE_CONTENT", op="outline", path="cases/plain.ts")
    report = client.operation(op="deps", glob="cases/**")
    assert not report["complete"] and report["incomplete"]["skippedFiles"] == 3, report
    assert report["incomplete"]["withheld"] == 1, report

    write(root, "paths/tsconfig.json", '{ // fixture\n "compilerOptions": {"paths": {"@demo/*":["./src/*"]}}\n}')
    write(root, "paths/main.ts", 'import "@demo/path"; import "./ok"; import("./ok"); import(runtimeName);\n')
    write(root, "paths/ok.ts", "export const value = 1;\n")
    graph = client.operation(op="deps", glob="paths/*.ts", full=True)
    assert graph["files"] == 2 and graph["edges"] == 1 and not graph["complete"], graph
    assert graph["incomplete"]["aliasConfigs"] == 1 and graph["incomplete"]["dynamicImports"] == 2, graph
    assert graph["graph"] == {"paths/main.ts":["paths/ok.ts"],"paths/ok.ts":[]}, graph
    write(root, "paths/tsconfig.json", r'{"compilerOptions":{"\u0070aths":{"@demo/*":["./*"]}}}')
    write(root, "paths/main.ts", 'import "@demo/path";\n')
    escaped_config = client.operation(op="deps", glob="paths/*.ts")
    assert escaped_config["incomplete"]["aliasConfigs"] == 1
    assert escaped_config["incomplete"]["configProblems"] == 0 and not escaped_config["complete"]
    assert escaped_config["incomplete"]["dynamicImports"] == 0
    write(root, "paths/tsconfig.json", '{ // JSONC without visible resolution keys\n "compilerOptions": {}\n}')
    unknown_config = client.operation(op="deps", glob="paths/*.ts")
    assert unknown_config["incomplete"]["configProblems"] == 1 and not unknown_config["complete"]
    for config in ('{"compilerOptions":{"baseUrl":"./src"}}', '{"extends":"./base.json"}'):
        write(root, "paths/tsconfig.json", config)
        graph = client.operation(op="deps", glob="paths/*.ts")
        assert graph["incomplete"]["aliasConfigs"] == 1 and not graph["complete"]
        assert graph["incomplete"]["configProblems"] == 0
    write(root, "paths/absolute.ts", 'import "file:///outside.ts"; import "C:/outside.ts"; import "../../outside.ts";\n')
    absolute = client.operation(op="deps", glob="paths/absolute.ts")
    assert absolute["incomplete"]["unresolved"] == 3 and not absolute["externals"] and not absolute["complete"]
    write(root, "cases/line.ts", " " * 4001 + "TextualTail\n")
    refs = client.operation(op="references", glob="cases/line.ts", name="TextualTail")
    assert refs["lineTruncated"] and not refs["complete"] and refs["totalMatches"] == 0

    return {"link_kind":"junction" if WINDOWS else "symlink","directory_replacement":True,
            "hardlink":True,"decoded_secret_redacted":True,"oversize_file":True,
            "scope_unchanged":True,"config_alias_and_dynamic":True,"escaped_and_unknown_config":True,
            "base_url_and_extends":True,"text_line_limit":True}


def syntax_coverage(native, oracle, root):
    fixtures = {
        "dialects/source.js": "export const π = 3;\n",
        "dialects/view.jsx": 'const marker = "🙂"; export const café = <div />;\r\n',
        "dialects/assertion.ts": "const value: unknown = 1;\r\nexport const amount = <number>value;\r\n",
        "dialects/widget.tsx": (
            "export function Widget(): JSX.Element {\r\n"
            "  async function follow() { return import('./source.js'); }\r\n"
            "  return <div onClick={follow}>🙂</div>;\r\n}\r\n"
        ),
    }
    for name, source in fixtures.items():
        write(root, name, source)
        actual = native.operation(op="outline", path=name)
        expected = oracle.operation(op="outline", path=name)
        assert actual["complete"] and expected["parseErrors"] == 0, (name, actual, expected)
        assert actual["language"] == expected["language"]
        check_positions(actual, fixtures)
        if name.endswith(".tsx"):
            assert {"Widget", "follow"} <= {row["name"] for row in actual["symbols"]}
            assert actual["imports"] == [{"source":"./source.js","line":2,"kind":"dynamic","names":[]}]

    names = ", ".join(f"binding_{index:04}" for index in range(321))
    wide = "wide/main.ts"
    write(root, wide, f"import {{ {names} }} from './source.js';\nexport {{ {names} }} from './source.js';\n")
    write(root, "wide/source.ts", "export const fixture = 1;\n")
    actual = native.operation(op="outline", path=wide)
    expected = oracle.operation(op="outline", path=wide)
    assert actual["complete"] and not actual["truncated"]
    assert [len(row["names"]) for row in actual["imports"]] == [321, 321]
    assert actual["imports"] == expected["imports"] and actual["exports"] == expected["exports"]
    graph = native.operation(op="deps", glob="wide/*.ts", full=True)
    assert graph["complete"] and graph["graph"] == {wide:["wide/source.ts"],"wide/source.ts":[]}
    return {"dialects":len(fixtures),"utf16_crlf_and_astral":True,"nested_definition_and_import":True,
            "named_imports":321,"named_reexports":321,"resolved_edges":graph["edges"]}


def limits_and_cancel(native, root):
    count = 5_003
    folder = root / "index"
    folder.mkdir()
    for i in range(count):
        next_file = min(i + 1, 4_999)
        data = f"import './node-{next_file:05}.js';\nexport const v{i} = {i};\n"
        write(folder, f"node-{i:05}.ts", data)
    request = {"name":"kvalah_compute","arguments":{"op":"deps","glob":"index/*.ts"}}
    running = native.send("tools/call", request)
    assert native.request("ping")["result"] == {}
    native.notify("notifications/cancelled", {"requestId":running})
    start = time.perf_counter()
    probe = native.operation(op="outline", path="index/node-00000.ts")
    assert probe["complete"] and probe["symbols"][0]["name"] == "v0"
    latency = round((time.perf_counter() - start) * 1000, 3)
    try:
        reply = native.receive(running, timeout=0.2)
    except TimeoutError:
        reply = None
    assert reply is None, reply
    value = native.operation(op="deps", glob="index/*.ts")
    assert value["files"] == 5000 and value["edges"] == 5000, value
    assert value["truncated"] and not value["complete"] and value["incomplete"]["truncated"]
    assert value["cycles"] == [["index/node-04999.ts"]], value
    return {"index_files":value["files"],"truncated":True,"iterative_chain_edges":value["edges"],
            "active_cancellation":"suppressed","next_request_ms":latency}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda value: Path(value).resolve(strict=True), required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    node = shutil.which("node")
    assert node, "Node is required for the unchanged oracle only"
    frozen = json.loads(FIXTURE.read_bytes())
    observations = []
    receipt = {"platform":platform.system(),"machine":platform.machine(),"source_sha":args.source_sha,
               "binary_sha256":file_sha256(args.binary),"oracle_fixture_sha256":file_sha256(FIXTURE),
               "native_path_without_node":True}
    with tempfile.TemporaryDirectory(prefix="kvalah-ast-check-") as tmp:
        work = Path(tmp)
        root = work / "code интеллект"
        for name, contents in frozen["fixture"].items():
            write(root, name, contents)
        flags = {"KVALAH_MCP_MAX_CHARS":"1000000"}
        with Client(args.binary, root, work/"native", native=True, flags=flags) as native:
            with Client(node, root, work/"node", native=False, flags=flags) as oracle:
                for row in frozen["observations"]:
                    req = row["request"]
                    expected = row["result"]
                    previous = result_without_elapsed(oracle.operation(**req))
                    assert previous == expected, ("Node oracle changed", req, previous, expected)
                    actual = result_without_elapsed(native.operation(**req))
                    outcome = parity_case(req, previous, actual, frozen["fixture"])
                    observations.append({"request":req,"comparison":outcome,"rust":actual})
                for row in frozen["errors"]:
                    req = row["request"]
                    old = oracle.request("tools/call", {"name":"kvalah_compute","arguments":req})
                    assert row["isError"] == bool("error" in old or old["result"].get("isError"))
                    reject(native, **req)
                receipt["syntax_coverage"] = syntax_coverage(native, oracle, root)
            receipt["security"] = safety(native, root, work)
            receipt["limits_and_cancellation"] = limits_and_cancel(native, root)
            before = native.resources()
            for _ in range(24):
                native.operation(op="outline", path="src/a.ts")
                native.operation(op="deps", glob="src/*.{ts,tsx}")
            after = native.resources()
            assert after["child_count"] == before["child_count"] == 0
            assert after["open_handles"] <= before["open_handles"] + 2
            assert after["thread_count"] == before["thread_count"]
            assert after["rss_bytes"] - before["rss_bytes"] <= 32 * 1024 * 1024
            receipt["resources"] = {"before":before,"after":after,"requests":48}
    receipt["differential_cases"] = len(observations)
    receipt["node_error_cases"] = len(frozen["errors"])
    receipt["status"] = "PASS"
    if args.output:
        args.output.write_text(json.dumps({**receipt,"observations":observations},indent=2,ensure_ascii=False) + "\n",
                               encoding="utf-8",newline="\n")
    print(json.dumps(receipt,indent=2))


if __name__ == "__main__":
    main()
