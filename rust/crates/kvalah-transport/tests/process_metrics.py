"""Run one synthetic benchmark child, attach its CPU/RSS counters to its JSON."""
import json
import os
import subprocess
import sys
import time

def windows_metrics(process):
    import ctypes
    from ctypes import wintypes

    class Memory(ctypes.Structure):
        _fields_ = [
            ("size", wintypes.DWORD), ("faults", wintypes.DWORD),
            ("peak", ctypes.c_size_t), ("working", ctypes.c_size_t),
            ("paged_peak", ctypes.c_size_t), ("paged", ctypes.c_size_t),
            ("nonpaged_peak", ctypes.c_size_t), ("nonpaged", ctypes.c_size_t),
            ("pagefile", ctypes.c_size_t), ("pagefile_peak", ctypes.c_size_t),
        ]

    handle = wintypes.HANDLE(int(process._handle))
    counters = Memory()
    counters.size = ctypes.sizeof(counters)
    memory = ctypes.windll.psapi.GetProcessMemoryInfo
    memory.argtypes = (wintypes.HANDLE, ctypes.POINTER(Memory), wintypes.DWORD)
    if memory(handle, ctypes.byref(counters), counters.size):
        return int(counters.peak)
    return None

def windows_cpu(process):
    import ctypes
    from ctypes import wintypes
    times = [wintypes.FILETIME() for _ in range(4)]
    status = ctypes.windll.kernel32.GetProcessTimes(
        wintypes.HANDLE(int(process._handle)), *(ctypes.byref(t) for t in times))
    if not status:
        raise ctypes.WinError()
    return [((t.dwHighDateTime << 32) + t.dwLowDateTime) / 10_000 for t in times[2:]]

started = time.monotonic()
with subprocess.Popen(sys.argv[1:], stdout=subprocess.PIPE) as p:
    if os.name == "nt":
        peak = 0
        while True:
            peak = max(peak, windows_metrics(p) or 0)
            try:
                output, _ = p.communicate(timeout=0.02)
                break
            except subprocess.TimeoutExpired:
                continue
        kernel, user = windows_cpu(p)
    else:
        import resource
        output, _ = p.communicate()
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        peak = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
        kernel, user = usage.ru_stime * 1000, usage.ru_utime * 1000
    if p.returncode:
        sys.exit(p.returncode)
result = json.loads(output)
result["process"] = {"peak_rss_bytes": peak or None, "cpu_user_ms": user,
                     "cpu_kernel_ms": kernel, "process_wall_ms": (time.monotonic() - started) * 1000}
print(json.dumps(result, ensure_ascii=True))

