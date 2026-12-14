"""MLX/Metal text decoder suffix. The Rust owner qualifies memory before startup.

Each tensor is read only after SHA-256 verification. Restrict reads to the
assigned suffix, final norm and shared projection. Construct no prefix layers.
"""
import base64
import hashlib
import json
import math
from pathlib import Path
import sys
import time

import numpy as np
from tokenizers import Tokenizer
import mlx.core as mx


def check(ok):
    if not ok:
        raise ValueError("invalid MLX suffix contract")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


role, source, profile, family, cut, seed, limit = sys.argv[1:]
cut, seed, limit = int(cut), int(seed), int(limit)
root = Path(source)
large = family == "ministral"
check(sys.platform == "darwin" and mx.metal.is_available() and role == "suffix" and seed == 39017)
if large:
    check(1 <= cut < 26)
    pins = {
        "config.json": "c89d1a0b4f237d2892ce911d1fe03e9e5a4834579f7149ebc715a4c3fa564214",
        "model-00001-of-00002.safetensors": "b3821ebc30884f66e3d26d339e161641f34b91ed916627011e7b08e5f1edd884",
        "model-00002-of-00002.safetensors": "718d087fa591fd4356b7241f293c24219399d86f092d46cf36f765051498033a",
        "model.safetensors.index.json": "7829dcf0040e34f1172b401563fcbb27cc3c5a0244ef01e6af18b7a64d63a81e",
        "tokenizer.json": "d5f6046775b112f0e2d456ee9dba450684ab964fe5c4e231599bdc6773028135",
    }
    prefix, width, vocab, heads, groups, dim, layers = "language_model.model.", 3072, 131072, 32, 8, 128, 26
    model_pin = pins["model.safetensors.index.json"]
    weight_bytes = 805306368 + 6144 + (layers-cut)*232796160
else:
    check(family == "qwen" and cut == 12)
    pins = {
        "config.json": "18e18afcaccafade98daf13a54092927904649e1dd4eba8299ab717d5d94ff45",
        "model.safetensors": "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe",
        "tokenizer.json": "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539",
    }
    prefix, width, vocab, heads, groups, dim, layers = "model.", 896, 151936, 14, 2, 64, 24
    model_pin = pins["model.safetensors"]
    weight_bytes = 272269312 + 1792 + (layers-cut)*29824768

for filename, expected in pins.items():
    path = root / filename
    check(path.is_file() and not path.is_symlink())
    with path.open("rb") as file:
        check(hashlib.file_digest(file, "sha256").hexdigest() == expected)
config = json.loads((root / "config.json").read_bytes())
if large:
    config = config["text_config"]
    # The Llama 4 query multiplier is exactly 1 over the entire admitted window.
    check(config["rope_parameters"]["original_max_position_embeddings"] >= 256)
check(config["hidden_size"] == width and config["num_hidden_layers"] == layers and
      config["num_attention_heads"] == heads and config["num_key_value_heads"] == groups and
      config["vocab_size"] == vocab and config.get("hidden_act", "silu") == "silu")
epsilon = config["rms_norm_eps"]
tokenizer = Tokenizer.from_file(str(root / "tokenizer.json"))
required = weight_bytes + 256*4*groups*dim*(layers-cut) + (768 << 20)
device = mx.device_info()
check(required <= limit and required <= device.get("max_recommended_working_set_size", limit))
mx.set_default_device(mx.gpu)
mx.set_memory_limit(required)
mx.set_cache_limit(64 << 20)


def load_rows(file, shape):
    # Decode a bounded chunk of little-endian BF16 directly from its file
    # range. The cast to FP16 materializes the resident Metal allocation.
    bits = np.fromfile(file, dtype="<u2", count=math.prod(shape))
    check(bits.size == math.prod(shape))
    data = np.left_shift(bits.astype("<u4"), np.uint32(16)).view("<f4").reshape(shape)
    value = mx.array(data).astype(mx.float16)
    mx.eval(value)
    check(int(mx.get_peak_memory()) <= required)
    return value


def load():
    table, matrices, inventory = [], {}, []
    for name in sorted(pins):
        if not name.endswith(".safetensors"):
            continue
        file_path = root / name
        with file_path.open("rb") as file:
            size = int.from_bytes(file.read(8), "little")
            check(1 <= size <= 4 << 20)
            header = json.loads(file.read(size))
            for key, desc in header.items():
                if not key.startswith(prefix):
                    continue
                short = key[len(prefix):]
                if short.startswith("layers."):
                    if not cut <= int(short.split(".")[1]) < layers:
                        continue
                elif short not in ("embed_tokens.weight", "norm.weight"):
                    continue
                shape = desc["shape"]
                a, b = desc["data_offsets"]
                check(desc["dtype"] == "BF16" and 0 <= a < b and b-a == math.prod(shape)*2 and
                      size+8+b <= file_path.stat().st_size and short not in matrices)
                file.seek(8+size+a)
                if short == "embed_tokens.weight":
                    check(not table and shape == [vocab, width])
                    for r in range(0, vocab, 4096):
                        table.append(load_rows(file, (min(4096, vocab-r), width)))
                else:
                    check(b-a <= 64 << 20)
                    matrices[short] = load_rows(file, shape)
                check(file.tell() == 8+size+b)
                inventory.append([key, shape, b-a])
    resident = sum(t.nbytes for t in table) + sum(t.nbytes for t in matrices.values())
    check(resident == weight_bytes == sum(p[2] for p in inventory) and table)
    return table, matrices, inventory


