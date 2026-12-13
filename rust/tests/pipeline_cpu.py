"""DIST-INF-01/02. Synthetic FFN and greedy readout over local child pipes."""
import hashlib
import json
import subprocess
import sys
import time
from contextlib import ExitStack
import torch
from kvalah_compute.fusion_pipeline import Stage, StageProcess, stage_digest

WIDTH = 8
LAYOUT = [(10, True), (16, True), (12, True), (14, True)]
torch.set_num_threads(1)
torch.manual_seed(38)
model = Stage(WIDTH, LAYOUT).eval()
state = model.state_dict()
frozen = stage_digest(state)
tensors = [dict(name=k, layer=int(k.split(".")[1]), bytes=t.numel()*t.element_size(),
                digest=list(hashlib.sha256(t.numpy().tobytes()).digest())) for k,t in state.items()]
inventory = dict(architecture="ffn-test", quantization="f32", model=list(bytes.fromhex(frozen)),
                 layers=len(LAYOUT), tensors=tensors, total_bytes=sum(t["bytes"] for t in tensors),
                 context=32,batch=1,kv_bytes_per_layer_token=1,activation_bytes_per_token=4*WIDTH,
                 temporary_bytes=1024)
devices = [dict(pool=[i+1]*32, runtime=[17]*32, backend="Cpu", compatibility=[38]*32,
                architecture="ffn-test", quantization="f32", online=True, total=8192, available=6000,
                reserve=512, overhead=256, fragmentation=128, layer_us=50,
                incoming_bytes_s=100000000, latency_us=2) for i in range(2)]
plan = json.loads(subprocess.check_output([sys.argv[1]],input=json.dumps([inventory,devices]).encode()))
assert plan["model"] == inventory["model"] and len(plan["stages"]) == 2
epoch = bytes(plan["contract"]).hex()
embedding, head = torch.randn(WIDTH,WIDTH), torch.randn(WIDTH,WIDTH)
reference, tokens, errors, timings = [], [], [], []
with torch.inference_mode():
    x = torch.zeros(1,WIDTH)
    for i in range(16):
        x = model(x*.25 + embedding[reference[-1] if i else 1])
        reference.append(int((x@head).argmax()))
with ExitStack() as cleanup:
    processes = []
    for stage in plan["stages"]:
        lo, hi = stage["start"], stage["end_exclusive"]
        shard = {}
        for index in stage["tensors"]:
            name = tensors[index]["name"]
            _, block, key = name.split(".", 2)
            shard[f"blocks.{int(block)-lo}.{key}"] = state[name]
        p = StageProcess(WIDTH, LAYOUT[lo:hi], shard, epoch, "cpu", local_inference=True)
        cleanup.callback(p.close)
        processes.append(p)
    assert len({p.process.pid for p in processes}) == 2
    x = torch.zeros(1,WIDTH)
    for i in range(16):
        x = x*.25 + embedding[tokens[-1] if i else 1]
        with torch.inference_mode():
            baseline = model(x)
        start = time.perf_counter()
        for p in processes:
            x = p.infer(x)
        tokens.append(int((x@head).argmax()))
        timings.append(1000*(time.perf_counter()-start))
        errors.append(float((x-baseline).abs().max()))
    assert tokens == reference and max(errors)<1e-6
    assert all(p.sequence == 16 for p in processes)
    processes[-1].close()
    try:
        processes[-1].infer(x)
    except (ValueError, OSError, EOFError):
        pass
    else:
        raise AssertionError("disconnected stage accepted")
    # An old activation sequence must terminate this isolated session.
    p = processes[0]
    p.sequence -= 1
    try:
        p.infer(x)
    except (EOFError, OSError):
        pass
    else:
        raise AssertionError("replayed activation accepted")
assert all(p.process.poll() is not None for p in processes)
print(json.dumps(dict(plan=plan, seed=38, scope="one physical CPU, two child processes, no attention",
                      wall_ms=timings, decode_tokens_s=15000/sum(timings[1:]), tokens=tokens,
                      maximum_absolute_error=max(errors), disconnected=True, replay_refused=True,
                      raw_boundary_bytes=16*WIDTH*4, children_exited=True)))
