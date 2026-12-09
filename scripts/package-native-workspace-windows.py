"""Verify and package the standalone x64 Workspace in an isolated output directory."""

import hashlib
import json
import struct
import sys
import tarfile
import zipfile
from pathlib import Path

out, ui, service, third_party = [Path(arg).resolve() for arg in sys.argv[1:]]
source = json.loads((out / "build-source.json").read_text(encoding="utf-8"))
stem = "kvalah-0.10.0-v8-" + source["candidate_tree"][:12]


def sha(data):
    return hashlib.sha256(data).hexdigest()


def assert_amd64(data):
    assert data[:2] == b"MZ"
    header = struct.unpack_from("<I", data, 0x3C)[0]
    assert struct.unpack_from("<4sH", data, header) == (b"PE\0\0", 0x8664)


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
files["resources/package.json"] = b'{"version":"0.10.0","channel":"candidate","runtime":"local_chat"}\n'
files["START.txt"] = (
    "Kvalah Workspace 0.10.0 candidate\r\n"
    "Extract this ZIP and run Kvalah.exe. Windows x64 requires Microsoft Edge WebView2 Runtime.\r\n"
    "This candidate opens a separate local-chat profile under LocalAppData.\r\n"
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
    "mode": "local_chat",
    "signature": "unsigned_candidate",
    "files": {name: sha(data) for name, data in sorted(files.items())},
}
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
print(json.dumps({
    "archive": destination.name, "archive_sha256": sha(destination.read_bytes()),
    "tree": source["candidate_tree"], "profile": "release", "files_checked": len(files),
    "ui_sha256": sha(files["Kvalah.exe"]), "service_sha256": sha(files["kvalah-desktop.exe"]),
    "license_packages": len(notice_inventory["packages"]), "missing_notice_text": notice_inventory["missing_notice_text"],
}, indent=2))
