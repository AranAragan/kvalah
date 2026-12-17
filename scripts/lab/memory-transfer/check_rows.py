"""Verify byte-preserving input/output row gathering. No GPU and no model execution."""
from pathlib import Path
import os
import hashlib
import time
import json
import sys
import struct
import mmap

def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()

def require(ok):
    if not ok:
        raise ValueError("layout mismatch")

def inspect(root, role):
    vf = root / "vault"
    tokens = root / "evidence/tokens-a.json"
    require(digest(tokens) == "c84b6fc1f1d5a18fea0c01e3402ef2228abea88652812f7785ab7e59fff0e49c")
    data = json.loads(tokens.read_bytes())["roles"][role]
    label = "extract" if role == "train" else "score-donor"
    f = vf / "tokens-a" / (("extract" if role=="train" else role+"-donor")+".json")
    require(digest(f) == data["files"][label])
    rows = json.loads(f.read_bytes())
    ids = sorted({i for r in rows for i in r["question" if role=="train" else "prompt"]})
    index = {v:k for k,v in enumerate(ids)}
    report = {}
    with (vf / "deepseek/model.safetensors").open("rb") as stream:
        n = int.from_bytes(stream.read(8),"little")
        h = json.loads(stream.read(n))
        with mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ) as mapped:
            for name, chosen in (("model.embed_tokens.weight", ids),("lm_head.weight",[362,425,356,422])):
                obj = h[name]
                a,b = obj["data_offsets"]
                require(obj["shape"] == [151936,1536] and obj["dtype"] == "BF16" and b-a == 466747392)
                a += n+8
                compact = b"".join(mapped[a+3072*i:a+3072*(i+1)] for i in chosen)
                require(len(compact) == len(chosen)*3072)
                expanded = []
                for r in rows:
                    seq = r["question" if role=="train" else "prompt"] if name.startswith("model") else chosen
                    for i in seq:
                        offset = index[i] if name.startswith("model") else chosen.index(i)
                        stream.seek(a+i*3072)
                        require(stream.read(3072) == compact[offset*3072:(offset+1)*3072])
                    expanded.append(len(seq))
                report[name] = dict(n=len(chosen), bytes=len(compact), checked=sum(expanded),
                                    sha256=hashlib.sha256(compact).hexdigest())
    report["total_estimate_including_header"] = 3554214621-2*466747392+3072*(len(ids)+4)
    return report

if __name__ == "__main__":
    root = Path(sys.argv[1])
    info = {role:inspect(root,role) for role in ("train","validation","test")}
    out = dict(purpose="offline row lookup, bytewise compare, no forward pass",roles=info,time=time.time_ns(),
               ceiling=2620719837+3072*(1625+4),overhead=768*1024**2,protocol="728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51")
    with (root/"evidence/row-plan.json").open("x") as f:
        json.dump(out,f,indent=2)
    print({r: (p["total_estimate_including_header"],p["model.embed_tokens.weight"]["checked"]) for r,p in info.items()})
