import hashlib
import json
import tempfile
import unittest
from pathlib import Path
import runpy

kernel = runpy.run_path(str(Path(__file__).with_name("kernel.py")))
verify_page_bind = kernel["verify_page_bind"]


def sha(data):
    return hashlib.sha256(data).hexdigest()


class PageBindTests(unittest.TestCase):
    def write_page(self, root, count):
        page = b"\x00" * (3072 * count)
        (root / "page-0").write_bytes(page)
        document = {
            "schema": 1,
            "grants": False,
            "model_started_by_bind": False,
            "opens_connection": False,
            "quota_debited": False,
            "pages": [{"digest": sha(page), "bytes": len(page)}],
        }
        (root / "cuda-page-bind.json").write_text(json.dumps(document), encoding="utf-8")
        return page

    def test_exact_page_is_accepted_without_a_grant(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_page(root, 7)
            verify_page_bind(root, 1)

    def test_swapped_bytes_grant_and_missing_bind_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            page = self.write_page(root, 7)
            with self.assertRaises(ValueError):
                verify_page_bind(root / "missing", 1)
            (root / "page-0").write_bytes(b"\x01" + page[1:])
            with self.assertRaises(ValueError):
                verify_page_bind(root, 1)
            self.write_page(root, 7)
            document = json.loads((root / "cuda-page-bind.json").read_text(encoding="utf-8"))
            document["grants"] = True
            (root / "cuda-page-bind.json").write_text(json.dumps(document), encoding="utf-8")
            with self.assertRaises(ValueError):
                verify_page_bind(root, 1)


if __name__ == "__main__":
    unittest.main()
