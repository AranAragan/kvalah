"""Synthetic delayed diagnostic. Used solely by the local pipe and UI regression."""
import json
import sys
import time

for line in sys.stdin:
    message = json.loads(line)
    if message["cmd"] == "shutdown":
        break
    time.sleep(12)
    print(json.dumps({"type": "error", "id": message["id"], "code": "SYNTHETIC_DELAY"}), flush=True)

