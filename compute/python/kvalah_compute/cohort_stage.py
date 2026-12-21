"""Embedded numerical kernel. Execution, scheduling and commit authority live in Rust."""
import base64
import hashlib
import json
from pathlib import Path
import sys
import time

born_ns = time.perf_counter_ns()
import numpy as np
from tokenizers import Tokenizer

role, source, profile, plan, cut, first_seed = sys.argv[1:]
root, work = Path(source), Path(profile)
apple = sys.platform == "darwin"
shape = (4, 896, 8)
pins = {
    "config.json": "18e18afcaccafade98daf13a54092927904649e1dd4eba8299ab717d5d94ff45",
    "model.safetensors": "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe",
    "tokenizer.json": "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539",
}


def check(ok):
    if not ok:
        raise ValueError("invalid cohort operation")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def digest(value):
    return sha(json.dumps(value, separators=(",", ":"), sort_keys=True).encode())


def pack(a):
    check(np.isfinite(a).all())
    return base64.b64encode(np.asarray(a, dtype="<f4").tobytes()).decode()


def unpack(req):
    raw = base64.b64decode(req["delta"], validate=True)
    arr = np.frombuffer(raw, dtype="<f4").reshape(shape)
    check(sha(raw) == req["parent"] and np.isfinite(arr).all() and np.max(np.abs(arr)) < 2)
    return arr.copy()


clock = time.perf_counter_ns
queue = plan == "queue01"
if queue:
    check("queue_forward" in globals() and role == "evaluate")
prefix_plans = ("engine02-prefix", "engine02-prefix-1", "engine02-next",
                "engine02-next-1", "engine02-third", "engine02-third-1", "engine02-msi")
prefix02 = plan in prefix_plans
packing = plan == "engine01-export"
subset = plan[14:] if plan.startswith("engine01-tail-") else None
native = plan == "engine01-r2" or packing or bool(subset)
if native:
    check("native_update" in globals() and role == "train")
    plan = "tickets"
blind = plan in ("blind", "tickets-test")
check(role in ("train", "evaluate") and cut == "24" and
      ((prefix02 and role == "train" and not apple and first_seed == "39017") or queue or plan in ("cohort", "ns", "profile") or (blind and role == "evaluate")
       or (plan == "tickets" and role == "train")))
verify_at = clock()
for name, pin in (() if subset else pins.items()):
    p = root / name
    check(p.is_file() and not p.is_symlink())
    with p.open("rb") as file:
        check(hashlib.file_digest(file, "sha256").hexdigest() == pin)
verified_at = clock()
tok = None if subset else Tokenizer.from_file(str(root / "tokenizer.json"))
if prefix02:
    check("export_en02" in globals())
    cases = []
    dataset = "5808edcdbabd193d086f3c992285bbe9f71657f8cc848508c345ec7d2351e6a6"
    en_data = json.loads(checked_en02(dataset))
elif subset:
    packets = boundary_inputs(subset)
    cases = []
    dataset = "f25c90c0da9d6ec9560b855929fbf8412c9fc25c6c90f3a7eed2e1343c872d92"
elif queue:
    cases = []
    dataset = "2725936481245734a11df52479aa9766635f0c511c67a6d497d2c82c707b72b6"
elif plan in ("tickets", "tickets-test"):
    # The stage cannot choose a path, override a fingerprint, or access evaluation
    # rows in a training role. Rust independently checks both data and token IDs.
    p = work / ("holdout.json" if blind else "tickets.json")
    check(p.is_file() and not p.is_symlink() and p.stat().st_size <= 1 << 20)
    raw = p.read_bytes()
    dataset = sha(raw)
    check(dataset == ("e903c3e5e45c352c793c3c8302a1ccc2847671db9017917381b0f0bbbcca8750" if blind
                      else "f25c90c0da9d6ec9560b855929fbf8412c9fc25c6c90f3a7eed2e1343c872d92"))
    cases = json.loads(raw)
    check(len(cases) == (99 if blind else 1152))
