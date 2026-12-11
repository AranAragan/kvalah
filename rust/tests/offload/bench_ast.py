"""Paired L2 MCP benchmarks on identical, versioned source corpora."""
import argparse
import hashlib
import json
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import threading
import time
from urllib.request import Request, urlopen

from audit_ast import corpus_audit, matched_subset, outline_evidence, summarize_outlines
from benchmark import cpu, summarize
from protocol import Client, file_sha256, result_without_elapsed

OPS = ("outline", "symbols", "references", "deps")
EXTENSIONS = {".js", ".mjs", ".cjs", ".jsx", ".ts", ".tsx", ".mts", ".cts"}
ARCHIVE_CAP = 64 * 1024 * 1024
SOURCE_CAP = 30_000_000
CORPORA = [
    ("tslib", "microsoft/tslib", "d72d6f70b36286bc3f94a3dda1e64dcb568b1370", (),
     "tslib.es6.js", "__awaiter"),
    ("typescript_compiler", "microsoft/TypeScript", "c63de15a992d37f0d6cec03ac7631872838602cb",
     ("src", "compiler"), "src/compiler/types.ts", "Node"),
]


def dense(root):
    count = 384
    root.mkdir()
    for index in range(count):
        dependencies = "".join(f'import {{ commonName as imported{slot} }} from "./mod{(index+slot+1) % count:03}.js";\n'
                               for slot in range(6))
        content = dependencies + f"export const commonName: number = {index};\nexport function getter() {{ return commonName; }}\n"
        (root / f"mod{index:03}.ts").write_bytes(content.encode("utf-8"))
    return {"kind":"synthetic", "generator":"dense 384-cycle / six links per file"}


def download(repo, sha, target):
    request = Request(f"https://codeload.github.com/{repo}/tar.gz/{sha}",
                      headers={"User-Agent":"kvalah-offload-benchmark"})
    for attempt in range(2):
        try:
            with urlopen(request, timeout=35) as response, target.open("wb") as file:
                assert response.geturl().startswith("https://codeload.github.com/")
                total = 0
                while chunk := response.read(1024 * 1024):
                    total += len(chunk)
                    if total > ARCHIVE_CAP:
                        raise ValueError("Public archive exceeds the fixture size limit")
                    file.write(chunk)
            return
        except OSError:
            if attempt:
                raise


