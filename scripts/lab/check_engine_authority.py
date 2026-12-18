"""Run against newly created private QA profiles only, no GPU or network I/O."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

normal, lab, source, root, evidence = map(Path, sys.argv[1:])
host = Path(os.environ["KVALAH_LAB_AUTHORITY_DIR"])
assert (host / ".kvalah-authority-lab").read_bytes() == b"kvalah-host-lab/1"
def digest(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()

original = (source / "engine02.json").read_bytes()
leaf = source / "leaf.der"
counter = 0


def snapshot(p):
    return {f.name: digest(f) for f in p.iterdir() if f.is_file()}


def attempt(name, path, *args, ok=False, exe=lab, env=None):
    before = snapshot(path)
    state = [(host / n) for n in ("compute-budget-v1.json", "resource-ownership.json")]
    fences = list(map(digest, state))
    r = subprocess.run([exe, path, *args], capture_output=True, timeout=12, env=env)
    stable = before == snapshot(path)
    outcome = {"case": name, "exit": r.returncode, "expected_success": ok, "binary": digest(exe),
               "unchanged": stable, "pool_unchanged": fences == list(map(digest, state)),
               "error_sha256": hashlib.sha256(r.stderr).hexdigest()}
    with evidence.open("a", encoding="utf-8") as file:
        file.write(json.dumps(outcome)+"\n")
    assert outcome["pool_unchanged"] and (r.returncode == 0) == ok and (stable or ok), name


def fresh():
    global counter
    counter += 1
    p = root / ("check-"+str(counter))
    assert p.is_dir() and not list(p.iterdir())
    (p / "engine02.json").write_bytes(original)
    shutil.copyfile(leaf, p / "leaf.der")
    return p


def marked():
    p = fresh()
    shutil.copyfile(source / ".kvalah-desktop-lab", p / ".kvalah-desktop-lab")
    return p


def consent(p, ttl="90"):
    return ["--engine-consent", digest(p/"engine02.json"), digest(leaf), "en-prefix/2", ttl]


p = fresh()
attempt("no profile marker", p, *consent(p))
(p / ".kvalah-desktop-lab").write_bytes((source / ".kvalah-desktop-lab").read_bytes()[:-1])
attempt("truncated profile marker", p, *consent(p))
p = marked()
attempt("ordinary consent", p, *consent(p), exe=normal)
attempt("missing permission", p, "--engine-prefix")
attempt("unexpected scope", p, *consent(p)[:3], "train", "90")
attempt("different identity", p, "--engine-consent", digest(p/"engine02.json"), digest(p/"engine02.json"), "en-prefix/2", "90")
key = "KVALAH_LAB_AUTHORITY_DIR"
absent = dict(os.environ)
del absent[key]
attempt("no root", p, *consent(p), env=absent)
attempt("empty root", p, *consent(p), env={**absent, key: ""})
other = marked()
attempt("no authority marker", p, *consent(p), env={**absent, key: str(other)})
(other / ".kvalah-authority-lab").write_bytes((host / ".kvalah-authority-lab").read_bytes()[:-1])
attempt("truncated authority marker", p, *consent(p), env={**absent, key: str(other)})
attempt("enroll", p, *consent(p), ok=True)
attempt("validated", p, "--engine-status", ok=True)
attempt("ordinary prefix", p, "--engine-prefix", exe=normal)
attempt("ordinary pair", p, "--pair-run", exe=normal)
for flag in ("--engine-worker", "--engine-plan", "--engine-boundary", "--engine-transfer",
             "--engine-deliver", "--engine-inspect", "--engine-status", "--engine-stop",
             "--pair-guardian", "--pair-compute"):
    attempt("ordinary "+flag, p, flag, exe=normal)
for flag in ("--engine-worker", "--engine-transfer", "--engine-inspect", "--engine-deliver"):
    attempt("prefix lacks "+flag, p, flag)
clone = marked()
for f in ("host-binding-v1.json", "engine-consent-v2.json"):
    shutil.copyfile(p / f, clone / f)
attempt("copied consent", clone, "--engine-status")
attempt("stop wrong profile", clone, "--engine-stop")
(p / "engine02.json").write_bytes(original+b"\n")
attempt("changed assignment", p, "--engine-status")
(p / "engine02.json").write_bytes(original)
attempt("owner stop", p, "--engine-stop", ok=True)
attempt("revoked before start", p, "--engine-prefix")
attempt("idempotent stop", p, "--engine-stop", ok=True)
p = marked()
attempt("short lease", p, *consent(p, "1"), ok=True)
time.sleep(1.1)
attempt("expired lease", p, "--engine-status")
attempt("stop after expiry", p, "--engine-stop", ok=True)
print("checked", len(evidence.read_text().splitlines()))