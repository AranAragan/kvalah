"""Local MLX memory probe with disposable expert weights and maximum-length rows."""

import math
import sys
import tempfile
import time
from pathlib import Path

import numpy as np
from safetensors.numpy import save_file

from .errors import SidecarError
from .fusion_runtime import _training, acquire, release, schema_for


def run(msg, *, permit, emit):
    if sys.platform!="darwin" or msg.get("backend")!="mlx":
        raise SidecarError("ARCHITECTURE","Fusion MLX preflight requires an Apple Silicon Mac")
    import resource
    import mlx.core as mx

    if not mx.metal.is_available():
        raise SidecarError("RUNTIME_REQUIRED","MLX Metal support is unavailable")
    context=msg.get("max_length")
    limit=msg.get("memory_limit_bytes")
    training=msg["training"]
    steps,accum=_training(training)
    if context not in (64,128,256,512,1024) or steps>8 or accum>4 or type(limit)!=int or limit<768*1024**2:
        raise SidecarError("INVALID_SCHEMA","invalid Fusion memory probe limits")
    if not all(hasattr(mx,name) for name in ("set_memory_limit","set_cache_limit","reset_peak_memory","get_peak_memory","clear_cache")):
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
                mx.reset_peak_memory()
                start=time.perf_counter()
                backend,warm=acquire(msg,permit,emit)
                if warm!=(phase==1):
                    raise SidecarError("INVALID_SCHEMA","unexpected MLX residency")
                load_seconds=time.perf_counter()-start
                spec=msg["expert"]
                schema=schema_for(spec,backend.width,len(backend.layers))
                if sum(4*math.prod(shape) for shape,_ in schema.values())>128*1024**2:
                    raise SidecarError("LOW_MEMORY","expert exceeds the bounded probe weight budget")
                if phase==0:
                    save_file({name:np.full(shape,0.005,dtype=np.float32) for name,(shape,_) in schema.items()},checkpoint)
                permit(cid,1+phase*(steps+1))
                backend.install(spec,checkpoint,schema)
                backend.optimizer(training)
                tokens=[1+i%min(127,backend.vocab-1) for i in range(context)]
                row={"input_ids":tokens,"target_mask":[0]+[1]*(context-1)}
                for step in range(steps):
                    permit(cid,2+phase*(steps+1)+step)
                    backend.step([row]*accum)
                # Conservatively include process RSS in addition to MLX active memory.
                # Unified-memory pages may appear in both counters.
                allocator_peak=int(mx.get_peak_memory())
                process_peak=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
                if not 0<allocator_peak<=limit:
                    raise SidecarError("LOW_MEMORY","MLX exceeded the local probe allowance")
                samples.append({"residency":residency,"allocator_peak_bytes":allocator_peak,"process_peak_bytes":process_peak,
                                "total_peak_bytes":allocator_peak+process_peak,"model_load_s":load_seconds,
                                "wall_s":time.perf_counter()-start})
                backend.clear()
                mx.clear_cache()
        return {"context":context,"optimizer_steps":steps,"memory_limit_bytes":limit,"samples":samples}
    finally:
        release()
        mx.clear_cache()
        mx.set_cache_limit(old_cache)
        mx.set_memory_limit(old_limit)
