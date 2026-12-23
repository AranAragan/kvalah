"""Four deterministic FFA-LoRA AdamW steps, using the production backends."""

import argparse
import hashlib
import json
import tempfile
from pathlib import Path
from types import SimpleNamespace

import numpy as np
from safetensors.numpy import save_file

from kvalah_compute.fusion_runtime import TorchFusion, inspect_checkpoint, schema_for


ATOL, RTOL = 2e-7, 2e-5
WIDTH, VOCAB, RANK, ALPHA = 4, 8, 2, 6
SPEC = {"kind": "ffa-lora", "key": "parity", "layers": [0], "rank": RANK, "alpha": ALPHA}
TRAINING = {"optimizer": "adamw", "lr": 0.001, "clip": 0.04, "local_steps": 4, "grad_accum": 2}
ROWS = [
    {"input_ids": [1, 2, 3, 4, 5], "target_mask": [0, 0, 1, 0, 1]},
    {"input_ids": [0, 6, 4, 3], "target_mask": [0, 1, 1, 1]},
]
rng = np.random.default_rng(59821)


def weights(shape):
    return rng.normal(0, 0.4, shape).astype(np.float32)


TOKENS, BASE, HEAD = weights((VOCAB, WIDTH)), weights((WIDTH, WIDTH)), weights((VOCAB, WIDTH))
A, B = weights((RANK, WIDTH)), weights((WIDTH, RANK))
STEM = "layers.0.fusion."
SCHEMA = schema_for(SPEC, WIDTH, 1)
COUNT = sum(sum(row["target_mask"][1:]) for row in ROWS)


def digest(a):
    return hashlib.sha256(a.tobytes()).hexdigest()


def describe(a):
    return {"dtype": str(a.dtype), "norm": float(np.linalg.norm(a)), "zeros": int(np.count_nonzero(a == 0)),
            "nan": int(np.count_nonzero(np.isnan(a))), "inf": int(np.count_nonzero(np.isinf(a)))}


def ref_step(b, m, v, step):
    grad = np.zeros_like(b)
    outputs, nll = [], 0.0
    for row in ROWS:
        x = TOKENS[row["input_ids"][:-1]].astype(np.float64)
        z = x @ A.astype(np.float64).T
        logits = (x @ BASE.astype(np.float64).T + z @ b.T * (ALPHA / RANK)) @ HEAD.astype(np.float64).T
        outputs.append(logits)
        targets = np.array(row["input_ids"][1:])
        mask = np.array(row["target_mask"][1:])
        stable = logits - logits.max(axis=-1, keepdims=True)
        prob = np.exp(stable)
        prob /= prob.sum(axis=-1, keepdims=True)
        nll -= float(np.log(prob[np.arange(len(targets)), targets])[mask == 1].sum())
        prob[np.arange(len(targets)), targets] -= 1
        grad += ((prob * mask[:, None] / COUNT) @ HEAD).T @ z * (ALPHA / RANK)
    clipped = grad * min(1.0, TRAINING["clip"] / (np.linalg.norm(grad) + 1e-6))
    m = 0.9 * m + 0.1 * clipped
    v = 0.999 * v + 0.001 * np.square(clipped)
    b = b * (1 - TRAINING["lr"] * 0.01) - TRAINING["lr"] * (m / (1 - 0.9**step)) / (np.sqrt(v / (1 - 0.999**step)) + 1e-8)
    return b, m, v, outputs, nll / COUNT, grad, clipped


