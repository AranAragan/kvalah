"""Start a single MT01 operation in a no-capability Windows AppContainer.

Only per-frame commands acknowledged by the Rust Governor reach the sandbox.
The child inherits no handle. The outer job remains authoritative on failure.
"""
import ctypes as c
from ctypes import wintypes as w
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import time


class Security(c.Structure):
    _fields_ = [("app", w.LPVOID), ("capabilities", w.LPVOID),
                ("count", w.DWORD), ("reserved", w.DWORD)]


class Start(c.Structure):
    _fields_ = ([("cb", w.DWORD), ("reserved", w.LPWSTR),
                 ("desktop", w.LPWSTR), ("title", w.LPWSTR)]
                + [(s, w.DWORD) for s in ("x", "y", "w", "h", "cc", "cr", "fill", "flags")]
                + [("show", w.WORD), ("n", w.WORD), ("reserved2", w.LPVOID),
                   ("inp", w.HANDLE), ("out", w.HANDLE), ("err", w.HANDLE), ("attrs", w.LPVOID)])


class Process(c.Structure):
    _fields_ = [("proc", w.HANDLE), ("thread", w.HANDLE), ("pid", w.DWORD), ("tid", w.DWORD)]


class BasicLimits(c.Structure):
    _fields_ = [("process_time", c.c_int64), ("job_time", c.c_int64), ("flags", w.DWORD),
                ("working_low", c.c_size_t), ("working_high", c.c_size_t), ("active", w.DWORD),
                ("affinity", c.c_size_t), ("priority", w.DWORD), ("scheduling", w.DWORD)]


class Limits(c.Structure):
    _fields_ = [("basic", BasicLimits), ("io", c.c_uint64 * 6), ("memory", c.c_size_t * 4)]


class Accounting(c.Structure):
    _fields_ = [("times", c.c_int64 * 4), ("faults", w.DWORD), ("total", w.DWORD),
                ("active", w.DWORD), ("terminated", w.DWORD)]


class IoCounters(c.Structure):
    _fields_ = [(name, c.c_uint64) for name in (
        "reads", "writes", "others", "read_bytes", "write_bytes", "other_bytes")]


kernel = c.WinDLL("kernel32", use_last_error=True)
kernel.CloseHandle.argtypes = [w.HANDLE]
kernel.LocalFree.argtypes = [w.LPVOID]
kernel.DeleteProcThreadAttributeList.argtypes = [w.LPVOID]
kernel.CreateJobObjectW.argtypes = [w.LPVOID, w.LPCWSTR]
kernel.CreateJobObjectW.restype = w.HANDLE
kernel.SetInformationJobObject.argtypes = [w.HANDLE, c.c_int, w.LPVOID, w.DWORD]
kernel.AssignProcessToJobObject.argtypes = [w.HANDLE, w.HANDLE]
kernel.QueryInformationJobObject.argtypes = [w.HANDLE, c.c_int, w.LPVOID, w.DWORD, w.LPVOID]
kernel.QueryFullProcessImageNameW.argtypes = [w.HANDLE, w.DWORD, w.LPWSTR, c.POINTER(w.DWORD)]
kernel.GetProcessTimes.argtypes = [w.HANDLE]+[c.POINTER(w.FILETIME)]*4
kernel.GetProcessIoCounters.argtypes = [w.HANDLE, c.POINTER(IoCounters)]
kernel.GetProcessIoCounters.restype = w.BOOL
kernel.ResumeThread.argtypes = [w.HANDLE]
kernel.ResumeThread.restype = w.DWORD
kernel.TerminateProcess.argtypes = [w.HANDLE, w.UINT]
kernel.GetProcessMitigationPolicy.argtypes = [w.HANDLE, c.c_int, w.LPVOID, c.c_size_t]

advapi = c.WinDLL("advapi32", use_last_error=True)
advapi.OpenProcessToken.argtypes = [w.HANDLE, w.DWORD, c.POINTER(w.HANDLE)]
advapi.GetTokenInformation.argtypes = [w.HANDLE, c.c_int, w.LPVOID, w.DWORD, c.POINTER(w.DWORD)]
advapi.EqualSid.argtypes = [w.LPVOID, w.LPVOID]


def require(ok):
    if not ok:
        raise OSError("isolated launch refused")


def process_read_bytes(handle):
    counters = IoCounters()
    require(kernel.GetProcessIoCounters(handle, c.byref(counters)))
    return counters.read_bytes


def confirm_appcontainer(process, sid):
    token = w.HANDLE()
    require(advapi.OpenProcessToken(process, 8, c.byref(token)))
    try:
        def info(kind):
            size = w.DWORD()
            advapi.GetTokenInformation(token, kind, None, 0, c.byref(size))
            require(4 <= size.value <= 4096)
            buf = c.create_string_buffer(size.value)
            require(advapi.GetTokenInformation(token, kind, buf, size.value, c.byref(size)))
            return buf
        require(w.DWORD.from_buffer_copy(info(29)).value == 1)
        require(w.DWORD.from_buffer_copy(info(30)).value == 0)
        require(advapi.EqualSid(w.LPVOID.from_buffer_copy(info(31)), sid))
    finally:
        kernel.CloseHandle(token)


