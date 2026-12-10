#!/usr/bin/env python3
"""Build the macOS QA Runner and run jobs in the dedicated test account."""
import argparse
import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path, PurePosixPath
import plistlib
import queue
import re
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import zipfile

HOME = Path.home()
ROOT = HOME / "Library/Application Support/Kvalah QA"
APP = HOME / "Applications/Kvalah QA Runner.app"
CODE = HOME / "Library/Application Support/Kvalah QA code"
SCRIPT = Path(__file__).resolve().parent
RC22 = "3c93178000e5924e64733fd8173e4837bb260eac16a45389f1ad0b2de6fae057"
TEAM = "7X7ZWG2GV4"
BUNDLE = "org.kvalah.workspace"
RUNNER_ID = "org.kvalah.qa.runner"
RUNNER_BIN = Path("Contents/MacOS/KvalahQARunner")
RUNNER_PLIST = Path("Contents/Info.plist")
RUNNER_REQUIREMENT = (
    f'anchor apple generic and identifier "{RUNNER_ID}" and certificate leaf[subject.OU] = "{TEAM}" '
    "and certificate 1[field.1.2.840.113635.100.6.2.6] exists "
    "and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
)
OWNER_TOKEN = ".kvalah-qa-root"
DRAFT = "RC24 · черновик Ω · 日本語"
SECOND = "RC24 · проверка сохранения №2"
PARTIAL = "RC24 · частичный ответ · 日本語"
FINAL = "RC24 · ответ для восстановления · Ω"
MODEL = "rc24-qa-fixture:latest"
LABEL = "org.kvalah.qa.runner.queue"


class QAError(RuntimeError):
    pass


def data_sha(data):
    return hashlib.sha256(data).hexdigest()


def file_sha(file):
    digest = hashlib.sha256()
    with file.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def json_get(file):
    return json.loads(file.read_text(encoding="utf-8"))


def json_set(file, value):
    pending = file.with_name(f".{file.name}.{secrets.token_hex(8)}")
    with pending.open("x", encoding="utf-8") as stream:
        json.dump(value, stream, ensure_ascii=False, indent=2)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())
    pending.replace(file)


def execute(*args, timeout=30):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=timeout)


def within(path, root):
    return path.resolve().is_relative_to(root.resolve()) and path.resolve() != root.resolve()


def pwd_name():
    import pwd

    return pwd.getpwuid(os.getuid()).pw_name


def assert_qa(require_console=True):
    uid = os.getuid()
    if uid == 0 or pwd_name() != "kvalahqa":
        raise QAError("OS_PERMISSION: local standard account kvalahqa required")
    if require_console and Path("/dev/console").stat().st_uid != uid:
        raise QAError("OS_PERMISSION: sign into the Aqua session as kvalahqa")


def init_root():
    if ROOT.is_symlink() or not within(ROOT, HOME):
        raise QAError("Unsafe QA root")
    if not ROOT.exists():
        ROOT.mkdir(parents=True, mode=0o700)
        json_set(ROOT / OWNER_TOKEN, {"owner": os.getuid(), "purpose": "kvalah-macos-qa"})
    ensure_root(ROOT)
    for name in ("objects", "jobs", "logs"):
        item = ROOT / name
        item.mkdir(mode=0o700, exist_ok=True)
        if item.is_symlink() or item.stat().st_uid != os.getuid():
            raise QAError("Unsafe QA directory")


def ensure_root(root):
    if root.is_symlink() or (root / OWNER_TOKEN).is_symlink():
        raise QAError("Unsafe QA root")
    if json_get(root / OWNER_TOKEN) != {"owner": os.getuid(), "purpose": "kvalah-macos-qa"}:
        raise QAError("Root is not owned by this QA run")


def inspect_zip(archive):
    seen = set()
    with zipfile.ZipFile(archive) as source:
        for entry in source.infolist():
            name = entry.filename
            part = PurePosixPath(name)
            if part.is_absolute() or "\\" in name or ".." in part.parts or part.as_posix() in seen:
                raise QAError(f"Unsafe archive entry {name!r}")
            seen.add(part.as_posix())
            if stat.S_ISLNK(entry.external_attr >> 16):
                target = source.read(entry).decode("utf-8")
                if PurePosixPath(target).is_absolute() or "\\" in target:
                    raise QAError("Absolute ZIP symlink")
                depth = 0
                for piece in (part.parent / target).parts:
                    depth += -1 if piece == ".." else 1
                    if depth < 0:
                        raise QAError("ZIP symlink escapes extraction")
        corrupt = source.testzip()
        if corrupt is not None:
            raise QAError(f"Invalid ZIP CRC for {corrupt!r}")


