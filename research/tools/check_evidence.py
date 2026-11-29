"""Validate the review bundle; does not replay training or authenticate old signatures."""
from pathlib import Path
import hashlib, json, csv, math

ROOT = Path(__file__).resolve().parents[1]

def require(condition, message):
    if not condition:
        raise ValueError(message)

for line in (ROOT / "SHA256SUMS").read_text(encoding="utf-8").splitlines():
    expected, name = line.split("  ", 1)
    path = (ROOT / name).resolve()
    require(path.is_relative_to(ROOT), "Unsafe path")
    require(hashlib.sha256(path.read_bytes()).hexdigest() == expected, name)

def read(name):
    return json.loads((ROOT / "experiments" / name).read_text(encoding="utf-8"))

a = read("R60/audit-summary.json")
require(len(a["pilot"]["summary"]) == 10, "Pilot round count")
require(len(a["research"]["summary"]) == 50, "Research round count")
require(sum(r["supervised_tokens"] for r in a["research"]["summary"]) == 172536, "Research token count")
require(len({r["frozen_a_hash"] for stage in ("pilot","research") for r in a[stage]["summary"]}) == 1, "Frozen A metadata")
with (ROOT / "experiments/R60/quality.csv").open(newline="", encoding="utf-8") as f:
    for row in csv.DictReader(f):
        nll = float(row["nll"])
        require(math.isclose(nll, float(row["nll_sum"])/int(row["tokens"]), abs_tol=1e-8), "NLL")
        require(math.isclose(math.exp(nll), float(row["perplexity"]), abs_tol=1e-8), "Perplexity")
        require(math.isclose(float(row["token_accuracy"]), int(row["correct"])/int(row["tokens"]), abs_tol=1e-8), "Accuracy")

d = read("Fusion-03/audit-input.redacted.json")
t = read("Fusion-03/tensor-report.redacted.json")
schema = {x["name"] for x in json.loads(d["expert"][0]["spec"])["tensors"]}
ck = sorted(d["checkpoints"], key=lambda c: c["version"])
require(len(ck)==6 and len(d["leases"])==10 and len(t["rounds"])==5, "Fusion counts")
require(t["pass"] and not t["errors"], "Reported audit result")
hashes = {c["hash"] for c in ck}
total = 0
for r in t["rounds"]:
    n = r["round"]
    require(ck[n]["parent"] == ck[n-1]["hash"] and ck[n]["hash"] == r["checkpoint"], "Checkpoint lineage")
    masks = []
    per_hash = {}
    for l in (l for l in d["leases"] if l["round"] == n):
        m = json.loads(l["manifest"])["manifest"]
        u = json.loads(l["result"])
        require(l["state"] == "committed", "Lease state")
        require(m["expected_tokens"] == u["tokens"], "Token count")
        require(m["parent"] == u["parent"] == ck[n-1]["hash"], "Parent")
        require(u["checkpoint"] == ck[n]["hash"], "Result checkpoint")
        require(set(m["parameter_mask"]) == set(u["parameter_mask"]), "Mask")
        masks.append(set(u["parameter_mask"]))
        per_hash[u["sha256"]] = set(u["parameter_mask"])
        hashes.add(u["sha256"])
        total += u["tokens"]
    require(len(masks)==2 and not masks[0]&masks[1] and masks[0]|masks[1]==schema, "Mask coverage")
    require(r["all_tensors_match"] and r["all_tensors_covered"] and {x["name"] for x in r["tensors"]}==schema, "Reported tensor coverage")
    for x in r["tensors"]:
        require(x["matches_expected_bytes"] and x["max_abs_error"]==0 and x["name"] in per_hash[x["source_update"]], "Reported tensor comparison")
    v = next(v for v in d["validation"] if v["version"]==ck[n]["version"])
    require(json.loads(v["metrics"])==r["validation"] and v["passed"]==0, "Validation record")
require(total==3791 and len(hashes)==16 and hashes==set(t["verified_files"]), "Fusion totals and reported file hashes")
print("PASS: bundle SHA-256, R60 counts/metrics and Fusion-03 metadata consistency")
print("Historical tensor bytes not included; reported replay results only.")
