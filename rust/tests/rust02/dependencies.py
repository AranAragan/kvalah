"""Audit the exact locked graph, license notices, features and RustSec snapshot.

Run with the Rust toolchain and cached advisory DB already prepared. Only the
optional retrieval of commit-pinned upstream notice files needs network.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tomllib
from urllib.request import urlopen
from zipfile import ZipFile, ZipInfo, ZIP_DEFLATED

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "parity"))
from dependencies import build_sbom, portable

TARGETS = ("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "aarch64-apple-darwin")
NOTICE_NAME = re.compile(r"^(?:licen[cs]e|copying|notice|copyright|authors)(?:[._-].*)?$", re.I)
# Published crates omit some upstream notices. Each Cargo revision is checked
# against the registry archive's own .cargo_vcs_info.json.
SUPPLEMENTS = {
    "asn1-rs-impl": ("rusticata/asn1-rs", "a20e5f7319c896737ad0f2557037817b91ad854f", {
        "LICENSE-APACHE": "a60eea817514531668d7e00765731449fe14d059d3249e0bc93b36de45f759f2",
        "LICENSE-MIT": "a5c61b93b6ee1d104af9920cf020ff3c7efe818e31fe562c72261847a728f513"}),
    "valuable": ("tokio-rs/valuable", "9efc29b6e58cef28f6566a47aa7e142a55fead77", {
        "LICENSE": "ed60d479b8fd1f64e9cbc3de449a16a53ac1b3d1b6aeb9bf9d190a8e93061b44"}),
    "libfuzzer-sys": ("rust-fuzz/libfuzzer", "719e4efb9b8857ebaa782ae59376c8cbb78fed0f", {
        "LLVM-LICENSE.TXT": "8d85c1057d742e597985c7d4e6320b015a9139385cff4cbae06ffc0ebe89afee"}),
}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def write(path, data):
    path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def notices(meta, lock, cache, supplements, output, fetch):
    recorded = []
    texts = {}
    by_id = {(p["name"], p["version"]): p for p in meta["packages"]}
    for entry in lock["package"]:
        if "checksum" not in entry:
            continue
        name, version = entry["name"], entry["version"]
        file = cache / f"{name}-{version}.crate"
        with file.open("rb") as f:
            if hashlib.file_digest(f, "sha256").hexdigest() != entry["checksum"]:
                raise ValueError(f"registry archive mismatch: {name} {version}")
        sources = {}
        with tarfile.open(file, "r:gz") as archive:
            for member in archive:
                if member.isfile() and NOTICE_NAME.fullmatch(Path(member.name).name):
                    if member.size > 2 << 20:
                        raise ValueError(f"oversize notice: {member.name}")
                    data = archive.extractfile(member).read()
                    key = sha(data)
                    texts[key] = data
                    sources[member.name.split("/", 1)[1]] = key
            if name in SUPPLEMENTS:
                repo, commit, files = SUPPLEMENTS[name]
                info = json.load(archive.extractfile(f"{name}-{version}/.cargo_vcs_info.json"))
                if info["git"]["sha1"] != commit:
                    raise ValueError(f"upstream notice revision changed: {name} {version}")
                for leaf, expected in files.items():
                    url = f"https://raw.githubusercontent.com/{repo}/{commit}/{leaf}"
                    if name == "libfuzzer-sys":
                        # COMMIT in that crate's pinned update-libfuzzer.sh.
                        url = "https://raw.githubusercontent.com/llvm/llvm-project/a47b42eb9f9b302167b4fc413e6c92798d65dd0b/llvm/LICENSE.TXT"
                    local = supplements / f"{name}-{leaf}"
                    if not local.is_file() and fetch:
                        supplements.mkdir(parents=True, exist_ok=True)
                        with urlopen(url, timeout=30) as stream:
                            data = stream.read((1 << 20) + 1)
                        if sha(data) != expected:
                            raise ValueError(f"upstream notice checksum mismatch: {url}")
                        local.write_bytes(data)
                    data = local.read_bytes()
                    if sha(data) != expected:
                        raise ValueError(f"cached notice checksum mismatch: {local.name}")
                    texts[expected] = data
                    sources[url] = expected
        if not sources:
            raise ValueError(f"no license notices for {name}@{version}")
        pkg = by_id[name, version]
        recorded.append({"name": name, "version": version, "spdx": pkg["license"],
                         "archive_sha256": entry["checksum"], "notice_files": sources})
    with ZipFile(output / "third-party-notices.zip", "w", ZIP_DEFLATED) as bundle:
        for key, data in sorted(texts.items()):
            bundle.writestr(ZipInfo(f"texts/{key}.txt"), data, compress_type=ZIP_DEFLATED)
        bundle.writestr(ZipInfo("index.json"), json.dumps(recorded, ensure_ascii=False, indent=2), compress_type=ZIP_DEFLATED)
    with ZipFile(output / "third-party-notices.zip") as bundle:
        for crate in json.loads(bundle.read("index.json")):
            for expected in crate["notice_files"].values():
                if sha(bundle.read(f"texts/{expected}.txt")) != expected:
                    raise ValueError(f"notice verification failed for {crate['name']}")
    return recorded


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("output", type=Path)
    args.add_argument("--cargo-deny", default="cargo-deny")
    args.add_argument("--cargo-home", type=Path, default=Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")))
    args.add_argument("--notices-cache", type=Path, required=True)
    args.add_argument("--fetch-notices", action="store_true")
    args = args.parse_args()
    root = Path(__file__).resolve().parents[2]
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    home = args.cargo_home.resolve()
    locations = [(root.parent, "$CHECKOUT"), (home, "$CARGO_HOME"), (out, "$EVIDENCE")]
    lockfile = root / "Cargo.lock"
    lock_bytes = lockfile.read_bytes()
    lock = tomllib.loads(lock_bytes.decode())

    def run(*cmd):
        return subprocess.run(cmd, cwd=root, capture_output=True, check=True).stdout.decode("utf-8")

    meta = json.loads(run("cargo", "metadata", "--offline", "--locked", "--all-features", "--format-version", "1"))
    sbom, graph, duplicates = build_sbom(meta, lock)
    sbom["metadata"]["component"].update({"name": "Kvalah RUST-02", "bom-ref": "kvalah-rust02"})
    sbom["dependencies"][0]["ref"] = "kvalah-rust02"
    for component in sbom["components"]:
        if component["name"] == "kvalah-daemon":
            component["type"] = "application"
    by_id = {p["bom-ref"] for p in sbom["components"]}
    if len(by_id) != len(lock["package"]) or len(graph) != len(by_id):
        raise ValueError("metadata/SBOM/lock package set differs")
    for dep in sbom["dependencies"]:
        if not set(dep["dependsOn"]).issubset(by_id):
            raise ValueError(f"unresolved SBOM dependency: {dep['ref']}")
    write(out / "sbom.cdx.json", sbom)
    write(out / "cargo-graph.json", graph)
    features = {}
    for target in TARGETS:
        tree = run("cargo", "tree", "--workspace", "--locked", "--offline", "--target", target, "-e", "features")
        path = out / f"cargo-features-{target}.txt"
        path.write_text(portable(tree, locations), encoding="utf-8")
        features[target] = path.name
    cache_dir = next((home / "registry/cache").glob("index.crates.io-*"))
    n = notices(meta, lock, cache_dir, args.notices_cache, out, args.fetch_notices)
    db = next((home / "advisory-dbs").glob("advisory-db-*/.git")).parent
    rev = run("git", "-C", str(db), "rev-parse", "HEAD").strip()
    date = run("git", "-C", str(db), "log", "-1", "--format=%cI").strip()
    deny_cmd = [args.cargo_deny, "--format", "json", "--locked", "--offline", "--all-features", "check"]
    deny = subprocess.run(deny_cmd, cwd=root, capture_output=True)
    logs = [json.loads(line) for line in (deny.stdout + deny.stderr).decode("utf-8").splitlines() if line.strip()]
    summary = next((x["fields"] for x in logs if x.get("type") == "summary"), {})
    (out / "cargo-deny.jsonl").write_text("".join(json.dumps(portable(x, locations), ensure_ascii=False) + "\n" for x in logs), encoding="utf-8")
    status = "PASS" if deny.returncode == 0 and set(summary) == {"advisories","licenses","sources","bans"} and all(s["errors"] == 0 for s in summary.values()) else "FAIL"
    diagnostics = [{"code": x["fields"].get("code"), "severity": x["fields"].get("severity"), "message": x["fields"].get("message")} for x in logs if x.get("type") == "diagnostic" and x["fields"].get("severity") in {"warning","error"}]
    msrvs = [p["declared_msrv"] for p in graph if p["declared_msrv"]]
    before = sha(lock_bytes)
    if before != sha(lockfile.read_bytes()):
        raise ValueError("Cargo.lock changed during the audit")
    shutil.copyfile(lockfile, out / "Cargo.lock")
    result = {"status":status,"cargo_lock_sha256":before,"packages":len(graph),"registry_checksums_verified":len(n),
              "workspace_members": sorted(p["name"] for p in graph if p["workspace_member"]),
              "sbom":"sbom.cdx.json","dependency_inventory":"cargo-graph.json","licenses": sorted({p["license"] for p in graph}),
              "notices":"third-party-notices.zip","default_build_features_by_target":features,"multiple_versions":duplicates,
              "inventory_scope":"All locked workspace features, including optional fuzz-driver dependencies.",
              "highest_declared_msrv":max(msrvs,key=lambda s:tuple(map(int,s.split(".")))),
              "undeclared_msrv":[p["name"] for p in graph if not p["declared_msrv"]],
              "actual_msrv":"See independent native build/test evidence. Manifest declarations alone do not establish MSRV.",
              "cargo_deny":run(args.cargo_deny, "--version").strip(),"advisory_revision":rev,"advisory_commit_date":date,
              "advisory_db":"https://github.com/RustSec/advisory-db/tree/"+rev,"result":summary,"diagnostics":diagnostics,
              "policy":"deny.toml","policy_sha256":sha((root/"deny.toml").read_bytes()),"advisory_exceptions":tomllib.loads((root/"deny.toml").read_text())["advisories"].get("ignore",[]),
              "vendored_notice_review":{"libfuzzer-sys@0.4.13":"The manifest and README declare NCSA for vendored code; 55 bundled source headers identify Apache-2.0 WITH LLVM-exception. Full LLVM notice at the vendored upstream revision includes both texts. Scope is optional fuzz instrumentation."}}
    write(out / "dependency-audit.json", result)
    write(out / "license-notices.json", {
        "purpose":"Distribution inputs for the later packaging gate. The current stage produces no user release.",
        "archive":"third-party-notices.zip","sha256":sha((out/"third-party-notices.zip").read_bytes()),
        "index":"index.json maps crate name/version, registry SHA-256 and original filenames to exact notice text bytes.",
        "registry_packages":len(n),"notice_entries":sum(len(p["notice_files"]) for p in n),
        "isc":"Preserve the copyright, permission and disclaimer text in the distributed copies of the covered software.",
        "ring":"Ship complete notices including LICENSE-BoringSSL, LICENSE-other-bits and nested third-party notices.",
        "optional_fuzz":"For distribution of libfuzzer-sys sources or its fuzz runtime, retain the Rust wrapper notices, vendored source notices and the full LLVM license containing the historical NCSA text and current exceptions.",
        "release_check":"Select dependencies of the shipped features and target. Preserve their exact license and copyright notices in the installer or accompanying materials as their terms require; the index also covers build/test dependencies.",
        "sources":["https://spdx.org/licenses/ISC.html", "https://spdx.org/licenses/NCSA.html",
                   "https://github.com/briansmith/ring/blob/main/LICENSE",
                   "https://github.com/llvm/llvm-project/blob/a47b42eb9f9b302167b4fc413e6c92798d65dd0b/llvm/LICENSE.TXT"]})
    print(json.dumps({"status":status,"packages":len(graph),"lock":before,"summary":summary}))
    return 0 if status == "PASS" else 1


if __name__ == "__main__":
    raise SystemExit(main())
