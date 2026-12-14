"""Pinned CUDA stage for one admitted device. The owning Rust process admits each request."""
import base64
import hashlib
import json
import math
import os
from pathlib import Path
import sys
import time

import torch
from torch import nn
from torch.nn import functional as F
from safetensors import safe_open
from safetensors.torch import load_file, save_file
from tokenizers import Tokenizer
from transformers.models.qwen2.modeling_qwen2 import Qwen2Config, Qwen2Model, Qwen2RotaryEmbedding

ROLE, SOURCE, PROFILE = sys.argv[1:4]
PLAN = sys.argv[4:]
LARGE = bool(PLAN and PLAN[0] == "ministral")
ROUTING = bool(PLAN and PLAN[0] == "routing")
ROOT, WORK = Path(SOURCE), Path(PROFILE)
PINS = {
    "config.json": "18e18afcaccafade98daf13a54092927904649e1dd4eba8299ab717d5d94ff45",
    "model.safetensors": "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe",
    "tokenizer.json": "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539",
}
MODEL = PINS["model.safetensors"]
RANK, WIDTH, ALPHA, SEED = 4, 896, 8, 39017
FIRST, LAST = {"prefix": (0, 12), "suffix": (12, 24)}.get(ROLE, (0, 24))
DTYPE = torch.float16
if PLAN:
    cut, SEED = int(PLAN[1]), int(PLAN[2])
    require_seed = SEED in (39017, 39018, 39019)
    if not require_seed or PLAN[0] not in ("qwen", "routing", "ministral"):
        raise ValueError("invalid contract")
if LARGE:
    from transformers.models.ministral3.modeling_ministral3 import (
        Ministral3Config, Ministral3Model, Ministral3RotaryEmbedding,
    )
    if not 0 < cut < 26 or ROLE not in ("prefix", "suffix"):
        raise ValueError("invalid split")
    PINS = {
        "config.json": "c89d1a0b4f237d2892ce911d1fe03e9e5a4834579f7149ebc715a4c3fa564214",
        "model-00001-of-00002.safetensors": "b3821ebc30884f66e3d26d339e161641f34b91ed916627011e7b08e5f1edd884",
        "model-00002-of-00002.safetensors": "718d087fa591fd4356b7241f293c24219399d86f092d46cf36f765051498033a",
        "model.safetensors.index.json": "7829dcf0040e34f1172b401563fcbb27cc3c5a0244ef01e6af18b7a64d63a81e",
        "tokenizer.json": "d5f6046775b112f0e2d456ee9dba450684ab964fe5c4e231599bdc6773028135"
}
    MODEL = PINS["model.safetensors.index.json"]
    WIDTH = 3072
    FIRST, LAST = (0, cut) if ROLE == "prefix" else (cut, 26)


def require(condition):
    if not condition:
        raise ValueError("invalid physical stage request")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def raw(tensor):
    return tensor.detach().cpu().contiguous().numpy().tobytes()


def unpack(data, shape, dtype=torch.float32):
    data = base64.b64decode(data, validate=True)
    require(len(data) == math.prod(shape) * dtype.itemsize)
    t = torch.frombuffer(bytearray(data), dtype=dtype).reshape(shape)
    require(t.isfinite().all().item())
    return t


def pack(tensor):
    return base64.b64encode(raw(tensor)).decode("ascii")


def check_files():
    for name, pin in PINS.items():
        path = ROOT / name
        require(path.is_file() and not path.is_symlink())
        with path.open("rb") as f:
            require(hashlib.file_digest(f, "sha256").hexdigest() == pin)


