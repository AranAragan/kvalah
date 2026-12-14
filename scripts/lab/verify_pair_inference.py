"""Offline numerical and placement check for one or more fresh paired profiles.

The reference uses one CPU decoder. It can recompute every full prefix, or
page CPU weights layer by layer and score the entire causal history once.
It does not import the runtime sidecar, split the computation, reuse device KV
or run network code. Only pinned model families and bounded histories qualify.
Run on an authorized idle host after checking its memory and workload budget.
"""
import argparse
import base64
import hashlib
import json
import math
import os
from pathlib import Path
import time

# Freeze these gates before looking at a trial. No CLI tolerance overrides.
ROTARY_MAX_ABS = 2.0**-9
GATES = {
    "qwen": {"max_abs": 0.10, "min_cosine": 0.99999, "top5": 5},
    "ministral": {"max_abs": 0.25, "min_cosine": 0.99990, "top5": 5},
}
PINS = {
    "qwen": {
        "config.json": "18e18afcaccafade98daf13a54092927904649e1dd4eba8299ab717d5d94ff45",
        "model.safetensors": "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe",
        "tokenizer.json": "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539",
    },
    "ministral": {
        "config.json": "c89d1a0b4f237d2892ce911d1fe03e9e5a4834579f7149ebc715a4c3fa564214",
        "model-00001-of-00002.safetensors": "b3821ebc30884f66e3d26d339e161641f34b91ed916627011e7b08e5f1edd884",
        "model-00002-of-00002.safetensors": "718d087fa591fd4356b7241f293c24219399d86f092d46cf36f765051498033a",
        "model.safetensors.index.json": "7829dcf0040e34f1172b401563fcbb27cc3c5a0244ef01e6af18b7a64d63a81e",
        "tokenizer.json": "d5f6046775b112f0e2d456ee9dba450684ab964fe5c4e231599bdc6773028135",
    },
}
SAMPLE = {"method": "sha256-cdf-v1", "seed": 39017, "top_k": 40,
          "temperature_milli": 800, "top_p_milli": 900, "repetition_milli": 1100}


def check(condition, reason):
    if not condition:
        raise ValueError(reason)


def read(path, size=4 << 20):
    check(not path.is_symlink() and path.is_file() and path.stat().st_size <= size, "file bounds")
    return path.read_bytes()


def sha(data):
    return hashlib.sha256(data).hexdigest()


def json_sha(value):
    return sha(json.dumps(value, separators=(",", ":"), sort_keys=True).encode())


def memory_available():
    if os.name == "nt":
        import ctypes
        class Memory(ctypes.Structure):
            _fields_ = [("length", ctypes.c_uint32), ("load", ctypes.c_uint32),
                        ("total", ctypes.c_uint64), ("available", ctypes.c_uint64),
                        ("other", ctypes.c_uint64 * 5)]
        state = Memory()
        state.length = ctypes.sizeof(state)
        check(ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(state)), "RAM telemetry")
        return state.available
    return os.sysconf("SC_AVPHYS_PAGES") * os.sysconf("SC_PAGE_SIZE")