def import_object(archive, expected, store):
    if not re.fullmatch(r"[a-f0-9]{64}", expected):
        raise QAError("Expected lowercase SHA-256")
    target = store / expected
    if target.is_symlink():
        raise QAError("Unsafe CAS target")
    if target.exists():
        if file_sha(target) != expected or target.stat().st_mode & 0o222:
            raise QAError("CAS digest or read-only invariant has changed")
        return target
    temp = store / f".incoming-{secrets.token_hex(8)}"
    try:
        # Copy into the owned store first. The exact validated bytes become the object.
        with archive.open("rb") as first, temp.open("xb") as dest:
            shutil.copyfileobj(first, dest, length=1 << 20)
        if file_sha(temp) != expected:
            raise QAError("Artifact SHA-256 mismatch")
        inspect_zip(temp)
        temp.chmod(0o444)
        os.link(temp, target)
    finally:
        temp.unlink(missing_ok=True)
    return target


def driver_revision():
    return file_sha(SCRIPT / "QAUI.swift")


def runner_info():
    return {"CFBundleIdentifier": RUNNER_ID, "CFBundleName": "Kvalah QA Runner",
            "CFBundleExecutable": RUNNER_BIN.name, "CFBundlePackageType": "APPL",
            "CFBundleVersion": "2", "CFBundleShortVersionString": "1.1", "LSUIElement": True,
            "KvalahRunnerSourceSHA256": driver_revision(),
            "KvalahRunnerOrchestratorSHA256": file_sha(SCRIPT / "qa.py")}


def verify_runner(bundle, *, developer_id):
    executable = bundle / RUNNER_BIN
    metadata = bundle / RUNNER_PLIST
    if bundle.is_symlink() or any(p.is_symlink() for p in (executable, metadata)):
        raise QAError("Unexpected symlink in the runner bundle")
    if not executable.is_file() or not os.access(executable, os.X_OK):
        raise QAError("QA Runner executable is missing or not executable")
    info = plistlib.loads(metadata.read_bytes())
    if info != runner_info():
        raise QAError("QA Runner Info.plist does not match the compiled sources or executable")
    execute("/usr/bin/plutil", "-lint", str(metadata))
    if execute("/usr/bin/lipo", "-archs", str(executable)).stdout.strip() != "arm64":
        raise QAError("QA Runner must be a native arm64 executable")
    requirements = (f"-R={RUNNER_REQUIREMENT}",) if developer_id else ()
    execute("/usr/bin/codesign", "--verify", "--strict", *requirements, str(bundle))
    if developer_id:
        detail = execute("/usr/bin/codesign", "--display", "--verbose=4", str(bundle)).stderr
        if not re.search(r"^CodeDirectory .*flags=.*\(runtime\)", detail, re.MULTILINE):
            raise QAError("QA Runner requires Hardened Runtime")
        if not re.search(r"^Timestamp=.+", detail, re.MULTILINE):
            raise QAError("QA Runner requires a secure timestamp")
    execute(str(executable), "--self-test")
    return info


def build_runner(bundle, identity):
    if identity is not None and not re.fullmatch(r"[A-F0-9]{40}", identity):
        raise QAError("Expected the approved Developer ID certificate fingerprint")
    if bundle.exists() or bundle.is_symlink():
        raise QAError("Runner build destination already exists")
    with tempfile.TemporaryDirectory(prefix=".runner-package-", dir=bundle.parent) as tmp:
        candidate = Path(tmp) / bundle.name
        executable = candidate / RUNNER_BIN
        executable.parent.mkdir(parents=True)
        (candidate / RUNNER_PLIST).write_bytes(plistlib.dumps(runner_info()))
        execute("/usr/bin/xcrun", "swiftc", "-target", "arm64-apple-macos14.0",
                str(SCRIPT / "QAUI.swift"), "-o", str(executable), timeout=120)
        options = ("--options", "runtime", "--timestamp") if identity else ()
        execute("/usr/bin/codesign", "--force", *options, "--sign", identity or "-", str(candidate), timeout=120)
        verify_runner(candidate, developer_id=identity is not None)
        candidate.rename(bundle)


