"""Replay HETERO previews and signed evaluation observations from local archives."""

import argparse
import copy
import hashlib
import json
import math
from pathlib import Path
import subprocess
import zipfile


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def file_sha(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source,"sha256").hexdigest()


def load(archive, name):
    return json.loads(archive.read(name))


def canonical(value):
    return json.dumps(value,ensure_ascii=False,separators=(",",":"),sort_keys=True).encode()


def validate(binary, job, expected="PASS"):
    execution=subprocess.run([str(binary)],input=canonical(job)+b"\n",capture_output=True,timeout=20,check=True)
    answer=json.loads(execution.stdout)
    if expected=="PASS":
        require(answer["status"]=="PASS",f"{job['op']}: {answer.get('code')} {answer.get('message')}")
    else:
        require(answer["status"]=="REJECTED" and answer["code"]==expected,f"expected {expected}")
    return answer


def preview(binary, research, archive):
    manifest=load(research,"research/dataset-manifest.json")
    manifest_sha=sha(canonical(manifest))
    train=[]
    for f in manifest["shards"]["train"]:
        data=research.read(f"cas/{f['sha256']}")
        require(sha(data)==f["sha256"],"original Train shard digest differs")
        train.extend(json.loads(data)["rows"])
    plans=load(archive,"train-plan.json")
    parent=sha(archive.read("references/language-expert-v2.safetensors"))
    require(parent=="fca8e8a495d7f20bf5eb9e390b4168beb4e1ca25cc683bded51a8378334359f4","unexpected historical expert parent")
    require(len(train)==manifest["split_counts"]["train"] and manifest["max_length"]==256,"unexpected Train baseline")
    devices=["dev-"+"a"*32,"dev-"+"b"*32]
    registry=[]
    for i,backend in enumerate(("mlx","cuda")):
        registry.append({"device_id":devices[i],"alias":"Approved fixture","backend":backend,"model_variant":backend,
            "model_sha256":sha(f"model-{backend}".encode()),"checked_at":1_000_000,
            "runtime":{"backend":backend,"protocol":1,"fingerprint":sha(backend.encode()),"runtime":{"sidecar":"0.4.0"}},
            "decision":{"code":"ELIGIBLE"}})
    outcomes={}
    case=None
    for name,sequence,budget in [("HETERO-01",[plans["hetero_01"]],712),("HETERO-02",plans["hetero_02"],4774)]:
        used=0
        result=[]
        for item in sequence:
            pos=item["position"]
            offset=pos["index"]
            config={"context":256,"quorum":2,"local_steps":4,"grad_accum":1,"position":pos,"dataset_sha256":manifest_sha,
                    "budget":{"endEpoch":1,"tokens":used,"tokenBudget":budget}}
            binding={"id":f"00000000-0000-4000-8000-000000000001:{item['round']}",
                     "parent":parent,"parent_version":2,
                     "dataset_sha256":manifest_sha,"context":256,"partition":"full","workers":devices}
            job={"op":"plan","planner":config,"train_count":len(train),"offset":offset,"rows":train[offset:offset+8],
                 "slots":{"binding":binding,"registry":registry,"now_ms":1_000_000,"allow_waiting":False}}
            got=validate(binary,job)
            plan=got["planned"]
            require(plan["position"]==pos and plan["next"]==item["next"] and plan["tokens"]==item["supervised_tokens"],
                    "historical controlled Train cursor or token total differs")
            for task,expected in zip(plan["tasks"],item["shards"],strict=True):
                require((task["slot"],task["tokens"],task["steps"],task["train"]["sha256"],task["train"]["bytes"])
                        ==(expected["slot"],expected["supervised_tokens"],expected["steps"],expected["sha256"],expected["bytes"]),
                        "historical controlled Train shard differs")
            bound=got["preview"]
            require(bound["ready"] and [s["device_id"] for s in bound["contract"]["slots"]]==devices,"explicit slot order changed")
            used+=plan["tokens"]
            result.append({"round":item["round"],"position":pos,"next":plan["next"],"supervised_tokens":plan["tokens"],
                           "contract_sha256":bound["digest"],"slots":bound["contract"]["slots"]})
            if case is None: case=copy.deepcopy(job)
        require(used==budget,"historical cumulative budget differs")
        outcomes[name]={"rounds":result,"supervised_tokens":used}
    original=validate(binary,case)["preview"]
    different=copy.deepcopy(case)
    different["slots"]["registry"].reverse()
    for snapshot in different["slots"]["registry"]:
        snapshot["checked_at"]+=5000
        snapshot["alias"]="renamed fixture"
    require(validate(binary,different)["preview"]["digest"]==original["digest"],"registry order or heartbeat changed the approved digest")
    different["slots"]["approved"]=original["digest"]
    validate(binary,different)
    different["slots"]["binding"]["workers"].reverse()
    validate(binary,different,"STALE")
    different=copy.deepcopy(case)
    different["slots"]["binding"]["workers"]=[devices[0],devices[0]]
    validate(binary,different,"INVALID_SCHEMA")
    different=copy.deepcopy(case)
    different["slots"]["registry"].pop()
    require(not validate(binary,different)["preview"]["sealable"],"missing worker allowed confirmation")
    different=copy.deepcopy(case)
    different["slots"]["approved"]=original["digest"]
    different["slots"]["registry"][0]["decision"]={"code":"DEVICE_OFFLINE"}
    validate(binary,different,"PAUSED")
    return {"status":"PASS","source_dataset_sha256":manifest_sha,"outcomes":outcomes,
            "checks":["idempotent", "registration order", "heartbeat refresh", "explicit slot order", "duplicate device",
                      "offline worker", "changed binding requires confirmation"],"hardware":"NOT RUN"}


