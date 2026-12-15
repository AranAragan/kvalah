"""Deterministic CPU regression for the production TorchFusion step.
Only a small synthetic classifier. No external checkpoint is ever loaded.
"""
import hashlib
import io
import json
import math
import time
from types import SimpleNamespace
import torch
import torch.nn.functional as F
from kvalah_compute.fusion import LoRA
from kvalah_compute.fusion_runtime import TorchFusion

CFG = {"optimizer":"adamw", "lr":0.035, "clip":0.4}
SEEDS = [38, 1024, 3737]
STEPS = 96
THRESHOLD = 0.15
TRAIN = [dict(input_ids=[i, (i+1)%3, (i+2)%3], target_mask=[0,1,1]) for i in range(3)]
HOLD = [dict(input_ids=[(i+k)%3 for k in range(7)], target_mask=[0,0,1,1,0,1,1])
        for i in range(3)]
DATA = hashlib.sha256(json.dumps([TRAIN,HOLD],sort_keys=True).encode()).hexdigest()


class Tiny(torch.nn.Module):
    def __init__(self):
        super().__init__()
        self.adapter = LoRA(3, 3, 2, 4, frozen_a=True)
        with torch.no_grad():
            self.adapter.A.copy_(torch.tensor([[1.,-.5,-.5], [0.,.8660254,-.8660254]]))
            self.adapter.B.normal_(std=.03)

    def forward(self, input_ids, use_cache=False):
        return SimpleNamespace(logits=self.adapter(F.one_hot(input_ids, num_classes=3).float()))


def backend():
    b = object.__new__(TorchFusion)
    b.device = "cpu"
    b.model = Tiny()
    b.trainable = [p for p in b.model.parameters() if p.requires_grad]
    assert len(b.trainable) == 1 and b.trainable[0] is b.model.adapter.B
    b.optimizer(CFG)
    return b


def metrics(model):
    result = model.evaluate(HOLD)
    assert result["tokens"] == 12
    loss = result["nll_sum"] / result["tokens"]
    return dict(nll=loss, perplexity=math.exp(loss), correct=result["correct"])


def model_hash(model):
    return hashlib.sha256(b"".join(t.detach().contiguous().numpy().tobytes()
                                  for t in model.model.parameters())).hexdigest()


def trial(seed):
    wall, cpu = time.perf_counter(), time.process_time()
    torch.manual_seed(seed)
    b = backend()
    frozen = b.model.adapter.A.clone()
    parent = model_hash(b)
    baseline = metrics(b)
    curve = []
    for step in range(1, STEPS+1):
        b.model.train()
        nll, n = b.step(TRAIN)
        assert n == 6 and math.isfinite(nll) and torch.equal(frozen,b.model.adapter.A)
        assert b.model.adapter.A.grad is None
        assert b.step_metrics["grad_norm_after_clip"] <= CFG["clip"] + 1e-6
        curve.append(nll/n)
        if step == STEPS//2:
            state = dict(module=b.model.state_dict(), optimizer=b.opt.state_dict(), step=step,
                         parent=parent, dataset=DATA, config=CFG, seed=seed, rng=torch.get_rng_state())
            buf = io.BytesIO()
            torch.save(state,buf)
            raw = buf.getvalue()
            mid = metrics(b)
    final = metrics(b)
    assert final["nll"] < THRESHOLD < baseline["nll"] and final["correct"] == 12
    restored = backend()
    obj = torch.load(io.BytesIO(raw), map_location="cpu", weights_only=True)
    assert obj["parent"] == parent and obj["dataset"] == DATA and obj["config"] == CFG
    restored.model.load_state_dict(obj["module"], strict=True)
    restored.opt.load_state_dict(obj["optimizer"])
    torch.set_rng_state(obj["rng"])
    assert metrics(restored) == mid
    restored.model.train()
    for i in range(obj["step"], STEPS):
        got,n = restored.step(TRAIN)
        assert got/n == curve[i]
    assert model_hash(restored) == model_hash(b) and metrics(restored) == final
    for left,right in zip(b.opt.state.values(),restored.opt.state.values(),strict=True):
        assert left.keys()==right.keys() and all(torch.equal(left[k],right[k]) for k in left)
    return dict(seed=seed, model=parent, dataset=DATA, checkpoint=hashlib.sha256(raw).hexdigest(),
                restored=model_hash(restored), trainable=6, frozen_A=True, steps=STEPS,
                training_tokens=6*STEPS, loss_curve=curve, baseline=baseline, middle=mid,
                final=final, optimizer_equal=True, checkpoint_step=obj["step"],
                wall=time.perf_counter()-wall, cpu=time.process_time()-cpu)


if __name__ == "__main__":
    torch.set_num_threads(1)
    torch.use_deterministic_algorithms(True)
    results = [trial(i) for i in SEEDS]
    assert trial(SEEDS[0])["restored"] == results[0]["restored"]
    print(json.dumps(dict(runtime=torch.__version__, dtype="float32", device="cpu",
                          config=CFG, max_holdout_nll=THRESHOLD, repeated_seed=True, runs=results)))