def install_runner(candidate, update=False):
    if APP.is_symlink() or APP.parent.is_symlink() or CODE.is_symlink():
        raise QAError("Unsafe runner destination")
    if candidate is None:
        verify_runner(APP, developer_id=True)
        if SCRIPT != CODE:
            raise QAError("Verified runner bundle required for installing QA sources")
        return False
    if APP.exists():
        if not update:
            raise QAError("Use --update-runner to replace an installed QA Runner")
        execute("/usr/bin/codesign", "--verify", "--strict", str(APP))
        if plistlib.loads((APP / RUNNER_PLIST).read_bytes()).get("CFBundleIdentifier") != RUNNER_ID:
            raise QAError("Existing application does not belong to this runner")
        running = execute("/bin/ps", "-U", pwd_name(), "-o", "comm=").stdout.splitlines()
        if any(Path(line.strip()).name == RUNNER_BIN.name for line in running):
            raise QAError("The previous QA driver still owns a job")
    APP.parent.mkdir(mode=0o700, exist_ok=True)
    CODE.mkdir(mode=0o700, exist_ok=True)
    if any(p.stat().st_uid != os.getuid() for p in (APP.parent, CODE)):
        raise QAError("QA runner destination has a different owner")
    sources = (SCRIPT / "qa.py", SCRIPT / "QAUI.swift")
    source_targets = tuple(CODE / source.name for source in sources)
    if any(p.is_symlink() or (p.exists() and not p.is_file()) for p in source_targets):
        raise QAError("Unsafe QA source destination")
    with tempfile.TemporaryDirectory(prefix="runner-update-", dir=ROOT) as tmp:
        staging = Path(tmp)
        scratch = staging / APP.name
        if candidate.is_symlink() or not candidate.is_dir():
            raise QAError("Expected a verified Developer ID runner bundle")
        execute("/usr/bin/ditto", str(candidate), str(scratch))
        info = verify_runner(scratch, developer_id=True)
        if APP.exists() and file_sha(APP / RUNNER_BIN) == file_sha(scratch / RUNNER_BIN):
            if all(p.is_file() and file_sha(p) == file_sha(s) for p, s in zip(source_targets, sources)):
                return False
        for source in sources:
            shutil.copyfile(source, staging / source.name)
        if (file_sha(staging / "QAUI.swift") != info["KvalahRunnerSourceSHA256"]
                or file_sha(staging / "qa.py") != info["KvalahRunnerOrchestratorSHA256"]):
            raise QAError("QA sources changed during staging")
        backup = None
        installed_sources = []
        if APP.exists():
            backup = ROOT / f"previous-runner-{secrets.token_hex(8)}.app"
            APP.rename(backup)
        try:
            scratch.rename(APP)
            for dest in source_targets:
                previous = staging / f"previous-{dest.name}"
                if dest.exists():
                    shutil.copy2(dest, previous)
                (staging / dest.name).replace(dest)
                installed_sources.append((dest, previous))
        except OSError:
            for dest, previous in reversed(installed_sources):
                if previous.exists():
                    previous.replace(dest)
                else:
                    dest.unlink()
            if APP.exists():
                APP.rename(scratch)
            if backup is not None:
                backup.rename(APP)
            raise
    return True


def state(job, status, **changes):
    values = json_get(job / "status.json") if (job / "status.json").exists() else {}
    values.update(status=status, updated=time.time(), **changes)
    json_set(job / "status.json", values)


def create_job(expected, case):
    if not re.fullmatch(r"[a-f0-9]{64}", expected):
        raise QAError("Expected SHA-256")
    job = ROOT / "jobs" / (expected[:24] + "-" + case)
    if job.is_symlink():
        raise QAError("Unsafe job path")
    if job.exists():
        if json_get(job / "status.json")["artifact"] != expected:
            raise QAError("Job identity mismatch")
        return job
    job.mkdir(mode=0o700)
    json_set(job / "cleanup-manifest.json", {"owner": os.getuid(), "paths": []})
    state(job, "QUEUED", artifact=expected, case=case, attempts=0)
    return job


def add_owned(job, part):
    manifest = json_get(job / "cleanup-manifest.json")
    if part not in manifest["paths"]:
        manifest["paths"].append(part)
    json_set(job / "cleanup-manifest.json", manifest)


def stage(job, obj, expected):
    unpacked = job / "unpacked"
    if not unpacked.exists():
        if file_sha(obj) != expected:
            raise QAError("Artifact SHA changed before unpack")
        add_owned(job, unpacked.name)
        staged = job / "unpacked-staging"
        add_owned(job, staged.name)
        if staged.exists():
            raise QAError("Incomplete extraction requires owned cleanup")
        staged.mkdir()
        try:
            execute("/usr/bin/ditto", "-x", "-k", str(obj), str(staged), timeout=90)
            staged.rename(unpacked)
        finally:
            if staged.is_dir(): shutil.rmtree(staged)
    bundles = list(unpacked.glob("*.app"))
    if len(bundles) != 1 or not within(bundles[0], unpacked):
        raise QAError("Expected one Kvalah application")
    app = bundles[0]
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    if info["CFBundleIdentifier"] != BUNDLE or info["CFBundleExecutable"] != "Kvalah":
        raise QAError("Unexpected product application identity")
    execute("/usr/bin/codesign", "--verify", "--deep", "--strict", str(app))
    signature = execute("/usr/bin/codesign", "-dv", "--verbose=4", str(app)).stderr
    if f"TeamIdentifier={TEAM}" not in signature or "Authority=Developer ID Application:" not in signature:
        raise QAError("Product signing identity mismatch")
    execute("/usr/bin/xcrun", "stapler", "validate", str(app), timeout=40)
    return app