def prepare_public(root, temporary, repo, sha, prefix):
    archive = temporary / (repo.split("/")[-1] + ".tar.gz")
    download(repo, sha, archive)
    archive_sha = file_sha256(archive)
    root.mkdir()
    total = 0
    expected_root = repo.split("/")[-1] + "-" + sha
    with tarfile.open(archive, "r:gz") as source:
        for index, member in enumerate(source):
            if index >= 80_000:
                raise ValueError("Archive entry limit reached")
            parts = member.name.split("/")
            if len(parts) < 2 or parts[0] != expected_root:
                continue
            parts = tuple(parts[1:])
            if prefix and parts[:len(prefix)] != prefix:
                continue
            if not member.isfile() or Path(parts[-1]).suffix.lower() not in EXTENSIONS:
                continue
            if any(not part or part in (".","..") or any(c in part for c in r'\:*?"<>|')
                   or any(ord(c) < 32 for c in part) for part in parts):
                raise ValueError("Unsafe public archive entry")
            total += member.size
            if total > SOURCE_CAP:
                raise ValueError("Extracted code exceeds the fixture size limit")
            content = source.extractfile(member)
            if content is None:
                raise ValueError("Missing archive member")
            target = root.joinpath(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            with target.open("xb") as output, content:
                shutil.copyfileobj(content, output, 64 * 1024)
    archive.unlink()
    return {"kind":"public_source","repository":repo,"revision":sha,
            "subtree":"/".join(prefix) or ".","archive_sha256":archive_sha}


def manifest(root):
    paths = sorted(path for path in root.rglob("*") if path.is_file() and path.suffix.lower() in EXTENSIONS)
    digest = hashlib.sha256()
    names, size = [], 0
    for file in paths:
        name = file.relative_to(root).as_posix()
        names.append(name)
        size += file.stat().st_size
        digest.update(f"{name}\0{file_sha256(file)}\n".encode("utf-8"))
    assert names
    return names, {"files":len(names),"bytes":size,"sha256":digest.hexdigest()}


def select_outline_input(executables, root, scratch, preferred, paths):
    # Keep the entire source corpus for symbols/references/deps. Choose a
    # common readable file for outline and record any skipped preferred input.
    with session(executables["rust"],root,scratch/"rust","rust") as rust, \
         session(executables["node"],root,scratch/"node","node") as node:
        rejected = []
        for path in [preferred, *(item for item in paths if item != preferred)]:
            outcomes = {}
            for name, client in (("rust",rust),("node",node)):
                result = client.tool("kvalah_compute",{"op":"outline","path":path})
                payload = result.get("structuredContent",{})
                outcomes[name] = (payload.get("error",{}).get("code") or payload.get("skipped")
                                  or ("unreadable" if result.get("isError") or "bytes" not in payload else "read"))
            if set(outcomes.values()) == {"read"}:
                return path, rejected
            rejected.append({"path":path,"outcomes":outcomes})
    raise AssertionError("No shared readable outline input")


def operations(anchor, name):
    return {
        "outline":{"op":"outline","path":anchor},
        "symbols":{"op":"symbols","maxResults":80},
        "references":{"op":"references","name":name,"maxResults":80},
        "deps":{"op":"deps"},
    }


def session(executable, root, scratch, name):
    return Client(executable, root, scratch, native=name == "rust", flags={"KVALAH_MCP_MAX_CHARS":"1000000"})


def inspect_corpus(executables, root, scratch, paths):
    with session(executables["rust"], root, scratch/"rust", "rust") as rust, \
         session(executables["node"], root, scratch/"node", "node") as node:
        return corpus_audit({"rust":rust,"node":node}, root, paths)


def cold(executables, root, scratch, requests, pairs):
    measurements = {name:{op:{"initialize":[], "first":[], "cpu_seconds":[], "rss_bytes":[]}
                          for op in OPS} for name in executables}
    for operation, request in requests.items():
        for index in range(pairs):
            order = ["rust","node"] if index % 2 == 0 else ["node","rust"]
            for name in order:
                profile = scratch / f"cold-{operation}-{index}-{name}"
                start = time.perf_counter_ns()
                with session(executables[name], root, profile, name) as client:
                    tools = client.request("tools/list")["result"]["tools"]
                    assert any(tool["name"] == "kvalah_compute" for tool in tools)
                    ready = time.perf_counter_ns()
                    stop = threading.Event()
                    peak = [client.proc.memory_info().rss]

                    def observe():
                        while not stop.wait(0.005):
                            peak[0] = max(peak[0], client.proc.memory_info().rss)

                    observer = threading.Thread(target=observe, daemon=True)
                    observer.start()
                    try:
                        first = time.perf_counter_ns()
                        client.operation(**request)
                        end = time.perf_counter_ns()
                    finally:
                        stop.set()
                        observer.join()
                    row = measurements[name][operation]
                    row["initialize"].append((ready-start)/1_000_000)
                    row["first"].append((end-first)/1_000_000)
                    row["cpu_seconds"].append(round(cpu(client.proc), 5))
                    row["rss_bytes"].append(max(peak[0], client.proc.memory_info().rss))
    return {
        name:{op:{"initialize":summarize(row["initialize"]), "first":summarize(row["first"]),
                  "cpu_seconds":round(sum(row["cpu_seconds"]),5), "peak_sampled_rss_bytes":max(row["rss_bytes"]),
                  "samples":row} for op,row in results.items()}
        for name,results in measurements.items()
    }


def workload(result):
    op = result["op"]
    if op == "outline":
        return {"files":int("bytes" in result),"bytes":result.get("bytes",0),"result_count":len(result.get("symbols",[]))}
    files = result.get("filesIndexed",result.get("filesScanned",result.get("files",0)))
    common = {"files":files,"bytes":result["scannedBytes"]}
    if op == "deps":
        common.update({"graph_edges":result["edges"],"cycles":len(result["cycles"]),
                       "complete":result["complete"],"unresolved":result["incomplete"]["unresolved"]})
    else:
        common["result_count"] = result.get("totalMatches",result.get("total"))
    return common


def steady(executables, root, scratch, requests, paths, pairs, synthetic):
    records = {name:{op:{"latency":[],"cpu_seconds":0,"peak_rss":0,"workload":None} for op in OPS}
               for name in executables}
    result_policy = {}
    with session(executables["rust"],root,scratch/"rust", "rust") as rust, \
         session(executables["node"],root,scratch/"node", "node") as node:
        clients = {"rust":rust,"node":node}
        for client in clients.values():
            for request in requests.values():
                client.operation(**request)
        active, stop = [None], threading.Event()

        def sample():
            cur = active[0]
            if cur is not None:
                name, operation = cur
                record = records[name][operation]
                rss = clients[name].proc.memory_info().rss
                record["peak_rss"] = max(record["peak_rss"], rss)

        def observe():
            while not stop.wait(0.005):
                sample()

        observer = threading.Thread(target=observe,daemon=True)
        observer.start()
        try:
            for index in range(pairs):
                order = ["rust","node"] if index % 2 == 0 else ["node","rust"]
                for op, request in requests.items():
                    pair = {}
                    for name in order:
                        client = clients[name]
                        row = records[name][op]
                        active[0] = (name,op)
                        sample()
                        start_cpu = cpu(client.proc)
                        start = time.perf_counter_ns()
                        value = client.operation(**request)
                        elapsed = (time.perf_counter_ns()-start)/1_000_000
                        row["cpu_seconds"] += cpu(client.proc)-start_cpu
                        row["latency"].append(elapsed)
                        sample()
                        active[0] = None
                        pair[name] = result_without_elapsed(value)
                        work = workload(value)
                        assert row["workload"] is None or row["workload"] == work, (name,op)
                        row["workload"] = work

                    left, right = (records[name][op]["workload"] for name in ("rust","node"))
                    equivalent_reads = all(left[k] == right[k] for k in ("files","bytes"))
                    equivalent_edges = op != "deps" or left["graph_edges"] == right["graph_edges"]
                    equal_results = (pair["rust"].get("matches") == pair["node"].get("matches") if op == "references"
                                     else left.get("result_count") == right.get("result_count"))
                    if synthetic:
                        assert equivalent_reads and equivalent_edges and equal_results, (op,left,right)
                    result_policy[op] = {"equal_read_work":equivalent_reads,"equal_edge_count":equivalent_edges,
                                         "equal_result_count_or_text_matches":equal_results}
        finally:
            active[0] = None
            stop.set()
            observer.join()

        coverage = {name:summarize_outlines([outline_evidence(client, path) for path in paths])
                    for name, client in clients.items()}
        stats = {}
        for name, series in records.items():
            assert not clients[name].proc.children(recursive=True)
            stats[name] = {
                op:{**summarize(row["latency"]),"cpu_seconds":round(row["cpu_seconds"],5),
                    "peak_sampled_rss_bytes":row["peak_rss"],"workload":row["workload"],
                    "samples_ms":row["latency"]}
                for op,row in series.items()
            }

    return {"implementations":stats,"coverage":coverage,"comparability":result_policy,
            "cache_hits":{"rust":0,"node":None}}


def measure(executables, root, scratch, provenance, preferred, needle, args):
    paths, counts = manifest(root)
    anchor, rejected = preferred, []
    if provenance["kind"] != "synthetic":
        anchor, rejected = select_outline_input(executables, root, scratch/"select", preferred, paths)
    requests = operations(anchor, needle)
    first = cold(executables, root, scratch/"cold", requests, args.cold_pairs)
    warm = steady(executables, root, scratch/"warm", requests, paths, args.pairs,
                  provenance["kind"] == "synthetic")
    return {
        "provenance":provenance,"manifest":counts,"outline_input":anchor,
        "preferred_outline_input":preferred,"rejected_outline_inputs":rejected,
        "cold_start":first,**warm,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda path:Path(path).resolve(strict=True), required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--pairs", type=int, default=12, choices=range(3,33))
    parser.add_argument("--cold-pairs", type=int, default=4, choices=range(1,13))
    parser.add_argument("--real",action="store_true")
    parser.add_argument("--output",type=Path)
    parser.add_argument("--coverage-output",type=Path,help="Write the per-file TypeScript audit separately")
    args = parser.parse_args()
    if args.coverage_output and not args.real:
        parser.error("--coverage-output requires --real")
    node = shutil.which("node")
    assert node
    executables = {"rust":args.binary,"node":node}
    result = {"status":"PASS","source_sha":args.source_sha,"binary_sha256":file_sha256(args.binary),
              "platform":platform.system(),"machine":platform.machine(),
              "node_version":subprocess.check_output([node, "--version"],text=True).strip(),
              "oracle_lock_sha256":file_sha256(Path(__file__).resolve().parents[3] / "offload/package-lock.json"),
              "warm_pairs_per_operation":args.pairs,"cold_pairs_per_operation":args.cold_pairs,
              "rss_sampling_ms":5,"cold_scope":"fresh MCP process, no filesystem cache flush","corpora":{}}
    per_file = None

    with tempfile.TemporaryDirectory(prefix="kvalah-offload-ast-bench-") as directory:
        base = Path(directory)
        for name, repo, sha, prefix, anchor, needle in [("dense",None,None,(),"mod000.ts","commonName")] + (
            CORPORA if args.real else []
        ):
            root = base / name
            provenance = dense(root) if repo is None else prepare_public(root,base,repo,sha,prefix)
            data = measure(executables,root,base/(name+"-profiles"),provenance,anchor,needle,args)
            result["corpora"][name] = data
            counts = data["manifest"]
            print(f"measured {name}: {counts['files']} files, {counts['bytes']} bytes",flush=True)

            if name == "typescript_compiler":
                paths, _ = manifest(root)
                per_file = inspect_corpus(executables,root,base/"compiler-audit",paths)
                assert data["coverage"] == per_file["coverage"]
                matched_name = "typescript_compiler_matched"
                target = base / matched_name
                names = matched_subset(per_file,root,target)
                matched = measure(executables,target,base/"matched-profiles",{
                    **provenance, "kind":"matched_public_source", "parent_manifest_sha256":counts["sha256"],
                    "selection":"fully parsed by both MCP implementations under their ordinary policy",
                },data["outline_input"] if data["outline_input"] in names else names[0],needle,args)
                assert all(row["parsed"] == len(names) for row in matched["coverage"].values())
                result["corpora"][matched_name] = matched
                per_file["matched_paths"] = names
                per_file["manifest"] = counts
                per_file["matched_manifest"] = matched["manifest"]
                per_file["provenance"] = provenance
                print(f"measured {matched_name}: {len(names)} files, {matched['manifest']['bytes']} bytes",flush=True)
            if name == "dense":
                result["cold_start"] = data["cold_start"]

    if args.coverage_output:
        header = {key:result[key] for key in ("source_sha","binary_sha256","platform","machine","node_version","oracle_lock_sha256")}
        args.coverage_output.write_text(json.dumps({**header,**per_file},indent=2) + "\n",encoding="utf-8",newline="\n")

    payload = json.dumps(result,indent=2) + "\n"
    if args.output:
        args.output.write_text(payload,encoding="utf-8",newline="\n")
    else:
        print(payload,end="")


if __name__ == "__main__":
    main()
