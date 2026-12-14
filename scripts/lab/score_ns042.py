"""Independent measurement for the paired, synthetic 04.2 NS benchmark.

Run only against a locally built Rust ns_verify example and a public evaluation
report. Does not read device profiles. The held-out labels are never submitted
as neural predictions. The symbolic part rejects a wrong operation or argument.
"""
import argparse
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "compute/python/kvalah_compute"))
import cohort_data
import cohort_ns

# Match the concatenation order in the embedded stage.
cohort_ns.benchmark = cohort_data.benchmark

DATA = "07fbfc91a68f730699c8d9d07f671383679e46470d1f825280ee38d76d33e353"
TARGETS = "22c80a52acc0fab680cd48e97ef948c2a0ef24eb2eff043e63cd231d3ccfe2a2"
CODES = {"A": [32, 151645], "B": [33, 151645], "C": [34, 151645], "X": [55, 151645]}
OPERATIONS = {"A": ("Owner", "P"), "B": ("Owner", "R"),
              "C": ("DependencyOwner", "P"), "X": ("DependencyOwner", "R")}
FACT = re.compile(r"([A-Z]) (needs|owner) ([A-Z])\. ")
DEPENDENCY = re.compile(r"dependency|prerequisite|needs|required by|requires|relies on|used by|needed by")
DIGEST = re.compile(r"[0-9a-f]{64}")


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=True).encode()


def oracle(text):
    """Parse actual rendered facts and question, ignoring generator metadata."""
    triples, edges, teams = [], {}, {}
    tail = text
    while match := FACT.match(tail):
        u, rel, v = match.groups()
        if rel == "needs":
            check(u not in edges, "ambiguous prerequisite")
            edges[u] = v
            rel = "depends"
        else:
            check(v in ("A", "B", "C"), "bad team")
            teams.setdefault(u, set()).add(v)
        triples.append([u, rel, v])
        tail = tail[match.end():]
    check(set(edges) == {"P", "R"} and len(set(edges.values())) == 2, "wrong topology")
    roots = re.findall(r"\b[PR]\b", tail)
    check(len(roots) == 1, "question without a unique argument")
    root = roots[0]
    join = bool(DEPENDENCY.search(tail))
    intent = ({"P": "C", "R": "X"} if join else {"P": "A", "R": "B"})[root]
    subject = edges[root] if join else root
    matches = teams.get(subject, set())
    label = next(iter(matches)) if len(matches) == 1 else "X"
    claim = {"Team": label} if label != "X" else ("Contradiction" if matches else "Unknown")
    premise_ids = [str(i) for i, (u, rel, _) in enumerate(triples)
                   if (rel == "owner" and u == subject) or (join and rel == "depends" and u == root)]
    return dict(facts=triples, intent=intent, answer=label, claim=claim, required=premise_ids)


def pairs():
    rows = cohort_ns.ns_benchmark()
    check(len(rows) == 2016 and sha256(compact(rows)).hexdigest() == DATA, "unrecognized NS prompts")
    result, graphs = {}, set()
    for pos, (split, family, prompt, code) in enumerate(rows[:1904]):
        header, text = prompt.split("One letter. ")
        field = "direct" if header.startswith("Reply ") else "intent"
        check(family.startswith(field + "/"), "prompt type mismatch")
        pair = sha256(text.encode()).hexdigest()
        if pair not in result:
            parsed = oracle(text)
            key = tuple(sorted(tuple(x) for x in parsed["facts"]))
            check(key not in graphs, "repeated graph across tasks")
            graphs.add(key)
            result[pair] = dict(pair=pair, split=split, text=text, **parsed)
        case = result[pair]
        check(case["split"] == split and field+"_row" not in case, "pair split or duplicate")
        check(code == case["intent" if field == "intent" else "answer"], "generator disagrees with oracle")
        case[field+"_row"] = pos
    check(Counter(x["split"] for x in result.values()) == dict(train=576, valid=120, test=256),
          "unexpected denominators")
    check(all("direct_row" in x and "intent_row" in x for x in result.values()), "unpaired rows")
    return list(result.values())