def wait(check, description, seconds=20):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.12)
    raise QAError(description)


class UI:
    def __init__(self, job, app):
        self.job = job
        self.seq = 1
        self.token = secrets.token_hex(32)
        executable = "Contents/MacOS/Kvalah"
        json_set(job / "driver.json", {"token": self.token, "bundle": str(app.relative_to(job)),
                 "executable": executable, "bundleID": BUNDLE, "sha256": file_sha(app / executable)})
        (job / "permissions.json").unlink(missing_ok=True)
        execute("/usr/bin/open", "-n", "-a", str(APP), "--args", str(job))
        permission = wait(lambda: self.read_if(job / "permissions.json"), "No permission receipt from the Aqua runner")
        self.permission = permission
        self.last_input = None
        self.last_value = None
        if not all(permission.get(key) is True for key in ("accessibility", "eventPosting")):
            raise QAError("OS_PERMISSION: grant Accessibility to Kvalah QA Runner in the QA login")

    @staticmethod
    def read_if(file):
        return json_get(file) if file.is_file() else None

    def send(self, op, **args):
        path = self.job / f"response-{self.seq}.json"
        if path.exists():
            raise QAError("Stale IPC response in attempt directory")
        json_set(self.job / f"command-{self.seq}.json",
                 {"op": op, "seq": self.seq, "token": self.token, **args})
        self.seq += 1
        reply = wait(lambda: self.read_if(path), f"Aqua response deadline for {op}", 28)
        if not reply["ok"]:
            raise QAError(reply["error"])
        return reply["result"]

    def available(self, op, **args):
        try:
            return self.send(op, **args)
        except QAError as error:
            if str(error).startswith(("Missing UI control:", "AX action failed:", "The launched QA window")):
                return None
            raise

    def readable(self, value):
        def match():
            result = self.available("value")
            if result is not None and isinstance(result.get("value"), str):
                observed = result["value"]
                self.last_value = {"utf16_units": len(observed.encode("utf-16-le")) // 2,
                                   "sha256": data_sha(observed.encode())}
                if observed == value:
                    return result
            return None
        return wait(match, "AXValue did not reach the expected synthetic value")

    def press(self, label):
        wait(lambda: self.available("press", label=label) is not None, f"Could not press {label}")

    def launch(self):
        result = self.send("launch")
        wait(lambda: self.send("status").get("visible"), "Kvalah did not expose a visible window")
        return result

    def type(self, value):
        wait(lambda: self.available("focus") is not None, "Composer did not receive focus")
        self.last_input = self.send("type", text=value)
        return self.readable(value)

    def helper_pids(self):
        profile = str(self.job / "profile-base/profile")
        lines = execute("/bin/ps", "-U", pwd_name(), "-ww", "-o", "pid=,command=").stdout.splitlines()
        return [int(line.split(None, 1)[0]) for line in lines
                if "/Contents/MacOS/kvalah-desktop" in line and profile in line]

    def quit(self):
        self.send("quit")
        wait(lambda: not self.send("status")["running"], "GUI did not close", 20)
        wait(lambda: not self.helper_pids(), "The owned helper did not exit", 20)