def evaluation(binary, archive):
    keys=load(archive,"signature-verification.json")
    envelope=load(archive,"assignment.envelope.json")
    manifest=envelope["manifest"]
    proof=load(archive,"calibration.json")
    receipt=load(archive,"worker-receipt.json")
    at=min(manifest["lease_expires_at"]-1,manifest["expiration"]-1)
    job={"op":"evaluate","job":{"envelope":archive.read("assignment.envelope.json").decode(),
        "receipt":archive.read("worker-receipt.json").decode(),"coordinator_key":keys["coordinator_public_key_spki_base64"],
        "worker_key":keys["mac_worker_public_key_spki_base64"],"device":manifest["device_id"],
        "assignment":manifest["assignment_id"],"evaluation_id":manifest["evaluation_id"],"operation":manifest["operation"],
        "backend":manifest["backend"],"model":manifest["model_sha256"],"runtime":manifest["memory_profile"]["runtime"],"at":at,
        "calibration":{"envelope":archive.read("calibration.json").decode(),"trusted_at":proof["trusted_at"]}}}
    answer=validate(binary,job)
    require(answer["calibration"]["id"]==proof["id"] and answer["calibration"]["profile_key"]==proof["profile_key"],
            "historical calibration identity differs")
    captured=manifest["memory_requirements"]
    require(answer["requirements"]=={key:captured[key] for key in answer["requirements"]}
            and captured["calibration_id"]==proof["id"],"historical memory requirements differ")
    observed=answer["receipt"]["passes"][0]
    original=receipt["record"]["passes"][0]
    require(observed["rows"]==372 and observed["supervised_tokens"]==46231 and observed["sum_nll"]==original["sum_nll"],
            "historical Validation counts or numerator differ")
    nll=original["sum_nll"]/46231
    require(observed["nll"]==nll and math.isclose(observed["perplexity"],math.exp(nll),rel_tol=1e-15)
            and observed["token_accuracy"]==original["correct_tokens"]/46231,"historical receipt metric differs")
    corrupted=copy.deepcopy(job)
    altered=copy.deepcopy(receipt)
    altered["record"]["passes"][0]["supervised_tokens"]-=1
    corrupted["job"]["receipt"]=canonical(altered).decode()
    validate(binary,corrupted,"BAD_SIGNATURE")
    stale=copy.deepcopy(job)
    stale["job"]["at"]=manifest["lease_expires_at"]
    validate(binary,stale,"LEASE_EXPIRED")
    mismatched=copy.deepcopy(job)
    mismatched["job"]["calibration"]["trusted_at"]=at+1
    validate(binary,mismatched,"PREFLIGHT_FAILED")
    return {"status":"PASS","scope":"offline verification of original signed EVAL-04 observation", "verified_at_historical_ms":at,
            "checkpoint_sha256":manifest["checkpoint_sha256"],"validation_sha256":manifest["validation_sha256"],
            "model_sha256":manifest["model_sha256"],"signed_assignment":True,"signed_receipt":True,"signed_calibration":True,
            "counters":observed,"memory_requirements":answer["requirements"],"negative":["BAD_SIGNATURE","LEASE_EXPIRED","PREFLIGHT_FAILED"],
            "physical_run":"NOT RUN"}


