"""Local USB controller for lab.kvalah.mt01. No tap, unlock, grant or data transport."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

PACKAGE = "lab.kvalah.mt01"
HOST = ["-H", "127.0.0.1", "-P", "5037"]
HEX = r"[0-9a-f]{64}"
RUN = r"[0-9a-f]{16}"


class Refused(RuntimeError):
    pass


def require(condition, reason):
    if not condition:
        raise Refused(reason)


def check_document(raw):
    def unique(pairs):
        require(len(pairs) == len(dict(pairs)), "duplicate_field")
        return dict(pairs)
    require(0 < len(raw) <= 8192, "document_size")
    value = json.loads(raw, object_pairs_hook=unique)
    require(type(value) is dict, "document")
    return value


def validate_management(enrolled, sdk_adb):
    require(enrolled["version"] == 1 and type(enrolled["version"]) is int, "binding_version")
    for key in ("peer", "adb_sha256", "apk_sha256", "native_sha256", "protocol"):
        require(re.fullmatch(HEX, enrolled[key]), "binding_digest")
    require(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,79}", enrolled["serial"]), "usb_serial")
    require(re.fullmatch(r"(?:[0-9]{1,3}\.){3}[0-9]{1,3}:45891", enrolled["endpoint"]), "endpoint")
    exe = Path(enrolled["adb"])
    require(exe.is_absolute() and exe.resolve(strict=True) == sdk_adb.resolve(strict=True), "sdk_adb")
    require(exe.stat().st_size <= 64 << 20 and
            hashlib.sha256(exe.read_bytes()).hexdigest() == enrolled["adb_sha256"], "adb_digest")


def state_safe(power, trust, policy):
    require("mWakefulness=Awake" in (s.strip() for s in power.splitlines()), "asleep")
    current = [line for line in trust.splitlines() if "(current)" in line and "deviceLocked=" in line]
    flags = [line.strip() for line in policy.splitlines() if line.strip().startswith("showing=")]
    require(len(current) == 1 and re.findall(r"\bdeviceLocked=(\w+)", current[0]) == ["0"]
            and flags == ["showing=false"], "locked_or_unknown")


def command_fields(op, run, raw):
    fields = ["--es", "op", op]
    if op == "status" and not run:
        return fields
    require(isinstance(run, str) and re.fullmatch(RUN, run), "run_id")
    fields += ["--es", "mt013_run", run]
    if op == "prepare":
        proposal = check_document(raw)
        require(set(proposal) == {"scope", "expires_ms", "cache", "run"} and
                proposal["run"] == run and re.fullmatch(HEX, proposal["scope"]), "proposal")
        cache = proposal["cache"]
        expires = proposal["expires_ms"]
        require(type(cache) is int and cache in (0, 512), "cache")
        require(type(expires) is int and 0 < expires - time.time_ns() // 1000000 <= 900000, "expiry")
        fields += ["--es", "mt013_scope", proposal["scope"], "--ei", "mt013_cache", str(cache),
                   "--el", "mt013_expires_ms", str(expires)]
    elif op == "start":
        seal = check_document(raw)
        require(set(seal) == {"leaf", "payload", "signature"}, "signed_start_required")
        for v in seal.values():
            require(type(v) is str and v and
                    base64.b64encode(base64.b64decode(v, validate=True)).decode() == v, "start_encoding")
        # Only the existing native verifier on the phone authenticates and consumes this seal.
        fields += ["--es", "mt013_start", base64.b64encode(raw).decode("ascii")]
    else:
        require(op in ("short", "qualify-cache", "status"), "operation")
    return fields


class Phone:
    def __init__(self, enrollment, ensure_adb):
        self.deadline = time.monotonic() + 30
        require(enrollment.stat().st_size <= 4096 and not enrollment.is_symlink(), "binding")
        self.reg = check_document(enrollment.read_bytes())
        self.exe = Path(os.environ["LOCALAPPDATA"]) / "Android/Sdk/platform-tools/adb.exe"
        validate_management(self.reg, self.exe)
        self.env = {k: v for k, v in os.environ.items() if k.upper() not in
                    ("ANDROID_SERIAL", "ADB_SERVER_SOCKET", "ANDROID_ADB_SERVER_ADDRESS",
                     "ANDROID_ADB_SERVER_PORT", "ADB_TRACE", "ADB_VENDOR_KEYS")}
        self.serial = self.reg["serial"]
        if ensure_adb:
            self.call("-P", "5037", "start-server")
        self.verify_usb()

    def call(self, *args):
        remaining = self.deadline - time.monotonic()
        require(remaining > 0, "management_deadline")
        r = subprocess.run([self.exe, *args], stdin=subprocess.DEVNULL, capture_output=True,
                           timeout=min(8, remaining), env=self.env)
        require(r.returncode == 0 and len(r.stdout) <= 256 * 1024, "adb_failed")
        return r.stdout.decode("utf-8", errors="replace").strip()

    def verify_usb(self):
        devices = self.call(*HOST, "devices", "-l").splitlines()
        rows = [r.split() for r in devices if r.split()[:1] == [self.serial]]
        require(len(rows) == 1 and rows[0][1:2] == ["device"] and "model:SM_G991B" in rows[0],
                "s21_not_authorized")
        require(self.call(*HOST, "-d", "get-serialno") == self.serial, "usb_identity")
        require(self.shell("getprop", "ro.product.model") == "SM-G991B", "model")

    def shell(self, *args):
        return self.call(*HOST, "-s", self.serial, "shell", "-T", *args)

    def verify_image(self):
        path = self.shell("pm", "path", PACKAGE)
        match = re.fullmatch(r"package:(/data/app/[a-zA-Z0-9._/+=~-]+/base\.apk)", path)
        require(match and PACKAGE in path and ".." not in path.split("/"), "installed_package")
        apk = match[1]
        native = apk.rsplit("/", 1)[0] + "/lib/arm64/libkvmt.so"
        for image, key in [(apk, "apk_sha256"), (native, "native_sha256")]:
            require(self.shell("sha256sum", image).split() == [self.reg[key], image], key)
        wifi = self.shell("ip", "-o", "-4", "addr", "show", "dev", "wlan0")
        require(re.findall(r"\binet ([0-9.]+)/\d+", wifi) == [self.reg["endpoint"].split(":")[0]],
                "wifi_binding")

    def focus(self):
        current = self.shell("dumpsys window | grep 'mCurrentFocus='").splitlines()
        require(len(current) == 1, "focus_unknown")
        if PACKAGE + "/" in current[0]:
            return "app"
        if re.search(r"\s(?:com\.sec\.android\.app\.launcher|com\.android\.launcher3)/", current[0]):
            return "home"
        return "other"

    def visible(self, allow_open):
        state_safe(self.shell("dumpsys", "power"), self.shell("dumpsys", "trust"),
                   self.shell("dumpsys", "window", "policy"))
        focus = self.focus()
        if allow_open and focus == "home":
            self.shell("am", "start", "-W", "--activity-single-top", "-n", PACKAGE + "/.Lab")
            focus = self.focus()
        require(focus == "app", "phone_busy_or_lab_hidden")

    def send(self, fields):
        reply = self.shell("am", "broadcast", "--receiver-registered-only", "-a", PACKAGE + ".USB",
                           "-p", PACKAGE, *fields)
        last = reply.splitlines()[-1] if reply else ""
        match = re.fullmatch(r'Broadcast completed: result=(\d+), data="([A-Za-z0-9_+/=]+)"', last)
        require(match, "controller_not_visible")
        code, data = match.groups()
        require(code == "0" or (code == "2" and data == "checking"), "app_refused")
        return data

    def status(self, run=None):
        data = self.send(command_fields("status", run, b""))
        if data == "checking":
            return {"state": "checking"}
        if run and data.startswith("ready_"):
            proof = check_document(base64.b64decode(data[6:], validate=True))
            require(set(proof) == {"leaf", "payload", "signature"} and
                    hashlib.sha256(base64.b64decode(proof["leaf"], validate=True)).hexdigest()
                    == self.reg["peer"], "readiness_identity")
            # The Desktop must independently validate this untrusted envelope and the current grant.
            return {"state": "signed_observation", "observation": proof}
        kind, _, payload = data.partition("_")
        if kind == "terminal":
            require(run and len(payload) <= 10924, "outcome_scope")
            outcome = check_document(base64.b64decode(payload, validate=True))
            require(outcome.get("run") == run and outcome.get("event") in ("terminal", "stopped"),
                    "outcome_scope")
            return {"state": "saved_outcome", "outcome": outcome}
        states = {"busy": "busy", "armed": "armed", "qualarmed": "qualification_armed",
                  "consent": "local_consent_required", "listening": "listening"}
        require(kind in states and payload == self.reg["peer"] and (kind != "listening" or run),
                "phone_pin")
        return {"state": states[kind]}

    def execute(self, action, run, raw):
        self.verify_image()
        self.visible(action in ("open", "prepare", "short", "qualify-cache"))
        for _ in range(10):
            try:
                state = self.status(run if action == "status" else None)
            except Refused as err:
                if str(err) != "controller_not_visible" or action == "start":
                    raise
            else:
                if state["state"] != "checking":
                    break
            time.sleep(0.2)
        else:
            raise Refused("identity_timeout")
        if action in ("open", "status"):
            return state
        if action == "start":
            require(state["state"] == "busy", "no_pending_session")
        else:
            required_state = "qualification_armed" if action == "qualify-cache" else "armed"
            require(state["state"] == required_state, state["state"])
        fields = command_fields(action, run, raw)
        require(self.send(fields) == "submitted", "dispatch_not_confirmed")
        if action == "prepare":
            for _ in range(24):
                state = self.status(run)
                if state["state"] == "signed_observation":
                    return state
                require(state["state"] == "busy", "preparation_ended")
                time.sleep(0.12)
            raise Refused("preparation_uncertain")
        # Submission never asserts that a listener, TLS or scoring was accepted.
        return {"state": "submitted", "operation": action}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("open", "status", "short", "qualify-cache", "prepare", "start"))
    parser.add_argument("--enrollment", type=Path, required=True)
    parser.add_argument("--run")
    parser.add_argument("--ensure-adb", action="store_true")
    args = parser.parse_args()
    raw = sys.stdin.buffer.read(8193) if args.action in ("prepare", "start") else b""
    try:
        if args.action not in ("open", "status"):
            command_fields(args.action, args.run, raw)
        result = Phone(args.enrollment, args.ensure_adb).execute(args.action, args.run, raw)
        print(json.dumps(result, separators=(",", ":")))
        return 3 if result["state"] == "local_consent_required" else 0
    except (OSError, ValueError, TypeError, KeyError, Refused, subprocess.SubprocessError) as e:
        print(json.dumps({"state": "refused", "reason": str(e) if isinstance(e, Refused)
                          else "invalid_input_or_transport"}))
        return 2


if __name__ == "__main__":
    sys.exit(main())
