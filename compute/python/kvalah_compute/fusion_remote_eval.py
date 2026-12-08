"""Read-only Fusion evaluation plans, using the existing backends and loss."""

from contextlib import nullcontext
import json
import math
import sys
import time

import numpy as np
from safetensors.numpy import save_file

from .canonical import sha256_file
from .darwin_memory import FootprintTrace, physical_footprint
from .errors import SidecarError
from .fusion_runtime import acquire, checked_path, inspect_checkpoint, read_rows, release, schema_for
from .sft import check_row


MODES = {"bare": ("bare",), "candidate": ("candidate",), "paired": ("candidate", "bare")}


def _working_set_windows():
    import ctypes
    from ctypes import wintypes

    class Counters(ctypes.Structure):
        _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD),
                    ("peak_working_set", ctypes.c_size_t), ("working_set", ctypes.c_size_t)] + [
                        (key, ctypes.c_size_t) for key in
                        ("peak_paged", "paged", "peak_nonpaged", "nonpaged", "pagefile", "peak_pagefile")
                    ]

    kernel, psapi = ctypes.windll.kernel32, ctypes.windll.psapi
    current = kernel.GetCurrentProcess
    current.restype = wintypes.HANDLE
    measure = psapi.GetProcessMemoryInfo
    measure.argtypes = (wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD)
    measure.restype = wintypes.BOOL
    info = Counters()
    info.cb = ctypes.sizeof(info)
    if not measure(current(), ctypes.byref(info), info.cb) or not info.working_set:
        raise SidecarError("MEMORY_TELEMETRY", "process working set is unavailable")
    return int(info.working_set)


def _working_set_linux():
    with open("/proc/self/status", encoding="ascii") as stream:
        for line in stream:
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
    raise SidecarError("MEMORY_TELEMETRY", "process resident set is unavailable")


def _trace(required):
    if sys.platform == "darwin":
        reader = physical_footprint
    elif sys.platform == "win32":
        reader = _working_set_windows
    elif sys.platform.startswith("linux"):
        reader = _working_set_linux
    else:
        reader = None
    try:
        if reader:
            return FootprintTrace(reader)
    except (OSError, ValueError, SidecarError):
        if required:
            raise
    if required:
        raise SidecarError("MEMORY_TELEMETRY", "preflight requires measured process memory")
    return nullcontext()


def _resolved_schema(backend, adapter):
    schema = schema_for(adapter["spec"], backend.width, len(backend.layers))
    specs = {t["name"]: (tuple(t["shape"]), t["trainable"]) for t in adapter["tensors"] if t.get("dtype") == "F32"}
    if specs != schema or len(adapter["tensors"]) != len(schema):
        raise SidecarError("INVALID_TENSOR", "signed tensors do not match the loaded architecture")
    return {key: (shape, False) for key, (shape, _) in schema.items()}


def _rows(msg, backend):
    manifest_path = checked_path(msg["paths"]["manifest"])
    if (manifest_path.is_symlink() or manifest_path.stat().st_size > 16 * 1024**2
            or sha256_file(manifest_path) != msg["dataset_manifest_sha256"]):
        raise SidecarError("HASH_MISMATCH", "evaluation dataset manifest digest mismatch")
    with manifest_path.open(encoding="utf8") as stream:
        manifest = json.load(stream)
    expected_rows = msg["expected_rows"]
    expected_tokens = msg["expected_supervised_tokens"]
    split = msg.get("split", "validation")
    if split not in ("validation", "test"):
        raise SidecarError("INVALID_SCHEMA", "invalid evaluation split")
    if (not manifest.get("group_audit") or manifest.get("max_length") != msg["max_length"]
            or manifest.get("split_counts", {}).get(split) != expected_rows
            or manifest.get("tokens_by_split", {}).get(split, {}).get("supervised") != expected_tokens):
        raise SidecarError("TOKEN_MISMATCH", "evaluation manifest differs from the signed contract")
    rows = read_rows(checked_path(msg["paths"]["rows"]), msg["rows_sha256"], msg["max_length"], backend.vocab, split)
    if len(rows) != expected_rows or sum(check_row(row, msg["max_length"]) for row in rows) != expected_tokens:
        raise SidecarError("TOKEN_MISMATCH", "evaluation rows or target tokens differ from the signed contract")
    return rows


def _mark(trace):
    return trace.mark() if trace is not None else None