elif blind:
    p = work / "holdout.json"
    check(p.is_file() and not p.is_symlink() and p.stat().st_size <= 1 << 20)
    raw = p.read_bytes()
    dataset = sha(raw)
    check(dataset == "0567f522dd64aa22a1c26bc12fdf4a619f45ce06574531589dd27101f0df83af")
    cases = json.loads(raw)
    check(len(cases) == 288)
else:
    cases = ns_benchmark() if plan == "ns" else benchmark()
    dataset = digest(cases)
first = 0 if blind else 1152


def encode(text):
    return tok.encode(text, add_special_tokens=False).ids


rows = [(encode("<|im_start|>user\n"+x+"<|im_end|>\n<|im_start|>assistant\n"),
         encode(y+"<|im_end|>")) for _, _, x, y in cases]
if prefix02:
    rows = [(r["prompt"], r["targets"]) for r in en_data["train"]]
    check(len(rows) == 65 and en_data["tokenizer"] == pins["tokenizer.json"])
if blind:
    check(all(0 < len(x) <= 128 and 0 < len(y) <= 4 and y[-1] == 151645 for x, y in rows))
else:
    check(all(len(x) < 96 and len(y) == 2 and y[-1] == 151645 for x, y in rows[:1904]))
staged_at = clock()
weights = root / "model.safetensors"
if apple:
    import mlx.core as xp
    check(xp.metal.is_available())
    xp.set_default_device(xp.gpu)
    xp.set_cache_limit(256 << 20)
    device = xp.device_info()["device_name"]

    def tensor(a):
        return xp.array(a)

    def cpu(a):
        return np.array(a)

    def cast(a, t):
        return a.astype(t)

    def swap(a):
        return a.swapaxes(1, 2)

    def sync():
        xp.synchronize()

else:
    import torch as xp
    from safetensors import safe_open
    check(xp.cuda.device_count() == 1)
    device = xp.cuda.get_device_name()
    xp.set_num_threads(1)
    xp.backends.cuda.matmul.allow_tf32 = False

    def tensor(a):
        return xp.as_tensor(a, device="cuda")

    def cpu(a):
        return a.detach().cpu().numpy()

    def cast(a, t):
        return a.to(t)

    def swap(a):
        return a.transpose(1, 2)

    def sync():
        xp.cuda.synchronize()


def load():
    if apple:
        w = {k: x.astype(xp.float16) for k, x in xp.load(str(weights)).items()}
        xp.eval(w)
        return w
    result = {}
    with safe_open(weights, framework="pt", device="cpu") as src:
        for k in src.keys():
            result[k] = src.get_tensor(k).to(device="cuda", dtype=xp.float16)
    return result


def f32(x):
    return cast(x, xp.float32)


def half(x):
    return cast(x, xp.float16)


def norm(x, name):
    v = f32(x)
    return half(v * xp.rsqrt((v*v).mean(-1, keepdims=True) + 1e-6)) * W[name+".weight"]


def frozen(seed):
    check(39017 <= seed <= 39019)
    # Use exact binary fractions. No device-specific random number generator.
    a = np.random.default_rng(seed).integers(-1024, 1024, size=(4, 8, 896), dtype=np.int32)
    return a.astype(np.float32)/np.float32(16384)


def batch(sequences):
    n = max(map(len, sequences))
    check(n <= 100 and len(sequences) <= 32)
    ids = np.zeros((len(sequences), n), dtype=np.int32)
    for i, row in enumerate(sequences):
        ids[i, :len(row)] = row
    theta = np.arange(n)[:, None] * 1e6 ** (-np.arange(32)/32.)
    theta = np.tile(theta, (1, 2))
    mask = np.triu(np.full((n, n), -1e9, dtype=np.float32), k=1)
    return tensor(ids), tensor(np.cos(theta).astype("f")), tensor(np.sin(theta).astype("f")), tensor(mask)


