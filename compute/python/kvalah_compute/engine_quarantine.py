"""Assembled with the existing fixed Qwen tail and cohort functions at build time."""
import base64
import errno
import hashlib
import json
import os
from pathlib import Path
import sys
import time

clock = time.perf_counter_ns
started = clock()
apple = sys.platform == "darwin"
prefix02 = packing = False
subset = True
shape = (4, 896, 8)


def isolation():
    if apple:
        check(len(sys.argv) == 5)
    else:
        import ctypes as c
        from ctypes import wintypes as w
        a = c.WinDLL("advapi32", use_last_error=True)
        k = c.WinDLL("kernel32", use_last_error=True)
        token = w.HANDLE()
        check(a.OpenProcessToken(w.HANDLE(-1), 8, c.byref(token)))
        try:
            n, yes = w.DWORD(), w.DWORD()
            check(a.GetTokenInformation(token, 29, c.byref(yes), 4, c.byref(n)) and yes.value == 1)
            buf = c.create_string_buffer(4096)
            check(a.GetTokenInformation(token, 30, buf, len(buf), c.byref(n)))
            check(w.DWORD.from_buffer(buf).value == 0)
            check(a.GetTokenInformation(token, 31, buf, len(buf), c.byref(n)))
            sid = w.LPVOID.from_buffer(buf)
            check(c.addressof(buf) <= sid.value < c.addressof(buf) + n.value)
            text = w.LPWSTR()
            check(a.ConvertSidToStringSidW(sid, c.byref(text)) and text.value == sys.argv[2])
            k.LocalFree(text)
            job = w.BOOL()
            check(k.IsProcessInJob(w.HANDLE(-1), None, c.byref(job)) and job.value)
        finally:
            k.CloseHandle(token)
    for name in sys.argv[-3:]:
        try:
            fd = os.open(name, os.O_RDONLY)
        except OSError as exc:
            check(exc.errno in (errno.EPERM, errno.EACCES))
        else:
            os.close(fd)
            raise PermissionError("missing isolation")
    base = Path(sys.executable).parent
    site = base.parent / "lib/python3.12/site-packages" if apple else base / "Lib/site-packages"
    sys.path.insert(0, str(site))
    return site


def emit_one(result):
    msg = json.dumps(dict(seq=0, role="train", result=result,
                          active_ms=(clock()-started+999999)//1000000),
                     allow_nan=False, separators=(",", ":"))
    if apple:
        print(msg, flush=True)
    else:
        with open(sys.argv[3], "xb") as f:
            f.write(msg.encode())
            f.flush()
            os.fsync(f.fileno())


def execute_one():
    global W, A, root, packets
    packet = json.loads(sys.argv[1])
    root = Path(packet["root"])
    p = json.loads(checked("batch.json", packet["batch_pin"], 2048))
    idx = p["indices"]
    p.update(n=max(p["lengths"]), sha=packet["activation"])
    packets = {str(idx[0]): p}
    check(len(idx) == len(set(idx)) == 8)
    check(all(Path(mod.__file__).resolve().is_relative_to(site) for mod in (np, xp)))
    if apple:
        check(xp.default_device() == xp.gpu and "M1 Pro" in device)
    else:
        check(xp.__version__ == "2.11.0+cu128" and packet["device"] in device)
    loaded = clock()
    W = load_tail()
    a = frozen(39017)
    check(sha(a.tobytes()) == packet["a"])
    A = tensor(a)
    sync()
    before = clock()
    if not apple:
        check(all(w.is_cuda and not w.requires_grad for w in W.values()))
        versions = [w._version for w in W.values()]
    # The hidden packet is the only input. tail_batch uses lengths for padding.
    # No embedding lookup runs for hidden inputs.
    loss, logits, grad, spans = step(np.zeros(shape, dtype="<f4"), idx)
    sync()
    after = clock()
    check(grad.shape == shape and np.any(grad != 0) and len(logits) == 64)
    if not apple:
        check(versions == [w._version for w in W.values()] and
              all(w.grad is None for w in W.values()))
        check(all(t is not None and t > 0 for t in spans[-2:]))
    # MLX arrays are immutable. Re-read all three input digests before reporting.
    checked("manifest.json", packet["manifest"], 11238)
    checked("tail.safetensors", tail_pin, 391575856)
    checked("x%d.bin" % idx[0], p["sha"], 8*p["n"]*896*2)
    peak = xp.get_peak_memory() if apple else xp.cuda.max_memory_allocated()
    emit_one(dict(pid=os.getpid(), assignment=packet["assignment"], activation=p["sha"],
                  backend="MLX" if apple else "CUDA", device=device, model=tail_pin,
                  runtime=xp.__version__, peak_bytes=peak, targets=16, seed=39017,
                  loaded_us=(before-loaded)//1000, step_us=(after-before)//1000,
                  spans=spans, gradient=pack(grad), loss=loss, logits=logits,
                  frozen=True, tensor_count=len(W), isolation_checks=3))
