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


kernel = c.WinDLL("kernel32", use_last_error=True)
kernel.CloseHandle.argtypes = [w.HANDLE]
kernel.LocalFree.argtypes = [w.LPVOID]
kernel.DeleteProcThreadAttributeList.argtypes = [w.LPVOID]


def require(ok):
    if not ok:
        raise OSError("isolated launch refused")


def launch(sid, exe, args, dest, role, start):
    n = c.c_size_t()
    kernel.InitializeProcThreadAttributeList(None, 2, 0, c.byref(n))
    require(0 < n.value < 65536)
    memory = c.create_string_buffer(n.value)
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
        require(kernel.CreateProcessW(str(exe), command, None, None, False, 0x00080400,
                                      env, str(exe.parent), c.byref(info), c.byref(pi)))
        kernel.CloseHandle(w.HANDLE(pi.thread))
        handle = w.HANDLE(pi.proc)
        try:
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
            return pi.pid, index, start
        finally:
            kernel.CloseHandle(handle)
    finally:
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
    require(len(denied) == 3 and all(Path(f).is_file() for f in denied))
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
        pid, seq, at = launch(sid, Path(rx) / "pythonw.exe", [code, packet, text, str(result), *denied],
                              result, role, start)
        terminal = verified(result / "terminal.json", pid)
        require(terminal["steps"] + 1 == seq and terminal["frozen"])
        send(role, seq, dict(terminal=terminal), at)
    finally:
        c.WinDLL("advapi32").FreeSid(sid)


if __name__ == "__main__":
    main()
