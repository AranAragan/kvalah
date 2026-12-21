"""Prepare the locked ARC-Easy pilot without exposing any text to a node."""
from __future__ import annotations

import collections
import hashlib
import json
import os
import re
import sys
from pathlib import Path

os.environ["TOKENIZERS_PARALLELISM"] = "false"
from tokenizers import Tokenizer

PROTOCOL = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51"
NATIVE_READER = "ffe044f49e846c9b5336e106e6bd40aef09a2e2bc4c8685561844dce74361023"


def sha(data):
    return hashlib.sha256(data).hexdigest()


def check(condition, reason):
    if not condition:
        raise ValueError(reason)


def read_checked(path, digest):
    data = path.read_bytes()
    check(sha(data) == digest, "untrusted input " + path.name)
    return data


def canonical(obj):
    return (json.dumps(obj, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n").encode()


def write(path, data):
    with path.open("xb") as out:
        out.write(data)
    return sha(data)


def normalized(text):
    return " ".join(re.findall(r"\w+", text.casefold()))


def cluster(rows):
    parent = list(range(len(rows)))
    ids, texts, index, grams = {}, {}, collections.defaultdict(list), []

    def root(i):
        while i != parent[i]:
            parent[i] = parent[parent[i]]
            i = parent[i]
        return i

    def join(i, j):
        i, j = root(i), root(j)
        parent[max(i, j)] = min(i, j)

    for i, row in enumerate(rows):
        text = normalized(row["q"])
        join(i, ids.setdefault(row["hash"], i))
        join(i, texts.setdefault(text, i))
        g = frozenset(text[k:k + 5] for k in range(len(text) - 4))
        grams.append(g)
        if not g:
            continue
        counts = collections.Counter()
        for token in g:
            counts.update(index[token])
            index[token].append(i)
        for j, n in counts.items():
            if 5 * n >= 4 * (len(g) + len(grams[j]) - n):
                join(i, j)
    return [root(i) for i in range(len(rows))]


def prepare(root, target, name):
    check(re.fullmatch(r"arc-[a-z0-9]{1,12}", name), "invalid run")
    ev = root / "evidence"
    protocol = json.loads(read_checked(ev / "protocol.json", PROTOCOL))
    meta = json.loads(read_checked(ev / "arc-metadata.json", protocol["corpus"]["files_sha256"]))
    check(meta["revision"] == protocol["corpus"]["revision"], "dataset revision")
    native = root / "tools" / "parquet"
    read_checked(native / "_duckdb.cp312-win_amd64.pyd", NATIVE_READER)
    sys.path.insert(0, str(native))
    import _duckdb as db
    check(db.__version__ == "1.4.4", "parquet reader version")
    vault = root / "vault"
    tokenizers = [
        Tokenizer.from_buffer(read_checked(path / "tokenizer.json", protocol[role]["tokenizer"]))
        for path, role in [(vault / "deepseek", "donor"), (target, "recipient")]
    ]
    for tokenizer in tokenizers:
        check([tokenizer.encode(" " + x, add_special_tokens=False).ids for x in "ABCD"]
              == [[362], [425], [356], [422]], "scoring labels")
    conn = db.connect(":memory:", config={"allow_unsigned_extensions": False,
                      "autoinstall_known_extensions": False, "autoload_known_extensions": False, "threads": 1})
    rows, counts = [], {}
    for role, n in zip(("train", "validation", "test"), protocol["corpus"]["original"], strict=True):
        file = role + "-00000-of-00001.parquet"
        path = vault / "arc" / file
        info, = [f for f in meta["files"] if f["name"] == "ARC-Easy/" + file]
        read_checked(path, info["lfs"])
        records = conn.execute('SELECT id, question, choices, answerKey FROM read_parquet(?)',
                               [str(path)]).fetchall()
        check(len(records) == n, "input cardinality")
        counts[role] = dict(raw=n, invalid=0, length=0, duplicate=0)
        for uid, question, choices, answer in records:
            texts, labels = choices["text"], choices["label"]
            if not (uid and normalized(question) and len(texts) == len(labels) == 4
                    and len(set(labels)) == 4 and answer in labels and all(t.strip() for t in texts)
                    and len({t.strip().casefold() for t in texts}) == 4):
                counts[role]["invalid"] += 1
                continue
            prompt = protocol["procedure"]["prompt"].replace("\\n", "\n").format(q=question, **dict(zip("abcd", texts)))
            if max(len(t.encode(prompt, add_special_tokens=False).ids) for t in tokenizers) > 192:
                counts[role]["length"] += 1
                continue
            rows.append(dict(hash=sha(("mt01|" + uid).encode()), role=role, q=question,
                             prompt=prompt, label=labels.index(answer)))
    conn.close()
    rows.sort(key=lambda r: (("test", "validation", "train").index(r["role"]), r["hash"]))
    components = cluster(rows)
    splits = {role: [] for role in counts}
    for i, (row, component) in enumerate(zip(rows, components, strict=True)):
        if i == component:
            splits[row["role"]].append(row)
        else:
            counts[row["role"]]["duplicate"] += 1
    output = vault / name
    output.mkdir()
    for role, split in splits.items():
        cap = protocol["corpus"]["pilot"][role]
        check(len(split) >= cap, "insufficient data")
        path = output / role
        path.mkdir()
        data = split[:cap]
        inputs = [dict(hash=d["hash"], prompt=d["prompt"], q=d["q"]) for d in data]
        answers = [dict(hash=d["hash"], label=d["label"]) for d in data]
        counts[role].update(eligible=len(split), kept=cap,
                            inputs=write(path / "inputs.json", canonical(inputs)),
                            labels=write(path / "labels.json", canonical(answers)),
                            ids=sha(canonical([d["hash"] for d in data])))
    check(len({d["hash"] for split in splits.values() for d in split}) == sum(map(len, splits.values())),
          "group persisted across splits")
    report = dict(protocol=PROTOCOL, counts=counts, components=len(set(components)),
                  source=meta["revision"], code=sha(Path(__file__).read_bytes()))
    print(write(ev / (name + ".json"), canonical(report)))
    print({role: {k: v for k, v in c.items() if isinstance(v, int)} for role, c in counts.items()})


if __name__ == "__main__":
    prepare(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
