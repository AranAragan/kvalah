import hashlib
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest
import zipfile
from unittest.mock import patch

import qa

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


class DestinationTests(unittest.TestCase):
    def setUp(self):
        scope = tempfile.TemporaryDirectory()
        self.addCleanup(scope.cleanup)
        self.job = Path(scope.name)
        qa.json_set(self.job / "status.json", {"status": "FAIL_TEST", "attempts": 1})
        qa.json_set(self.job / "evidence-1.json", {"driver_sha256": "a" * 64})

    def test_only_a_changed_driver_enables_one_retry(self):
        with patch.object(qa, "driver_revision", return_value="a" * 64):
            self.assertFalse(qa.retry_changed_driver(self.job))
        with patch.object(qa, "driver_revision", return_value="b" * 64):
            self.assertTrue(qa.retry_changed_driver(self.job))
            self.assertEqual(qa.json_get(self.job / "status.json")["status"], "QUEUED")
            self.assertFalse(qa.retry_changed_driver(self.job))
            qa.json_set(self.job / "status.json", {"status": "FAIL_TEST", "attempts": 2})
            self.assertFalse(qa.retry_changed_driver(self.job))

    def test_malformed_route_probe_never_means_offline(self):
        allowed = subprocess.CompletedProcess("route", 1, "", "route: not in table")
        blocked = subprocess.CompletedProcess("route", 1, "", "Permission denied")
        with patch.object(qa.subprocess, "run", side_effect=[allowed, blocked]):
            self.assertFalse(qa.routes_missing())
        with patch.object(qa.subprocess, "run", side_effect=[allowed, allowed]):
            self.assertTrue(qa.routes_missing())


if __name__ == "__main__":
    unittest.main()