def forward(b, inputs, columns, indices=None, hidden=None):
    ids, cos, sin, mask = inputs
    m, n = ids.shape
    table = W["model.embed_tokens.weight"]
    x = table[ids] if hidden is None else hidden

    def rotate(z):
        v = f32(z)
        halves = xp.concatenate([-v[..., 32:], v[..., :32]], -1)
        return half(v*cos+halves*sin)

    for i in range(20 if hidden is not None else 0, 24):
        if prefix02 and i == 20:
            return x
        if packing and i == 20:
            export_batch(x, indices)
        layer = f"model.layers.{i}."
        attn = layer+"self_attn."
        h = norm(x, layer+"input_layernorm")

        def project(letter, heads):
            k = attn+letter+"_proj."
            return swap((h @ W[k+"weight"].T + W[k+"bias"]).reshape(m, n, heads, 64))

        def expand(v):
            return xp.broadcast_to(v[:, :, None], (m, 2, 7, n, 64)).reshape(m, 14, n, 64)

        q, k, v = rotate(project("q", 14)), rotate(project("k", 2)), project("v", 2)
        key = expand(k)
        score = f32(q @ (key.swapaxes(2, 3)))*0.125+mask
        probs = xp.softmax(score, -1)
        a = swap(half(probs) @ expand(v)).reshape(m, n, 896)
        out = a @ W[attn+"o_proj.weight"].T
        if i >= 20:
            out = out + half(((f32(a) @ A[i-20].T) @ b[i-20].T)*2.)
        x = x + out
        h = norm(x, layer+"post_attention_layernorm")
        mlp = layer+"mlp."
        g = h @ W[mlp+"gate_proj.weight"].T
        u = h @ W[mlp+"up_proj.weight"].T
        x = x + ((g*xp.sigmoid(g))*u) @ W[mlp+"down_proj.weight"].T
    h = norm(x, "model.norm")
    return f32(h[tensor(np.arange(m, dtype=np.int32))[:, None], columns] @ table.T)


def step(b, indexes):
    entered = clock()
    hidden = None
    if subset:
        sequences, targets, hidden = tail_batch(indexes)
    else:
        sequences = [rows[i][0]+rows[i][1][:1] for i in indexes]
        targets = [rows[i][1] for i in indexes]
    cols = tensor(np.array([[len(x)-2, len(x)-1] for x in sequences], np.int32))
    labels = tensor(np.array(targets, np.int32))
    inputs = batch(sequences)

    def objective(t):
        z = forward(t, inputs, cols, indexes, hidden)
        flat = z.reshape(-1, 151936)
        truth = flat[tensor(np.arange(flat.shape[0], dtype=np.int32)), labels.reshape(-1)]
        loss = (xp.logsumexp(flat, -1)-truth).mean()
        return loss, flat[0, :64]

    staged = clock()
    if apple:
        (loss, ref), grad = xp.value_and_grad(objective)(tensor(b))
        xp.eval(loss, ref, grad)
        event = [None, None]
        middle = None
    else:
        t = tensor(b).requires_grad_()
        events = [xp.cuda.Event(enable_timing=True) for _ in range(3)]
        events[0].record()
        loss, ref = objective(t)
        events[1].record()
        middle = clock()
        grad = xp.autograd.grad(loss, t)[0]
        events[2].record()
    end = clock()
    g = cpu(grad)
    if not apple:
        event = [round(a.elapsed_time(b)*1000) for a, b in zip(events, events[1:])]
    check(np.isfinite(g).all())
    return float(cpu(loss)), cpu(ref).tolist(), g, [entered, staged, middle, end, clock(), *event]


