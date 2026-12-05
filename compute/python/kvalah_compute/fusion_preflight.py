"""Local memory probes with disposable expert weights and maximum-length rows."""

import math
import sys
import tempfile
import time
from pathlib import Path
from contextlib import contextmanager

import numpy as np
from safetensors.numpy import save_file

from .darwin_memory import FootprintTrace
from .errors import SidecarError
from .fusion_runtime import _training, acquire, release, schema_for


def run(msg, *, permit, emit):
    if msg.get("backend") == "cuda" and sys.platform == "win32":
        return _run_windows_cuda(msg, permit=permit, emit=emit)
    if sys.platform!="darwin" or msg.get("backend")!="mlx":
        raise SidecarError("ARCHITECTURE","Fusion MLX preflight requires an Apple Silicon Mac")
    import mlx.core as mx

    if not mx.metal.is_available():
        raise SidecarError("RUNTIME_REQUIRED","MLX Metal support is unavailable")
    context=msg.get("max_length")
    limit=msg.get("memory_limit_bytes")
    training=msg["training"]
    steps,accum=_training(training)
    if context not in (64,128,256,512,1024) or steps>8 or accum>4 or type(limit)!=int or limit<768*1024**2:
        raise SidecarError("INVALID_SCHEMA","invalid Fusion memory probe limits")
    if not all(hasattr(mx,name) for name in ("set_memory_limit","set_cache_limit","reset_peak_memory","get_peak_memory",
                                           "get_active_memory","get_cache_memory","clear_cache","synchronize")):
        raise SidecarError("RUNTIME_REQUIRED","this MLX version cannot measure Fusion memory")
    old_limit=mx.set_memory_limit(limit)
    old_cache=mx.set_cache_limit(0)
    samples=[]
    cid=msg["id"]
    release()
    try:
        with tempfile.TemporaryDirectory(prefix="kvalah-mlx-preflight-") as directory:
            checkpoint=Path(directory)/"disposable.safetensors"
            for phase,residency in enumerate(("cold","warm")):
                mx.synchronize()
                mx.reset_peak_memory()
                emit({"type":"memory_phase","id":cid,"residency":residency})
                with FootprintTrace() as trace:
                    initial_active=int(mx.get_active_memory())
                    start=time.perf_counter()
                    backend,warm=acquire(msg,permit,emit)
                    if warm!=(phase==1):
                        raise SidecarError("INVALID_SCHEMA","unexpected MLX residency")
                    mx.eval(backend.lm.parameters());mx.synchronize()
                    loaded=trace.mark()
                    load_seconds=time.perf_counter()-start
                    spec=msg["expert"]
                    schema=schema_for(spec,backend.width,len(backend.layers))
                    mask=msg.get("parameter_mask")
                    if mask is not None:
                        if not isinstance(mask,list) or not mask or len(set(mask))!=len(mask) or any(not schema.get(k,(None,False))[1] for k in mask):
                            raise SidecarError("INVALID_SCHEMA","invalid Fusion probe parameter mask")
                        schema={k:(shape,active and k in mask) for k,(shape,active) in schema.items()}
                    if sum(4*math.prod(shape) for shape,_ in schema.values())>128*1024**2:
                        raise SidecarError("LOW_MEMORY","expert exceeds the bounded probe weight budget")
                    if phase==0:
                        save_file({name:np.full(shape,0.005,dtype=np.float32) for name,(shape,_) in schema.items()},checkpoint)
                    permit(cid,1+phase*(steps+1))
                    backend.install(spec,checkpoint,schema)
                    backend.optimizer(training)
                    mx.synchronize(); installed=trace.mark()
                    tokens=[1+i%min(127,backend.vocab-1) for i in range(context)]
                    row={"input_ids":tokens,"target_mask":[0]+[1]*(context-1)}
                    for step in range(steps):
                        permit(cid,2+phase*(steps+1)+step)
                        backend.step([row]*accum)
                        mx.synchronize();trace.mark()
                    permit(cid,3+phase*(steps+1)+steps)
                    save_file(backend.arrays(),Path(directory)/"measured.safetensors")
                    mx.synchronize();trace.mark()
                    active,cache,peak=map(int,(mx.get_active_memory(),mx.get_cache_memory(),mx.get_peak_memory()))
                    if not 0<peak<=limit:
                        raise SidecarError("LOW_MEMORY","MLX exceeded the local probe allowance")
                samples.append({"residency":residency,"baseline_footprint_bytes":trace.baseline,
                                "model_loaded_footprint_bytes":loaded,"installed_footprint_bytes":installed,
                                "peak_footprint_bytes":trace.peak,"additional_peak_bytes":max(0,trace.peak-trace.baseline,peak-initial_active),
                                "mlx_baseline_active_bytes":initial_active,"mlx_active_bytes":active,"mlx_cache_bytes":cache,
                                "mlx_peak_bytes":peak,"model_load_s":load_seconds,"wall_s":time.perf_counter()-start})
                backend.clear()
                mx.clear_cache()
        return {"method":"darwin-task-vm-info-v1","context":context,"optimizer_steps":steps,"memory_limit_bytes":limit,"samples":samples}
    finally:
        release()
        mx.clear_cache()
        mx.set_cache_limit(old_cache)
        mx.set_memory_limit(old_limit)