def job_accounting(job):
    state = Accounting()
    require(kernel.QueryInformationJobObject(job, 1, c.byref(state), c.sizeof(state), None))
    return state


def launch(sid, sid_pin, exe, args, dest, role, start, short):
    n = c.c_size_t()
    kernel.InitializeProcThreadAttributeList(None, 2, 0, c.byref(n))
    require(0 < n.value < 65536)
    memory = c.create_string_buffer(n.value)
    job = None
    handle = None
    suspended = False
    require(kernel.InitializeProcThreadAttributeList(memory, 2, 0, c.byref(n)))
    try:
        # SECURITY_CAPABILITIES and CHILD_PROCESS_POLICY (restricted).
        attributes = [(0x20009, Security(sid, None, 0, 0)), (0x2000e, w.DWORD(1))]
        # UpdateProcThreadAttribute borrows the buffers until the list is deleted.
        for key, value in attributes:
            require(kernel.UpdateProcThreadAttribute(memory, 0, c.c_size_t(key), c.byref(value),
                                                      c.c_size_t(c.sizeof(value)), None, None))
        info = Start()
        info.cb = c.sizeof(info)
        info.flags = 1
        info.attrs = c.cast(memory, w.LPVOID)
        pi = Process()
        fields = {k: os.environ[k] for k in (
            "SystemDrive", "SystemRoot", "windir", "USERPROFILE", "LOCALAPPDATA", "APPDATA",
            "ProgramFiles", "ProgramData", "TMP", "TEMP", "PROCESSOR_ARCHITECTURE",
            "NUMBER_OF_PROCESSORS", "OS", "CUDA_VISIBLE_DEVICES")}
        # AdamW imports Inductor during construction. Its default cache path queries
        # the interactive account. Keep all scratch data inside this container.
        fields.update(TORCHINDUCTOR_CACHE_DIR=str(dest / "inductor"), TMP=str(dest), TEMP=str(dest),
                      OMP_NUM_THREADS="1", MKL_NUM_THREADS="1", OPENBLAS_NUM_THREADS="1",
                      PATH=fields["SystemRoot"] + "\\System32")
        env = c.create_unicode_buffer("".join(f"{k}={v}\0" for k, v in
                                              sorted(fields.items(), key=lambda x: x[0].lower())))
        command = c.create_unicode_buffer(subprocess.list2cmdline(
            [str(exe), "-I", "-B", "-S", "-c", *args]))
        require(kernel.CreateProcessW(str(exe), command, None, None, False, 0x0008040c if short else 0x00080400,
                                      env, str(exe.parent), c.byref(info), c.byref(pi)))
        handle = w.HANDLE(pi.proc)
        thread = w.HANDLE(pi.thread)
        try:
            if short:
                suspended = True
                bound = int(os.environ["KVALAH_SHORT_CPU_LIMIT"])
                require(0 < bound <= 25)
                job = kernel.CreateJobObjectW(None, None)
                require(job)
                limits = Limits()
                limits.basic.flags, limits.basic.active = 0x2108, 1
                limits.memory[0] = 4 * (1 << 30)
                require(kernel.SetInformationJobObject(job, 9, c.byref(limits), c.sizeof(limits)))
                rate = (w.DWORD * 2)(5, 100 * bound)
                require(kernel.SetInformationJobObject(job, 15, c.byref(rate), c.sizeof(rate)))
                require(kernel.AssignProcessToJobObject(job, handle))
                confirm_appcontainer(handle, sid)
                child_policy = w.DWORD()
                require(kernel.GetProcessMitigationPolicy(handle, 13, c.byref(child_policy),
                                                          c.sizeof(child_policy))
                        and child_policy.value & 1)
                members = job_accounting(job)
                require(members.active == members.total == 1)
                image = c.create_unicode_buffer(32768)
                length = w.DWORD(len(image))
                require(kernel.QueryFullProcessImageNameW(handle, 0, image, c.byref(length)))
                require(Path(image.value).resolve(strict=True) == exe.resolve(strict=True))
                times = [w.FILETIME() for _ in range(4)]
                require(kernel.GetProcessTimes(handle, *(c.byref(t) for t in times)))
                with exe.open("rb") as binary:
                    identity = hashlib.file_digest(binary, "sha256").hexdigest()
                created = (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
                reads = process_read_bytes(handle)
                launched_ns = time.monotonic_ns()
                print(json.dumps({"short_cuda_job":True,"pid":pi.pid,"parent":os.getpid(),
                                  "creation_ticks":str(created),"binary_sha256":identity,
                                  "appcontainer":True,"appcontainer_sid_sha256":sid_pin,
                                  "capabilities":0,"handles":0,"cpu_pct":bound,
                                  "memory_limit_bytes":limits.memory[0],"job_members":members.active,
                                  "job_member_limit":1,"child_process_policy":"restricted",
                                  "observed_ns":str(launched_ns),"process_read_bytes":reads}),
                      file=sys.stderr,flush=True)
                require(kernel.ResumeThread(thread) == 1)
                suspended = False
            index = 0
            while True:
                state = kernel.WaitForSingleObject(handle, 8)
                if state == 0:
                    break
                require(state == 258 and index <= 500)
                message = dest / ("event-" + str(index))
                if not message.is_file():
                    continue
                data = verified(message, pi.pid)
                require(data["index"] == index)
                if short and index > 0:
                    row = data["data"]
                    fragment = row["fragment_read"]
                    after = process_read_bytes(handle)
                    moment = time.monotonic_ns()
                    require(after - reads >= row["read_bytes"] > 0 and fragment["bytes"] == 3072)
                    require(launched_ns <= int(fragment["started_ns"]) <= int(fragment["finished_ns"])
                            <= int(row["kernel_started_ns"]) < int(row["kernel_finished_ns"]) <= moment)
                    print(json.dumps({"short_cuda_io":True,"pid":pi.pid,"index":index,
                                      "bytes_before":reads,"bytes_after":after,"observed_ns":str(moment)}),
                          file=sys.stderr,flush=True)
                    reads = after
                send(role, index, data, start)
                request = json.loads(sys.stdin.buffer.readline(1024))
                require(request["seq"] == index + 1 and request["op"] == "next")
                start = time.monotonic_ns()
                index += 1
                with (dest / ("permit-" + str(index))).open("xb"):
                    pass
            code = w.DWORD()
            require(kernel.GetExitCodeProcess(handle, c.byref(code)))
            if code.value:
                raise RuntimeError(f"isolated child status {code.value}")
            if short:
                exited_ns = time.monotonic_ns()
                # A signalled process handle can precede the Job accounting update.
                limit_ns = exited_ns + 500_000_000
                while True:
                    state = job_accounting(job)
                    observed_ns = time.monotonic_ns()
                    require(state.total == 1 and state.active in (0, 1) and observed_ns <= limit_ns)
                    if state.active == 0:
                        break
                    time.sleep(min(0.005, (limit_ns - observed_ns) / 1_000_000_000))
                print(json.dumps({"short_cuda_job_empty":True,"pid":pi.pid,"members":state.active,
                                  "total_members":state.total,"exit_code":code.value,
                                  "exited_ns":str(exited_ns),"observed_ns":str(observed_ns)}),
                      file=sys.stderr,flush=True)
            return pi.pid, index, start
        finally:
            if suspended:
                kernel.TerminateProcess(handle, 1)
                kernel.WaitForSingleObject(handle, 3000)
            kernel.CloseHandle(thread)
            kernel.CloseHandle(handle)
    finally:
        if job:
            kernel.CloseHandle(job)
        kernel.DeleteProcThreadAttributeList(memory)



def verified(path, pid):
    info = path.lstat()
    require(path.resolve(strict=True) == path and stat.S_ISREG(info.st_mode)
            and info.st_nlink == 1 and 0 < info.st_size < 65536
            and not info.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)
    with path.open("rb") as f:
        data = f.read(65536)
    require(len(data) == info.st_size)
    msg = json.loads(data)
    require(msg["pid"] == pid)
    return msg


def send(role, index, data, start):
    print(json.dumps(dict(seq=index, role=role, data=data,
                          active_ms=(time.monotonic_ns() - start + 999999) // 1000000),
                     allow_nan=False, separators=(",", ":")), flush=True)


def main():
    start = time.monotonic_ns()
    name, pin, rx, code, packet, role, *denied = sys.argv[1:]
    short = json.loads(packet)["mode"] in {"score-short", "score-short-four", "score-short-cache-v1", "score-four"}
    require(len(denied) == (4 if short else 3) and all(Path(f).is_file() for f in denied))
    sid = w.LPVOID()
    user = c.WinDLL("userenv", use_last_error=True)
    require(user.DeriveAppContainerSidFromAppContainerName(name, c.byref(sid)) == 0)
    try:
        ptr = w.LPWSTR()
        require(c.WinDLL("advapi32").ConvertSidToStringSidW(sid, c.byref(ptr)))
        text = ptr.value
        kernel.LocalFree(ptr)
        require(hashlib.sha256(text.encode()).hexdigest() == pin)
        dest = Path(os.environ["LOCALAPPDATA"]) / "Packages" / name / "AC" / "Temp"
        require(dest.resolve(strict=True) == dest)
        result = dest / "mt01"
        result.mkdir()
        pid, seq, at = launch(sid, pin, Path(rx) / "pythonw.exe", [code, packet, text, str(result), *denied],
                              result, role, start, short)
        terminal = verified(result / "terminal.json", pid)
        require(terminal["steps"] + 1 == seq and terminal["frozen"])
        send(role, seq, dict(terminal=terminal), at)
    finally:
        c.WinDLL("advapi32").FreeSid(sid)


if __name__ == "__main__":
    main()
