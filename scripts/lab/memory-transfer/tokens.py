"""Bind the public pilot's token sequences to its frozen manifest before execution."""
from pathlib import Path
import hashlib
import json
import struct
import sys
import os

os.environ["TOKENIZERS_PARALLELISM"] = "false"
from tokenizers import Tokenizer

PLAN = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51"
SPLIT = "2640ee16cb90ca9e93a1a0fc38b77446b240753338966c78a4313e7938ca487b"


def check(ok):
    if not ok:
        raise ValueError("token alignment contract")


def sha(x):
    return hashlib.sha256(x).hexdigest()


def checked(path, digest):
    data = path.read_bytes()
    check(sha(data) == digest)
    return data


def keys(tokens, end):
    # PLAN commits to both complete model and tokenizer hashes. IDs are in recipient space.
    return [sha(b"MT01/key/1" + bytes.fromhex(PLAN) + struct.pack("<" + "I"*n, *tokens[end-n:end]))
            for n in range(min(end, 3), 0, -1)]


def offsets(encoded):
    # The last token at an end offset wins for byte-split Unicode code points.
    return {end: i for i, (start, end) in enumerate(encoded.offsets) if start < end}


def pack(r, donor, target, train):
    q = r["q"]
    d, t = (tok.encode(q, add_special_tokens=False) for tok in (donor, target))
    check(0 < len(t.ids) <= 192 and 0 < len(d.ids) <= 192)
    check(t.tokens and d.tokens)
    src, dst = offsets(d), offsets(t)
    aligned = [[] for _ in d.ids]
    query = [[] for _ in t.ids]
    for end, index in dst.items():
        query[index] = keys(t.ids, index + 1)
        if end in src:
            aligned[src[end]] = query[index]
    donor_data = dict(hash=r["hash"], prompt=donor.encode(r["prompt"], add_special_tokens=False).ids)
    target_data = dict(hash=r["hash"], prompt=target.encode(r["prompt"], add_special_tokens=False).ids, query=query)
    extraction = None if not train else dict(hash=r["hash"], question=d.ids, aligned=aligned)
    return extraction, donor_data, target_data


def dump(path, obj):
    data = (json.dumps(obj, sort_keys=True, separators=(",", ":")) + "\n").encode()
    with path.open("xb") as file:
        file.write(data)
    return sha(data)


def main(root, recipient, trial):
    ev, vault = root / "evidence", root / "vault"
    p = json.loads(checked(ev / "protocol.json", PLAN))
    counts = json.loads(checked(ev / "arc-a.json", SPLIT))["counts"]
    donor, target = [Tokenizer.from_buffer(checked(path / "tokenizer.json", p[role]["tokenizer"]))
                     for role, path in (("donor", vault / "deepseek"), ("recipient", recipient))]
    report = dict(plan=PLAN, split=SPLIT, code=sha(Path(__file__).read_bytes()), roles={})
    out = vault / trial
    out.mkdir()
    for role, spec in counts.items():
        src = vault / "arc-a" / role
        rows = json.loads(checked(src / "inputs.json", spec["inputs"]))
        train = role == "train"
        data = [pack(r, donor, target, train) for r in rows]
        extract, d, t = map(list, zip(*data))
        files = {}
        if train:
            labels = json.loads(checked(src / "labels.json", spec["labels"]))
            for a, b in zip(t, labels, strict=True):
                check(a["hash"] == b["hash"] and 0 <= b["label"] < 4)
                a["label"] = b["label"]
            files["extract"] = dump(out / "extract.json", extract)
        else:
            check(all(not x for x in extract) and all("label" not in r for r in t + d))
            files["score-donor"] = dump(out / (role + "-donor.json"), d)
        files["fit" if train else "score-target"] = dump(out / (role + "-target.json"), t)
        report["roles"][role] = dict(n=len(rows), files=files,
             max_len=max(len(a["prompt"]) for a in t+d),
             aligned=sum(len(a["aligned"]) for a in extract if a) if train else None,
             matching=sum(sum(map(bool,a["aligned"])) for a in extract if a) if train else None)
    print(dump(ev / (trial + ".json"), report))
    print({k:{f:v for f,v in s.items() if f!="files"} for k,s in report["roles"].items()})


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
