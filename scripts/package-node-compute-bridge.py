"""Create the optional Windows Node Compute migration companion from pinned Electron."""
import hashlib
import json
import sys
import zipfile
from pathlib import Path, PurePosixPath

output, electron = [Path(arg).resolve() for arg in sys.argv[1:]]
source = json.loads((output / "build-source.json").read_text(encoding="utf-8"))
repo = Path(__file__).resolve().parents[1]
package = json.loads((repo / "package-lock.json").read_text(encoding="utf-8"))
version = package["packages"]["node_modules/electron"]["version"]
with electron.open("rb") as binary:
    runtime_hash = hashlib.file_digest(binary, "sha256").hexdigest()
assert version == "45.4.1" and runtime_hash == (
    "2ba6223afa9121f42831fefe92c434334907540165294fc56697449d12e7cfe9"
), "Electron Windows x64 distribution is not the pinned archive"

stem = "kvalah-0.10.0-v" + str(source["build"]) + "-" + source["candidate_tree"][:12]
archive = output / (stem + "-node-bridge-win-x64.zip")
records = {}
with zipfile.ZipFile(electron) as upstream, zipfile.ZipFile(archive, "x", zipfile.ZIP_DEFLATED) as result:
    names = upstream.namelist()
    assert len(names) == len(set(names))
    for member in upstream.infolist():
        if member.is_dir():
            continue
        name = PurePosixPath(member.filename)
        assert not name.is_absolute() and ".." not in name.parts and "\\" not in member.filename
        assert name.parts[0] != "app", "unexpected runtime application payload"
        output_name = "node-bridge/" + name.as_posix()
        with upstream.open(member) as original, result.open(output_name, "w") as copied:
            digest = hashlib.sha256()
            while chunk := original.read(1 << 20):
                digest.update(chunk)
                copied.write(chunk)
        records[output_name] = digest.hexdigest()
    assert all("node-bridge/" + name in records for name in ("electron.exe", "LICENSE", "LICENSES.chromium.html"))
    for name, data in {
        "node-bridge/app/package.json": b'{"name":"kvalah-node-compute-bridge","version":"0.10.0","main":"main.cjs"}\n',
        "node-bridge/app/main.cjs": (repo / "scripts/node-compute-bridge.cjs").read_bytes(),
        "node-bridge/app/LICENSE": (repo / "LICENSE").read_bytes(),
    }.items():
        result.writestr(name, data)
        records[name] = hashlib.sha256(data).hexdigest()
    result.writestr("NODE-BRIDGE-MANIFEST.json", json.dumps({
        "candidate_commit": source["candidate_commit"], "candidate_tree": source["candidate_tree"],
        "signature": "candidate_companion", "role": "one_time_windows_dpapi",
        "electron_version": version, "electron_input_sha256": runtime_hash,
        "files": records,
    }, indent=2) + "\n")
with zipfile.ZipFile(archive) as result:
    assert set(result.namelist()) == set(records) | {"NODE-BRIDGE-MANIFEST.json"}
    for name, digest in records.items():
        with result.open(name) as entry:
            assert hashlib.file_digest(entry, "sha256").hexdigest() == digest, name
print(archive.name)