def evaluation(report):
    check(report["dataset"] == DATA and report["evaluator"] == "equal-length-fp16-v1",
          "wrong dataset or evaluator")
    check(sha256(compact(report["targets"])).hexdigest() == TARGETS, "target tokens changed")
    check(DIGEST.fullmatch(report["contract"]), "missing contract")
    runs = report["runs"]
    check(1 <= len(runs) <= 3 and len({r["child"] for r in runs}) == len(runs)
          and len({r["seed"] for r in runs}) == len(runs), "missing or repeated adapters")
    outputs = [report["base"]]
    for r in runs:
        check(type(r["seed"]) is int and r["seed"] in (39017, 39018, 39019)
              and DIGEST.fullmatch(r["child"]), "unrecognized adapter")
        check(r["exact_reload"] is True and r["generated"] == r["reloaded"], "reload mismatch")
        outputs.append(r["generated"])
    for seqs in outputs:
        check(len(seqs) == 864 and all(isinstance(s, list) and 1 <= len(s) <= 4
              and all(type(t) is int and 0 <= t < 151936 for t in s) and 151645 not in s[:-1]
              for s in seqs), "incomplete or invalid generation")
    return outputs


def predict(case, output, field):
    idx = case[field+"_row"] - 1152
    check(240 <= idx < 752, "wrong test index")
    return next((code for code, tokens in CODES.items() if output[idx] == tokens), None)


def verify(cases, verifier, outputs):
    requests = []
    for case in cases:
        req = {key: case[key] for key in ("pair", "facts", "intent")}
        req["proposals"] = ([predict(case, x, "intent") for x in outputs]
                            if case["split"] == "test" else [])
        requests.append(compact(req) + b"\n")
    process = subprocess.run([str(verifier.resolve(strict=True))], input=b"".join(requests),
                             stdout=subprocess.PIPE, timeout=60, check=True)
    records = [json.loads(line) for line in process.stdout.splitlines()]
    check(len(records) == len(cases), "incomplete verifier output")
    for case, record in zip(cases, records):
        check(all(case[k] == record[k] for k in ("pair", "answer", "intent")), "incorrect QA proof")
        proof = record["proof"]
        op, arg = OPERATIONS[case["intent"]]
        check(proof["schema"] == 2 and proof["rule"] == {op: arg} and proof["claim"] == case["claim"]
              and DIGEST.fullmatch(proof["snapshot"]) and proof["paths"] == {}, "wrong rule or conclusion")
        check(set(proof["support"]) == set(case["required"]), "wrong support cut")
        # Validate provenance even for answers with a single premise. For an
        # absent owner the empty cut is bound to the complete manifest digest.
        rows = [dict(entity=u, relation={r.capitalize(): v}) for u, r, v in case["facts"]]
        scope = "synthetic-ns-042"
        digest = sha256(compact(["ns/2", scope, case["pair"], 1, rows])).hexdigest()
        grant = dict(scope=scope, source=case["pair"], revision=1, digest=digest)
        seal = sha256(compact(["ns/2", "CompleteManifest", [grant], []])).hexdigest()
        check(proof["snapshot"] == seal, "wrong snapshot")
        for idx, premise in proof["support"].items():
            check(premise == dict(grant=grant, ordinal=int(idx), row=rows[int(idx)]), "wrong premise")
        accepted = []
        if case["split"] == "test":
            accepted = [case["answer"] if predict(case, x, "intent") == case["intent"] else None
                        for x in outputs]
        check(accepted == record["accepted"], "unbound model answer")
        case.update(proof=proof, accepted=accepted)
    return b"".join(compact(case)+b"\n" for case in cases)


