"""Negative tests on pinned pilot inputs, without any score or device execution."""
import ast
import hashlib
import json
import runpy
import sys
import tempfile
from pathlib import Path

source, root = map(Path, sys.argv[1:])
for name in ("prepare.py", "tokens.py", "kernel.py", "launch.py", "check_rows.py", "coverage.py", "score.py"):
    ast.parse((source / name).read_text(encoding="utf-8"))
kernel = runpy.run_path(str(source / "kernel.py"))
scorer = runpy.run_path(str(source / "score.py"))
checks = []
def reject(name, fn):
    try:
        fn()
    except (ValueError, KeyError):
        checks.append(name)
        return
    raise ValueError("accepted invalid " + name)

# Validate direct lookup against an independent second count. No labels or embeddings.
rows = root / "vault/tokens-a/extract.json"
pin = "20b2221a4e2775f8c83e0944423f44f9bd22e0262b6995fcf38dfee2ac58d5f3"
raw = rows.read_bytes()
if hashlib.sha256(raw).hexdigest() != pin:
    raise ValueError("source")
data = json.loads(raw)
seen = {}
for case in data:
    for suffix in case["aligned"]:
        for key in suffix:
            seen.setdefault(key,set()).add(case["hash"])
keys = sorted(k for k,v in seen.items() if len(v)>=2)
coverage = json.loads((root/"evidence/key-coverage.json").read_bytes())
if len(keys)!=1200 or kernel["sha"]("".join(keys).encode())!=coverage["keys_sha256"]:
    raise ValueError("dictionary")
if any(a == b for a,b in zip(keys,keys[1:]+keys[:1])):
    raise ValueError("permutation fixed point")
with tempfile.TemporaryDirectory() as d:
    p = Path(d)/"inputs"
    p.write_bytes(raw[1:])
    reject("truncated input",lambda: scorer["read"](p,pin))
    p.write_bytes(raw.replace(b"[",b"[[",1))
    reject("extra nested input",lambda: scorer["read"](p,pin))
    reject("wrong lock type",lambda: scorer["score"](root,rows,pin))
    p.write_text(json.dumps({"plan":coverage["protocol"],"split":"test"}))
    reject("missing predictions",lambda: scorer["score"](root,p,kernel["sha"](p.read_bytes())))
    reject("duplicate binding",lambda:scorer["unique"]([("hash",data[0]["hash"]),("hash",data[1]["hash"])]))
    reject("malformed output",lambda:scorer["decide"]({"logits":{}}, "memory"))
print(json.dumps(dict(train=len(data),keys=len(keys),derangement=True,syntax=7,negative=checks)))
