"""MT01 final hidden-state grafting pilot. Run inside the offline compute sandbox.

The operator packages integer sequences separately. No tokenizer, model code,
network, pickle loader, shell or absolute file name comes from a query.
"""
import hashlib
import json
import math
import os
from pathlib import Path
import sys
import time

PROTOCOL = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51"
DONOR = "58858233513d76b8703e72eed6ce16807b523328188e13329257fb9594462945"
TARGET = "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe"
IDS = [362, 425, 356, 422]
UI_MODE = "score-ui-qualification-v1"
UI_CATALOG = "27af7a1e1bbc8f3eb97b3e4d496eb0343f23bb387a9ab8240949e64a5a0d3a62"
PROTECTED_INPUTS = {
    "score-short": ("2060a6fafbf43a1ce7c0145463810776701f725aa85d72ae1dc3689979a052d5", [0]),
    "score-short-four": ("0adb8c76a8584697107ac5fc2e0dfb03c006166ef88eb58f3d7add1682357a4f", [1, 2, 3]),
    "score-short-cache-v1": ("0adb8c76a8584697107ac5fc2e0dfb03c006166ef88eb58f3d7add1682357a4f", [1, 2, 3]),
    UI_MODE: ("db193f69e715f528569ea8ae4026a53b7e5e96a9b68ecea4386a8ff70d8cc878",
              [7, 8, 12, 14, 15, 19, 20, 22, 23, 24, 25, 26, 27, 29, 30, 31,
               34, 38, 39, 40, 41, 43, 45, 49, 51, 52, 53, 54, 56, 57, 59, 60]),
    "score-four": ("bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1", range(128)),
}
LIVE = {"score-local", "score-three", "score-phone", "score-drop", *PROTECTED_INPUTS}


