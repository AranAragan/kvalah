"""Run the exact B01 fixtures on one host and record child CPU time and peak RSS."""

import argparse
import json
import os
import platform
import random
import statistics
import subprocess
import time
from pathlib import Path


def on_windows(command):
    import ctypes as ct
    import threading
    from ctypes import wintypes as win

    class MemoryCounters(ct.Structure):
        _fields_ = [("size", win.DWORD), ("page_faults", win.DWORD)] + [
            (name, ct.c_size_t) for name in (
                "peak_working_set", "working_set", "peak_paged", "paged",
                "peak_nonpaged", "nonpaged", "page_file", "peak_page_file",
            )
        ]

    times = ct.WinDLL("kernel32", use_last_error=True).GetProcessTimes
    times.argtypes = [win.HANDLE] + [ct.POINTER(win.FILETIME)] * 4
    times.restype = win.BOOL
    memory = ct.WinDLL("psapi", use_last_error=True).GetProcessMemoryInfo
    memory.argtypes = [win.HANDLE, ct.POINTER(MemoryCounters), win.DWORD]
    memory.restype = win.BOOL
    begin = time.perf_counter_ns()
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        handle = win.HANDLE(int(child._handle))
        polling = threading.Event()
        peak = 0

        def sample():
            nonlocal peak
            counters = MemoryCounters()
            counters.size = ct.sizeof(counters)
            if memory(handle, ct.byref(counters), counters.size):
                peak = max(peak, counters.peak_working_set)

        def collect():
            while not polling.wait(0.005):
                sample()

        sample()
        sampler = threading.Thread(target=collect)
        sampler.start()
        try:
            stdout, stderr = child.communicate(timeout=120)
        except subprocess.TimeoutExpired:
            child.kill()
            child.communicate()
            raise
        finally:
            polling.set()
            sampler.join()
        end = time.perf_counter_ns()
        if child.returncode:
            raise RuntimeError(stderr.decode(errors="replace"))
        arguments = [win.FILETIME() for _ in range(4)]
        if not times(handle, *(ct.byref(value) for value in arguments)):
            raise ct.WinError(ct.get_last_error())
        kernel, user = ((value.dwHighDateTime << 32) + value.dwLowDateTime for value in arguments[2:])
        sample()
        if not peak:
            raise RuntimeError("Windows process peak working set unavailable")
    return json.loads(stdout), (kernel + user) / 10_000_000, peak, end - begin


def on_posix(command):
    import tempfile

    begin = time.perf_counter_ns()
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        with subprocess.Popen(command, stdout=stdout, stderr=stderr) as child:
            _, status, metrics = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
            end = time.perf_counter_ns()
        if child.returncode:
            stderr.seek(0)
            raise RuntimeError(stderr.read().decode(errors="replace"))
        stdout.seek(0)
        peak = metrics.ru_maxrss * (1 if platform.system() == "Darwin" else 1024)
        return json.load(stdout), metrics.ru_utime + metrics.ru_stime, peak, end - begin


def median_tables(samples):
    metrics = ("p50_ns", "p95_ns", "p99_ns", "ops_per_second")
    return {
        "operations": {
            op: {name: statistics.median(sample["operations"][op][name] for sample in samples)
                 for name in metrics}
            for op in samples[0]["operations"]
        },
        "whole_process": {
            name: statistics.median(sample[name] for sample in samples)
            for name in ("cpu_seconds", "peak_resident_bytes", "wall_ns")
        },
    }


def paired_delta(values):
    rng = random.Random(2401)
    estimates = sorted(statistics.median(rng.choices(values, k=len(values))) for _ in range(5000))
    return {"median": statistics.median(values),
            "bootstrap_95_percent": [estimates[125], estimates[4874]]}


def compare_pairs(records):
    pairs = list(zip(records["node"], records["rust"], strict=True))
    return {
        "sign": "Rust minus Node", "bootstrap_replicates": 5000, "bootstrap_seed": 2401,
        "operations": {
            op: {name: paired_delta([rust["operations"][op][name] - node["operations"][op][name]
                                    for node, rust in pairs])
                 for name in ("p50_ns", "p95_ns", "p99_ns", "ops_per_second")}
            for op in records["node"][0]["operations"]
        },
        "whole_process": {
            name: paired_delta([rust[name] - node[name] for node, rust in pairs])
            for name in ("cpu_seconds", "peak_resident_bytes", "wall_ns")
        },
    }


def cpu_name():
    if os.name != "nt":
        return platform.processor() or None
    import winreg

    try:
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE,
                            r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
            return winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    except OSError:
        return platform.processor() or None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("oracle", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--pairs", type=int, default=5)
    parser.add_argument("--iterations", type=int, default=1500)
    args = parser.parse_args()
    if not 1 <= args.pairs <= 20 or not 1 <= args.iterations <= 100_000:
        parser.error("benchmark repeats exceed local bounds")
    root = args.oracle.resolve()
    fixture = Path(__file__).resolve().parent.parent / "fixtures/benchmark.json"
    node_runner = Path(__file__).with_name("bench-node.mjs")
    commands = {
        "node": ["node", str(node_runner), str(root), str(fixture), str(args.iterations)],
        "rust": [str(args.candidate.resolve()), "bench", str(fixture), str(args.iterations)],
    }
    measure = on_windows if os.name == "nt" else on_posix
    records = {name: [] for name in commands}
    inputs = None
    for pair in range(args.pairs):
        for name in ("node", "rust") if pair % 2 == 0 else ("rust", "node"):
            observed, cpu, peak, wall = measure(commands[name])
            if inputs is not None and inputs != observed["inputs"]:
                raise RuntimeError("benchmark inputs and resulting hashes differ")
            inputs = observed["inputs"]
            records[name].append({"pair": pair + 1, "cpu_seconds": cpu,
                                  "peak_resident_bytes": peak, "wall_ns": wall,
                                  "operations": observed["operations"]})
    result = {
        "status": "PASS",
        "benchmark": "B01",
        "environment": {
            "platform": platform.system(), "machine": platform.machine(),
            "os_release": platform.version(), "logical_cpus": os.cpu_count(), "cpu": cpu_name(),
            "node": subprocess.check_output(["node", "--version"], text=True).strip(),
        },
        "iterations_per_operation": args.iterations, "warmup_per_operation": 50,
        "pairs": args.pairs, "inputs": inputs, "samples": records,
        "summary": {name: median_tables(samples) for name, samples in records.items()},
        "paired_differences": compare_pairs(records),
        "memory_metric": "PeakWorkingSetSize" if os.name == "nt" else "ru_maxrss",
        "notes": [
            "The process CPU, peak resident memory and elapsed time include startup and Oracle provenance verification",
            "Per-operation timing excludes process startup, setup and warmup",
            "Both writers check finite FP32 values. Rust additionally checks shape and length before writing",
            "Decode reads a validated header and copies the FP32 payload as owned bytes on both runtimes",
            "Ed25519 includes SPKI and signature decoding and positive verification of the same RFC 8032 vector",
        ],
    }
    args.output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(f"B01 PASS: {args.pairs} pairs on {platform.system()} {platform.machine()}")


if __name__ == "__main__":
    main()