def train(q):
    global A, exported_packets
    exported_packets = []
    request_at = clock()
    seed = q["seed"]
    a = frozen(seed)
    A = tensor(a)
    probe = q["op"] == "probe"
    r, s = q["round"], q["shard"]
    check(0 <= r < 12 and 0 <= s < 3)
    b = np.zeros(shape, dtype="<f4") if probe else unpack(q)
    k = q.get("k", 4)
    counts = q.get("steps", [4, 4, 4])
    check(k in (4, 8, 12, 24, 48) and r*k < 48 and len(counts) == 3)
    check(all(type(x) is int and 0 <= x <= 48 and x % 2 == 0 for x in counts) and
          sum(counts) == 3*k and counts[s] > 0)
    # Fixed logical order: every pair of consecutive batches is class balanced.
    order = [24*r*k+j+3*i for j in range(3) for i in range(8*k)]
    begin = sum(counts[:s])*8
    indexes = order[begin:begin+8*counts[s]]
    spans = []
    cpu_at = time.process_time_ns()
    m, v = 0, 0
    losses = []
    started = time.time_ns()
    for it in range(1, 2 if probe else counts[s]+1):
        loss, logits, grad, span = step(b, indexes[(it-1)*8:it*8])
        losses.append(loss)
        if native:
            span.append(clock())
            b = native_update(q, it, grad)
        else:
            g = grad / max(1., float(np.linalg.norm(grad)))
            span.append(clock())
            m, v = .9*m+.1*g, .999*v+.001*g*g
            b -= .004*(m/(1-.9**it))/(np.sqrt(v/(1-.999**it))+1e-8)
        span.append(clock())
        spans.append(span)
    before_sync = clock()
    sync()
    synced = clock()
    record = dict(seed=seed, round=r, shard=s, parent=q.get("parent"), frozen=sha(a.tobytes()),
                  indices=digest(indexes[:8] if probe else indexes), tokens=16*len(losses),
                  losses=losses, loss=sum(losses)/len(losses), step=len(losses),
                  start_ns=started, end_ns=time.time_ns(), delta=pack(b), child=sha(b.tobytes()))
    if packing:
        record["packets"] = exported_packets
    if probe:
        mask = packets["0"]["masks"] if subset else digest([rows[i] for i in indexes[:8]])
        record.update(grad=pack(grad), sample_logits=logits, masks=mask)
    record.update(spans=spans, cpu_ns=time.process_time_ns()-cpu_at,
                  timeline=[request_at, before_sync, synced, clock()],
                  device_peak=xp.get_peak_memory() if apple else xp.cuda.max_memory_allocated())
    return record

def attach(q):
    global model, active, exported
    b = unpack(q)
    seed, replay = q["seed"], q["op"] == "reload"
    a = frozen(seed)
    if active:
        model = model.unload()
        active = False
    folder = work / ("peft-"+str(seed)+"-"+q["parent"][:16]+"-"+attempt)
    if replay:
        check(exported == (seed, q["parent"]))
        check(folder.is_dir() and not folder.is_symlink())
        for f in ("adapter_model.safetensors", "adapter_config.json"):
            check((folder/f).is_file() and not (folder/f).is_symlink())
        model = PeftModel.from_pretrained(model, str(folder), local_files_only=True,
                                          is_trainable=False, use_safetensors=True)
    else:
        cfg = LoraConfig(r=8, lora_alpha=16, target_modules=["o_proj"],
                         layers_to_transform=[20, 21, 22, 23], bias="none",
                         task_type="CAUSAL_LM", inference_mode=True)
        model = get_peft_model(model, cfg)
    state = {}
    for i in range(4):
        key = f"model.layers.{20+i}.self_attn.o_proj"
        p = model.get_base_model().get_submodule(key)
        for letter, expected in (("A", a[i]), ("B", b[i])):
            t = getattr(p, "lora_"+letter)["default"].weight
            if not replay:
                t.data.copy_(tensor(expected))
            check(np.array_equal(cpu(t), expected))
            state["base_model.model."+key+".lora_"+letter+".weight"] = t.detach().cpu().contiguous()
    if not replay:
        folder.mkdir(mode=0o700, exist_ok=False)
        cfg.base_model_name_or_path = "Qwen/Qwen2.5-0.5B-Instruct"
        cfg.save_pretrained(str(folder))
        save_file(state, str(folder/"adapter_model.safetensors"), metadata={"format": "pt"})
        exported = (seed, q["parent"])
    active = True
    model.requires_grad_(False)
    model.eval()
    return dict(loaded=q["parent"], frozen=sha(a.tobytes()), reload=replay,
                file=sha((folder/"adapter_model.safetensors").read_bytes()))


