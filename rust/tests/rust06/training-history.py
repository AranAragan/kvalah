"""Verify original MLX training evidence offline. Never re-sign a legacy result."""
import argparse
import hashlib
import json
import math
import struct
import subprocess
import zipfile
from pathlib import Path


def check(test, message):
    if not test:
        raise ValueError(message)


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def tensors(raw):
    size = struct.unpack_from("<Q", raw)[0]
    head = json.loads(raw[8:8 + size])
    payload = raw[8 + size:]
    keep = {}
    for name, field in head.items():
        if name == "__metadata__":
            continue
        a, b = field["data_offsets"]
        check(field["dtype"] == "F32" and 0 <= a <= b <= len(payload)
              and b-a == 4*math.prod(field["shape"]), "tensor shape, dtype or range")
        data = payload[a:b]
        check(all(math.isfinite(x) for (x,) in struct.iter_unpack("<f", data)), "nonfinite original tensor")
        keep[name] = (field, data)
    return keep


def frozen(t):
    header, data = {}, bytearray()
    for key, (field, values) in sorted(t.items()):
        if key.endswith(".A"):
            header[key] = {**field, "data_offsets": [len(data), len(data)+len(values)]}
            data.extend(values)
    encoded = json.dumps(header, separators=(",", ":")).encode()
    encoded += b" "*(-len(encoded) % 8)
    return sha(struct.pack("<Q", len(encoded)) + encoded + data)


def verify(args):
    check(file_hash(args.archive) == args.expected, "archive differs from pinned SHA-256")
    with zipfile.ZipFile(args.archive) as archive:
        def load(name):
            return json.loads(archive.read(name))
        members = {}
        for line in archive.read("SHA256SUMS.txt").decode("utf-8-sig").splitlines():
            digest, name = line.split("  ", 1)
            check(name not in members and sha(archive.read(name)) == digest, "invalid archive manifest member")
            members[name] = digest
        check(len(set(archive.namelist())) == len(archive.namelist()) and set(members) == set(archive.namelist())-{"SHA256SUMS.txt"},
              "incomplete archive manifest")
        keys = load("signed/public-keys.json")
        rows = load("rounds.json")
        head = load("checkpoint-lineage.json")["initial_sha256"]
        plan = load("results.json")["contract"]["train_plans"]
        def checkpoint(n, digest):
            raw = archive.read(f"checkpoints/v{n:02d}-{digest[:12]}.safetensors")
            check(sha(raw) == digest, "checkpoint digest differs")
            return tensors(raw)
        parent = checkpoint(1, head)
        frozen_digest = frozen(parent)
        summaries = []
        cursor = None
        for item, scheduled in zip(rows, plan, strict=True):
            n = item["round"]
            prefix = f"signed/round-{n:02d}-attempt-01"
            envelope = load(prefix+".assignment.envelope.json")
            receipt = load(prefix+".coordinator-receipt.json")
            signed_name = prefix+".worker-receipt.json"
            worker_receipt = load(signed_name) if signed_name in members else None
            check(item["parent_sha256"] == head and receipt["parent"] == head and receipt["checkpoint"] == item["checkpoint_sha256"], "broken checkpoint lineage")
            check(len(item["leases"]) == 1 and item["leases"][0]["result"] == receipt, "stored result changed")
            update = archive.read(f"updates/round-{n:02d}.safetensors")
            check(sha(update) == receipt["sha256"] == item["worker_update_sha256"], "worker update SHA-256")
            child = checkpoint(n+1, receipt["checkpoint"])
            delta = tensors(update)
            check(set(child) == set(parent) and all(child[k][1] == parent[k][1] for k in child if k.endswith(".A")),
                  "frozen A changed")
            check(frozen(child) == frozen_digest and all(child[k][1] == delta[k][1] for k in child if k.endswith(".B")), "single-worker FedAvg")
            check(receipt["tokens"] == scheduled["target_tokens"] and receipt["train_sha256"] == scheduled["train_sha256"], "historical Train shard mismatch")
            check(cursor is None or cursor == item["source_accepted_cursor"], "Train cursor discontinuity")
            cursor = item["accepted_cursor"]
            check(cursor == scheduled["next_cursor"], "accepted cursor differs")
            job = {"op":"training_archive", "assignment":json.dumps(envelope), "authority":keys["coordinator"], "device":receipt["device"],
                   "parent":head, "shard":scheduled["train_sha256"], "result":sha(update), "tokens":receipt["tokens"],
                   "worker_key":keys["worker"], "receipt":worker_receipt}
            answer = json.loads(subprocess.run([str(args.binary.resolve())], input=json.dumps(job).encode()+b"\n",
                                  capture_output=True, timeout=15, check=True).stdout)
            check(answer["status"] == "PASS", f"Rust assignment/receipt rejected: {answer}")
            summaries.append({"round":n,"parent":head,"checkpoint":receipt["checkpoint"],"worker_update":sha(update),
                              "tokens":receipt["tokens"],"cursor":cursor,"assignment_sha256":answer["assignment_sha256"],
                              "worker_receipt_sha256":answer["receipt_sha256"],"coordinator_result_matches":True,
                              "frozen_a":frozen_digest,"finite":True,"historical_validation_nll":item["validation"]["nll"]})
            parent, head = child, receipt["checkpoint"]
    check(file_hash(args.archive) == args.expected, "archive identity changed during reading")
    return {"source":args.source, "archive_sha256":args.expected, "manifest_members":len(members),"initial":summaries[0]["parent"],
            "head":head,"rounds":summaries,"frozen_a":frozen_digest,"scope":"offline original archive; no physical execution",
            "coordinator_assignments_verified":len(summaries),"worker_training_receipts_verified":sum(r["worker_receipt_sha256"] is not None for r in summaries)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ("archive","binary","output"):
        parser.add_argument(field,type=Path)
    parser.add_argument("--expected",required=True)
    parser.add_argument("--source",required=True)
    args = parser.parse_args()
    result = verify(args)
    args.output.write_text(json.dumps(result,indent=2)+"\n",encoding="utf8")
    print("Verified",result["coordinator_assignments_verified"],"assignments and",result["worker_training_receipts_verified"],"original Worker training signatures")
