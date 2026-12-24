"""Own the zero-capability Windows receiver and its explicit three-pipe launch."""

import ctypes as c
from ctypes import wintypes as w
import hashlib
import json
import msvcrt
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import time

kernel = c.WinDLL("kernel32", use_last_error=True)
user = c.WinDLL("userenv", use_last_error=True)
adv = c.WinDLL("advapi32", use_last_error=True)


def bind(dll, name, args, result=w.BOOL):
    function = getattr(dll, name)
    function.argtypes, function.restype = args, result
    return function


class Security(c.Structure):
    _fields_ = [("sid", w.LPVOID), ("capabilities", w.LPVOID), ("count", w.DWORD), ("reserved", w.DWORD)]


class Start(c.Structure):
    _fields_ = [("size", w.DWORD)] + [(s, w.LPWSTR) for s in ("reserved", "desktop", "title")] + [
        (s, w.DWORD) for s in ("x", "y", "w", "h", "cc", "cr", "fill", "flags")
    ] + [("show", w.WORD), ("reserved_count", w.WORD), ("reserved2", w.LPVOID)] + [
        (s, w.HANDLE) for s in ("input", "output", "error", "attributes")
    ]


class Process(c.Structure):
    _fields_ = [("process", w.HANDLE), ("thread", w.HANDLE), ("pid", w.DWORD), ("tid", w.DWORD)]


class Basic(c.Structure):
    _fields_ = [(s, c.c_int64) for s in ("process", "job")] + [
        ("flags", w.DWORD), ("working_low", c.c_size_t), ("working_high", c.c_size_t),
        ("active", w.DWORD), ("affinity", c.c_size_t), ("priority", w.DWORD), ("scheduling", w.DWORD),
    ]


class Limits(c.Structure):
    _fields_ = [("basic", Basic), ("io", c.c_uint64 * 6), ("memory", c.c_size_t * 4)]


class Accounting(c.Structure):
    _fields_ = [("times", c.c_int64 * 4), ("faults", w.DWORD), ("total", w.DWORD),
                ("active", w.DWORD), ("terminated", w.DWORD)]


close = bind(kernel, "CloseHandle", [w.HANDLE])
init_attrs = bind(kernel, "InitializeProcThreadAttributeList", [w.LPVOID, w.DWORD, w.DWORD, c.POINTER(c.c_size_t)])
delete_attrs = bind(kernel, "DeleteProcThreadAttributeList", [w.LPVOID], None)
update_attrs = bind(kernel, "UpdateProcThreadAttribute",
                   [w.LPVOID, w.DWORD, c.c_size_t, w.LPVOID, c.c_size_t, w.LPVOID, w.LPVOID])
create = bind(kernel, "CreateProcessW", [w.LPCWSTR, w.LPWSTR, w.LPVOID, w.LPVOID, w.BOOL, w.DWORD,
                                        w.LPVOID, w.LPCWSTR, c.POINTER(Start), c.POINTER(Process)])
make_job = bind(kernel, "CreateJobObjectW", [w.LPVOID, w.LPCWSTR], w.HANDLE)
set_job = bind(kernel, "SetInformationJobObject", [w.HANDLE, c.c_int, w.LPVOID, w.DWORD])
query_job = bind(kernel, "QueryInformationJobObject", [w.HANDLE, c.c_int, w.LPVOID, w.DWORD, w.LPVOID])
assign_job = bind(kernel, "AssignProcessToJobObject", [w.HANDLE, w.HANDLE])
kill_job = bind(kernel, "TerminateJobObject", [w.HANDLE, w.UINT])
terminate = bind(kernel, "TerminateProcess", [w.HANDLE, w.UINT])
wait = bind(kernel, "WaitForSingleObject", [w.HANDLE, w.DWORD], w.DWORD)
resume = bind(kernel, "ResumeThread", [w.HANDLE], w.DWORD)
get_exit = bind(kernel, "GetExitCodeProcess", [w.HANDLE, c.POINTER(w.DWORD)])
mitigation = bind(kernel, "GetProcessMitigationPolicy", [w.HANDLE, c.c_int, w.LPVOID, c.c_size_t])
birth = bind(kernel, "GetProcessTimes", [w.HANDLE] + [c.POINTER(w.FILETIME)] * 4)
open_token = bind(adv, "OpenProcessToken", [w.HANDLE, w.DWORD, c.POINTER(w.HANDLE)])
token_information = bind(adv, "GetTokenInformation", [w.HANDLE, c.c_int, w.LPVOID, w.DWORD, c.POINTER(w.DWORD)])
equal_sid = bind(adv, "EqualSid", [w.LPVOID, w.LPVOID])
free_sid = bind(adv, "FreeSid", [w.LPVOID], w.LPVOID)
create_profile = bind(user, "CreateAppContainerProfile", [w.LPCWSTR, w.LPCWSTR, w.LPCWSTR, w.LPVOID, w.DWORD,
                                                         c.POINTER(w.LPVOID)], c.c_long)
