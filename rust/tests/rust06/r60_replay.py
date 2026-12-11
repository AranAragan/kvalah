"""Reconstruct committed R60 checkpoints from a read-only historical export."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import zipfile


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def sha_file(path):
    with path.open("rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def load(archive, name):
    return json.loads(archive.read(name))


def cas_json(archive, digest):
    blob = archive.read(f"cas/{digest}")
    require(sha(blob) == digest, "historical JSON artifact digest mismatch")
    return json.loads(blob)


def dataset(archive, manifest):
    sets = {}
    for split in ("train", "validation", "test"):
        rows = []
        for spec in manifest["shards"][split]:
            shard = cas_json(archive, spec["sha256"])
            require(shard["split"] == split and len(shard["rows"]) == spec["rows"], "dataset shard metadata differs")
            rows.extend(shard["rows"])
        require(len(rows) == manifest["split_counts"][split], "dataset split row count differs")
        count = sum(target_tokens(row, manifest["max_length"]) for row in rows)
        require(count == manifest["tokens_by_split"][split]["supervised"], "dataset split target count differs")
        sets[split] = rows
    groups = {split: {row["group_digest"] for row in rows} for split, rows in sets.items()}
    require(not (groups["train"] & groups["validation"] or groups["train"] & groups["test"] or groups["validation"] & groups["test"]),
            "a dialogue group crosses dataset splits")
    return sets


def target_tokens(row, context):
    mask = row["target_mask"]
    require(2 <= len(mask) == len(row["input_ids"]) <= context and not mask[0]
            and all(type(value) in (bool, int) and value in (0, 1) for value in mask), "invalid historical target mask")
    count = sum(mask[1:])
    require(count > 0, "historical assignment has an empty target mask")
    return count


def planned(train, config):
    widths = [(step * config["batch_size"] * config["grad_accum"]) for step in (
        config.get("slot_steps") or [config["local_steps"]] * config["quorum"]["target"])]
    row_offset = (config.get("initial_checkpoint") or {}).get("row_offset", 0)
    required = config["rounds"] * sum(widths)
    rows = []
    epoch, skip = divmod(row_offset, len(train))
    while len(rows) < required:
        order = sorted(train, key=lambda row: sha(f"{config['seed']}|{epoch}|{row['id']}".encode("utf-8")))
        for row in order[skip:skip + required - len(rows)]:
            rows.append({"id": row["id"], "epoch": epoch, "input_ids": row["input_ids"], "target_mask": row["target_mask"]})
        epoch += 1
        skip = 0
    return row_offset, widths, rows


def output_tensors(data):
    size = int.from_bytes(data[:8], "little")
    entries = json.loads(data[8:8+size])
    return {name: (fields["dtype"], fields["shape"], data[8+size+fields["data_offsets"][0]:8+size+fields["data_offsets"][1]])
            for name, fields in entries.items() if name != "__metadata__"}


def frozen_and_b(reference, candidate):
    a, b = output_tensors(reference), output_tensors(candidate)
    require(a.keys() == b.keys(), "checkpoint tensor names differ")
    require(all(a[key][:2] == b[key][:2] for key in a), "checkpoint tensor schema differs")
    frozen = sum(key.endswith(".A") and a[key][2] == b[key][2] for key in a)
    trainable = sum(key.endswith(".B") and a[key][2] == b[key][2] for key in a)
    require(frozen == trainable == 52, "historical FFA tensor bytes differ")
    return frozen, trainable


def peft(archive, name, checkpoint):
    # The PEFT export renames the A/B tensors and retains their raw F32 bytes.
    original = output_tensors(checkpoint)
    published = output_tensors(archive.read(f"{name}/peft/adapter_model.safetensors"))
    prefix = "base_model.model.model.language_model."
    mapped = {f"{prefix}{key[:-2]}.lora_{key[-1]}.weight": tensor for key, tensor in original.items()}
    require(published == mapped, "PEFT export differs from the final reconstructed adapter")
    return len(published)


def materialize(archive, digest, directory, alias):
    path = directory / alias
    with archive.open(f"cas/{digest}") as src, path.open("wb") as dst:
        shutil.copyfileobj(src, dst, 1024 * 1024)
    return {"path": str(path), "sha256": digest}


def lane(archive, name, expect_rounds, binary, workspace):
    read = lambda leaf: load(archive, f"{name}/{leaf}.json")
    snapshot = read("snapshot")
    config = snapshot["config"]
    manifest = read("dataset-manifest")
    splits = dataset(archive, manifest)
    row_offset, widths, order = planned(splits["train"], config)
    checkpoints = {r["round_idx"]: r for r in read("checkpoints")}
    updates = {r["update_id"]: r for r in read("updates")}
    tasks = {r["task_id"]: r for r in read("tasks")}
    assignments = {r["id"]: r for r in read("assignments")}
    history = read("rounds")
    committed = [row for row in history if row["state"] == "COMMITTED"]
    require(len(committed) == expect_rounds == config["rounds"], "wrong number of committed historical rounds")
    require(sorted(checkpoints) == list(range(expect_rounds+1)), "missing historical checkpoint")
    parent = snapshot["initial_hash"]
    require(parent == checkpoints[0]["hash"], "wrong historical initial checkpoint")
    parent_artifact = materialize(archive, parent, workspace, "parent.safetensors")
    results = []
    for index, round in enumerate(sorted(committed, key=lambda row: row["idx"])):
        require(round["idx"] == index and round["parent_hash"] == parent, "historical parent continuity differs")
        record = checkpoints[index+1]
        require(record["hash"] == round["checkpoint_hash"], "historical output record differs")
        lineage = record["lineage"]
        expected_slots = [value for value in assignments.values() if value["round_idx"] == index and value["round_attempt"] == round["attempt"]]
        require(len(expected_slots) == len(widths), "committed round lacks a complete historical slot map")
        actual_assignments = {}
        for assignment in expected_slots:
            slot = assignment["slot"]
            begin = index * sum(widths) + sum(widths[:slot])
            selected = order[begin:begin+widths[slot]]
            expected = {"assignment_kind":"sft_rows", "dataset_id":config["dataset_id"], "round":index, "slot":slot,
                        "rows":selected}
            require(sha(canonical(expected)) == assignment["rows_sha"], "historical Train shard identity differs")
            require(cas_json(archive, assignment["rows_sha"]) == expected, "historical Train shard bytes differ")
            require([r["id"] for r in selected] == assignment["row_ids"], "historical Train row order differs")
            require(sha(canonical([r["target_mask"] for r in selected])) == assignment["mask_checksum"], "historical target mask digest differs")
            tokens = sum(target_tokens(r, config["max_length"]) for r in selected)
            require(tokens == assignment["expected_tokens"], "historical supervised token weight differs")
            actual_assignments[slot] = {"sha256":assignment["rows_sha"], "tokens":tokens, "begin":row_offset+begin, "rows":len(selected)}
        sources = []
        used_slots = set()
        for number, item in enumerate(sorted(round["accepted"], key=lambda u: u["task_id"])):
            update = updates[item["update_id"]]
            task = tasks[update["task_id"]]
            assignment = assignments[task["assignment_id"]]
            slot = assignment["slot"]
            require(slot not in used_slots and task["task_id"] == item["task_id"] and assignment["round_idx"] == index,
                    "accepted record has a wrong task or slot")
            used_slots.add(slot)
            require(update["state"] == "accepted" and update["payload_sha"] == item["payload_sha"] and
                    update["meta"]["supervised_tokens"] == assignment["expected_tokens"] == item["weight"] and
                    item["weight"] == actual_assignments[slot]["tokens"] and assignment["rows_sha"] == actual_assignments[slot]["sha256"],
                    "accepted update, frozen token weight or assignment does not match lineage")
            sources.append({"id":item["task_id"], "device":item["device"], "tokens":item["weight"],
                            "file":materialize(archive,item["payload_sha"],workspace,f"update-{number}.safetensors")})
        require(len(used_slots) >= config["quorum"]["min"], "historical quorum differs")
        output = workspace / "next.safetensors"
        job = {"op":"compute", "base":parent_artifact, "updates":sources, "output":str(output),
               "round":{"profile":config["profile_id"], "frozen":snapshot["frozen_a_hash"], "round":index+1}}
        start = time.perf_counter()
        run = subprocess.run(binary, input=canonical(job)+b"\n", check=True, capture_output=True, timeout=90)
        elapsed = (time.perf_counter()-start)*1000
        reply = json.loads(run.stdout)
        require(reply["status"] == "PASS", reply.get("message", "historical Rust reducer failed"))
        observation = reply["reduction"]
        require(observation["order"] == lineage["order"] and observation["weights"] == lineage["weights"] and
                observation["total"] == lineage["total_tokens"] and lineage["parent"] == parent and
                lineage["round"] == index and lineage["attempt"] == round["attempt"], "reconstructed reducer lineage differs")
        checkpoint = output.read_bytes()
        original = archive.read(f"cas/{record['hash']}")
        require(checkpoint == original and sha(checkpoint) == record["hash"] == reply["sha256"], "historical checkpoint differs byte-for-byte")
        a, b = frozen_and_b(original, checkpoint)
        results.append({"round":index+1, "attempt":round["attempt"], "parent":parent, "checkpoint":record["hash"],
                        "output_bytes":len(checkpoint), "frozen_a_matched":a, "b_matched":b, "lineage":lineage,
                        "accepted_sha256":[s["file"]["sha256"] for s in sources], "slots":actual_assignments,
                        "planned_cursor_begin":row_offset+index*sum(widths),
                        "planned_cursor_end":row_offset+(index+1)*sum(widths), "replay_ms":elapsed, "reducer":observation["io"]})
        parent = record["hash"]
        parent_artifact["sha256"] = parent
        output.replace(parent_artifact["path"])
    return {"rounds":results, "status":"PASS", "recorded_attempt_states":dict(Counter(r["state"] for r in history)),
            "original_accepted_records":sum(u["state"]=="accepted" for u in updates.values()),
            "final_sha256":parent, "initial_row_offset":row_offset, "final_row_offset":row_offset+len(order),
            "peft_tensors":peft(archive, name, Path(parent_artifact["path"]).read_bytes()),
            "dataset":{"context":manifest["max_length"], "split_counts":manifest["split_counts"],
                       "tokens_by_split":manifest["tokens_by_split"], "split_groups_disjoint":True}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("reducer", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--source", required=True)
    parser.add_argument("--archive-sha256", required=True)
    args = parser.parse_args()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    root = args.output.parent.resolve()
    expected = args.archive_sha256.lower()
    require(sha_file(args.archive) == expected,"original historical archive digest differs")
    result = {"source":args.source,"archive_sha256":expected,"status":"PASS","stages":{},
              "reducer_sha256":sha_file(args.reducer),"scope":"offline replay of original committed checkpoints"}
    with tempfile.TemporaryDirectory(prefix="r60-replay-",dir=root) as temporary, zipfile.ZipFile(args.archive) as archive:
        workspace = Path(temporary).resolve()
        require(workspace.parent == root and workspace.name.startswith("r60-replay-"),"scratch escaped evidence directory")
        require(len(archive.namelist())==len(set(archive.namelist())),"historical archive has duplicate filenames")
        for name, count in (("pilot",10),("research",50)):
            replay = lane(archive, name, count, [str(args.reducer.resolve())], workspace)
            result["stages"][name] = replay
            print(f"{name}: {len(replay['rounds'])}/{count} byte-identical, {replay['peft_tensors']} PEFT tensors",flush=True)
        research = load(archive,"research/snapshot.json")["config"]["initial_checkpoint"]
        require(research["sha256"]==result["stages"]["pilot"]["final_sha256"] and
                research["row_offset"]==result["stages"]["pilot"]["final_row_offset"],"Research continuation differs from Pilot terminal state")
    require(sha_file(args.archive)==expected,"original historical archive changed during replay")
    args.output.write_text(json.dumps(result,indent=2)+"\n",encoding="utf-8")


if __name__ == "__main__":
    main()