def generate(ids, mask, diagnostic=False):
    with xp.inference_mode():
        out = model.generate(input_ids=tensor(ids), attention_mask=tensor(mask),
                             max_new_tokens=1 if diagnostic else 4, do_sample=False, num_beams=1,
                             output_logits=True, return_dict_in_generate=True,
                             pad_token_id=151643, eos_token_id=151645)
    finite = xp.stack([xp.isfinite(x).all(-1) for x in out.logits]).all(0)
    return cpu(out.sequences[:, ids.shape[1]:]).tolist(), cpu(finite).tolist()


def padding_probe():
    # Reproduce the old left-padded first validation batch for diagnostics.
    # Never use these answers in the score or select a precision by label.
    prompts = [x for x, _ in rows[1152:1184]]
    n = max(map(len, prompts))
    ids = np.full((32, n), 151643, dtype="int64")
    mask = np.zeros_like(ids)
    for i, prompt in enumerate(prompts):
        ids[i, -len(prompt):] = prompt
        mask[i, -len(prompt):] = 1
    predictions, finite = generate(ids, mask, True)
    controls = []
    if plan == "profile":
        # Diagnostic inputs are public validation rows, never the blind corpus.
        # All rows remain in the subsequent fixed unpadded evaluation.
        for mode in ("left", "cache_off", "positions", "bf16_mixed", "no_pad", "no_mask"):
            bad = []
            for start in range(0, 32, 8):
                tokens = prompts[start:start+8]
                size = max(map(len, tokens))
                x = ids[start:start+8, -size:].copy()
                attn = mask[start:start+8, -size:].copy()
                if mode == "no_pad":
                    # Equal-length diagnostic crop, never used for scoring.
                    x = x[:, -min(map(len, tokens)):]
                    attn = np.ones_like(x)
                pos = None
                if mode == "positions":
                    pos = tensor(np.maximum(attn.cumsum(1)-1, 0))
                if mode == "no_mask":
                    attn = np.ones_like(x)
                with xp.inference_mode(), xp.autocast("cuda", dtype=xp.bfloat16, enabled=mode=="bf16_mixed"):
                    z = model(input_ids=tensor(x), attention_mask=tensor(attn), position_ids=pos,
                              use_cache=mode!="cache_off", logits_to_keep=1).logits
                bad.extend(start+i for i, t in enumerate(cpu(xp.isfinite(z).all(-1).all(-1))) if not t)
            controls.append(dict(mode=mode, batch=8, nonfinite=bad))
    return dict(controls=controls, nonfinite=[i for i, ok in enumerate(finite) if not ok],
                zero=[i for i, t in enumerate(predictions) if t == [0]])


def grade(q):
    # Group by prompt length only. No left padding, token constraints, label
    # access or replacement of a generated answer, even on a numerical error.
    begin = q["offset"]
    check(first <= begin < len(rows))
    order = sorted(range(first, len(rows)), key=lambda i: len(rows[i][0]))
    indices = order[begin-first:begin-first+64]
    answers = []
    while len(answers) < len(indices):
        selected = indices[len(answers):len(answers)+32]
        length = len(rows[selected[0]][0])
        ids = np.array([rows[i][0] for i in selected if len(rows[i][0]) == length], dtype="int64")
        generated, finite = generate(ids, np.ones_like(ids))
        if not all(finite):
            raise FloatingPointError("non-finite logit in unpadded evaluation")
        for row in generated:
            if 151645 in row:
                row = row[:row.index(151645)+1]
            answers.append(row)
    result = dict(offset=begin, answers=answers, indices=indices, finite=True)
    if not blind:
        # After decoding, teacher-force validation only. Never feed an answer
        # back into generation or discard examples based on their loss.
        val = [i for i in indices if 1152 <= i < 1392]
        nll = 0.
        for k in range(0, len(val), 8):
            items = val[k:k+8]
            inp = [rows[i][0]+rows[i][1][:1] for i in items]
            width = max(map(len, inp))
            token_ids = np.full((len(inp),width),151643,dtype="int64")
            mask = np.zeros_like(token_ids)
            for i, v in enumerate(inp):
                token_ids[i,:len(v)] = v
                mask[i,:len(v)] = 1
            with xp.inference_mode():
                with_model = model(input_ids=tensor(token_ids),attention_mask=tensor(mask),use_cache=False)
                positions = tensor(np.array([[len(x)-2,len(x)-1] for x in inp]))
                z = with_model.logits[xp.arange(len(inp),device="cuda")[:,None],positions].float()
                truth = tensor(np.array([rows[i][1] for i in items],dtype="int64"))
                nll += xp.nn.functional.cross_entropy(z.flatten(0,1), truth.flatten(), reduction="sum").item()
                del with_model, z
        result.update(validation_tokens=2*len(val), validation_nll=nll)
    return result


