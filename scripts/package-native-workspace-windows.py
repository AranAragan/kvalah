"""Verify and package the standalone x64 Workspace in an isolated output directory."""

import hashlib
import json
import subprocess
import struct
import sys
import tarfile
import zipfile
from pathlib import Path

out, ui, service, third_party = [Path(arg).resolve() for arg in sys.argv[1:]]
source = json.loads((out / "build-source.json").read_text(encoding="utf-8"))
stem = f"kvalah-0.10.0-v{source['build']}-" + source["candidate_tree"][:12]
symbols = sorted(set(ui.parent.glob("*.pdb")) | set(service.parent.glob("*.pdb")))
audit = out / "windows-binary-hygiene.json"
subprocess.run(
    [sys.executable, str(Path(__file__).with_name("audit-native-workspace-binaries.py")),
     "--report", str(audit), str(ui), str(service), *map(str, symbols)],
    check=True,
)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def assert_amd64(data):
    assert data[:2] == b"MZ"
    header = struct.unpack_from("<I", data, 0x3C)[0]
    assert struct.unpack_from("<4sH", data, header) == (b"PE\0\0", 0x8664)
    assert "ProductVersion\0".encode("utf-16-le") in data
    assert "0.10.0\0".encode("utf-16-le") in data


files = {"Kvalah.exe": ui.read_bytes(), "kvalah-desktop.exe": service.read_bytes()}
for binary in files.values():
    assert_amd64(binary)
exported = out / source["source_archive"]
with exported.open("rb") as stream:
    assert hashlib.file_digest(stream, "sha256").hexdigest() == source["source_sha256"]
with tarfile.open(exported, "r:gz") as archive:
    files["LICENSE"] = archive.extractfile("LICENSE").read()
    assert sha(files["LICENSE"]) == source["license_sha256"]
    files["historical-licenses/kvalah/LICENSE-MIT"] = archive.extractfile("LICENSE-MIT").read()
    for document in ("README.md", "README.ru.md", "docs/WORKSPACE-RELEASE.md"):
        files[document] = archive.extractfile(document).read()
    for member in archive:
        if member.isfile() and member.name.startswith("public/i18n/") and member.name.endswith(".json"):
            files["resources/" + member.name] = archive.extractfile(member).read()
files["resources/package.json"] = b'{"version":"0.10.0","channel":"candidate","runtime":"rust_workspace"}\n'
files["START.txt"] = (
    "Kvalah Workspace 0.10.0 candidate\r\n"
    "Extract this ZIP and run Kvalah.exe. Windows x64 requires Microsoft Edge WebView2 Runtime.\r\n"
    "The candidate starts in local chat. See docs/WORKSPACE-RELEASE.md for registered profiles.\r\n"
    "Source tree " + source["candidate_tree"] + "\r\n"
).encode()

for entry in sorted(third_party.rglob("*")):
    if entry.is_file():
        name = "third-party/" + entry.relative_to(third_party).as_posix()
        files[name] = entry.read_bytes()
notice_inventory = json.loads(files["third-party/dependencies.json"])
manifest = {
    **source,
    "revision": source["candidate_tree"],
    "tree": source["candidate_tree"],
    "target": "x86_64-pc-windows-msvc",
    "profile": "release",
    "modes": ["local_chat", "registered_storage"],
    "signature": "unsigned_candidate",
    "files": {name: sha(data) for name, data in sorted(files.items())},
}
files["BINARY-HYGIENE.json"] = audit.read_bytes()
manifest["files"]["BINARY-HYGIENE.json"] = sha(files["BINARY-HYGIENE.json"])
files["BUILD-MANIFEST.json"] = (json.dumps(manifest, indent=2) + "\n").encode()
destination = out / (stem + "-win-x64.zip")
with zipfile.ZipFile(destination, "w", zipfile.ZIP_DEFLATED, compresslevel=5) as archive:
    for name, data in sorted(files.items()):
        archive.writestr(name, data)
with zipfile.ZipFile(destination) as archive:
    assert sorted(archive.namelist()) == sorted(files)
    for name, data in files.items():
        assert sha(archive.read(name)) == sha(data), name
    assert b"--lab-webview-port" not in archive.read("Kvalah.exe")
subprocess.run(
    [sys.executable, str(Path(__file__).with_name("audit-native-workspace-package.py")),
     str(destination), "--target", "win-x64", "--report", str(out / "BUILD-MANIFEST.win-x64.json")],
    check=True,
)
print(json.dumps({
    "archive": destination.name, "archive_sha256": sha(destination.read_bytes()),
    "tree": source["candidate_tree"], "profile": "release", "files_checked": len(files),
    "ui_sha256": sha(files["Kvalah.exe"]), "service_sha256": sha(files["kvalah-desktop.exe"]),
    "license_packages": len(notice_inventory["packages"]), "missing_notice_text": notice_inventory["missing_notice_text"],
}, indent=2))