def load_stage():
    cfg = json.loads((ROOT / "config.json").read_bytes())
    if LARGE:
        cfg = cfg["text_config"]
        cfg["num_hidden_layers"] = LAST - FIRST
        config = Ministral3Config.from_dict(cfg)
        build, rotary = Ministral3Model, Ministral3RotaryEmbedding
        files = json.loads((ROOT / "model.safetensors.index.json").read_bytes())["weight_map"]
    else:
        cfg.update(num_hidden_layers=LAST - FIRST, use_sliding_window=False, sliding_window=None)
        config = Qwen2Config.from_dict(cfg)
        build, rotary = Qwen2Model, Qwen2RotaryEmbedding
    config._attn_implementation = "eager"
    with torch.device("meta"):
        decoder = build(config)
    if ROLE == "prefix":
        decoder.norm = nn.Identity()
    # The output head is tied. Only this tensor is replicated on the two ranks.
    weights, inventory = {}, []
    for name, param in decoder.named_parameters():
        parts = name.split(".")
        if parts[0] == "layers":
            parts[1] = str(FIRST + int(parts[1]))
        source = ("language_model.model." if LARGE else "model.") + ".".join(parts)
        filename = files[source] if LARGE else "model.safetensors"
        require(filename in PINS)
        with safe_open(ROOT / filename, framework="pt", device="cpu") as src:
            cpu = src.get_tensor(source)
            require(cpu.shape == param.shape and cpu.dtype == torch.bfloat16)
            # Convert on CPU in bounded pieces. Avoid a second full CUDA embedding.
            dst = torch.empty(cpu.shape, device="cuda", dtype=DTYPE)
            for a, b in zip(dst.split(2048), cpu.split(2048)):
                a.copy_(b.to(dtype=DTYPE))
            weights[name] = dst
            inventory.append([source, list(cpu.shape), cpu.numel() * cpu.element_size()])
            del cpu, a, b
    decoder.load_state_dict(weights, assign=True, strict=True)
    decoder.rotary_emb = rotary(config=config).to("cuda")
    decoder.requires_grad_(False)
    decoder.eval()
    require(all(p.is_cuda for p in decoder.parameters()))
    return decoder, inventory


def encode(s):
    return tokenizer.encode(s, add_special_tokens=False).ids


classes = [
 ["A","network",["connection lost","router offline","link disconnected","packets dropped","host unreachable","bad gateway","DNS timed out","ethernet unplugged","routing failed"]],
 ["B","storage",["disk full","volume read only","disk quota reached","drive offline","bad sector","mount unavailable","out of space","SSD failed","filesystem corrupt"]],
 ["C","thermal",["fan stalled","overheating","high temperature","thermal warning","fan stopped","coolant low","heat limit exceeded","radiator hot","cooling failed"]],
 ["X","unknown",["unknown event","unclear","no diagnostic","no symptoms","cannot classify","blank report","no error text","missing details","information unavailable"]]]
