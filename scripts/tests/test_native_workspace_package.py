from pathlib import Path
import hashlib
import json
import stat
import subprocess
import sys
import tempfile
import unittest
import zipfile


class PackageAudit(unittest.TestCase):
    def setUp(self):
        scope = tempfile.TemporaryDirectory()
        self.addCleanup(scope.cleanup)
        self.root = Path(scope.name)
        self.zip = self.root / "candidate.zip"
        self.report = self.root / "audit.json"
        self.files = {
            "LICENSE": b"fixture application terms",
            "historical-licenses/kvalah/LICENSE-MIT": b"fixture historical terms",
            "Kvalah.exe": b"fixture UI",
            "kvalah-desktop.exe": b"fixture service",
            "third-party/sample-1.0.0/LICENSE": b"fixture dependency terms",
            "third-party/THIRD_PARTY_NOTICES.md": b"fixture notices manifest",
        }

    @staticmethod
    def sha(content):
        return hashlib.sha256(content).hexdigest()

    def fixture(self, *, incomplete=False, corrupt=False, extra=None,
                sdk=True, sbom_extra=None, target="win-x64", execute=True):
        notice = "third-party/sample-1.0.0/LICENSE"
        files = self.files.copy()
        expected = {} if incomplete else {"LICENSE": {"sha256": self.sha(files[notice])}}
        inventory = {
            "packages": {"sample-1.0.0": {"notices": expected}},
            "missing_notice_text": ["sample-1.0.0"] if incomplete else [],
            "license_text_references": {},
        }
        components = [
            {"name": "sample", "version": "1.0.0", "purl": "pkg:cargo/sample@1.0.0"},
        ]
        if target == "win-x64":
            reference = (Path(__file__).resolve().parents[2] /
                "packaging/third-party/workspace-notices/Microsoft.Web.WebView2-1.0.3650.58")
            proof = json.loads((reference / "SDK-PROVENANCE.json").read_text(encoding="utf-8"))
            version = proof["version"]
            components.append({
                "name": "Microsoft.Web.WebView2", "version": version,
                "purl": f"pkg:nuget/Microsoft.Web.WebView2@{version}",
                "hashes": [{"alg": "SHA-256", "content": proof["local_static_lib_sha256"]}],
            })
            if sdk:
                for name in ("SDK-PROVENANCE.json", "LICENSE.txt", "NOTICE.txt"):
                    files[f"third-party/Microsoft.Web.WebView2-{version}/{name}"] = (reference / name).read_bytes()
                inventory["native_sdk_evidence"] = {"Microsoft.Web.WebView2": {
                    "version": version, "notices": proof["notices"],
                    "local_library_sha256": proof["local_static_lib_sha256"],
                }}
        if sbom_extra:
            components.append(sbom_extra)
        files["third-party/dependencies.json"] = json.dumps(inventory).encode()
        files["third-party/SBOM.cdx.json"] = json.dumps({
            "bomFormat": "CycloneDX", "components": components,
        }).encode()
        if incomplete:
            del files[notice]
        if corrupt:
            files[notice] = b"invalid notice bytes"
        files["BUILD-MANIFEST.json"] = json.dumps({
            "candidate_commit": "a" * 40, "candidate_tree": "b" * 40,
            "signature": "unsigned_candidate", "build": 13, "version": "0.10.0",
            "source_archive": "synthetic.tar.gz", "source_sha256": "c" * 64,
            "license_sha256": self.sha(files["LICENSE"]),
            "files": {name: self.sha(content) for name, content in files.items()},
        }).encode()
        if target == "mac-arm64":
            prefix = "Kvalah Workspace.app/Contents/"
            executables = {
                prefix + "MacOS/Kvalah": files.pop("Kvalah.exe"),
                prefix + "MacOS/kvalah-desktop": files.pop("kvalah-desktop.exe"),
            }
            files["build-source.json"] = files.pop("BUILD-MANIFEST.json")
            files = {prefix + "Resources/" + name: content for name, content in files.items()}
            files.update(executables)
        else:
            executables = {}
        if extra:
            files[extra] = b"unexpected"
        with zipfile.ZipFile(self.zip, "w") as archive:
            for name, content in files.items():
                entry = zipfile.ZipInfo(name)
                entry.create_system = 3
                mode = 0o755 if execute and name in executables else 0o644
                entry.external_attr = (stat.S_IFREG | mode) << 16
                archive.writestr(entry, content)

    def verify(self, *args, target="win-x64"):
        verifier = Path(__file__).resolve().parents[1] / "audit-native-workspace-package.py"
        return subprocess.run([
            sys.executable, str(verifier), str(self.zip), "--target", target,
            "--report", str(self.report), *args,
        ], check=False, capture_output=True, text=True)

    def test_exact_bytes_and_complete_license_inventory(self):
        self.fixture()
        result = self.verify("--require-complete", "--expected-sha256", self.sha(self.zip.read_bytes()))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(self.report.read_text())["notices"]["notice_files_verified"], 3)

    def test_rejects_mismatched_target_sdk_or_component_inventory(self):
        for extra in (
            {"name": "added", "version": "1.0.0", "purl": "pkg:cargo/added@1.0.0"},
            {"name": "sample", "version": "1.0.0", "purl": "pkg:cargo/sample@1.0.0"},
        ):
            with self.subTest(extra=extra):
                self.fixture(sbom_extra=extra)
                self.assertEqual(self.verify("--require-complete").returncode, 2)
        self.fixture(sdk=False)
        self.assertIn("WebView2 SDK inventory", self.verify("--require-complete").stderr)

    def test_macos_package_keeps_executable_modes(self):
        self.fixture(target="mac-arm64", execute=False)
        result = self.verify("--require-complete", target="mac-arm64")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("missing Mach-O execute permissions", result.stderr)
        self.fixture(target="mac-arm64")
        result = self.verify("--require-complete", target="mac-arm64")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_checks_approved_source_revision_and_tree(self):
        self.fixture()
        result = self.verify("--expected-commit", "a" * 40, "--expected-tree", "d" * 40)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("Approved source revision does not match", result.stderr)

    def test_incomplete_notice_inventory_blocks_signing(self):
        self.fixture(incomplete=True)
        result = self.verify("--require-complete")
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("BLOCKED_NOTICE_PROVENANCE", result.stderr)

    def test_detects_tampered_notice_and_archive_sha(self):
        self.fixture(corrupt=True)
        result = self.verify()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("package notice missing or changed", result.stderr)
        self.assertEqual(self.verify("--expected-sha256", "d" * 64).returncode, 2)

    def test_rejects_case_collision_and_directory_traversal(self):
        for relative in ("kVALAH.exe", "../outside"):
            with self.subTest(relative=relative):
                self.fixture(extra=relative)
                self.assertEqual(self.verify().returncode, 2)
