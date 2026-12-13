"""Exercise the actual command loop and permit reader over pipes."""
import json
import subprocess
import sys

STUB = """
import sys
from kvalah_compute import sidecar as s
s.HANDLERS["wait"] = lambda m: s.wait_permit(m["id"], m["step"])
def release():
    print("cleanup", file=sys.stderr)
    if sys.argv[1] == "broken":
        raise RuntimeError("injected cleanup failure")
s.release_model = release
s.main()
"""


def run(mode, step):
    p = subprocess.Popen([sys.executable, "-u", "-c", STUB, mode], text=True,
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        def send(cmd, cid="job"):
            print(json.dumps(dict(cmd=cmd, id=cid, step=step)), file=p.stdin, flush=True)
        def read():
            return json.loads(p.stdout.readline())
        if step is not None:
            send("wait")
            assert read()["type"] == "permit_request"
            send("unknown", "queued")
        if mode == "eof":
            p.stdin.close()
        elif mode == "stop":
            send("stop")
            assert read()["code"] == "STOPPED"
            assert read()["id"] == "queued"
            send("shutdown")
        else:
            send("shutdown")
            if step is not None:
                assert read()["message"] == "shutdown"
        assert (p.wait(timeout=3) != 0) == (mode == "broken")
        assert p.stdout.read() == ""
        assert p.stderr.read().splitlines().count("cleanup") == (2 if mode == "stop" else 1)
        return dict(mode=mode, step=step, exit=p.returncode)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()


if __name__ == "__main__":
    print(json.dumps([run(mode, step) for mode in ["shutdown", "eof", "broken", "stop"]
                      for step in [None, 0, 6] if mode != "stop" or step is not None]))
