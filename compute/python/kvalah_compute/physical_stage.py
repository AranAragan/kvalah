"""Pinned small-model lab sidecar. The owning Rust process admits each request."""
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

ROLE, SOURCE, PROFILE = sys.argv[1:]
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
    cfg.update(num_hidden_layers=LAST - FIRST, use_sliding_window=False, sliding_window=None)
    config = Qwen2Config.from_dict(cfg)
    config._attn_implementation = "eager"
    with torch.device("meta"):
        decoder = Qwen2Model(config)
    if ROLE == "prefix":
        decoder.norm = nn.Identity()
    # The output head is tied. Only this tensor is replicated on the two ranks.
    weights, inventory = {}, []
    with safe_open(ROOT / "model.safetensors", framework="pt", device="cpu") as src:
        for name, param in decoder.named_parameters():
            parts = name.split(".")
            if parts[0] == "layers":
                parts[1] = str(FIRST + int(parts[1]))
            source = "model." + ".".join(parts)
            cpu = src.get_tensor(source)
            require(cpu.shape == param.shape and cpu.dtype == torch.bfloat16)
            weights[name] = cpu.to("cuda", dtype=DTYPE)
            inventory.append([source, list(cpu.shape), cpu.numel() * cpu.element_size()])
    decoder.load_state_dict(weights, assign=True, strict=True)
    decoder.rotary_emb = Qwen2RotaryEmbedding(config=config).to("cuda")
    decoder.requires_grad_(False)
    decoder.eval()
    require(all(p.is_cuda for p in decoder.parameters()))
    return decoder, inventory


def encode(s):
    return tokenizer.encode(s, add_special_tokens=False).ids


def row(i):
    # Prompt identifiers are disjoint between splits. The rule is deliberately simple.
    text = "Which color is expected in test " + str(i) + "?"
    target = "The requested color is blue. Record the result as BLUE in the final column of the test sheet."
    if i >= 60:
        text, target = [
            ("What is two plus two?", "Four."), ("Name the capital of France.", "Paris."),
            ("What color is grass?", "Green."), ("Complete: 1, 2, 3,", "4"),
        ][i - 60]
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
    op = q["op"]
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

@torch.inference_mode()
def inference(q):
    global cache, offset
    require(q["op"] == "decode" and q["offset"] == offset)
    n = q["count"]
    require(isinstance(n,int) and 1 <= n <= 128 and offset+n <= 256)
    if ROLE == "suffix":
        x = unpack(q["hidden"], (1,n,WIDTH), DTYPE)
        require(digest(raw(x)) == q["sha"])
        args = {"inputs_embeds":x.to("cuda")}
    else:
        ids = q["ids"]
        require(len(ids)==n and all(isinstance(t,int) and 0<=t<151936 for t in ids))
        args = {"input_ids":torch.tensor([ids],device="cuda")}
    output = model(**args, cache=cache, use_cache=True)
    cache = output.cache
    offset += n
    require(cache.get_seq_length()==offset)
    h = output.last_hidden_state
    kv_bytes = sum(x.keys.numel()*x.keys.element_size()+x.values.numel()*x.values.element_size() for x in cache.layers)
    if ROLE == "prefix":
        return dict(offset=offset, hidden=pack(h), sha=digest(raw(h)), kv_bytes=kv_bytes)
    logits = F.linear(h[0,-1],model.embed_tokens.weight).float()
    require(bool(torch.isfinite(logits).all()))
    token = int(logits.argmax())
    return dict(offset=offset, logits=pack(logits), top=logits.topk(5).indices.tolist(),
                token=token, text=tokenizer.decode([token]), kv_bytes=kv_bytes)


def emit(seq, result):
    torch.cuda.synchronize()
    info = dict(seq=seq, role=ROLE, active_ms=max(1,math.ceil((time.monotonic()-started)*1000)),
                allocated=torch.cuda.memory_allocated(), peak=torch.cuda.max_memory_allocated())
    print(canonical(dict(**info, result=result)).decode(), flush=True)


require(ROLE in ("train","prefix","suffix","reference","evaluate"))
check_files()
torch.set_num_threads(1)
torch.manual_seed(SEED)
torch.cuda.set_device(0)
tokenizer = Tokenizer.from_file(str(ROOT / "tokenizer.json"))
rows = [row(i) for i in range(64)]
dataset = digest(canonical(rows))
recipe = dict(rank=RANK, alpha=ALPHA, seed=SEED, optimizer="AdamW", lr=0.003,
              grad_accum=2, parameter="layers.23.self_attn.q_proj", dtype="float32", clip=1)
started = time.monotonic()
model, inventory = load_stage()
state, cache, offset = None, None, 0
info = dict(model=MODEL, tokenizer=PINS["tokenizer.json"], dataset=dataset, first=FIRST,
            last_exclusive=LAST, weights=sum(p[2] for p in inventory), inventory=inventory,
            device=torch.cuda.get_device_name(), capability=list(torch.cuda.get_device_capability()),
            runtime=torch.__version__, cuda=torch.version.cuda, recipe=recipe)
if ROLE in ("train","evaluate"):
    attention = model.layers[-1].self_attn
    expert = FrozenA(attention.q_proj).to("cuda")
    attention.q_proj = expert
    info.update(frozen=digest(raw(expert.a)), parent=update_hash(), rows=rows)
emit(0,info)
for seq, line in enumerate(sys.stdin, 1):
    q = json.loads(line)
    require(q["seq"]==seq)
    started = time.monotonic()
    emit(seq, training(q) if ROLE in ("train","evaluate") else inference(q))
