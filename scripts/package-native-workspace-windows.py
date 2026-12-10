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
release_candidate = f"0.10.0-rc.{source['build']}"
stem = f"kvalah-{release_candidate}-{source['candidate_tree'][:12]}"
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
    optional_header = header + 24
    if struct.unpack_from("<H", data, optional_header)[0] != 0x20B:
        raise ValueError("expected a PE32+ optional header")
    # The PE security data directory points at an embedded Authenticode table.
    # A signed input must use the separately reviewed signing distribution flow.
    if struct.unpack_from("<II", data, optional_header + 112 + 4 * 8) != (0, 0):
        raise ValueError("embedded PE certificate table in an UNSIGNED portable candidate")
    assert "ProductVersion\0".encode("utf-16-le") in data
    assert "0.10.0\0".encode("utf-16-le") in data


files = {"Kvalah.exe": ui.read_bytes(), "kvalah-desktop.exe": service.read_bytes()}
for binary in files.values():
    assert_amd64(binary)
exported = out / source["source_archive"]
with exported.open("rb") as stream:
    if hashlib.file_digest(stream, "sha256").hexdigest() != source["source_sha256"]:
        raise ValueError("Source archive SHA-256 does not match the build metadata")
with tarfile.open(exported, "r:gz") as archive:
    files["LICENSE"] = archive.extractfile("LICENSE").read()
    assert sha(files["LICENSE"]) == source["license_sha256"]
    files["historical-licenses/kvalah/LICENSE-MIT"] = archive.extractfile("LICENSE-MIT").read()
    for document in ("README.md", "README.ru.md", "docs/WORKSPACE-RELEASE.md"):
        files[document] = archive.extractfile(document).read()
    for member in archive:
        if member.isfile() and member.name.startswith("public/i18n/") and member.name.endswith(".json"):
            files["resources/" + member.name] = archive.extractfile(member).read()
files["resources/package.json"] = (
    '{"version":"0.10.0","channel":"rc","runtime":"rust_workspace","distribution":"windows-unsigned-portable"}\n'
).encode()
files["START.txt"] = (
    f"Kvalah Workspace {release_candidate} - UNSIGNED portable / Windows x64\r\n"
    "Release source: https://github.com/AranAragan/kvalah/releases\r\n"
    "Confirm the approved release and SHA256SUMS.txt before extracting. No trusted Authenticode publisher is asserted.\r\n"
    "Windows SmartScreen or organizational policy may block this package. Follow the platform's security guidance.\r\n"
    "The portable application requires Microsoft Edge WebView2 Runtime. Start Kvalah.exe from the extracted directory.\r\n"
    "Local Chat, GGUF, Agent and registered Storage are available for candidate testing. See README and the compatibility guide.\r\n"
    "Updates use separate checked downloads. Keep the existing installation and profile while testing.\r\n"
    "Source tree " + source["candidate_tree"] + "\r\n"
    "Портативная сборка без Authenticode-подписи. Проверьте SHA-256 и состояние приёмки. SmartScreen может заблокировать запуск.\r\n"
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
    "distribution_channel": "windows-unsigned-portable",
    "release_candidate": release_candidate,
    "files": {name: sha(data) for name, data in sorted(files.items())},
}
files["BINARY-HYGIENE.json"] = audit.read_bytes()
manifest["files"]["BINARY-HYGIENE.json"] = sha(files["BINARY-HYGIENE.json"])
files["BUILD-MANIFEST.json"] = (json.dumps(manifest, indent=2) + "\n").encode()
destination = out / (stem + "-win-x64-UNSIGNED.zip")
with zipfile.ZipFile(destination, "x", zipfile.ZIP_DEFLATED, compresslevel=5) as archive:
    for name, data in sorted(files.items()):
        archive.writestr(name, data)
with zipfile.ZipFile(destination) as archive:
    assert sorted(archive.namelist()) == sorted(files)
    for name, data in files.items():
        assert sha(archive.read(name)) == sha(data), name
    assert b"--lab-webview-port" not in archive.read("Kvalah.exe")
subprocess.run(
    [sys.executable, str(Path(__file__).with_name("audit-native-workspace-package.py")),
     str(destination), "--target", "win-x64", "--gate", "technical-package", "--report", str(out / "BUILD-MANIFEST.win-x64.json"),
     "--approved-notices", str(third_party), "--source-archive", str(exported)],
    check=True,
)
print(json.dumps({
    "archive": destination.name, "archive_sha256": sha(destination.read_bytes()),
    "tree": source["candidate_tree"], "profile": "release", "files_checked": len(files),
    "ui_sha256": sha(files["Kvalah.exe"]), "service_sha256": sha(files["kvalah-desktop.exe"]),
    "license_packages": len(notice_inventory["packages"]), "missing_notice_text": notice_inventory["missing_notice_text"],
}, indent=2))
