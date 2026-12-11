"""Exercise the remote entry point with the same evaluator on a local tiny Torch model."""

from copy import deepcopy
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from unittest.mock import patch

import numpy as np
from safetensors.numpy import save_file

from kvalah_compute.canonical import sha256_file
from kvalah_compute.errors import SidecarError
from kvalah_compute.fusion_runtime import TorchFusion, run
from kvalah_compute.sidecar import verify_model


def expect(code, fn):
    try:
        fn()
    except SidecarError as err:
        assert err.code == code, (code, err.code, str(err))
    else:
        raise AssertionError(f"missing error {code}")


def main():
    model = Path(sys.argv[1]).resolve()
    cfg = json.loads((model / "config.json").read_text(encoding="utf8"))
    spec = {"key": "language", "kind": "ffa-lora", "layers": [1], "rank": 2, "alpha": 4}
    target_rows = [{"input_ids": [1, 4, 5, 2], "target_mask": [0, 0, 1, 1]},
                   {"input_ids": [1, 5, 6, 7, 2], "target_mask": [0, 0, 1, 1, 1]}]
    width = cfg["hidden_size"]
    arrays = {"layers.1.fusion.A": np.full((2, width), .02, dtype=np.float32),
              "layers.1.fusion.B": np.full((width, 2), .07, dtype=np.float32)}
    tensors = [{"name": k, "shape": list(v.shape), "dtype": "F32", "trainable": k.endswith(".B")} for k, v in arrays.items()]
    events = []
    permits = []

    def evaluate(msg):
        return run(msg, permit=lambda _, step: permits.append(step), emit=events.append, evaluation=True)

    with TemporaryDirectory() as folder:
        root = Path(folder)
        shard, manifest, checkpoint = [root / p for p in ["rows.json", "manifest.json", "checkpoint.safetensors"]]
        shard.write_text(json.dumps({"split": "validation", "rows": target_rows}), encoding="utf8")
        manifest.write_text(json.dumps({"group_audit": {"passed": True}, "max_length": 16,
                                        "split_counts": {"validation": 2}, "tokens_by_split": {"validation": {"supervised": 5}}}),
                            encoding="utf8")
        save_file(arrays, str(checkpoint))
        initial = checkpoint.read_bytes()
        msg = {"backend": "torch-cpu-test", "id": "fixture", "model_files_digest": verify_model({"model_dir": str(model)})["files_digest"],
               "rows_sha256": sha256_file(shard), "checkpoint_sha256": sha256_file(checkpoint), "max_length": 16,
               "paths": {"model_dir": str(model), "rows": str(shard), "manifest": str(manifest), "checkpoint": str(checkpoint)},
               "expert": spec}
        with patch.object(TorchFusion, "optimizer", side_effect=AssertionError("evaluation attempted an optimizer")), \
                patch.object(TorchFusion, "step", side_effect=AssertionError("evaluation attempted a gradient update")):
            legacy = evaluate(msg)
            original_install = TorchFusion.install

            def check_install(instance, spec, file, schema, **kwargs):
                assert all(not trainable for _, trainable in schema.values())
                original_install(instance, spec, file, schema, **kwargs)
                assert len(instance.trainable) == 0

            with patch.object(TorchFusion, "install", check_install):
                paired = {**msg, "operation": "evaluate", "evaluation_mode": "paired", "expected_rows": 2,
                          "expected_supervised_tokens": 5, "adapter_schema": {"spec": spec, "tensors": tensors},
                          "dataset_manifest_sha256": sha256_file(manifest)}
                progress = evaluate(paired)
                assert [p["mode"] for p in progress["passes"]] == ["candidate", "bare"]
                for passed, old in zip(progress["passes"], [legacy["candidate"], legacy["control"]]):
                    assert passed["sum_nll"] == old["nll_sum"]
                    assert passed["rows"] == 2 and passed["supervised_tokens"] == old["tokens"] == 5
                    assert passed["correct_tokens"] == old["correct"]
                assert sum(e["type"] == "evaluation_progress" for e in events) == 4
                bare = evaluate({**paired, "evaluation_mode": "bare", "adapter_schema": None, "checkpoint_sha256": None,
                                 "paths": {k: v for k, v in paired["paths"].items() if k != "checkpoint"}})
                candidate = evaluate({**paired, "evaluation_mode": "candidate"})
                assert bare["passes"][0]["sum_nll"] == legacy["control"]["nll_sum"]
                assert candidate["passes"][0]["sum_nll"] == legacy["candidate"]["nll_sum"]
                for digest in ["model_files_digest", "rows_sha256", "checkpoint_sha256", "dataset_manifest_sha256"]:
                    expect("MODEL_UNVERIFIED" if digest == "model_files_digest" else "HASH_MISMATCH",
                           lambda: evaluate({**paired, digest: "c" * 64}))
                expect("TOKEN_MISMATCH", lambda: evaluate({**paired, "expected_supervised_tokens": 6}))
                expect("TOKEN_MISMATCH", lambda: evaluate({**paired, "expected_rows": 3}))
                dtype = deepcopy(paired)
                dtype["adapter_schema"]["tensors"][0]["dtype"] = "F16"
                expect("INVALID_TENSOR", lambda: evaluate(dtype))
                with patch.object(TorchFusion, "evaluate", return_value={"nll_sum": float("nan"), "tokens": 5, "correct": 0}):
                    expect("NONFINITE", lambda: evaluate(paired))
                assert checkpoint.read_bytes() == initial
                assert 0 in permits and 1 in permits and 5 in permits


if __name__ == "__main__":
    main()
