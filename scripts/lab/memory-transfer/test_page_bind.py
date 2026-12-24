import hashlib
import json
import tempfile
import unittest
from pathlib import Path
import runpy

kernel = runpy.run_path(str(Path(__file__).with_name("kernel.py")))
verify_page_bind = kernel["verify_page_bind"]
read_protected_page = kernel["read_protected_page"]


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

    def test_measured_read_is_the_first_fragment_of_the_validated_tensor_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "page-0"
            first, second = b"a" * 3072, b"b" * 3072
            source.write_bytes(first + second)
            bound = {"digest": sha(first + second), "bytes": 6144}
            data, record = read_protected_page(source, bound, sha(first))
            self.assertEqual(data, first + second)
            self.assertEqual([record["position"], record["offset"], record["bytes"], record["sha256"]],
                             [0, 0, len(first), sha(data[:3072])])
            self.assertLessEqual(int(record["started_ns"]), int(record["finished_ns"]))
            with self.assertRaises(ValueError):
                read_protected_page(source, bound, sha(second))
            with self.assertRaises(ValueError):
                read_protected_page(source, dict(bound, bytes=3072), sha(first))
            source.write_bytes(first + b"c" * 3072)
            with self.assertRaises(ValueError):
                read_protected_page(source, bound, sha(first))


if __name__ == "__main__":
    unittest.main()