class Fixture:
    def __init__(self, job):
        self.job = job
        self.storage = job / "profile-base/profile/rust-storage"
        self.token = secrets.token_hex(20)
        self.calls = []
        self.models_requested = threading.Event()
        self.backup = None
        self.target = None
        self.issue = None
        fixture = self

        class Request(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                self.do_POST()

            def do_POST(self):
                if not self.path.startswith("/" + fixture.token + "/api/"):
                    self.send_error(404)
                    return
                route = self.path.rsplit("/", 1)[-1]
                if route == "tags":
                    self.respond({"models": [{"name": MODEL}]})
                    fixture.models_requested.set()
                elif route == "show":
                    self.respond({"capabilities": ["completion"]})
                elif route == "chat":
                    fixture.turn(self)
                else:
                    self.send_error(404)

            def respond(self, obj):
                data = json.dumps(obj).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Request)
        self.worker = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.worker.start()

    def turn(self, req):
        try:
            size = int(req.headers.get("Content-Length", 0))
            if not 0 < size < (1 << 20):
                raise QAError("Unexpected fixture request size")
            incoming = json.loads(req.rfile.read(size))
            prompt = [msg["content"] for msg in incoming["messages"] if msg["role"] == "user"][-1]
            call = {"prompt_sha256": data_sha(prompt.encode()), "cancelled": False}
            self.calls.append(call)
            if len(self.calls) == 1 and prompt == DRAFT:
                answer = PARTIAL
            elif len(self.calls) == 2 and prompt == SECOND and self.target is not None:
                answer = FINAL
                self.block_publication()
            else:
                raise QAError("Unexpected synthetic prompt")
            req.send_response(200)
            req.send_header("Content-Type", "application/x-ndjson")
            req.end_headers()
            req.wfile.write((json.dumps({"message": {"role": "assistant", "content": answer}}) + "\n").encode())
            req.wfile.flush()
            if answer == PARTIAL:
                req.connection.settimeout(45)
                call["cancelled"] = req.connection.recv(1, socket.MSG_PEEK) == b""
            else:
                req.wfile.write(b'{"done":true,"done_reason":"stop","eval_count":11}\n')
        except (BrokenPipeError, ConnectionResetError):
            if self.calls:
                self.calls[-1]["cancelled"] = True
        except Exception as error:
            self.issue = type(error).__name__ + ": " + str(error)

    def block_publication(self):
        if not within(self.target, self.storage / "chats") or self.target.is_symlink():
            raise QAError("unsafe fixture mutation")
        backup = self.job / "pre-fault-chat.json"
        if backup.exists():
            raise QAError("an earlier fixture backup is present")
        self.target.rename(backup)
        try:
            self.target.mkdir()
        except BaseException:
            backup.rename(self.target)
            raise
        self.backup = backup

    def close(self):
        if self.backup is not None:
            self.target.rmdir()
            self.backup.rename(self.target)
            self.backup = None
        self.server.shutdown()
        self.server.server_close()
        self.worker.join(3)

    def configure(self, app):
        profile = self.job / "profile-base/profile"
        profile.mkdir(parents=True)
        helper = app / "Contents/MacOS/kvalah-desktop"
        assets = app / "Contents/Resources/public"
        env = dict(os.environ, KVALAH_DESKTOP_PUBLIC=str(assets))
        ready = queue.Queue(maxsize=1)
        with subprocess.Popen([helper, "--local-workspace", profile], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, env=env) as process:
            thread = threading.Thread(target=lambda: ready.put(process.stdout.readline()), daemon=True)
            thread.start()
            try:
                line = json.loads(ready.get(timeout=12))
                origin = line["origin"]
                if not re.fullmatch(r"http://127\.0\.0\.1:\d+", origin):
                    raise QAError("Native helper returned a non-loopback origin")
                headers = {"X-Local-Token": line["token"], "Origin": origin, "Content-Type": "application/json"}
                def api(route, body=None):
                    request = urllib.request.Request(origin + route, headers=headers,
                        data=None if body is None else json.dumps(body).encode())
                    with urllib.request.urlopen(request, timeout=8) as response:
                        return json.load(response)
                selected = api("/api/state")["settings"]
                selected.update(provider="ollama", model=MODEL,
                                ollamaUrl=f"http://127.0.0.1:{self.server.server_port}/{self.token}")
                api("/api/settings", selected)
            finally:
                process.stdin.close()
                try:
                    code = process.wait(15)
                except subprocess.TimeoutExpired:
                    process.terminate()
                    process.wait(5)
                    raise
                if code:
                    raise QAError("Native fixture helper failed to exit")


