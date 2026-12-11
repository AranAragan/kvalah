"""Check the cold CUDA preflight order without opening weights or a GPU."""

from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import patch

import torch

from kvalah_compute import fusion_ministral, fusion_runtime, sidecar
from kvalah_compute.backends import torch_backend
from kvalah_compute.errors import SidecarError


class CudaPreflightAuthority(TestCase):
    def measure(self, disk_digest, allow=True):
        events = []
        expected = "a" * 64
        message = {"id": "preflight", "backend": "cuda", "model_files_digest": expected,
                   "paths": {"model_dir": str(Path.cwd())}}
        model = SimpleNamespace(config=SimpleNamespace(hidden_size=8, vocab_size=32),
                                named_modules=lambda: ())

        def verify(_args):
            events.append("digest")
            return {"files_digest": disk_digest}

        def permit(cid, step):
            self.assertEqual((cid, step), ("preflight", 0))
            events.append("permit")
            if not allow:
                raise SidecarError("STOPPED", "test permit denied")

        def load(_folder, _recipe):
            events.append("place")

        backend = SimpleNamespace(model=model, mods={}, load=load)
        with (
            patch.object(fusion_runtime, "_resident", None),
            patch.object(sidecar, "verify_model", verify),
            patch.object(torch_backend, "TorchBackend", return_value=backend),
            patch.object(fusion_ministral, "attach_to_mistral", return_value={}),
            patch.object(torch.cuda, "memory_allocated", return_value=0),
        ):
            if disk_digest == expected and allow:
                _, warm = fusion_runtime.acquire(message, permit, lambda _: None, cuda_memory_probe=True)
                self.assertFalse(warm)
            else:
                with self.assertRaises(SidecarError) as error:
                    fusion_runtime.acquire(message, permit, lambda _: None, cuda_memory_probe=True)
                self.assertEqual(error.exception.code, "MODEL_UNVERIFIED" if disk_digest != expected else "STOPPED")
        return events

    def test_verify_once_before_permit_and_placement(self):
        self.assertEqual(self.measure("a" * 64), ["digest", "permit", "place"])

    def test_digest_mismatch_does_not_reach_gpu_permit(self):
        self.assertEqual(self.measure("b" * 64), ["digest"])

    def test_denied_gpu_permit_does_not_place_weights(self):
        self.assertEqual(self.measure("a" * 64, allow=False), ["digest", "permit"])


if __name__ == "__main__":
    main()