def _passes(backend, rows, msg, permit, emit, trace, source):
    adapter = msg.get("adapter_schema")
    passes, seen = [], 0
    peak = None
    for mode in MODES[msg["evaluation_mode"]]:
        permit(msg["id"], seen + 1)
        start = time.perf_counter()
        backend.clear()
        if mode == "candidate":
            schema = _resolved_schema(backend, adapter)
            if msg["operation"] == "evaluate":
                inspect_checkpoint(source, msg["checkpoint_sha256"], schema)
            else:
                save_file({key: np.zeros(shape, dtype=np.float32) for key, (shape, _) in schema.items()}, str(source))
            backend.install(adapter["spec"], source, schema)
        _mark(trace)
        nll = compute = 0.0
        count = correct = 0
        for row in rows:
            permit(msg["id"], seen + 1)
            tick = time.perf_counter()
            value = backend.evaluate([row])
            took = (time.perf_counter() - tick) * 1000
            if not math.isfinite(value["nll_sum"]) or value["nll_sum"] < 0:
                raise SidecarError("NONFINITE", "invalid evaluation token losses")
            nll += value["nll_sum"]
            count += value["tokens"]
            correct += value["correct"]
            compute += took
            seen += 1
            measured = backend.metrics()
            allocator = measured.get("peak_reserved_bytes", measured.get("mlx_peak_bytes"))
            if allocator:
                peak = max(peak or 0, allocator)
            footprint = _mark(trace)
            emit({"type": "evaluation_progress", "id": msg["id"], "pass": mode, "rows": seen,
                  "compute_ms": took, "allocator_peak_bytes": allocator, "process_footprint_bytes": footprint})
        if count != sum(row["target_mask"][1:].count(1) for row in rows):
            raise SidecarError("TOKEN_MISMATCH", "backend reported a different number of target tokens")
        if not math.isfinite(nll):
            raise SidecarError("NONFINITE", "evaluation loss sum overflowed")
        passes.append({"mode": mode, "rows": len(rows), "supervised_tokens": count, "sum_nll": nll,
                       "correct_tokens": correct, "finite_loss": True, "finite_logits": None, "compute_ms": compute,
                       "elapsed_ms": (time.perf_counter() - start) * 1000})
    permit(msg["id"], seen + 1)
    return passes, peak


def _pass_group(msg, permit, emit, *, residency=None):
    from contextlib import contextmanager
    from .fusion_runtime import reset_allocator_peak

    preflight = residency is not None
    if preflight:
        emit({"type": "evaluation_sample", "id": msg["id"], "residency": residency})
    reset_allocator_peak(msg["backend"])
    backend = None
    model_load_ms = 0.0
    report_phases = msg.get("evaluation_phase_telemetry") == 1
    phases = {"verification_ms": 0.0, "placement_ms": 0.0}

    @contextmanager
    def stage(name):
        field = "placement_ms" if name == "load_weights_and_device_placement" else "verification_ms"
        if report_phases:
            emit({"type": "evaluation_stage", "id": msg["id"], "stage": field})
        start = time.perf_counter()
        try:
            yield
        finally:
            phases[field] += (time.perf_counter() - start) * 1000

    def observe(event):
        nonlocal model_load_ms
        if event["type"] == "loaded":
            model_load_ms = event["model_load_s"] * 1000
            if report_phases:
                event.update(phases)
        emit(event)

    with _trace(required=preflight) as trace:
        try:
            backend, warm = acquire(msg, permit, observe, stage=stage)
            if preflight and warm != (residency == "warm"):
                raise SidecarError("PREFLIGHT_FAILED", "unexpected model residency during evaluation preflight")
            _mark(trace)
            if preflight:
                n = msg["max_length"]
                rows = [{"input_ids": [1] * n, "target_mask": [0] + [1] * (n - 1)}]
                scratch = checked_path(msg["paths"]["probe_dir"])
                if scratch.is_symlink() or not scratch.is_dir():
                    raise SidecarError("INVALID_SCHEMA", "invalid local evaluation scratch directory")
                source = scratch / "probe.safetensors"
                try:
                    passes, peak = _passes(backend, rows, msg, permit, emit, trace, source)
                finally:
                    source.unlink(missing_ok=True)
            else:
                rows = _rows(msg, backend)
                source = checked_path(msg["paths"]["checkpoint"]) if msg.get("checkpoint_sha256") else None
                passes, peak = _passes(backend, rows, msg, permit, emit, trace, source)
        finally:
            if backend is not None:
                backend.clear()
    return {"passes": passes, "model_load_ms": model_load_ms, "allocator_peak_bytes": peak,
            "process_peak_bytes": trace.peak if trace is not None else None,
            "process_baseline_bytes": trace.baseline if trace is not None else None}


def run_remote(msg, permit, emit):
    if (msg.get("operation") not in ("preflight", "evaluate") or msg.get("evaluation_mode") not in MODES
            or "training" in msg or "parameter_mask" in msg or "result" in msg["paths"]):
        raise SidecarError("INVALID_SCHEMA", "invalid evaluation-only configuration")
    if (msg["evaluation_mode"] == "bare") != (msg.get("adapter_schema") is None):
        raise SidecarError("INVALID_SCHEMA", "evaluation adapter configuration does not match the mode")
    try:
        if msg["operation"] == "evaluate":
            return _pass_group(msg, permit, emit)
        release()
        return {"samples": [{"residency": phase, **_pass_group(msg, permit, emit, residency=phase)}
                            for phase in ("cold", "warm")]}
    finally:
        if msg["operation"] == "preflight" or not msg.get("retain_model", False):
            release()
