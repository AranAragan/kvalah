import hashlib
import os
from pathlib import Path
import stat
import tempfile
import unittest
import zipfile

from qa import QAError, import_object, inspect_zip


class ArtifactTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.target = self.root / "objects"
        self.target.mkdir()

    def archive(self, name, data):
        file = self.root / "fixture.zip"
        with zipfile.ZipFile(file, "w") as archive:
            archive.writestr(name, data)
        return file

    @unittest.skipUnless(os.name == "posix", "macOS read-only CAS")
    def test_import_pins_exact_read_only_bytes(self):
        archive = self.archive("Kvalah.app/Contents/Info.plist", b"fixture")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        stored = import_object(archive, digest, self.target)
        self.assertEqual(stored.read_bytes(), archive.read_bytes())
        self.assertFalse(stored.stat().st_mode & 0o222)
        self.assertEqual(import_object(archive, digest, self.target), stored)

    def test_mismatch_and_traversal_do_not_create_objects(self):
        archive = self.archive("../outside", b"fixture")
        with self.assertRaisesRegex(QAError, "SHA-256 mismatch"):
            import_object(archive, "0" * 64, self.target)
        with self.assertRaisesRegex(QAError, "Unsafe archive entry"):
            import_object(archive, hashlib.sha256(archive.read_bytes()).hexdigest(), self.target)
        self.assertEqual(list(self.target.iterdir()), [])

    def test_escaping_symlink_is_rejected(self):
        entry = zipfile.ZipInfo("Kvalah.app/Contents/escape")
        entry.create_system = 3
        entry.external_attr = (stat.S_IFLNK | 0o777) << 16
        with self.assertRaisesRegex(QAError, "symlink escapes"):
            inspect_zip(self.archive(entry, b"../../../outside"))


if __name__ == "__main__":
    unittest.main()