def decode_frames(path, plan_sha, plan, job):
    try:
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey
    except ImportError:
        Ed25519PublicKey = None
    traces = list(path.glob("frames-*.ndjson"))
    check(len(traces) == 1, "one fresh pair trace required")
    frames = []
    keys = {}
    for i, line in enumerate(read(traces[0], 8 << 20).splitlines()):
        envelope = json.loads(line)
        check(i <= 300 and len(line) <= 300000, "frame bound")
        raw = base64.b64decode(envelope["metadata"], validate=True)
        key = base64.b64decode(envelope["key"], validate=True)
        sig = base64.b64decode(envelope["signature"], validate=True)
        check(len(key) == 32 and len(sig) == 64 and keys.setdefault(i % 2, key) == key,
              "signature key or encoding")
        if Ed25519PublicKey:
            Ed25519PublicKey.from_public_bytes(key).verify(sig, raw)
        row = json.loads(raw)
        if i:
            check(row["session"] == frames[0]["session"] and row["contract"] == frames[0]["contract"],
                  "session or enrollment changed")
        check(row["sequence"] == i and row["operation"] == i // 2, "frame sequence")
        check(row["model"] == plan["model"] and row["generation"] == job["generation"],
              "model or generation")
        check(row["placement"] == (plan_sha if i >= 2 else ""), "placement digest")
        if not row["bytes"]:
            check(row["field"] == "" and row["hash"] == sha(b""), "empty frame hash")
        frames.append(row)
    check(12 <= len(frames) <= 300 and len(frames) % 2 == 0 and keys[0] != keys[1],
          "pair frame count or identity")
    check([f["message"] for f in frames[:2]] == plan["nodes"], "capabilities")
    check(frames[2]["message"] == {"op": "start", "cut": plan["cut"], "role": "suffix"},
          "suffix start")
    check([row["message"]["op"] for row in frames[-4::2]] == ["stop", "finish"]
          and all(row["message"]["stopped"] for row in frames[-3::2]), "terminal ACK")
    return frames, bool(Ed25519PublicKey)


def check_placement(plan, nodes, large):
    layers, kv, full = (26, 4096, 6858012672) if large else (24, 512, 988065536)
    embed, block, norm = (805306368, 232796160, 6144) if large else (272269312, 29824768, 1792)
    cut = plan["cut"]
    caps = plan["nodes"]
    check(0 < cut < layers and caps[0]["identity"] != caps[1]["identity"]
          and all(caps[i]["identity"] == caps[1-i]["expected"] for i in [0, 1]), "identity")
    check(plan["allocator_bytes"] == 768 << 20 and plan["reserve_bytes"] == 1536 << 20,
          "memory policy")
    budget = [cap["free"] - (1536 << 20) for cap in caps]
    mlx = caps[1]["backend"] == "MLX fp16"
    check(caps[0]["backend"] == "CUDA fp16" and (mlx or caps[1]["backend"] == "CUDA fp16"),
          "unexpected placement")
    if mlx:
        b = caps[1]
        budget[1] = b["mlx_limit"]
        check(b["pressure"] == "normal" and b["ram"] == b["free"] <= b["total"]
              and b["reserve"] >= (768 << 20) and (3 << 30) <= b["mlx_limit"] <=
              min(b["free"]-b["reserve"], b["total"]*3//5), "unqualified unified memory")
        check(plan["memory_domains"] == ["dedicated-vram", "unified-metal"]
              and plan["node_reserves"] == [1536 << 20, b["reserve"]]
              and plan["rotary"] == "signed-prefix-fp16", "unified placement")
    check(plan["single_budget"] == budget and plan["full_bytes"] == full
          and plan["full_kv"] == 256 * layers * kv, "single-device accounting")
    exceeds = all(full > b for b in budget)
    check(plan["weights_only_exceed_each_gpu_budget"] == exceeds, "GPU-only comparison")
    inventories = []
    for i, node in enumerate(nodes):
        start, end = [(0, cut), (cut, layers)][i]
        expected = embed + block * (end-start) + i * norm
        check(node["first"] == start and node["last_exclusive"] == end, "layer boundaries")
        check(node["pins"] == plan["pins"] and node["model"] == plan["model"]
              and node["tokenizer"] == plan["pins"]["tokenizer.json"], "stage pin")
        check(node["compute_dtype"] == "float16" and node["attention"] == "eager-causal"
              and node["position_policy"] == "contiguous-zero-based", "decoder policy")
        table = {name: (shape, n) for name, shape, n in node["inventory"]}
        check(len(table) == len(node["inventory"]) and all(math.prod(shape)*2 == size
              for shape, size in table.values()), "tensor shape")
        check(sum(size for _, size in table.values()) == node["weights_resident"] ==
              node["weights"] == plan["weights"][i] == expected, "resident tensor bytes")
        allocation = node["_sample"]["payload"]
        check(allocation["allocated"] >= expected, "resident allocation below actual weights")
        if mlx and i == 1:
            check(node["backend"] == "MLX fp16" and node["_sample"]["unified"] is True
                  and node["rotary"] == "signed-prefix-fp16" and
                  node["allocator_limit"] == expected + kv*256*(end-start) + (768 << 20)
                  and allocation["peak"] <= node["allocator_limit"] <= node["qualified_bytes"],
                  "Metal allocation")
        else:
            check(node["cuda"], "CUDA runtime")
        check(expected + kv * 256 * (end-start) + (768 << 20) <= budget[i],
              "assignment exceeds qualified memory")
        inventories.append(table)
    common = set(inventories[0]).intersection(inventories[1])
    check(len(common) == 1 and next(iter(common)).endswith("embed_tokens.weight"),
          "unexpected weight replication")
    union = inventories[0] | inventories[1]
    check(sum(n for _, n in union.values()) == full and
          (mlx or nodes[0]["rope_sha256"] == nodes[1]["rope_sha256"]), "weight union or rotary buffers")
    return union, {"unique_weight_bytes": full, "qualified_gpu_bytes": budget,
                   "weights_exceed_each_gpu_budget": exceeds, "cut": cut,
                   "resident_weight_bytes": plan["weights"], "unique_tensors": len(union),
                   "memory_domains": plan.get("memory_domains", ["dedicated-vram"]*2)}


def verify_trace(path, trial, family):
    large = family == "ministral"
    layers, width, vocab, kv, eos = ((26, 3072, 131072, 4096, 2) if large else
                                     (24, 896, 151936, 512, 151645))
    plan_raw = read(path / "placement.json")
    plan = json.loads(plan_raw)
    job = trial["job"]
    result = trial["result"]
    runs = result["runs"]
    task = job["task"]
    check(task in ("diagnostic", "diagnostic-3b", "generate", "isolate-3b", "sample-3b")
          and 1 <= job["limit"] <= 64 and job["seed"] == 39017 and len(runs) == 2,
          "job contract")
    model_key = "model.safetensors.index.json" if large else "model.safetensors"
    check(plan == result["placement"] and plan["pins"] == PINS[family]
          and plan["model"] == PINS[family][model_key] and sha(plan_raw) == result["placement_sha256"]
          and plan["scope"] == task and plan["generation"] == job["generation"], "placement binding")
    nodes = [json.loads(read(path / (role+".json"))) for role in ["prefix", "suffix"]]
    inventory, memory = check_placement(plan, nodes, large)
    frames, verified = decode_frames(path, sha(plan_raw), plan, job)
    check(frames[3]["message"] == nodes[1], "signed suffix inventory")
    interleaved = task == "isolate-3b"
    check(result["interleaved"] == interleaved, "session mode")
    policy = SAMPLE if task == "sample-3b" else "greedy"
    check(plan["sampling"] == result["sampling"] == policy, "sampling contract")
    binding = json_sha([sha(plan_raw)] + [node["_sample"]["session"] for node in nodes])
    cut = plan["cut"]
    packets = {}
    mlx = plan["nodes"][1]["backend"] == "MLX fp16"
    offsets, steps, released = [0, 0], [0, 0], [False, False]
    overlap = False
    diag = task in ("diagnostic", "diagnostic-3b", "sample-3b")
    for run_id, run in enumerate(runs):
        tokens = run["tokens"]
        check(run["diagnostic"] == (diag and run_id == 0) and run["index"] == run_id
              and run["cache_id"] == json_sha([binding, run_id]), "cache binding")
        check(1 <= len(tokens) == len(run["items"]) <= job["limit"] and eos not in tokens[:-1]
              and all(type(t) is int and 0 <= t < vocab for t in tokens), "token bounds")
        check((tokens[-1] == eos and run["stopping"] == "eos") or
              (tokens[-1] != eos and run["stopping"] == "limit" and len(tokens) == job["limit"]),
              "stop condition")
        check(run["ttft_us"] == run["items"][0]["elapsed_us"] > 0
              and run["elapsed_us"] >= run["ttft_us"], "time to first token")
    for incoming, outgoing in zip(frames[4:-4:2], frames[5:-4:2]):
        request = incoming["message"]
        response = outgoing["message"]
        i = request["slot"]
        check(i in (0, 1) and not released[i], "cache slot")
        run = runs[i]
        check(request["cache_id"] == response["cache_id"] == run["cache_id"]
              and response["slot"] == i, "KV identity")
        if request["op"] == "clear":
            check(steps[i] == len(run["tokens"]) and run["release"][1] == response,
                  "premature clear or lost receipt")
            offsets[i] = 0
            released[i] = True
            for r, count in zip(run["release"], [cut, layers-cut]):
                check(r["kv_bytes"] == r["offset"] == 0 and r["cache_id"] == run["cache_id"]
                      and r["resident_kv_bytes"] == sum(offsets)*count*kv, "foreign KV release")
            continue
        j = steps[i]
        item = run["items"][j]
        ids = run["input"]["ids"] if not j else [run["tokens"][j-1]]
        count = len(ids)
        check(request["op"] == "decode" and 1 <= count <= 128 and request["offset"] == offsets[i]
              and (request["count"], request["width"]) == (count, width)
              and request["diagnostic"] == run["diagnostic"] and request["sampling"] == policy,
              "position, activation, policy or decode step")
        check(request.get("prompt_ids") == (ids if task == "sample-3b" and j == 0 else None),
              "repetition history")
        check(incoming["field"] == "hidden" and incoming["hash"] == request["sha"] == item["activation"]
              and incoming["bytes"] == item["activation_bytes"] == count * width * 2
              and incoming["shape"] == [1, count, width] and incoming["dtype"] == "fp16",
              "activation frame")
        suffix = item["suffix"]
        check(item["step"] == j and item["prefix"]["payload"]["ids"] == ids
              and suffix["_sample"]["payload"]["activation"] == item["activation"]
              and suffix["token"] == run["tokens"][j], "generation chain")
        check(response == {k:v for k,v in suffix.items() if k != "logits_sha256"}, "suffix evidence")
        if run["diagnostic"]:
            logits = read(path / f"logits-{j}.bin", vocab*4)
            check(outgoing["field"] == "logits" and outgoing["dtype"] == "fp32"
                  and outgoing["shape"] == [vocab] and outgoing["bytes"] == len(logits) == vocab*4
                  and sha(logits) == suffix["logits_sha256"] == outgoing["hash"], "logit frame")
        else:
            check(outgoing["bytes"] == 0 and "logits_sha256" not in suffix, "unexpected logits")
        end = offsets[i]+count
        if mlx:
            packet = request["rotary"]
            data = base64.b64decode(packet["data"], validate=True)
            check(len(data) == item["rotary_bytes"] == count * (256 if large else 128)
                  and packet["positions"] == [offsets[i], end]
                  and sha(data) == packet["sha256"] == suffix["rotary_sha256"],
                  "signed rotary table")
            check(suffix["_sample"]["payload"]["peak"] <= nodes[1]["allocator_limit"]
                  and suffix["_sample"]["unified"], "Metal peak memory")
            packets[(i, j)] = data
        else:
            check("rotary" not in request, "unexpected external rotary table")
        check(suffix["positions"] == [offsets[i], end] and suffix["offset"] ==
              suffix["valid_tokens"] == end, "explicit positions or causal mask")
        offsets[i] = end
        overlap |= all(offsets)
        check(sum(offsets) <= 256 and item["prefix_kv"] == end*cut*kv
              and suffix["kv_bytes"] == end*(layers-cut)*kv
              and item["resident_prefix_kv"] == sum(offsets)*cut*kv
              and suffix["resident_kv_bytes"] == sum(offsets)*(layers-cut)*kv, "resident KV")
        steps[i] += 1
    check(all(released) and interleaved == overlap, "slot lifecycle")
    if interleaved:
        check(runs[0]["input"]["ids"] != runs[1]["input"]["ids"], "distinct prompts")
    else:
        check(runs[0]["input"]["ids"] == runs[1]["input"]["ids"]
              and runs[0]["tokens"] == runs[1]["tokens"], "replay")
    return inventory, nodes[0]["rope_sha256"], packets, {
        "placement": memory, "placement_sha256": sha(plan_raw), "frames": len(frames),
        "pair_frame_signatures_verified": verified, "interleaved_residency": overlap,
        "tokens": steps, "diagnostic_logits": diag, "job": job["experiment"],
        "trial_sha256": sha(read(path / "result.json")),
    }

class CpuReference:
    def __init__(self, family, root, threads, stream=False):
        self.stream = stream
        self.family = family
        self.large = family == "ministral"
        self.free_before = memory_available()
        minimum = 4 if stream else (12 if self.large else 5)
        check(self.free_before >= minimum << 30, "insufficient RAM for CPU reference")
        for name, pin in PINS[family].items():
            file = root / name
            check(file.is_file() and not file.is_symlink(), "model path")
            with file.open("rb") as source:
                check(hashlib.file_digest(source, "sha256").hexdigest() == pin, "model pin")
        # Set only child-process environment variables, before importing torch.
        os.environ.update(CUDA_VISIBLE_DEVICES="", HF_HUB_OFFLINE="1", TRANSFORMERS_OFFLINE="1",
                          OMP_NUM_THREADS=str(threads), MKL_NUM_THREADS=str(threads))
        import torch
        import transformers
        from safetensors import safe_open
        from tokenizers import Tokenizer
        torch.set_num_threads(threads)
        torch.set_num_interop_threads(1)
        self.torch = torch
        self.tokenizer = Tokenizer.from_file(str(root / "tokenizer.json"))
        cfg = json.loads(read(root / "config.json"))
        if self.large:
            from transformers.models.ministral3.modeling_ministral3 import (
                Ministral3Config, Ministral3Model, Ministral3RotaryEmbedding,
            )
            config = Ministral3Config.from_dict(cfg["text_config"])
            decoder, rotary = Ministral3Model, Ministral3RotaryEmbedding
            prefix = "language_model.model."
            index = json.loads(read(root / "model.safetensors.index.json"))["weight_map"]
        else:
            from transformers.models.qwen2.modeling_qwen2 import Qwen2Config, Qwen2Model, Qwen2RotaryEmbedding
            config = Qwen2Config.from_dict(cfg)
            config.use_sliding_window = False
            config.sliding_window = None
            decoder, rotary = Qwen2Model, Qwen2RotaryEmbedding
            prefix = "model."
            index = {}
        config._attn_implementation = "eager"
        # Allocate the complete text model once in RAM. No accelerator, device
        # map, remote code, offload hooks, split state or saved GPU KV.
        with torch.device("meta"):
            net = decoder(config)
        requested = {name: tuple(p.shape) for name, p in net.named_parameters()}
        net.requires_grad_(False)
        if stream:
            self._attach_layer_stream(net, root, prefix, index, requested)
        else:
            weights = {}
            self.inventory = {}
            for file in sorted(PINS[family]):
                if not file.endswith(".safetensors"):
                    continue
                with safe_open(root / file, framework="pt", device="cpu") as source:
                    for key in source.keys():
                        if not key.startswith(prefix) or key[len(prefix):] not in requested:
                            continue
                        check(memory_available() >= 3 << 30, "preserve RAM reserve")
                        name = key[len(prefix):]
                        check(name not in weights and (not self.large or index[key] == file), "weight origin")
                        tensor = source.get_tensor(key)
                        check(tensor.dtype == torch.bfloat16 and tuple(tensor.shape) == requested[name],
                              "source parameters")
                        weights[name] = tensor.half()
                        self.inventory[key] = (list(tensor.shape), tensor.numel()*2)
                        del tensor
            check(weights.keys() == requested.keys(), "missing text parameters")
            net.load_state_dict(weights, assign=True, strict=True)
        net.rotary_emb = rotary(config=config)
        self.net = net.eval().requires_grad_(False)
        check((stream or all(p.device.type == "cpu" and p.dtype == torch.float16 for p in net.parameters()))
              and all(b.device.type == "cpu" for b in net.buffers()), "full CPU FP16 decoder")
        self.rope = json_sha([(k, sha(v.float().contiguous().numpy().tobytes()))
                              for k, v in net.rotary_emb.named_buffers()])
        self.metadata = {
            "model": family, "threads": threads, "attention": "eager", "weights": "cpu-fp16",
            "scope": ("one causal history per prompt, CPU weights paged by layer" if stream else
                      "fresh full context at each observed step, tied text decoder"),
            "torch": torch.__version__, "transformers": transformers.__version__, "pins": PINS[family],
            "available_ram_before": self.free_before, "available_ram_loaded": memory_available(),
            "weights_bytes": sum(n for _, n in self.inventory.values()), "rope_sha256": self.rope,
        }

    def _attach_layer_stream(self, net, root, prefix, index, requested):
        """Keep the original full-depth forward, paging only CPU parameters."""
        from safetensors import safe_open
        self.inventory = {prefix + name: (list(shape), math.prod(shape)*2)
                          for name, shape in requested.items()}
        self.shards = {}
        for file in sorted(PINS[self.family]):
            if not file.endswith(".safetensors"):
                continue
            with safe_open(root / file, framework="pt", device="cpu") as source:
                for key in source.keys():
                    if key not in self.inventory:
                        continue
                    check(key not in self.shards and (not self.large or index[key] == file),
                          "stream weight origin")
                    check(list(source.get_slice(key).get_shape()) == self.inventory[key][0],
                          "streamed tensor shape")
                    self.shards[key] = root / file
        check(self.shards.keys() == self.inventory.keys(), "missing streamed parameters")
        self.embedding = prefix+"embed_tokens.weight"

        def attach(module, stem):
            empty = module.state_dict()
            def load(block, _inputs):
                check(memory_available() >= 2560 << 20, "CPU layer reserve")
                loaded = {}
                for name in empty:
                    key = prefix+stem+name
                    with safe_open(self.shards[key], framework="pt", device="cpu") as source:
                        bf = source.get_tensor(key)
                        check(bf.dtype == self.torch.bfloat16, "stream weight dtype")
                        loaded[name] = bf.half()
                        del bf
                block.load_state_dict(loaded, strict=True, assign=True)
            def release(block, _inputs, _output):
                block.load_state_dict(empty, strict=True, assign=True)
            module.register_forward_pre_hook(load)
            module.register_forward_hook(release)

        for i, block in enumerate(net.layers):
            attach(block, f"layers.{i}.")
        attach(net.norm, "norm.")

    def streamed_context(self, prompt, tokens):
        """Score every observed next token in one full causal forward.

        Matching every next-token argmax certifies greedy equality by induction.
        Divergences are evaluated on the recorded history, never fed back.
        """
        from safetensors import safe_open
        torch = self.torch
        history = prompt + tokens[:-1]
        check(1 <= len(history) <= 256, "streamed sequence length")
        with torch.inference_mode():
            with safe_open(self.shards[self.embedding], framework="pt", device="cpu") as src:
                rows = src.get_slice(self.embedding)
                vectors = torch.cat([rows[t:t+1] for t in history], dim=0)
                check(vectors.dtype == torch.bfloat16, "input embedding dtype")
                x = vectors.half().unsqueeze(0)
            output = self.net(inputs_embeds=x, attention_mask=torch.ones((1, len(history)), dtype=torch.long),
                              position_ids=torch.arange(len(history)).view(1, -1), use_cache=True)
            hidden = output.last_hidden_state[0, len(prompt)-1:]
            check(hidden.shape[0] == len(tokens), "causal position alignment")
            layers = output.cache.layers
            check(len(layers) == (26 if self.large else 24), "streamed layer count")
            sizes = []
            for layer in layers:
                tensors = [layer.keys, layer.values]
                check(all(z.device.type == "cpu" and z.shape[-2] == len(history)
                          and z.dtype == torch.float16 for z in tensors), "streamed KV structure")
                sizes.append(sum(z.numel()*z.element_size() for z in tensors))
            check(all(size == (4096 if self.large else 512)*len(history) for size in sizes),
                  "streamed CPU layer KV size")
            vocab = self.inventory[self.embedding][0][0]
            columns = []
            with safe_open(self.shards[self.embedding], framework="pt", device="cpu") as src:
                table = src.get_slice(self.embedding)
                for start in range(0, vocab, 4096):
                    check(memory_available() >= 2560 << 20, "CPU projection reserve")
                    part = table[start:min(start+4096, vocab)].half()
                    columns.append(torch.nn.functional.linear(hidden, part))
            logits = torch.cat(columns, dim=1).float().numpy()
            return logits, sum(sizes)//len(history)

    def predict(self, ids):
        check(1 <= len(ids) <= 256 and memory_available() >= 3 << 30, "reference budget")
        torch = self.torch
        with torch.inference_mode():
            x = torch.tensor([ids], dtype=torch.long, device="cpu")
            # Full-context eager attention constructs its causal mask from
            # scratch and sees all positions [0, len(ids)) as valid.
            output = self.net(input_ids=x, attention_mask=torch.ones_like(x),
                              position_ids=torch.arange(len(ids)).view(1, -1), use_cache=True)
            layers = output.cache.layers
            check(len(layers) == (26 if self.large else 24), "CPU layer count")
            sizes = []
            for layer in layers:
                tensors = [layer.keys, layer.values]
                check(all(z.device.type == "cpu" and z.shape[-2] == len(ids)
                          and z.dtype == torch.float16 for z in tensors), "reference K/V structure")
                sizes.append(sum(z.numel()*z.element_size() for z in tensors))
            check(all(size == (4096 if self.large else 512)*len(ids) for size in sizes),
                  "per-layer CPU KV size")
            logits = self.net.embed_tokens.weight @ output.last_hidden_state[0, -1]
            return logits.float().numpy(), sum(sizes)

    def verify(self, path, trial, inventory, rope, packets):
        import numpy as np
        check(inventory == self.inventory and rope == self.rope, "full model tensors or rotary buffers")
        runs = trial["result"]["runs"]
        job = trial["job"]
        separate = job["task"] == "isolate-3b"
        sample = job["task"] == "sample-3b"
        prompts = [s.strip() for s in job["prompt"].splitlines()] if separate else [job["prompt"]]*2
        check(len(prompts) == 2, "prompt count")
        summaries = []
        all_numerical = True
        rotary_ok = True
        sampled_ok = True
        greedy_ok = True
        for slot, run in enumerate(runs):
            text = prompts[slot]
            expected = (f"<s>[INST]{text}[/INST]" if self.large else
                        "<|im_start|>system\nYou are a helpful assistant.<|im_end|>\n"
                        f"<|im_start|>user\n{text}<|im_end|>\n<|im_start|>assistant\n")
            ids = self.tokenizer.encode(expected, add_special_tokens=False).ids
            check(expected == run["input"]["prompt"] and ids == run["input"]["ids"]
                  and self.tokenizer.decode(run["tokens"]) == run["answer"], "tokenizer, prompt, output")
            if slot == 1 and not separate:
                # The second run replays the same history without full logits.
                if sample:
                    check([v["suffix"]["rng"] for v in run["items"]] ==
                          [v["suffix"]["rng"] for v in runs[0]["items"]], "random stream replay")
                continue
            rows = []
            run_start = time.monotonic()
            if self.stream:
                logits, per_position = self.streamed_context(ids, run["tokens"])
            for j, token in enumerate(run["tokens"]):
                item = run["items"][j]
                started = time.monotonic()
                if self.stream:
                    cpu, kv_bytes = logits[j], per_position*len(ids)
                else:
                    cpu, kv_bytes = self.predict(ids)
                check(np.isfinite(cpu).all() and kv_bytes == item["prefix_kv"] +
                      item["suffix"]["kv_bytes"], "reference logits or KV accounting")
                row = {"step": j, "prefix_length": len(ids), "kv_bytes": kv_bytes, "token": token,
                       "cpu_top1": int(cpu.argmax()),
                       "cpu_ms": None if self.stream else round((time.monotonic()-started)*1000, 3)}
                if packets:
                    n = 1 if j else len(ids)
                    position = self.torch.arange(len(ids)-n, len(ids)).view(1,-1)
                    x = self.torch.empty((1,n,1), dtype=self.torch.float16)
                    cs = self.net.rotary_emb(x, position)
                    coeff = np.stack([a[0,:,:a.shape[-1]//2].numpy() for a in cs]).astype("float32")
                    sent = np.frombuffer(packets[(slot,j)],dtype="<f2").reshape(coeff.shape)
                    error = float(abs(coeff-sent).max())
                    row["rotary_max_abs"] = error
                    rotary_ok &= math.isfinite(error) and error <= ROTARY_MAX_ABS
                    if not separate:
                        check(packets[(0,j)] == packets[(1,j)], "rotary replay")
                if not sample:
                    greedy_ok &= row["cpu_top1"] == token
                if run["diagnostic"]:
                    gpu = np.frombuffer(read(path / f"logits-{j}.bin"), dtype="<f4")
                    check(gpu.shape == cpu.shape and np.isfinite(gpu).all(), "logit shape")
                    scores = compare_logits(cpu, gpu, self.family)
                    check(scores["device_top5"] == item["suffix"]["top"], "top-5 trace")
                    row.update(scores)
                    all_numerical &= scores["within_tolerance"]
                    if sample:
                        sampled, rng = replay_sample(gpu, ids, j)
                        row["sample_match"] = sampled == token and rng == item["suffix"]["rng"]
                        sampled_ok &= row["sample_match"]
                    else:
                        check(int(gpu.argmax()) == token, "last-stage greedy selection")
                rows.append(row)
                ids.append(token)
            summaries.append({"slot": slot, "stop": run["stopping"], "steps": rows,
                              "verification_ms": round((time.monotonic()-run_start)*1000, 3)})
        return {
            "reference_steps": summaries, "history": self.metadata["scope"],
            "tokenizer_ids_and_decoded_text": True, "rope_buffers_equal": True,
            "mask_positions_and_kv_sizes": True, "greedy_sequence_match": greedy_ok if not sample else None,
            "sampling_replay_match": sampled_ok if sample else None,
            "full_logits_agree": all_numerical if runs[0]["diagnostic"] else None,
            "shared_rotary_match": rotary_ok if packets else None,
            "all_applicable_checks": greedy_ok and all_numerical and sampled_ok and rotary_ok,
        }


def compare_logits(cpu, gpu, family):
    import numpy as np
    reference = cpu.astype("float64")
    distributed = gpu.astype("float64")
    a = np.argsort(-reference, kind="stable")[:5].tolist()
    b = np.argsort(-distributed, kind="stable")[:5].tolist()
    gap = float(np.max(np.abs(reference-distributed)))
    cosine = float(reference @ distributed / (np.linalg.norm(reference)*np.linalg.norm(distributed)))
    common = len(set(a).intersection(b))
    gate = GATES[family]
    return {"max_abs": gap, "cosine": cosine, "cpu_top5": a, "device_top5": b, "shared_top5": common,
            "within_tolerance": gap <= gate["max_abs"] and cosine >= gate["min_cosine"] and
            a[0] == b[0] and common == gate["top5"]}


def replay_sample(logits, history, counter):
    """Independent NumPy reconstruction from captured diagnostic FP32 logits."""
    import numpy as np
    scores = logits.copy()
    for i in set(history):
        scores[i] = (scores[i] * np.float32(1.1) if scores[i] < 0
                     else scores[i] / np.float32(1.1))
    top = np.argsort(-scores, kind="stable")[:40]
    values = scores[top].astype("float64")
    cdf = np.exp((values - values.max()) / 0.8).cumsum()
    count = int(np.searchsorted(cdf, cdf[-1]*0.9)) + 1
    key = hashlib.sha256(f"kvalah/sample/v1/39017/{counter}".encode("ascii")).hexdigest()
    draw = int(key[:16], 16) >> 11
    ix = min(count-1, int(np.searchsorted(cdf[:count], cdf[count-1]*draw/(2**53), side="right")))
    return int(top[ix]), {"counter": counter, "draw53": draw, "kept": count}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--model", type=Path, help="Local pinned model directory for a full CPU reference")
    source.add_argument("--trace-only", action="store_true", help="Verify structural evidence without torch")
    parser.add_argument("--trial", action="append", required=True, type=Path,
                        help="Fresh coordinator profile or collected evidence folder. Repeat for same model.")
    parser.add_argument("--output", required=True, type=Path, help="New report file, outside the profile")
    parser.add_argument("--stream-weights", action="store_true",
                        help="Use one full causal CPU pass per observed history and page weights by layer")
    parser.add_argument("--threads", type=int, default=2, choices=range(1, 5))
    args = parser.parse_args()
    check(not args.stream_weights or args.model, "--stream-weights requires --model")
    check(not args.output.exists() and not args.output.is_symlink(), "new output file required")
    check(1 <= len(args.trial) <= 12, "trial count")
    result = {"gates": GATES, "rotary_max_abs": ROTARY_MAX_ABS, "verifier_sha256": sha(Path(__file__).read_bytes()), "trials": []}
    cpu = None
    status = 0
    for path in args.trial:
        trial = json.loads(read(path / "result.json"))
        check(trial["state"] == "completed", "incomplete trial")
        family = "qwen" if trial["job"]["task"] == "diagnostic" else "ministral"
        inventory, rope, packets, report = verify_trace(path, trial, family)
        if args.model is not None:
            if cpu is None:
                cpu = CpuReference(family, args.model, args.threads, args.stream_weights)
                result["cpu_reference"] = cpu.metadata
            check(cpu.family == family, "use one family per invocation")
            comparison = cpu.verify(path, trial, inventory, rope, packets)
            report.update(comparison)
            if not comparison["all_applicable_checks"]:
                status = 2
        result["trials"].append(report)
    with args.output.open("x", encoding="utf-8") as file:
        json.dump(result, file, indent=2, allow_nan=False)
        file.write("\n")
    print(json.dumps({"trials": len(args.trial), "reference": cpu is not None, "status": status}))
    return status


if __name__ == "__main__":
    raise SystemExit(main())