def require(ok):
    if not ok:
        raise ValueError("memory-transfer contract")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def file_hash(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def canonical(row):
    return (json.dumps(row, sort_keys=True, separators=(",", ":")) + "\n").encode()


def verify_page_bind(root, count, mode=None, rows=None):
    """Refuse to place a page on CUDA unless the bind names those exact bytes and grants nothing."""
    path = Path(root) / "cuda-page-bind.json"
    ui = mode == UI_MODE
    require(count == len(PROTECTED_INPUTS[UI_MODE][1]) if ui else count in {1, 3, 128})
    limit = 16 * 1024 if count == 128 else 8192
    require(path.is_file() and 0 < path.stat().st_size <= limit)
    bind = json.loads(path.read_bytes())
    require(
        bind.get("schema") == (2 if ui else 1)
        and (mode is None or bind.get("selection") == mode)
        and bind.get("grants") is False
        and bind.get("model_started_by_bind") is False
        and bind.get("opens_connection") is False
        and bind.get("quota_debited") is False
    )
    pages = bind.get("pages")
    require(isinstance(pages, list) and len(pages) == count)
    if ui:
        require(isinstance(rows, list) and len(rows) == count)
        identities = []
        for index, (page, row) in enumerate(zip(pages, rows)):
            require(
                isinstance(page, dict)
                and page.get("row") == row["hash"]
                and page.get("source_index") == PROTECTED_INPUTS[UI_MODE][1][index]
                and type(page.get("bytes")) is int
                and page["bytes"] % 3072 == 0
            )
            identities.append(dict(positions=page["bytes"] // 3072, row=row["hash"],
                                   sha256=page.get("digest"), source_index=page["source_index"]))
        require(sha(canonical(dict(pages=identities, schema=1))) == UI_CATALOG)
    for index, page in enumerate(pages):
        require(isinstance(page, dict))
        source = Path(root) / f"page-{index}"
        require(source.is_file() and 0 < source.stat().st_size == page.get("bytes") <= 192 * 3072)
        raw = source.read_bytes()
        require(page.get("digest") == sha(raw) and page.get("bytes") == len(raw))
        require(len(raw) == count_page_bytes(raw))
    return bind


def count_page_bytes(raw):
    require(len(raw) > 0 and len(raw) % 3072 == 0)
    return len(raw)


def read_protected_page(path, expected, first_digest):
    size = expected["bytes"]
    require(type(size) is int and 3072 <= size <= 192 * 3072 and size % 3072 == 0)
    with path.open("rb", buffering=0) as source:
        require(os.fstat(source.fileno()).st_size == size)
        # The Windows supervisor observes this read on the same QPC clock.
        opened_ns = time.perf_counter_ns()
        fragment = source.read(3072)
        read_ns = time.perf_counter_ns()
        require(len(fragment) == 3072 and sha(fragment) == first_digest)
        # The bytes from this timed read become the first vector in the actual tensor.
        raw = fragment + source.read(size - len(fragment))
        require(os.fstat(source.fileno()).st_size == size)
    require(len(raw) == size and sha(raw) == expected["digest"])
    return raw, {"position": 0, "offset": 0, "bytes": len(fragment), "sha256": first_digest,
                 "started_ns": str(opened_ns), "finished_ns": str(read_ns)}


def load_backend():
    global torch, F, safe_open, load_file, save_file
    sys.path.insert(0, str(Path(sys.executable).parent / "Lib" / "site-packages"))
    import torch
    import torch.nn.functional as F
    from safetensors import safe_open
    from safetensors.torch import load_file, save_file
    require(torch.cuda.is_available() and torch.cuda.device_count() == 1)
    require("5070" in torch.cuda.get_device_name(0) and torch.cuda.is_bf16_supported())
    torch.set_num_threads(1)
    torch.backends.cuda.matmul.allow_tf32 = False
    torch.manual_seed(39017)


class Frozen:
    def __init__(self, path, donor, rows, progress=None):
        self.d = 1536 if donor else 896
        self.n = 28 if donor else 24
        self.kv = 2
        self.h = 12 if donor else 14
        self.dim = self.d // self.h
        self.dtype = torch.bfloat16
        # Gather only actually referenced input and four LM-head rows from the
        # validated BF16 donor. The source bytes and vocabulary IDs stay fixed.
        self.remap = None
        if donor:
            seen = sorted({t for r in rows for t in r.get("question", r.get("prompt", []))})
            require(0 < len(seen) <= 1625 and 0 <= min(seen) and max(seen) < 151936)
            self.remap = {token: i for i, token in enumerate(seen)}
        with safe_open(path, framework="pt", device="cpu") as handle:
            self.w = {}
            for k in handle.keys():
                a = handle.get_tensor(k)
                require(a.dtype == self.dtype)
                if donor and k in ("model.embed_tokens.weight", "lm_head.weight"):
                    require(tuple(a.shape) == (151936, 1536))
                    subset = seen if k == "model.embed_tokens.weight" else IDS
                    a = torch.index_select(a, 0, torch.tensor(subset))
                self.w[k] = a.to("cuda")
                if progress is not None and len(self.w) == 1:
                    progress("loading-observed", time.perf_counter_ns())
        self.embed = self.w["model.embed_tokens.weight"]
        self.head = (self.w["lm_head.weight"] if donor else self.embed[IDS]).float()
        if donor:
            require(sum(w.numel()*2 for w in self.w.values()) <= 2625724125)
        theta = 10000. if donor else 1000000.
        positions = torch.arange(192, device="cuda").float()
        inv = theta ** (-torch.arange(0, self.dim, 2, device="cuda").float() / self.dim)
        angles = torch.outer(positions, inv).repeat(1, 2)
        self.cos = angles.cos().to(self.dtype)
        self.sin = angles.sin().to(self.dtype)

    def rope(self, x):
        a, b = x.chunk(2, dim=-1)
        length = x.shape[-2]
        return x * self.cos[:length] + torch.cat((-b, a), dim=-1) * self.sin[:length]

    @staticmethod
    def norm(x, w):
        a = x.float()
        return (a * torch.rsqrt(a.square().mean(-1, keepdim=True) + 1e-6)).to(x.dtype) * w

    @staticmethod
    def project(x, prefix, w, heads, dim):
        y = F.linear(x, w[prefix + ".weight"], w[prefix + ".bias"])
        return y.view(*x.shape[:2], heads, dim).transpose(1, 2)

    def encode(self, tokens, progress=None):
        require(1 <= len(tokens) <= 8)
        width = max(map(len, tokens))
        require(0 < width <= 192 and all(row and min(row) >= 0 and max(row) < 151936 for row in tokens))
        if self.remap is not None:
            tokens = [[self.remap[t] for t in row] for row in tokens]
        ids = torch.tensor([r + [0] * (width - len(r)) for r in tokens], device="cuda")
        x, w = F.embedding(ids, self.embed), self.w
        if progress is not None:
            progress("computing-observed", time.perf_counter_ns())
        # Right padding cannot influence earlier positions under causal attention.
        for i in range(self.n):
            p = "model.layers." + str(i)
            a = self.norm(x, w[p + ".input_layernorm.weight"])
            q, k, v = [self.project(a, p + ".self_attn." + name + "_proj", w, heads, self.dim)
                       for name, heads in zip("qkv", (self.h, self.kv, self.kv))]
            y = F.scaled_dot_product_attention(self.rope(q), self.rope(k), v, is_causal=True, enable_gqa=True)
            z = y.transpose(1, 2).reshape(x.shape)
            x = x + F.linear(z, w[p + ".self_attn.o_proj.weight"])
            a = self.norm(x, w[p + ".post_attention_layernorm.weight"])
            gate = F.silu(F.linear(a, w[p + ".mlp.gate_proj.weight"]))
            x = x + F.linear(gate * F.linear(a, w[p + ".mlp.up_proj.weight"]),
                             w[p + ".mlp.down_proj.weight"])
        return self.norm(x, w["model.norm.weight"])


def parity(model, row):
    # Test the first training sequence only. Independent GQA expansion, masking,
    # position rotation and residual path. Never run on holdout inputs.
    t = row.get("question", row.get("prompt"))
    primary = model.encode([t])[0].float()
    ids = t if model.remap is None else [model.remap[i] for i in t]
    x = model.embed[ids]
    w, d = model.w, model.dim
    n = len(t)
    freq = torch.arange(d//2, device="cuda", dtype=torch.float64)
    freq = (10000. if d == 128 else 1000000.) ** (-2 * freq/d)
    r = torch.arange(n, device="cuda")[:, None] * freq
    c, s = r.cos().bfloat16(), r.sin().bfloat16()
    mask = torch.ones(n, n, dtype=torch.bool, device="cuda").triu(1)

    def rotate(a):
        u, v = a.split(d//2, -1)
        return torch.cat([u*c-v*s, v*c+u*s], -1)

    def norm(a, name):
        return F.rms_norm(a.float(), (model.d,), eps=1e-6).bfloat16()*w[name+".weight"]

    for i in range(model.n):
        p = f"model.layers.{i}."
        a = norm(x, p+"input_layernorm")
        qkv = []
        for name in "qkv":
            key = p + "self_attn." + name + "_proj."
            y = F.linear(a, w[key+"weight"], w[key+"bias"])
            qkv.append(y.view(n, -1, d).transpose(0, 1))
        q, k, v = qkv
        k = rotate(k).repeat_interleave(model.h//2, 0)
        v = v.repeat_interleave(model.h//2, 0)
        scores = (rotate(q).float() @ k.float().transpose(1, 2)) / math.sqrt(d)
        att = scores.masked_fill(mask, -torch.inf).softmax(-1) @ v.float()
        x = x + att.transpose(0, 1).reshape(n, -1).bfloat16() @ w[p+"self_attn.o_proj.weight"].T
        a = norm(x, p+"post_attention_layernorm")
        gate = F.silu(a @ w[p+"mlp.gate_proj.weight"].T)
        x = x + (gate * (a @ w[p+"mlp.up_proj.weight"].T)) @ w[p+"mlp.down_proj.weight"].T
    ref = norm(x, "model.norm").float()
    diff = primary - ref
    rel = float(diff.norm()/ref.norm())
    cos = float(F.cosine_similarity(primary.flatten(), ref.flatten(), dim=0))
    gap = float((model.head @ diff[-1]).abs().max())
    require(rel <= 0.05 and cos >= 0.998 and gap <= 0.5)
    return dict(train_row=0, tokens=n, rel_l2=rel, cosine=cos, max_logit_delta=gap)


def table_rows(rows, model):
    accum, support = {}, {}
    for i in range(0, len(rows), 8):
        part = rows[i:i+8]
        vecs = model.encode([r["question"] for r in part]).float().cpu()
        for r, v in zip(part, vecs):
            require(len(r["aligned"]) == len(r["question"]))
            used = set()
            for keys, value in zip(r["aligned"], v):
                for k in keys:
                    require(len(k) == 64)
                    if k in used:
                        continue
                    used.add(k)
                    if k not in accum:
                        accum[k] = value.clone()
                        support[k] = 1
                    else:
                        accum[k] += value
                        support[k] += 1
        yield i, len(part), None
    keys = sorted(k for k in support if support[k] >= 2)
    require(1 < len(keys) <= 32768)
    matrix = torch.stack([accum[k] / support[k] for k in keys]).half()
    require(bool(torch.isfinite(matrix).all()))
    yield len(rows), 0, (keys, matrix, [support[k] for k in keys])


def retrieve(queries, bank, permuted=False):
    # The longest registered suffix wins at each recipient token endpoint.
    keys, matrix = bank
    lookup = {key: (i + int(permuted)) % len(keys) for i, key in enumerate(keys)}
    rows, hits = [], []
    for token_groups in queries:
        indices = [next((lookup[k] for k in group if k in lookup), None) for group in token_groups]
        ids = [j for j in indices if j is not None]
        value = matrix[ids].float().mean(0) if ids else torch.zeros(1536)
        rows.append(value)
        hits.append(len(ids))
    return torch.stack(rows), hits


def normalized(z):
    return z * torch.rsqrt(z.square().mean(-1, keepdim=True) + 1e-6)


def adjusted(h, x, head, p):
    a = F.linear(normalized(x), p["down"])
    return F.linear(h + torch.sigmoid(p["gate"]) * F.linear(a.tanh(), p["up"]), head)


def initial():
    return dict(down=torch.randn(16, 1536, device="cuda") / math.sqrt(1536),
                up=torch.zeros(896, 16, device="cuda"), gate=torch.zeros(1, device="cuda"))


def fit(h, x, head, gold, initial_state):
    p = {k: torch.nn.Parameter(v.clone()) for k, v in initial_state.items()}
    opt = torch.optim.AdamW(list(p.values()), lr=0.001, weight_decay=0.01, foreach=False)
    generator = torch.Generator().manual_seed(39017)
    for epoch in range(8):
        loss_sum = 0.
        for idx in torch.randperm(len(gold), generator=generator).split(16):
            opt.zero_grad(set_to_none=True)
            loss = F.cross_entropy(adjusted(h[idx], x[idx], head, p), gold[idx])
            loss.backward()
            require(all(bool(torch.isfinite(v.grad).all()) for v in p.values()))
            opt.step()
            loss_sum += loss.item() * len(idx)
        yield epoch, loss_sum / len(gold), p


def encode_batch(model, rows, progress=None):
    tokens = [r["prompt"] for r in rows]
    all_hidden = model.encode(tokens, progress)
    return torch.stack([x[len(t)-1] for x, t in zip(all_hidden, tokens)]).float()


def write_output(path, obj):
    with path.open("xb") as out:
        out.write(canonical(obj))
        out.flush()
        os.fsync(out.fileno())


def bank_at(inp):
    keys = json.loads((inp / "keys.json").read_bytes())["keys"]
    vectors = load_file(inp / "table.safetensors")["memory"]
    require(keys == sorted(set(keys)) and 1 < len(keys) <= 32768)
    require(vectors.shape == (len(keys), 1536) and vectors.dtype == torch.float16)
    require(bool(torch.isfinite(vectors).all()))
    return keys, vectors


def execute(mode, rows, model, inp, out, page_bind=None, progress=None):
    if mode == "extract":
        for start, n, bank in table_rows(rows, model):
            if bank is None:
                yield {"start": start, "rows": n}
            else:
                keys, data, counts = bank
                write_output(out / "keys.json", dict(keys=keys, support=counts, protocol=PROTOCOL))
                save_file({"memory": data}, out / "table.safetensors")
                yield {"keys": len(keys), "bytes": data.numel()*2}
        return
    if mode == "fit":
        require(len(rows) == 256)
        memory, hits = retrieve([r["query"] for r in rows], bank_at(inp))
        chunks = []
        for i in range(0, len(rows), 8):
            chunks.append(encode_batch(model, rows[i:i+8]))
            yield {"start": i, "rows": 8}
        hidden = torch.cat(chunks)
        gold = torch.tensor([r["label"] for r in rows], device="cuda")
        init = initial()
        for name, x in (("matched", F.pad(hidden, (0, 640))), ("memory", memory.cuda())):
            for epoch, loss, state in fit(hidden, x, model.head, gold, init):
                require(math.isfinite(loss))
                yield {"reader": name, "epoch": epoch+1, "loss": loss,
                       "updates": len(rows)//16, "matched_params": sum(a.numel() for a in state.values())}
            require(all(bool(torch.isfinite(a).all()) for a in state.values()))
            save_file({k: v.detach().cpu() for k, v in state.items()}, out / (name + ".safetensors"))
        return
    donor = mode == "score-donor"
    require(donor or mode == "score-target" or mode in LIVE)
    outputs = {}
    if mode in LIVE:
        states = [None, load_file(inp / "memory.safetensors", device="cuda")]
        manifest = json.loads((inp / "bank.json").read_bytes())["ids"]
    elif not donor:
        states = [load_file(inp / (name + ".safetensors"), device="cuda") for name in ("matched", "memory")]
        bank = bank_at(inp)
    for i, r in enumerate(rows):
        start = time.perf_counter_ns()
        hits = 0
        digest = None
        read_bytes = 0
        if mode in LIVE:
            ids = [next((manifest[k] for k in group if k in manifest), None) for group in r["query"]]
            ids = [k for k in ids if k]
            hits = len(ids)
            page = inp / ("page-" + str(i))
            require(hits <= 192 and page.stat().st_size == hits * 3072)
            if mode in PROTECTED_INPUTS:
                require(page_bind is not None and hits > 0)
                bound = page_bind["pages"][i]
                require(bound["bytes"] == hits * 3072)
                raw, fragment_read = read_protected_page(page, bound, ids[0])
            else:
                raw = page.read_bytes()
            read_bytes = len(raw)
            digest = sha(raw)
            require([sha(raw[j:j+3072]) for j in range(0, len(raw), 3072)] == ids)
            m = torch.frombuffer(bytearray(raw), dtype=torch.float16).view(-1, 1536).float().mean(0, keepdim=True) if hits else torch.zeros(1, 1536)
            require(bool(torch.isfinite(m).all()))
        elif not donor:
            m, n = retrieve([r["query"]], bank)
            hits = n[0]
            if mode == "score-target":
                shuffled, _ = retrieve([r["query"]], bank, True)
        kernel_started_ns = time.perf_counter_ns()
        hidden = encode_batch(model, [r], progress)
        base = F.linear(hidden, model.head)
        if donor:
            predictions = {"donor": base}
        elif mode == "score-target":
            predictions = {"base": base, "matched": adjusted(hidden, F.pad(hidden, (0, 640)), model.head, states[0]),
                           "memory": adjusted(hidden, m.cuda(), model.head, states[1]),
                           "permuted": adjusted(hidden, shuffled.cuda(), model.head, states[1])}
        else:
            memory_cuda = m.cuda()
            require(memory_cuda.is_cuda and hidden.is_cuda and model.head.is_cuda)
            predictions = {mode: adjusted(hidden, memory_cuda, model.head, states[1])}
        logits = {k: value[0].detach().cpu().tolist() for k, value in predictions.items()}
        kernel_finished_ns = time.perf_counter_ns()
        if progress is not None:
            progress("computing-finished", kernel_finished_ns)
        require(all(math.isfinite(z) for q in logits.values() for z in q))
        outputs[r["hash"]] = dict(logits=logits, hits=hits, joint_us=(time.perf_counter_ns()-start)//1000)
        record = {"row": i, "hits": hits, "digest": digest, "read_bytes": read_bytes}
        if mode in PROTECTED_INPUTS:
            record.update(source_index=PROTECTED_INPUTS[mode][1][i], row_hash=r["hash"],
                          logits=logits[mode], page_tensor_device=str(memory_cuda.device),
                          compute_device=str(hidden.device), fragment_read=fragment_read,
                          kernel_started_ns=str(kernel_started_ns), kernel_finished_ns=str(kernel_finished_ns))
        yield record
    require(len(outputs) == len(rows))
    write_output(out / "predictions.json", outputs)

def isolation(short):
    import errno
    import ctypes as c
    from ctypes import wintypes as w
    a = c.WinDLL("advapi32", use_last_error=True)
    k = c.WinDLL("kernel32", use_last_error=True)
    token = w.HANDLE()
    require(a.OpenProcessToken(w.HANDLE(-1), 8, c.byref(token)))
    try:
        n, yes = w.DWORD(), w.DWORD()
        require(a.GetTokenInformation(token, 29, c.byref(yes), 4, c.byref(n)) and yes.value == 1)
        buf = c.create_string_buffer(4096)
        require(a.GetTokenInformation(token, 30, buf, len(buf), c.byref(n)))
        require(w.DWORD.from_buffer(buf).value == 0)
        require(a.GetTokenInformation(token, 31, buf, len(buf), c.byref(n)))
        sid = w.LPVOID.from_buffer(buf)
        require(c.addressof(buf) <= sid.value < c.addressof(buf) + n.value)
        text = w.LPWSTR()
        require(a.ConvertSidToStringSidW(sid, c.byref(text)) and text.value == sys.argv[2])
        k.LocalFree(text)
        job = w.BOOL()
        require(k.IsProcessInJob(w.HANDLE(-1), None, c.byref(job)) and job.value)
    finally:
        k.CloseHandle(token)
    denials = []
    names = sys.argv[4:]
    require(len(names) == (4 if short else 3))
    if short:
        create = k.CreateFileW
        create.argtypes = [w.LPCWSTR, w.DWORD, w.DWORD, w.LPVOID, w.DWORD, w.DWORD, w.HANDLE]
        create.restype = w.HANDLE
        for role, name in zip(("full_source", "alternate_path", "unrelated_file", "wrong_fragment"), names, strict=True):
            handle = create(name, 0x80000000, 7, None, 3, 0, None)
            if handle != c.c_void_p(-1).value:
                k.CloseHandle(handle)
                raise PermissionError("missing short scorer isolation")
            require(c.get_last_error() == 5)
            denials.append(dict(role=role, source="win32", code=5))
        return denials
    for index, name in enumerate(names):
        try:
            fd = os.open(name, os.O_RDONLY)
        except OSError as exc:
            require(exc.errno in (errno.EPERM, errno.EACCES))
            denials.append(dict(probe=index, source="python_errno", code=exc.errno,
                                winerror=getattr(exc, "winerror", None)))
        else:
            os.close(fd)
            raise PermissionError("missing isolation")
    return denials


def run():
    packet, _, dest = sys.argv[1:4]
    out = Path(dest)
    cfg = json.loads(packet)
    inp = Path(cfg["root"])
    mode = cfg["mode"]
    protected = PROTECTED_INPUTS.get(mode)
    denials = isolation(protected is not None)
    require(cfg["protocol"] == PROTOCOL and mode in LIVE | {"extract", "fit", "score-donor", "score-target"})
    if mode in LIVE:
        require(cfg["n"] == (len(protected[1]) if protected else 128))
    donor = mode in {"extract", "score-donor"}
    allowed = {"rows.json", "model.safetensors"}
    if mode in LIVE:
        allowed.update(("bank.json", "memory.safetensors"))
    elif not donor:
        allowed.update(("keys.json", "table.safetensors"))
        if mode != "fit":
            allowed.update(("matched.safetensors", "memory.safetensors"))
    supplied = allowed | ({"page-"+str(i) for i in range(len(protected[1]))} if protected else set())
    if protected:
        supplied.add("cuda-page-bind.json")
    require(set(cfg["files"]) == allowed and {x.name for x in inp.iterdir()} == supplied)
    if protected:
        require(cfg["files"]["rows.json"] == protected[0])
    require(cfg["files"]["model.safetensors"] == (DONOR if donor else TARGET))
    for name, digest in cfg["files"].items():
        require(file_hash(inp / name) == digest)
    rows = json.loads((inp / "rows.json").read_bytes())
    require(len(rows) == cfg["n"] and len({r["hash"] for r in rows}) == cfg["n"])
    require(all(("label" in r) == (mode == "fit") for r in rows))
    page_bind = verify_page_bind(inp, len(protected[1]), mode, rows) if protected else None

    def publish_progress(stage, at_ns):
        path = out / ("progress-" + stage)
        temporary = path.with_suffix(".tmp")
        write_output(temporary, dict(stage=stage, pid=os.getpid(), qpc_ns=str(at_ns)))
        temporary.rename(path)

    progress = (publish_progress if mode == "score-short" and
                os.environ.get("KVALAH_MT013_CAPTURE_STOP_PROGRESS") == "1" else None)
    load_backend()
    model = Frozen(inp / "model.safetensors", donor, rows, progress)
    versions = {k: w._version for k, w in model.w.items()}
    require(all(w.is_cuda and not w.requires_grad for w in model.w.values()))
    if progress is not None:
        progress("loading-finished", time.perf_counter_ns())

    def deliver(index, data):
        torch.cuda.synchronize()
        item = dict(index=index, pid=os.getpid(), mode=mode, data=data,
                    peak=torch.cuda.max_memory_allocated(), gpu=torch.cuda.get_device_name(0))
        path = out / ("event-" + str(index))
        write_output(path.with_suffix(".tmp"), item)
        path.with_suffix(".tmp").rename(path)
        t = time.monotonic()
        while not (out / ("permit-" + str(index+1))).is_file():
            require(time.monotonic() - t < 120)
            time.sleep(0.008)
    deliver(0, dict(torch=str(torch.__version__), cuda=torch.version.cuda, frozen=len(versions),
                    container=True, capabilities=0, probes=len(denials), access_denials=denials,
                    reference=parity(model, rows[0]) if mode in ('extract', 'fit') else None))
    for index, record in enumerate(execute(mode, rows, model, inp, out, page_bind, progress), 1):
        deliver(index, record)
    require(versions == {k: w._version for k, w in model.w.items()})
    write_output(out / "terminal.json", dict(pid=os.getpid(), steps=index, frozen=True,
                 outputs={f.name: file_hash(f) for f in out.iterdir()
                          if f.suffix == ".safetensors" or f.name in {"predictions.json", "keys.json"}}))


if __name__ == "__main__":
    try:
        run()
    except Exception as exc:
        import traceback
        stack = traceback.extract_tb(exc.__traceback__)
        write_output(Path(sys.argv[3]) / "error.json", dict(kind=type(exc).__name__,
                     location=[(Path(frame.filename).name, frame.lineno) for frame in stack[-6:]]))
        sys.exit(70)