def run_gui(app, attempt, report):
    fixture = Fixture(attempt)
    ui = None
    try:
        fixture.configure(app)
        # Drive only a copied product bundle beneath this attempt. Preserve the staged seal.
        product = attempt / "Kvalah Workspace.app"
        execute("/usr/bin/ditto", str(app), str(product), timeout=60)
        ui = UI(attempt, product)
        report["permissions"] = ui.permission
        report["initial_launch"] = ui.launch()
        report["initial_launch"]["helper_pids"] = wait(ui.helper_pids, "No owned native helper")
        if not fixture.models_requested.wait(20):
            raise QAError("The product did not request the fixture model catalogue")
        ui.press("Новый диалог")
        wait(lambda: any((fixture.storage / "chats").glob("*.json")), "UI did not create a durable dialog")
        entered = ui.type(DRAFT)
        report["entered_ax_sha256"] = data_sha(entered["value"].encode())
        ui.quit()
        report["quit_gui_and_helper_exited"] = True
        saved = fixture.storage / "composer-draft.txt"
        if saved.read_bytes() != DRAFT.encode():
            raise QAError("PRODUCT_DEFECT: draft differs after Cmd+Q")
        report["draft_sha256"] = file_sha(saved)
        report["restored_launch"] = ui.launch()
        restored = ui.readable(DRAFT)
        report["restored_ax_sha256_before_input"] = data_sha(restored["value"].encode())
        ui.press("Отправить")
        wait(lambda: ui.send("has-text", text=PARTIAL)["found"], "No partial reply in AX")
        ui.press("Стоп")
        wait(lambda: fixture.calls and fixture.calls[0]["cancelled"], "Stop did not close the provider stream")
        chats = fixture.storage / "chats"
        def chat_path():
            for record in chats.glob("*.json"):
                messages = json_get(record).get("messages", [])
                if any(m.get("role") == "assistant" and m.get("content") == PARTIAL for m in messages):
                    return record
            return None
        fixture.target = wait(chat_path, "No durable partial reply")
        report["cancelled"] = True
        ui.type(SECOND)
        ui.press("Отправить")
        journal = fixture.storage / "pending-history-v1.json"
        pending = wait(lambda: UI.read_if(journal), "Expected a durable pending journal")
        report["pending_revision"] = pending["version"]
        ui.send("quit")
        wait(lambda: ui.send("has-text", text="Ответ получен, сохранить пока не удалось.")["found"],
             "Cmd+Q did not expose the persistence warning")
        if not ui.send("status").get("visible") or not journal.is_file():
            raise QAError("PRODUCT_DEFECT: exit with pending history")
        report["quit_blocked_while_pending"] = True
        fixture.target.rmdir()
        fixture.backup.rename(fixture.target)
        fixture.backup = None
        ui.press("Повторить сохранение")
        wait(lambda: file_sha(fixture.target) == report["pending_revision"] and not journal.exists(),
             "Pending history did not settle to its exact digest")
        saved_messages = json_get(fixture.target)["messages"]
        for content in (DRAFT, PARTIAL, SECOND, FINAL):
            if sum(msg["content"] == content for msg in saved_messages) != 1:
                raise QAError("PRODUCT_DEFECT: duplicate or missing message")
        if len(fixture.calls) != 2:
            raise QAError("Unexpected provider replay")
        report["saved_sha256"] = file_sha(fixture.target)
        ui.quit()
        report["final_launch"] = ui.launch()
        if file_sha(fixture.target) != report["saved_sha256"] or len(fixture.calls) != 2:
            raise QAError("PRODUCT_DEFECT: changed history after restart")
        ui.quit()
        report["after_restart"] = True
    finally:
        if ui is not None:
            report["last_input_method"] = ui.last_input
            report["last_ax_observation"] = ui.last_value
            with contextlib.suppress(QAError):
                ui.send("finish")
        report["provider_calls"] = fixture.calls
        report["fixture_error"] = fixture.issue
        fixture.close()


def route_snapshot():
    result = {}
    for family in ("inet", "inet6"):
        check = subprocess.run(("/sbin/route", "-n", "get", f"-{family}", "default"),
                               capture_output=True, text=True, timeout=5)
        detail = (check.stdout + check.stderr).lower()
        result[family] = ("present" if check.returncode == 0 else
                          "absent" if "not in table" in detail or "no such process" in detail else "unknown")
    return result


def routes_missing():
    return set(route_snapshot().values()) == {"absent"}


def run_offline(app, attempt, report):
    snapshots = []
    report["routes"] = snapshots

    def snapshot(at):
        observed = route_snapshot()
        snapshots.append({"at": at, **observed})
        if set(observed.values()) != {"absent"}:
            raise QAError("OS_PERMISSION: the isolated offline session requires both default routes to be absent")

    snapshot("before")
    product = attempt / "Kvalah Workspace.app"
    execute("/usr/bin/ditto", str(app), str(product), timeout=60)
    gatekeeper = execute("/usr/sbin/spctl", "--status")
    if "assessments enabled" not in gatekeeper.stdout + gatekeeper.stderr:
        raise QAError("Gatekeeper policy not enabled")
    quarantine = f"0081;{int(time.time()):08x};Kvalah QA;"
    execute("/usr/bin/xattr", "-w", "com.apple.quarantine", quarantine, str(product))
    if execute("/usr/bin/xattr", "-p", "com.apple.quarantine", str(product)).stdout.strip() != quarantine:
        raise QAError("No matching quarantine attribute on the exact launch bundle")
    report["gatekeeper_enabled"] = True
    report["quarantine_verified"] = True
    report["launches"] = []
    ui = UI(attempt, product)
    try:
        report["permissions"] = ui.permission
        marker = attempt / "profile-base/profile/.kvalah-workspace"
        if marker.exists():
            raise QAError("Expected a fresh isolated offline profile")
        for index in (1, 2):
            snapshot(f"before_launch_{index}")
            launch = ui.launch()
            wait(marker.is_file, "No profile marker")
            launch["helper_pids"] = wait(ui.helper_pids, "No owned native helper")
            snapshot(f"during_launch_{index}")
            ui.quit()
            launch["clean_exit"] = True
            snapshot(f"after_exit_{index}")
            report["launches"].append(launch)
        report["no_default_routes"] = True
    finally:
        with contextlib.suppress(QAError):
            ui.send("finish")


