"""Count actual aligned keys, without accessing official held-out labels."""
import collections
from pathlib import Path
import hashlib
import json
import sys

root = Path(sys.argv[1])
def trusted(p, pin):
    data = p.read_bytes()
    if hashlib.sha256(data).hexdigest() != pin:
        raise ValueError("pin")
    return json.loads(data)

files = trusted(root / "evidence/tokens-a.json", "c84b6fc1f1d5a18fea0c01e3402ef2228abea88652812f7785ab7e59fff0e49c")
roles = files["roles"]
def rows(name, role, kind):
    return trusted(root / "vault/tokens-a" / (name + ".json"), roles[role]["files"][kind])

support = collections.Counter()
for item in rows("extract", "train", "extract"):
    support.update({k for group in item["aligned"] for k in group})
keys = sorted(k for k in support if support[k] >= 2)
index = set(keys)
out = dict(protocol=files["plan"], train_keys=len(keys), raw_fp16=len(keys)*3072,
           keys_sha256=hashlib.sha256("".join(keys).encode()).hexdigest(), roles={})
for role in ("train", "validation", "test"):
    matches = collections.Counter()
    without, tokens, needed = 0, 0, set()
    for item in rows(role+"-target", role, "fit" if role == "train" else "score-target"):
        found = 0
        for g in item["query"]:
            tokens += 1
            for i, key in enumerate(g):
                if key in index:
                    matches[len(g)-i] += 1
                    needed.add(key)
                    found += 1
                    break
        without += int(not found)
    out["roles"][role] = dict(tokens=tokens, hits=sum(matches.values()), by_n=dict(matches),
                              no_match=without, distinct_keys=len(needed))
with (root / "evidence/key-coverage.json").open("x") as file:
    json.dump(out, file, indent=2)
print(out)