def quality(binary):
    train,valid=sha(b"Train fixture"),sha(b"Validation fixture")
    fixture={"op":"quality","rule":{"require_all_slots":True,"exact_tokens":True,"frozen_tensors":"unchanged","metric":"validation_nll",
                "min_relative_improvement":0.01,"max_relative_perplexity_growth":0.02},"dataset":valid,"train":train,"tokens":425,
             "control":{"split":"validation","tokens":425,"nll_sum":3*425},
             "candidate":{"split":"validation","tokens":425,"nll_sum":2.015*425},
             "references":[{"passed":True,"dataset_sha256":valid,"candidate_nll":2.01}]}
    parent=validate(binary,fixture)["assessment"]
    require(parent["passed"],"parent-only comparison should pass synthetic case")
    fixture["references"].append({"passed":True,"dataset_sha256":valid,"candidate_nll":1.98})
    best=validate(binary,fixture)["assessment"]
    require(not best["passed"],"best accepted Validation baseline did not constrain candidate")
    fixture["candidate"]["split"]="test"
    validate(binary,fixture,"FORBIDDEN_SCOPE")
    return {"status":"PASS","parent":parent,"best":best,"independent_test_gate":"FORBIDDEN_SCOPE"}


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inventory",type=Path)
    parser.add_argument("binary",type=Path)
    parser.add_argument("out",type=Path)
    parser.add_argument("--source",required=True)
    args=parser.parse_args()
    inventory={x["id"]:x for x in json.loads(args.inventory.read_bytes())["archives"]}
    verified={name:Path(inventory[name]["source"]) for name in ("R60","KVALAH-HETEROGENEOUS-01","EVAL-04")}
    for name,path in verified.items(): require(file_sha(path)==inventory[name]["sha256"],f"historical integrity failed for {name}")
    with zipfile.ZipFile(verified["R60"]) as r60,zipfile.ZipFile(verified["KVALAH-HETEROGENEOUS-01"]) as hetero,zipfile.ZipFile(verified["EVAL-04"]) as eval04:
        results={"hetero-preview-results":preview(args.binary.resolve(),r60,hetero),
                 "evaluation-parity":evaluation(args.binary.resolve(),eval04),"quality-gate-results":quality(args.binary.resolve())}
    for name,path in verified.items(): require(file_sha(path)==inventory[name]["sha256"],f"historical history changed for {name}")
    args.out.mkdir(parents=True,exist_ok=True)
    for name,result in results.items():
        (args.out/f"{name}.json").write_text(json.dumps({"source":args.source,**result},indent=2)+"\n",encoding="utf8")
    print("HETERO-01 712; HETERO-02 4774, EVAL-04 signed receipts and calibration, and Quality Gate: PASS")


if __name__=="__main__":
    main()
