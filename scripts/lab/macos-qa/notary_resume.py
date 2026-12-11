#!/usr/bin/env python3
"""Resume an owner-controlled lab notarization without changing the public release gate."""
import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import uuid


PROFILE = "kvalah-notary"
APP = "Kvalah Workspace.app"
SHA256 = re.compile(r"[a-f0-9]{64}")


class NotaryError(RuntimeError):
    pass


def read_json(path):
    if path.is_symlink():
        raise NotaryError(f"Refusing a symbolic-link receipt: {path.name}")
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path, value):
    pending = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as stream:
            pending = Path(stream.name)
            json.dump(value, stream, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(pending, path)
        if os.name == "posix":
            fd = os.open(path.parent, os.O_RDONLY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
    finally:
        if pending is not None:
            pending.unlink(missing_ok=True)


def file_digest(path):
    if not path.is_file() or path.is_symlink():
        raise NotaryError(f"Expected a regular file: {path.name}")
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def submission_id(text):
    return str(uuid.UUID(text))


def verify_apple_record(info, log, identifier, input_sha):
    if (info.get("id") != identifier or log.get("jobId") != identifier
            or info.get("status") != "Accepted" or log.get("status") != "Accepted"
            or log.get("statusCode") != 0 or log.get("sha256") != input_sha or log.get("issues")):
        raise NotaryError("Apple receipt does not authenticate these exact input bytes")


def run(*args, timeout=60, capture=True):
    return subprocess.run(args, check=True, timeout=timeout, text=True, capture_output=capture).stdout


def notary_request(action, *args, timeout=20):
    return json.loads(run("/usr/bin/xcrun", "notarytool", action, *args,
                          "--keychain-profile", PROFILE, "--output-format", "json", timeout=timeout))


def local_owner():
    user = run("/usr/bin/id", "-un").strip()
    console = run("/usr/bin/stat", "-f", "%Su", "/dev/console").strip()
    if (user in ("root", "kvalahqa") or user != console or not sys.stdin.isatty() or not sys.stdout.isatty()
            or os.environ.get("SSH_CONNECTION") or os.environ.get("SSH_TTY")):
        raise NotaryError("OS_PERMISSION: run from the local Mac owner Terminal")


def verify_product(app, team, certificate, log=None):
    info = app / "Contents/Info.plist"
    expected = {"CFBundleIdentifier": "org.kvalah.workspace", "CFBundleExecutable": "Kvalah"}
    for key, value in expected.items():
        if run("/usr/bin/plutil", "-extract", key, "raw", "-o", "-", str(info)).strip() != value:
            raise NotaryError(f"Unexpected {key}")
    run("/usr/bin/codesign", "--verify", "--deep", "--strict", str(app))
    signatures = {}
    for item in (app, app / "Contents/MacOS/kvalah-desktop"):
        authority = f'anchor apple generic and certificate leaf = H"{certificate}"'
        run("/usr/bin/codesign", "--verify", "--strict", f"-R={authority}", str(item))
        description = subprocess.run(
            ("/usr/bin/codesign", "-dv", "--verbose=4", str(item)),
            check=True, capture_output=True, text=True, timeout=30,
        ).stderr
        if not (re.search(r"^Authority=Developer ID Application: ", description, re.M)
                and f"TeamIdentifier={team}" in description.splitlines()
                and re.search(r"^CodeDirectory .*flags=.*\(runtime\)", description, re.M)
                and re.search(r"^Timestamp=.+$", description, re.M)):
            raise NotaryError("Expected notarizable Developer ID signature and timestamp")
        architecture = item / "Contents/MacOS/Kvalah" if item == app else item
        if run("/usr/bin/lipo", "-archs", str(architecture)).strip() != "arm64":
            raise NotaryError("Unexpected executable architecture")
        output = run("/usr/bin/codesign", "-d", "--entitlements", ":-", str(item))
        if output.strip():
            import plistlib
            if plistlib.loads(output.encode()):
                raise NotaryError("Unexpected product entitlements")
        identity = re.search(r"^CDHash=([a-f0-9]{40})$", description, re.M)
        if identity is None:
            raise NotaryError("No code directory hash")
        signatures[item.name] = identity.group(1)
    if log is not None:
        ticket = log.get("ticketContents") or []
        for name, cdhash in signatures.items():
            suffix = f"/{APP}" if name == APP else f"/{APP}/Contents/MacOS/{name}"
            if not any(row.get("arch") == "arm64" and row.get("cdhash") == cdhash
                       and str(row.get("path", "")).endswith(suffix) for row in ticket):
                raise NotaryError("Stapled bundle code identity differs from Apple ticket")
    return signatures


@contextmanager
def locked_state(path):
    import fcntl

    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def resolve_submission(state, saved, selected):
    values = {submission_id(value) for value in (state.get("submission_id"), saved, selected) if value}
    if len(values) > 1:
        raise NotaryError("Existing submission ID differs; inspect both receipts before proceeding")
    return next(iter(values), None)


def await_status(identifier, update):
    observed = None
    for delay in (0, 3, 8):
        if delay:
            time.sleep(delay)
        try:
            observed = notary_request("info", identifier)
        except subprocess.TimeoutExpired:
            continue
        if observed.get("id") != identifier:
            raise NotaryError("Notary returned a different submission ID")
        status = observed.get("status")
        if status == "In Progress":
            update("IN_PROGRESS")
            continue
        if status in ("Accepted", "Invalid", "Rejected"):
            return observed
        raise NotaryError(f"Unrecognized Apple status: {status!r}")
    if observed is not None:
        return observed
    raise NotaryError("Apple status unavailable within the retry budget; resume the same ID")


def resume(args):
    stage = args.stage.resolve(strict=True)
    if (stage != args.stage.absolute() or stage.stat().st_uid != os.getuid()
            or stat.S_IMODE(stage.stat().st_mode) & 0o022):
        raise NotaryError("Use the owner-controlled signing stage")
    if not args.verify_only:
        local_owner()
    repo = stage / "owner-source-final"
    candidate = stage / "package-final/kvalah-0.10.0-candidate-mac-arm64.zip"
    approval = (candidate.parent / "approved.sha256").read_text().strip()
    if not SHA256.fullmatch(approval) or file_digest(candidate) != approval:
        raise NotaryError("Approved ARM64 input does not match the manifest")
    if (run("git", "-C", str(repo), "rev-parse", "HEAD").strip() != args.commit
            or run("git", "-C", str(repo), "rev-parse", "HEAD^{tree}").strip() != args.tree
            or run("git", "-C", str(repo), "status", "--porcelain", "--untracked-files=no").strip()):
        raise NotaryError("The audited candidate source checkout differs")
    trial = stage / "owner-acceptance"
    trial.mkdir(mode=0o700, exist_ok=True)
    if trial.is_symlink() or trial.stat().st_uid != os.getuid() or stat.S_IMODE(trial.stat().st_mode) & 0o077:
        raise NotaryError("Signing state must be private")
    with locked_state(trial / ".rc24-notary.lock"):
        resume_locked(args, stage, repo, candidate, approval, trial)


def resume_locked(args, stage, repo, candidate, approval, trial):
    state_path = trial / "resume-state.json"
    state = read_json(state_path) if state_path.exists() else {}
    submission_path = trial / "submission.json"
    saved = read_json(submission_path).get("id") if submission_path.is_file() else None
    identifier = resolve_submission(state, saved, args.submission_id)
    signed = trial / "signed/notarization-input.zip"
    if not signed.is_file():
        if identifier or args.verify_only or state or signed.parent.exists():
            raise NotaryError("Recover the original signed input before signing")
        if not args.identity or not args.identity.startswith("Developer ID Application: ") or not args.identity.endswith(f"({args.team})"):
            raise NotaryError("The exact Developer ID Application identity is required for new signing")
        os.environ.update(KVALAH_NOTARY_PROFILE=PROFILE, KVALAH_MAC_TEAM_ID=args.team,
                          KVALAH_MAC_CERTIFICATE_SHA1=args.certificate, KVALAH_DEVELOPER_ID=args.identity,
                          KVALAH_PACKAGE_PYTHON=sys.executable)
        # The existing signer explicitly checks stdin/stdout TTY. Leave both attached.
        run("/bin/bash", str(repo / "scripts/owner-sign-native-workspace-mac.sh"), "test-sign",
            args.commit, args.tree, str(candidate), approval, str(signed.parent),
            timeout=240, capture=False)
    signed_sha = file_digest(signed)
    identity = {"commit": args.commit, "tree": args.tree, "candidate_sha256": approval, "input_sha256": signed_sha}
    if state and state.get("identity") != identity:
        raise NotaryError("Signing state was created for a different package")
    state.setdefault("identity", identity)
    state.setdefault("transitions", [])

    def update(phase, **data):
        state.update(data)
        if state.get("phase") != phase:
            state["transitions"].append({"phase": phase, "timestamp": time.time()})
        state["phase"] = phase
        write_json(state_path, state)

    if not state["transitions"]:
        update("SIGNED")
    info_path = trial / "notarization.json"
    log_path = trial / "notarization-log.json"
    if identifier is None:
        if state.get("phase") == "SUBMISSION_UNCERTAIN":
            raise NotaryError("An upload may exist; recover its ID with notarytool history and pass --submission-id")
        if not args.allow_submit or args.verify_only:
            raise NotaryError("No known submission ID; supply the existing ID before using this stage")
        with tempfile.TemporaryDirectory(prefix="verify-input-", dir=trial) as scratch:
            run("/usr/bin/ditto", "-x", "-k", str(signed), scratch)
            verify_product(Path(scratch) / APP, args.team, args.certificate)
        update("SUBMISSION_UNCERTAIN")
        uploaded = notary_request("submit", str(signed), "--no-wait", timeout=150)
        identifier = submission_id(uploaded["id"])
        update("SUBMITTED", submission_id=identifier)
        write_json(submission_path, uploaded)
    elif state.get("submission_id") is None:
        update("SUBMITTED", submission_id=identifier)

    if info_path.is_file() and log_path.is_file():
        info, log = read_json(info_path), read_json(log_path)
        verify_apple_record(info, log, identifier, signed_sha)
    elif args.verify_only:
        raise NotaryError("No locally verified Apple receipt for this ID")
    else:
        info = await_status(identifier, update)
        if info["status"] == "In Progress":
            print(f"APPLE_IN_PROGRESS {identifier}")
            return
        if info["status"] in ("Invalid", "Rejected"):
            update("INVALID")
            raise NotaryError(f"Apple rejected {identifier}")
        log = notary_request("log", identifier)
        verify_apple_record(info, log, identifier, signed_sha)
        write_json(info_path, info)
        write_json(log_path, log)

    final = trial / "Kvalah-0.10.0-rc24-mac-arm64-STAPLED.zip"
    if not final.is_file() and args.verify_only:
        raise NotaryError("The final stapled ZIP is absent; run locally in the owner session")
    with tempfile.TemporaryDirectory(prefix="verify-accepted-", dir=trial) as temporary:
        temp = Path(temporary)
        if not final.is_file():
            update("ACCEPTED")
            run("/usr/bin/ditto", "-x", "-k", str(signed), str(temp / "submitted"))
            app = temp / "submitted" / APP
            verify_product(app, args.team, args.certificate, log)
            run("/usr/bin/xcrun", "stapler", "staple", str(app))
            chosen = temp / final.name
            run("/usr/bin/ditto", "-c", "-k", "--keepParent", str(app), str(chosen))
        else:
            chosen = final
        run("/usr/bin/ditto", "-x", "-k", str(chosen), str(temp / "readback"))
        app = temp / "readback" / APP
        signatures = verify_product(app, args.team, args.certificate, log)
        run("/usr/bin/xcrun", "stapler", "validate", str(app), timeout=40)
        policy = subprocess.run(("/usr/sbin/spctl", "--status"), check=True, capture_output=True, text=True, timeout=30)
        assessment = subprocess.run(("/usr/sbin/spctl", "--assess", "--type", "execute", "--verbose=4", str(app)),
                                    check=True, capture_output=True, text=True, timeout=45)
        if ("assessments enabled" not in policy.stdout + policy.stderr
                or "source=Notarized Developer ID" not in assessment.stdout + assessment.stderr):
            raise NotaryError("Expected Gatekeeper acceptance with assessments enabled")
        final_sha = file_digest(chosen)
        if state.get("final_sha256", final_sha) != final_sha:
            raise NotaryError("Existing final package SHA-256 changed")
        run(sys.executable, "-B", str(repo / "scripts/audit-native-workspace-package.py"), str(chosen),
            "--target", "mac-arm64", "--gate", "technical-package", "--expected-sha256", final_sha,
            "--expected-commit", args.commit, "--expected-tree", args.tree,
            "--approved-notices", str(stage / "notices-final"),
            "--source-archive", str(stage / "rc24-final-source.tar.gz"),
            "--report", str(temp / "audit.json"), timeout=90)
        if chosen != final:
            os.replace(chosen, final)
    if state.get("phase") != "FINAL_PACKAGE_VERIFIED":
        phases = {item["phase"] for item in state["transitions"]}
        for phase in ("ACCEPTED", "STAPLED", "GATEKEEPER_PASS"):
            if phase not in phases:
                update(phase)
        update("FINAL_PACKAGE_VERIFIED", final_sha256=final_sha, code_directory_hashes=signatures)
    print(json.dumps(state, indent=2))


def generate_command(args):
    stage = args.stage.resolve(strict=True)
    script = Path(__file__).resolve()
    values = [sys.executable, str(script), "--stage", str(stage), "--commit", args.commit,
              "--tree", args.tree, "--team", args.team, "--certificate", args.certificate]
    if args.identity:
        values += ["--identity", args.identity]
    if args.submission_id:
        values += ["--submission-id", submission_id(args.submission_id)]
    if args.allow_submit:
        values.append("--allow-submit")
    output = stage / "Sign-RC24-Resume.command"
    with output.open("x", encoding="utf-8") as command:
        command.write("#!/bin/bash\nset -euo pipefail\nexec " + shlex.join(values) + "\n")
        os.fchmod(command.fileno(), 0o700)
    print(output)


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", required=True, type=Path)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--tree", required=True)
    parser.add_argument("--team", required=True)
    parser.add_argument("--certificate", required=True)
    parser.add_argument("--identity")
    parser.add_argument("--submission-id")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--verify-only", action="store_true")
    mode.add_argument("--generate-command", action="store_true")
    parser.add_argument("--allow-submit", action="store_true")
    args = parser.parse_args()
    for value in (args.commit, args.tree, args.certificate):
        if re.fullmatch(r"[a-fA-F0-9]{40}", value) is None:
            parser.error("Exact Git hashes and certificate fingerprint are required")
    if re.fullmatch(r"[A-Z0-9]{10}", args.team) is None:
        parser.error("Exact Developer ID team is required")
    try:
        if args.generate_command:
            generate_command(args)
        else:
            resume(args)
    except (NotaryError, OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
