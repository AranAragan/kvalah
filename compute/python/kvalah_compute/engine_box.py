"""Start only the embedded one-step kernel inside the pre-provisioned QA container.

This parent runs inside the existing Desktop job. No desktop credentials, inherited
handles, search paths or network capabilities are delegated. Only one result is
read, after observed process termination.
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


def launch(sid, exe, args):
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
        fields.update(OMP_NUM_THREADS="1", MKL_NUM_THREADS="1", OPENBLAS_NUM_THREADS="1",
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
            require(kernel.WaitForSingleObject(handle, 26000) == 0)
            code = w.DWORD()
            require(kernel.GetExitCodeProcess(handle, c.byref(code)))
            if code.value:
                raise RuntimeError(f"isolated child status {code.value}")
            return pi.pid
        finally:
            kernel.CloseHandle(handle)
    finally:
        kernel.DeleteProcThreadAttributeList(memory)


def main():
    start = time.monotonic_ns()
    name, pin, rx, code, packet, *denied = sys.argv[1:]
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
        result = dest / ("en-" + os.urandom(24).hex())
        require(not os.path.lexists(result))
        pid = launch(sid, Path(rx) / "pythonw.exe", [code, packet, text, str(result), *denied])
        info = result.lstat()
        require(result.resolve(strict=True) == result and stat.S_ISREG(info.st_mode)
                and info.st_nlink == 1 and 0 < info.st_size < 262144
                and not info.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)
        with result.open("rb") as f:
            data = f.read(262144)
        require(len(data) == info.st_size)
        response = json.loads(data)
        require(response["result"]["pid"] == pid)
        result.unlink()
        response["active_ms"] = (time.monotonic_ns() - start + 999999) // 1000000
        print(json.dumps(response, allow_nan=False, separators=(",", ":")), flush=True)
    finally:
        c.WinDLL("advapi32").FreeSid(sid)


main()
