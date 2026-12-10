import hashlib
import os
from pathlib import Path
import plistlib
import shutil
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


class RunnerTests(unittest.TestCase):
    def setUp(self):
        scope = tempfile.TemporaryDirectory()
        self.addCleanup(scope.cleanup)
        fixture = Path(scope.name)
        self.root = fixture / "qa"
        self.root.mkdir()
        self.source = fixture / "runtime"
        self.source.mkdir()
        (self.source / "qa.py").write_bytes(b"new orchestrator")
        (self.source / "QAUI.swift").write_bytes(b"new driver")
        self.app = fixture / "Applications/Kvalah QA Runner.app"
        self.code = fixture / "qa-code"
        self.code.mkdir()
        layout = patch.multiple(qa, ROOT=self.root, APP=self.app, CODE=self.code, SCRIPT=self.source)
        layout.start()
        self.addCleanup(layout.stop)

    def bundle(self, path, binary):
        executable = path / qa.RUNNER_BIN
        executable.parent.mkdir(parents=True)
        executable.write_bytes(binary)
        executable.chmod(0o700)
        (path / qa.RUNNER_PLIST).write_bytes(plistlib.dumps(qa.runner_info()))
        return path

    def test_permission_receipt_is_bound_to_exact_installed_binary(self):
        self.bundle(self.app, b"driver A")
        receipt = self.root / "permissions.json"
        values = {"accessibility": True, "eventPosting": True}
        qa.json_set(receipt, values)
        self.assertFalse(qa.permission_ready())
        qa.json_set(receipt, dict(values, binary_sha256=qa.data_sha(b"driver A")))
        self.assertTrue(qa.permission_ready())
        (self.app / qa.RUNNER_BIN).write_bytes(b"driver B")
        self.assertFalse(qa.permission_ready())
        receipt.write_text("[", encoding="utf-8")
        self.assertFalse(qa.permission_ready())

    @unittest.skipUnless(os.name == "posix", "macOS bundle permissions")
    def test_untrusted_update_leaves_existing_bundle_and_receipts(self):
        self.bundle(self.app, b"installed driver")
        candidate = self.bundle(self.root / "candidate.app", b"replacement")
        (self.code / "qa.py").write_bytes(b"old orchestrator")
        receipt = self.root / "existing-receipt.json"
        qa.json_set(receipt, {"status": "FAIL_TEST"})

        def execute(*args, **_kwargs):
            if args[0] == "/usr/bin/ditto":
                shutil.copytree(args[1], args[2])
            return subprocess.CompletedProcess(args, 0, "", "")

        with (patch.object(qa, "execute", side_effect=execute),
              patch.object(qa, "pwd_name", return_value="kvalahqa"),
              patch.object(qa, "verify_runner", side_effect=QAError("signature rejected")) as verify):
            with self.assertRaisesRegex(QAError, "signature rejected"):
                qa.install_runner(candidate, update=True)
            self.assertTrue(verify.call_args.kwargs["developer_id"])
        self.assertEqual((self.app / qa.RUNNER_BIN).read_bytes(), b"installed driver")
        self.assertEqual((self.code / "qa.py").read_bytes(), b"old orchestrator")
        self.assertEqual(qa.json_get(receipt), {"status": "FAIL_TEST"})


if __name__ == "__main__":
    unittest.main()
