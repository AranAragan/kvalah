"""Pair Node v0.4 and native MCP calls over an identical warmed synthetic corpus."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import platform
import shutil
import statistics
import tempfile
import threading
import time

from protocol import Client, file_sha256, result_without_elapsed

OPERATIONS = {
    "search": {"op":"search","pattern":"review","glob":"**/*.rs","maxResults":16},
    "hash": {"op":"hash","glob":"**/*.rs"},
    "stats": {"op":"stats","glob":"**/*.rs"},
    "todo": {"op":"todo","glob":"**/*.rs","maxResults":16},
}


def create_corpus(root):
    paths = []
    bytes_read = 0
    digest = hashlib.sha256()
    for index in range(384):
        name = f"group-{index % 12:02}/item-{index:04}.rs"
        target = root / name
        target.parent.mkdir(parents=True, exist_ok=True)
        payload = (f"// TODO review {index:04} — контроль\n"
                   + "// synthetic text for repeatable read-only measurements\n" * 56).encode("utf-8")
        target.write_bytes(payload)
        paths.append(name)
        bytes_read += len(payload)
        digest.update(name.encode("utf-8") + b"\0" + hashlib.sha256(payload).digest())
    return {"files":len(paths),"bytes":bytes_read,"sha256":digest.hexdigest()}


def io_counts(result):
    if result["op"] == "hash":
        good = [item for item in result["files"] if "sha256" in item]
        return len(good), sum(item["bytes"] for item in good)
    if result["op"] == "stats":
        return sum(item["files"] for item in result["byExtension"].values()), result["bytes"]
    return result["filesScanned"], result["scannedBytes"]


def cpu(proc):
    times = proc.cpu_times()
    return times.user + times.system


def percentile(values, fraction):
    ordered = sorted(values)
    return ordered[math.ceil(len(ordered) * fraction) - 1]


def summarize(values):
    return {"median_ms":round(statistics.median(values),3),
            "p95_ms":round(percentile(values,0.95),3),"n":len(values)}


def run(binary, node, sample_count):
    with tempfile.TemporaryDirectory(prefix="kvalah offload bench ") as directory:
        base = Path(directory)
        root = base / "corpus"
        corpus = create_corpus(root)
        with Client(binary,root,base/"native",native=True) as rust, Client(
            node,root,base/"oracle",native=False
        ) as legacy:
            clients = {"rust":rust,"node":legacy}
            for _ in range(2):
                for request in OPERATIONS.values():
                    for client in clients.values():
                        client.operation(**request)

            timings = {impl:{op:[] for op in OPERATIONS} for impl in clients}
            read_totals = {impl:[0,0] for impl in clients}
            peak = {impl:client.proc.memory_info().rss for impl,client in clients.items()}
            initial_cpu = {impl:cpu(client.proc) for impl,client in clients.items()}
            stop = threading.Event()

            def sample():
                while not stop.wait(0.005):
                    for impl, client in clients.items():
                        peak[impl] = max(peak[impl], client.proc.memory_info().rss)

            observer = threading.Thread(target=sample,daemon=True)
            observer.start()
            try:
                for turn in range(sample_count):
                    # Alternate order to share the same warm filesystem cache fairly.
                    order = ("rust","node") if turn % 2 == 0 else ("node","rust")
                    for op, request in OPERATIONS.items():
                        pair = {}
                        for impl in order:
                            start = time.perf_counter_ns()
                            value = clients[impl].operation(**request)
                            timings[impl][op].append((time.perf_counter_ns() - start) / 1_000_000)
                            pair[impl] = result_without_elapsed(value)
                            files, size = io_counts(value)
                            assert (files,size) == (corpus["files"],corpus["bytes"]), (op,impl,files,size)
                            read_totals[impl][0] += files
                            read_totals[impl][1] += size
                        assert pair["rust"] == pair["node"], op
            finally:
                stop.set()
                observer.join()

            implementations = {}
            for impl, client in clients.items():
                values = timings[impl]
                implementations[impl] = {
                    **summarize([t for samples in values.values() for t in samples]),
                    "operations":{key:summarize(series) for key,series in values.items()},
                    "peak_sampled_rss_bytes":max(peak[impl],client.proc.memory_info().rss),
                    "cpu_seconds":round(cpu(client.proc) - initial_cpu[impl],4),
                    "files_processed":read_totals[impl][0],
                    "logical_bytes_read":read_totals[impl][1],
                }
    return {
        "status":"PASS","platform":platform.system(),"machine":platform.machine(),
        "rust_binary_sha256":file_sha256(binary),"oracle_version":"0.4.0",
        "pairs_per_operation":sample_count,"corpus":corpus,
        "rss_sampling_interval_ms":5,"implementations":implementations,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary",type=lambda path: Path(path).resolve(strict=True),required=True)
    parser.add_argument("--node",default=shutil.which("node"))
    parser.add_argument("--samples",type=int,default=24)
    parser.add_argument("--source-sha")
    parser.add_argument("--output",type=Path)
    args = parser.parse_args()
    assert args.node and 8 <= args.samples <= 100, "Require Node and 8–100 benchmark pairs per operation"
    result = run(args.binary,args.node,args.samples)
    result["source_sha"] = args.source_sha
    raw = json.dumps(result,indent=2,ensure_ascii=False)
    if args.output:
        args.output.write_text(raw + "\n",encoding="utf-8")
    print(raw)


if __name__ == "__main__":
    main()
