import json
import os
import plistlib
import runpy
import stat
import struct
import tempfile
import unittest
import zipfile
from pathlib import Path, PurePosixPath


inspect = runpy.run_path(str(Path(__file__).parents[1] / "scripts/verify-mac-archive.py"))["inspect"]
VERSION = "0.10.0-fusion.1.dev.8"
APP = "kvalah.app"
FRAMEWORKS = f"{APP}/Contents/Frameworks"
ELECTRON = f"{FRAMEWORKS}/Electron Framework.framework"
EXEC = f"{APP}/Contents/MacOS/kvalah"
RENDERER = f"{FRAMEWORKS}/kvalah Helper (Renderer).app"


def macho(cpu=0x0100000C, kind=2):
    """A tiny synthetic header and signature structure. It is never run or trusted."""
    directory = struct.pack(">11I", 0xFADE0C02, 48, 0x20001, 2, 0, 44, 0, 0, 0, 0, 0) + b"app\0"
    signature = struct.pack(">5I", 0xFADE0CC0, len(directory) + 20, 1, 0, 20) + directory
    header = struct.pack("<8I", 0xFEEDFACF, cpu, 0, kind, 1, 16, 0, 0)
    return header + struct.pack("<4I", 0x1D, 16, 48, len(signature)) + signature


def fixture():
    entries = {}

    def add(name, data, mode=stat.S_IFREG | 0o644):
        for parent in reversed(PurePosixPath(name).parents):
            if str(parent) != ".":
                entries.setdefault(f"{parent}/", (b"", stat.S_IFDIR | 0o755))
        entries[name] = data, mode

    for suffix in ("", " (GPU)", " (Renderer)", " (Plugin)", "main"):
        label = "kvalah" if suffix == "main" else "kvalah Helper" + suffix
        bundle = APP if suffix == "main" else f"{FRAMEWORKS}/{label}.app"
        identifier = "kvalah.Desktop" if suffix == "main" else "kvalah.Desktop.helper" + suffix
        add(f"{bundle}/Contents/Info.plist", plistlib.dumps({
            "CFBundleExecutable": label, "CFBundlePackageType": "APPL", "CFBundleIdentifier": identifier,
            "CFBundleVersion": "0.10.0", "CFBundleShortVersionString": "0.10.0",
        }))
        add(f"{bundle}/Contents/MacOS/{label}", macho(), stat.S_IFREG | 0o755)
    add(f"{APP}/Contents/Resources/app/package.json", json.dumps({"version": VERSION}).encode())
    add(f"{ELECTRON}/Versions/A/Electron Framework", macho(kind=6), stat.S_IFREG | 0o755)
    add(f"{ELECTRON}/Versions/Current", b"A", stat.S_IFLNK | 0o755)
    add(f"{ELECTRON}/Electron Framework", b"Versions/Current/Electron Framework", stat.S_IFLNK | 0o755)
    for name in ("Resources", "Libraries", "Helpers"):
        add(f"{ELECTRON}/Versions/A/{name}/fixture", b"fixture")
        add(f"{ELECTRON}/{name}", f"Versions/Current/{name}".encode(), stat.S_IFLNK | 0o755)
    return entries


class ArchiveTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.path = Path(self.temp.name) / "app.zip"
        self.entries = fixture()

    def build(self, zip_system=3):
        with zipfile.ZipFile(self.path, "w") as bundle:
            for name, (data, mode) in self.entries.items():
                entry = zipfile.ZipInfo(name)
                entry.create_system = zip_system
                entry.external_attr = mode << 16
                bundle.writestr(entry, data)
        return inspect(self.path, VERSION, "arm64")

    def test_good_archive(self):
        result = self.build()
        self.assertEqual(result["helper_bundles"], 4)
        self.assertEqual(result["mach_o"][EXEC]["mode"], "0o755")
        self.assertTrue(result["mach_o"][EXEC]["signature"]["ad_hoc"])
        self.assertEqual(result["symlinks"], 5)

    def test_incorrect_executable_in_plist(self):
        name = f"{APP}/Contents/Info.plist"
        data, mode = self.entries[name]
        plist = plistlib.loads(data)
        plist["CFBundleExecutable"] = "Electron"
        self.entries[name] = plistlib.dumps(plist), mode
        with self.assertRaisesRegex(ValueError, "CFBundleExecutable"):
            self.build()

    def test_wrong_cpu_and_executable_mode(self):
        self.entries[EXEC] = macho(0x01000007), stat.S_IFREG | 0o755
        with self.assertRaisesRegex(ValueError, "Wrong Mach-O architecture"):
            self.build()
        self.entries[EXEC] = macho(), stat.S_IFREG | 0o644
        with self.assertRaisesRegex(ValueError, "Missing execute permission"):
            self.build()

    def test_lost_framework_link(self):
        self.entries[f"{ELECTRON}/Versions/Current"] = b"A", stat.S_IFREG | 0o644
        with self.assertRaisesRegex(ValueError, "Versions/Current link"):
            self.build()

    def test_missing_helper_and_windows_metadata(self):
        with self.assertRaisesRegex(ValueError, "Missing Unix type or permissions"):
            self.build(zip_system=0)
        self.entries = {key: value for key, value in self.entries.items() if not key.startswith(RENDERER)}
        with self.assertRaisesRegex(ValueError, "Missing Electron Helper"):
            self.build()

    @unittest.skipUnless(os.name == "posix", "Unix extraction test")
    def test_actual_extracted_modes_and_symlink(self):
        self.build()
        unpacked = Path(self.temp.name) / "unpacked"
        for name, (data, mode) in self.entries.items():
            file = unpacked / name
            if stat.S_ISDIR(mode):
                file.mkdir(parents=True, exist_ok=True)
            elif stat.S_ISLNK(mode):
                file.symlink_to(data.decode())
                continue
            else:
                file.write_bytes(data)
            file.chmod(stat.S_IMODE(mode))
        self.assertTrue(inspect(self.path, VERSION, "arm64", unpacked / APP)["extracted_tree_verified"])
        (unpacked / EXEC).chmod(0o644)
        with self.assertRaisesRegex(ValueError, "Unix permissions changed"):
            inspect(self.path, VERSION, "arm64", unpacked / APP)
        (unpacked / EXEC).chmod(0o755)
        link = unpacked / ELECTRON / "Versions/Current"
        link.unlink()
        link.write_text("A", encoding="utf8")
        with self.assertRaisesRegex(ValueError, "Unix file type changed"):
            inspect(self.path, VERSION, "arm64", unpacked / APP)


if __name__ == "__main__":
    unittest.main()