def torch_fixture(device, checkpoint):
    import torch
    from torch import nn
    from kvalah_compute.fusion import Router
    from kvalah_compute.fusion_ministral import RoutedMLP

    class Model(nn.Module):
        def __init__(self):
            super().__init__()
            base = nn.Linear(WIDTH, WIDTH, bias=False)
            with torch.no_grad():
                base.weight.copy_(torch.from_numpy(BASE))
            self.mlp = RoutedMLP(base, Router(WIDTH, mode="uniform"))
            self.register_buffer("tokens", torch.from_numpy(TOKENS.copy()))
            self.register_buffer("head", torch.from_numpy(HEAD.copy()))

        def forward(self, input_ids, use_cache=False):
            return SimpleNamespace(logits=self.mlp(self.tokens[input_ids]) @ self.head.T)

    backend = TorchFusion.__new__(TorchFusion)
    backend.model = Model().to(device)
    backend.device, backend.width, backend.vocab = device, WIDTH, VOCAB
    backend.layers = {0: backend.model.mlp}
    backend.install(SPEC, checkpoint, SCHEMA)
    backend.optimizer(TRAINING)
    param = backend.parts[STEM + "B"]
    trace = {"grads": []}
    param.register_hook(lambda g: trace["grads"].append(g.detach().cpu().numpy().copy()))

    def step_hook(*_):
        trace["clipped"] = param.grad.detach().cpu().numpy().copy()

    backend.opt.register_step_pre_hook(step_hook)

    def forward(row):
        ids = torch.tensor([row["input_ids"]], device=device)
        return backend.model(ids).logits.detach().cpu().numpy()[0, :-1]

    def moments():
        state = backend.opt.state[param]
        return tuple(state[key].detach().cpu().numpy().copy() for key in ("exp_avg", "exp_avg_sq"))

    return backend, forward, trace, moments


def mlx_fixture(device, checkpoint):
    import mlx.core as mx
    import mlx.nn as nn
    from mlx.utils import tree_flatten
    from kvalah_compute.fusion_mlx import MLXFusion

    mx.set_default_device(mx.cpu if device == "cpu" else mx.gpu)

    class Layer(nn.Module):
        def __init__(self):
            super().__init__()
            self.mlp = nn.Linear(WIDTH, WIDTH, bias=False)
            self.mlp.weight = mx.array(BASE)

    class Backbone(nn.Module):
        def __init__(self):
            super().__init__()
            self.layers = [Layer()]

    class Model(nn.Module):
        def __init__(self):
            super().__init__()
            self.model = Backbone()
            self.tokens, self.head = mx.array(TOKENS), mx.array(HEAD)

        def __call__(self, ids):
            return self.model.layers[0].mlp(self.tokens[ids]) @ self.head.T

    backend = MLXFusion.__new__(MLXFusion)
    backend.mx, backend.nn, backend.lm = mx, nn, Model()
    backend.lm.freeze()
    backend.layers, backend.width, backend.vocab = backend.lm.model.layers, WIDTH, VOCAB
    backend.base = {}
    backend.install(SPEC, checkpoint, SCHEMA)
    backend.optimizer(TRAINING)
    trace = {"grads": []}
    gradient, update = backend.grad, backend.opt.update

    def record_grad(*args):
        loss, grads = gradient(*args)
        trace["grads"].append(np.array(dict(tree_flatten(grads))["model.layers.0.mlp.B"]))
        return loss, grads

    def record_clip(model, grads):
        trace["clipped"] = np.array(dict(tree_flatten(grads))["model.layers.0.mlp.B"])
        return update(model, grads)

    backend.grad, backend.opt.update = record_grad, record_clip

    def forward(row):
        return np.array(backend.lm(mx.array([row["input_ids"][:-1]], dtype=mx.int32)))[0]

    def moments():
        values = dict(tree_flatten(backend.opt.state))
        return tuple(np.array(values["model.layers.0.mlp.B." + key]) for key in ("m", "v"))

    return backend, forward, trace, moments


