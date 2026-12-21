"""Create a real directory link for the Offload workspace checks."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import subprocess
from time import perf_counter_ns


CREATE_JUNCTION = """
const fs = require("node:fs");
const start = process.hrtime.bigint();
fs.symlinkSync(process.argv[1], process.argv[2], "junction");
console.log(JSON.stringify(Number(process.hrtime.bigint() - start)));
"""


def elapsed_ms(start):
    return round((perf_counter_ns() - start) / 1_000_000, 3)


@contextmanager
def directory_link(path, target):
    path = path.parent.resolve(strict=True) / path.name
    target = target.resolve(strict=True)
    if os.path.lexists(path) or not target.is_dir():
        raise ValueError("Directory-link fixture must have a new link and a directory target")
    windows = os.name == "nt"
    is_link = os.path.isjunction if windows else os.path.islink
    timings = {}
    try:
        start = perf_counter_ns()
        if windows:
            node = shutil.which("node.exe")
            if node is None:
                raise FileNotFoundError("Node is required for the Windows junction fixture")
            env = {name: os.environ[name] for name in ("SystemRoot", "TMP", "TEMP") if name in os.environ}
            result = subprocess.run(
                [str(Path(node).resolve(strict=True)), "-e", CREATE_JUNCTION, str(target), str(path)],
                cwd=path.parent, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                check=True, timeout=15,
            )
            timings["subprocess_ms"] = elapsed_ms(start)
            timings["create_ms"] = json.loads(result.stdout) / 1_000_000
        else:
            path.symlink_to(target, target_is_directory=True)
            timings["create_ms"] = elapsed_ms(start)
        check = perf_counter_ns()
        if not is_link(path) or not path.samefile(target):
            raise RuntimeError("Unexpected directory-link type or target")
        timings["verify_ms"] = elapsed_ms(check)
        yield timings
    finally:
        if os.path.lexists(path):
            if not is_link(path) or not path.samefile(target):
                raise RuntimeError("Unexpected directory-link fixture during cleanup")
            clean = perf_counter_ns()
            if windows:
                path.rmdir()  # The junction itself, never the target.
            else:
                path.unlink()
            timings["cleanup_ms"] = elapsed_ms(clean)
