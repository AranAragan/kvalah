"""Compare opt-in Rust cache against identical work and the unmodified Node oracle."""
import argparse
import json
from pathlib import Path
import platform
import shutil
import tempfile
import threading
import time
from contextlib import ExitStack

from audit_ast import matched_subset
from bench_ast import CORPORA, dense, inspect_corpus, manifest, prepare_public, workload
from benchmark import cpu, summarize
from protocol import Client, file_sha256, result_without_elapsed


def session(executable, root, profile, name):
    flags = {"KVALAH_MCP_MAX_CHARS": "1000000"}
    if name == "rust_cache":
        flags["KVALAH_NATIVE_ANALYSIS_CACHE"] = "1"
    return Client(executable, root, profile, native=name != "node_cache", flags=flags)


def measure(clients, name, request):
    active = clients[name]
    stop = threading.Event()
    peak = active.proc.memory_info().rss

    def sample():
        nonlocal peak
        while not stop.wait(0.005):
            peak = max(peak, active.proc.memory_info().rss)

    sampler = threading.Thread(target=sample, daemon=True)
    sampler.start()
    started_cpu = cpu(active.proc)
    started = time.perf_counter_ns()
    try:
        result = active.operation(**request)
        return result, {
            "wall_ms": (time.perf_counter_ns() - started) / 1_000_000,
            "cpu_s": cpu(active.proc) - started_cpu,
            "peak_rss_bytes": max(peak, active.proc.memory_info().rss),
        }
    finally:
        stop.set()
        sampler.join()


def summarize_trials(trials):
    return {
        **summarize([item["wall_ms"] for item in trials]),
        "cpu_total_s": round(sum(item["cpu_s"] for item in trials), 5),
        "peak_sampled_rss_bytes": max(item["peak_rss_bytes"] for item in trials),
        "samples": trials,
    }


def benchmark(executables, root, temporary, requests, warm_pairs, cold_pairs):
    names = tuple(executables)
    output = {"warm": {}, "first_request": {}, "cache_disk_bytes": 0}
    for operation, request in requests.items():
        cold = {name: [] for name in names}
        for trial in range(cold_pairs):
            order = names[trial % len(names):] + names[:trial % len(names)]
            for name in order:
                start = time.perf_counter_ns()
                profile = temporary / f"cold-{operation}-{trial}-{name}"
                with session(executables[name], root, profile, name) as client:
                    initialize_ms = (time.perf_counter_ns() - start) / 1_000_000
                    value, sample = measure({name: client}, name, request)
                    cold[name].append({**sample, "initialize_ms": initialize_ms, "work": workload(value)})
        output["first_request"][operation] = {name: summarize_trials(cold[name]) for name in names}
        samples = {name: [] for name in names}
        with ExitStack() as stack:
            clients = {
                name: stack.enter_context(session(executables[name], root, temporary / f"warm-{operation}-{name}", name))
                for name in names
            }
            priming = {name: workload(client.operation(**request)) for name, client in clients.items()}
            for trial in range(warm_pairs):
                order = names[trial % len(names):] + names[:trial % len(names)]
                values = {}
                for name in order:
                    values[name], sample = measure(clients, name, request)
                    assert workload(values[name]) == priming[name], (operation, name, "work changed")
                    samples[name].append(sample)
                assert result_without_elapsed(values["rust_uncached"]) == result_without_elapsed(values["rust_cache"]), operation
                if operation == "deps":
                    assert priming["node_cache"]["graph_edges"] == priming["rust_uncached"]["graph_edges"], priming
            for client in clients.values():
                assert not client.proc.children(recursive=True), "A benchmark process left a child"
            status = clients["rust_cache"].tool("kvalah_status", {})["structuredContent"]["analysisCache"]
            assert status["ast"]["hits"] > 0
            if operation == "deps":
                assert status["graph"]["hits"] == warm_pairs
            output["warm"][operation] = {
                "work": priming,
                "exact_rust_payload_match": True,
                "equal_node_read_work": all(
                    priming["rust_cache"][key] == priming["node_cache"][key] for key in ("files", "bytes")
                ),
                "stats": {name: summarize_trials(samples[name]) for name in names},
                "rust_cache": status,
            }
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=lambda value: Path(value).resolve(strict=True), required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--pairs", type=int, choices=range(3, 33), default=12)
    parser.add_argument("--cold-pairs", type=int, choices=range(1, 10), default=3)
    parser.add_argument("--real", action="store_true")
    args = parser.parse_args()
    node = shutil.which("node")
    assert node
    executables = {"rust_uncached": args.binary, "rust_cache": args.binary, "node_cache": node}
    results = {
        "status": "PASS",
        "source_sha": args.source_sha,
        "binary_sha256": file_sha256(args.binary),
        "platform": platform.system(),
        "architecture": platform.machine(),
        "warm_pairs": args.pairs,
        "cold_pairs": args.cold_pairs,
        "cold_method": "fresh MCP process for each request, no OS cache flush",
        "node_cache_note": "AST cache is internal to the unmodified Node oracle; cold samples are its first requests.",
        "corpora": {},
    }
    with tempfile.TemporaryDirectory(prefix="kvalah-analysis-cache-bench-") as tmp:
        directory = Path(tmp)
        synthetic = directory / "synthetic"
        dense(synthetic)
        corpora = {"dense": (synthetic, "mod000.ts", 384, 2304, {"kind": "synthetic"})}
        if args.real:
            _, repo, sha, prefix, _, _ = CORPORA[1]
            original = directory / "typescript-full"
            provenance = prepare_public(original, directory, repo, sha, prefix)
            paths, original_manifest = manifest(original)
            exact = {"rust": args.binary, "node": node}
            audit = inspect_corpus(exact, original, directory / "audit", paths)
            subset = directory / "typescript-matched"
            selected = matched_subset(audit, original, subset)
            assert len(selected) == 63
            corpora["typescript_matched"] = (subset, selected[0], 63, 127, {
                **provenance, "parent_manifest_sha256": original_manifest["sha256"],
                "selection": "fully parsed by both ordinary implementations under their existing policies",
            })
        for name, (root, anchor, files, edges, provenance) in corpora.items():
            requests = {"outline": {"op": "outline", "path": anchor}, "deps": {"op": "deps"}}
            data = benchmark(executables, root, directory / name, requests, args.pairs, args.cold_pairs)
            _, corpus = manifest(root)
            for work in data["warm"]["deps"]["work"].values():
                assert work["files"] == files and work["graph_edges"] == edges, (name, work)
            results["corpora"][name] = {"manifest": corpus, "provenance": provenance, **data}
            print(f"{name}: {files} files and {edges} edges verified", flush=True)
    args.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf8")


if __name__ == "__main__":
    main()
