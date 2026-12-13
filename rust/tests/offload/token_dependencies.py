"""Version boundary and active stack checks, without network or model load."""
import unittest
from unittest.mock import patch
from kvalah_compute import token_contract as tc
from kvalah_compute.errors import SidecarError


class Fast:
    is_fast = True
    bos_token_id = 1


class Versions(unittest.TestCase):
    def make(self, stack, files=None, backend="transformers_fast", version=tc.SEMANTIC):
        identity = dict(version=version, revision='1'*40, files_digest='a'*64, backend=backend)
        with patch.object(tc, "packages", return_value=stack):
            return tc.contract(identity, files or {"tokenizer.json":"d"*64}, Fast(),
                               {"backend":backend}, "b"*64, "c"*64, 256)

    def test_unused_and_active(self):
        a = self.make(tc.PINS)
        b = self.make({**tc.PINS, "sentencepiece": "other"})
        self.assertEqual(a["tokenizer_contract"], b["tokenizer_contract"])
        self.assertNotEqual(a["tokenizer_runtime"], b["tokenizer_runtime"])
        self.assertNotIn("python", a["tokenizer_contract"])
        self.assertIn("python", self.make(tc.PINS,version=tc.FORMAT)["tokenizer_contract"])
        with self.assertRaises(SidecarError):
            self.make({**tc.PINS, "tokenizers":"other"})
        with self.assertRaises(SidecarError):
            self.make(tc.PINS, {"tokenizer.model":"1"*64})
        with self.assertRaises(SidecarError):
            self.make(tc.PINS, version="unknown")

    def test_tekken_and_python_provenance(self):
        tekken = {"tekken.json":"a"*64}
        a = self.make(tc.PINS,tekken,"mistral_common")
        with patch.object(tc.platform,"python_version",return_value="another"):
            b = self.make({**tc.PINS,"Jinja2":None},tekken,"mistral_common")
        self.assertEqual(a["tokenizer_contract_sha256"],b["tokenizer_contract_sha256"])
        self.assertNotEqual(a["tokenizer_runtime"],b["tokenizer_runtime"])
        with self.assertRaises(SidecarError):
            self.make({**tc.PINS,"tiktoken":None},tekken,"mistral_common")


if __name__ == "__main__":
    unittest.main()