def complete(job):
    prior = json_get(job / "status.json")
    if prior["status"] in ("PASS", "NEEDS_CLEANUP"):
        return
    if prior["attempts"] >= 2:
        return
    index = prior["attempts"] + 1
    attempt = job / f"attempt-{index}"
    if attempt.exists():
        raise QAError("An interrupted attempt requires cleanup before resume")
    attempt.mkdir(mode=0o700)
    add_owned(job, attempt.name)
    report = {"case": prior["case"], "artifact": prior["artifact"], "attempt": index,
              "profile": data_sha(str(attempt / "profile-base/profile").encode()),
              "driver_sha256": driver_revision(), "console_uid": Path("/dev/console").stat().st_uid}
    state(job, "RUNNING", attempts=index, owner_pid=os.getpid())
    try:
        app = stage(job, ROOT / "objects" / prior["artifact"], prior["artifact"])
        if prior["case"] == "offline":
            run_offline(app, attempt, report)
        else:
            run_gui(app, attempt, report)
        result = "PASS"
    except Exception as error:
        report["error"] = str(error)
        result = ("BLOCKED_ENVIRONMENT" if str(error).startswith("OS_PERMISSION:") else
                  "BLOCKED_PRODUCT" if str(error).startswith("PRODUCT_DEFECT:") else "FAIL_TEST")
    receipt = dict(report, status=result)
    json_set(job / f"evidence-{index}.json", receipt)
    state(job, result)
    export = ROOT / "receipts-path.json"
    if export.is_file():
        inbox = Path(json_get(export)["directory"])
        shared = Path("/Users/Shared")
        if within(inbox, shared) and inbox.name == "receipts" and inbox.parent.name.startswith("Kvalah-RC24."):
            output = inbox / f"{job.name}-{secrets.token_hex(8)}"
            output.mkdir(mode=0o755)
            output.chmod(0o755)
            json_set(output / "evidence.json", receipt)
            (output / "evidence.json").chmod(0o644)


def retry_changed_driver(job):
    prior = json_get(job / "status.json")
    if prior["status"] != "FAIL_TEST" or not 1 <= prior["attempts"] < 2:
        return False
    receipt = json_get(job / f"evidence-{prior['attempts']}.json")
    if receipt.get("driver_sha256") == driver_revision():
        return False
    state(job, "QUEUED")
    return True


def permission_ready():
    path = ROOT / "permissions.json"
    try:
        receipt = json_get(path)
        return (all(receipt.get(key) is True for key in ("accessibility", "eventPosting"))
                and receipt.get("binary_sha256") == file_sha(APP / RUNNER_BIN))
    except (OSError, ValueError, AttributeError):
        return False


@contextlib.contextmanager
def queue_lock():
    import fcntl

    fd = os.open(ROOT / "logs/queue.lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w") as stream:
        try:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            yield False
        else:
            yield True


def run_queue():
    with queue_lock() as acquired:
        if not acquired or not permission_ready():
            return
        for job in sorted((ROOT / "jobs").iterdir()):
            if job.is_dir() and not job.is_symlink() and (job / "status.json").is_file():
                if json_get(job / "status.json")["status"] == "QUEUED":
                    complete(job)


def clean(job):
    status = json_get(job / "status.json")["status"]
    if status == "RUNNING":
        raise QAError("The test still owns this profile")
    manifest = json_get(job / "cleanup-manifest.json")
    if manifest["owner"] != os.getuid():
        raise QAError("Not the QA job owner")
    for name in manifest["paths"]:
        if not re.fullmatch(r"(?:unpacked(?:-staging)?|attempt-[1-9][0-9]*)", name):
            raise QAError("Unknown resource in cleanup manifest")
        target = job / name
        if not within(target, job) or target.is_symlink():
            raise QAError("Unsafe cleanup target")
        if target.is_dir():
            shutil.rmtree(target)
    json_set(job / "cleanup-receipt.json", {"removed": manifest["paths"], "at": time.time()})


def report_jobs():
    result = []
    for job in sorted((ROOT / "jobs").iterdir()):
        if job.is_dir() and not job.is_symlink() and (job / "status.json").is_file():
            result.append({"job": job.name, "status": json_get(job / "status.json"),
                           "evidence": [json_get(p) for p in sorted(job.glob("evidence-*.json"))]})
    return result