def emit(seq, obj):
    sync()
    ms = max(1, int(np.ceil((time.monotonic()-start_time)*1000)))
    info = dict(role=role, seq=seq, result=obj, active_ms=ms)
    print(json.dumps(info, allow_nan=False, separators=(",", ":")), flush=True)


start_time = time.monotonic()
load_at = clock()
if role == "train" or queue:
    W = load_tail() if subset else load()
    diagnostic = None
else:
    check(not apple)
    import secrets
    from peft import LoraConfig, PeftModel, get_peft_model
    from safetensors.torch import save_file
    from transformers import GenerationConfig, Qwen2ForCausalLM
    attempt = secrets.token_hex(8)
    model = Qwen2ForCausalLM.from_pretrained(str(root), local_files_only=True, use_safetensors=True,
                                             dtype=xp.float16, attn_implementation="eager").to("cuda")
    # Local generation_config.json may contain sampling, repetition penalties or
    # other processors. Use the fixed unmodified greedy distribution for all arms.
    model.generation_config = GenerationConfig(bos_token_id=151643, eos_token_id=151645,
                                               pad_token_id=151643, do_sample=False)
    model.requires_grad_(False)
    model.eval()
    active, exported = False, None
    diagnostic = None if blind else padding_probe()
extra = export_en02() if prefix02 else {}
sync()
emit(0, dict(**extra, init_ns=[born_ns, verify_at, verified_at, staged_at, load_at, clock()], dataset=dataset, padding=diagnostic if role == "evaluate" else None, model=pins["model.safetensors"], tokenizer=pins["tokenizer.json"],
             ids=tail_ids if subset else digest(rows), boundary=subset, weights=tail_pin if subset else None, device=device, backend="MLX" if apple else "CUDA",
             runtime=xp.__version__, targets=[y for _, y in rows[first:]] if role == "evaluate" else []))
for seq, line in enumerate(sys.stdin, 1):
    check(not prefix02)
    q = json.loads(line)
    check(q["seq"] == seq)
    start_time = time.monotonic()
    if queue:
        res = queue_forward(q)
    elif role == "train":
        check(q["op"] in ("probe", "fit"))
        if plan == "profile" and not apple and seq == 1 and q["op"] == "probe":
            # One local calibration step. It is charged, excluded from speed trials,
            # and never sent to a peer. Limit the report to anonymous time spans.
            supported = xp.profiler.supported_activities()
            devices = [xp.profiler.ProfilerActivity.CPU, xp.profiler.ProfilerActivity.CUDA]
            with xp.profiler.profile(activities=devices) as profile:
                res = train(q)
            periods = [[round(x.time_range.start, 3), round(x.time_range.end, 3)]
                       for x in profile.events() if x.device_type == xp.autograd.DeviceType.CUDA]
            res["profiler"] = dict(backend="torch", activities=sorted(str(x) for x in supported),
                                   device_count=len(periods), first_device_intervals_us=periods[:2048],
                                   total_device_us=sum(end-start for start,end in periods))
        else:
            res = train(q)
    elif q["op"] in ("attach", "reload"):
        t = clock()
        res = attach(q)
        res.update(attach_ns=[t, clock()])
    else:
        check(q["op"] == "score")
        res = grade(q)
    emit(seq, res)