class _CudaTrace:
    def __init__(self, cid, emit):
        self.cid = cid
        self.emit = emit
        self.start = time.perf_counter_ns()
        self.torch = None

    def mark(self, name, state, started):
        now = time.perf_counter_ns()
        event = {"type": "preflight_diagnostic", "id": self.cid, "stage": name, "state": state,
                 "mono_ms": (now - self.start) // 1_000_000}
        if state != "start":
            event["duration_ms"] = (now - started) // 1_000_000
        if self.torch is not None and self.torch.cuda.is_initialized():
            event["allocated_bytes"] = self.torch.cuda.memory_allocated(0)
            event["reserved_bytes"] = self.torch.cuda.memory_reserved(0)
        self.emit(event)

    @contextmanager
    def stage(self, name):
        started = time.perf_counter_ns()
        self.mark(name, "start", started)
        try:
            yield
        except Exception:
            self.mark(name, "error", started)
            raise
        else:
            self.mark(name, "end", started)


def _run_windows_cuda(msg, *, permit, emit):
    trace = _CudaTrace(msg["id"], emit)
    with trace.stage("imports"):
        import torch
        from bitsandbytes.nn import Linear4bit
    trace.torch = torch

    context = msg.get("max_length")
    limit = msg.get("memory_limit_bytes")
    training = msg["training"]
    steps, accumulation = _training(training)
    if (context not in (64, 128, 256, 512, 1024) or steps > 8 or accumulation > 4
            or type(limit) is not int or limit < 768 * 1024**2):
        raise SidecarError("INVALID_SCHEMA", "invalid Fusion CUDA probe limits")
    with trace.stage("cuda_device"):
        device = torch.cuda.get_device_properties(0)
    if str(getattr(device, "uuid", None)).removeprefix("GPU-").lower() != msg.get("cuda_device_uuid"):
        raise SidecarError("RUNTIME_MISMATCH", "CUDA device differs from the governed GPU")
    if limit > device.total_memory:
        raise SidecarError("LOW_MEMORY", "allocator allowance exceeds device memory")
    expected_dtype = torch.bfloat16 if torch.cuda.is_bf16_supported(including_emulation=False) else torch.float16
    fraction = torch.cuda.memory.get_per_process_memory_fraction(0)
    cid = msg["id"]
    samples = []
    release()
    torch.cuda.memory.set_per_process_memory_fraction(limit / device.total_memory, 0)
    try:
        with tempfile.TemporaryDirectory(prefix="kvalah-cuda-preflight-") as directory:
            path = Path(directory) / "disposable.safetensors"
            for phase, residency in enumerate(("cold", "warm")):
                torch.cuda.synchronize(0)
                torch.cuda.reset_peak_memory_stats(0)
                baseline = int(torch.cuda.memory_reserved(0))
                emit({"type": "memory_phase", "id": cid, "residency": residency})
                start = time.perf_counter()
                with trace.stage("model_acquire"):
                    backend, warm = acquire(msg, permit, emit, stage=trace.stage, cuda_memory_probe=True)
                if warm != (phase == 1):
                    raise SidecarError("INVALID_SCHEMA", "unexpected CUDA residency")
                load = time.perf_counter() - start
                quantized = {p.compute_dtype for p in backend.model.modules() if isinstance(p, Linear4bit)}
                if quantized != {expected_dtype}:
                    raise SidecarError("RUNTIME_MISMATCH", "NF4 compute dtype differs from CUDA capability")
                spec = msg["expert"]
                schema = schema_for(spec, backend.width, len(backend.layers))
                mask = msg.get("parameter_mask")
                if mask is not None:
                    if not isinstance(mask, list) or not mask or len(set(mask)) != len(mask) or any(
                            not schema.get(key, (None, False))[1] for key in mask):
                        raise SidecarError("INVALID_SCHEMA", "invalid CUDA probe parameter mask")
                    schema = {key: (shape, live and key in mask) for key, (shape, live) in schema.items()}
                if sum(4 * math.prod(shape) for shape, _ in schema.values()) > 128 * 1024**2:
                    raise SidecarError("LOW_MEMORY", "expert exceeds the bounded probe weight budget")
                if phase == 0:
                    save_file({key: np.full(shape, 0.005, dtype=np.float32)
                               for key, (shape, _) in schema.items()}, path)
                first = 1 + phase * (steps + 1)
                permit(cid, first)
                with trace.stage("adapter_and_optimizer"):
                    backend.install(spec, path, schema)
                    if any(p.dtype != torch.float32 for p in backend.parts.values()):
                        raise SidecarError("INVALID_TENSOR", "CUDA adapters must use FP32")
                    backend.optimizer(training)
                row = {"input_ids": [1 + i % min(127, backend.vocab - 1) for i in range(context)],
                       "target_mask": [0] + [1] * (context - 1)}
                supervised = 0
                for step in range(steps):
                    permit(cid, first + 1 + step)
                    with trace.stage("forward_backward_step"):
                        _, count = backend.step([row] * accumulation)
                    supervised += count
                permit(cid, first + steps + 2)
                arrays = backend.arrays()
                if any(not (arrays[key] == np.float32(0.005)).all()
                       for key, (_, trainable) in schema.items() if not trainable):
                    raise SidecarError("INVALID_TENSOR", "frozen CUDA probe parameters changed")
                moments = {state[key].dtype for state in backend.opt.state.values()
                           for key in ("exp_avg", "exp_avg_sq") if key in state}
                if training["optimizer"] == "adamw" and moments != {torch.float32}:
                    raise SidecarError("INVALID_TENSOR", "CUDA AdamW moments must use FP32")
                save_file(arrays, Path(directory) / "measured.safetensors")
                with trace.stage("synchronize_and_sample_peak"):
                    torch.cuda.synchronize(0)
                    metrics = backend.metrics()
                if not 0 < metrics["peak_allocated_bytes"] <= metrics["peak_reserved_bytes"] <= limit:
                    raise SidecarError("LOW_MEMORY", "CUDA exceeded the local probe allowance")
                samples.append({"residency": residency, "allocator_baseline_bytes": baseline,
                                "additional_peak_bytes": max(0, metrics["peak_reserved_bytes"] - baseline),
                                "model_load_s": load, "wall_s": time.perf_counter() - start,
                                "supervised_tokens": supervised, **metrics})
                backend.clear()
        return {"method": "windows-nvml-torch-allocator-v1", "context": context,
                "optimizer_steps": steps, "memory_limit_bytes": limit, "samples": samples,
                "compute_dtype": str(expected_dtype).removeprefix("torch."),
                "adapter_dtype": "float32", "optimizer_moments_dtype": "float32" if moments else None}
    finally:
        with trace.stage("release"):
            release()
            torch.cuda.memory.set_per_process_memory_fraction(fraction, 0)