def metrics(test, outputs, report, i):
    seqs = outputs[i]
    counts = Counter({k: 0 for k in ("direct", "direct_format", "intent_format", "operation",
                                      "argument", "typed", "verified", "rejected",
                                      "corrected", "lost_to_rejection")})
    by_kind = {}
    for case in test:
        direct = predict(case, seqs, "direct")
        proposal = predict(case, seqs, "intent")
        pred_op, pred_arg = OPERATIONS.get(proposal, (None, None))
        true_op, true_arg = OPERATIONS[case["intent"]]
        ok = direct == case["answer"]
        via_graph = case["accepted"][i]
        verified = via_graph == case["answer"]
        counts.update(direct=ok, direct_format=direct is not None, intent_format=proposal is not None,
                      operation=pred_op == true_op, argument=pred_arg == true_arg,
                      typed=proposal == case["intent"], verified=verified, rejected=via_graph is None,
                      corrected=verified and not ok, lost_to_rejection=ok and not verified)
        kind = "known" if isinstance(case["claim"], dict) else case["claim"]
        group = by_kind.setdefault(kind, Counter())
        group.update(n=1, direct=ok, verified=verified)
    check(counts["verified"] == counts["typed"] == len(test)-counts["rejected"], "routing inconsistency")
    counts.update(control=sum(x == y for x, y in zip(seqs[752:], report["targets"][752:])))
    run = dict(seed=None, child=None) if i == 0 else report["runs"][i-1]
    return dict(seed=run["seed"], child=run["child"], **counts, by_kind=by_kind)


def training_rows(cases):
    """Emit only checked train pairs. Never recycle test/model outputs."""
    records = [None] * 1152
    expected = cohort_ns.ns_benchmark()[:1152]
    for case in cases:
        if case["split"] != "train":
            continue
        proof = case["proof"]
        binding = proof["rule"]
        claim = proof["claim"]
        intent = next(code for code, (op, arg) in OPERATIONS.items() if binding == {op: arg})
        answer = claim["Team"] if isinstance(claim, dict) else "X"
        for field, label in (("direct", answer), ("intent", intent)):
            pos = case[field+"_row"]
            check(0 <= pos < len(records) and records[pos] is None, "train boundary")
            row = [*expected[pos][:3], label]
            check(row == expected[pos] and row[2].endswith(case["text"]), "training proof mismatch")
            records[pos] = row
    check(records == expected, "incomplete training corpus")
    return b"".join(compact(row)+b"\n" for row in records)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--verifier", type=Path, required=True, help="locally built ns_verify executable")
    parser.add_argument("--proofs", required=True, type=Path, help="new NDJSON evidence file")
    parser.add_argument("--evaluation", type=Path)
    parser.add_argument("--training-data", type=Path, help="new NDJSON file of proven train rows only")
    args = parser.parse_args()
    cases = pairs()
    outputs = []
    if args.evaluation:
        raw = args.evaluation.read_bytes()
        report = json.loads(raw.decode("utf-8-sig"))
        outputs = evaluation(report)
    bundle = verify(cases, args.verifier, outputs)
    training = training_rows(cases)
    test = [case for case in cases if case["split"] == "test"]
    summary = dict(schema="ns042-paired-v1", dataset=DATA, proofs_sha256=sha256(bundle).hexdigest(),
                   verifier_sha256=sha256(args.verifier.read_bytes()).hexdigest(),
                   verified_graphs=Counter(x["split"] for x in cases),
                   train_questions=1152, test_questions=512, test_pairs=len(test), controls=112,
                   evaluation=None,
                   scope="Synthetic one-hop graph QA and four fixed typed choices. No free-form explanation.")
    if args.training_data:
        with args.training_data.open("xb") as file:
            file.write(training)
        summary["train_sha256"] = sha256(training).hexdigest()
    if outputs:
        summary["evaluation"] = dict(sha256=sha256(raw).hexdigest(), contract=report["contract"],
            modes="A and C = direct. B and D = verified after exact intent acceptance. Counts per 256 graphs.",
            base=metrics(test, outputs, report, 0),
            sft=[metrics(test, outputs, report, i) for i in range(1, len(outputs))])
    with args.proofs.open("xb") as file:
        file.write(bundle)
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
