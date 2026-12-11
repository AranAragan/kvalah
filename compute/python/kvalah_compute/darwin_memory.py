"""Read the current Sidecar's TASK_VM_INFO_REV1 physical footprint."""

import ctypes
from functools import lru_cache
from threading import Event, Lock, Thread

from .errors import SidecarError


class _TaskVMInfoRev1(ctypes.Structure):
    _fields_ = [
        ("virtual_size", ctypes.c_uint64),
        ("region_count", ctypes.c_int32),
        ("page_size", ctypes.c_int32),
        ("resident_through_compressed_lifetime", ctypes.c_uint64 * 16),
        ("phys_footprint", ctypes.c_uint64),
    ]


@lru_cache(maxsize=1)
def _task_reader():
    system = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    task_self = ctypes.c_uint32.in_dll(system, "mach_task_self_")
    task_info = system.task_info
    task_info.argtypes = (ctypes.c_uint32, ctypes.c_int32, ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint32))
    task_info.restype = ctypes.c_int32
    return task_self, task_info


def physical_footprint():
    task_self, task_info = _task_reader()
    data = _TaskVMInfoRev1()
    words = ctypes.sizeof(data) // ctypes.sizeof(ctypes.c_uint32)
    count = ctypes.c_uint32(words)
    if task_info(task_self, 22, ctypes.byref(data), ctypes.byref(count)) or count.value != words or data.phys_footprint == 0:
        raise SidecarError("MEMORY_TELEMETRY", "TASK_VM_INFO physical footprint is unavailable")
    return int(data.phys_footprint)


class FootprintTrace:
    """Sample during synchronous Metal calls and at explicit phase boundaries."""

    def __init__(self, reader=physical_footprint):
        self.stopped = Event()
        self.lock = Lock()
        self.reader = reader
        self.baseline = reader()
        self.peak = self.baseline
        self.error = None
        self.thread = Thread(target=self._poll, daemon=True)

    def _poll(self):
        try:
            while not self.stopped.wait(0.025):
                self.mark()
        except Exception as error:
            self.error = error

    def mark(self):
        value = self.reader()
        with self.lock:
            self.peak = max(self.peak, value)
        return value

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, exc_type, exc_value, traceback):
        self.stopped.set()
        self.thread.join()
        if exc_type is None and self.error is not None:
            raise self.error