def verify(name, fixture, device, checkpoint, witness=None, check_in_python=True):
    backend, forward, trace, moments = fixture(device, checkpoint)
    if check_in_python:
        b = B.astype(np.float64)
        m, v = np.zeros_like(b), np.zeros_like(b)
    report = []
    for step in range(1, 5):
        previous = backend.arrays()[STEM + "B"].copy()
        if check_in_python:
            b, m, v, outputs, loss, g, clipped = ref_step(b, m, v, step)
            assert len(outputs) == len(ROWS)
        forward_values = []
        for index, row in enumerate(ROWS):
            observed = forward(row)
            if check_in_python:
                np.testing.assert_allclose(observed, outputs[index], atol=ATOL, rtol=RTOL, err_msg=f"{name} forward")
            if witness is not None:
                forward_values.append(observed.tolist())
        trace["grads"].clear()
        total_loss, tokens = backend.step(ROWS)
        arrays = backend.arrays()
        update = arrays[STEM + "B"] - previous
        raw_grad = np.sum(trace["grads"], axis=0)
        first, second = moments()
        if check_in_python:
            assert tokens == COUNT and digest(arrays[STEM + "A"]) == digest(A)
            for key, value, expected in (("loss", total_loss / tokens, loss), ("gradient", raw_grad, g),
                                         ("clipped", trace["clipped"], clipped), ("B", arrays[STEM + "B"], b),
                                         ("m", first, m), ("v", second, v)):
                np.testing.assert_allclose(value, expected, atol=ATOL, rtol=RTOL, err_msg=f"{name} {key} step {step}")
        if witness is not None:
            witness["steps"].append({
                "frozen_a_sha256": digest(arrays[STEM + "A"]),
                "values": {"index": step, "tokens": tokens, "loss": total_loss / tokens,
                           "forward": forward_values, "gradient": raw_grad.tolist(),
                           "clipped": trace["clipped"].tolist(), "b": arrays[STEM + "B"].tolist(),
                           "m": first.tolist(), "v": second.tolist()},
            })
        report.append({"step": step, "loss": total_loss / tokens, "tokens": tokens, "gradient": describe(raw_grad),
                       "clipped_gradient": describe(trace["clipped"]), "A": describe(arrays[STEM + "A"]),
                       "B": describe(arrays[STEM + "B"]), "frozen_A_sha256": digest(A),
                       "update_norm": float(np.linalg.norm(update)),
                       "relative_update_norm": float(np.linalg.norm(update) / np.linalg.norm(previous)),
                       "max_element_update": float(np.abs(update).max()),
                       "optimizer_state": {"m_dtype": str(first.dtype), "v_dtype": str(second.dtype), "m": first.tolist(), "v": second.tolist()}})
    output = checkpoint.with_name(name + ".safetensors")
    final = {key: value.copy() for key, value in backend.arrays().items()}
    save_file(final, output)
    sha = digest(np.frombuffer(output.read_bytes(), np.uint8))
    inspect_checkpoint(output, sha, SCHEMA)
    backend.install(SPEC, output, SCHEMA)
    reloaded = backend.arrays()
    reload_exact = all(np.array_equal(reloaded[name], tensor) for name, tensor in final.items())
    if check_in_python:
        assert reload_exact
    if witness is not None:
        witness.update({
            "checkpoint_sha256": sha,
            "before_reload": {key: digest(final[STEM + key.upper()]) for key in ("a", "b")},
            "after_reload": {key: digest(reloaded[STEM + key.upper()]) for key in ("a", "b")},
        })
    return {"backend": name, "device": device, "steps": report, "checkpoint_sha256": sha, "reload_exact": reload_exact}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--torch-device", choices=("cpu", "cuda"), default="cpu")
    parser.add_argument("--mlx-device", choices=("cpu", "gpu"))
    parser.add_argument("--out", type=Path)
    parser.add_argument("--witness", type=Path)
    parser.add_argument("--numeric-only", action="store_true")
    args = parser.parse_args()
    if args.witness and args.out and args.witness.resolve() == args.out.resolve():
        parser.error("witness and report require separate paths")
    if args.numeric_only and args.witness is None:
        parser.error("numeric-only mode requires a raw witness output")
    with tempfile.TemporaryDirectory(prefix="kvalah-expert-parity-") as tmp:
        checkpoint = Path(tmp) / "parent.safetensors"
        save_file({STEM + "A": A, STEM + "B": B}, checkpoint)
        configurations = [("torch", torch_fixture, args.torch_device)]
        if args.mlx_device:
            configurations.append(("mlx", mlx_fixture, args.mlx_device))
        witnesses = []
        report = []
        for name, fixture, device in configurations:
            witness = {"backend": name, "device": device, "steps": []} if args.witness else None
            report.append(verify(name, fixture, device, checkpoint, witness,
                                 check_in_python=not args.numeric_only))
            if witness is not None:
                witnesses.append(witness)
    if args.witness:
        args.witness.write_text(json.dumps({"schema": 1, "backends": witnesses},
                                          indent=2, allow_nan=False) + "\n", encoding="utf-8")
    encoded = json.dumps({"classification": "deterministic FP32 fixture", "atol": ATOL, "rtol": RTOL,
                          "optimizer_reset": "per_job", "backends": report}, indent=2)
    if args.out:
        args.out.write_text(encoded + "\n", encoding="utf-8")
    else:
        print(encoded)


if __name__ == "__main__":
    main()