derive_sid = bind(user, "DeriveAppContainerSidFromAppContainerName", [w.LPCWSTR, c.POINTER(w.LPVOID)], c.c_long)
delete_profile = bind(user, "DeleteAppContainerProfile", [w.LPCWSTR], c.c_long)


def require(ok, stage):
    if not ok:
        raise OSError(c.get_last_error(), stage)


def live_token(process, expected):
    value = w.HANDLE()
    require(open_token(process, 8, c.byref(value)), "open own token")
    try:
        def info(kind):
            n = w.DWORD()
            token_information(value, kind, None, 0, c.byref(n))
            require(4 <= n.value <= 4096, "token extent")
            buf = c.create_string_buffer(n.value)
            require(token_information(value, kind, buf, n.value, c.byref(n)), "read own token")
            return buf
        require(w.DWORD.from_buffer_copy(info(29)).value == 1, "AppContainer token")
        require(w.DWORD.from_buffer_copy(info(30)).value == 0, "zero capabilities")
        owner = info(31)
        require(equal_sid(w.LPVOID.from_buffer_copy(owner), expected), "token SID")
    finally:
        close(value)


def snapshot(job):
    state = Accounting()
    require(query_job(job, 1, c.byref(state), c.sizeof(state), None), "query own Job")
    return state


def emit(data):
    print(json.dumps(data, separators=(",", ":")), file=sys.stderr, flush=True)