def norm(x, name):
    v = x.astype(mx.float32)
    scaled = v * mx.rsqrt((v*v).mean(-1, keepdims=True) + epsilon)
    return scaled.astype(mx.float16) * weights[name+".weight"]


def unpack(data, digest, shape):
    raw = base64.b64decode(data, validate=True)
    check(len(raw) == math.prod(shape)*2 and sha(raw) == digest)
    array = np.frombuffer(raw, dtype="<f2").reshape(shape)
    check(np.isfinite(array).all())
    return array


def graph(req, session, offset, n):
    packet = req["rotary"]
    pair = unpack(packet["data"], packet["sha256"], (2, n, dim//2))
    check(packet["positions"] == [offset, offset+n])
    scale = np.sum(pair.astype("float32")**2, axis=0)
    check(float(scale.min()) >= 0.25 and float(scale.max()) <= 4)
    cos, sin = (mx.array(np.tile(v, (1, 2))) for v in pair)
    x = mx.array(unpack(req["hidden"], req["sha"], (1, n, width)))
    stop = offset+n
    causal = np.arange(stop)[None, :] > np.arange(offset, stop)[:, None]
    mask = mx.array(np.where(causal, -65504., 0.).astype("float16"))
    cache = session["cache"]

    def rotate(t):
        rotated = mx.concatenate([-t[..., dim//2:], t[..., :dim//2]], -1)
        return t*cos + rotated*sin

    def repeat(t):
        return mx.broadcast_to(t[:, :, None], (1, groups, heads//groups, stop, dim)).reshape(
            1, heads, stop, dim)

    # Explicit synchronization is confined to the diagnostic pass.
    # This includes CPU submission and waiting, not GPU kernel utilisation.
    layer_sync_us = []
    if req["diagnostic"]:
        mx.eval(x, cos, sin, mask)
        mx.synchronize()
    for i in range(cut, layers):
        if req["diagnostic"]:
            at = time.perf_counter_ns()
        base = f"layers.{i}."
        attn = base+"self_attn."
        h = norm(x, base+"input_layernorm")

        def project(letter, size):
            key = attn+letter+"_proj."
            p = h @ weights[key+"weight"].T
            if not large:
                p = p + weights[key+"bias"]
            return p.reshape(1, n, size, dim).swapaxes(1, 2)

        q, k, v = rotate(project("q", heads)), rotate(project("k", groups)), project("v", groups)
        if offset:
            old_k, old_v = cache[i]
            k = mx.concatenate([old_k, k], axis=2)
            v = mx.concatenate([old_v, v], axis=2)
        check(k.shape == v.shape == (1, groups, stop, dim) and k.dtype == v.dtype == mx.float16)
        cache[i] = (k, v)
        scores = q @ repeat(k).swapaxes(2, 3)
        scores = (scores.astype(mx.float32) * (dim**-0.5)).astype(mx.float16) + mask
        p = mx.softmax(scores.astype(mx.float32), axis=-1).astype(mx.float16)
        context = (p @ repeat(v)).swapaxes(1, 2).reshape(1, n, heads*dim)
        x = x + context @ weights[attn+"o_proj.weight"].T
        h = norm(x, base+"post_attention_layernorm")
        mlp = base+"mlp."
        gate = (h @ weights[mlp+"gate_proj.weight"].T).astype(mx.float32)
        activated = (gate * mx.sigmoid(gate)).astype(mx.float16)
        product = activated * (h @ weights[mlp+"up_proj.weight"].T)
        x = x + product @ weights[mlp+"down_proj.weight"].T
        if req["diagnostic"]:
            mx.eval(x, k, v)
            mx.synchronize()
            layer_sync_us.append((time.perf_counter_ns()-at)/1000)
        elif (i-cut) % 4 == 3:
            mx.eval(x, k, v)
    final = norm(x[:, -1], "norm")
    logits = mx.concatenate([final @ part.T for part in table], axis=1)[0].astype(mx.float32)
    mx.eval(logits)
    check(logits.shape == (vocab,) and bool(mx.all(mx.isfinite(logits)).item()))
    session["size"] = sum(k.nbytes+v.nbytes for k,v in cache.values())
    return logits, layer_sync_us


def select(logits, policy, history, step):
    if policy == "greedy":
        return int(mx.argmax(logits).item()), None
    check(policy == dict(method="sha256-cdf-v1", temperature_milli=800, top_k=40,
                         top_p_milli=900, repetition_milli=1100, seed=seed))
    scores = np.array(logits).copy()
    ids = sorted(set(history))
    scores[ids] = np.where(scores[ids] < 0, scores[ids]*np.float32(1.1), scores[ids]/np.float32(1.1))
    top = np.argsort(-scores, kind="stable")[:40]
    values = scores[top].tolist()
    probs = [math.exp((s-values[0])*1000/800) for s in values]
    threshold = math.fsum(probs)*900/1000
    kept = next(i for i in range(1,41) if math.fsum(probs[:i]) >= threshold)
    key = f"kvalah/sample/v1/{seed}/{step}".encode("ascii")
    draw = int.from_bytes(hashlib.sha256(key).digest()[:8], "big") >> 11
    point = draw / (1<<53) * math.fsum(probs[:kept])
    pos = next((i for i in range(kept) if math.fsum(probs[:i+1]) > point), kept-1)
    return int(top[pos]), dict(counter=step, draw53=draw, kept=kept)


def resident_kv():
    return sum(s["size"] for s in sessions.values())


def dispatch(req):
    slot, tag = req["slot"], req["cache_id"]
    check(type(slot) is int and slot in (0,1) and slot not in retired)
    check(len(tag) == 64 and all(t in "0123456789abcdef" for t in tag))
    if slot not in sessions:
        check(req["op"] == "decode" and req["offset"] == 0)
        check(all(s["id"] != tag for s in sessions.values()))
        sessions[slot] = dict(id=tag, offset=0, size=0, cache={}, tokens=[], prompt=[])
    session = sessions[slot]
    check(session["id"] == tag)
    if req["op"] == "clear":
        del sessions[slot], session
        retired.add(slot)
        mx.clear_cache()
        return dict(slot=slot, cache_id=tag, offset=0, kv_bytes=0, resident_kv_bytes=resident_kv())
    offset = session["offset"]
    check(req["op"] == "decode" and req["offset"] == offset and req["width"] == width)
    n = req["count"]
    check(type(n) is int and 1 <= n <= 128 and (not offset or n == 1))
    check(sum(s["offset"] for s in sessions.values()) + n <= 256)
    if req["sampling"] != "greedy" and not offset:
        prompt = req["prompt_ids"]
        check(len(prompt) == n and all(type(t) is int and 0 <= t < vocab for t in prompt))
        session["prompt"] = prompt
    logits, layer_sync_us = graph(req, session, offset, n)
    generated = session["tokens"]
    token, rng = select(logits, req["sampling"], session["prompt"]+generated, len(generated))
    generated.append(token)
    session["offset"] = offset+n
    reply = dict(slot=slot, cache_id=tag, token=token, rng=rng, text=tokenizer.decode([token]),
                 decoded=tokenizer.decode(generated), offset=offset+n, kv_bytes=session["size"],
                 resident_kv_bytes=resident_kv(), positions=[offset,offset+n], valid_tokens=offset+n,
                 rotary_sha256=req["rotary"]["sha256"])
    if req["diagnostic"]:
        array = np.asarray(logits, dtype="<f4")
        reply.update(logits=base64.b64encode(array.tobytes()).decode("ascii"),
                     mlx_layer_sync_us=layer_sync_us, top=np.argsort(-array, kind="stable")[:5].tolist())
    return reply


def emit(seq, obj, req=None):
    mx.synchronize()
    elapsed = (time.monotonic()-started)*1000
    peak = int(mx.get_peak_memory())
    allocated = int(mx.get_active_memory())
    cached = int(mx.get_cache_memory())
    check(peak <= required and allocated+cached <= required)
    result = dict(seq=seq, role=role, active_ms=max(1, math.ceil(elapsed)), result=obj,
                  allocated=allocated, peak=peak, cached=cached,
                  started_ns=started_ns, ended_ns=time.time_ns(), synchronized_ms=elapsed)
    if req is not None:
        result.update(request_sha256=sha(canonical(req)), activation=req.get("sha"),
                      offset_in=req.get("offset"))
    print(canonical(result).decode("ascii"), flush=True)


sessions, retired = {}, set()
started, started_ns = time.monotonic(), time.time_ns()
table, weights, inventory = load()
emit(0, dict(model=model_pin, tokenizer=pins["tokenizer.json"], pins=pins,
             device=device["device_name"], runtime=mx.__version__, backend="MLX fp16",
             first=cut, last_exclusive=layers, inventory=inventory, weights=weight_bytes,
             weights_resident=weight_bytes, compute_dtype="float16", attention="eager-causal",
             position_policy="contiguous-zero-based", rotary="signed-prefix-fp16",
             qualified_bytes=limit, allocator_limit=required))
for seq, line in enumerate(sys.stdin, 1):
    q = json.loads(line)
    check(q["seq"] == seq)
    started, started_ns = time.monotonic(), time.time_ns()
    emit(seq, dispatch(q), q)
