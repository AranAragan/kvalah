"""Observe only transport access to an operator-supplied lab endpoint. No token."""
import errno
import hashlib
import json
import os
import re
import socket
import subprocess
import sys

endpoint = sys.argv[1]
digest = hashlib.sha256(endpoint.encode()).hexdigest()
if os.name == "nt":
    import ctypes
    from ctypes import wintypes as w
    if not re.fullmatch(r"\\\\\.\\pipe\\kvalah-rust-[0-9a-f]{32}", endpoint):
        raise ValueError("invalid local QA pipe")
    who = os.path.join(os.environ["SystemRoot"], "System32", "whoami.exe")
    sid = re.search(rb"S-1-[0-9-]+", subprocess.check_output([who, "/user", "/fo", "csv", "/nh"]))
    if sid is None:
        raise ValueError("missing Windows principal")
    principal = sid.group()
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    open_pipe = kernel.CreateFileW
    open_pipe.argtypes = [w.LPCWSTR, w.DWORD, w.DWORD, w.LPVOID, w.DWORD, w.DWORD, w.HANDLE]
    open_pipe.restype = w.HANDLE
    # GENERIC_READ|WRITE, OPEN_EXISTING, SQOS_PRESENT|IDENTIFICATION.
    h = open_pipe(endpoint, 0xc0000000, 0, None, 3, 0x110000, None)
    if h == w.HANDLE(-1).value:
        error = ctypes.get_last_error()
        code = "ACCESS_DENIED" if error == 5 else "WIN32_" + str(error)
    else:
        kernel.CloseHandle(w.HANDLE(h))
        code = "CONNECTED"
else:
    if not re.fullmatch(r"/(?:[^/]+/)*kvalah-rust-[A-Za-z0-9_-]+/diagnostics\.sock", endpoint):
        raise ValueError("invalid local QA socket")
    principal = str(os.geteuid()).encode()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.settimeout(2.5)
        try:
            peer.connect(endpoint)
            code = "CONNECTED"
        except OSError as e:
            code = errno.errorcode.get(e.errno, "OTHER")
print(json.dumps(dict(endpoint=digest, principal=hashlib.sha256(principal).hexdigest(), code=code)))