def run(folder, sid, executable, action, digest, cpu_pct):
    handles = tuple(msvcrt.get_osfhandle(pipe.fileno()) for pipe in (sys.stdin, sys.stdout, sys.stderr))
    allow = (w.HANDLE * 3)(*handles)
    caps, policy = Security(sid, None, 0, 0), w.DWORD(1)
    size = c.c_size_t()
    init_attrs(None, 3, 0, c.byref(size))
    require(0 < size.value < 65536, "attribute extent")
    attrs = c.create_string_buffer(size.value)
    require(init_attrs(attrs, 3, 0, c.byref(size)), "create attributes")
    job = process = thread = None
    drained = False
    try:
        for code, value in ((0x20002, allow), (0x20009, caps), (0x2000e, policy)):
            require(update_attrs(attrs, 0, code, c.byref(value), c.sizeof(value), None, None), "restrict launch")
        start = Start()
        start.size, start.flags = c.sizeof(start), 0x100
        start.input, start.output, start.error = handles
        start.attributes = c.cast(attrs, w.LPVOID)
        fields = {k: os.environ[k] for k in ("SystemRoot", "SystemDrive", "windir", "OS")}
        fields.update(LOCALAPPDATA=str(folder), TMP=str(folder), TEMP=str(folder),
                      PATH=fields["SystemRoot"] + "\\System32")
        env = c.create_unicode_buffer("".join(f"{k}={fields[k]}\0" for k in sorted(fields, key=str.casefold)))
        cmd = c.create_unicode_buffer(subprocess.list2cmdline([str(executable), action]))
        child = Process()
        for handle in handles:
            os.set_handle_inheritable(handle, True)
        try:
            # DETACHED_PROCESS, Unicode environment, explicit STARTUPINFOEX, suspended.
            require(create(str(executable), cmd, None, None, True, 0x0008040c, env, str(folder),
                           c.byref(start), c.byref(child)), "CreateProcessW")
        finally:
            for handle in handles:
                os.set_handle_inheritable(handle, False)
        process, thread = child.process, child.thread
        job = make_job(None, None)
        require(job, "create own Job")
        limits = Limits()
        limits.basic.flags, limits.basic.active = 0x2108, 1
        limits.memory[0] = 256 * (1 << 20)
        require(set_job(job, 9, c.byref(limits), c.sizeof(limits)), "one-process Job")
        cpu = (w.DWORD * 2)(5, 100 * cpu_pct)
        require(set_job(job, 15, c.byref(cpu), c.sizeof(cpu)), "authorized Job CPU cap")
        require(assign_job(job, process), "attach before resume")
        observed = w.DWORD()
        require(mitigation(process, 13, c.byref(observed), c.sizeof(observed)) and observed.value & 1,
                "no descendants mitigation")
        live_token(process, sid)
        initial = snapshot(job)
        require(initial.active == initial.total == 1, "one suspended member")
        times = [w.FILETIME() for _ in range(4)]
        require(birth(process, *(c.byref(t) for t in times)), "process creation time")
        started = (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
        require(resume(thread) == 1, "resume own child")
        live_token(process, sid)
        sid_length = bind(adv, "GetLengthSid", [w.LPVOID], w.DWORD)(sid)
        require(8 <= sid_length <= 256, "SID length")
        emit({"appcontainer_launch": True, "pid": child.pid, "parent": os.getpid(),
              "creation_ticks": str(started), "binary_sha256": digest,
              "appcontainer_sid_sha256": hashlib.sha256(c.string_at(sid, sid_length)).hexdigest(),
              "capabilities": 0, "handles": 3, "cpu_pct": cpu_pct, "job_member_count": 1,
              "memory_limit_bytes": limits.memory[0], "action": action,
              "no_child_process_creation": True, "detached": True})
        exit_budget_ms = 72_000 if action != "init" else 10_000
        deadline = time.monotonic() + exit_budget_ms / 1000
        require(wait(process, exit_budget_ms) == 0, "bounded child exit")
        code = w.DWORD()
        require(get_exit(process, c.byref(code)), "child status")
        final, job_rechecks = wait_for_own_job_exit(job, deadline)
        drained = True
        emit({"appcontainer_terminal": True, "pid": child.pid, "exit": code.value,
              "job_member_count": final.total, "job_active": final.active, "job_drained": True,
              "job_rechecks": job_rechecks})
        return code.value
    finally:
        if process and not drained:
            if job:
                kill_job(job, 75)
            if wait(process, 0) != 0:
                terminate(process, 75)
            wait(process, 3000)
        if job:
            close(job)
        if thread:
            close(thread)
        if process:
            close(process)
        delete_attrs(attrs)


def wait_for_own_job_exit(job, deadline):
    # The root process handle can be signalled before Job accounting observes
    # the same exit. Keep the original deadline and require an empty Job.
    rechecks = 0
    while True:
        current = snapshot(job)
        remaining = deadline - time.monotonic()
        if current.total != 1 or current.active not in (0, 1) or remaining < 0:
            emit({"appcontainer_job_unconfirmed": True, "job_member_count": current.total,
                  "job_active": current.active, "job_rechecks": rechecks})
            require(current.total == 1 and current.active in (0, 1), "own Job membership changed")
            require(remaining >= 0, "own Job observation exceeded its deadline")
        if current.active == 0:
            return current, rechecks
        require(remaining > 0, "own Job did not drain before its deadline")
        time.sleep(min(0.01, remaining))
        rechecks += 1


def pin(path):
    require(path.is_file() and not path.is_symlink() and
            not path.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT, "regular helper")
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    phase, package, digest, *rest = sys.argv[1:]
    require(re.fullmatch(r"Kvalah\.MT01\.Rx\.[a-f0-9]{32}", package), "temporary package name")
    require(re.fullmatch(r"[a-f0-9]{64}", digest), "approved executable digest")
    sid = w.LPVOID()
    created = False
    cpu_pct = 25
    if phase == "prepare":
        require(len(rest) == 1, "prepare arity")
        origin = Path(rest[0])
        require(pin(origin) == digest, "approved source image")
        require(create_profile(package, package, "Disposable Kvalah fragment receiver", None, 0, c.byref(sid)) == 0,
                "create isolated profile")
        created = True
    else:
        if phase in ("relay", "assemble"):
            require(len(rest) == 1 and rest[0].isdigit() and 0 < int(rest[0]) <= 25, "isolated transport CPU cap")
            cpu_pct = int(rest[0])
        else:
            require(phase == "retire" and not rest, "isolated transport phase")
        require(derive_sid(package, c.byref(sid)) == 0, "derive profile SID")
    try:
        packages = (Path(os.environ["LOCALAPPDATA"]) / "Packages").resolve(strict=True)
        folder = packages / package / "AC" / "Temp"
        if phase == "retire":
            require(delete_profile(package) == 0, "retire own profile")
            emit({"appcontainer_profile_retired": True})
            return 0
        if created:
            folder.mkdir(parents=True, exist_ok=True)
        require(folder.resolve(strict=True) == folder, "default package workspace")
        image = folder / "kvalah-memory-lab.exe"
        if created:
            require(not image.exists(), "fresh image")
            shutil.copyfile(origin, image)
        require(pin(image) == digest, "verified AppContainer image")
        action = {"prepare": "init", "relay": "pull-isolated-fragment", "assemble": "assemble-short"}[phase]
        result = run(folder, sid, image, action, digest, cpu_pct)
        if created and result == 0:
            created = False
        return result
    finally:
        if created:
            require(delete_profile(package) == 0, "retire failed preparation")
        free_sid(sid)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except OSError as error:
        emit({"appcontainer_failure": error.strerror, "win32": error.errno})
        raise SystemExit(1)