def launch_agent():
    plist = HOME / f"Library/LaunchAgents/{LABEL}.plist"
    plist.parent.mkdir(exist_ok=True)
    spec = {"Label": LABEL, "ProgramArguments": ["/usr/bin/python3", str(CODE / "qa.py"), "_agent"],
            "RunAtLoad": True, "WatchPaths": [str(ROOT / "jobs")],
            "LimitLoadToSessionType": "Aqua", "StandardErrorPath": str(ROOT / "logs/agent.stderr")}
    if plist.exists() and plistlib.loads(plist.read_bytes()) != spec:
        raise QAError("Existing LaunchAgent differs from the QA package")
    if not plist.exists():
        plist.write_bytes(plistlib.dumps(spec))
    service = subprocess.run(["/bin/launchctl", "print", f"gui/{os.getuid()}/{LABEL}"],
                             capture_output=True, timeout=10)
    if service.returncode:
        execute("/bin/launchctl", "bootstrap", f"gui/{os.getuid()}", str(plist))
    info = execute("/bin/launchctl", "print", f"gui/{os.getuid()}/{LABEL}")
    if LABEL not in info.stdout:
        raise QAError("Aqua LaunchAgent unavailable")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["package-runner", "preflight", "bootstrap", "run", "resume",
                                            "cleanup", "report", "_agent"])
    parser.add_argument("--archive", type=Path)
    parser.add_argument("--update-runner", action="store_true")
    parser.add_argument("--runner-bundle", type=Path)
    parser.add_argument("--signing-fingerprint")
    parser.add_argument("--export-receipts", type=Path)
    parser.add_argument("--sha256", default=RC22)
    parser.add_argument("--case", default="gui", choices=["gui", "offline"])
    args = parser.parse_args()
    if args.command == "package-runner":
        if args.runner_bundle is None or args.runner_bundle.suffix != ".app":
            raise QAError("--runner-bundle must be a new .app path")
        build_runner(args.runner_bundle, args.signing_fingerprint)
        print("Developer ID QA Runner verified" if args.signing_fingerprint else
              "Ad hoc QA Runner verified for staging only")
        return
    assert_qa(args.command != "report")
    init_root()
    if args.command == "bootstrap":
        if args.archive is None:
            raise QAError("--archive required")
        import_object(args.archive, args.sha256, ROOT / "objects")
        if args.export_receipts is not None:
            directory = args.export_receipts.resolve(strict=True)
            if not within(directory, Path("/Users/Shared")) or directory.name != "receipts":
                raise QAError("Unsafe shared receipt directory")
            json_set(ROOT / "receipts-path.json", {"directory": str(directory)})
        with queue_lock() as acquired:
            if not acquired:
                raise QAError("The previous executor still owns the QA queue")
            if install_runner(args.runner_bundle, args.update_runner):
                (ROOT / "permissions.json").unlink(missing_ok=True)
            job = create_job(args.sha256, args.case)
            if args.update_runner:
                retry_changed_driver(job)
        launch_agent()
        if not permission_ready():
            print("Grant Accessibility for Kvalah QA Runner in System Settings.", flush=True)
            execute("/usr/bin/open", "-n", "-a", str(APP), "--args", "--await-permission")
            wait(permission_ready, "OS_PERMISSION: grant remains pending", 310)
        execute("/bin/launchctl", "kickstart", f"gui/{os.getuid()}/{LABEL}")
    elif args.command == "preflight":
        print(json.dumps({"active_console": True, "runner_installed": APP.is_dir(),
                          "artifact_in_cas": (ROOT / "objects" / args.sha256).is_file(),
                          "permission_ready": permission_ready(),
                          "default_routes_absent": routes_missing()}, indent=2))
    elif args.command == "_agent":
        run_queue()
    elif args.command in ("run", "resume", "cleanup"):
        job = create_job(args.sha256, args.case)
        if args.command == "cleanup":
            clean(job)
        else:
            current = json_get(job / "status.json")
            if args.command == "resume" and current["attempts"] < 2:
                if current["status"] == "BLOCKED_ENVIRONMENT" and permission_ready():
                    if args.case != "offline" or routes_missing():
                        state(job, "QUEUED")
                elif current["status"] == "RUNNING":
                    if time.time() - current["updated"] < 600:
                        raise QAError("Allow the owned runner deadline to pass before resuming an interrupted job")
                    try:
                        os.kill(current["owner_pid"], 0)
                    except ProcessLookupError:
                        state(job, "QUEUED")
                    else:
                        raise QAError("The previous executor process still exists")
            run_queue()
    else:
        print(json.dumps(report_jobs(), indent=2, ensure_ascii=False))


if __name__ == "__main__":
    os.umask(0o077)
    try:
        main()
    except subprocess.CalledProcessError as error:
        if error.stderr:
            print(error.stderr.rstrip(), file=sys.stderr)
        raise SystemExit(str(error))
    except (OSError, ValueError, QAError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error))
