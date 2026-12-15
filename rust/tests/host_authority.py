"""Real CLI process regression. No model or GPU is opened."""
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time
from contextlib import ExitStack


def test(exe):
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as cleanup:
        base = Path(tmp).resolve()
        pool, a, b, alternate = (base / key for key in ("pool", "a", "b", "alternate"))
        for path in (pool, alternate, a, b):
            path.mkdir(mode=0o700)
            if path in (pool, alternate):
                (path / ".kvalah-authority-lab").write_bytes(b"kvalah-host-lab/1")
            else:
                (path / ".kvalah-desktop-lab").write_bytes(b"kvalah-desktop-lab/1")

        def start(profile, role="evaluation", domain=pool):
            child = sp.Popen([exe, profile, "--resource-owner", role], stdin=sp.PIPE,
                             stdout=sp.PIPE, stderr=sp.PIPE, text=True,
                             env={**os.environ, "KVALAH_LAB_AUTHORITY_DIR": str(domain)})
            cleanup.callback(lambda: (child.kill(), child.wait()) if child.poll() is None else None)
            return child

        def receive(child):
            line = child.stdout.readline()
            assert line, child.stderr.read()
            return json.loads(line)

        def request(child, op, generation):
            print(json.dumps(dict(op=op, generation=generation)), file=child.stdin, flush=True)

        def acquire(child, generation):
            assert receive(child) == dict(state="offered", generation=generation)
            request(child, "accept", generation)
            assert receive(child) == dict(state="owned", generation=generation)

        def release(child, generation):
            request(child, "quiesced", generation)
            assert receive(child) == dict(state="released", generation=generation)
            assert child.wait(timeout=4) == 0

        def fence():
            return json.loads((pool / "resource-ownership.json").read_bytes())

        first = start(a, "training")
        acquire(first, 1)
        other = start(b)
        time.sleep(0.25)
        assert other.poll() is None and fence()["owner"] == "training"
        release(first, 1)
        acquire(other, 2)
        release(other, 2)
        for generation in range(3, 9):
            child = start(a if generation % 2 else b)
            assert receive(child) == dict(state="offered", generation=generation)
            assert fence()["generation"] == generation
            if generation % 2:
                child.kill()
            else:
                request(child, "accept", generation - 1)
            assert child.wait(timeout=4) != 0
        child = start(b, "inference")
        acquire(child, 9)
        child.kill()
        child.wait(timeout=4)
        for profile in (a, b):
            denied = start(profile)
            assert receive(denied) == dict(error="RESOURCE_QUIESCENCE_UNCONFIRMED", generation=9)
            assert denied.wait(timeout=4) == 0
        for invalid in (alternate, base):
            denied = start(b, domain=invalid)
            assert denied.wait(timeout=4) != 0
        assert fence()["generation"] == 9 and fence()["owner"] == "inference"
        print(json.dumps(dict(generations=9, simultaneous=False, lost_offers=6,
                              quarantined_after_kill=True, rebinding_rejected=True)))


if __name__ == "__main__":
    test(sys.argv[1])
