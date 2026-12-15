"""Extract enrollment estimates from completed pairs. Never dispatch any work."""
import argparse
import hashlib
import json
import math
from pathlib import Path
from statistics import median


def require(value):
    if not value:
        raise ValueError("incompatible decoder profiles or malformed timing")


def describe(values):
    require(values and all(math.isfinite(x) and x > 0 for x in values))
    middle = median(values)
    return {"count": len(values), "median_us": middle,
            "mad_us": median(abs(x-middle) for x in values),
            "minimum_us": min(values), "maximum_us": max(values)}


def estimate(paths):
    key, evidence = None, []
    warm, layers = [[], []], [[], []]
    counts = None
    mlx = False
    for path in paths:
        raw = (path/"result.json").read_bytes()
        trial = json.loads(raw)
        require(trial["state"] == "completed")
        result = trial["result"]
        plan = result["placement"]
        devices = [json.loads((path/(role+".json")).read_bytes()) for role in ["prefix", "suffix"]]
        shape = [(d["device"], d["first"], d["last_exclusive"]) for d in devices]
        require(shape[0][1] == 0 and shape[0][2] == shape[1][1] == plan["cut"]
                and plan["model"] == devices[0]["model"] == devices[1]["model"])
        counts = [end-start for _, start, end in shape]
        identity = [plan["model"], shape, [cap["backend"] for cap in plan["nodes"]]]
        require(key is None or identity == key)
        key = identity
        mlx = plan["nodes"][1]["backend"] == "MLX fp16"
        page_hash = hashlib.sha256(raw).hexdigest()
        require(all(p["sha256"] != page_hash for p in evidence))
        evidence.append({"experiment": trial["job"]["experiment"], "sha256": page_hash})
        for i, run in enumerate(result["runs"]):
            # Always exclude prefill. The first generation includes cold start.
            for item in run["items"][1:]:
                tail = item["suffix"]
                front_sample, rear_sample = item["prefix"]["payload"], tail["_sample"]["payload"]
                if run["diagnostic"]:
                    for side, values in enumerate([front_sample.get("cuda_layer_us"),
                            tail.get("mlx_layer_sync_us") if mlx else rear_sample.get("cuda_layer_us")]):
                        if values is not None:
                            require(len(values) == counts[side] and
                                    all(math.isfinite(v) and v >= 0 for v in values))
                            layers[side].append(sum(values)/counts[side])
                elif i == 1 and not result.get("interleaved"):
                    warm[0].append(1000*front_sample["gpu_ms"]/counts[0])
                    warm[1].append(1000*rear_sample["synchronized_ms" if mlx else "gpu_ms"]/counts[1])
    require(key is not None)
    method = "diagnostic_layer_spans" if all(layers) else "warm_stage_duration_per_layer"
    selected = layers if all(layers) else warm
    require(all(selected))
    estimates = [max(1, round(median(x))) for x in selected]
    require(all(1 <= x <= 1_000_000 for x in estimates))
    return {
        "source": evidence, "model": key[0], "segments": key[1], "backends": key[2],
        "layer_us": estimates, "method": method,
        "clock": ["CUDA events", "MLX synchronized host wall" if mlx else "CUDA events"],
        "diagnostic_layer_spans": [describe(values) if values else None for values in layers],
        "warm_stage_duration_per_layer": [describe(values) if values else None for values in warm],
        "limits": "Non-prefill only. Instrumentation affects diagnostic spans. Warm proxies include non-layer work. "
                  "Estimates do not establish an optimum, speedup or GPU utilization.",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trial", action="append", type=Path, required=True)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    data = json.dumps(estimate(args.trial), indent=2, allow_nan=False)
    if args.output:
        with args.output.open("x", encoding="utf-8") as file:
            file.write(data+"\n")
    else:
        print(data)


if __name__ == "__main__":
    main()