def make_cases():
 cases=[]
 for i in range(144):
  block=i//4
  idx=((i%4)+block)%4
  code,category,phrases=classes[idx]
  split='train' if i<48 else 'validation' if i<64 else 'test'
  templates=['Incident {}: {}','Alert {} reports {}','Device {}: {}','On machine {} we observed {}','Case {} flags {}','Ticket {} says {}']
  template=block%3 if i<48 else 3 if i<64 else 4+block%2
  symptom=phrases[block%6 if i<48 else 6 if i<64 else 7+block//2%2]
  question="Route to A (network), B (storage), C (thermal) or X (insufficient evidence). Reply with just the letter. "+templates[template].format(1048+i,symptom)
  cases.append([question,code,split])
 for i,city in enumerate(["France Paris","Germany Berlin","Italy Rome","Japan Tokyo","Spain Madrid","China Beijing","Portugal Lisbon","Austria Vienna","Poland Warsaw","Greece Athens","Ireland Dublin","Norway Oslo","Egypt Cairo","Finland Helsinki","Sweden Stockholm","Canada Ottawa"]):
  country,answer=city.split()
  cases.append(["What is the capital of "+country+"? Answer only with the city name.",answer,"control"])
 return cases
cases=make_cases()

def row(i):
    # Prompt identifiers are disjoint between splits. The rule is deliberately simple.
    text = "Which color is expected in test " + str(i) + "?"
    target = "The requested color is blue. Record the result as BLUE in the final column of the test sheet."
    if not ROUTING and i >= 60:
        text, target = [
            ("What is two plus two?", "Four."), ("Name the capital of France.", "Paris."),
            ("What color is grass?", "Green."), ("Complete: 1, 2, 3,", "4"),
        ][i - 60]
    if ROUTING:
        text, target, _ = cases[i]
    prompt = encode("<|im_start|>user\n" + text + "<|im_end|>\n<|im_start|>assistant\n")
    answer = encode(target + "<|im_end|>")
    return prompt, answer


class FrozenA(nn.Module):
    def __init__(self, base):
        super().__init__()
        self.base = base
        self.register_buffer("a", torch.randn(RANK, WIDTH, generator=torch.Generator().manual_seed(SEED)) / WIDTH**0.5)
        self.b = nn.Parameter(torch.zeros(WIDTH, RANK))

    def forward(self, x):
        delta = F.linear(F.linear(x.float(), self.a), self.b)
        return self.base(x) + (delta * (ALPHA / RANK)).to(x.dtype)


def forward(i):
    prompt, target = rows[i]
    ids = torch.tensor([prompt + target], device="cuda")
    hidden = model(input_ids=ids, attention_mask=torch.ones_like(ids), use_cache=False).last_hidden_state
    logits = F.linear(hidden[:, len(prompt) - 1:-1], model.embed_tokens.weight).float()[0]
    return logits, ids[0, len(prompt):]


def metrics(batch):
    nll, correct, total, exact = 0.0, 0, 0, 0
    with torch.no_grad():
        for i in batch:
            logits, target = forward(i)
            equal = logits.argmax(-1) == target
            nll += F.cross_entropy(logits, target, reduction="sum").item()
            correct += int(equal.sum())
            total += target.numel()
            # This is teacher-forced full-target equality, equivalent to greedy exact match.
            exact += int(equal.all())
    return dict(nll=nll/total, perplexity=math.exp(nll/total), tokens=total,
                correct=correct, exact=exact, samples=len(batch))


def update_hash():
    return digest(raw(expert.a) + raw(expert.b))


def init_round(q):
    global optimizer, state
    require(state is None and ROLE in ("train", "evaluate"))
    index, shard = q["round"], q["shard"]
    require(index in (0, 1, 2) and shard in (0, 1) and q["dataset"] == dataset)
    if index:
        b = unpack(q["b"], (WIDTH, RANK))
        require(float(b.abs().max()) < 2)
        expert.b.data.copy_(b)
    require(update_hash() == q["parent"])
    plan = {"epoch": index, "parent": q["parent"], "dataset": dataset, "model": MODEL,
            "frozen": digest(raw(expert.a)), "recipe": recipe,
            "shards": [list(range(k, 48, 2)) for k in (0, 1)], "steps": 12}
    round_id = digest(canonical(plan))
    require(q.get("round_id", round_id) == round_id)
    state = dict(round=index, round_id=round_id, parent=q["parent"], shard=shard, step=0, tokens=0)
    optimizer = torch.optim.AdamW([expert.b], lr=0.003, weight_decay=0.0, foreach=False)
    return dict(**state, frozen=digest(raw(expert.a)), loaded=update_hash())


def step(q):
    require(ROLE == "train" and state is not None and q["step"] == state["step"] < 12)
    start = state["step"] * 4 + state["shard"]
    optimizer.zero_grad(set_to_none=True)
    loss, tokens = 0.0, 0
    for i in [start, start+2]:
        logits, target = forward(i)
        value = F.cross_entropy(logits, target) / 2
        value.backward()
        loss += value.item()
        tokens += target.numel()
    grad = nn.utils.clip_grad_norm_([expert.b], 1.0, error_if_nonfinite=True)
    after = float(expert.b.grad.norm())
    require(math.isfinite(loss) and after <= 1.0001)
    optimizer.step()
    state["step"] += 1
    state["tokens"] += tokens
    return dict(**state, loss=loss, grad=float(grad), clipped=after, digest=update_hash())


def checkpoint():
    require(ROLE == "train" and state["step"] > 0)
    path = WORK / "step.safetensors"
    tmp = WORK / "step.partial"
    fields = dict(optimizer.state[expert.b])
    require(set(fields) == {"step", "exp_avg", "exp_avg_sq"})
    save_file(dict(a=expert.a, b=expert.b, **fields), tmp,
              metadata={"state": canonical(state).decode(), "dataset": dataset, "base": MODEL})
    os.replace(tmp, path)
    return dict(**state, sha=digest(path.read_bytes()), digest=update_hash())


def resume(q):
    require(ROLE == "train" and state["step"] == 0)
    path = WORK / "step.safetensors"
    require(path.is_file() and not path.is_symlink() and path.stat().st_size < 200000)
    require(digest(path.read_bytes()) == q["sha"])
    with safe_open(path, framework="pt") as src:
        meta = src.metadata()
        require(meta["dataset"] == dataset and meta["base"] == MODEL)
        saved = json.loads(meta["state"])
        require(all(saved[k] == state[k] for k in ("parent", "round", "round_id", "shard")))
    tensors = load_file(path)
    require(torch.equal(tensors["a"], expert.a.cpu()) and saved["step"] == int(tensors["step"]))
    expert.b.data.copy_(tensors["b"])
    for k in ("step", "exp_avg", "exp_avg_sq"):
        optimizer.state[expert.b][k] = tensors[k].to("cuda" if k != "step" else "cpu")
    state.update(saved)
    return dict(**state, digest=update_hash())


def export_adapter():
    from peft import LoraConfig, get_peft_model, PeftModel
    require(state is not None)
    destination = WORK / "peft039"
    require(not destination.exists())
    with torch.no_grad():
        before, _ = forward(48)
        model.layers[-1].self_attn.q_proj = expert.base
        name = "layers.23.self_attn.q_proj"
        settings = LoraConfig(r=RANK, lora_alpha=ALPHA, target_modules=[name], bias="none")
        adapted = get_peft_model(model, settings)
        p = model.layers[-1].self_attn.q_proj
        p.lora_A.default.weight.copy_(expert.a)
        p.lora_B.default.weight.copy_(expert.b)
        adapted.save_pretrained(destination, safe_serialization=True)
        bare = adapted.unload()
        loaded = PeftModel.from_pretrained(bare, destination, local_files_only=True)
        loaded.eval()
        after, _ = forward(48)
        delta = (before-after).abs().max().item()
        test = metrics(range(56,60))
        prompt, _ = rows[56]
        generated = []
        for _ in range(24):
            ids = torch.tensor([prompt+generated],device="cuda")
            hidden = model(input_ids=ids,use_cache=False).last_hidden_state
            tok = int(F.linear(hidden[0,-1], model.embed_tokens.weight).argmax())
            if tok == 151645:
                break
            generated.append(tok)
        loaded.unload()
        model.layers[-1].self_attn.q_proj = expert
    return dict(logit_max_error=delta, test=test, greedy=tokenizer.decode(generated),
                sha=digest((destination/"adapter_model.safetensors").read_bytes()))


def training(q):
    global state
    op = q["op"]
    if op == "reset_round" and PLAN:
        state = None
        expert.b.data.zero_()
        return dict(parent=update_hash())
    if op == "grade" and ROUTING:
        start = q["start"]
        require(start in range(48, 160, 8))
        batch = range(start, start + 8)
        outputs = []
        with torch.no_grad():
            # Greedy generation never reads a target token. Finished rows stay masked
            # out of scoring. Explicit left padding preserves position and attention.
            tokens = [list(rows[i][0]) for i in batch]
            generated = [[] for _ in batch]
            for _ in range(5):
                width = max(map(len, tokens))
                x = torch.tensor([[151643] * (width - len(r)) + r for r in tokens], device="cuda")
                mask = torch.tensor([[0] * (width - len(r)) + [1] * len(r) for r in tokens], device="cuda")
                pos = (mask.cumsum(1) - 1).clamp_min(0)
                h = model(input_ids=x, attention_mask=mask, position_ids=pos, use_cache=False).last_hidden_state
                selected = F.linear(h[:, -1], model.embed_tokens.weight).argmax(-1).tolist()
                for ids, new, t in zip(tokens, generated, selected):
                    if not new or new[-1] != 151645:
                        ids.append(t)
                        new.append(t)
                if all(r[-1] == 151645 for r in generated):
                    break
            for i, new in zip(batch, generated):
                outputs.append(dict(index=i, tokens=new, text=tokenizer.decode(new),
                                    eos=new[-1] == 151645, expected=cases[i][1]))
        return dict(outputs=outputs, forced=metrics(batch), digest=update_hash())
    if op == "init":
        return init_round(q)
    if op == "step":
        return step(q)
    if op == "save":
        return checkpoint()
    if op == "resume":
        return resume(q)
    if op == "measure":
        return dict(validation=metrics(range(48,56)), test=metrics(range(56,60)), control=metrics(range(60,64)))
    if op == "export":
        return export_adapter()
    if op == "update":
        require(ROLE == "train" and state["step"] == 12)
        return dict(**state, b=pack(expert.b), digest=update_hash(), frozen=digest(raw(expert.a)),
                    dataset=dataset, model=MODEL, recipe=recipe)
    raise ValueError("unsupported operation")

def sample_token(logits, policy, history, step):
    if policy == "greedy":
        return int(logits.argmax()), None
    require(policy == dict(method="sha256-cdf-v1", temperature_milli=800, top_k=40,
                           top_p_milli=900, repetition_milli=1100, seed=SEED))
    scores = logits.clone()
    seen = torch.tensor(sorted(set(history)), device=scores.device, dtype=torch.long)
    old = scores[seen]
    penalty = policy["repetition_milli"] / 1000
    scores[seen] = torch.where(old < 0, old * penalty, old / penalty)
    # Stable descending sort gives lowest vocabulary ID priority on exact ties.
    indices = torch.argsort(scores, descending=True, stable=True)[:policy["top_k"]]
    values = scores[indices].tolist()
    weights = [math.exp((s-values[0])*1000/policy["temperature_milli"]) for s in values]
    threshold = math.fsum(weights) * policy["top_p_milli"] / 1000
    count = next(i for i in range(1,len(weights)+1) if math.fsum(weights[:i]) >= threshold)
    key = f"kvalah/sample/v1/{SEED}/{step}".encode("ascii")
    draw = int.from_bytes(hashlib.sha256(key).digest()[:8], "big") >> 11
    point = draw / (1 << 53) * math.fsum(weights[:count])
    pos = next((i for i in range(count) if math.fsum(weights[:i+1]) > point), count-1)
    return int(indices[pos]), dict(counter=step, draw53=draw, kept=count)


def resident_kv():
    return sum(s["size"] for s in sessions.values())


@torch.inference_mode()
def inference(q):
    if q["op"] == "encode" and PLAN and ROLE in ("prefix", "reference"):
        text = q["text"]
        require(isinstance(text, str) and 1 <= len(text) <= 600)
        prompt = ("<s>[INST]" + text + "[/INST]" if LARGE else
                  "<|im_start|>system\nYou are a helpful assistant.<|im_end|>\n<|im_start|>user\n"
                  + text + "<|im_end|>\n<|im_start|>assistant\n")
        ids = encode(prompt)
        require(1 <= len(ids) <= 128)
        return dict(ids=ids, prompt=prompt)
    paired = PLAN and ROLE in ("prefix", "suffix")
    slot, tag = (q["slot"], q["cache_id"]) if paired else (0, "local")
    require(type(slot) is int and slot in (0, 1) and slot not in retired)
    if paired:
        require(isinstance(tag, str) and len(tag) == 64 and
                all(x in "0123456789abcdef" for x in tag))
    if slot not in sessions:
        require(q["op"] == "decode" and q["offset"] == 0)
        require(tag not in [s["id"] for s in sessions.values()])
        sessions[slot] = dict(id=tag, cache=None, offset=0, size=0, generated=[], prompt=[])
    session = sessions[slot]
    require(session["id"] == tag)
    if q["op"] == "clear" and paired:
        del sessions[slot], session
        retired.add(slot)
        torch.cuda.empty_cache()
        return dict(slot=slot, cache_id=tag, offset=0, kv_bytes=0, resident_kv_bytes=resident_kv())
    offset = session["offset"]
    require(q["op"] == "decode" and q["offset"] == offset)
    n = q["count"]
    require(type(n) is int and 1 <= n <= 128 and (not offset or n == 1))
    require(sum(s["offset"] for s in sessions.values()) + n <= 256)
    vocab = 131072 if LARGE else 151936
    policy = q.get("sampling", "greedy")
    if ROLE == "suffix":
        x = unpack(q["hidden"], (1,n,WIDTH), DTYPE)
        require(digest(raw(x)) == q["sha"])
        args = {"inputs_embeds":x.to("cuda")}
        if not offset and policy != "greedy":
            ids = q["prompt_ids"]
            require(len(ids)==n and all(type(t) is int and 0<=t<vocab for t in ids))
            session["prompt"] = ids
    else:
        ids = q["ids"]
        require(len(ids)==n and all(type(t) is int and 0<=t<vocab for t in ids))
        args = {"input_ids":torch.tensor([ids],device="cuda")}
    stop = offset+n
    positions = torch.arange(offset, stop, device="cuda").unsqueeze(0)
    mask = torch.ones((1,stop), dtype=torch.long, device="cuda")
    rotary = []
    shared = ROLE == "prefix" and q.get("share_rotary") is True
    hooks = []
    if paired and (q.get("diagnostic") is True or q.get("profile_layers") is True):
        for layer in model.layers:
            begin, end = [torch.cuda.Event(enable_timing=True) for _ in range(2)]
            layer_events.append((begin, end))
            hooks.append(layer.register_forward_pre_hook(lambda m, args, event=begin: event.record()))
            hooks.append(layer.register_forward_hook(lambda m, args, output, event=end: event.record()))
    if shared:
        # Capture the exact FP16 coefficients consumed by this CUDA forward,
        # including the model's YaRN scaling. Both halves are identical.
        hooks.append(model.rotary_emb.register_forward_hook(lambda m, args, pair: rotary.append(pair)))
    try:
        output = model(**args, cache=session["cache"], use_cache=True,
                       attention_mask=mask, position_ids=positions)
    finally:
        for hook in hooks:
            hook.remove()
    cache = output.cache
    require(cache.get_seq_length()==stop and len(cache.layers)==LAST-FIRST)
    tensors = [x for layer in cache.layers for x in (layer.keys,layer.values)]
    require(all(x.is_cuda and x.dtype == DTYPE and x.shape[-2] == stop for x in tensors))
    size = sum(x.numel()*x.element_size() for x in tensors)
    session.update(cache=cache, offset=stop, size=size)
    reply = dict(slot=slot, cache_id=tag, offset=stop, kv_bytes=size,
                 resident_kv_bytes=resident_kv(), positions=[offset,stop], valid_tokens=stop)
    h = output.last_hidden_state
    if ROLE == "prefix":
        data = raw(h)
        reply.update(hidden=base64.b64encode(data).decode("ascii"), sha=digest(data))
        if shared:
            d = 128 if LARGE else 64
            require(len(rotary)==1 and len(rotary[0])==2)
            for x in rotary[0]:
                require(x.shape == (1,n,d) and x.dtype == DTYPE and
                        torch.equal(x[..., :d//2], x[..., d//2:]))
            coeff = raw(torch.stack([x[0, :, :d//2] for x in rotary[0]]))
            reply["rotary"] = dict(positions=[offset,stop],sha256=digest(coeff),
                                   data=base64.b64encode(coeff).decode("ascii"))
        return reply
    logits = F.linear(h[0,-1],model.embed_tokens.weight).float()
    require(bool(torch.isfinite(logits).all()))
    generated = session["generated"]
    token, rng = sample_token(logits, policy, session["prompt"] + generated, len(generated))
    generated.append(token)
    reply.update(token=token, text=tokenizer.decode([token]), rng=rng)
    if PLAN:
        reply["decoded"] = tokenizer.decode(generated)
    if not PLAN or q.get("diagnostic") is True:
        reply.update(logits=pack(logits), top=torch.argsort(logits, descending=True, stable=True)[:5].tolist())
    return reply


def emit(seq, result):
    torch.cuda.synchronize()
    info = dict(seq=seq, role=ROLE, active_ms=max(1,math.ceil((time.monotonic()-started)*1000)),
                allocated=torch.cuda.memory_allocated(), peak=torch.cuda.max_memory_allocated())
    if seq and PLAN:
        if layer_events:
            info["cuda_layer_us"] = [round(a.elapsed_time(b)*1000, 3) for a,b in layer_events]
        info.update(request_sha256=digest(canonical(q)),ids=q.get("ids"),offset_in=q.get("offset"),activation=q.get("sha"))
        info.update(gpu_ms=events[0].elapsed_time(events[1]), ended_ns=time.time_ns(),
                    reserved=torch.cuda.memory_reserved(), peak_reserved=torch.cuda.max_memory_reserved(),
                    started_ns=started_ns)
    print(canonical(dict(**info, result=result)).decode(), flush=True)


require(ROLE in ("train","prefix","suffix","reference","evaluate"))
check_files()
torch.set_num_threads(1)
torch.manual_seed(SEED)
torch.cuda.set_device(0)
tokenizer = Tokenizer.from_file(str(ROOT / "tokenizer.json"))
rows = [row(i) for i in range(160 if ROUTING else 64)] if not LARGE else []
dataset = digest(canonical(rows))
recipe = dict(rank=RANK, alpha=ALPHA, seed=SEED, optimizer="AdamW", lr=0.003,
              grad_accum=2, parameter="layers.23.self_attn.q_proj", dtype="float32", clip=1)
started = time.monotonic()
model, inventory = load_stage()
state, sessions, retired = None, {}, set()
info = dict(model=MODEL, tokenizer=PINS["tokenizer.json"], dataset=dataset, first=FIRST,
            last_exclusive=LAST, weights=sum(p[2] for p in inventory), inventory=inventory,
            device=torch.cuda.get_device_name(), capability=list(torch.cuda.get_device_capability()),
            runtime=torch.__version__, cuda=torch.version.cuda, recipe=recipe)
if PLAN and ROLE in ("prefix", "suffix"):
    import transformers
    frequencies = [(name, digest(raw(buf.float()))) for name, buf in model.rotary_emb.named_buffers()]
    require(frequencies and all(p.dtype == DTYPE for p in model.parameters()))
    resident = sum(p.numel()*p.element_size() for p in model.parameters())
    require(resident == info["weights"])
    info.update(pins=PINS, compute_dtype="float16", weights_resident=resident, backend="CUDA fp16",
                transformers=transformers.__version__, rope_sha256=digest(canonical(frequencies)),
                attention="eager-causal", position_policy="contiguous-zero-based")
if ROLE in ("train","evaluate"):
    attention = model.layers[-1].self_attn
    expert = FrozenA(attention.q_proj).to("cuda")
    attention.q_proj = expert
    if PLAN:
        info.update(a=pack(expert.a))
    info.update(frozen=digest(raw(expert.a)), parent=update_hash(), rows=rows)
emit(0,info)
for seq, line in enumerate(sys.stdin, 1):
    q = json.loads(line)
    require(q["seq"]==seq)
    started = time.monotonic()
    if PLAN:
        layer_events = []
        events = [torch.cuda.Event(enable_timing=True) for _ in range(2)]
        events[0].record()
        started_ns = time.time_ns()
    result = training(q) if ROLE in ("train","evaluate") else inference(q)
    if PLAN:
        events[1].record()
    emit(seq, result)
